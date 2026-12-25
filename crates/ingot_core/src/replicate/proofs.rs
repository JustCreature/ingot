//! Proofs kept on disk, one line per copy, so an import can still be finalized after
//! Ingot was closed.
//!
//! This lets a [`VerifiedReplica`] outlive the app. It doesn't widen what one allows:
//! removal hashes the file again, so a line that is stale, damaged or wrong can't remove
//! anything except a file with the very contents Ingot copied. What time does add is
//! other imports that come to rely on the same copy, and [`leave_shared`] is for those.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};

use super::{ReplicaLocation, ReplicationError, TargetId, VerifiedReplica};
use crate::{DuplicateKey, TriageKey};

/// What Finalize needs to know about a copied file besides its proof.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CopyFacts {
    /// The source's modified time.
    pub modified: Option<SystemTime>,
    pub duplicate_key: Option<DuplicateKey>,
    /// What the photo's rating and flag are saved under. The copy may have another name.
    pub decided_as: Option<TriageKey>,
}

#[derive(Clone, Debug)]
pub struct SavedCopy {
    pub replica: VerifiedReplica,
    pub facts: CopyFacts,
}

impl SavedCopy {
    /// Where the copy is, if it is on a disk. Copies on Google Drive are never removed,
    /// so their proofs aren't kept.
    pub fn local_path(&self) -> Option<&Path> {
        self.replica.local_path()
    }
}

#[derive(Serialize, Deserialize)]
struct Line {
    source: PathBuf,
    target: u32,
    copy: PathBuf,
    size: u64,
    newly_written: bool,
    verified_at: SystemTime,
    hash: String,
    #[serde(flatten)]
    facts: CopyFacts,
}

fn to_line(copy: &SavedCopy) -> Result<Option<String>, ReplicationError> {
    let Some(path) = copy.local_path() else {
        return Ok(None);
    };
    let replica = &copy.replica;
    let mut line = serde_json::to_string(&Line {
        source: replica.source.clone(),
        target: replica.target.0,
        copy: path.to_path_buf(),
        size: replica.size,
        newly_written: replica.newly_written,
        verified_at: replica.verified_at,
        hash: replica.hash.to_hex().to_string(),
        facts: copy.facts.clone(),
    })?;
    line.push('\n');
    Ok(Some(line))
}

fn from_line(text: &str) -> Result<SavedCopy, ReplicationError> {
    let line: Line = serde_json::from_str(text)?;
    Ok(SavedCopy {
        replica: VerifiedReplica {
            source: line.source,
            target: TargetId(line.target),
            location: ReplicaLocation::Local(line.copy),
            size: line.size,
            newly_written: line.newly_written,
            verified_at: line.verified_at,
            hash: blake3::Hash::from_hex(&line.hash)?,
        },
        facts: line.facts,
    })
}

/// Adds each copy as it lands, so an import cut short by a crash can be opened too. A
/// copy whose line was lost is simply never removed.
pub struct ProofLog {
    file: fs::File,
}

impl ProofLog {
    pub fn open(path: &Path) -> Result<Self, ReplicationError> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = fs::File::options().create(true).append(true).open(path)?;
        Ok(ProofLog { file })
    }

    pub fn add(&mut self, copy: &SavedCopy) -> Result<(), ReplicationError> {
        if let Some(line) = to_line(copy)? {
            self.file.write_all(line.as_bytes())?;
        }
        Ok(())
    }
}

/// Replaces a log, once Finalize has settled what is kept.
pub fn write_proofs(path: &Path, copies: &[SavedCopy]) -> Result<(), ReplicationError> {
    let mut text = String::new();
    for copy in copies {
        text.extend(to_line(copy)?);
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut tmp = path.to_path_buf();
    tmp.as_mut_os_string().push(".tmp");
    fs::write(&tmp, text)?;
    Ok(fs::rename(&tmp, path)?)
}

/// The copies in a log, or `None` if there is no log. A line that can't be read, such as
/// one cut short by a crash, is left out.
pub fn read_proofs(path: &Path) -> Result<Option<Vec<SavedCopy>>, ReplicationError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("could not read {}: {err}", path.display()).into()),
    };
    let mut copies: Vec<SavedCopy> = vec![];
    let mut seen: HashMap<(PathBuf, TargetId, PathBuf), usize> = HashMap::new();
    for copy in text.lines().filter_map(|line| from_line(line).ok()) {
        let Some(path) = copy.local_path() else {
            continue;
        };
        let id = (
            copy.replica.source.clone(),
            copy.replica.target,
            path.to_path_buf(),
        );
        match seen.get(&id) {
            // A resumed import finds its own earlier copy. It still wrote it.
            Some(at) => {
                if copy.replica.newly_written && !copies[*at].replica.newly_written {
                    copies[*at] = copy;
                }
            }
            None => {
                seen.insert(id, copies.len());
                copies.push(copy);
            }
        }
    }
    Ok(Some(copies))
}

fn folded_name(path: &Path) -> Option<OsString> {
    Some(path.file_name()?.to_ascii_lowercase())
}

/// Gives up the right to remove any copy that another import found and counted on after
/// this one wrote it. `mine` is this import's log, and the others are beside it.
///
/// Fails rather than guesses: without every log there is no telling what is shared.
pub fn leave_shared(replicas: &mut [VerifiedReplica], mine: &Path) -> Result<(), ReplicationError> {
    let Some(dir) = mine.parent() else {
        return Ok(());
    };
    let names: HashSet<OsString> = replicas
        .iter()
        .filter(|replica| replica.newly_written)
        .filter_map(|replica| folded_name(replica.local_path()?))
        .collect();
    if names.is_empty() {
        return Ok(());
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("could not read {}: {err}", dir.display()).into()),
    };
    // When each copy was last counted on by another import.
    let mut counted_on: HashMap<PathBuf, SystemTime> = HashMap::new();
    for entry in entries {
        let log = entry?.path();
        if log.file_name() == mine.file_name() || log.extension().is_none_or(|e| e != "jsonl") {
            continue;
        }
        for other in read_proofs(&log)?.unwrap_or_default() {
            let Some(path) = other.local_path() else {
                continue;
            };
            if !folded_name(path).is_some_and(|name| names.contains(&name)) {
                continue;
            }
            // One file can be reached by several spellings of its path.
            let Ok(path) = fs::canonicalize(path) else {
                continue;
            };
            let at = other.replica.verified_at;
            counted_on
                .entry(path)
                .and_modify(|latest| *latest = at.max(*latest))
                .or_insert(at);
        }
    }
    if counted_on.is_empty() {
        return Ok(());
    }
    for replica in replicas {
        let shared = replica
            .local_path()
            .and_then(|path| fs::canonicalize(path).ok())
            .and_then(|path| counted_on.get(&path).copied())
            .is_some_and(|at| at >= replica.verified_at);
        if shared {
            replica.newly_written = false;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn copy(source: &str, path: &Path, newly_written: bool, at: SystemTime) -> SavedCopy {
        let hash = blake3::hash(b"photo");
        let mut replica = VerifiedReplica::new(
            PathBuf::from(source),
            TargetId(1),
            ReplicaLocation::Local(path.to_path_buf()),
            5,
            newly_written,
            hash,
            hash,
        )
        .unwrap();
        replica.verified_at = at;
        SavedCopy {
            replica,
            facts: CopyFacts {
                modified: Some(at),
                duplicate_key: None,
                decided_as: Some(TriageKey {
                    stem: "img_1".into(),
                    taken: None,
                }),
            },
        }
    }

    #[test]
    fn a_proof_comes_back_as_it_was_saved() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("imports/1.jsonl");
        assert!(read_proofs(&log).unwrap().is_none());

        let now = SystemTime::now();
        let odd = Path::new("/photos/odd \n name.JPG");
        let mut writer = ProofLog::open(&log).unwrap();
        writer.add(&copy("/card/1.JPG", odd, true, now)).unwrap();
        // The same copy found again by a resumed import, and a line cut off by a crash.
        writer.add(&copy("/card/1.JPG", odd, false, now)).unwrap();
        writer.file.write_all(b"{\"source\":\"/card/2").unwrap();

        let copies = read_proofs(&log).unwrap().unwrap();
        assert_eq!(copies.len(), 1);
        let replica = &copies[0].replica;
        assert_eq!(copies[0].local_path(), Some(odd));
        assert_eq!(replica.source(), Path::new("/card/1.JPG"));
        assert_eq!(
            (replica.size(), replica.hash()),
            (5, blake3::hash(b"photo"))
        );
        assert!(replica.newly_written());
        assert_eq!(replica.verified_at, now);
        assert_eq!(copies[0].facts, copy("/card/1.JPG", odd, true, now).facts);

        write_proofs(&log, &[]).unwrap();
        assert!(read_proofs(&log).unwrap().unwrap().is_empty());
    }

    #[test]
    fn a_copy_another_import_counts_on_is_no_longer_ours_to_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let (mine, other) = (tmp.path().join("1.jsonl"), tmp.path().join("cli-2.jsonl"));
        let photos = tmp.path().join("photos");
        fs::create_dir_all(&photos).unwrap();
        let (shared, rewritten) = (photos.join("SHARED.JPG"), photos.join("REWRITTEN.JPG"));
        for path in [&shared, &rewritten] {
            fs::write(path, b"photo").unwrap();
        }
        let earlier = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let wrote = earlier + Duration::from_secs(60);
        let later = wrote + Duration::from_secs(60);
        // By another spelling of the same path.
        let detour = photos.join("../photos/SHARED.JPG");
        write_proofs(
            &other,
            &[
                copy("/card/1.JPG", &detour, false, later),
                // Gone by the time this import wrote its own, so it isn't the same copy.
                copy("/card/2.JPG", &rewritten, true, earlier),
            ],
        )
        .unwrap();

        let copies = [
            copy("/card/1.JPG", &shared, true, wrote),
            copy("/card/2.JPG", &rewritten, true, wrote),
        ];
        write_proofs(&mine, &copies).unwrap();
        let mut replicas = copies.map(|copy| copy.replica);
        leave_shared(&mut replicas, &mine).unwrap();

        assert!(!replicas[0].newly_written());
        assert!(replicas[1].newly_written());
    }

    #[test]
    fn a_log_that_cannot_be_read_means_nothing_can_be_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("A.JPG");
        fs::write(&path, b"photo").unwrap();
        // Reading a folder as a file fails, whoever runs the test.
        fs::create_dir(tmp.path().join("2.jsonl")).unwrap();
        let mut replicas = [copy("/card/A.JPG", &path, true, SystemTime::now()).replica];
        assert!(leave_shared(&mut replicas, &tmp.path().join("1.jsonl")).is_err());
    }
}

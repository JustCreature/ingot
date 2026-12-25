//! Source-card enumeration: walk a directory tree and pair files into assets.
//!
//! Batch anomalies (duplicate-kind collisions, walkdir errors) are *data to
//! collect and return*, never errors that abort the scan — one bad frame must
//! not kill a 10k-card ingest.

use std::{
    collections::{HashMap, hash_map::Entry},
    path::{Path, PathBuf},
    time::SystemTime,
};

use crate::asset::{AssetKey, FileKind, PhotoAsset};

#[derive(Debug)]
pub struct Collision {
    pub key: AssetKey,
    pub kind: FileKind,
    pub kept: PathBuf,
    pub displaced: PathBuf,
}

#[derive(Debug)]
pub struct ScanResponse {
    pub assets: HashMap<AssetKey, PhotoAsset>,
    pub collisions: Vec<Collision>,
    pub errors: Vec<walkdir::Error>,
    /// Files that are not photos this engine understands, such as videos. Kept so
    /// an import can say what it did not copy.
    pub ignored: Vec<PathBuf>,
    /// Size and modified time of each photo file, from the directory walk. Having
    /// these means planning an import doesn't have to go back to a slow card.
    pub file_meta: HashMap<PathBuf, FileMeta>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileMeta {
    pub size: u64,
    pub modified: Option<SystemTime>,
}

#[derive(Clone, Debug)]
pub struct ScanOptions {
    pub include_subfolders: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        ScanOptions {
            include_subfolders: true,
        }
    }
}

pub fn scan_source_dir(source: &Path) -> ScanResponse {
    scan_source(source, &ScanOptions::default())
}

impl ScanResponse {
    fn empty() -> Self {
        ScanResponse {
            assets: HashMap::new(),
            collisions: vec![],
            errors: vec![],
            ignored: vec![],
            file_meta: HashMap::new(),
        }
    }

    /// Files one path under its photo. Uses directory data only: no photo is opened.
    fn add(&mut self, path: PathBuf, metadata: Option<std::fs::Metadata>) {
        let Some(name) = path.file_name().map(|name| name.to_string_lossy()) else {
            return;
        };
        // macOS writes `._IMG_1.CR2` metadata files on exFAT cards. They have a photo's
        // extension but hold no photo.
        if name.starts_with("._") {
            return;
        }
        let kind = path
            .extension()
            .and_then(|ext| classify(&ext.to_string_lossy()));
        let Some(kind) = kind else {
            self.ignored.push(path);
            return;
        };
        let (Some(dir), Some(stem)) = (path.parent(), path.file_stem()) else {
            return;
        };
        let key = AssetKey {
            dir: dir.to_path_buf(),
            stem: stem.to_string_lossy().to_lowercase(),
        };
        if let Some(metadata) = metadata {
            self.file_meta.insert(
                path.clone(),
                FileMeta {
                    size: metadata.len(),
                    modified: metadata.modified().ok(),
                },
            );
        }
        match self.assets.entry(key) {
            Entry::Occupied(mut o) => {
                if let Err(displaced) = o.get_mut().files.insert(kind, path) {
                    let Some(kept_file) = o.get().files.get(kind) else {
                        return;
                    };
                    self.collisions.push(Collision {
                        key: o.key().clone(),
                        kind,
                        kept: kept_file.to_path_buf(),
                        displaced,
                    });
                };
            }
            Entry::Vacant(v) => {
                v.insert(PhotoAsset::new(kind, path));
            }
        }
    }
}

pub fn scan_source(source: &Path, options: &ScanOptions) -> ScanResponse {
    let mut response = ScanResponse::empty();
    let mut walk = walkdir::WalkDir::new(source);
    if !options.include_subfolders {
        walk = walk.max_depth(1);
    }
    for entry in walk {
        match entry {
            Err(err) => response.errors.push(err),
            Ok(entry) if entry.file_type().is_file() => {
                let metadata = entry.metadata().ok();
                response.add(entry.into_path(), metadata);
            }
            Ok(_) => {}
        }
    }
    response
}

/// Pairs these files into photos, as a folder walk would. Files that are gone are left
/// out, so a list saved earlier can be opened again after some were deleted.
pub fn scan_files(files: &[PathBuf]) -> ScanResponse {
    let mut response = ScanResponse::empty();
    for path in files {
        if let Ok(metadata) = std::fs::metadata(path)
            && metadata.is_file()
        {
            response.add(path.clone(), Some(metadata));
        }
    }
    response
}

fn classify(extension: &str) -> Option<FileKind> {
    if extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg") {
        return Some(FileKind::Jpeg);
    }
    rawler::decoders::supported_extensions()
        .iter()
        .any(|raw| raw.eq_ignore_ascii_case(extension))
        .then_some(FileKind::Raw)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::asset::FileKind;
    use crate::test_support::{build_default_dir_structure, build_tree};

    #[test]
    fn scans_test_tree_into_11_assets() {
        let tmp_dir = tempfile::tempdir().expect("error creating tmp test dir");
        build_default_dir_structure(tmp_dir.path());

        let result: ScanResponse = scan_source_dir(tmp_dir.path());

        let result_assets: Vec<PhotoAsset> = result.assets.into_values().collect();
        assert!(result.errors.is_empty());
        assert!(result.collisions.is_empty());
        assert_eq!(result_assets.len(), 11);

        let mut double_assets = 0;
        let mut jpg_only_assets = 0;
        let mut raw_only_assets = 0;
        for asset in result_assets {
            if asset.files.get(FileKind::Jpeg).is_some() && asset.files.get(FileKind::Raw).is_some()
            {
                double_assets += 1;
            } else if asset.files.get(FileKind::Jpeg).is_some()
                && asset.files.get(FileKind::Raw).is_none()
            {
                jpg_only_assets += 1;
            } else if asset.files.get(FileKind::Jpeg).is_none()
                && asset.files.get(FileKind::Raw).is_some()
            {
                raw_only_assets += 1;
            }
        }
        assert_eq!(double_assets, 7);
        assert_eq!(jpg_only_assets, 2);
        assert_eq!(raw_only_assets, 2);
    }

    #[test]
    fn a_list_of_files_pairs_like_a_folder_and_skips_missing_ones() {
        let tmp = tempfile::tempdir().unwrap();
        build_tree(tmp.path(), &["A.CR2", "A.JPG", "B.JPG", "C.JPG"]);
        let files: Vec<PathBuf> = ["A.CR2", "A.JPG", "B.JPG", "GONE.JPG"]
            .iter()
            .map(|name| tmp.path().join(name))
            .collect();
        let result = scan_files(&files);
        assert_eq!(result.assets.len(), 2);
        assert_eq!(result.file_meta.len(), 3);
        assert!(result.errors.is_empty());
    }

    #[test]
    fn scans_test_tree_spot_collision() {
        let tmp_dir = tempfile::tempdir().expect("error creating tmp test dir");

        build_tree(
            tmp_dir.path().join("source/DCIM/100CANON").as_path(),
            &[
                "IMG_1800.JPEG",
                "IMG_1800.JPG",
                "IMG_1868.CR2",
                "IMG_1868.JPG",
            ],
        );

        let result: ScanResponse = scan_source_dir(tmp_dir.path());

        let result_asset: Vec<PhotoAsset> = result.assets.into_values().collect();
        assert!(result.errors.is_empty());
        assert_eq!(result_asset.len(), 2);
        assert_eq!(result.collisions.len(), 1);
        assert_eq!(result.collisions[0].kind, FileKind::Jpeg);
        let got: BTreeSet<_> = BTreeSet::from([
            result.collisions[0].kept.clone(),
            result.collisions[0].displaced.clone(),
        ]);
        let want: BTreeSet<_> = BTreeSet::from([
            tmp_dir.path().join("source/DCIM/100CANON/IMG_1800.JPEG"),
            tmp_dir.path().join("source/DCIM/100CANON/IMG_1800.JPG"),
        ]);
        assert_eq!(got, want);
    }
}

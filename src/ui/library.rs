//! What the app knows about the open photos, and every culling action. No drawing
//! happens here, so all of it is testable without a window.

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError, RwLock, mpsc},
};

use chrono::{DateTime, Local, NaiveDateTime, Timelike};
use eframe::egui::{Key, Modifiers};
use ingot_core::{
    AssetKey, CaptureInfo, ClusterItem, DEFAULT_SENSITIVITY, FileKind, Fingerprint,
    ReplicaLocation, ScanResponse, SidecarOutcome, TargetId, TriageKey, TriageRecord, TriageState,
    TriageStore, VerifiedReplica, cluster_ranges, sidecar_path, write_sidecar,
};
use ingot_develop::DevelopParams;

#[derive(Clone, Debug)]
pub struct Photo {
    pub key: AssetKey,
    pub name: String,
    /// The file's own date, from the directory walk. Known before any file is opened,
    /// so a photo's identity and place in the list never shift as headers arrive.
    pub taken: Option<NaiveDateTime>,
    /// From EXIF, once the header has been read.
    pub captured: Option<NaiveDateTime>,
    pub size: u64,
    pub orientation: u16,
    pub raw: Option<PathBuf>,
    pub has_jpeg: bool,
    pub files: Vec<PathBuf>,
    /// What its rating and flag are saved under.
    pub decided_as: TriageKey,
}

/// What is known about photos besides the files themselves, when they are Ingot's copies.
#[derive(Default)]
pub struct Known {
    /// Decisions read from sidecars, for photos this computer has no record of.
    pub sidecars: HashMap<AssetKey, TriageRecord>,
    /// What each file's photo was decided as on the card. A copy may have been renamed.
    /// More than one if the card had the same photo twice.
    pub decided_as: HashMap<PathBuf, Vec<TriageKey>>,
    /// Other copies of a file, which get the same sidecars.
    pub other_copies: HashMap<PathBuf, Vec<PathBuf>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    All,
    Picked,
    Rejected,
    Unflagged,
    Stars(u8),
    StarsDown(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Rate(u8),
    Pick,
    Reject,
    Unflag,
    Next,
    Previous,
    RowDown,
    RowUp,
    First,
    Last,
    Grid,
    Loupe,
    Develop,
    Clusters,
    Survey,
    Zoom,
    BeforeAfter,
    ToggleAutoAdvance,
    TogglePanels,
    Import,
    CopySettings,
    PasteSettings,
    SelectAll,
    Undo,
    Redo,
    Export,
    Help,
    Back,
}

/// The keyboard map, following Lightroom. Holding Shift while rating or flagging
/// also moves on to the next photo.
pub fn command_for(key: Key, modifiers: Modifiers) -> Option<Command> {
    use Command as C;
    if modifiers.command {
        return match (key, modifiers.shift) {
            (Key::I, true) => Some(C::Import),
            (Key::C, true) => Some(C::CopySettings),
            (Key::V, true) => Some(C::PasteSettings),
            (Key::A, false) => Some(C::SelectAll),
            (Key::Z, false) => Some(C::Undo),
            (Key::Z, true) => Some(C::Redo),
            (Key::E, true) => Some(C::Export),
            _ => None,
        };
    }
    Some(match key {
        Key::Num0 | Key::Backtick => C::Rate(0),
        Key::Num1 => C::Rate(1),
        Key::Num2 => C::Rate(2),
        Key::Num3 => C::Rate(3),
        Key::Num4 => C::Rate(4),
        Key::Num5 => C::Rate(5),
        Key::P | Key::Space => C::Pick,
        Key::X => C::Reject,
        Key::U => C::Unflag,
        Key::ArrowRight => C::Next,
        Key::ArrowLeft => C::Previous,
        Key::ArrowDown => C::RowDown,
        Key::ArrowUp => C::RowUp,
        Key::Home => C::First,
        Key::End => C::Last,
        Key::G => C::Grid,
        Key::E | Key::Enter => C::Loupe,
        Key::D => C::Develop,
        Key::L => C::Clusters,
        Key::N => C::Survey,
        Key::Z => C::Zoom,
        Key::Backslash => C::BeforeAfter,
        Key::A => C::ToggleAutoAdvance,
        Key::Tab => C::TogglePanels,
        Key::Slash => C::Help,
        Key::Escape => C::Back,
        _ => return None,
    })
}

/// How far the import has got, for the ingest bar and the Finalize dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImportCounts {
    pub photos: usize,
    pub files: usize,
    pub bytes: u64,
    pub picks: usize,
    pub rejects: usize,
    pub rated: usize,
    /// Files on every local target.
    pub copied: usize,
    pub failed: usize,
    /// Files of rejected photos not copied yet, which the copy leaves for last.
    pub held: usize,
}

impl ImportCounts {
    /// Files still on their way.
    pub fn pending(&self) -> usize {
        self.files
            .saturating_sub(self.copied + self.failed + self.held)
    }
}

#[derive(Default)]
struct FileCopy {
    targets: HashSet<TargetId>,
    failed: bool,
}

/// One photo's decisions before and after an action, so it can be undone.
struct Change {
    index: usize,
    before: TriageRecord,
    after: TriageRecord,
}

/// Actions that can be undone. Each may cover many photos.
const MAX_UNDO: usize = 200;

/// The most photos to compare at once. Each is a full preview in graphics memory.
pub const MAX_COMPARED: usize = 16;

pub struct Library {
    pub store: Arc<RwLock<ScanResponse>>,
    pub photos: Vec<Photo>,
    /// Indexes into `photos` that pass the filter, in display order.
    pub visible: Vec<usize>,
    /// Position in `visible`.
    pub focus: usize,
    pub filter: Filter,
    pub auto_advance: bool,
    pub replicas: Vec<VerifiedReplica>,
    /// Set while comparing, as an index into `photos`: flags and ratings go to this
    /// photo alone, since choosing between the compared photos is the point. It stays
    /// the current photo even if the filter hides it.
    pub comparing: Option<usize>,
    /// Photos chosen with Cmd-click or Shift-click, as indexes into `photos`. Flags and
    /// ratings apply to all of them when there is more than one.
    pub selected: HashSet<usize>,
    anchor: usize,
    /// Set by Finalize: only these files may get sidecars from then on, because the
    /// rest are about to be taken back.
    pub sidecar_keep: Option<HashSet<PathBuf>>,
    histograms: HashMap<AssetKey, Vec<u32>>,
    /// Photos the import history says were already brought in.
    pub already_imported: HashSet<AssetKey>,
    /// How many targets a file has to reach to count as copied.
    pub target_count: usize,
    pub sensitivity: f32,
    warnings: Arc<Mutex<Vec<String>>>,
    sidecars: mpsc::Sender<SidecarJob>,
    file_copies: HashMap<PathBuf, FileCopy>,
    fingerprints: HashMap<AssetKey, (Fingerprint, bool)>,
    clusters: Vec<Range<usize>>,
    clusters_dirty: bool,
    index_of: HashMap<AssetKey, usize>,
    index_of_file: HashMap<PathBuf, usize>,
    /// Where each source file's local copies are.
    local_copies: HashMap<PathBuf, Vec<PathBuf>>,
    /// Develop settings by photo, as saved. Kept here rather than only in the log, so
    /// edits last for the session even if the log can't be written.
    develop: HashMap<usize, serde_json::Value>,
    /// The open files are Ingot's own copies, so sidecars go right beside them.
    pub sidecars_in_place: bool,
    undo: Vec<Vec<Change>>,
    redo: Vec<Vec<Change>>,
    /// Goes up with every change that the counts depend on.
    revision: u64,
    counted: Cell<Option<(u64, usize, ImportCounts)>>,
    triage: Option<TriageWriter>,
}

enum SidecarJob {
    Write(PathBuf, TriageRecord),
    /// Answers once every earlier write is done.
    Flush(mpsc::Sender<()>),
}

/// Sidecars go to the destination disk, which may be slow, so they never block the
/// keypress that changed them.
fn spawn_sidecar_writer(warnings: Arc<Mutex<Vec<String>>>) -> mpsc::Sender<SidecarJob> {
    let (tx, rx) = mpsc::channel::<SidecarJob>();
    std::thread::spawn(move || {
        for job in rx {
            let (copy, record) = match job {
                SidecarJob::Write(copy, record) => (copy, record),
                SidecarJob::Flush(done) => {
                    let _ = done.send(());
                    continue;
                }
            };
            let warning = match write_sidecar(&copy, &record) {
                Ok(SidecarOutcome::Written(_)) => continue,
                Ok(SidecarOutcome::LeftForeignSidecar(path)) => {
                    format!("Left another program's sidecar alone: {}", path.display())
                }
                Err(err) => format!("Could not write a sidecar for {}: {err}", copy.display()),
            };
            warnings
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(warning);
        }
    });
    tx
}

/// Saves decisions from its own thread. The write is tiny, but on a busy disk it can still
/// block: measured at about 20 ms for every key pressed right after an import, against
/// 0.1 ms on an idle one.
struct TriageWriter {
    jobs: Option<mpsc::Sender<Vec<(TriageKey, TriageRecord)>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TriageWriter {
    fn start(mut store: TriageStore, warnings: Arc<Mutex<Vec<String>>>) -> Self {
        let (jobs, rx) = mpsc::channel::<Vec<(TriageKey, TriageRecord)>>();
        let thread = std::thread::spawn(move || {
            while let Ok(mut batch) = rx.recv() {
                // Whatever piled up during the last write goes out in one.
                batch.extend(rx.try_iter().flatten());
                if let Err(err) = store.set_many(batch) {
                    warnings
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(format!("Could not save your ratings: {err}"));
                }
            }
        });
        TriageWriter {
            jobs: Some(jobs),
            thread: Some(thread),
        }
    }

    fn save(&self, records: Vec<(TriageKey, TriageRecord)>) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(records);
        }
    }
}

/// Finishes writing first, so the next folder reads everything decided in this one, and
/// quitting loses nothing.
impl Drop for TriageWriter {
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The key a photo was decided under. If there are several, one that was picked wins, so
/// that a pick is never forgotten.
fn saved_key(keys: &[TriageKey], triage: Option<&TriageStore>) -> Option<TriageKey> {
    let record = |key: &&TriageKey| triage.and_then(|triage| triage.get(key));
    keys.iter()
        .find(|key| record(key).is_some_and(|saved| saved.state == TriageState::Accepted))
        .or_else(|| keys.iter().find(|key| record(key).is_some()))
        .or_else(|| keys.first())
        .cloned()
}

/// Whether there is anything to write in a sidecar.
fn is_decided(record: &TriageRecord) -> bool {
    record.rating != 0 || record.state != TriageState::Pending || record.develop.is_some()
}

impl Library {
    #[cfg(test)]
    pub fn new(store: Arc<RwLock<ScanResponse>>, triage_path: &Path) -> Self {
        Self::with_known(store, triage_path, Known::default())
    }

    /// Builds the list from a finished scan and restores any saved decisions.
    pub fn with_known(store: Arc<RwLock<ScanResponse>>, triage_path: &Path, known: Known) -> Self {
        let warnings = Arc::new(Mutex::new(vec![]));
        let sidecars = spawn_sidecar_writer(Arc::clone(&warnings));
        let triage = match TriageStore::open(triage_path.to_path_buf()) {
            Ok(triage) => Some(triage),
            Err(err) => {
                warnings
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(format!("Ratings won't be saved: {err}"));
                None
            }
        };

        let mut photos = vec![];
        let mut settings: HashMap<AssetKey, serde_json::Value> = HashMap::new();
        {
            let mut scan = store.write().unwrap_or_else(|e| e.into_inner());
            let scan = &mut *scan;
            let file_meta = &scan.file_meta;
            let meta_of = |path: &Path| file_meta.get(path).copied();
            for (key, asset) in scan.assets.iter_mut() {
                let (_, primary) = asset.files.get_prioritized();
                let name = primary
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| key.stem.clone());
                let file_paths: Vec<&Path> = asset
                    .files
                    .get_all()
                    .iter()
                    .map(|(_, path)| path.as_path())
                    .collect();
                let file_date = file_paths
                    .iter()
                    .filter_map(|path| meta_of(path)?.modified)
                    .min()
                    .map(|at| DateTime::<Local>::from(at).naive_local())
                    .and_then(|at| at.with_nanosecond(0));
                let size = file_paths
                    .iter()
                    .filter_map(|path| meta_of(path))
                    .map(|meta| meta.size)
                    .sum();
                let taken = file_date.or(asset.exif_data.captured_at);
                let decided_as = file_paths
                    .iter()
                    .find_map(|path| saved_key(known.decided_as.get(*path)?, triage.as_ref()))
                    .unwrap_or_else(|| TriageKey {
                        stem: key.stem.clone(),
                        taken,
                    });
                let photo = Photo {
                    key: key.clone(),
                    name,
                    decided_as,
                    taken,
                    captured: asset.exif_data.captured_at,
                    size,
                    orientation: asset.exif_data.orientation.unwrap_or(1),
                    raw: asset.files.get(FileKind::Raw).map(Path::to_path_buf),
                    has_jpeg: asset.files.get(FileKind::Jpeg).is_some(),
                    files: asset
                        .files
                        .get_all()
                        .iter()
                        .map(|(_, p)| p.clone())
                        .collect(),
                };
                let saved = triage
                    .as_ref()
                    .and_then(|t| t.get(&photo.decided_as))
                    .or_else(|| known.sidecars.get(key));
                if let Some(saved) = saved {
                    asset.rating = saved.rating;
                    asset.state = saved.state;
                    if let Some(develop) = &saved.develop {
                        settings.insert(key.clone(), develop.clone());
                    }
                }
                photos.push(photo);
            }
            // A file the scanner displaced from its asset is still copied with it.
            for collision in &scan.collisions {
                if let Some(photo) = photos.iter_mut().find(|p| p.key == collision.key) {
                    photo.size += meta_of(&collision.displaced).map_or(0, |meta| meta.size);
                    photo.files.push(collision.displaced.clone());
                }
            }
        }
        photos.sort_by(|a, b| (a.taken, &a.name).cmp(&(b.taken, &b.name)));
        let index_of: HashMap<AssetKey, usize> = photos
            .iter()
            .enumerate()
            .map(|(index, photo)| (photo.key.clone(), index))
            .collect();
        let index_of_file = photos
            .iter()
            .enumerate()
            .flat_map(|(index, photo)| photo.files.iter().map(move |file| (file.clone(), index)))
            .collect();
        let develop = settings
            .into_iter()
            .filter_map(|(key, develop)| Some((*index_of.get(&key)?, develop)))
            .collect();

        let triage = triage.map(|store| TriageWriter::start(store, Arc::clone(&warnings)));
        let mut library = Library {
            store,
            photos,
            visible: vec![],
            focus: 0,
            filter: Filter::All,
            auto_advance: true,
            replicas: vec![],
            comparing: None,
            selected: HashSet::new(),
            anchor: 0,
            sidecar_keep: None,
            histograms: HashMap::new(),
            already_imported: HashSet::new(),
            target_count: 1,
            sensitivity: DEFAULT_SENSITIVITY,
            warnings,
            sidecars,
            file_copies: HashMap::new(),
            fingerprints: HashMap::new(),
            clusters: vec![],
            clusters_dirty: true,
            index_of,
            index_of_file,
            local_copies: known.other_copies,
            develop,
            sidecars_in_place: false,
            undo: vec![],
            redo: vec![],
            revision: 0,
            counted: Cell::new(None),
            triage,
        };
        library.refresh_visible();
        library
    }

    /// The photo that keys and panels are about.
    pub fn focused(&self) -> Option<&Photo> {
        self.photos.get(self.focused_index()?)
    }

    pub fn focused_index(&self) -> Option<usize> {
        self.comparing
            .or_else(|| self.visible.get(self.focus).copied())
    }

    /// (rating, state) of a photo. Takes the store's lock only briefly.
    pub fn decisions(&self, key: &AssetKey) -> (u8, TriageState) {
        let scan = self.store.read().unwrap_or_else(|e| e.into_inner());
        scan.assets
            .get(key)
            .map_or((0, TriageState::Pending), |asset| {
                (asset.rating, asset.state)
            })
    }

    fn refresh_visible(&mut self) {
        let focused = self.visible.get(self.focus).copied();
        let filter = self.filter;
        let visible: Vec<usize> = {
            let scan = self.store.read().unwrap_or_else(|e| e.into_inner());
            (0..self.photos.len())
                .filter(|index| {
                    let (rating, state) = scan
                        .assets
                        .get(&self.photos[*index].key)
                        .map_or((0, TriageState::Pending), |asset| {
                            (asset.rating, asset.state)
                        });
                    match filter {
                        Filter::All => true,
                        Filter::Picked => state == TriageState::Accepted,
                        Filter::Rejected => state == TriageState::Rejected,
                        Filter::Unflagged => state == TriageState::Pending,
                        Filter::Stars(minimum) => rating >= minimum,
                        Filter::StarsDown(maximum) => rating <= maximum,
                    }
                })
                .collect()
        };
        // Stay on the photo, or on the one that took its place if it left the filter.
        self.focus = match focused {
            Some(index) => visible
                .partition_point(|i| *i < index)
                .min(visible.len().saturating_sub(1)),
            None => 0,
        };
        self.visible = visible;
    }

    pub fn set_filter(&mut self, filter: Filter) {
        self.filter = filter;
        self.refresh_visible();
    }

    /// Moves to another photo and selects just that one, as in the design. A selection
    /// left behind would otherwise take the next flag instead of the photo on screen.
    pub fn move_focus(&mut self, delta: isize) {
        self.step(delta, false);
    }

    /// Moves the focus. `extend` adds to the selection, as Shift with an arrow does.
    pub fn step(&mut self, delta: isize, extend: bool) {
        if self.visible.is_empty() {
            return;
        }
        let from = self.focus;
        let last = self.visible.len() as isize - 1;
        self.focus = (self.focus as isize + delta).clamp(0, last) as usize;
        if extend {
            let (low, high) = (from.min(self.focus), from.max(self.focus));
            self.selected
                .extend(self.visible[low..=high.min(last as usize)].iter());
        } else {
            self.select_only_focus();
        }
    }

    pub fn jump(&mut self, position: usize) {
        self.focus = position.min(self.visible.len().saturating_sub(1));
        self.select_only_focus();
    }

    /// Focuses a photo by its index in `photos`, and leaves the selection alone.
    pub fn focus_photo(&mut self, index: usize) {
        if let Ok(position) = self.visible.binary_search(&index) {
            self.focus = position;
        }
    }

    fn select_only_focus(&mut self) {
        self.selected.clear();
        self.selected.extend(self.visible.get(self.focus).copied());
        self.anchor = self.focus;
    }

    /// The photos an action applies to: the selection if the focused photo is part of
    /// it, else the focused photo. Photos hidden by the filter are never included.
    pub fn action_targets(&self) -> Vec<usize> {
        let Some(focused) = self.focused_index() else {
            return vec![];
        };
        if self.comparing.is_some() || self.selected.len() < 2 || !self.selected.contains(&focused)
        {
            return vec![focused];
        }
        self.visible
            .iter()
            .copied()
            .filter(|index| self.selected.contains(index))
            .collect()
    }

    /// Everything decided about a photo.
    fn record_of(&self, index: usize) -> TriageRecord {
        let (rating, state) = self.decisions(&self.photos[index].key);
        TriageRecord {
            rating,
            state,
            develop: self.develop.get(&index).cloned(),
        }
    }

    /// The one place decisions change. Updates the photos, saves them in one write, and
    /// queues their sidecars. Returns what really changed.
    fn set_records(&mut self, records: Vec<(usize, TriageRecord)>) -> Vec<Change> {
        let changes: Vec<Change> = records
            .into_iter()
            .filter_map(|(index, after)| {
                let before = self.record_of(index);
                (before != after).then_some(Change {
                    index,
                    before,
                    after,
                })
            })
            .collect();
        if changes.is_empty() {
            return changes;
        }
        {
            let mut scan = self.store.write().unwrap_or_else(|e| e.into_inner());
            for change in &changes {
                if let Some(asset) = scan.assets.get_mut(&self.photos[change.index].key) {
                    asset.rating = change.after.rating;
                    asset.state = change.after.state;
                }
            }
        }
        for change in &changes {
            match &change.after.develop {
                Some(settings) => self.develop.insert(change.index, settings.clone()),
                None => self.develop.remove(&change.index),
            };
        }
        self.revision += 1;
        if let Some(triage) = &self.triage {
            triage.save(
                changes
                    .iter()
                    .map(|change| {
                        let photo = &self.photos[change.index];
                        (photo.decided_as.clone(), change.after.clone())
                    })
                    .collect(),
            );
        }
        for change in &changes {
            self.write_sidecars_for(change.index, &change.after);
        }
        changes
    }

    /// Changes photos in a way that can be undone.
    fn perform(&mut self, records: Vec<(usize, TriageRecord)>) {
        let changes = self.set_records(records);
        if changes.is_empty() {
            return;
        }
        self.redo.clear();
        self.undo.push(changes);
        if self.undo.len() > MAX_UNDO {
            self.undo.remove(0);
        }
    }

    /// Takes back the last flag, rating or develop change, and goes to where it was.
    /// Returns the photos that changed.
    pub fn undo(&mut self) -> Vec<usize> {
        let Some(changes) = self.undo.pop() else {
            return vec![];
        };
        self.set_records(
            changes
                .iter()
                .map(|change| (change.index, change.before.clone()))
                .collect(),
        );
        let touched = self.show_changed(&changes);
        self.redo.push(changes);
        touched
    }

    pub fn redo(&mut self) -> Vec<usize> {
        let Some(changes) = self.redo.pop() else {
            return vec![];
        };
        self.set_records(
            changes
                .iter()
                .map(|change| (change.index, change.after.clone()))
                .collect(),
        );
        let touched = self.show_changed(&changes);
        self.undo.push(changes);
        touched
    }

    fn show_changed(&mut self, changes: &[Change]) -> Vec<usize> {
        self.refresh_visible();
        if let Some(position) = changes
            .first()
            .and_then(|change| self.visible.binary_search(&change.index).ok())
        {
            self.jump(position);
        }
        changes.iter().map(|change| change.index).collect()
    }

    fn change(&mut self, advance: bool, apply: impl Fn(&mut TriageRecord)) {
        let targets = self.action_targets();
        if targets.is_empty() {
            return;
        }
        self.perform(
            targets
                .iter()
                .map(|index| {
                    let mut record = self.record_of(*index);
                    apply(&mut record);
                    (*index, record)
                })
                .collect(),
        );
        let position_key = self.visible.get(self.focus).copied();
        self.refresh_visible();
        // Moving on only makes sense for a single photo still in the list; if the
        // filter removed it, the next one is already in focus.
        if advance
            && targets.len() == 1
            && self.comparing.is_none()
            && self.visible.get(self.focus).copied() == position_key
        {
            self.move_focus(1);
        }
    }

    pub fn rate(&mut self, stars: u8, advance: bool) {
        self.change(advance, |record| record.rating = stars.min(5));
    }

    /// Sets a flag, or clears it if every target already has it, as in the design.
    pub fn flag(&mut self, flag: TriageState, advance: bool) {
        let targets = self.action_targets();
        let all_same = !targets.is_empty()
            && targets
                .iter()
                .all(|index| self.decisions(&self.photos[*index].key).1 == flag);
        let wanted = if all_same { TriageState::Pending } else { flag };
        self.change(advance, move |record| record.state = wanted);
    }

    /// Marks these photos as picks, whatever they were before.
    pub fn pick(&mut self, indexes: &[usize]) {
        self.perform(
            indexes
                .iter()
                .map(|index| {
                    let mut record = self.record_of(*index);
                    record.state = TriageState::Accepted;
                    (*index, record)
                })
                .collect(),
        );
        self.refresh_visible();
    }

    /// Whether a photo's picture was tried and couldn't be made.
    pub fn is_unreadable(&self, key: &AssetKey) -> bool {
        let scan = self.store.read().unwrap_or_else(|e| e.into_inner());
        scan.assets.get(key).is_some_and(|asset| {
            asset.image_data.thumb.is_none() && asset.image_data.errors.is_some()
        })
    }

    /// A click in the grid: plain selects one, Cmd adds or removes, Shift takes a range.
    pub fn click(&mut self, position: usize, command: bool, shift: bool) {
        let Some(index) = self.visible.get(position).copied() else {
            return;
        };
        self.focus = position;
        if shift {
            let (low, high) = (self.anchor.min(position), self.anchor.max(position));
            if !command {
                self.selected.clear();
            }
            for at in low..=high.min(self.visible.len().saturating_sub(1)) {
                self.selected.insert(self.visible[at]);
            }
            return;
        }
        self.anchor = position;
        if command {
            if !self.selected.remove(&index) {
                self.selected.insert(index);
            } else if let Some(nearest) = (0..self.visible.len())
                .filter(|at| self.selected.contains(&self.visible[*at]))
                .min_by_key(|at| at.abs_diff(position))
            {
                // Taking a photo out leaves the rest selected, so the next key has to
                // act on them and not on the one just taken out.
                self.focus = nearest;
            }
            return;
        }
        self.selected.clear();
        self.selected.insert(index);
    }

    pub fn select_all(&mut self) {
        self.selected = self.visible.iter().copied().collect();
    }

    pub fn clear_selection(&mut self) {
        self.select_only_focus();
    }

    /// Photos for the compare view, as indexes into `photos`: the selection, or else the
    /// ones from the focus on. Indexes, because positions shift when a flag takes a
    /// photo out of the filter.
    pub fn photos_to_compare(&self) -> Vec<usize> {
        let chosen: Vec<usize> = self
            .visible
            .iter()
            .copied()
            .filter(|index| self.selected.contains(index))
            .take(MAX_COMPARED)
            .collect();
        if chosen.len() > 1 {
            return chosen;
        }
        let from = self.focus.min(self.visible.len().saturating_sub(9));
        self.visible.iter().copied().skip(from).take(9).collect()
    }

    pub fn develop_params(&self, photo: &Photo) -> DevelopParams {
        self.index_of
            .get(&photo.key)
            .and_then(|index| self.develop.get(index))
            .and_then(|settings| serde_json::from_value(settings.clone()).ok())
            .unwrap_or_default()
    }

    /// Whether a photo has been developed at all, for the badge in the grid.
    pub fn is_developed(&self, index: usize) -> bool {
        self.develop.contains_key(&index)
    }

    pub fn set_develop_params(&mut self, photo: &Photo, params: &DevelopParams) {
        if let Some(index) = self.index_of.get(&photo.key).copied() {
            self.develop_photos(&[index], params);
        }
    }

    /// Gives several photos the same develop settings. Default settings are stored as
    /// none, so resetting a photo leaves no trace.
    pub fn develop_photos(&mut self, indexes: &[usize], params: &DevelopParams) {
        let develop = (*params != DevelopParams::default())
            .then(|| serde_json::to_value(params).ok())
            .flatten();
        self.perform(
            indexes
                .iter()
                .map(|index| {
                    let mut record = self.record_of(*index);
                    record.develop = develop.clone();
                    (*index, record)
                })
                .collect(),
        );
    }

    /// Writes one sidecar beside each local copy. The source is never written to.
    fn write_sidecars_for(&self, index: usize, record: &TriageRecord) {
        let photo = &self.photos[index];
        let copies = photo
            .files
            .iter()
            .filter(|file| {
                self.sidecar_keep
                    .as_ref()
                    .is_none_or(|keep| keep.contains(*file))
            })
            .flat_map(|file| {
                let own = self.sidecars_in_place.then_some(file);
                own.into_iter()
                    .chain(self.local_copies.get(file).into_iter().flatten())
            });
        // A RAW and its JPEG share one sidecar.
        let mut written = HashSet::new();
        for copy in copies {
            if written.insert(sidecar_path(copy)) {
                let _ = self
                    .sidecars
                    .send(SidecarJob::Write(copy.clone(), record.clone()));
            }
        }
    }

    /// A file reached a target: keeps the proof, and writes its sidecar if the photo
    /// was already culled. Culling doesn't wait for copies; the decisions catch up.
    pub fn add_replica(&mut self, replica: VerifiedReplica) {
        let source = replica.source().to_path_buf();
        let entry = self.file_copies.entry(source.clone()).or_default();
        entry.targets.insert(replica.target());
        entry.failed = false;
        if let ReplicaLocation::Local(path) = replica.location()
            && *path != source
        {
            self.local_copies
                .entry(source.clone())
                .or_default()
                .push(path.clone());
        }
        self.replicas.push(replica);
        self.revision += 1;

        if let Some(index) = self.index_of_file.get(&source).copied() {
            let record = self.record_of(index);
            if is_decided(&record) {
                self.write_sidecars_for(index, &record);
            }
        }
    }

    /// What the photo of this file is saved under.
    pub fn decided_as(&self, file: &Path) -> Option<&TriageKey> {
        Some(&self.photos[*self.index_of_file.get(file)?].decided_as)
    }

    pub fn record_failure(&mut self, source: &Path) {
        self.file_copies
            .entry(source.to_path_buf())
            .or_default()
            .failed = true;
        self.revision += 1;
    }

    /// On every target already.
    pub fn is_copied(&self, file: &Path) -> bool {
        self.file_copies
            .get(file)
            .is_some_and(|copy| copy.targets.len() >= self.target_count)
    }

    pub fn clear_failure(&mut self, file: &Path) {
        if let Some(copy) = self.file_copies.get_mut(file) {
            copy.failed = false;
            self.revision += 1;
        }
    }

    pub fn photo_copied(&self, photo: &Photo) -> bool {
        !photo.files.is_empty() && photo.files.iter().all(|file| self.is_copied(file))
    }

    /// Counted again only after something changed. Several parts of the window ask on
    /// every frame, and the count looks at every file.
    pub fn import_counts(&self) -> ImportCounts {
        if let Some((revision, target_count, counts)) = self.counted.get()
            && (revision, target_count) == (self.revision, self.target_count)
        {
            return counts;
        }
        let counts = self.count();
        self.counted
            .set(Some((self.revision, self.target_count, counts)));
        counts
    }

    fn count(&self) -> ImportCounts {
        let mut counts = ImportCounts::default();
        let scan = self.store.read().unwrap_or_else(|e| e.into_inner());
        for photo in &self.photos {
            let (rating, state) = scan
                .assets
                .get(&photo.key)
                .map_or((0, TriageState::Pending), |asset| {
                    (asset.rating, asset.state)
                });
            counts.photos += 1;
            counts.files += photo.files.len();
            counts.bytes += photo.size;
            counts.picks += usize::from(state == TriageState::Accepted);
            counts.rejects += usize::from(state == TriageState::Rejected);
            counts.rated += usize::from(rating > 0);
            for file in &photo.files {
                if self.is_copied(file) {
                    counts.copied += 1;
                } else if self.file_copies.get(file).is_some_and(|copy| copy.failed) {
                    counts.failed += 1;
                } else if state == TriageState::Rejected
                    || self.already_imported.contains(&photo.key)
                {
                    counts.held += 1;
                }
            }
        }
        counts
    }

    /// The files Finalize keeps: the picks, plus unflagged photos if asked.
    pub fn files_to_keep(&self, keep_unflagged: bool) -> HashSet<PathBuf> {
        let scan = self.store.read().unwrap_or_else(|e| e.into_inner());
        self.photos
            .iter()
            .filter(|photo| {
                let state = scan
                    .assets
                    .get(&photo.key)
                    .map_or(TriageState::Pending, |asset| asset.state);
                state == TriageState::Accepted || (keep_unflagged && state == TriageState::Pending)
            })
            .flat_map(|photo| photo.files.iter().cloned())
            .collect()
    }

    /// How many photos have at least one of these files.
    pub fn photos_among(&self, files: &HashSet<PathBuf>) -> usize {
        self.photos
            .iter()
            .filter(|photo| photo.files.iter().any(|file| files.contains(file)))
            .count()
    }

    /// Answers once every sidecar queued so far has been written.
    pub fn sidecars_flushed(&self) -> mpsc::Receiver<()> {
        let (done, flushed) = mpsc::channel();
        let _ = self.sidecars.send(SidecarJob::Flush(done));
        flushed
    }

    /// Rewrites the sidecars of every culled photo that has copies.
    pub fn save_all_sidecars(&self) {
        for index in 0..self.photos.len() {
            let record = self.record_of(index);
            if is_decided(&record) {
                self.write_sidecars_for(index, &record);
            }
        }
    }

    /// Copies of this file that reached this target.
    pub fn reached(&self, file: &Path, target: TargetId) -> bool {
        self.file_copies
            .get(file)
            .is_some_and(|copy| copy.targets.contains(&target))
    }

    /// Files that reached a target, for its progress bar.
    pub fn target_done(&self, target: TargetId) -> usize {
        self.file_copies
            .values()
            .filter(|copy| copy.targets.contains(&target))
            .count()
    }

    /// Forgets copies that were moved to the Trash.
    pub fn forget_trashed(&mut self, trashed: &[PathBuf]) {
        let trashed: HashSet<&PathBuf> = trashed.iter().collect();
        let gone: Vec<(PathBuf, TargetId)> = self
            .replicas
            .iter()
            .filter_map(|replica| match replica.location() {
                ReplicaLocation::Local(path) if trashed.contains(path) => {
                    Some((replica.source().to_path_buf(), replica.target()))
                }
                _ => None,
            })
            .collect();
        for (source, target) in gone {
            if let Some(copy) = self.file_copies.get_mut(&source) {
                copy.targets.remove(&target);
            }
        }
        self.replicas.retain(|replica| match replica.location() {
            ReplicaLocation::Local(path) => !trashed.contains(path),
            ReplicaLocation::Remote(_) => true,
        });
        for copies in self.local_copies.values_mut() {
            copies.retain(|copy| !trashed.contains(copy));
        }
        self.revision += 1;
    }

    pub fn capture(&self, key: &AssetKey) -> CaptureInfo {
        let scan = self.store.read().unwrap_or_else(|e| e.into_inner());
        scan.assets
            .get(key)
            .map(|asset| asset.exif_data.capture.clone())
            .unwrap_or_default()
    }

    pub fn set_histogram(&mut self, key: &AssetKey, histogram: Vec<u32>) {
        self.histograms.insert(key.clone(), histogram);
    }

    pub fn histogram(&self, key: &AssetKey) -> Option<&[u32]> {
        self.histograms.get(key).map(Vec::as_slice)
    }

    /// Counts of photos for the filter rows: all, picked, unflagged, rejected.
    pub fn filter_counts(&self) -> [usize; 4] {
        let counts = self.import_counts();
        [
            counts.photos,
            counts.picks,
            counts.photos - counts.picks - counts.rejects,
            counts.rejects,
        ]
    }

    pub fn mark_already_imported(&mut self, files: &HashSet<PathBuf>) {
        self.already_imported = self
            .photos
            .iter()
            .filter(|photo| photo.files.iter().any(|file| files.contains(file)))
            .map(|photo| photo.key.clone())
            .collect();
        self.revision += 1;
    }

    /// A photo's header has been read.
    pub fn apply_header(
        &mut self,
        key: &AssetKey,
        orientation: Option<u16>,
        captured: Option<NaiveDateTime>,
    ) {
        if let Some(index) = self.index_of.get(key).copied() {
            let photo = &mut self.photos[index];
            photo.orientation = orientation.unwrap_or(photo.orientation);
            photo.captured = captured;
        }
    }

    /// Stores a photo's fingerprint. One made from the grid thumbnail replaces one
    /// from the tiny header image, and not the other way round.
    pub fn set_fingerprint(&mut self, key: &AssetKey, print: Fingerprint, from_thumb: bool) {
        if !from_thumb && self.fingerprints.contains_key(key) {
            return;
        }
        self.fingerprints.insert(key.clone(), (print, from_thumb));
        self.clusters_dirty = true;
    }

    pub fn has_fingerprint(&self, key: &AssetKey) -> bool {
        self.fingerprints.contains_key(key)
    }

    pub fn fingerprint_count(&self) -> usize {
        self.fingerprints.len()
    }

    /// Only regroups: the fingerprints stay, so this is instant.
    pub fn set_sensitivity(&mut self, sensitivity: f32) {
        self.sensitivity = sensitivity;
        self.clusters_dirty = true;
    }

    /// Groups as ranges of `photos`, which are in capture order.
    pub fn clusters(&mut self) -> &[Range<usize>] {
        if self.clusters_dirty {
            let items: Vec<ClusterItem> = self
                .photos
                .iter()
                .map(|photo| ClusterItem {
                    taken: photo.taken,
                    fingerprint: self.fingerprints.get(&photo.key).map(|(print, _)| *print),
                })
                .collect();
            self.clusters = cluster_ranges(&items, self.sensitivity);
            self.clusters_dirty = false;
        }
        &self.clusters
    }

    pub fn last_warning(&self) -> Option<String> {
        self.warnings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .cloned()
    }

    pub fn warn(&self, warning: String) {
        self.warnings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(warning);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use ingot_core::{Engine, EngineConfig};
    use tempfile::TempDir;

    use super::*;

    fn library_of(names: &[&str]) -> (TempDir, Library) {
        let tmp = tempfile::tempdir().unwrap();
        let card = tmp.path().join("card");
        fs::create_dir_all(&card).unwrap();
        for name in names {
            fs::write(card.join(name), b"not a real photo").unwrap();
        }
        let mut engine = Engine::new(EngineConfig::default());
        engine.scan(&card);
        let library = Library::new(
            engine.scan_response.clone(),
            &tmp.path().join("triage.jsonl"),
        );
        (tmp, library)
    }

    fn focused_name(library: &Library) -> &str {
        &library.focused().unwrap().name
    }

    const THREE: [&str; 3] = ["A.JPG", "B.JPG", "C.JPG"];

    #[test]
    fn keys_follow_lightroom() {
        let none = Modifiers::NONE;
        assert_eq!(command_for(Key::Num3, none), Some(Command::Rate(3)));
        assert_eq!(command_for(Key::P, none), Some(Command::Pick));
        assert_eq!(command_for(Key::X, none), Some(Command::Reject));
        assert_eq!(command_for(Key::U, none), Some(Command::Unflag));
        assert_eq!(command_for(Key::G, none), Some(Command::Grid));
        assert_eq!(command_for(Key::E, none), Some(Command::Loupe));
        assert_eq!(command_for(Key::D, none), Some(Command::Develop));
        assert_eq!(command_for(Key::Z, none), Some(Command::Zoom));
        assert_eq!(
            command_for(Key::Backslash, none),
            Some(Command::BeforeAfter)
        );
        let command_shift = Modifiers {
            command: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(command_for(Key::I, command_shift), Some(Command::Import));
        assert_eq!(command_for(Key::Q, none), None);
    }

    #[test]
    fn photos_are_listed_in_order_and_focus_stops_at_the_ends() {
        let (_tmp, mut library) = library_of(&THREE);
        assert_eq!(focused_name(&library), "A.JPG");
        library.move_focus(-1);
        assert_eq!(focused_name(&library), "A.JPG");
        library.move_focus(2);
        assert_eq!(focused_name(&library), "C.JPG");
        library.move_focus(5);
        assert_eq!(focused_name(&library), "C.JPG");
    }

    #[test]
    fn rating_and_flagging_apply_to_the_focused_photo() {
        let (_tmp, mut library) = library_of(&THREE);
        library.rate(4, false);
        library.flag(TriageState::Accepted, false);
        let key = library.focused().unwrap().key.clone();
        assert_eq!(library.decisions(&key), (4, TriageState::Accepted));
        assert_eq!(library.import_counts().picks, 1);
    }

    #[test]
    fn advancing_moves_on_after_a_flag() {
        let (_tmp, mut library) = library_of(&THREE);
        library.flag(TriageState::Rejected, true);
        assert_eq!(focused_name(&library), "B.JPG");
    }

    #[test]
    fn decisions_survive_reopening_the_folder() {
        let (tmp, mut library) = library_of(&THREE);
        library.rate(5, false);
        let store = library.store.clone();
        drop(library);
        {
            let mut scan = store.write().unwrap();
            for asset in scan.assets.values_mut() {
                asset.rating = 0;
            }
        }

        let library = Library::new(store, &tmp.path().join("triage.jsonl"));
        let key = library.photos[0].key.clone();
        assert_eq!(library.decisions(&key).0, 5);
    }

    #[test]
    fn flagging_inside_a_filter_lands_on_the_next_photo_without_skipping_one() {
        let (_tmp, mut library) = library_of(&THREE);
        library.set_filter(Filter::Unflagged);
        library.flag(TriageState::Rejected, true);
        assert_eq!(library.visible.len(), 2);
        assert_eq!(focused_name(&library), "B.JPG");
    }

    #[test]
    fn filters_select_by_flag_and_stars() {
        let (_tmp, mut library) = library_of(&THREE);
        library.flag(TriageState::Accepted, false);
        library.jump(1);
        library.rate(3, false);
        library.jump(2);
        library.flag(TriageState::Rejected, false);

        library.set_filter(Filter::Picked);
        assert_eq!(library.visible.len(), 1);
        library.set_filter(Filter::Rejected);
        assert_eq!(focused_name(&library), "C.JPG");
        library.set_filter(Filter::Stars(3));
        assert_eq!(focused_name(&library), "B.JPG");
        library.set_filter(Filter::All);
        assert_eq!(library.visible.len(), 3);
    }

    #[test]
    fn empty_filter_results_are_safe_to_act_on() {
        let (_tmp, mut library) = library_of(&THREE);
        library.set_filter(Filter::Picked);
        assert!(library.focused().is_none());
        library.move_focus(1);
        library.rate(5, true);
        library.flag(TriageState::Rejected, true);
        assert_eq!(library.import_counts().rejects, 0);
    }

    #[test]
    fn counts_follow_picks_and_rejects_instantly() {
        let (_tmp, mut library) = library_of(&THREE);
        let counts = library.import_counts();
        assert_eq!((counts.photos, counts.files, counts.picks), (3, 3, 0));
        assert_eq!(counts.bytes, 3 * b"not a real photo".len() as u64);
        assert_eq!(counts.pending(), 3);

        library.flag(TriageState::Accepted, false);
        library.jump(1);
        library.flag(TriageState::Rejected, false);
        let counts = library.import_counts();
        assert_eq!((counts.picks, counts.rejects, counts.held), (1, 1, 1));
        assert_eq!(counts.pending(), 2);
    }

    #[test]
    fn a_pair_is_one_photo_with_both_files() {
        let (_tmp, mut library) = library_of(&["A.CR2", "A.JPG", "B.JPG"]);
        let counts = library.import_counts();
        assert_eq!((counts.photos, counts.files), (2, 3));
        library.flag(TriageState::Accepted, false);
        assert_eq!(library.files_to_keep(false).len(), 2);
    }

    #[test]
    fn finalize_keeps_picks_and_unflagged_only_when_asked() {
        let (_tmp, mut library) = library_of(&THREE);
        library.flag(TriageState::Accepted, false);
        library.jump(1);
        library.flag(TriageState::Rejected, false);
        assert_eq!(library.files_to_keep(false).len(), 1);
        assert_eq!(library.files_to_keep(true).len(), 2);
    }

    #[test]
    fn flagging_again_clears_the_flag() {
        let (_tmp, mut library) = library_of(&THREE);
        library.flag(TriageState::Accepted, false);
        library.flag(TriageState::Accepted, false);
        assert_eq!(library.import_counts().picks, 0);
    }

    #[test]
    fn flags_and_ratings_apply_to_the_whole_selection() {
        let (_tmp, mut library) = library_of(&THREE);
        library.click(0, false, false);
        library.click(2, false, true);
        assert_eq!(library.selected.len(), 3);
        library.rate(2, false);
        library.flag(TriageState::Accepted, true);
        let counts = library.import_counts();
        assert_eq!((counts.picks, counts.rated), (3, 3));
        // A batch doesn't move the focus on.
        assert_eq!(library.focus, 2);

        library.click(1, true, false);
        assert_eq!(library.selected.len(), 2);
        library.click(1, false, false);
        assert_eq!(library.selected.len(), 1);
        library.select_all();
        assert_eq!(library.photos_to_compare().len(), 3);
        library.clear_selection();
        assert_eq!(library.selected.len(), 1);
    }

    #[test]
    fn arrowing_away_from_a_selection_acts_on_the_photo_on_screen() {
        let (_tmp, mut library) = library_of(&["A.JPG", "B.JPG", "C.JPG", "D.JPG"]);
        library.click(0, false, false);
        library.click(2, false, true);
        library.move_focus(1);
        library.flag(TriageState::Rejected, false);
        assert_eq!(library.import_counts().rejects, 1);
        let last = library.photos[3].key.clone();
        assert_eq!(library.decisions(&last).1, TriageState::Rejected);

        // Shift keeps adding instead.
        library.jump(0);
        library.step(1, true);
        library.step(1, true);
        assert_eq!(library.action_targets(), [0, 1, 2]);
    }

    #[test]
    fn a_photo_hidden_by_the_filter_is_never_flagged() {
        let (_tmp, mut library) = library_of(&THREE);
        library.rate(3, false);
        library.select_all();
        library.set_filter(Filter::Stars(3));
        library.flag(TriageState::Rejected, false);
        assert_eq!(library.import_counts().rejects, 1);
    }

    #[test]
    fn comparing_flags_one_photo_even_with_several_selected() {
        let (_tmp, mut library) = library_of(&THREE);
        library.select_all();
        library.set_filter(Filter::Unflagged);
        library.comparing = Some(1);
        library.flag(TriageState::Rejected, true);
        // It left the filter, but it is still the photo being compared.
        library.rate(2, true);
        let compared = library.photos[1].key.clone();
        assert_eq!(library.decisions(&compared), (2, TriageState::Rejected));
        let counts = library.import_counts();
        assert_eq!((counts.rejects, counts.rated), (1, 1));
        assert_eq!(library.selected.len(), 3);
    }

    #[test]
    fn taking_a_photo_out_of_the_selection_leaves_the_rest_as_the_target() {
        let (_tmp, mut library) = library_of(&THREE);
        library.select_all();
        library.click(1, true, false);
        assert_eq!(library.action_targets(), [0, 2]);
    }

    #[test]
    fn undo_takes_back_flags_ratings_and_develop_in_order_and_redo_returns_them() {
        let (tmp, mut library) = library_of(&THREE);
        library.flag(TriageState::Rejected, true);
        library.select_all();
        library.rate(5, false);
        let photo = library.photos[2].clone();
        let bright = DevelopParams {
            exposure: 2.0,
            ..Default::default()
        };
        library.set_develop_params(&photo, &bright);

        assert_eq!(library.undo(), [2]);
        assert_eq!(library.develop_params(&photo), DevelopParams::default());
        assert_eq!(library.undo().len(), 3);
        assert_eq!(library.import_counts().rated, 0);
        assert_eq!(library.import_counts().rejects, 1);
        assert_eq!(library.undo(), [0]);
        assert_eq!(library.import_counts().rejects, 0);
        // Back on the photo the mistake was made on.
        assert_eq!(library.focus, 0);
        assert!(library.undo().is_empty());

        library.redo();
        library.redo();
        library.redo();
        assert_eq!(library.import_counts().rated, 3);
        assert_eq!(library.develop_params(&photo), bright);
        assert!(library.redo().is_empty());

        // What was undone is also undone on disk.
        library.undo();
        let store = library.store.clone();
        drop(library);
        let reopened = Library::new(store, &tmp.path().join("triage.jsonl"));
        assert_eq!(reopened.develop_params(&photo), DevelopParams::default());
        assert_eq!(reopened.import_counts().rated, 3);
    }

    #[test]
    fn a_new_action_after_undo_drops_the_redo() {
        let (_tmp, mut library) = library_of(&THREE);
        library.rate(1, false);
        library.undo();
        library.rate(2, false);
        assert!(library.redo().is_empty());
        assert_eq!(library.import_counts().rated, 1);
    }

    #[test]
    fn a_key_that_changes_nothing_adds_no_undo_step() {
        let (_tmp, mut library) = library_of(&THREE);
        library.rate(3, false);
        library.rate(3, false);
        library.undo();
        assert_eq!(library.import_counts().rated, 0);
        assert!(library.undo().is_empty());
    }

    #[test]
    fn a_disk_that_does_not_answer_never_holds_up_a_key() {
        let (tmp, mut library) = library_of(&THREE);
        // A pipe with nobody reading it: opening it to write waits forever.
        let log = tmp.path().join("triage.jsonl");
        let made = std::process::Command::new("mkfifo").arg(&log).status();
        assert!(made.unwrap().success());

        let (done, rated) = mpsc::channel();
        std::thread::spawn(move || {
            library.rate(5, true);
            library.flag(TriageState::Rejected, true);
            done.send(library.import_counts()).unwrap();
            // Dropped here, which waits for the reader below.
        });
        let counts = rated
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("a key waited for the disk");
        assert_eq!((counts.rated, counts.rejects), (1, 1));

        // Once the disk answers, both decisions arrive, in one write or two.
        let mut saved = String::new();
        while !saved.contains("Rejected") {
            saved.push_str(&fs::read_to_string(&log).unwrap());
        }
        assert!(saved.contains("\"rating\":5"), "{saved}");
    }

    #[test]
    fn decisions_come_from_a_sidecar_when_there_is_no_record() {
        let (tmp, library) = library_of(&THREE);
        let record = TriageRecord {
            rating: 4,
            state: TriageState::Accepted,
            develop: serde_json::to_value(DevelopParams {
                exposure: 1.0,
                ..Default::default()
            })
            .ok(),
        };
        let known = Known {
            sidecars: HashMap::from([(library.photos[1].key.clone(), record)]),
            ..Default::default()
        };
        let library = Library::with_known(
            library.store.clone(),
            &tmp.path().join("other-triage.jsonl"),
            known,
        );
        let photo = library.photos[1].clone();
        assert_eq!(library.decisions(&photo.key), (4, TriageState::Accepted));
        assert_eq!(library.develop_params(&photo).exposure, 1.0);
        assert_eq!(library.import_counts().picks, 1);
    }

    #[test]
    fn ratings_go_beside_the_files_only_when_they_are_ingots_own_copies() {
        let (tmp, mut library) = library_of(&["A.CR2", "A.JPG"]);
        let sidecar = tmp.path().join("card/A.xmp");
        library.rate(3, false);
        library.sidecars_flushed().recv().unwrap();
        assert!(!sidecar.exists());

        library.sidecars_in_place = true;
        library.rate(4, false);
        library.sidecars_flushed().recv().unwrap();
        assert!(
            fs::read_to_string(sidecar)
                .unwrap()
                .contains("Rating=\"4\"")
        );
    }

    #[test]
    fn comparing_without_a_selection_starts_at_the_focus() {
        let names: Vec<String> = (10..40).map(|n| format!("{n}.JPG")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let (_tmp, mut library) = library_of(&names);
        library.jump(12);
        assert_eq!(library.photos_to_compare(), (12..21).collect::<Vec<_>>());
        library.jump(29);
        assert_eq!(library.photos_to_compare().len(), 9);
        library.select_all();
        assert_eq!(library.photos_to_compare().len(), MAX_COMPARED);
    }

    #[test]
    fn star_filters_work_in_both_directions() {
        let (_tmp, mut library) = library_of(&THREE);
        library.rate(4, false);
        library.set_filter(Filter::StarsDown(2));
        assert_eq!(library.visible.len(), 2);
        library.set_filter(Filter::Stars(3));
        assert_eq!(library.visible.len(), 1);
    }

    #[test]
    fn regrouping_keeps_the_fingerprints_and_a_header_print_never_replaces_a_thumb_print() {
        let (_tmp, mut library) = library_of(&THREE);
        let keys: Vec<_> = library.photos.iter().map(|p| p.key.clone()).collect();
        let flat = |value: u8| vec![value; 16 * 16 * 3];
        let dark = Fingerprint::from_rgb(&flat(10), 16, 16).unwrap();
        let bright = Fingerprint::from_rgb(&flat(240), 16, 16).unwrap();

        library.set_fingerprint(&keys[0], dark, true);
        library.set_fingerprint(&keys[1], dark, true);
        library.set_fingerprint(&keys[2], bright, true);
        assert_eq!(library.clusters().len(), 2);
        assert_eq!(library.clusters()[0], 0..2);

        library.set_sensitivity(100.0);
        assert_eq!(library.fingerprint_count(), 3);
        assert_eq!(library.clusters().len(), 2);

        library.set_fingerprint(&keys[2], dark, false);
        assert_eq!(library.clusters().len(), 2);
        library.set_fingerprint(&keys[2], dark, true);
        assert_eq!(library.clusters().len(), 1);
    }

    #[test]
    fn develop_settings_are_kept_alongside_the_rating() {
        let (_tmp, mut library) = library_of(&THREE);
        let photo = library.focused().unwrap().clone();
        let params = DevelopParams {
            exposure: 1.5,
            ..Default::default()
        };
        library.set_develop_params(&photo, &params);
        library.rate(2, false);

        assert_eq!(library.develop_params(&photo), params);
        assert_eq!(library.decisions(&photo.key).0, 2);
    }

    #[test]
    fn the_source_folder_never_gets_a_sidecar() {
        let (tmp, mut library) = library_of(&THREE);
        library.rate(5, false);
        library.flag(TriageState::Rejected, false);
        let names: Vec<String> = fs::read_dir(tmp.path().join("card"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|name| !name.ends_with(".xmp")),
            "{names:?}"
        );
    }
}

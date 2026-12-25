//! The window: everything drawn, and the background work it starts.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Key, Pos2, Rect, RichText, Sense, Stroke,
    StrokeKind, TextureHandle, TextureOptions, Vec2,
};
use ingot_core::{
    AssetKey, CopyFacts, DEFAULT_SENSITIVITY, DRIVE_ROOT_FOLDER, DateFolders, DriveConfig,
    DriveCredentials, DriveTarget, DuplicateKey, Engine, EngineConfig, ExtensionCase, FileInfo,
    Fingerprint, ImportHandle, ImportHistory, ImportOptions, ImportQueue, LoadEvent, LocalTarget,
    NameTemplate, Organize, PlannedFile, ProofLog, RemovalPlan, ReplicationEvent,
    ReplicationReport, ReplicationTarget, SavedCopy, ScanOptions, Selection, SweepReport, Target,
    TargetId, TargetKind, TriageState, UploadFile, VerifiedReplica, disk_space, execute_removal,
    execute_sweep, leave_shared, plan_import, plan_removal, plan_sweep, planned_relative, preview,
    read_proofs, read_sidecar, sidecar_path, upload_blocking, write_proofs,
};
use ingot_develop::{DevelopParams, PreviewBase, WhiteBalance};

use super::{
    AppPaths,
    export::{ExportForm, ExportItem, ExportScope, SIZES, export_photo},
    images::{ImageCache, Tier, decode_jpeg},
    imports::{ImportEntry, ImportLog},
    library::{Command, Filter, Known, Library, Photo, command_for},
    settings::{Settings, typed_folder},
};

// Colors from docs/design/ingot_v2/styles.css.
const BG: Color32 = Color32::from_rgb(0x0d, 0x0d, 0x0f);
const PANEL: Color32 = Color32::from_rgb(0x16, 0x16, 0x19);
const PANEL_2: Color32 = Color32::from_rgb(0x1b, 0x1b, 0x1f);
const PANEL_3: Color32 = Color32::from_rgb(0x23, 0x23, 0x28);
const STAGE: Color32 = Color32::from_rgb(0x0a, 0x0a, 0x0b);
const LINE: Color32 = Color32::from_rgb(0x2a, 0x2a, 0x30);
const LINE_2: Color32 = Color32::from_rgb(0x34, 0x34, 0x3b);
const ACCENT_2: Color32 = Color32::from_rgb(0x60, 0xa5, 0xfa);
const ACCENT_DIM: Color32 = Color32::from_rgb(0x1e, 0x3a, 0x6b);
const STAR_OFF: Color32 = Color32::from_rgb(0x3a, 0x3a, 0x40);
const INK: Color32 = Color32::from_rgb(0xec, 0xed, 0xf0);
const INK_2: Color32 = Color32::from_rgb(0xa4, 0xa5, 0xad);
const INK_3: Color32 = Color32::from_rgb(0x6c, 0x6d, 0x77);
const ACCENT: Color32 = Color32::from_rgb(0x3b, 0x82, 0xf6);
const ACCEPT: Color32 = Color32::from_rgb(0x34, 0xd3, 0x99);
const REJECT: Color32 = Color32::from_rgb(0xf0, 0x55, 0x6b);
const STAR: Color32 = Color32::from_rgb(0xf5, 0xc4, 0x51);
const CLUSTER_COLORS: [Color32; 6] = [
    ACCENT,
    ACCEPT,
    STAR,
    Color32::from_rgb(0xc0, 0x84, 0xfc),
    Color32::from_rgb(0xfb, 0x92, 0x3c),
    Color32::from_rgb(0x22, 0xd3, 0xee),
];

const PREVIEW_EDGE: usize = 1600;
const DRIVE_TARGET_ID: u32 = 100;
/// The destination, as opposed to a second copy or Google Drive.
const PRIMARY: TargetId = TargetId(1);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum View {
    Grid,
    Clusters,
    Loupe,
    Survey,
    Develop,
}

enum Msg {
    Environment {
        cards: Vec<PathBuf>,
        gdrive: bool,
    },
    /// The folder's names are known. No photo has been opened.
    Listed(Box<Listed>),
    ListingFailed(ListingProblem),
    Load(LoadEvent),
    Hashed(AssetKey, Fingerprint, Vec<u32>, bool),
    Full(AssetKey, Result<egui::ColorImage, String>),
    Base(AssetKey, Result<Arc<PreviewBase>, String>),
    Rendered(AssetKey, Result<Rendered, String>),
    Copy(ReplicationEvent),
    CopyDone(ReplicationReport),
    ExportProgress(usize),
    ExportDone {
        saved: Vec<PathBuf>,
        problems: Vec<String>,
    },
    SweepPlanned {
        paths: Vec<PathBuf>,
        left_in_cloud: usize,
    },
    SweepDone(Result<SweepReport, String>),
    Finalized(FinalizeResult),
    /// Nothing was touched, and it can be tried again.
    FinalizeFailed(String),
    Stopped(FinalizeResult),
    Warning(String),
}

/// What a finalized import did, for the report at the end.
#[derive(Clone, Debug, Default)]
struct FinalizeResult {
    kept_photos: usize,
    trashed: Vec<PathBuf>,
    sidecars_trashed: usize,
    already_there: usize,
    uploaded: usize,
    problems: Vec<String>,
}

/// A folder's listing, ready to show.
struct Listed {
    engine: Arc<Engine>,
    already_imported: HashSet<PathBuf>,
    known: Known,
    /// Every photo is a copy Ingot made, so sidecars may go beside them.
    own_copies: bool,
    /// Set for an import that still waits for Finalize, or why that can't be done now.
    reopened: Option<Result<Reopened, String>>,
    ignored: usize,
    errors: usize,
}

/// Why a folder can't be opened.
enum ListingProblem {
    /// The copies won't fit. Only this can be overruled, because some may already be
    /// there from an earlier try.
    NoSpace {
        why: String,
        source: PathBuf,
        destinations: Vec<PathBuf>,
    },
    Unusable(String),
}

/// What to list.
enum Listing {
    /// A card or folder to import from.
    Import {
        source: PathBuf,
        destinations: Vec<PathBuf>,
        check_space: bool,
        only_new: bool,
    },
    /// A folder to look through, copying nothing.
    Folder(PathBuf),
    /// An earlier import: the copies in its log, or its whole folder if it has none.
    Past { log: PathBuf, import: ImportEntry },
}

/// An earlier import that was closed before Finalize, open again with its saved proofs.
/// The photos on screen are the copies here, not the files on the card.
struct Reopened {
    import: ImportEntry,
    /// Every copy the import made.
    copies: Vec<SavedCopy>,
    /// The ones Finalize may take back: still there, and of a photo that is on screen.
    removable: Vec<VerifiedReplica>,
    /// What to know before Finalize.
    notes: Vec<String>,
    finalizing: bool,
}

impl Reopened {
    /// Runs in the background, since it looks at every copy.
    fn new(
        import: ImportEntry,
        log: &Path,
        copies: Vec<SavedCopy>,
        shown: &HashSet<PathBuf>,
    ) -> Result<Self, String> {
        let primaries = || {
            copies
                .iter()
                .filter(|copy| copy.replica.target() == PRIMARY)
        };
        // Nothing goes that couldn't be seen and chosen first.
        let on_screen: HashSet<&Path> = primaries()
            .filter(|copy| copy.local_path().is_some_and(|path| shown.contains(path)))
            .map(|copy| copy.replica.source())
            .collect();
        let mut removable: Vec<VerifiedReplica> = copies
            .iter()
            .filter(|copy| on_screen.contains(copy.replica.source()))
            .filter(|copy| copy.local_path().is_some_and(Path::exists))
            .map(|copy| copy.replica.clone())
            .collect();
        leave_shared(&mut removable, log).map_err(io_err)?;

        let mut notes = vec![];
        let photos: HashSet<(Option<&Path>, String)> = primaries()
            .map(|copy| {
                let source = copy.replica.source();
                let stem = source.file_stem().unwrap_or_default();
                (source.parent(), stem.to_string_lossy().to_lowercase())
            })
            .collect();
        match import.photos.saturating_sub(photos.len()) {
            0 => {}
            1 => notes.push(
                "1 photo on the card wasn't copied. If you want it, import the card again."
                    .to_string(),
            ),
            many => notes.push(format!(
                "{many} photos on the card weren't copied. If you want them, import the card again."
            )),
        }
        if let Some(second) = &import.second_copy
            && !second.is_dir()
        {
            notes.push(format!(
                "The second copy at {} isn't connected, so everything there stays. To tidy it too, connect it and open this import again first.",
                second.display()
            ));
        }
        Ok(Reopened {
            import,
            copies,
            removable,
            notes,
            finalizing: false,
        })
    }

    /// The files on the card that these copies came from. That is what proofs go by, and
    /// it covers the second copy too.
    fn sources_of(&self, files: &HashSet<PathBuf>) -> HashSet<PathBuf> {
        self.copies
            .iter()
            .filter(|copy| copy.replica.target() == PRIMARY)
            .filter(|copy| copy.local_path().is_some_and(|path| files.contains(path)))
            .map(|copy| copy.replica.source().to_path_buf())
            .collect()
    }
}

/// Everything the end of an import needs, whether it is still running or open again.
struct FinalizeJob {
    copies: Vec<SavedCopy>,
    removable: Vec<VerifiedReplica>,
    /// The files on the card whose copies stay.
    keep: HashSet<PathBuf>,
    kept_photos: usize,
    destination: PathBuf,
    local_targets: usize,
    wants_drive: bool,
    drive: Option<Arc<dyn ReplicationTarget>>,
    log: PathBuf,
    problems: Vec<String>,
}

/// Photos opened where they are, with nothing being copied.
#[derive(Clone, Debug, PartialEq)]
struct Browse {
    title: String,
    /// Set for an earlier import, whose files are Ingot's own copies.
    import: Option<u64>,
}

/// Marks results that matter whichever folder is open.
const ANY_FOLDER: u64 = 0;

/// Sends results from background work to the window. Each carries the number of the
/// folder that was open when the work began, and is dropped if another has opened
/// since. Two cards reuse the same paths, so a late result can't be told apart by path.
#[derive(Clone)]
struct Outbox {
    tx: mpsc::Sender<(u64, Msg)>,
    ctx: egui::Context,
    opened: u64,
}

impl Outbox {
    /// False once the window has gone.
    fn send(&self, message: Msg) -> bool {
        let sent = self.tx.send((self.opened, message)).is_ok();
        self.ctx.request_repaint();
        sent
    }
}

/// Holds one job at most, and a newer one replaces it. A fast slider drag or a held
/// arrow key then never queues up work for photos nobody is looking at any more.
struct Latest<T> {
    job: Mutex<Option<T>>,
    wake: Condvar,
}

impl<T: Send + 'static> Latest<T> {
    /// Starts a thread that runs `work` on the newest job, one at a time.
    fn start(work: impl Fn(T) + Send + 'static) -> Arc<Self> {
        let latest = Arc::new(Latest {
            job: Mutex::new(None),
            wake: Condvar::new(),
        });
        let jobs = Arc::clone(&latest);
        std::thread::spawn(move || {
            loop {
                let next = {
                    let mut job = jobs.job.lock().unwrap_or_else(PoisonError::into_inner);
                    loop {
                        if let Some(next) = job.take() {
                            break next;
                        }
                        job = jobs.wake.wait(job).unwrap_or_else(PoisonError::into_inner);
                    }
                };
                work(next);
            }
        });
        latest
    }

    fn put(&self, job: T) {
        *self.job.lock().unwrap_or_else(PoisonError::into_inner) = Some(job);
        self.wake.notify_one();
    }
}

/// A develop render, ready to show.
struct Rendered {
    image: egui::ColorImage,
    histogram: Histogram,
}

/// Red, green and blue counts.
type Histogram = [Vec<u32>; 3];

struct RenderJob {
    out: Outbox,
    key: AssetKey,
    base: Arc<PreviewBase>,
    params: DevelopParams,
}

/// A photo to read in full: its RAW for develop, or its largest JPEG for 1:1.
struct ReadJob {
    out: Outbox,
    engine: Arc<Engine>,
    photo: Photo,
}

struct HashJob {
    out: Outbox,
    key: AssetKey,
    bytes: Vec<u8>,
    from_thumb: bool,
}

/// An export under way.
struct ExportRun {
    done: usize,
    total: usize,
    cancel: Arc<AtomicBool>,
}

struct ImportForm {
    name: String,
    destination: String,
    subfolder: String,
    organize: usize,
    date_format: String,
    rename: bool,
    template: String,
    custom_text: String,
    start_number: u64,
    extensions: ExtensionCase,
    second_copy: String,
    gdrive: bool,
    only_new: bool,
    error: Option<String>,
}

impl Default for ImportForm {
    fn default() -> Self {
        ImportForm {
            name: default_import_name(),
            destination: String::new(),
            subfolder: String::new(),
            organize: 0,
            date_format: DateFolders::YEAR_DATE.to_string(),
            rename: false,
            template: "{custom}-{seq:4}".to_string(),
            custom_text: String::new(),
            start_number: 1,
            extensions: ExtensionCase::AsIs,
            second_copy: String::new(),
            gdrive: false,
            only_new: true,
            error: None,
        }
    }
}

impl ImportForm {
    fn from_settings(settings: &Settings) -> Self {
        ImportForm {
            destination: settings.destination.clone(),
            second_copy: settings.second_copy.clone(),
            organize: settings.organize,
            date_format: settings.date_format.clone(),
            rename: settings.rename,
            template: settings.template.clone(),
            extensions: settings.extensions.into(),
            gdrive: settings.gdrive,
            only_new: settings.only_new,
            ..Default::default()
        }
    }

    fn options(&self) -> Result<ImportOptions, String> {
        let organize = match self.organize {
            0 => Organize::IntoOneFolder,
            1 => Organize::ByOriginalFolders,
            _ => Organize::ByDate(DateFolders::new(&self.date_format).map_err(|e| e.to_string())?),
        };
        let rename = if self.rename {
            Some(NameTemplate::parse(&self.template).map_err(|e| e.to_string())?)
        } else {
            None
        };
        Ok(ImportOptions {
            subfolder: (!self.subfolder.trim().is_empty())
                .then(|| PathBuf::from(self.subfolder.trim())),
            organize,
            rename,
            custom_text: self.custom_text.clone(),
            start_number: self.start_number,
            extension_case: self.extensions,
            // Nothing has been opened yet to date a file by, so names and folders use
            // the file's own date. Duplicates are handled by the app, which still shows
            // them.
            skip_suspected_duplicates: false,
            use_file_dates: true,
            ..Default::default()
        })
    }
}

#[derive(Default)]
struct CopyProgress {
    bytes: u64,
    failed: usize,
    started: Option<Instant>,
    last_errors: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// Everything is being copied, and the photographer is choosing.
    Copying,
    /// The choice is made: finishing what was chosen and taking back the rest.
    Finalizing,
    Finalized,
    /// Stop was confirmed and the copy is winding down.
    Stopping {
        remove_copies: bool,
    },
    /// Nothing is copying. Culling carries on, and it can be resumed or finalized.
    Stopped,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetType {
    Local,
    Cloud,
}

/// A destination, for the ingest bar and the inspector.
struct TargetInfo {
    id: TargetId,
    name: String,
    kind: TargetType,
}

/// A running import. It starts the moment a source is chosen.
struct Session {
    id: u64,
    name: String,
    queue: Arc<ImportQueue>,
    options: ImportOptions,
    destination: PathBuf,
    next_number: u64,
    /// Saved with each proof. Shared with the thread that writes them.
    facts: Arc<Mutex<HashMap<PathBuf, CopyFacts>>>,
    /// Each file keeps the name and number it was first given, even if it leaves the
    /// queue and comes back.
    planned: HashMap<PathBuf, PlannedFile>,
    targets: Vec<TargetInfo>,
    local_targets: usize,
    primary: Arc<dyn ReplicationTarget>,
    secondaries: Vec<Arc<dyn ReplicationTarget>>,
    /// Only gets files at Finalize, because Ingot never deletes from Drive.
    drive: Option<Arc<dyn ReplicationTarget>>,
    phase: Phase,
    keep: HashSet<PathBuf>,
}

/// The confirmation shown before Stop.
struct StopDialog {
    remove_copies: bool,
}

/// The confirmation shown before Finalize.
struct FinalizeDialog {
    keep_unflagged: bool,
}

/// How Finalize takes copies back. A field so tests don't fill the real Trash.
type Remover = fn(&RemovalPlan<'_>) -> SweepReport;

struct SweepDialog {
    paths: Vec<PathBuf>,
    left_in_cloud: usize,
    planning: bool,
    running: bool,
}

pub struct IngotApp {
    paths: AppPaths,
    settings: Settings,
    tx: mpsc::Sender<(u64, Msg)>,
    rx: mpsc::Receiver<(u64, Msg)>,
    ctx: egui::Context,
    images: ImageCache,
    render: Arc<Latest<RenderJob>>,
    base_loader: Arc<Latest<ReadJob>>,
    full_loader: Arc<Latest<ReadJob>>,

    /// Counts the folders opened, to tell late results of an earlier one apart.
    opened: u64,
    source: Option<PathBuf>,
    /// Set when photos are open without an import running.
    browse: Option<Browse>,
    reopened: Option<Reopened>,
    engine: Option<Arc<Engine>>,
    library: Option<Library>,
    scanning: bool,
    previews_done: bool,
    previews_ready: usize,
    headers_ready: usize,
    headers_done: bool,
    ignored: usize,
    scan_errors: usize,
    status: Option<String>,

    view: View,
    show_panels: bool,
    cell: f32,
    scroll_to_focus: bool,
    columns: usize,
    show_help: bool,
    /// The photos being compared, and the current one, as indexes into the library.
    survey: Vec<usize>,
    survey_focus: usize,
    toast: Option<(String, Instant)>,
    renaming: Option<(u64, String)>,

    zoomed: bool,
    pan: Vec2,
    full: Option<(AssetKey, TextureHandle)>,
    full_loading: Option<AssetKey>,
    full_error: Option<(AssetKey, String)>,
    /// Where to center 1:1 once it has loaded, as a fraction of the image from its
    /// middle.
    zoom_at: Option<Vec2>,

    base: Option<(AssetKey, Arc<PreviewBase>)>,
    base_loading: Option<AssetKey>,
    develop_error: Option<(AssetKey, String)>,
    rendered: Option<(AssetKey, TextureHandle, Histogram)>,
    params: DevelopParams,
    params_for: Option<AssetKey>,
    params_dirty: bool,
    clipboard: Option<DevelopParams>,
    show_before: bool,
    render_requested: bool,

    cards: Vec<PathBuf>,
    suggested_source: Option<PathBuf>,
    gdrive_available: bool,
    import_open: bool,
    imports: ImportLog,
    session: Option<Session>,
    finalize: Option<FinalizeDialog>,
    finalize_result: Option<FinalizeResult>,
    stop_dialog: Option<StopDialog>,
    stop_result: Option<FinalizeResult>,
    /// The photo being looked at, for the loader to pull forward.
    load_focus: Arc<AtomicUsize>,
    engine_config: EngineConfig,
    save_open: bool,
    remover: Remover,
    drive_override: Option<Arc<dyn ReplicationTarget>>,
    hashes: mpsc::Sender<HashJob>,
    form: ImportForm,
    copy: CopyProgress,
    sweep: Option<SweepDialog>,
    /// A source and destinations refused for lack of space. Choosing the same again goes
    /// ahead.
    space_warned: Option<(PathBuf, Vec<PathBuf>)>,

    export_form: Option<ExportForm>,
    export: Option<ExportRun>,
    /// Where the last export went, for "Show in Finder".
    exported_to: Option<PathBuf>,
    quit_dialog: bool,
    quit_confirmed: bool,
    /// Frames left in which focus may still arrive from a press of Tab.
    tab_frames: u8,
    styled: bool,
}

fn io_err(err: impl std::fmt::Display) -> String {
    err.to_string()
}

impl IngotApp {
    pub fn new(ctx: &egui::Context, paths: AppPaths, folder: Option<PathBuf>) -> Self {
        apply_style(ctx);
        let (tx, rx) = mpsc::channel();
        spawn_environment_thread(
            paths.gdrive.clone(),
            Outbox {
                tx: tx.clone(),
                ctx: ctx.clone(),
                opened: ANY_FOLDER,
            },
        );
        let imports = ImportLog::open(paths.imports.clone());
        let settings = Settings::load(&paths.settings);
        let mut app = IngotApp {
            paths,
            tx,
            rx,
            ctx: ctx.clone(),
            images: ImageCache::new(ctx),
            render: Latest::start(|job: RenderJob| {
                let result = job.base.render(&job.params).map_err(io_err);
                let result = result.map(|image| Rendered {
                    histogram: rgb_histogram(&image.rgb),
                    image: egui::ColorImage::from_rgb([image.width, image.height], &image.rgb),
                });
                job.out.send(Msg::Rendered(job.key, result));
            }),
            base_loader: Latest::start(load_base),
            full_loader: Latest::start(load_full),
            opened: ANY_FOLDER + 1,
            source: None,
            browse: None,
            reopened: None,
            engine: None,
            library: None,
            scanning: false,
            previews_done: false,
            previews_ready: 0,
            headers_ready: 0,
            headers_done: false,
            ignored: 0,
            scan_errors: 0,
            status: None,
            view: View::Grid,
            show_panels: true,
            cell: settings.thumbnail_size,
            scroll_to_focus: false,
            columns: 1,
            show_help: false,
            survey: vec![],
            survey_focus: 0,
            toast: None,
            renaming: None,
            zoomed: false,
            pan: Vec2::ZERO,
            full: None,
            full_loading: None,
            full_error: None,
            zoom_at: None,
            base: None,
            base_loading: None,
            develop_error: None,
            rendered: None,
            params: DevelopParams::default(),
            params_for: None,
            params_dirty: false,
            clipboard: None,
            show_before: false,
            render_requested: false,
            cards: vec![],
            suggested_source: None,
            gdrive_available: false,
            import_open: false,
            imports,
            session: None,
            finalize: None,
            finalize_result: None,
            stop_dialog: None,
            stop_result: None,
            load_focus: Arc::new(AtomicUsize::new(0)),
            engine_config: EngineConfig::default(),
            save_open: false,
            remover: execute_removal,
            drive_override: None,
            hashes: spawn_hash_thread(),
            form: ImportForm::from_settings(&settings),
            copy: CopyProgress::default(),
            sweep: None,
            space_warned: None,
            export_form: None,
            export: None,
            exported_to: None,
            quit_dialog: false,
            quit_confirmed: false,
            tab_frames: 0,
            styled: false,
            settings,
        };
        // A folder from the command line is offered as a source. It can't start yet,
        // because the destination comes first.
        app.suggested_source = folder;
        app
    }

    /// For background work on the photos that are open now.
    fn outbox(&self) -> Outbox {
        Outbox {
            tx: self.tx.clone(),
            ctx: self.ctx.clone(),
            opened: self.opened,
        }
    }

    fn say(&mut self, message: impl Into<String>) {
        self.toast = Some((message.into(), Instant::now()));
    }

    /// Saves the choices worth keeping for next time.
    fn remember(&mut self) {
        let mut settings = self.settings.clone();
        settings.destination = self.form.destination.clone();
        settings.second_copy = self.form.second_copy.clone();
        settings.organize = self.form.organize;
        settings.date_format = self.form.date_format.clone();
        settings.rename = self.form.rename;
        settings.template = self.form.template.clone();
        settings.extensions = self.form.extensions.into();
        settings.gdrive = self.form.gdrive;
        settings.only_new = self.form.only_new;
        settings.thumbnail_size = self.cell;
        if let Some(library) = &self.library {
            settings.auto_advance = library.auto_advance;
            settings.sensitivity = library.sensitivity;
        }
        if settings != self.settings {
            if let Err(err) = settings.save(&self.paths.settings) {
                self.status = Some(format!("Could not save your settings: {err}"));
            }
            self.settings = settings;
        }
    }

    /// The source was chosen, which is what starts the import. Needs a destination.
    fn choose_source(&mut self, folder: PathBuf) {
        self.form.error = None;
        match self.check_import(&folder) {
            Err(why) => self.form.error = Some(why),
            Ok(destinations) => {
                if !self.leave_session() {
                    return;
                }
                let check_space = self
                    .space_warned
                    .as_ref()
                    .is_none_or(|(source, to)| *source != folder || *to != destinations);
                self.space_warned = None;
                self.open(
                    Listing::Import {
                        source: folder,
                        destinations,
                        check_space,
                        only_new: self.form.only_new,
                    },
                    None,
                );
            }
        }
    }

    /// Everything that can be known to be wrong before the card is read. Returns the
    /// local folders photos will go to.
    fn check_import(&mut self, source: &Path) -> Result<Vec<PathBuf>, String> {
        if self.form.destination.trim().is_empty() {
            return Err("Choose a destination first.".to_string());
        }
        let home = dirs::home_dir();
        let destination = typed_folder(&self.form.destination, home.as_deref())?;
        self.form.destination = destination.display().to_string();
        let mut destinations = vec![destination];
        if !self.form.second_copy.trim().is_empty() {
            let second = typed_folder(&self.form.second_copy, home.as_deref())?;
            self.form.second_copy = second.display().to_string();
            if is_inside(&second, &destinations[0]) && is_inside(&destinations[0], &second) {
                return Err(
                    "The second copy goes to the same folder as the first. Choose another disk."
                        .to_string(),
                );
            }
            destinations.push(second);
        }
        for folder in &destinations {
            if on_source(folder, source) {
                return Err(format!(
                    "{} is on the card or folder you're importing from. Ingot never writes there, so choose somewhere else.",
                    folder.display()
                ));
            }
        }
        self.form.options()?;
        if self.form.gdrive && self.drive_override.is_none() {
            DriveCredentials::load(&self.paths.gdrive).map_err(|err| {
                format!("Google Drive isn't ready: {err}. Untick it to import without it.")
            })?;
        }
        Ok(destinations)
    }

    /// Opens a folder to look through. Copies nothing and writes nothing to it.
    fn open_folder(&mut self, folder: PathBuf) {
        self.form.error = None;
        if !self.leave_session() {
            return;
        }
        let title = folder.file_name().map_or_else(
            || folder.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        self.open(
            Listing::Folder(folder),
            Some(Browse {
                title,
                import: None,
            }),
        );
    }

    /// Opens the photos of an earlier import.
    fn open_import(&mut self, id: u64) {
        let is_open = self.session.as_ref().is_some_and(|s| s.id == id)
            || self.browse.as_ref().is_some_and(|b| b.import == Some(id));
        if is_open {
            return;
        }
        let Some(entry) = self.imports.entries.iter().find(|entry| entry.id == id) else {
            return;
        };
        let import = entry.clone();
        self.form.error = None;
        if !self.leave_session() {
            return;
        }
        self.open_past(import);
    }

    fn open_past(&mut self, import: ImportEntry) {
        let browse = Browse {
            title: import.name.clone(),
            import: Some(import.id),
        };
        let log = self.imports.proofs_path(import.id);
        self.open(Listing::Past { log, import }, Some(browse));
    }

    /// Lists photos in the background, after letting go of everything about the ones
    /// open before. Images and edits are found by path, and the next card may well have
    /// different photos at the same paths.
    fn open(&mut self, listing: Listing, browse: Option<Browse>) {
        self.flush_params();
        self.remember();
        if let Some(engine) = self.engine.take() {
            engine.stop_loading();
        }
        self.opened += 1;
        self.images.clear();
        self.source = match &listing {
            Listing::Import { source, .. } => Some(source.clone()),
            Listing::Folder(folder) => Some(folder.clone()),
            Listing::Past { .. } => None,
        };
        self.browse = browse;
        self.reopened = None;
        self.library = None;
        self.scanning = true;
        self.previews_done = false;
        self.previews_ready = 0;
        self.headers_ready = 0;
        self.headers_done = false;
        self.ignored = 0;
        self.scan_errors = 0;
        self.view = View::Grid;
        self.status = None;
        self.survey.clear();
        self.zoomed = false;
        self.zoom_at = None;
        self.full = None;
        self.full_loading = None;
        self.full_error = None;
        self.base = None;
        self.base_loading = None;
        self.develop_error = None;
        self.rendered = None;
        self.params = DevelopParams::default();
        self.params_for = None;
        self.show_before = false;
        self.finalize = None;
        self.finalize_result = None;
        self.stop_dialog = None;
        self.stop_result = None;
        self.sweep = None;
        self.save_open = false;
        self.export_form = None;
        self.copy = CopyProgress::default();
        let out = self.outbox();
        let history_path = self.paths.history.clone();
        let config = self.engine_config.clone();
        std::thread::spawn(move || {
            out.send(match list_photos(listing, config, history_path) {
                Ok(listed) => Msg::Listed(Box::new(listed)),
                Err(why) => Msg::ListingFailed(why),
            });
        });
    }

    /// Gives up on a folder and goes back to the first screen, saying why.
    fn close_folder(&mut self, why: Option<String>) {
        self.opened += 1;
        self.scanning = false;
        self.library = None;
        self.browse = None;
        self.reopened = None;
        self.source = None;
        if let Some(engine) = self.engine.take() {
            engine.stop_loading();
        }
        self.form.error = why;
    }

    fn show_listed(&mut self, listed: Listed) {
        self.scanning = false;
        self.ignored = listed.ignored;
        self.scan_errors = listed.errors;
        let mut library = Library::with_known(
            Arc::clone(&listed.engine.scan_response),
            &self.paths.triage,
            listed.known,
        );
        library.mark_already_imported(&listed.already_imported);
        library.auto_advance = self.settings.auto_advance;
        library.set_sensitivity(self.settings.sensitivity);
        library.sidecars_in_place = listed.own_copies;
        match listed.reopened {
            Some(Ok(mut reopened)) => {
                if reopened.import.gdrive
                    && let Err(why) = self.drive_target()
                {
                    reopened.notes.push(format!(
                        "Google Drive isn't ready, so nothing will be uploaded: {why}"
                    ));
                }
                self.reopened = Some(reopened);
            }
            Some(Err(why)) => {
                library.warn(format!("This import can't be finalized right now: {why}"));
            }
            None => {}
        }
        self.library = Some(library);
        self.engine = Some(listed.engine);
        if self.browse.is_none()
            && let Err(why) = self.start_session()
        {
            self.close_folder(Some(why));
            return;
        }
        self.import_open = false;
        self.form.error = None;
        self.start_loading();
    }

    /// Loads headers, then previews, in the grid's order, which is fixed from here on.
    fn start_loading(&mut self) {
        let (Some(engine), Some(library)) = (&self.engine, &self.library) else {
            return;
        };
        let order: Vec<AssetKey> = library
            .photos
            .iter()
            .map(|photo| photo.key.clone())
            .collect();
        self.load_focus = Arc::new(AtomicUsize::new(0));
        let events = engine.start_loading(order, Arc::clone(&self.load_focus));
        let out = self.outbox();
        std::thread::spawn(move || {
            for event in events.iter() {
                if !out.send(Msg::Load(event)) {
                    return;
                }
            }
        });
    }

    /// Whether the current import can be left. Not while files are moving, so a copy
    /// can't be walked away from by accident.
    fn leave_session(&mut self) -> bool {
        let pending = self
            .library
            .as_ref()
            .map_or(0, |library| library.import_counts().pending());
        let finalizing = self
            .session
            .as_ref()
            .is_some_and(|session| session.phase == Phase::Finalizing);
        // Once finalized, files that were not kept no longer count as on their way.
        let copying = self
            .session
            .as_ref()
            .is_some_and(|session| session.phase == Phase::Copying);
        let stopping = self
            .session
            .as_ref()
            .is_some_and(|session| matches!(session.phase, Phase::Stopping { .. }));
        let finalizing = finalizing || self.reopened.as_ref().is_some_and(|r| r.finalizing);
        if finalizing || stopping || (copying && pending > 0) {
            let why = "Finalize this import or wait for it to finish first.".to_string();
            self.say(why.clone());
            self.form.error = Some(why);
            return false;
        }
        if let Some(session) = self.session.take() {
            session.queue.close();
        }
        true
    }

    fn open_launchpad(&mut self) {
        self.form.name = default_import_name();
        self.form.error = None;
        self.import_open = true;
    }

    fn drive_target(&self) -> Result<Arc<dyn ReplicationTarget>, String> {
        if let Some(fake) = &self.drive_override {
            return Ok(Arc::clone(fake));
        }
        let credentials = DriveCredentials::load(&self.paths.gdrive).map_err(io_err)?;
        let id = TargetId(DRIVE_TARGET_ID);
        let target = DriveTarget::new(id, DriveConfig::default(), credentials).map_err(io_err)?;
        Ok(Arc::new(target))
    }

    /// Starts the import, the moment the folder is listed. The copy, the headers and
    /// the previews all start together, and the grid opens.
    fn start_session(&mut self) -> Result<(), String> {
        let destination = self.form.destination.trim().to_string();
        let engine = self.engine.clone().ok_or("The folder is still loading.")?;
        let options = self.form.options()?;
        let local = |id, root: &str| -> Arc<dyn ReplicationTarget> {
            Arc::new(LocalTarget::new(
                TargetId(id),
                Target {
                    root: PathBuf::from(root.trim()),
                    kind: TargetKind::LocalNvme,
                    write_permits: 4,
                },
            ))
        };
        let short_name = |root: &str| {
            Path::new(root.trim())
                .file_name()
                .map_or_else(|| root.to_string(), |n| n.to_string_lossy().into_owned())
        };
        let primary = local(1, &destination);
        let mut targets = vec![TargetInfo {
            id: TargetId(1),
            name: short_name(&destination),
            kind: TargetType::Local,
        }];
        let mut secondaries = vec![];
        if !self.form.second_copy.trim().is_empty() {
            secondaries.push(local(2, &self.form.second_copy));
            targets.push(TargetInfo {
                id: TargetId(2),
                name: short_name(&self.form.second_copy),
                kind: TargetType::Local,
            });
        }
        let local_targets = targets.len();
        let drive: Option<Arc<dyn ReplicationTarget>> = if !self.form.gdrive {
            None
        } else {
            Some(self.drive_target()?)
        };
        if let Some(drive) = &drive {
            targets.push(TargetInfo {
                id: drive.id(),
                name: "Google Drive".to_string(),
                kind: TargetType::Cloud,
            });
        }

        // The history is written at Finalize: it records what was kept.
        let handle = engine.start_session(Arc::clone(&primary), secondaries.clone(), None, vec![]);
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |at| at.as_millis() as u64);
        let name = match self.form.name.trim() {
            "" => default_import_name(),
            name => name.to_string(),
        };
        let photos = self.library.as_ref().map_or(0, |l| l.photos.len());
        if let Err(err) = self.imports.add(ImportEntry {
            id,
            name: name.clone(),
            destination: PathBuf::from(&destination),
            photos,
            finalized: false,
            second_copy: (local_targets > 1).then(|| PathBuf::from(self.form.second_copy.trim())),
            gdrive: drive.is_some(),
        }) {
            self.status = Some(format!("Could not save the import list: {err}"));
        }
        self.session = Some(Session {
            id,
            name,
            queue: Arc::clone(&handle.queue),
            next_number: options.start_number,
            options,
            destination: PathBuf::from(destination),
            facts: Arc::default(),
            planned: HashMap::new(),
            targets,
            local_targets,
            primary,
            secondaries,
            drive,
            phase: Phase::Copying,
            keep: HashSet::new(),
        });
        self.copy = CopyProgress {
            started: Some(Instant::now()),
            ..Default::default()
        };
        if let Some(library) = &mut self.library {
            library.target_count = local_targets;
        }
        let everything: Vec<usize> = self.library.as_ref().map_or(vec![], |library| {
            (0..library.photos.len())
                .filter(|index| {
                    !(self.form.only_new
                        && library
                            .already_imported
                            .contains(&library.photos[*index].key))
                })
                .collect()
        });
        self.queue_photos(&everything);

        self.forward_progress(handle);

        Ok(())
    }

    /// Passes the copy's progress on, and saves each proof as its copy lands. With them an
    /// import closed early, or cut short, can be opened again and finalized.
    fn forward_progress(&self, handle: ImportHandle) {
        let out = self.outbox();
        let saving = self.session.as_ref().map(|session| {
            (
                self.imports.proofs_path(session.id),
                Arc::clone(&session.facts),
            )
        });
        std::thread::spawn(move || {
            let mut warned = false;
            let mut warn = |err: String| {
                if !std::mem::replace(&mut warned, true) {
                    out.send(Msg::Warning(format!(
                        "Finalize this import before closing Ingot. Its copies couldn't be noted for later: {err}"
                    )));
                }
            };
            let mut log = saving.and_then(|(path, facts)| match ProofLog::open(&path) {
                Ok(log) => Some((log, facts)),
                Err(err) => {
                    warn(err.to_string());
                    None
                }
            });
            for event in handle.progress.iter() {
                if let (Some((log, facts)), ReplicationEvent::Verified { replica, .. }) =
                    (&mut log, &event)
                {
                    let facts = facts
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get(replica.source())
                        .cloned()
                        .unwrap_or_default();
                    let copy = SavedCopy {
                        replica: replica.clone(),
                        facts,
                    };
                    if let Err(err) = log.add(&copy) {
                        warn(err.to_string());
                    }
                }
                out.send(Msg::Copy(event));
            }
            out.send(Msg::CopyDone(handle.wait()));
        });
    }

    /// Stop was confirmed. Culling isn't touched: only the copy winds down.
    fn stop_import(&mut self, remove_copies: bool) {
        if let Some(session) = &mut self.session {
            session.queue.stop();
            session.phase = Phase::Stopping { remove_copies };
        }
    }

    /// The copy has stopped. Takes back the copies, if that was chosen.
    fn finish_stop(&mut self, remove_copies: bool) {
        let Some(library) = &self.library else {
            return;
        };
        let flushed = library.sidecars_flushed();
        if remove_copies {
            library_stop_sidecars(self.library.as_mut());
        }
        let Some(library) = &self.library else {
            return;
        };
        let mut replicas = library.replicas.clone();
        let log = self
            .session
            .as_ref()
            .map(|session| self.imports.proofs_path(session.id));
        let remover = self.remover;
        let out = self.outbox();
        std::thread::spawn(move || {
            let _ = flushed.recv();
            let mut result = FinalizeResult::default();
            if remove_copies && let Some(log) = log {
                match leave_shared(&mut replicas, &log) {
                    Ok(()) => take_back(&replicas, &HashSet::new(), remover, &mut result),
                    Err(err) => result
                        .problems
                        .push(format!("No copies were removed: {err}")),
                }
            }
            out.send(Msg::Stopped(result));
        });
    }

    /// Picks up a stopped import: the files not copied yet go back on a new queue, and
    /// each keeps the name it was given. What's already copied isn't read again.
    fn resume_import(&mut self) {
        let Some(engine) = self.engine.clone() else {
            return;
        };
        let handle = {
            let Some(session) = &mut self.session else {
                return;
            };
            let handle = engine.start_session(
                Arc::clone(&session.primary),
                session.secondaries.clone(),
                None,
                vec![],
            );
            session.queue = Arc::clone(&handle.queue);
            session.phase = Phase::Copying;
            handle
        };
        self.copy.started = Some(Instant::now());
        self.copy.bytes = 0;
        self.forward_progress(handle);
        let waiting: Vec<usize> = self.library.as_mut().map_or(vec![], |library| {
            library.sidecar_keep = None;
            (0..library.photos.len())
                .filter(|index| {
                    let key = &library.photos[*index].key;
                    library.decisions(key).1 != TriageState::Rejected
                        && !library.already_imported.contains(key)
                })
                .collect()
        });
        self.queue_photos(&waiting);
    }

    /// Puts photos' files on the copy queue. Uses only what the folder listing already
    /// knows, so it's instant however slow the card is.
    fn queue_photos(&mut self, indexes: &[usize]) {
        let (Some(session), Some(library), Some(source)) =
            (&mut self.session, &mut self.library, &self.source)
        else {
            return;
        };
        let mut wanted = HashSet::new();
        for index in indexes {
            for file in &library.photos[*index].files {
                if !library.is_copied(file) {
                    wanted.insert(file.clone());
                }
            }
        }
        let unplanned: HashSet<PathBuf> = wanted
            .iter()
            .filter(|file| !session.planned.contains_key(*file))
            .cloned()
            .collect();
        if !unplanned.is_empty() {
            let options = ImportOptions {
                start_number: session.next_number,
                selection: Selection {
                    paths: Some(unplanned),
                    ..Default::default()
                },
                ..session.options.clone()
            };
            match plan_import(&library.store, source, &options, None) {
                Ok(plan) => {
                    session.next_number = plan.next_number;
                    let mut facts = session.facts.lock().unwrap_or_else(PoisonError::into_inner);
                    for file in plan.files {
                        facts.insert(
                            file.source.clone(),
                            CopyFacts {
                                modified: file.modified,
                                duplicate_key: Some(file.duplicate_key.clone()),
                                decided_as: library.decided_as(&file.source).cloned(),
                            },
                        );
                        session.planned.insert(file.source.clone(), file);
                    }
                    for failure in plan.failures {
                        self.copy.failed += 1;
                        self.copy.last_errors.push(failure.error.to_string());
                        if let Some(source) = &failure.source {
                            library.record_failure(source);
                        }
                    }
                }
                Err(err) => self.status = Some(err.to_string()),
            }
        }
        for index in indexes {
            for file in library.photos[*index].files.clone() {
                if wanted.contains(&file)
                    && let Some(planned) = session.planned.get(&file)
                {
                    library.clear_failure(&file);
                    session.queue.push(planned.clone());
                }
            }
        }
    }

    /// Flags the current photos and keeps the queue in step.
    fn apply_flag(&mut self, flag: TriageState, advance: bool) {
        let Some(library) = &mut self.library else {
            return;
        };
        let targets = library.action_targets();
        library.flag(flag, advance);
        self.sync_queue(&targets);
    }

    /// Keeps the copy in step with the flags, as the design's "held": a rejected photo
    /// not read yet waits, and comes back if the flag is cleared. Once Finalize is
    /// confirmed the choice is made, and flags no longer change what is copied.
    fn sync_queue(&mut self, changed: &[usize]) {
        let (Some(library), Some(session)) = (&self.library, &self.session) else {
            return;
        };
        if !matches!(session.phase, Phase::Copying | Phase::Stopped) {
            return;
        }
        let copying = session.phase == Phase::Copying;
        let mut requeue = vec![];
        for index in changed {
            let photo = &library.photos[*index];
            if library.decisions(&photo.key).1 == TriageState::Rejected {
                for file in &photo.files {
                    session.queue.remove(file);
                }
            } else if !library.already_imported.contains(&photo.key) {
                requeue.push(*index);
            }
        }
        if copying {
            self.queue_photos(&requeue);
        }
    }

    fn undo(&mut self, redo: bool) {
        self.flush_params();
        let Some(library) = &mut self.library else {
            return;
        };
        let changed = if redo { library.redo() } else { library.undo() };
        if changed.is_empty() {
            self.say(if redo {
                "Nothing to redo"
            } else {
                "Nothing to undo"
            });
            return;
        }
        let what = if redo { "Redone" } else { "Undone" };
        self.say(match changed.len() {
            1 => what.to_string(),
            many => format!("{what} on {many} photos"),
        });
        self.sync_queue(&changed);
        self.reload_params();
    }

    /// The choice is confirmed. Stops queued copies of everything else and lets the
    /// copy finish. The rest happens when it reports in (`finish_finalize`).
    fn confirm_finalize(&mut self, keep_unflagged: bool) {
        if self.reopened.is_some() {
            self.finalize_reopened(keep_unflagged);
            return;
        }
        let stopped = self
            .session
            .as_ref()
            .is_some_and(|session| session.phase == Phase::Stopped);
        if stopped {
            self.resume_import();
        }
        let Some(library) = &mut self.library else {
            return;
        };
        let keep = library.files_to_keep(keep_unflagged);
        library.sidecar_keep = Some(keep.clone());
        let mut missing = vec![];
        for (index, photo) in library.photos.iter().enumerate() {
            let mut chosen_and_missing = false;
            for file in &photo.files {
                if keep.contains(file) {
                    chosen_and_missing |= !library.is_copied(file);
                } else if let Some(session) = &self.session {
                    session.queue.remove(file);
                }
            }
            if chosen_and_missing {
                missing.push(index);
            }
        }
        // Chosen files not copied yet, such as ones flagged rejected earlier.
        self.queue_photos(&missing);
        if let Some(session) = &mut self.session {
            session.keep = keep;
            session.phase = Phase::Finalizing;
            session.queue.close();
        }
    }

    /// Finalizes an import that was closed before. Nothing is left to copy, so this goes
    /// straight to the end.
    fn finalize_reopened(&mut self, keep_unflagged: bool) {
        let (Some(library), Some(reopened)) = (&mut self.library, &mut self.reopened) else {
            return;
        };
        if reopened.finalizing {
            return;
        }
        reopened.finalizing = true;
        let files = library.files_to_keep(keep_unflagged);
        let import = &reopened.import;
        let mut job = FinalizeJob {
            copies: reopened.copies.clone(),
            removable: reopened.removable.clone(),
            keep: reopened.sources_of(&files),
            kept_photos: library.photos_among(&files),
            destination: import.destination.clone(),
            local_targets: 1 + usize::from(import.second_copy.is_some()),
            wants_drive: import.gdrive,
            drive: None,
            log: self.imports.proofs_path(import.id),
            problems: vec![],
        };
        library.sidecar_keep = Some(files);
        if job.wants_drive {
            match self.drive_target() {
                Ok(drive) => job.drive = Some(drive),
                Err(why) => job.problems.push(format!("Nothing was uploaded: {why}")),
            }
        }
        self.run_finalize(job);
    }

    /// The copy has stopped, so an import that is still running can end.
    fn finish_finalize(&mut self, report: ReplicationReport) {
        let (Some(session), Some(library)) = (&self.session, &self.library) else {
            return;
        };
        let keep = session.keep.clone();
        let mut problems = vec![];
        for failure in &report.failures {
            let is_chosen = failure.source.as_ref().is_none_or(|s| keep.contains(s));
            if is_chosen {
                let name = failure
                    .source
                    .as_deref()
                    .and_then(Path::file_name)
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                problems.push(format!("{name}: {}", failure.error));
            }
        }
        // From every run of this import, not just the last: it may have been resumed.
        let replicas = library.replicas.clone();
        let copies = {
            let facts = session.facts.lock().unwrap_or_else(PoisonError::into_inner);
            replicas
                .iter()
                .map(|replica| SavedCopy {
                    replica: replica.clone(),
                    facts: facts.get(replica.source()).cloned().unwrap_or_default(),
                })
                .collect()
        };
        self.run_finalize(FinalizeJob {
            copies,
            removable: replicas,
            kept_photos: library.photos_among(&keep),
            keep,
            destination: session.destination.clone(),
            local_targets: session.local_targets,
            wants_drive: session.drive.is_some(),
            drive: session.drive.clone(),
            log: self.imports.proofs_path(session.id),
            problems,
        });
    }

    /// In the background: takes back what wasn't chosen, sends what was to Google Drive,
    /// and records the result.
    fn run_finalize(&self, job: FinalizeJob) {
        let Some(library) = &self.library else {
            return;
        };
        let flushed = library.sidecars_flushed();
        let history_path = self.paths.history.clone();
        let remover = self.remover;
        let out = self.outbox();
        let (progress_tx, progress) = crossbeam_channel::unbounded();
        {
            let out = out.clone();
            std::thread::spawn(move || {
                for event in progress.iter() {
                    out.send(Msg::Copy(event));
                }
            });
        }
        std::thread::spawn(move || {
            // A sidecar still being written can't reappear after its copy has gone.
            let _ = flushed.recv();
            out.send(match finalize(job, history_path, remover, progress_tx) {
                Ok(result) => Msg::Finalized(result),
                Err(why) => Msg::FinalizeFailed(why),
            });
        });
    }

    /// Queues a photo's fingerprint from an image already in memory.
    fn request_hash(&self, key: &AssetKey, from_thumb: bool) {
        let Some(library) = &self.library else {
            return;
        };
        if !from_thumb && library.has_fingerprint(key) {
            return;
        }
        let bytes = {
            let scan = library.store.read().unwrap_or_else(|e| e.into_inner());
            scan.assets.get(key).and_then(|asset| {
                if from_thumb {
                    asset.image_data.thumb.clone()
                } else {
                    asset.exif_data.thumbnail.clone()
                }
            })
        };
        if let Some(bytes) = bytes {
            let _ = self.hashes.send(HashJob {
                out: self.outbox(),
                key: key.clone(),
                bytes,
                from_thumb,
            });
        }
    }

    fn drain_messages(&mut self) {
        while let Ok((opened, message)) = self.rx.try_recv() {
            if opened != ANY_FOLDER && opened != self.opened {
                continue;
            }
            match message {
                Msg::Environment { cards, gdrive } => {
                    self.cards = cards;
                    self.gdrive_available = gdrive;
                }
                Msg::Listed(listed) => self.show_listed(*listed),
                Msg::ListingFailed(problem) => {
                    let why = match problem {
                        ListingProblem::Unusable(why) => why,
                        ListingProblem::NoSpace {
                            why,
                            source,
                            destinations,
                        } => {
                            self.space_warned = Some((source, destinations));
                            format!("{why} Choose the source again to import anyway.")
                        }
                    };
                    self.close_folder(Some(why));
                }
                Msg::Load(event) => match event {
                    LoadEvent::Header {
                        key,
                        orientation,
                        captured_at,
                    } => {
                        self.headers_ready += 1;
                        if let Some(library) = &mut self.library {
                            library.apply_header(&key, orientation, captured_at);
                        }
                        self.request_hash(&key, false);
                    }
                    LoadEvent::HeadersDone => self.headers_done = true,
                    LoadEvent::Preview(message) => {
                        self.previews_ready += 1;
                        self.request_hash(&message.key, true);
                    }
                    LoadEvent::PreviewsDone => self.previews_done = true,
                },
                Msg::Hashed(key, print, histogram, from_thumb) => {
                    if let Some(library) = &mut self.library {
                        library.set_histogram(&key, histogram);
                        library.set_fingerprint(&key, print, from_thumb);
                    }
                }
                Msg::Full(key, result) => {
                    if self.full_loading.as_ref() == Some(&key) {
                        self.full_loading = None;
                    }
                    match result {
                        Ok(image) => {
                            let max_side = self.ctx.input(|input| input.max_texture_side);
                            let image = fit_texture(image, max_side);
                            let texture =
                                self.ctx.load_texture("full", image, TextureOptions::LINEAR);
                            self.full = Some((key, texture));
                        }
                        Err(err) => self.full_error = Some((key, err)),
                    }
                }
                Msg::Base(key, result) => {
                    if self.base_loading.as_ref() == Some(&key) {
                        self.base_loading = None;
                    }
                    match result {
                        Ok(base) => {
                            self.base = Some((key, base));
                            self.render_requested = true;
                        }
                        Err(err) => self.develop_error = Some((key, err)),
                    }
                }
                Msg::Rendered(key, result) => match result {
                    Ok(Rendered { image, histogram }) => {
                        let texture =
                            self.ctx
                                .load_texture("develop", image, TextureOptions::LINEAR);
                        if self
                            .develop_error
                            .as_ref()
                            .is_some_and(|(at, _)| *at == key)
                        {
                            self.develop_error = None;
                        }
                        self.rendered = Some((key, texture, histogram));
                    }
                    Err(err) => self.develop_error = Some((key, err)),
                },
                Msg::Copy(event) => match event {
                    ReplicationEvent::Verified {
                        size,
                        newly_written,
                        replica,
                        ..
                    } => {
                        if newly_written {
                            self.copy.bytes += size;
                        }
                        if let Some(library) = &mut self.library {
                            library.add_replica(replica);
                        }
                    }
                    ReplicationEvent::Failed { source, error, .. } => {
                        self.copy.failed += 1;
                        if let (Some(library), Some(source)) = (&mut self.library, &source) {
                            library.record_failure(source);
                        }
                        if self.copy.last_errors.len() < 20 {
                            let name = source
                                .as_deref()
                                .and_then(Path::file_name)
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default();
                            self.copy.last_errors.push(format!("{name}: {error}"));
                        }
                    }
                },
                Msg::CopyDone(report) => {
                    let phase = self.session.as_ref().map(|session| session.phase);
                    match phase {
                        Some(Phase::Finalizing) => self.finish_finalize(report),
                        Some(Phase::Stopping { remove_copies }) => self.finish_stop(remove_copies),
                        // A session left behind by New import, once it was done.
                        _ => {}
                    }
                }
                Msg::Stopped(result) => {
                    if let Some(library) = &mut self.library {
                        library.forget_trashed(&result.trashed);
                    }
                    if let Some(session) = &mut self.session {
                        session.phase = Phase::Stopped;
                    }
                    self.stop_result = Some(result);
                }
                Msg::Finalized(result) => {
                    if let Some(library) = &mut self.library {
                        library.forget_trashed(&result.trashed);
                    }
                    let reopened = self.reopened.take().map(|reopened| reopened.import.id);
                    let running = self.session.as_mut().map(|session| {
                        session.phase = Phase::Finalized;
                        session.id
                    });
                    if let Some(id) = running.or(reopened)
                        && let Err(err) = self.imports.update(id, |entry| {
                            entry.photos = result.kept_photos;
                            entry.finalized = true;
                        })
                    {
                        self.status = Some(format!("Could not save the import list: {err}"));
                    }
                    if let Some(id) = reopened {
                        // What was on screen were the copies themselves, and some have gone.
                        let import = self.imports.entries.iter().find(|entry| entry.id == id);
                        match import.cloned() {
                            Some(import) if result.kept_photos > 0 => self.open_past(import),
                            _ => self.close_folder(None),
                        }
                    }
                    self.finalize_result = Some(result);
                }
                Msg::FinalizeFailed(why) => {
                    if let Some(library) = &mut self.library {
                        library.sidecar_keep = None;
                        library.warn(format!("Not finalized, and nothing was removed: {why}"));
                    }
                    if let Some(session) = &mut self.session {
                        session.phase = Phase::Stopped;
                    }
                    if let Some(reopened) = &mut self.reopened {
                        reopened.finalizing = false;
                    }
                    self.say("Not finalized. Nothing was removed.");
                }
                Msg::Warning(why) => {
                    if let Some(library) = &self.library {
                        library.warn(why);
                    }
                }
                Msg::ExportProgress(done) => {
                    if let Some(export) = &mut self.export {
                        export.done = done;
                    }
                }
                Msg::ExportDone { saved, problems } => {
                    self.export = None;
                    let photos = if saved.len() == 1 { "photo" } else { "photos" };
                    self.say(if problems.is_empty() {
                        format!("Exported {} {photos}", saved.len())
                    } else {
                        format!(
                            "Exported {} {photos}, {} failed: {}",
                            saved.len(),
                            problems.len(),
                            problems[0]
                        )
                    });
                    if let Some(library) = &self.library {
                        for problem in problems {
                            library.warn(format!("Export: {problem}"));
                        }
                    }
                    if let Some(last) = saved.last() {
                        self.exported_to = Some(last.clone());
                    }
                }
                Msg::SweepPlanned {
                    paths,
                    left_in_cloud,
                } => {
                    self.sweep = Some(SweepDialog {
                        paths,
                        left_in_cloud,
                        planning: false,
                        running: false,
                    });
                }
                Msg::SweepDone(result) => {
                    self.sweep = None;
                    match result {
                        Ok(report) => {
                            self.status = Some(format!(
                                "{} copies moved to the Trash, {} kept",
                                report.trashed.len(),
                                report.failures.len()
                            ));
                            if let Some(library) = &mut self.library {
                                for (path, why) in &report.failures {
                                    library.warn(format!("{}: {why}", path.display()));
                                }
                                library.forget_trashed(&report.trashed);
                            }
                        }
                        Err(err) => self.status = Some(err),
                    }
                }
            }
        }
    }

    fn modal_open(&self) -> bool {
        self.sweep.is_some()
            || self.finalize.is_some()
            || self.finalize_result.is_some()
            || self.stop_dialog.is_some()
            || self.stop_result.is_some()
            || self.save_open
            || self.export_form.is_some()
            || self.quit_dialog
    }

    /// Whether closing now would cut something short.
    fn is_busy(&self) -> bool {
        let copying = self
            .session
            .as_ref()
            .is_some_and(|session| match session.phase {
                Phase::Finalizing | Phase::Stopping { .. } => true,
                Phase::Copying => self
                    .library
                    .as_ref()
                    .is_some_and(|library| library.import_counts().pending() > 0),
                Phase::Finalized | Phase::Stopped => false,
            });
        let finalizing = self.reopened.as_ref().is_some_and(|r| r.finalizing);
        copying || finalizing || self.export.is_some()
    }

    fn set_view(&mut self, view: View) {
        if view == View::Survey {
            let Some(library) = &self.library else {
                return;
            };
            self.survey = library.photos_to_compare();
            let focused = library.focused_index();
            self.survey_focus = focused
                .filter(|index| self.survey.contains(index))
                .or_else(|| self.survey.first().copied())
                .unwrap_or(0);
            if library.selected.len() > self.survey.len() && self.survey.len() > 1 {
                self.say(format!("Comparing the first {}", self.survey.len()));
            }
        } else if self.view == View::Survey
            && let Some(library) = &mut self.library
        {
            library.comparing = None;
            library.focus_photo(self.survey_focus);
        }
        if view != View::Loupe {
            self.zoomed = false;
        }
        self.view = view;
        self.scroll_to_focus = true;
    }

    /// In the compare view, keys and panels are about the photo in focus there.
    fn sync_compare(&mut self) {
        let comparing =
            (self.view == View::Survey && !self.survey.is_empty()).then_some(self.survey_focus);
        if let Some(library) = &mut self.library {
            library.comparing = comparing;
        }
    }

    /// Arrow keys: through the compared photos, or else through the grid.
    fn step(&mut self, delta: isize, extend: bool) {
        if self.view == View::Survey {
            if let Some(at) = self.survey.iter().position(|i| *i == self.survey_focus) {
                let last = self.survey.len() as isize - 1;
                self.survey_focus = self.survey[(at as isize + delta).clamp(0, last) as usize];
            }
        } else if let Some(library) = &mut self.library {
            library.step(delta, extend);
        }
    }

    fn step_to_end(&mut self, last: bool) {
        if self.view == View::Survey {
            let at = if last {
                self.survey.last()
            } else {
                self.survey.first()
            };
            self.survey_focus = at.copied().unwrap_or(self.survey_focus);
        } else if let Some(library) = &mut self.library {
            library.jump(if last { usize::MAX } else { 0 });
        }
    }

    fn toggle_zoom(&mut self, at: Option<Vec2>) {
        self.zoomed = !self.zoomed;
        self.pan = Vec2::ZERO;
        self.zoom_at = at;
        // Another try, in case the card was out the last time.
        self.full_error = None;
    }

    /// Reads the current photo's develop settings again after something else set them.
    fn reload_params(&mut self) {
        self.params_dirty = false;
        self.params_for = None;
    }

    fn paste_settings(&mut self) {
        let Some(pasted) = self.clipboard else {
            self.say("Copy develop settings first, with Cmd+Shift+C");
            return;
        };
        self.flush_params();
        let Some(library) = &mut self.library else {
            return;
        };
        let targets = library.action_targets();
        library.develop_photos(&targets, &pasted);
        self.reload_params();
        if targets.len() > 1 {
            self.say(format!("Settings pasted to {} photos", targets.len()));
        }
    }

    fn is_grid_view(&self) -> bool {
        matches!(self.view, View::Grid | View::Clusters)
    }

    fn run_command(&mut self, command: Command, shift: bool) {
        self.sync_compare();
        let grid = self.is_grid_view();
        let Some(library) = &mut self.library else {
            return;
        };
        let advance = shift || library.auto_advance;
        let row = if grid { self.columns as isize } else { 1 };
        match command {
            Command::Rate(stars) => library.rate(stars, shift),
            Command::Pick => self.apply_flag(TriageState::Accepted, advance),
            Command::Reject => self.apply_flag(TriageState::Rejected, advance),
            Command::Unflag => self.apply_flag(TriageState::Pending, shift),
            Command::Next => self.step(1, shift),
            Command::Previous => self.step(-1, shift),
            Command::RowDown => self.step(row, shift),
            Command::RowUp => self.step(-row, shift),
            Command::First => self.step_to_end(false),
            Command::Last => self.step_to_end(true),
            Command::Grid => self.set_view(View::Grid),
            Command::Loupe => self.set_view(View::Loupe),
            Command::Develop => self.set_view(View::Develop),
            Command::Clusters => self.set_view(View::Clusters),
            Command::Survey => self.set_view(View::Survey),
            Command::Zoom if self.view == View::Develop => {
                self.say("1:1 isn't in Develop yet. Press E, then Z.");
            }
            Command::Zoom => {
                if self.view != View::Loupe {
                    self.set_view(View::Loupe);
                }
                self.toggle_zoom(None);
            }
            Command::BeforeAfter => {
                self.show_before = !self.show_before;
                self.render_requested = true;
            }
            Command::ToggleAutoAdvance => {
                library.auto_advance = !library.auto_advance;
                let on = library.auto_advance;
                self.say(if on {
                    "Moves on after a flag"
                } else {
                    "Stays on the photo after a flag"
                });
            }
            Command::TogglePanels => self.show_panels = !self.show_panels,
            Command::Import => self.open_launchpad(),
            Command::SelectAll => library.select_all(),
            Command::CopySettings => {
                self.clipboard = Some(self.params);
                self.say("Develop settings copied");
            }
            Command::PasteSettings => self.paste_settings(),
            Command::Undo => self.undo(false),
            Command::Redo => self.undo(true),
            Command::Export => self.open_export(),
            Command::Help => self.show_help = !self.show_help,
            Command::Back => {
                if self.show_help {
                    self.show_help = false;
                } else if self.zoomed {
                    self.zoomed = false;
                } else if grid {
                    library.clear_selection();
                } else {
                    self.set_view(View::Grid);
                }
                return;
            }
        }
        self.scroll_to_focus = true;
        self.sync_compare();
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        // Before anything is open there is nothing to act on.
        if self.library.is_none() || self.import_open || self.modal_open() {
            return;
        }
        self.drop_tab_focus(ctx);
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let pressed: Vec<(Key, egui::Modifiers)> = ctx.input(|input| {
            input
                .events
                .iter()
                .filter_map(|event| match event {
                    egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => Some((*key, *modifiers)),
                    _ => None,
                })
                .collect()
        });
        for (key, modifiers) in pressed {
            if key == Key::Tab {
                self.tab_frames = 2;
            }
            if let Some(command) = command_for(key, modifiers) {
                self.run_command(command, modifiers.shift);
            }
        }
    }

    /// Tab hides the panels here, but egui also uses it to put a button in focus. From
    /// then on egui claims the keyboard, and every culling key would stop working.
    fn drop_tab_focus(&mut self, ctx: &egui::Context) {
        if self.tab_frames > 0
            && let Some(id) = ctx.memory(|memory| memory.focused())
        {
            ctx.memory_mut(|memory| memory.surrender_focus(id));
        }
        self.tab_frames = self.tab_frames.saturating_sub(1);
    }

    /// Loads the focused photo's develop state when focus changes.
    fn sync_develop(&mut self) {
        let Some(photo) = self.library.as_ref().and_then(|l| l.focused().cloned()) else {
            return;
        };
        if self.params_for.as_ref() != Some(&photo.key) {
            self.flush_params();
            if let Some(library) = &self.library {
                self.params = library.develop_params(&photo);
            }
            self.params_for = Some(photo.key.clone());
            self.render_requested = true;
            self.show_before = false;
        }
        if self.view != View::Develop {
            return;
        }
        let have_base = self.base.as_ref().is_some_and(|(key, _)| *key == photo.key);
        let failed = self
            .develop_error
            .as_ref()
            .is_some_and(|(key, _)| *key == photo.key);
        if !have_base && !failed && self.base_loading.as_ref() != Some(&photo.key) {
            self.start_base(&photo);
        }
        if self.render_requested && have_base {
            self.render_requested = false;
            if let Some((_, base)) = &self.base {
                let params = if self.show_before {
                    DevelopParams::default()
                } else {
                    self.params
                };
                self.render.put(RenderJob {
                    out: self.outbox(),
                    key: photo.key.clone(),
                    base: Arc::clone(base),
                    params,
                });
            }
        }
    }

    fn start_base(&mut self, photo: &Photo) {
        let Some(engine) = self.engine.clone() else {
            return;
        };
        if photo.raw.is_none() {
            self.develop_error = Some((
                photo.key.clone(),
                "Only RAW files can be developed. This photo is a JPEG.".to_string(),
            ));
            return;
        }
        self.base_loading = Some(photo.key.clone());
        self.base_loader.put(ReadJob {
            out: self.outbox(),
            engine,
            photo: photo.clone(),
        });
    }

    fn commit_params(&mut self) {
        self.render_requested = true;
        self.params_dirty = true;
    }

    /// Saves slider changes. Called once a drag ends rather than on every tick,
    /// because each save also rewrites the photo's sidecars.
    fn flush_params(&mut self) {
        if !self.params_dirty {
            return;
        }
        self.params_dirty = false;
        let Some(key) = self.params_for.clone() else {
            return;
        };
        if let Some(library) = &mut self.library
            && let Some(photo) = library.photos.iter().find(|p| p.key == key).cloned()
        {
            library.set_develop_params(&photo, &self.params);
        }
    }

    fn request_full(&mut self) {
        let Some(photo) = self.library.as_ref().and_then(|l| l.focused().cloned()) else {
            return;
        };
        let is_this = |key: &AssetKey| *key == photo.key;
        let have = self.full.as_ref().is_some_and(|(key, _)| is_this(key));
        let failed = self
            .full_error
            .as_ref()
            .is_some_and(|(key, _)| is_this(key));
        if have || failed || self.full_loading.as_ref().is_some_and(is_this) {
            return;
        }
        let Some(engine) = self.engine.clone() else {
            return;
        };
        self.full_loading = Some(photo.key.clone());
        self.full_loader.put(ReadJob {
            out: self.outbox(),
            engine,
            photo,
        });
    }

    fn open_export(&mut self) {
        let Some(library) = &self.library else {
            return;
        };
        if self.export.is_some() {
            self.say("An export is still running");
            return;
        }
        if library.photos.is_empty() {
            return;
        }
        let scope = if library.action_targets().len() > 1 {
            ExportScope::Selected
        } else {
            ExportScope::Current
        };
        self.export_form = Some(ExportForm::new(&self.settings, scope));
    }

    /// The photos an export would take, as indexes.
    fn export_targets(&self, scope: ExportScope) -> Vec<usize> {
        let Some(library) = &self.library else {
            return vec![];
        };
        match scope {
            ExportScope::Current => library.focused_index().into_iter().collect(),
            ExportScope::Selected => library.action_targets(),
            ExportScope::Shown => library.visible.clone(),
            ExportScope::Picks => (0..library.photos.len())
                .filter(|index| {
                    library.decisions(&library.photos[*index].key).1 == TriageState::Accepted
                })
                .collect(),
        }
    }

    /// Everything an export needs, so it can run on its own.
    fn export_items(&self, scope: ExportScope) -> Vec<ExportItem> {
        let Some(library) = &self.library else {
            return vec![];
        };
        self.export_targets(scope)
            .into_iter()
            .map(|index| {
                let photo = &library.photos[index];
                ExportItem {
                    name: photo.name.clone(),
                    raw: photo.raw.clone(),
                    jpeg: photo
                        .files
                        .iter()
                        .find(|file| Some(*file) != photo.raw.as_ref())
                        .cloned(),
                    params: library.develop_params(photo),
                }
            })
            .collect()
    }

    /// Exports one photo after another. A full develop already uses every core, and
    /// needs over half a gigabyte.
    fn start_export(&mut self) {
        self.flush_params();
        let (Some(form), Some(engine)) = (self.export_form.clone(), self.engine.clone()) else {
            return;
        };
        let refuse = |app: &mut Self, why: String| {
            if let Some(form) = &mut app.export_form {
                form.error = Some(why);
            }
        };
        let folder = match typed_folder(&form.folder, dirs::home_dir().as_deref()) {
            Ok(folder) => folder,
            Err(why) => return refuse(self, why),
        };
        if self.browse.is_none()
            && let Some(source) = &self.source
            && on_source(&folder, source)
        {
            return refuse(
                self,
                "That folder is on the card. Ingot never writes there, so choose another."
                    .to_string(),
            );
        }
        let items = self.export_items(form.scope);
        if items.is_empty() {
            return refuse(self, "There are no photos to export.".to_string());
        }

        self.settings.export_folder = folder.display().to_string();
        self.settings.export_long_edge = form.long_edge;
        self.settings.export_quality = form.quality;
        if let Err(err) = self.settings.save(&self.paths.settings) {
            self.status = Some(format!("Could not save your settings: {err}"));
        }

        let cancel = Arc::new(AtomicBool::new(false));
        self.export = Some(ExportRun {
            done: 0,
            total: items.len(),
            cancel: Arc::clone(&cancel),
        });
        self.export_form = None;
        // It has its own copies of everything, so opening another folder doesn't end it.
        let out = Outbox {
            opened: ANY_FOLDER,
            ..self.outbox()
        };
        let options = form.options();
        std::thread::spawn(move || {
            let (mut saved, mut problems) = (vec![], vec![]);
            for (index, item) in items.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                match export_photo(item, &folder, options, || engine.card_permit()) {
                    Ok(path) => saved.push(path),
                    Err(why) => problems.push(why),
                }
                out.send(Msg::ExportProgress(index + 1));
            }
            out.send(Msg::ExportDone { saved, problems });
        });
    }

    /// Plans in the background: it reads file state from disk and can be slow.
    fn open_sweep(&mut self) {
        let Some(library) = &self.library else {
            return;
        };
        self.sweep = Some(SweepDialog {
            paths: vec![],
            left_in_cloud: 0,
            planning: true,
            running: false,
        });
        let (store, replicas): (_, Vec<VerifiedReplica>) =
            (Arc::clone(&library.store), library.replicas.clone());
        let out = self.outbox();
        std::thread::spawn(move || {
            let message = match plan_sweep(&store, &replicas) {
                Ok(plan) => Msg::SweepPlanned {
                    paths: plan.paths().iter().map(|p| p.to_path_buf()).collect(),
                    left_in_cloud: plan.left_in_cloud,
                },
                Err(err) => Msg::SweepDone(Err(err.to_string())),
            };
            out.send(message);
        });
    }

    /// Hashes each file again before trashing it, so this never runs on the UI thread.
    fn confirm_sweep(&mut self) {
        let Some(library) = &self.library else {
            return;
        };
        if let Some(dialog) = &mut self.sweep {
            dialog.running = true;
        }
        let (store, replicas): (_, Vec<VerifiedReplica>) =
            (Arc::clone(&library.store), library.replicas.clone());
        let out = self.outbox();
        std::thread::spawn(move || {
            let result = plan_sweep(&store, &replicas)
                .map(|plan| execute_sweep(&plan))
                .map_err(io_err);
            out.send(Msg::SweepDone(result));
        });
    }

    /// Asks before closing in the middle of something. An import that only waits for
    /// Finalize can be closed freely: it can be opened again and finalized then.
    fn handle_close(&mut self, ctx: &egui::Context) {
        if !ctx.input(|input| input.viewport().close_requested()) {
            return;
        }
        if !self.quit_confirmed && self.is_busy() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.quit_dialog = true;
        }
    }

    /// Saves what is still in memory. Waits a little for sidecars, since a slow disk may
    /// still be writing them.
    pub fn shut_down(&mut self) {
        self.flush_params();
        self.remember();
        // Dropping the library finishes saving the ratings.
        if let Some(library) = self.library.take() {
            let _ = library
                .sidecars_flushed()
                .recv_timeout(Duration::from_secs(5));
        }
    }

    /// Draws one frame. Separate from `eframe::App` so tests can run it headless.
    pub fn show(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.ctx = ctx.clone();
        if !self.styled {
            // Here rather than at startup, so it reaches the context really in use.
            apply_style(&ctx);
            self.styled = true;
        }
        self.drain_messages();
        self.images.collect(&ctx);
        self.handle_close(&ctx);
        self.sync_compare();
        self.handle_keys(&ctx);
        if let Some(library) = &self.library
            && let Some(index) = library.focused_index()
        {
            self.load_focus.store(index, Ordering::Relaxed);
        }
        self.sync_develop();
        if self.params_dirty && !ctx.input(|input| input.pointer.any_down()) {
            self.flush_params();
        }
        if self.zoomed && self.view == View::Loupe {
            self.request_full();
        }

        self.top_bar(ui);
        self.ingest_bar(ui);
        if self.library.is_none() {
            self.launchpad_screen(ui);
        } else {
            if self.show_panels {
                self.left_panel(ui);
                self.right_panel(ui);
            }
            self.filmstrip(ui);
            self.stage(ui);
        }
        if self.import_open && self.library.is_some() {
            self.launchpad_overlay(&ctx);
        }
        self.finalize_window(&ctx);
        self.finalize_result_window(&ctx);
        self.stop_window(&ctx);
        self.stop_result_window(&ctx);
        self.save_window(&ctx);
        self.export_window(&ctx);
        self.sweep_window(&ctx);
        self.quit_window(&ctx);
        self.help_window(&ctx);
        self.draw_toast(&ctx);
        self.drop_tab_focus(&ctx);
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let counts = self.library.as_ref().map(Library::import_counts);
        let phase = self.session.as_ref().map(|session| session.phase);
        let mut resume = false;
        egui::Panel::top("top")
            .exact_size(46.0)
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .inner_margin(egui::Margin::symmetric(12, 8)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    let (mark, _) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
                    ui.painter()
                        .rect_filled(mark, CornerRadius::same(5), ACCENT);
                    ui.painter().text(
                        mark.center(),
                        Align2::CENTER_CENTER,
                        "I",
                        FontId::proportional(13.0),
                        Color32::WHITE,
                    );
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.label(RichText::new("IN").strong().color(INK).size(14.0));
                    ui.label(RichText::new("GOT").strong().color(ACCENT_2).size(14.0));
                    ui.spacing_mut().item_spacing.x = 10.0;
                    ui.add_space(10.0);
                    if button(ui, "+  Import", ButtonKind::Primary)
                        .on_hover_text("Cmd+Shift+I")
                        .clicked()
                    {
                        self.open_launchpad();
                    }
                    let open = self.library.is_some();
                    ui.add_enabled_ui(open, |ui| {
                        egui::Frame::new()
                            .fill(PANEL_2)
                            .stroke(Stroke::new(1.0, LINE))
                            .corner_radius(CornerRadius::same(5))
                            .inner_margin(2)
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                for (label, view, key) in [
                                    ("Grid", View::Grid, "G"),
                                    ("Loupe", View::Loupe, "E"),
                                    ("Clusters", View::Clusters, "L"),
                                    ("Develop", View::Develop, "D"),
                                ] {
                                    if ui
                                        .selectable_label(
                                            self.view == view,
                                            RichText::new(label).size(12.0),
                                        )
                                        .on_hover_text(key)
                                        .clicked()
                                    {
                                        self.set_view(view);
                                    }
                                }
                            });
                    });
                    if self.view == View::Survey {
                        ui.label(
                            RichText::new(format!("Comparing {}", self.survey.len()))
                                .color(ACCENT_2),
                        );
                        if ui.small_button("x").on_hover_text("Exit compare").clicked() {
                            self.set_view(View::Grid);
                        }
                    }
                    let narrow = ui.ctx().content_rect().width() < 1180.0;
                    let title = self
                        .session
                        .as_ref()
                        .map(|session| session.name.clone())
                        .or_else(|| self.browse.as_ref().map(|browse| browse.title.clone()));
                    if let Some(title) = title
                        && !narrow
                    {
                        ui.add(
                            egui::Label::new(
                                RichText::new(title).monospace().size(11.5).color(INK_2),
                            )
                            .truncate(),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .button("?")
                            .on_hover_text("Keyboard shortcuts ( / )")
                            .clicked()
                        {
                            self.show_help = true;
                        }
                        let Some(counts) = counts else {
                            return;
                        };
                        let finalizing = match (phase, &self.reopened) {
                            (Some(Phase::Copying | Phase::Stopped), _) => Some(false),
                            (Some(Phase::Finalizing), _) => Some(true),
                            (None, Some(reopened)) => Some(reopened.finalizing),
                            _ => None,
                        };
                        if let Some(finalizing) = finalizing {
                            let enabled = !finalizing;
                            let label = if finalizing {
                                "Finalizing…"
                            } else {
                                "Finalize import"
                            };
                            if ui
                                .add_enabled_ui(enabled, |ui| {
                                    button(ui, label, ButtonKind::Primary)
                                })
                                .inner
                                .on_hover_text(
                                    "Keep your picks, take back the rest, and finish the copy.",
                                )
                                .clicked()
                            {
                                self.finalize = Some(FinalizeDialog {
                                    keep_unflagged: false,
                                });
                            }
                        }
                        match phase {
                            Some(Phase::Copying)
                                if counts.pending() > 0
                                    && button(ui, "Stop import", ButtonKind::Normal)
                                        .on_hover_text("Stop copying. Your photos stay open.")
                                        .clicked() =>
                            {
                                self.stop_dialog = Some(StopDialog {
                                    remove_copies: false,
                                });
                            }
                            Some(Phase::Stopped)
                                if button(ui, "Resume copying", ButtonKind::Normal).clicked() =>
                            {
                                resume = true;
                            }
                            _ => {}
                        }
                        // An import that was opened again has Finalize for this.
                        if self.session.is_some()
                            && ui
                                .add_enabled_ui(counts.rejects > 0, |ui| {
                                    button(
                                        ui,
                                        &format!("Delete rejected  {}", counts.rejects),
                                        ButtonKind::Danger,
                                    )
                                })
                                .inner
                                .clicked()
                        {
                            self.open_sweep();
                        }
                        if button(ui, "Export", ButtonKind::Normal)
                            .on_hover_text("Cmd+Shift+E")
                            .clicked()
                        {
                            self.open_export();
                        }
                        let has_copies = self.session.is_some()
                            || self.library.as_ref().is_some_and(|l| l.sidecars_in_place);
                        if has_copies
                            && !narrow
                            && button(ui, "Save metadata", ButtonKind::Normal).clicked()
                        {
                            self.save_open = true;
                        }
                        // The left panel has these too, and a small window needs the room.
                        if narrow {
                            return;
                        }
                        ui.label(
                            RichText::new(format!("{}", counts.rated))
                                .monospace()
                                .size(11.5)
                                .color(INK_3),
                        );
                        paint_inline_star(ui);
                        ui.label(RichText::new(format!("{}", counts.rejects)).color(REJECT));
                        paint_inline_dot(ui, REJECT);
                        ui.label(RichText::new(format!("{}", counts.picks)).color(ACCEPT));
                        paint_inline_dot(ui, ACCEPT);
                    });
                });
            });
        if resume {
            self.resume_import();
        }
    }

    /// The design's ingest bar: status, then a track per destination.
    fn ingest_bar(&mut self, ui: &mut egui::Ui) {
        let counts = self
            .library
            .as_ref()
            .map(Library::import_counts)
            .unwrap_or_default();
        egui::Panel::bottom("ingest")
            .exact_size(46.0)
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .inner_margin(egui::Margin::symmetric(12, 6)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    let phase = self.session.as_ref().map(|session| session.phase);
                    let reopened = self.reopened.as_ref().map(|r| r.finalizing);
                    let running = reopened == Some(true)
                        || matches!(phase, Some(Phase::Finalizing | Phase::Stopping { .. }))
                        || (phase == Some(Phase::Copying) && counts.pending() > 0);
                    let (dot, _) = ui.allocate_exact_size(Vec2::splat(9.0), Sense::hover());
                    ui.painter().circle_filled(
                        dot.center(),
                        4.0,
                        if running { ACCEPT } else { INK_3 },
                    );
                    let title = match (self.scanning, phase) {
                        (true, _) => "Listing".to_string(),
                        (_, Some(Phase::Finalizing)) => "Finalizing".to_string(),
                        (_, Some(Phase::Finalized)) => "Finalized".to_string(),
                        (_, Some(Phase::Stopping { .. })) => "Stopping".to_string(),
                        (_, Some(Phase::Stopped)) => "Stopped".to_string(),
                        (_, Some(Phase::Copying)) if running => "Ingesting".to_string(),
                        (_, Some(Phase::Copying)) => "Copied, choose and finalize".to_string(),
                        _ if reopened == Some(true) => "Finalizing".to_string(),
                        _ if reopened == Some(false) => {
                            "Not finalized yet, choose and finalize".to_string()
                        }
                        _ => match &self.browse {
                            Some(Browse {
                                import: Some(_), ..
                            }) => "Earlier import".to_string(),
                            Some(_) => "Folder, nothing is copied".to_string(),
                            None => "Ready".to_string(),
                        },
                    };
                    ui.label(RichText::new(title).color(INK).strong().size(12.0));
                    if self.session.is_some() {
                        let copied = if phase == Some(Phase::Finalized) {
                            format!("{} files kept", counts.copied)
                        } else {
                            format!("{}/{}", counts.copied, counts.files)
                        };
                        ui.label(RichText::new(copied).monospace().size(11.0).color(INK_3));
                        ui.separator();
                    }
                    self.target_tracks(ui, counts.files);
                    if self.library.is_some() && !self.previews_done {
                        let loading = if self.headers_done {
                            format!("Previews {}/{}", self.previews_ready, counts.photos)
                        } else {
                            format!("Thumbnails {}/{}", self.headers_ready, counts.photos)
                        };
                        ui.label(RichText::new(loading).color(INK_2).size(11.0));
                    }
                    if self.copy.failed > 0 {
                        let errors = self.copy.last_errors.join("\n");
                        ui.label(
                            RichText::new(format!("{} failed", self.copy.failed)).color(REJECT),
                        )
                        .on_hover_text(errors);
                    }
                    let mut cancel_export = false;
                    if let Some(export) = &self.export {
                        ui.spinner();
                        ui.label(
                            RichText::new(format!("Exporting {}/{}", export.done, export.total))
                                .color(INK)
                                .size(11.0),
                        );
                        cancel_export = ui.small_button("Cancel").clicked();
                        if cancel_export {
                            export.cancel.store(true, Ordering::Relaxed);
                        }
                    } else if let Some(exported) = &self.exported_to
                        && ui
                            .small_button("Show export in Finder")
                            .on_hover_text(exported.display().to_string())
                            .clicked()
                    {
                        show_in_finder(exported);
                    }
                    if cancel_export {
                        self.say("Stopping after this photo");
                    }
                    if let Some(status) = &self.status {
                        ui.label(RichText::new(status).color(INK_2).size(11.0));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if running
                            && let Some(eta) = self.eta_seconds(counts.pending(), counts.copied)
                        {
                            ui.label(
                                RichText::new(format!("ETA {}:{:02}", eta / 60, eta % 60))
                                    .monospace()
                                    .size(11.0)
                                    .color(INK_2),
                            );
                        }
                        if let Some(warning) = self.library.as_ref().and_then(Library::last_warning)
                        {
                            ui.label(RichText::new("Warning").color(STAR))
                                .on_hover_text(warning);
                        }
                        if self.ignored > 0 {
                            ui.label(
                                RichText::new(format!("{} files not imported", self.ignored))
                                    .color(INK_3)
                                    .size(11.0),
                            )
                            .on_hover_text("Videos and other unsupported file types are skipped.");
                        }
                        if self.scan_errors > 0 {
                            ui.label(
                                RichText::new(format!("{} scan errors", self.scan_errors))
                                    .color(REJECT),
                            );
                        }
                        if self.library.is_some() && !self.previews_done {
                            ui.spinner();
                        }
                        if let Some(line) = self.destination_line(counts.files) {
                            ui.add(
                                egui::Label::new(RichText::new(line).color(INK_3).size(10.5))
                                    .truncate(),
                            );
                        }
                    });
                });
            });
    }

    fn target_tracks(&self, ui: &mut egui::Ui, files: usize) {
        let (Some(session), Some(library)) = (&self.session, &self.library) else {
            return;
        };
        for target in &session.targets {
            let done = library.target_done(target.id);
            // What wasn't kept was never meant to arrive.
            let files = if session.phase == Phase::Finalized {
                done
            } else {
                files
            };
            let waiting = target.kind == TargetType::Cloud && session.phase == Phase::Copying;
            ui.label(RichText::new(&target.name).color(INK_2).size(11.0));
            ui.label(
                RichText::new(if waiting {
                    "after Finalize".to_string()
                } else {
                    format!("{done}/{files}")
                })
                .monospace()
                .size(10.5)
                .color(INK_3),
            );
            let (track, _) = ui.allocate_exact_size(Vec2::new(90.0, 4.0), Sense::hover());
            ui.painter()
                .rect_filled(track, CornerRadius::same(2), PANEL_3);
            let fraction = if files == 0 {
                0.0
            } else {
                (done as f32 / files as f32).min(1.0)
            };
            let mut filled = track;
            filled.set_width(track.width() * fraction);
            ui.painter().rect_filled(
                filled,
                CornerRadius::same(2),
                if target.kind == TargetType::Cloud {
                    ACCENT_2
                } else {
                    ACCENT
                },
            );
            ui.add_space(8.0);
        }
    }

    fn eta_seconds(&self, pending: usize, copied: usize) -> Option<u64> {
        let elapsed = self.copy.started?.elapsed().as_secs_f64();
        (copied > 0).then(|| (elapsed / copied as f64 * pending as f64) as u64)
    }

    /// One example path and how many more. Instant, and touches no disk.
    fn destination_line(&self, files: usize) -> Option<String> {
        let session = self.session.as_ref()?;
        let library = self.library.as_ref()?;
        let source = self.source.as_ref()?;
        let photo = library.photos.first()?;
        let file = photo.files.first()?;
        let relative = planned_relative(
            file,
            source,
            &session.options,
            session.options.start_number,
            photo.taken?,
        )
        .ok()?;
        let home = dirs::home_dir();
        Some(destination_summary(
            &session.destination.join(relative),
            files,
            home.as_deref(),
        ))
    }

    /// The first screen, until an import is running.
    fn launchpad_screen(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG))
            .show(ui, |ui| {
                if self.scanning {
                    ui.vertical_centered(|ui| {
                        ui.add_space(ui.available_height() * 0.4);
                        ui.spinner();
                        ui.add_space(8.0);
                        ui.label(RichText::new("Listing photos…").color(INK_2));
                        ui.add_space(8.0);
                        if button(ui, "Cancel", ButtonKind::Normal).clicked() {
                            self.close_folder(None);
                        }
                    });
                    return;
                }
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(30.0);
                        ui.allocate_ui(Vec2::new(860.0_f32.min(ui.available_width()), 0.0), |ui| {
                            self.launchpad_card(ui, false);
                        });
                    });
                });
            });
    }

    fn launchpad_overlay(&mut self, ctx: &egui::Context) {
        let dialog = egui::Modal::new(egui::Id::unique("launchpad")).show(ctx, |ui| {
            ui.set_width(860.0_f32.min(ctx.content_rect().width() - 80.0));
            self.launchpad_card(ui, true);
        });
        if dialog.should_close() {
            self.import_open = false;
        }
    }

    /// The design's launchpad, in the order the import really happens: name and
    /// destination first, and choosing the source is what starts it.
    fn launchpad_card(&mut self, ui: &mut egui::Ui, closable: bool) {
        let mut chosen = None;
        let mut look_through = None;
        let mut reopen = None;
        ui.vertical(|ui| {
            ui.label(RichText::new("New import").size(22.0).color(INK).strong());
            ui.label(
                RichText::new(
                    "Choose where the photos go, then pick the card. Everything starts copying at once and the grid opens, so you can choose images while it runs. Finalize then keeps your picks and takes back the rest.",
                )
                .color(INK_3),
            );
            ui.add_space(12.0);
            ui.columns(2, |columns| {
                let form_ui = &mut columns[0];
                section(form_ui, "1  DESTINATION");
                self.import_form(form_ui);
                let source_ui = &mut columns[1];
                section(source_ui, "2  SOURCE");
                let ready = !self.form.destination.trim().is_empty();
                source_ui.label(
                    RichText::new(if ready {
                        "Choosing a source starts the import."
                    } else {
                        "Choose a destination first."
                    })
                    .color(INK_3)
                    .small(),
                );
                source_ui.add_space(4.0);
                source_ui.add_enabled_ui(ready, |ui| {
                    let mut sources = self.cards.clone();
                    if let Some(suggested) = &self.suggested_source
                        && !sources.contains(suggested)
                    {
                        sources.insert(0, suggested.clone());
                    }
                    for source in sources {
                        if source_row(ui, &source).clicked() {
                            chosen = Some(source);
                        }
                    }
                    if button(ui, "Choose a folder…", ButtonKind::Normal).clicked()
                        && let Some(folder) = rfd::FileDialog::new().pick_folder()
                    {
                        chosen = Some(folder);
                    }
                });
                if let Some(error) = &self.form.error {
                    source_ui.add_space(8.0);
                    source_ui.label(RichText::new(error).color(REJECT));
                }

                source_ui.add_space(18.0);
                section(source_ui, "OR JUST LOOK");
                source_ui.label(
                    RichText::new("Rate, develop and export photos where they are. Nothing is copied.")
                        .color(INK_3)
                        .small(),
                );
                source_ui.add_space(4.0);
                if button(source_ui, "Open a folder…", ButtonKind::Normal).clicked() {
                    look_through = rfd::FileDialog::new().pick_folder();
                }
                if !self.imports.entries.is_empty() {
                    source_ui.add_space(18.0);
                    section(source_ui, "RECENT IMPORTS");
                    for entry in self.imports.entries.iter().rev().take(5) {
                        let row = panel_row(
                            source_ui,
                            false,
                            &entry.name,
                            None,
                            entry.photos.to_string(),
                        );
                        if row
                            .on_hover_text(entry.destination.display().to_string())
                            .clicked()
                        {
                            reopen = Some(entry.id);
                        }
                    }
                }
            });
            if closable {
                ui.add_space(10.0);
                if button(ui, "Close", ButtonKind::Normal).clicked() {
                    self.import_open = false;
                }
            }
        });
        if let Some(source) = chosen {
            self.choose_source(source);
        } else if let Some(folder) = look_through {
            self.open_folder(folder);
        } else if let Some(id) = reopen {
            self.open_import(id);
        }
    }

    fn left_panel(&mut self, ui: &mut egui::Ui) {
        let mut pick_all = false;
        let mut survey = false;
        let renaming = self.renaming.clone();
        let mut new_renaming = None;
        let mut rename_commit: Option<(u64, String)> = None;
        let mut reopen = None;
        let current = self
            .session
            .as_ref()
            .map(|session| session.id)
            .or_else(|| self.browse.as_ref().and_then(|browse| browse.import));
        let total = self.imports.total_photos();
        let entries = self.imports.entries.clone();
        let Some(library) = &mut self.library else {
            return;
        };
        egui::Panel::left("left")
            .exact_size(258.0)
            .frame(egui::Frame::new().fill(PANEL))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        psec_h(ui, "IMPORTS");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add_space(18.0);
                            ui.label(
                                RichText::new(match total {
                                    1 => "1 photo".to_string(),
                                    many => format!("{many} photos"),
                                })
                                .monospace()
                                .size(11.0)
                                .color(INK_3),
                            );
                        });
                    });
                    ui.add_space(4.0);
                    for entry in entries.iter().rev() {
                        if let Some((id, draft)) = &renaming
                            && *id == entry.id
                        {
                            let mut draft = draft.clone();
                            let response = ui.add(
                                egui::TextEdit::singleline(&mut draft)
                                    .desired_width(230.0)
                                    .hint_text("Import name"),
                            );
                            response.request_focus();
                            let done = ui.input(|i| i.key_pressed(Key::Enter))
                                || response.clicked_elsewhere();
                            let cancelled = ui.input(|i| i.key_pressed(Key::Escape));
                            if done {
                                rename_commit = Some((entry.id, draft));
                            } else if cancelled {
                                new_renaming = Some(None);
                            } else {
                                new_renaming = Some(Some((entry.id, draft)));
                            }
                            continue;
                        }
                        let response = panel_row(
                            ui,
                            Some(entry.id) == current,
                            &entry.name,
                            None,
                            entry.photos.to_string(),
                        )
                        .on_hover_text(format!(
                            "{}\n{}Right-click for more",
                            entry.destination.display(),
                            if entry.finalized {
                                "Finalized\n"
                            } else {
                                "Not finalized yet\n"
                            }
                        ));
                        let is_open = Some(entry.id) == current;
                        if response.double_clicked() && is_open {
                            new_renaming = Some(Some((entry.id, entry.name.clone())));
                        } else if response.clicked() && !is_open {
                            reopen = Some(entry.id);
                        }
                        response.context_menu(|ui| {
                            if ui
                                .add_enabled(!is_open, egui::Button::new("Open"))
                                .clicked()
                            {
                                reopen = Some(entry.id);
                                ui.close();
                            }
                            if ui.button("Rename").clicked() {
                                new_renaming = Some(Some((entry.id, entry.name.clone())));
                                ui.close();
                            }
                            if ui.button("Show in Finder").clicked() {
                                show_in_finder(&entry.destination);
                                ui.close();
                            }
                        });
                    }
                    ui.add_space(8.0);

                    if library.selected.len() > 1 && library.comparing.is_none() {
                        ui.horizontal(|ui| {
                            ui.add_space(9.0);
                            ui.label(
                                RichText::new(format!("{} selected", library.selected.len()))
                                    .color(ACCENT_2),
                            );
                            survey = ui.small_button("Compare").clicked();
                            if ui.small_button("Clear").clicked() {
                                library.clear_selection();
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.add_space(9.0);
                            ui.label(
                                RichText::new("P/X flag, 1-5 rate, N compare: applies to all")
                                    .color(INK_3)
                                    .small(),
                            );
                        });
                        ui.add_space(8.0);
                    }

                    psec_h(ui, "FILTER");
                    let [all, picks, unflagged, rejected] = library.filter_counts();
                    let current_filter = library.filter;
                    for (label, filter, dot, count) in [
                        ("All photos", Filter::All, None, all),
                        ("Picks", Filter::Picked, Some(ACCEPT), picks),
                        ("Unflagged", Filter::Unflagged, Some(INK_3), unflagged),
                        ("Rejected", Filter::Rejected, Some(REJECT), rejected),
                    ] {
                        if panel_row(ui, current_filter == filter, label, dot, count.to_string())
                            .clicked()
                        {
                            library.set_filter(filter);
                        }
                    }
                    ui.add_space(6.0);
                    let up = match current_filter {
                        Filter::Stars(stars) => stars,
                        _ => 0,
                    };
                    let down = match current_filter {
                        Filter::StarsDown(stars) => stars,
                        _ => 0,
                    };
                    if let Some(stars) = star_filter_row(ui, up, "& up") {
                        library.set_filter(if stars == up {
                            Filter::All
                        } else {
                            Filter::Stars(stars)
                        });
                    }
                    if let Some(stars) = star_filter_row(ui, down, "& down") {
                        library.set_filter(if stars == down {
                            Filter::All
                        } else {
                            Filter::StarsDown(stars)
                        });
                    }
                    ui.add_space(10.0);
                    psec_h(ui, "CULLING");
                    ui.horizontal(|ui| {
                        ui.add_space(9.0);
                        ui.checkbox(&mut library.auto_advance, "Move on after a flag")
                            .on_hover_text("A");
                    });
                    ui.horizontal(|ui| {
                        ui.add_space(9.0);
                        pick_all = ui
                            .small_button("Pick all shown")
                            .on_hover_text("Marks every photo shown as a pick.")
                            .clicked();
                    });
                    if matches!(self.view, View::Grid | View::Clusters) {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.add_space(9.0);
                            ui.add(
                                egui::Slider::new(&mut self.cell, 110.0..=420.0)
                                    .show_value(false)
                                    .text("Size"),
                            );
                        });
                    }
                });
            });
        if let Some((id, name)) = rename_commit {
            if let Err(err) = self.imports.rename(id, &name) {
                self.status = Some(format!("Could not save the name: {err}"));
            }
            if let Some(session) = &mut self.session
                && session.id == id
                && !name.trim().is_empty()
            {
                session.name = name.trim().to_string();
            }
            self.renaming = None;
        } else if let Some(next) = new_renaming {
            self.renaming = next;
        }
        if pick_all && let Some(library) = &mut self.library {
            let shown = library.visible.clone();
            library.pick(&shown);
            self.sync_queue(&shown);
            self.say(format!(
                "Picked {} photos. Cmd+Z takes it back.",
                shown.len()
            ));
        }
        if survey {
            self.set_view(View::Survey);
        }
        if let Some(id) = reopen {
            self.open_import(id);
        }
    }

    fn right_panel(&mut self, ui: &mut egui::Ui) {
        if self.library.as_ref().and_then(|l| l.focused()).is_none() {
            return;
        }
        let mut changed = false;
        let mut export = false;
        let mut paste = false;
        egui::Panel::right("right")
            .exact_size(296.0)
            .frame(egui::Frame::new().fill(PANEL))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    // In Develop the sliders are what the panel is for, so they come
                    // first and the shooting details go below them.
                    if self.view == View::Develop {
                        self.photo_title(ui);
                        ui.separator();
                        self.histogram(ui);
                        ui.separator();
                        egui::Frame::new().inner_margin(13).show(ui, |ui| {
                            changed = self.develop_controls(ui, &mut export, &mut paste);
                        });
                        ui.separator();
                        self.capture_details(ui);
                    } else {
                        self.photo_title(ui);
                        ui.separator();
                        self.flag_and_rating(ui);
                        ui.separator();
                        self.histogram(ui);
                        ui.separator();
                        self.capture_details(ui);
                        if self.session.is_some() {
                            ui.separator();
                            self.replication(ui);
                        }
                    }
                });
            });
        if changed {
            self.commit_params();
        }
        if export {
            self.open_export();
        }
        if paste {
            self.paste_settings();
        }
    }

    fn photo_title(&self, ui: &mut egui::Ui) {
        let Some(library) = &self.library else {
            return;
        };
        let Some(photo) = library.focused() else {
            return;
        };
        let sizes: Vec<(String, u64)> = {
            let scan = library.store.read().unwrap_or_else(|e| e.into_inner());
            photo
                .files
                .iter()
                .map(|file| {
                    (
                        file.extension()
                            .map(|e| e.to_string_lossy().to_uppercase())
                            .unwrap_or_default(),
                        scan.file_meta.get(file).map_or(0, |meta| meta.size),
                    )
                })
                .collect()
        };

        egui::Frame::new().inner_margin(13).show(ui, |ui| {
            let path = Path::new(&photo.name);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.label(
                    RichText::new(
                        path.file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    )
                    .monospace()
                    .strong()
                    .color(INK),
                );
                if let Some(extension) = path.extension() {
                    ui.label(
                        RichText::new(format!(".{}", extension.to_string_lossy()))
                            .monospace()
                            .color(ACCENT_2),
                    );
                }
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                for (extension, size) in &sizes {
                    pair_tag(ui, extension, *size);
                }
            });
            if let Some(taken) = photo.captured.or(photo.taken) {
                ui.label(
                    RichText::new(format!("Captured {}", taken.format("%Y-%m-%d %H:%M:%S")))
                        .color(INK_3)
                        .size(11.0),
                );
            }
        });
    }

    fn flag_and_rating(&mut self, ui: &mut egui::Ui) {
        let Some(library) = &self.library else {
            return;
        };
        let Some(photo) = library.focused() else {
            return;
        };
        let (rating, state) = library.decisions(&photo.key);
        let selected = library.action_targets().len();
        let mut flag = None;
        let mut rate = None;
        egui::Frame::new().inner_margin(13).show(ui, |ui| {
            ui.horizontal(|ui| {
                section(ui, "FLAG & RATING");
                if selected > 1 {
                    ui.label(
                        RichText::new(format!("{selected} selected"))
                            .monospace()
                            .size(11.0)
                            .color(ACCENT_2),
                    );
                }
            });
            ui.columns(2, |columns| {
                if flag_button(
                    &mut columns[0],
                    "Pick  P",
                    state == TriageState::Accepted,
                    ACCEPT,
                ) {
                    flag = Some(TriageState::Accepted);
                }
                if flag_button(
                    &mut columns[1],
                    "Reject  X",
                    state == TriageState::Rejected,
                    REJECT,
                ) {
                    flag = Some(TriageState::Rejected);
                }
            });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                rate = star_row(ui, rating, 22.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(if rating == 0 {
                            "-/5".to_string()
                        } else {
                            format!("{rating}/5")
                        })
                        .monospace()
                        .size(11.0)
                        .color(INK_3),
                    );
                });
            });
        });
        if let Some(flag) = flag {
            self.apply_flag(flag, false);
        }
        if let (Some(stars), Some(library)) = (rate, &mut self.library) {
            library.rate(if stars == rating { 0 } else { stars }, false);
        }
    }

    /// The photo's own, or in Develop that of the edited picture.
    fn histogram(&self, ui: &mut egui::Ui) {
        let Some(library) = &self.library else {
            return;
        };
        let Some(photo) = library.focused() else {
            return;
        };
        psec_h(ui, "HISTOGRAM");
        let (rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 72.0), Sense::hover());
        let rect = rect.shrink2(Vec2::new(13.0, 6.0));
        let edited = self
            .rendered
            .as_ref()
            .filter(|(key, ..)| self.view == View::Develop && *key == photo.key);
        if let Some((_, _, channels)) = edited {
            for (bins, color) in channels.iter().zip([
                Color32::from_rgb(200, 40, 40),
                Color32::from_rgb(40, 170, 60),
                Color32::from_rgb(50, 90, 220),
            ]) {
                // Added together, so where all three overlap it turns grey.
                paint_histogram(
                    ui.painter(),
                    rect,
                    bins,
                    color.additive().gamma_multiply(0.6),
                );
            }
        } else if let Some(bins) = library.histogram(&photo.key) {
            paint_histogram(ui.painter(), rect, bins, Color32::from_white_alpha(36));
        }
    }

    fn capture_details(&self, ui: &mut egui::Ui) {
        let Some(library) = &self.library else {
            return;
        };
        let Some(photo) = library.focused() else {
            return;
        };
        let capture = library.capture(&photo.key);
        psec_h(ui, "CAPTURE");
        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(13, 4))
            .show(ui, |ui| {
                egui::Grid::new("capture").num_columns(2).show(ui, |ui| {
                    for (label, value) in [
                        ("Camera", &capture.camera),
                        ("Lens", &capture.lens),
                        ("Focal", &capture.focal),
                        ("Aperture", &capture.aperture),
                        ("Shutter", &capture.shutter),
                        ("ISO", &capture.iso),
                        ("Pixels", &capture.pixels),
                    ] {
                        ui.label(RichText::new(label).color(INK_3).size(11.0));
                        ui.label(
                            RichText::new(value.as_deref().unwrap_or("-"))
                                .monospace()
                                .size(11.0)
                                .color(INK),
                        );
                        ui.end_row();
                    }
                });
            });
    }

    fn replication(&self, ui: &mut egui::Ui) {
        let (Some(library), Some(session)) = (&self.library, &self.session) else {
            return;
        };
        let Some(photo) = library.focused() else {
            return;
        };
        let state = library.decisions(&photo.key).1;
        let replication: Vec<(&str, f32, &str, bool)> = session
            .targets
            .iter()
            .map(|target| {
                let done = photo
                    .files
                    .iter()
                    .filter(|file| library.reached(file, target.id))
                    .count();
                let total = photo.files.len().max(1);
                let finished = done >= total;
                let label = if finished {
                    "done"
                } else if session.phase == Phase::Finalized {
                    "not kept"
                } else if target.kind == TargetType::Cloud && session.phase == Phase::Copying {
                    "after Finalize"
                } else if state == TriageState::Rejected {
                    "held"
                } else {
                    "queued"
                };
                (
                    target.name.as_str(),
                    done as f32 / total as f32,
                    label,
                    finished,
                )
            })
            .collect();
        psec_h(ui, "REPLICATION");
        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(13, 4))
            .show(ui, |ui| {
                for (name, fraction, label, finished) in &replication {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(*name).color(INK_2).size(11.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(RichText::new(*label).monospace().size(10.5).color(INK_2));
                        });
                    });
                    let (track, _) = ui
                        .allocate_exact_size(Vec2::new(ui.available_width(), 4.0), Sense::hover());
                    ui.painter()
                        .rect_filled(track, CornerRadius::same(2), PANEL_3);
                    let mut filled = track;
                    filled.set_width(track.width() * fraction);
                    ui.painter().rect_filled(
                        filled,
                        CornerRadius::same(2),
                        if *finished { ACCEPT } else { ACCENT },
                    );
                    ui.add_space(6.0);
                }
            });
    }

    fn develop_controls(&mut self, ui: &mut egui::Ui, export: &mut bool, paste: &mut bool) -> bool {
        let targets = self
            .library
            .as_ref()
            .map_or(0, |library| library.action_targets().len());
        let raw = self
            .library
            .as_ref()
            .and_then(Library::focused)
            .is_some_and(|photo| photo.raw.is_some());
        let can_paste = self.clipboard.is_some();
        let mut copy = false;
        let mut changed = false;
        if !raw {
            ui.label(RichText::new("Only RAW files can be developed.").color(INK_2));
            ui.add_space(6.0);
            *export = button(ui, "Export…", ButtonKind::Normal).clicked();
            return false;
        }
        let params = &mut self.params;
        section(ui, "WHITE BALANCE");
        ui.horizontal(|ui| {
            for (label, balance) in [
                ("As shot", WhiteBalance::Camera),
                ("Daylight", WhiteBalance::Daylight),
            ] {
                if ui
                    .selectable_label(params.white_balance == balance, label)
                    .clicked()
                {
                    params.white_balance = balance;
                    changed = true;
                }
            }
        });
        changed |= slider(ui, "Temp", &mut params.temperature, -100.0..=100.0, 0.0);
        changed |= slider(ui, "Tint", &mut params.tint, -100.0..=100.0, 0.0);
        ui.add_space(8.0);
        section(ui, "TONE");
        changed |= slider(ui, "Exposure", &mut params.exposure, -5.0..=5.0, 0.7);
        changed |= slider(ui, "Contrast", &mut params.contrast, 0.5..=4.0, 1.5);
        changed |= slider(
            ui,
            "Highlights",
            &mut params.highlights,
            -100.0..=100.0,
            0.0,
        );
        changed |= slider(ui, "Shadows", &mut params.shadows, -100.0..=100.0, 0.0);
        changed |= slider(ui, "Whites", &mut params.whites, -100.0..=100.0, 0.0);
        changed |= slider(ui, "Blacks", &mut params.blacks, -100.0..=100.0, 0.0);
        changed |= slider(ui, "Skew", &mut params.skew, -1.0..=1.0, 0.0);
        ui.add_space(8.0);
        section(ui, "PRESENCE");
        changed |= slider(ui, "Vibrance", &mut params.vibrance, -100.0..=100.0, 0.0);
        changed |= slider(
            ui,
            "Saturation",
            &mut params.saturation,
            -100.0..=100.0,
            0.0,
        );
        changed |= slider(ui, "Hue hold", &mut params.hue_preservation, 0.0..=1.0, 1.0);
        ui.add_space(8.0);
        section(ui, "DETAIL");
        changed |= slider(ui, "Sharpening", &mut params.sharpen, 0.0..=2.0, 0.5);
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if button(ui, "Reset", ButtonKind::Normal).clicked() {
                *params = DevelopParams::default();
                changed = true;
            }
            copy = button(ui, "Copy", ButtonKind::Normal)
                .on_hover_text("Copy these settings. Cmd+Shift+C")
                .clicked();
            let label = if targets > 1 {
                format!("Paste to {targets}")
            } else {
                "Paste".to_string()
            };
            *paste = ui
                .add_enabled_ui(can_paste, |ui| button(ui, &label, ButtonKind::Normal))
                .inner
                .on_hover_text("Paste to every selected photo. Cmd+Shift+V")
                .clicked();
            *export = button(ui, "Export…", ButtonKind::Primary).clicked();
        });
        ui.label(
            RichText::new("Double-click a slider to reset it. \\ shows the photo before.")
                .color(INK_3)
                .small(),
        );
        if copy {
            self.clipboard = Some(self.params);
            self.say("Develop settings copied");
        }
        changed
    }

    fn stage(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(STAGE))
            .show(ui, |ui| match self.view {
                View::Grid => self.grid(ui),
                View::Clusters => self.clusters_view(ui),
                View::Survey => self.survey_view(ui),
                View::Loupe => self.loupe(ui),
                View::Develop => self.develop_stage(ui),
            });
    }

    /// The best image ready for a photo, asking for better ones as they become available.
    fn texture_for(&mut self, photo: &Photo, want_preview: bool) -> Option<TextureHandle> {
        let library = self.library.as_ref()?;
        let store = Arc::clone(&library.store);
        let source = |pick: fn(&ingot_core::PhotoAsset) -> Option<&Vec<u8>>| {
            let store = Arc::clone(&store);
            let key = photo.key.clone();
            move || {
                let scan = store.read().unwrap_or_else(|e| e.into_inner());
                let asset = scan.assets.get(&key)?;
                // Read together with the image, or a photo drawn just as its header
                // arrives would stay sideways.
                let orientation = asset.exif_data.orientation.unwrap_or(1);
                Some((pick(asset)?.clone(), orientation))
            }
        };
        let preview = want_preview
            .then(|| {
                self.images.get(
                    &photo.key,
                    Tier::Preview,
                    source(|asset| asset.image_data.preview.as_ref()),
                )
            })
            .flatten();
        if preview.is_some() {
            return preview;
        }
        let grid = self.images.get(
            &photo.key,
            Tier::Grid,
            source(|asset| asset.image_data.thumb.as_ref()),
        );
        if grid.is_some() {
            return grid;
        }
        self.images.get(
            &photo.key,
            Tier::Header,
            source(|asset| asset.exif_data.thumbnail.as_ref()),
        )
    }

    /// Decodes the photos on either side of the one on screen, so the next arrow key
    /// shows a sharp picture at once.
    fn prepare_neighbors(&mut self) {
        let Some(library) = &self.library else {
            return;
        };
        let (focus, store) = (library.focus, Arc::clone(&library.store));
        // Asked for in reverse, because the newest request is decoded first.
        let keys: Vec<AssetKey> = [focus.checked_sub(1), Some(focus + 2), Some(focus + 1)]
            .into_iter()
            .flatten()
            .filter_map(|position| library.visible.get(position))
            .map(|index| library.photos[*index].key.clone())
            .collect();
        for key in keys {
            let _ = self.images.get(&key, Tier::Preview, || {
                let scan = store.read().unwrap_or_else(|e| e.into_inner());
                let asset = scan.assets.get(&key)?;
                let orientation = asset.exif_data.orientation.unwrap_or(1);
                Some((asset.image_data.preview.clone()?, orientation))
            });
        }
    }

    fn grid(&mut self, ui: &mut egui::Ui) {
        let Some(library) = &self.library else {
            return;
        };
        let count = library.visible.len();
        if count == 0 {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("No photos match this filter.").color(INK_3));
            });
            return;
        }
        let spacing = 12.0;
        let width = ui.available_width() - 28.0;
        let columns = (((width + spacing) / (self.cell + spacing)) as usize).max(1);
        self.columns = columns;
        let cell = (width - spacing * (columns - 1) as f32) / columns as f32;
        let row_height = cell * 2.0 / 3.0 + spacing;
        let rows = count.div_ceil(columns);

        ui.add_space(14.0);
        let mut area = egui::ScrollArea::vertical().auto_shrink(false);
        if self.scroll_to_focus {
            let focus_row = library.focus / columns;
            let offset = (focus_row as f32 * row_height + row_height / 2.0
                - ui.available_height() / 2.0)
                .max(0.0);
            area = area.vertical_scroll_offset(offset);
            self.scroll_to_focus = false;
        }
        let mut clicked = None;
        let mut opened = None;
        area.show_rows(ui, row_height - spacing, rows, |ui, range| {
            ui.spacing_mut().item_spacing = Vec2::splat(spacing);
            for row in range {
                ui.horizontal(|ui| {
                    ui.add_space(14.0);
                    for column in 0..columns {
                        let position = row * columns + column;
                        let Some(index) = self
                            .library
                            .as_ref()
                            .and_then(|library| library.visible.get(position).copied())
                        else {
                            break;
                        };
                        let response = self.grid_cell(ui, index, cell, row_height - spacing);
                        if response.double_clicked() {
                            opened = Some(position);
                        } else if response.clicked() {
                            clicked = Some(position);
                        }
                    }
                });
            }
        });
        if let Some(library) = &mut self.library {
            if let Some(position) = clicked {
                let modifiers = ui.input(|input| input.modifiers);
                library.click(position, modifiers.command, modifiers.shift);
            }
            if let Some(position) = opened {
                library.jump(position);
                self.set_view(View::Loupe);
            }
        }
    }

    /// A thumbnail per the design: overlays on the image, with the flag as a chip and
    /// as the border, and a rejected photo dimmed. The image is fitted rather than
    /// cropped as in the design, because a culler has to see the whole frame.
    fn grid_cell(
        &mut self,
        ui: &mut egui::Ui,
        index: usize,
        width: f32,
        height: f32,
    ) -> egui::Response {
        let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
        if !ui.is_rect_visible(rect) {
            return response;
        }
        let Some(library) = &self.library else {
            return response;
        };
        let photo = library.photos[index].clone();
        let focused = library.focused_index() == Some(index);
        let selected = library.selected.contains(&index) && library.selected.len() > 1;
        let imported = library.already_imported.contains(&photo.key);
        let (rating, state) = library.decisions(&photo.key);
        let texture = self.texture_for(&photo, false);

        let painter = ui.painter_at(rect);
        painter.rect_filled(
            rect,
            CornerRadius::same(5),
            Color32::from_rgb(0x1a, 0x1a, 0x1d),
        );
        if let Some(texture) = texture {
            let tint = if state == TriageState::Rejected {
                Color32::from_gray(100)
            } else {
                Color32::WHITE
            };
            draw_fit(&painter, &texture, rect.shrink(2.0), tint);
        } else if library_error(self.library.as_ref(), &photo.key) {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "Can't show this file",
                FontId::proportional(11.0),
                INK_3,
            );
        }
        if width >= 90.0 && photo.raw.is_some() {
            let label = if photo.has_jpeg { "RAW+JPG" } else { "RAW" };
            let badge = Rect::from_min_size(
                rect.min + Vec2::splat(7.0),
                Vec2::new(if photo.has_jpeg { 52.0 } else { 30.0 }, 15.0),
            );
            painter.rect_filled(badge, CornerRadius::same(4), Color32::from_black_alpha(170));
            painter.text(
                badge.center(),
                Align2::CENTER_CENTER,
                label,
                FontId::monospace(9.0),
                Color32::from_rgb(0xd6, 0xd7, 0xdb),
            );
        }
        let chip = Rect::from_center_size(
            Pos2::new(rect.max.x - 16.0, rect.min.y + 16.0),
            Vec2::splat(18.0),
        );
        match state {
            TriageState::Accepted => paint_flag_chip(&painter, chip, true),
            TriageState::Rejected => paint_flag_chip(&painter, chip, false),
            TriageState::Pending => {}
        }
        let band = Rect::from_min_max(Pos2::new(rect.min.x, rect.max.y - 22.0), rect.max);
        painter.rect_filled(band, CornerRadius::same(5), Color32::from_black_alpha(150));
        let stem = Path::new(&photo.name)
            .file_stem()
            .map_or_else(|| photo.name.clone(), |s| s.to_string_lossy().into_owned());
        painter.text(
            Pos2::new(rect.min.x + 7.0, rect.max.y - 11.0),
            Align2::LEFT_CENTER,
            if imported {
                format!("{stem}  imported")
            } else {
                stem
            },
            FontId::monospace(10.0),
            Color32::from_rgb(0xe7, 0xe7, 0xea),
        );
        if self
            .library
            .as_ref()
            .is_some_and(|library| library.is_developed(index))
        {
            // Three little sliders: this photo has develop settings.
            for (line, knob) in [(0.0, 0.7), (1.0, 0.3), (2.0, 0.55)] {
                let left = Pos2::new(rect.max.x - 20.0, rect.max.y - 34.0 + line * 4.0);
                painter.line_segment([left, left + Vec2::new(11.0, 0.0)], Stroke::new(1.0, INK));
                painter.circle_filled(left + Vec2::new(11.0 * knob, 0.0), 1.6, ACCENT_2);
            }
        }
        for star in 0..rating {
            let center = Pos2::new(rect.max.x - 11.0 - star as f32 * 12.0, rect.max.y - 11.0);
            paint_star(&painter, center, 5.5, STAR);
        }
        let border = if selected {
            Some((ACCENT, 2.0))
        } else if focused {
            Some((ACCENT_2, 2.0))
        } else if state == TriageState::Accepted {
            Some((ACCEPT, 2.0))
        } else {
            None
        };
        if let Some((color, thickness)) = border {
            painter.rect_stroke(
                rect,
                CornerRadius::same(5),
                Stroke::new(thickness, color),
                StrokeKind::Inside,
            );
        }
        response
    }

    /// Compare: the chosen photos side by side, each with its own flag and rating.
    fn survey_view(&mut self, ui: &mut egui::Ui) {
        let compared = self.survey.clone();
        if compared.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new(
                        "Select photos in the grid with Cmd-click or Shift-click, then press N.",
                    )
                    .color(INK_3),
                );
            });
            return;
        }
        let columns = (compared.len() as f32).sqrt().ceil() as usize;
        let rows = compared.len().div_ceil(columns);
        let area = ui.available_rect_before_wrap().shrink(6.0);
        let cell = Vec2::new(area.width() / columns as f32, area.height() / rows as f32);
        let mut focus_on = None;
        let mut flag = None;
        let mut rate = None;
        for (slot, index) in compared.iter().enumerate() {
            let Some(photo) = self
                .library
                .as_ref()
                .and_then(|library| library.photos.get(*index).cloned())
            else {
                continue;
            };
            let at = area.min
                + Vec2::new(
                    (slot % columns) as f32 * cell.x,
                    (slot / columns) as f32 * cell.y,
                );
            let rect = Rect::from_min_size(at, cell).shrink(4.0);
            let focused = self.survey_focus == *index;
            let (rating, state) = self
                .library
                .as_ref()
                .map_or((0, TriageState::Pending), |l| l.decisions(&photo.key));
            let texture = self.texture_for(&photo, true);
            let response = ui.interact(rect, ui.scope_id().with(("survey", slot)), Sense::click());
            if response.clicked() {
                focus_on = Some(*index);
            }
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, CornerRadius::same(5), PANEL_2);
            let image = Rect::from_min_max(rect.min, rect.max - Vec2::new(0.0, 30.0));
            if let Some(texture) = texture {
                let tint = if state == TriageState::Rejected {
                    Color32::from_gray(100)
                } else {
                    Color32::WHITE
                };
                draw_fit(&painter, &texture, image.shrink(3.0), tint);
            }
            if state != TriageState::Pending {
                paint_flag_chip(
                    &painter,
                    Rect::from_min_size(image.min + Vec2::splat(7.0), Vec2::splat(18.0)),
                    state == TriageState::Accepted,
                );
            }
            if focused {
                painter.rect_stroke(
                    rect,
                    CornerRadius::same(5),
                    Stroke::new(2.0, ACCENT_2),
                    StrokeKind::Inside,
                );
            }
            let bar = Rect::from_min_max(Pos2::new(rect.min.x + 8.0, image.max.y), rect.max);
            ui.scope_builder(egui::UiBuilder::new().max_rect(bar), |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(
                        RichText::new(&photo.name)
                            .monospace()
                            .size(11.0)
                            .color(INK_2),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(6.0);
                        let row = ui.allocate_ui_with_layout(
                            Vec2::new(86.0, 22.0),
                            // The bar fills from the right, which would mirror the stars.
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| star_row(ui, rating, 15.0),
                        );
                        if let Some(stars) = row.inner {
                            rate = Some((*index, if stars == rating { 0 } else { stars }));
                        }
                        if ui.small_button(RichText::new("P").color(ACCEPT)).clicked() {
                            flag = Some((*index, TriageState::Accepted));
                        }
                        if ui.small_button(RichText::new("X").color(REJECT)).clicked() {
                            flag = Some((*index, TriageState::Rejected));
                        }
                    });
                });
            });
        }
        if let Some(index) = focus_on
            .or(flag.map(|(index, _)| index))
            .or(rate.map(|(index, _)| index))
        {
            self.survey_focus = index;
            self.sync_compare();
        }
        if let Some((_, flag)) = flag {
            self.apply_flag(flag, false);
        }
        if let Some((_, stars)) = rate
            && let Some(library) = &mut self.library
        {
            library.rate(stars, false);
        }
    }

    /// Groups of similar photos, with the sensitivity slider. Positions are the same
    /// as in the grid because groups run in capture order, so all the culling keys and
    /// the rest of the app behave identically here.
    fn clusters_view(&mut self, ui: &mut egui::Ui) {
        let Some(library) = &mut self.library else {
            return;
        };
        let mut sensitivity = library.sensitivity;
        let ranges = library.clusters().to_vec();
        let hashed = library.fingerprint_count();
        let total_photos = library.photos.len();
        let groups: Vec<std::ops::Range<usize>> = ranges
            .iter()
            .map(|range| {
                let start = library.visible.partition_point(|i| *i < range.start);
                let end = library.visible.partition_point(|i| *i < range.end);
                start..end
            })
            .filter(|group| !group.is_empty())
            .collect();
        let visible = library.visible.len();
        let focus = library.focus;

        egui::Frame::new()
            .fill(PANEL_2)
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{} groups", groups.len()))
                            .color(INK)
                            .strong(),
                    );
                    ui.label(RichText::new(format!("from {visible} photos")).color(INK_3));
                    if hashed < total_photos {
                        ui.label(
                            RichText::new(format!("{hashed} of {total_photos} analyzed"))
                                .color(INK_3)
                                .small(),
                        );
                    }
                    ui.separator();
                    ui.label(RichText::new("Sensitivity").color(INK_2));
                    ui.label(RichText::new("scene only").color(INK_3).small());
                    let response = ui.add(
                        egui::Slider::new(&mut sensitivity, 0.0..=100.0)
                            .show_value(false)
                            .trailing_fill(true),
                    );
                    ui.label(RichText::new("+ subject position").color(INK_3).small());
                    ui.label(RichText::new(format!("{sensitivity:.0}")).color(ACCENT));
                    if response.double_clicked() {
                        sensitivity = DEFAULT_SENSITIVITY;
                    }
                });
            });
        if let Some(library) = &mut self.library
            && library.sensitivity != sensitivity
        {
            library.set_sensitivity(sensitivity);
        }
        if groups.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("No photos match this filter.").color(INK_3));
            });
            return;
        }

        let spacing = 12.0;
        let header = 30.0;
        let width = ui.available_width() - 28.0;
        let columns = (((width + spacing) / (self.cell + spacing)) as usize).max(1);
        self.columns = columns;
        let cell = (width - spacing * (columns - 1) as f32) / columns as f32;
        let row_height = cell * 2.0 / 3.0 + spacing;

        // Where each group starts, so only what is on screen gets drawn.
        let mut tops = Vec::with_capacity(groups.len());
        let mut total = 0.0;
        for group in &groups {
            tops.push(total);
            total += header + group.len().div_ceil(columns) as f32 * row_height + spacing;
        }

        let mut area = egui::ScrollArea::vertical().auto_shrink(false);
        if self.scroll_to_focus {
            if let Some(index) = groups.iter().position(|group| group.contains(&focus)) {
                let row = (focus - groups[index].start) / columns;
                let y = tops[index] + header + row as f32 * row_height;
                area = area.vertical_scroll_offset(
                    (y + row_height / 2.0 - ui.available_height() / 2.0).max(0.0),
                );
            }
            self.scroll_to_focus = false;
        }

        let (mut clicked, mut opened) = (None, None);
        area.show_viewport(ui, |ui, viewport| {
            let origin = ui.max_rect().min;
            ui.allocate_rect(
                Rect::from_min_size(origin, Vec2::new(width, total)),
                Sense::hover(),
            );
            ui.spacing_mut().item_spacing = Vec2::splat(spacing);
            for (number, group) in groups.iter().enumerate() {
                let top = tops[number];
                let height = header + group.len().div_ceil(columns) as f32 * row_height;
                if top > viewport.max.y || top + height < viewport.min.y {
                    continue;
                }
                self.cluster_header(ui, origin + Vec2::new(14.0, top), width, number, group);
                let rows = group.len().div_ceil(columns);
                for row in 0..rows {
                    let y = top + header + row as f32 * row_height;
                    if y > viewport.max.y || y + row_height < viewport.min.y {
                        continue;
                    }
                    let rect = Rect::from_min_size(
                        origin + Vec2::new(14.0, y),
                        Vec2::new(width, row_height),
                    );
                    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                        ui.horizontal(|ui| {
                            for column in 0..columns {
                                let position = group.start + row * columns + column;
                                if position >= group.end {
                                    break;
                                }
                                let Some(index) = self
                                    .library
                                    .as_ref()
                                    .and_then(|library| library.visible.get(position).copied())
                                else {
                                    break;
                                };
                                let response =
                                    self.grid_cell(ui, index, cell, row_height - spacing);
                                if response.double_clicked() {
                                    opened = Some(position);
                                } else if response.clicked() {
                                    clicked = Some(position);
                                }
                            }
                        });
                    });
                }
            }
        });
        if let Some(library) = &mut self.library {
            if let Some(position) = clicked {
                let modifiers = ui.input(|input| input.modifiers);
                library.click(position, modifiers.command, modifiers.shift);
            }
            if let Some(position) = opened {
                library.jump(position);
                self.set_view(View::Loupe);
            }
        }
    }

    fn cluster_header(
        &self,
        ui: &egui::Ui,
        top_left: Pos2,
        width: f32,
        number: usize,
        group: &std::ops::Range<usize>,
    ) {
        let Some(library) = &self.library else {
            return;
        };
        let first = &library.photos[library.visible[group.start]];
        let picks = group
            .clone()
            .filter(|position| {
                let photo = &library.photos[library.visible[*position]];
                library.decisions(&photo.key).1 == TriageState::Accepted
            })
            .count();
        let when = first
            .captured
            .or(first.taken)
            .map(|taken| taken.format("%H:%M:%S").to_string())
            .unwrap_or_default();
        let painter = ui.painter();
        let y = top_left.y + 14.0;
        painter.circle_filled(
            Pos2::new(top_left.x + 6.0, y),
            5.0,
            CLUSTER_COLORS[number % CLUSTER_COLORS.len()],
        );
        painter.text(
            Pos2::new(top_left.x + 18.0, y),
            Align2::LEFT_CENTER,
            format!("{when}  {}", first.name),
            FontId::proportional(13.0),
            INK,
        );
        painter.text(
            Pos2::new(top_left.x + width - 8.0, y),
            Align2::RIGHT_CENTER,
            format!(
                "{} {}   {picks} {}",
                group.len(),
                if group.len() == 1 { "frame" } else { "frames" },
                if picks == 1 { "pick" } else { "picks" },
            ),
            FontId::proportional(11.0),
            INK_3,
        );
    }

    fn loupe(&mut self, ui: &mut egui::Ui) {
        let Some(photo) = self.library.as_ref().and_then(|l| l.focused().cloned()) else {
            return;
        };
        let (rect, response) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        let mut double_clicked_at = None;

        let full = self
            .full
            .as_ref()
            .filter(|(key, _)| self.zoomed && *key == photo.key)
            .map(|(_, texture)| texture.clone());
        if let Some(texture) = full {
            if response.dragged() {
                self.pan += response.drag_delta();
            }
            let size = texture.size_vec2() / ui.ctx().pixels_per_point();
            if let Some(at) = self.zoom_at.take() {
                self.pan = -at * size;
            }
            let max_pan = ((size - rect.size()) / 2.0).max(Vec2::ZERO);
            self.pan = self.pan.clamp(-max_pan, max_pan);
            let image = Rect::from_center_size(rect.center() + self.pan, size);
            painter.image(
                texture.id(),
                image,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
        } else {
            self.prepare_neighbors();
            let area = rect.shrink(8.0);
            let texture = self.texture_for(&photo, true);
            if let Some(texture) = &texture {
                draw_fit(&painter, texture, area, Color32::WHITE);
            }
            if response.double_clicked()
                && let Some(at) = response.interact_pointer_pos()
                && let Some(texture) = &texture
            {
                // What was clicked ends up in the middle, as far as the edges allow.
                let shown = fitted(texture, area).size();
                let limit = Vec2::splat(0.5);
                double_clicked_at = Some(((at - area.center()) / shown).clamp(-limit, limit));
            }
            let error = self
                .full_error
                .as_ref()
                .filter(|(key, _)| self.zoomed && *key == photo.key)
                .map(|(_, error)| format!("Could not load 1:1: {error}"));
            let note = match error {
                Some(error) => Some((error, REJECT)),
                None if self.zoomed => Some(("Loading 1:1…".to_string(), INK_2)),
                None if texture.is_none() && library_error(self.library.as_ref(), &photo.key) => {
                    Some(("Can't show this file".to_string(), REJECT))
                }
                None => None,
            };
            if let Some((text, color)) = note {
                painter.text(
                    rect.center_top() + Vec2::new(0.0, 12.0),
                    Align2::CENTER_TOP,
                    text,
                    FontId::proportional(12.0),
                    color,
                );
            }
        }
        if response.double_clicked() {
            self.toggle_zoom(double_clicked_at);
        }
        self.hud(&painter, rect, &photo);
        self.loupe_controls(ui, rect, &photo);
    }

    /// The design's loupe controls, over the image.
    fn loupe_controls(&mut self, ui: &mut egui::Ui, rect: Rect, photo: &Photo) {
        let Some(library) = &self.library else {
            return;
        };
        let (rating, state) = library.decisions(&photo.key);
        let copied = library.photo_copied(photo);
        let imported = library.already_imported.contains(&photo.key);
        let phase = self.session.as_ref().map(|session| session.phase);
        let mut flag = None;
        let mut rate = None;
        let mut step = 0;
        let nav = Vec2::new(30.0, 44.0);
        if ui
            .put(
                Rect::from_center_size(Pos2::new(rect.min.x + 26.0, rect.center().y), nav),
                egui::Button::new(RichText::new("<").size(16.0)),
            )
            .clicked()
        {
            step = -1;
        }
        if ui
            .put(
                Rect::from_center_size(Pos2::new(rect.max.x - 26.0, rect.center().y), nav),
                egui::Button::new(RichText::new(">").size(16.0)),
            )
            .clicked()
        {
            step = 1;
        }
        let bottom = rect.max.y - 26.0;
        let reject_text = RichText::new("Reject  X").color(if state == TriageState::Rejected {
            REJECT
        } else {
            INK_2
        });
        let pick_text = RichText::new("Pick  P").color(if state == TriageState::Accepted {
            ACCEPT
        } else {
            INK_2
        });
        let size = Vec2::new(90.0, 28.0);
        if ui
            .put(
                Rect::from_center_size(Pos2::new(rect.center().x - 50.0, bottom), size),
                egui::Button::new(reject_text),
            )
            .clicked()
        {
            flag = Some(TriageState::Rejected);
        }
        if ui
            .put(
                Rect::from_center_size(Pos2::new(rect.center().x + 50.0, bottom), size),
                egui::Button::new(pick_text),
            )
            .clicked()
        {
            flag = Some(TriageState::Accepted);
        }
        let stars = Rect::from_min_size(
            Pos2::new(rect.min.x + 14.0, bottom - 13.0),
            Vec2::new(150.0, 26.0),
        );
        ui.scope_builder(egui::UiBuilder::new().max_rect(stars), |ui| {
            ui.horizontal(|ui| {
                rate = star_row(ui, rating, 20.0);
            });
        });
        let pill = if phase.is_none() {
            ("", INK_3)
        } else if copied {
            ("copied", ACCEPT)
        } else if imported {
            ("already imported", INK_3)
        } else if state == TriageState::Rejected {
            ("held", INK_3)
        } else if phase == Some(Phase::Finalized) {
            ("not kept", INK_3)
        } else {
            ("queued", ACCENT_2)
        };
        ui.painter_at(rect).text(
            Pos2::new(rect.max.x - 14.0, bottom),
            Align2::RIGHT_CENTER,
            pill.0,
            FontId::proportional(11.0),
            pill.1,
        );
        if let Some(flag) = flag {
            self.apply_flag(flag, false);
        }
        if let Some(library) = &mut self.library {
            if let Some(stars) = rate {
                library.rate(if stars == rating { 0 } else { stars }, false);
            }
            if step != 0 {
                library.move_focus(step);
                self.scroll_to_focus = true;
            }
        }
    }

    fn hud(&self, painter: &egui::Painter, rect: Rect, photo: &Photo) {
        let Some(library) = &self.library else {
            return;
        };
        let (_, state) = library.decisions(&photo.key);
        painter.text(
            rect.left_top() + Vec2::new(12.0, 10.0),
            Align2::LEFT_TOP,
            format!(
                "{}   {}/{}{}",
                photo.name,
                library.focus + 1,
                library.visible.len(),
                if self.zoomed { "   1:1" } else { "" }
            ),
            FontId::proportional(12.0),
            INK_2,
        );
        let flag = match state {
            TriageState::Accepted => Some(("PICK", ACCEPT)),
            TriageState::Rejected => Some(("REJECT", REJECT)),
            TriageState::Pending => None,
        };
        if let Some((text, color)) = flag {
            painter.text(
                rect.right_top() + Vec2::new(-12.0, 10.0),
                Align2::RIGHT_TOP,
                text,
                FontId::proportional(13.0),
                color,
            );
        }
    }

    fn develop_stage(&mut self, ui: &mut egui::Ui) {
        let Some(photo) = self.library.as_ref().and_then(|l| l.focused().cloned()) else {
            return;
        };
        let (rect, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
        let painter = ui.painter_at(rect);
        let rendered = self
            .rendered
            .as_ref()
            .filter(|(key, ..)| *key == photo.key)
            .map(|(_, texture, _)| texture.clone());
        match rendered {
            Some(texture) => draw_fit(&painter, &texture, rect.shrink(8.0), Color32::WHITE),
            None => {
                if let Some(texture) = self.texture_for(&photo, true) {
                    draw_fit(
                        &painter,
                        &texture,
                        rect.shrink(8.0),
                        Color32::from_gray(150),
                    );
                }
            }
        }
        let error = self
            .develop_error
            .as_ref()
            .filter(|(key, _)| *key == photo.key)
            .map(|(_, error)| error.as_str());
        let note = match (error, self.base_loading.as_ref() == Some(&photo.key)) {
            (Some(error), _) => Some((error.to_string(), REJECT)),
            (None, true) => Some(("Reading the RAW…".to_string(), INK_2)),
            (None, false) if self.show_before => Some(("Before  \\".to_string(), INK_2)),
            _ => None,
        };
        if let Some((text, color)) = note {
            painter.text(
                rect.center_top() + Vec2::new(0.0, 12.0),
                Align2::CENTER_TOP,
                text,
                FontId::proportional(12.0),
                color,
            );
        }
        self.hud(&painter, rect, &photo);
    }

    fn filmstrip(&mut self, ui: &mut egui::Ui) {
        let Some(library) = &self.library else {
            return;
        };
        let count = library.visible.len();
        let focus = library.focus;
        let selected = library.selected.len();
        let scroll_focus = self.scroll_to_focus;
        let mut clicked = None;
        let mut opened = None;
        egui::Panel::bottom("film")
            .exact_size(136.0)
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(egui::Margin::symmetric(8, 5)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Filmstrip").color(INK_3).size(11.0));
                    ui.label(
                        RichText::new(count.to_string())
                            .monospace()
                            .size(11.0)
                            .color(INK_2),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if selected > 1 {
                            ui.label(
                                RichText::new(format!("{selected} selected"))
                                    .monospace()
                                    .size(11.0)
                                    .color(ACCENT_2),
                            );
                        } else {
                            ui.label(RichText::new("by capture time").color(INK_3).size(11.0));
                        }
                    });
                });
                let cell = 130.0;
                let mut area = egui::ScrollArea::horizontal().auto_shrink(false);
                if scroll_focus {
                    let offset =
                        (focus as f32 * (cell + 6.0) - ui.available_width() / 2.0).max(0.0);
                    area = area.horizontal_scroll_offset(offset);
                }
                let step = cell + 6.0;
                let height = (ui.available_height() - 12.0).max(40.0);
                area.show_viewport(ui, |ui, viewport| {
                    // Only the cells on screen exist; spacers keep the scrollbar right.
                    let first = (viewport.min.x / step).max(0.0) as usize;
                    let last = ((viewport.max.x / step).ceil() as usize + 1).min(count);
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.horizontal(|ui| {
                        ui.add_space(first as f32 * step);
                        for position in first..last {
                            let Some(index) = self
                                .library
                                .as_ref()
                                .and_then(|library| library.visible.get(position).copied())
                            else {
                                continue;
                            };
                            let response = self.grid_cell(ui, index, cell, height);
                            if response.double_clicked() {
                                opened = Some(position);
                            } else if response.clicked() {
                                clicked = Some(position);
                            }
                            ui.add_space(6.0);
                        }
                        ui.add_space(count.saturating_sub(last) as f32 * step);
                    });
                });
            });
        // The grid and clusters scroll to the focus too, and draw after this.
        self.scroll_to_focus = self.is_grid_view() && scroll_focus;
        if let Some(library) = &mut self.library {
            if self.view == View::Survey
                && let Some(index) = clicked.and_then(|at| library.visible.get(at).copied())
            {
                // The compared photos stay as they are, so only one of them can be
                // chosen here.
                if self.survey.contains(&index) {
                    self.survey_focus = index;
                }
            } else if let Some(position) = clicked {
                let modifiers = ui.input(|input| input.modifiers);
                library.click(position, modifiers.command, modifiers.shift);
            }
            if let Some(position) = opened {
                library.jump(position);
                self.set_view(View::Loupe);
            }
        }
    }

    /// The options chosen before anything is opened.
    fn import_form(&mut self, ui: &mut egui::Ui) {
        let credentials_exist = self.gdrive_available;
        let form = &mut self.form;
        ui.horizontal(|ui| {
            let label = form_label(ui, "Import name");
            ui.add(egui::TextEdit::singleline(&mut form.name).desired_width(220.0))
                .labelled_by(label.id);
        });
        folder_field(ui, "To", &mut form.destination);
        ui.horizontal(|ui| {
            let label = form_label(ui, "Into subfolder");
            ui.add(egui::TextEdit::singleline(&mut form.subfolder).desired_width(220.0))
                .labelled_by(label.id);
        });
        ui.horizontal(|ui| {
            let label = form_label(ui, "Organize");
            egui::ComboBox::from_id_salt("organize")
                .selected_text(["Into one folder", "By original folders", "By date"][form.organize])
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut form.organize, 0, "Into one folder");
                    ui.selectable_value(&mut form.organize, 1, "By original folders");
                    ui.selectable_value(&mut form.organize, 2, "By date");
                })
                .response
                .labelled_by(label.id);
        });
        if form.organize == 2 {
            ui.horizontal(|ui| {
                let label = form_label(ui, "Date format");
                egui::ComboBox::from_id_salt("date_format")
                    .selected_text(date_example(&form.date_format))
                    .show_ui(ui, |ui| {
                        for format in [
                            DateFolders::YEAR_DATE,
                            DateFolders::YEAR_MONTH_DAY,
                            DateFolders::YEAR_MONTHDAY,
                            DateFolders::YEAR_MONTH_NAME_DAY,
                            DateFolders::DATE,
                            DateFolders::COMPACT,
                        ] {
                            ui.selectable_value(
                                &mut form.date_format,
                                format.to_string(),
                                date_example(format),
                            );
                        }
                    })
                    .response
                    .labelled_by(label.id);
            });
        }
        ui.add_space(8.0);
        section(ui, "FILE RENAMING");
        ui.checkbox(&mut form.rename, "Rename files");
        if form.rename {
            ui.horizontal(|ui| {
                let label = form_label(ui, "Template");
                ui.text_edit_singleline(&mut form.template)
                    .labelled_by(label.id);
            });
            ui.label(
                RichText::new("{name} {folder} {custom} {filenum} {seq:4} {date:%Y%m%d}")
                    .color(INK_3)
                    .small(),
            );
            ui.horizontal(|ui| {
                let label = form_label(ui, "Custom text");
                ui.text_edit_singleline(&mut form.custom_text)
                    .labelled_by(label.id);
            });
            ui.horizontal(|ui| {
                let label = form_label(ui, "Start number");
                ui.add(egui::DragValue::new(&mut form.start_number).range(0..=9_999_999))
                    .labelled_by(label.id);
            });
        }
        ui.horizontal(|ui| {
            form_label(ui, "Extensions");
            for (label, case) in [
                ("As is", ExtensionCase::AsIs),
                ("lower", ExtensionCase::Lower),
                ("UPPER", ExtensionCase::Upper),
            ] {
                ui.selectable_value(&mut form.extensions, case, label);
            }
        });
        ui.add_space(8.0);
        section(ui, "FILE HANDLING");
        ui.checkbox(&mut form.only_new, "Don't copy suspected duplicates");
        folder_field(ui, "Second copy to", &mut form.second_copy);
        // Still clickable when ticked, or a remembered tick could never be taken off.
        ui.add_enabled(
            credentials_exist || self.drive_override.is_some() || form.gdrive,
            egui::Checkbox::new(
                &mut form.gdrive,
                format!("Back up to Google Drive ({DRIVE_ROOT_FOLDER})"),
            ),
        )
        .on_disabled_hover_text("Run `ingot gdrive-login` first.");
        if form.gdrive {
            ui.label(
                RichText::new(
                    "Uploads wait for Finalize and send only what you keep, because Ingot never deletes from Drive.",
                )
                .color(INK_3)
                .small(),
            );
        }
        if let Some(preview) = form_preview(form) {
            ui.add_space(6.0);
            ui.label(
                RichText::new(preview)
                    .monospace()
                    .size(10.5)
                    .color(ACCENT_2),
            );
        }
    }

    /// Confirms the choice and shows what will be removed. Reads nothing from disk.
    fn finalize_window(&mut self, ctx: &egui::Context) {
        let Some(mut keep_unflagged) = self.finalize.as_ref().map(|d| d.keep_unflagged) else {
            return;
        };
        let Some(library) = &self.library else {
            return;
        };
        let files = library.files_to_keep(keep_unflagged);
        let kept_photos = library.photos_among(&files);
        let reopened = self.reopened.as_ref();
        let plan = match reopened {
            Some(reopened) => plan_removal(&reopened.removable, &reopened.sources_of(&files)),
            None => plan_removal(&library.replicas, &files),
        };
        let removals = plan.paths();
        let already_there = plan.already_there.len();
        let unread = library
            .photos
            .iter()
            .flat_map(|photo| photo.files.iter())
            .filter(|file| !files.contains(*file) && !library.is_copied(file))
            .count();
        let drive = match (&self.session, reopened) {
            (Some(session), _) => session.drive.is_some(),
            (None, Some(reopened)) => reopened.import.gdrive,
            _ => false,
        };
        let (kept, going, stopped) = (
            kept_photos.to_string(),
            removals.len().to_string(),
            unread.to_string(),
        );
        let mut stats = vec![
            (kept, "photos kept", INK),
            (going, "copies to Trash", REJECT),
        ];
        // Nothing is being copied any more in an import that was opened again.
        if reopened.is_none() {
            stats.push((stopped, "copies stopped", INK));
        }
        let mut close = false;
        let mut confirm = false;
        let dialog = egui::Modal::new(egui::Id::unique("finalize")).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.label(RichText::new("Finalize import").size(17.0).strong().color(INK));
            ui.label(
                RichText::new(if reopened.is_none() {
                    "Keep your picks, take back the rest, and finish the copy."
                } else {
                    "Keep your picks and take back the rest."
                })
                .color(INK_3)
                .size(12.0),
            );
            ui.add_space(10.0);
            big_stats(ui, &stats);
            ui.add_space(8.0);
            for note in reopened.iter().flat_map(|reopened| &reopened.notes) {
                ui.label(RichText::new(note).color(INK_2));
                ui.add_space(4.0);
            }
            ui.checkbox(&mut keep_unflagged, "Also keep unflagged photos");
            if kept_photos == 0 {
                ui.label(
                    RichText::new(
                        "You have no picks, so no photos would be kept. Pick some first, or keep the unflagged ones.",
                    )
                    .color(REJECT),
                );
            }
            ui.add_space(6.0);
            if removals.is_empty() {
                ui.label(RichText::new("No copies need to be removed.").color(INK_2));
            } else {
                ui.label(RichText::new("These go to the Trash:").color(INK_2));
                path_list(ui, 170.0, &removals);
            }
            ui.add_space(6.0);
            let mut note = "Only copies this import wrote can go, and only if unchanged. Source files are never touched.".to_string();
            if already_there > 0 {
                note.push_str(&format!(
                    " {already_there} files that were already at the destination stay."
                ));
            }
            if drive {
                note.push_str(" Kept photos then upload to Google Drive.");
            }
            ui.label(RichText::new(note).color(INK_3).small());
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if button(ui, "Keep choosing", ButtonKind::Normal).clicked() {
                    close = true;
                }
                if ui
                    .add_enabled_ui(kept_photos > 0 || removals.is_empty(), |ui| {
                        button(ui, "Finalize", ButtonKind::Primary)
                    })
                    .inner
                    .clicked()
                {
                    confirm = true;
                }
            });
        });
        close |= dialog.should_close();
        if confirm {
            self.finalize = None;
            self.confirm_finalize(keep_unflagged);
        } else if close {
            self.finalize = None;
        } else if let Some(dialog) = &mut self.finalize {
            dialog.keep_unflagged = keep_unflagged;
        }
    }

    fn finalize_result_window(&mut self, ctx: &egui::Context) {
        let Some(result) = &self.finalize_result else {
            return;
        };
        let mut close = false;
        let dialog = egui::Modal::new(egui::Id::unique("finalized")).show(ctx, |ui| {
            ui.set_width(480.0);
            ui.label(
                RichText::new("Import finalized")
                    .size(17.0)
                    .strong()
                    .color(INK),
            );
            ui.add_space(10.0);
            big_stats(
                ui,
                &[
                    (result.kept_photos.to_string(), "photos kept", ACCEPT),
                    (result.trashed.len().to_string(), "copies in Trash", INK),
                    (result.uploaded.to_string(), "uploaded", INK),
                ],
            );
            if result.already_there > 0 {
                ui.label(
                    RichText::new(format!(
                        "{} files that were already there stayed.",
                        result.already_there
                    ))
                    .color(INK_2),
                );
            }
            if result.sidecars_trashed > 0 {
                ui.label(
                    RichText::new(format!(
                        "{} sidecars went with their copies.",
                        result.sidecars_trashed
                    ))
                    .color(INK_3)
                    .small(),
                );
            }
            if !result.problems.is_empty() {
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!("{} problems:", result.problems.len())).color(REJECT),
                );
                egui::ScrollArea::vertical()
                    .max_height(140.0)
                    .show(ui, |ui| {
                        for problem in &result.problems {
                            ui.label(RichText::new(problem).color(INK_2).small());
                        }
                    });
            }
            ui.add_space(10.0);
            if button(ui, "Done", ButtonKind::Primary).clicked() {
                close = true;
            }
        });
        close |= dialog.should_close();
        if close {
            self.finalize_result = None;
        }
    }

    /// Confirms Stop. Reads nothing from disk.
    fn stop_window(&mut self, ctx: &egui::Context) {
        let Some(mut remove_copies) = self.stop_dialog.as_ref().map(|d| d.remove_copies) else {
            return;
        };
        let Some(library) = &self.library else {
            return;
        };
        let plan = plan_removal(&library.replicas, &HashSet::new());
        let paths = plan.paths();
        let pending = library.import_counts().pending();
        let mut close = false;
        let mut confirm = false;
        let dialog = egui::Modal::new(egui::Id::unique("stop")).show(ctx, |ui| {
            ui.set_width(500.0);
            ui.label(RichText::new("Stop import").size(17.0).strong().color(INK));
            ui.label(
                RichText::new(
                    "Stops copying. Your photos stay open and you can keep culling. You can resume later.",
                )
                .color(INK_3)
                .size(12.0),
            );
            ui.add_space(10.0);
            big_stats(
                ui,
                &[
                    (pending.to_string(), "files not copied", INK),
                    (paths.len().to_string(), "copies made so far", INK),
                ],
            );
            ui.add_space(8.0);
            ui.checkbox(&mut remove_copies, "Also move the copies made so far to the Trash");
            if remove_copies {
                path_list(ui, 150.0, &paths);
                ui.label(
                    RichText::new(
                        "Only copies this import wrote, and only if unchanged. Files that were already there and the source stay.",
                    )
                    .color(INK_3)
                    .small(),
                );
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if button(ui, "Keep copying", ButtonKind::Normal).clicked() {
                    close = true;
                }
                if button(ui, "Stop import", ButtonKind::Danger).clicked() {
                    confirm = true;
                }
            });
        });
        close |= dialog.should_close();
        if confirm {
            self.stop_dialog = None;
            self.stop_import(remove_copies);
        } else if close {
            self.stop_dialog = None;
        } else if let Some(dialog) = &mut self.stop_dialog {
            dialog.remove_copies = remove_copies;
        }
    }

    fn stop_result_window(&mut self, ctx: &egui::Context) {
        let Some(result) = &self.stop_result else {
            return;
        };
        let copies = self
            .library
            .as_ref()
            .map_or(0, |library| library.import_counts().copied);
        let mut close = false;
        let dialog = egui::Modal::new(egui::Id::unique("stopped")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.label(RichText::new("Import stopped").size(17.0).strong().color(INK));
            ui.add_space(8.0);
            ui.label(
                RichText::new(format!(
                    "{copies} files are copied and verified. {} copies went to the Trash. Nothing is half written. Keep culling, press Resume copying to continue, or Finalize.",
                    result.trashed.len()
                ))
                .color(INK_2),
            );
            for problem in &result.problems {
                ui.label(RichText::new(problem).color(REJECT).small());
            }
            ui.add_space(10.0);
            if button(ui, "Done", ButtonKind::Primary).clicked() {
                close = true;
            }
        });
        close |= dialog.should_close();
        if close {
            self.stop_result = None;
        }
    }

    fn save_window(&mut self, ctx: &egui::Context) {
        if !self.save_open {
            return;
        }
        let counts = self
            .library
            .as_ref()
            .map(Library::import_counts)
            .unwrap_or_default();
        let targets = self.session.as_ref().map_or(1, |s| s.local_targets);
        let mut close = false;
        let mut confirm = false;
        let dialog = egui::Modal::new(egui::Id::unique("save")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.label(RichText::new("Save metadata").size(17.0).strong().color(INK));
            ui.label(
                RichText::new("Ratings and flags to XMP sidecars")
                    .color(INK_3)
                    .size(12.0),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    "Writes a .xmp sidecar next to each copy, on every local destination. Ingot also does this as you cull; this writes them all again. Source files and photo files are never changed.",
                )
                .color(INK_2),
            );
            ui.add_space(8.0);
            big_stats(
                ui,
                &[
                    (counts.rated.to_string(), "ratings", INK),
                    ((counts.picks + counts.rejects).to_string(), "flags", INK),
                    (targets.to_string(), "targets", INK),
                ],
            );
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if button(ui, "Cancel", ButtonKind::Normal).clicked() {
                    close = true;
                }
                if button(ui, "Write metadata", ButtonKind::Primary).clicked() {
                    confirm = true;
                }
            });
        });
        close |= dialog.should_close();
        if confirm {
            if let Some(library) = &self.library {
                library.save_all_sidecars();
            }
            self.toast = Some((
                format!("Metadata written: {} ratings", counts.rated),
                Instant::now(),
            ));
            close = true;
        }
        if close {
            self.save_open = false;
        }
    }

    fn export_window(&mut self, ctx: &egui::Context) {
        let Some(mut form) = self.export_form.clone() else {
            return;
        };
        let counts = [
            ExportScope::Current,
            ExportScope::Selected,
            ExportScope::Picks,
            ExportScope::Shown,
        ]
        .map(|scope| (scope, self.export_targets(scope).len()));
        let current = self
            .library
            .as_ref()
            .and_then(Library::focused)
            .map(|photo| photo.name.clone())
            .unwrap_or_default();
        let (mut close, mut confirm) = (false, false);
        let dialog = egui::Modal::new(egui::Id::unique("export")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.label(RichText::new("Export JPEGs").size(17.0).strong().color(INK));
            ui.label(
                RichText::new(
                    "RAW photos are exported with their develop settings. Your originals stay as they are.",
                )
                .color(INK_3)
                .size(12.0),
            );
            ui.add_space(10.0);
            section(ui, "PHOTOS");
            for (scope, count) in counts {
                let label = match scope {
                    ExportScope::Current => format!("This photo, {current}"),
                    ExportScope::Selected => format!("Selected photos, {count}"),
                    ExportScope::Picks => format!("All picks, {count}"),
                    ExportScope::Shown => format!("All photos shown, {count}"),
                };
                // One selected photo is the same as this photo.
                let useful = count > usize::from(scope == ExportScope::Selected);
                ui.add_enabled_ui(useful, |ui| {
                    ui.radio_value(&mut form.scope, scope, label);
                });
            }
            ui.add_space(10.0);
            section(ui, "FILE");
            ui.horizontal(|ui| {
                let label = form_label(ui, "Size");
                let shown = SIZES
                    .iter()
                    .find(|(edge, _)| *edge == form.long_edge)
                    .map_or("Custom", |(_, name)| *name);
                egui::ComboBox::from_id_salt("export_size")
                    .selected_text(shown)
                    .width(200.0)
                    .show_ui(ui, |ui| {
                        for (edge, name) in SIZES {
                            ui.selectable_value(&mut form.long_edge, edge, name);
                        }
                    })
                    .response
                    .labelled_by(label.id);
            });
            ui.horizontal(|ui| {
                let label = form_label(ui, "Quality");
                ui.add(egui::Slider::new(&mut form.quality, 50..=100))
                    .labelled_by(label.id);
            });
            ui.add_space(10.0);
            section(ui, "FOLDER");
            folder_field(ui, "To", &mut form.folder);
            ui.label(
                RichText::new(
                    "A file that already exists is kept, and the new one gets a number. Camera and lens details are included; location isn't.",
                )
                .color(INK_3)
                .small(),
            );
            if let Some(error) = &form.error {
                ui.label(RichText::new(error).color(REJECT));
            }
            ui.add_space(10.0);
            let count = counts
                .iter()
                .find(|(scope, _)| *scope == form.scope)
                .map_or(0, |(_, count)| *count);
            ui.horizontal(|ui| {
                close = button(ui, "Cancel", ButtonKind::Normal).clicked();
                confirm = ui
                    .add_enabled_ui(count > 0, |ui| {
                        button(ui, &format!("Export {count}"), ButtonKind::Primary)
                    })
                    .inner
                    .clicked();
            });
        });
        close |= dialog.should_close();
        self.export_form = (!close).then_some(form);
        if confirm {
            self.start_export();
        }
    }

    fn quit_window(&mut self, ctx: &egui::Context) {
        if !self.quit_dialog {
            return;
        }
        let copying = self
            .session
            .as_ref()
            .is_some_and(|session| session.phase == Phase::Copying);
        let reason = if !self.is_busy() {
            // It finished while the question was up.
            self.quit_dialog = false;
            return;
        } else if self.export.is_some() {
            "Photos are still being exported."
        } else if copying {
            "Photos are still being copied. What has been copied is safe, and you can open this import again to keep choosing. For the rest you'd have to import the card again."
        } else {
            "This import is still being finished. You can open it again and finalize it then."
        };
        let (mut stay, mut quit) = (false, false);
        let dialog = egui::Modal::new(egui::Id::unique("quit")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.label(RichText::new("Quit Ingot?").size(17.0).strong().color(INK));
            ui.add_space(8.0);
            ui.label(RichText::new(reason).color(INK_2));
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                stay = button(ui, "Keep working", ButtonKind::Primary).clicked();
                quit = button(ui, "Quit anyway", ButtonKind::Danger).clicked();
            });
        });
        stay |= dialog.should_close();
        if quit {
            self.quit_confirmed = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if stay || quit {
            self.quit_dialog = false;
        }
    }

    fn draw_toast(&mut self, ctx: &egui::Context) {
        let Some((message, since)) = &self.toast else {
            return;
        };
        if since.elapsed() > Duration::from_millis(2600) {
            self.toast = None;
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(200));
        egui::Area::new(egui::Id::unique("toast"))
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -70.0))
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(PANEL_3)
                    .stroke(Stroke::new(1.0, LINE_2))
                    .corner_radius(CornerRadius::same(5))
                    .inner_margin(10)
                    .show(ui, |ui| {
                        ui.label(RichText::new(message).color(INK));
                    });
            });
    }

    fn sweep_window(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &self.sweep else {
            return;
        };
        let mut close = false;
        let mut confirm = false;
        egui::Window::new("Delete rejected photos")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                if dialog.planning {
                    ui.spinner();
                    ui.label(RichText::new("Checking the copies…").color(INK_2));
                    return;
                }
                big_stats(
                    ui,
                    &[(dialog.paths.len().to_string(), "copies to Trash", REJECT)],
                );
                ui.add_space(6.0);
                let paths: Vec<&Path> = dialog.paths.iter().map(PathBuf::as_path).collect();
                path_list(ui, 240.0, &paths);
                ui.add_space(6.0);
                ui.label(
                    RichText::new("The card and other source files are not touched.")
                        .color(INK_3)
                        .small(),
                );
                if dialog.left_in_cloud > 0 {
                    ui.label(
                        RichText::new(format!(
                            "{} copies on Google Drive stay. Ingot never deletes from Drive.",
                            dialog.left_in_cloud
                        ))
                        .color(INK_3)
                        .small(),
                    );
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                    if ui
                        .add_enabled(
                            !dialog.paths.is_empty() && !dialog.running,
                            egui::Button::new(RichText::new("Move to Trash").color(Color32::WHITE))
                                .fill(REJECT),
                        )
                        .clicked()
                    {
                        confirm = true;
                    }
                });
            });
        if confirm {
            self.confirm_sweep();
        }
        if close {
            self.sweep = None;
        }
    }

    fn help_window(&mut self, ctx: &egui::Context) {
        if !self.show_help {
            return;
        }
        let mut open = true;
        egui::Window::new("Keyboard shortcuts")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                egui::Grid::new("keys").num_columns(2).show(ui, |ui| {
                    for (keys, what) in [
                        ("0 – 5", "Rating"),
                        ("P or Space / X / U", "Pick / reject / clear flag"),
                        ("Shift + any of those", "Also move to the next photo"),
                        ("A", "Move on after a flag, on or off"),
                        ("Arrow keys", "Move"),
                        ("Home / End", "First / last photo"),
                        ("G", "Grid"),
                        ("E or Enter", "Loupe"),
                        ("D", "Develop"),
                        ("L", "Clusters"),
                        ("N", "Compare the selection"),
                        ("Cmd-click, Shift-click", "Select several"),
                        ("Shift + arrows", "Add to the selection"),
                        ("Cmd+A", "Select all"),
                        ("Cmd+Z", "Undo a flag, rating or edit"),
                        ("Cmd+Shift+Z", "Redo"),
                        ("Z or double-click", "Zoom to 1:1"),
                        ("\\", "Before and after"),
                        ("Cmd+Shift+C / V", "Copy / paste develop settings"),
                        ("Cmd+Shift+E", "Export JPEGs"),
                        ("Cmd+Shift+I", "New import"),
                        ("Tab", "Hide panels"),
                        ("Esc", "Back"),
                        ("/", "This list"),
                    ] {
                        ui.label(RichText::new(keys).color(INK));
                        ui.label(RichText::new(what).color(INK_2));
                        ui.end_row();
                    }
                });
            });
        if !open {
            self.show_help = false;
        }
    }
}

impl eframe::App for IngotApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.show(ui);
    }

    fn on_exit(&mut self) {
        self.shut_down();
    }
}

/// Watches for cards in the background: a stat on a slow or sleeping volume must not
/// hold up a frame. Reports only changes.
fn spawn_environment_thread(gdrive: PathBuf, out: Outbox) {
    std::thread::spawn(move || {
        let mut last = None;
        loop {
            let now = (find_cards(Path::new("/Volumes")), gdrive.exists());
            if last.as_ref() != Some(&now) {
                let message = Msg::Environment {
                    cards: now.0.clone(),
                    gdrive: now.1,
                };
                if !out.send(message) {
                    return;
                }
                last = Some(now);
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

/// While copies are being taken back, no sidecar may be written next to them.
fn library_stop_sidecars(library: Option<&mut Library>) {
    if let Some(library) = library {
        library.sidecar_keep = Some(HashSet::new());
    }
}

/// Fingerprints images already in memory, so clustering never adds a card read.
fn spawn_hash_thread() -> mpsc::Sender<HashJob> {
    let (jobs, rx) = mpsc::channel::<HashJob>();
    std::thread::spawn(move || {
        for job in rx {
            let Ok(image) = preview::decompress(&job.bytes, 64) else {
                continue;
            };
            let histogram = luma_histogram(&image.pixels);
            let Some(print) = Fingerprint::from_rgb(&image.pixels, image.width, image.height)
            else {
                continue;
            };
            let message = Msg::Hashed(job.key, print, histogram, job.from_thumb);
            if !job.out.send(message) {
                return;
            }
        }
    });
    jobs
}

const HISTOGRAM_BINS: usize = 48;

fn luma_histogram(rgb: &[u8]) -> Vec<u32> {
    let mut bins = vec![0u32; HISTOGRAM_BINS];
    for pixel in rgb.chunks_exact(3) {
        let luma =
            (u32::from(pixel[0]) * 54 + u32::from(pixel[1]) * 183 + u32::from(pixel[2]) * 19) >> 8;
        bins[luma as usize * HISTOGRAM_BINS / 256] += 1;
    }
    bins
}

fn rgb_histogram(rgb: &[u8]) -> Histogram {
    let mut bins = [
        vec![0u32; HISTOGRAM_BINS],
        vec![0u32; HISTOGRAM_BINS],
        vec![0u32; HISTOGRAM_BINS],
    ];
    for pixel in rgb.chunks_exact(3) {
        for (channel, value) in bins.iter_mut().zip(pixel) {
            channel[usize::from(*value) * HISTOGRAM_BINS / 256] += 1;
        }
    }
    bins
}

/// As the design names imports: `2026-05-12 · 14:02`.
fn default_import_name() -> String {
    chrono::Local::now().format("%Y-%m-%d · %H:%M").to_string()
}

fn format_size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1e9)
    } else {
        format!("{:.0} MB", bytes as f64 / 1e6)
    }
}

/// A short form of where the files go: `~/Photos/2026/IMG_1.CR2 … (879 files)`. Long
/// paths lose their middle, since the start and the end are what you recognise.
fn destination_summary(example: &Path, files: usize, home: Option<&Path>) -> String {
    const LONGEST: usize = 64;
    let mut path = match home.and_then(|home| example.strip_prefix(home).ok()) {
        Some(inside) => format!("~/{}", inside.display()),
        None => example.display().to_string(),
    };
    if path.chars().count() > LONGEST {
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() > 4 {
            path = format!(
                "{}/{}/…/{}/{}",
                parts[0],
                parts[1],
                parts[parts.len() - 2],
                parts[parts.len() - 1]
            );
        }
    }
    match files {
        0 | 1 => path,
        _ => format!("{path} … ({files} files)"),
    }
}

/// Folders under `volumes` that look like camera cards.
fn find_cards(volumes: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(volumes) else {
        return vec![];
    };
    let mut cards: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path().join("DCIM"))
        .filter(|path| path.is_dir())
        .collect();
    cards.sort();
    cards
}

fn apply_style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = PANEL;
    visuals.window_fill = PANEL_2;
    visuals.extreme_bg_color = BG;
    visuals.window_stroke = Stroke::new(1.0, LINE);
    visuals.selection.bg_fill = ACCENT;
    visuals.widgets.inactive.weak_bg_fill = PANEL_3;
    visuals.widgets.hovered.weak_bg_fill = LINE;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
    // Text fields were black on near black, so they didn't look like fields at all.
    visuals.text_edit_bg_color = Some(PANEL_3);
    ctx.set_visuals_of(egui::Theme::Dark, visuals);
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.label(RichText::new(title).color(INK_3).size(10.0).strong());
    ui.add_space(2.0);
}

fn slider(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    default: f32,
) -> bool {
    ui.horizontal(|ui| {
        label_of_width(ui, RichText::new(label).color(INK_2).size(11.5), 68.0);
        ui.spacing_mut().slider_width = 134.0;
        let response = ui.add(
            egui::Slider::new(value, range)
                .max_decimals(2)
                .trailing_fill(true),
        );
        if response.double_clicked() {
            *value = default;
            return true;
        }
        response.changed()
    })
    .inner
}

/// A label of a fixed width, so the fields after it line up.
fn label_of_width(ui: &mut egui::Ui, text: RichText, width: f32) -> egui::Response {
    let size = Vec2::new(width, 18.0);
    let layout = egui::Layout::left_to_right(egui::Align::Center);
    ui.allocate_ui_with_layout(size, layout, |ui| {
        ui.set_min_size(size);
        ui.label(text)
    })
    .inner
}

fn form_label(ui: &mut egui::Ui, text: &str) -> egui::Response {
    label_of_width(ui, RichText::new(text).color(INK_2), 98.0)
}

fn folder_field(ui: &mut egui::Ui, label: &str, value: &mut String) {
    ui.horizontal(|ui| {
        let label = form_label(ui, label);
        ui.add(
            egui::TextEdit::singleline(value)
                .desired_width(180.0)
                .hint_text("Choose a folder"),
        )
        .labelled_by(label.id);
        if ui.button("Choose…").clicked()
            && let Some(folder) = rfd::FileDialog::new().pick_folder()
        {
            *value = folder.display().to_string();
        }
    });
}

/// Shrinks an image that the graphics card can't hold as one texture, by the smallest
/// whole factor that fits. Most cards take 16384 px, so a photo normally stays 1:1.
fn fit_texture(image: egui::ColorImage, max_side: usize) -> egui::ColorImage {
    let [width, height] = image.size;
    let factor = width.max(height).div_ceil(max_side.max(1));
    if factor <= 1 {
        return image;
    }
    let (new_w, new_h) = (width / factor, height / factor);
    let mut pixels = Vec::with_capacity(new_w * new_h * 3);
    for y in 0..new_h {
        for x in 0..new_w {
            let pixel = image.pixels[(y * factor) * width + x * factor];
            pixels.extend([pixel.r(), pixel.g(), pixel.b()]);
        }
    }
    egui::ColorImage::from_rgb([new_w, new_h], &pixels)
}

/// A five-pointed star built from five convex kites, since the default font has no
/// star glyph.
fn paint_star(painter: &egui::Painter, center: Pos2, radius: f32, color: Color32) {
    let point = |angle_deg: f32, length: f32| {
        let angle = angle_deg.to_radians();
        center + Vec2::new(angle.cos(), angle.sin()) * length
    };
    let inner = radius * 0.42;
    for tip in 0..5 {
        let angle = -90.0 + tip as f32 * 72.0;
        painter.add(egui::Shape::convex_polygon(
            vec![
                center,
                point(angle - 36.0, inner),
                point(angle, radius),
                point(angle + 36.0, inner),
            ],
            color,
            Stroke::NONE,
        ));
    }
}

#[derive(Clone, Copy)]
enum ButtonKind {
    Primary,
    Normal,
    Danger,
}

fn button(ui: &mut egui::Ui, text: &str, kind: ButtonKind) -> egui::Response {
    let (fill, ink, line) = match kind {
        ButtonKind::Primary => (ACCENT, Color32::from_rgb(0x06, 0x12, 0x2b), ACCENT),
        ButtonKind::Normal => (PANEL_2, INK, LINE),
        ButtonKind::Danger => (
            Color32::from_rgb(0x20, 0x15, 0x1a),
            REJECT,
            Color32::from_rgb(0x4a, 0x20, 0x26),
        ),
    };
    ui.add(
        egui::Button::new(RichText::new(text).color(ink).size(12.0).strong())
            .fill(fill)
            .stroke(Stroke::new(1.0, line))
            .corner_radius(CornerRadius::same(5)),
    )
}

fn psec_h(ui: &mut egui::Ui, title: &str) {
    ui.horizontal(|ui| {
        ui.add_space(13.0);
        ui.label(RichText::new(title).color(INK_3).size(10.5).strong());
    });
}

/// A row in the left panel: optional dot, label, count on the right.
fn panel_row(
    ui: &mut egui::Ui,
    on: bool,
    label: &str,
    dot: Option<Color32>,
    count: String,
) -> egui::Response {
    // Allocated rather than given an id from the label: two imports can share a name.
    let width = ui.available_width() - 18.0;
    let (outer, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 27.0), Sense::click());
    let rect = Rect::from_center_size(outer.center(), Vec2::new(width, 26.0));
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    let painter = ui.painter();
    if on {
        painter.rect_filled(rect, CornerRadius::same(5), ACCENT_DIM);
    } else if response.hovered() {
        painter.rect_filled(rect, CornerRadius::same(5), PANEL_2);
    }
    let mut x = rect.min.x + 9.0;
    if let Some(color) = dot {
        painter.circle_filled(Pos2::new(x + 4.0, rect.center().y), 4.5, color);
        x += 18.0;
    }
    painter.text(
        Pos2::new(x, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.5),
        if on { INK } else { INK_2 },
    );
    painter.text(
        Pos2::new(rect.max.x - 9.0, rect.center().y),
        Align2::RIGHT_CENTER,
        count,
        FontId::monospace(11.0),
        INK_3,
    );
    response
}

/// The design's clickable star threshold row. Returns the star clicked.
fn star_filter_row(ui: &mut egui::Ui, active: u8, label: &str) -> Option<u8> {
    let mut clicked = None;
    ui.horizontal(|ui| {
        ui.add_space(18.0);
        clicked = star_row(ui, active, 14.0);
        ui.label(RichText::new(label).color(INK_3).size(12.0));
    });
    clicked
}

/// Five clickable stars, lit up to `value`. Returns the star clicked.
fn star_row(ui: &mut egui::Ui, value: u8, size: f32) -> Option<u8> {
    let mut clicked = None;
    ui.spacing_mut().item_spacing.x = 2.0;
    for star in 1..=5u8 {
        let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
        let response = response.on_hover_text(star.to_string());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, true, format!("{star} stars"))
        });
        let color = if star <= value { STAR } else { STAR_OFF };
        paint_star(ui.painter(), rect.center(), size * 0.45, color);
        if response.clicked() {
            clicked = Some(star);
        }
    }
    clicked
}

fn paint_inline_star(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(11.0), Sense::hover());
    paint_star(ui.painter(), rect.center(), 5.5, INK_3);
}

fn paint_inline_dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(9.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

fn flag_button(ui: &mut egui::Ui, label: &str, on: bool, color: Color32) -> bool {
    let (fill, line, ink) = if !on {
        (PANEL_2, LINE, INK_2)
    } else if color == ACCEPT {
        (
            Color32::from_rgb(0x0f, 0x2c, 0x22),
            Color32::from_rgb(0x1f, 0x6b, 0x4e),
            ACCEPT,
        )
    } else {
        (
            Color32::from_rgb(0x2a, 0x14, 0x19),
            Color32::from_rgb(0x6b, 0x25, 0x33),
            REJECT,
        )
    };
    ui.add_sized(
        [ui.available_width(), 34.0],
        egui::Button::new(RichText::new(label).color(ink).size(11.5).strong())
            .fill(fill)
            .stroke(Stroke::new(1.0, line)),
    )
    .clicked()
}

fn pair_tag(ui: &mut egui::Ui, extension: &str, size: u64) {
    egui::Frame::new()
        .stroke(Stroke::new(1.0, LINE_2))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(
                RichText::new(format!("{extension} · {}", format_size(size)))
                    .monospace()
                    .size(10.0)
                    .color(INK_2),
            );
        });
}

fn paint_flag_chip(painter: &egui::Painter, rect: Rect, accept: bool) {
    let (fill, ink) = if accept {
        (ACCEPT, Color32::from_rgb(0x06, 0x25, 0x1a))
    } else {
        (REJECT, Color32::from_rgb(0x2a, 0x0a, 0x0f))
    };
    painter.rect_filled(rect, CornerRadius::same(5), fill);
    let stroke = Stroke::new(2.0, ink);
    let at = |x: f32, y: f32| rect.min + Vec2::new(x, y) * rect.width();
    if accept {
        painter.line_segment([at(0.24, 0.52), at(0.42, 0.72)], stroke);
        painter.line_segment([at(0.42, 0.72), at(0.76, 0.30)], stroke);
    } else {
        painter.line_segment([at(0.28, 0.28), at(0.72, 0.72)], stroke);
        painter.line_segment([at(0.72, 0.28), at(0.28, 0.72)], stroke);
    }
}

fn paint_histogram(painter: &egui::Painter, rect: Rect, bins: &[u32], color: Color32) {
    let peak = bins.iter().copied().max().unwrap_or(0).max(1) as f32;
    let step = rect.width() / bins.len().max(1) as f32;
    for (index, value) in bins.iter().enumerate() {
        let height = rect.height() * (*value as f32 / peak).sqrt();
        let x = rect.min.x + index as f32 * step;
        painter.rect_filled(
            Rect::from_min_max(
                Pos2::new(x, rect.max.y - height),
                Pos2::new(x + step, rect.max.y),
            ),
            CornerRadius::ZERO,
            color,
        );
    }
}

fn big_stats(ui: &mut egui::Ui, stats: &[(String, &str, Color32)]) {
    ui.columns(stats.len().max(1), |columns| {
        for (column, (value, label, color)) in columns.iter_mut().zip(stats) {
            egui::Frame::new()
                .fill(PANEL)
                .stroke(Stroke::new(1.0, LINE))
                .corner_radius(CornerRadius::same(5))
                .inner_margin(8)
                .show(column, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new(value).size(20.0).strong().color(*color));
                    ui.label(RichText::new(*label).color(INK_3).size(11.0));
                });
        }
    });
}

fn source_row(ui: &mut egui::Ui, source: &Path) -> egui::Response {
    let name = source
        .parent()
        .and_then(Path::file_name)
        .or_else(|| source.file_name())
        .map_or_else(
            || source.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
    ui.add_sized(
        [ui.available_width(), 40.0],
        egui::Button::new(RichText::new(format!("{name}\n{}", source.display())).size(11.5))
            .fill(PANEL_2)
            .stroke(Stroke::new(1.0, LINE)),
    )
}

/// A date format as it will look, since `%Y/%Y-%m-%d` means nothing to a photographer.
fn date_example(format: &str) -> String {
    match DateFolders::new(format) {
        Ok(_) => chrono::Local::now().format(format).to_string(),
        Err(_) => format.to_string(),
    }
}

/// What a sample photo's path would be, as the design shows under the hierarchy.
fn form_preview(form: &ImportForm) -> Option<String> {
    let options = form.options().ok()?;
    let relative = planned_relative(
        Path::new("IMG_0421.CR2"),
        Path::new(""),
        &options,
        options.start_number,
        chrono::Local::now().naive_local(),
    )
    .ok()?;
    let root = form.destination.trim();
    let root = if root.is_empty() { "…" } else { root };
    let home = dirs::home_dir();
    Some(destination_summary(
        &Path::new(root).join(relative),
        0,
        home.as_deref(),
    ))
}

/// Where a texture goes when it is as large as fits, centered, keeping its shape.
fn fitted(texture: &TextureHandle, area: Rect) -> Rect {
    let size = texture.size_vec2();
    let scale = (area.width() / size.x).min(area.height() / size.y);
    Rect::from_center_size(area.center(), size * scale)
}

fn draw_fit(painter: &egui::Painter, texture: &TextureHandle, area: Rect, tint: Color32) {
    painter.image(
        texture.id(),
        fitted(texture, area),
        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
        tint,
    );
}

/// Whether a photo's picture was tried and couldn't be made.
fn library_error(library: Option<&Library>, key: &AssetKey) -> bool {
    library.is_some_and(|library| library.is_unreadable(key))
}

fn show_in_finder(path: &Path) {
    // Selects a file in its folder, and opens a folder itself.
    let mut open = std::process::Command::new("open");
    if path.is_file() {
        open.arg("-R");
    }
    let _ = open.arg(path).spawn();
}

/// A list of paths that may be thousands long. Only the rows on screen are laid out. Long
/// paths lose their middle, never the file name.
fn path_list(ui: &mut egui::Ui, height: f32, paths: &[&Path]) {
    const ROW: f32 = 16.0;
    let home = dirs::home_dir();
    egui::ScrollArea::vertical()
        .max_height(height)
        .auto_shrink([false, true])
        .show_rows(ui, ROW, paths.len(), |ui, rows| {
            for path in &paths[rows] {
                let text = RichText::new(destination_summary(path, 0, home.as_deref()))
                    .monospace()
                    .size(10.5)
                    .color(INK_2);
                let size = Vec2::new(ui.available_width(), ROW);
                let layout = egui::Layout::left_to_right(egui::Align::Center);
                ui.allocate_ui_with_layout(size, layout, |ui| {
                    ui.set_min_size(size);
                    ui.add(egui::Label::new(text).truncate())
                })
                .inner
                .on_hover_text(path.display().to_string());
            }
        });
}

/// Reads a RAW and shrinks it to what the sliders work on.
fn load_base(job: ReadJob) {
    let result = (|| {
        let raw = job.photo.raw.as_ref().ok_or("this photo has no RAW file")?;
        let sensor = {
            let _permit = job.engine.card_permit();
            ingot_develop::load_sensor(raw).map_err(io_err)?
        };
        PreviewBase::new(&sensor, PREVIEW_EDGE)
            .map(Arc::new)
            .map_err(io_err)
    })();
    job.out.send(Msg::Base(job.photo.key, result));
}

fn load_full(job: ReadJob) {
    let result = job
        .engine
        .read_full_jpeg(&job.photo.key)
        .map_err(io_err)
        .and_then(|bytes| decode_jpeg(&bytes, job.photo.orientation));
    job.out.send(Msg::Full(job.photo.key, result));
}

/// Lists the photos to open. Runs in the background: a card can take a while to answer.
fn list_photos(
    listing: Listing,
    config: EngineConfig,
    history_path: PathBuf,
) -> Result<Listed, ListingProblem> {
    let mut engine = Engine::new(config);
    let mut already_imported = HashSet::new();
    let mut known = Known::default();
    let mut own_copies = false;
    let mut past: Vec<SavedCopy> = vec![];
    let place = match &listing {
        Listing::Import { source, .. } => source,
        Listing::Folder(folder) => folder,
        Listing::Past { import, .. } => &import.destination,
    };
    if !place.is_dir() {
        return Err(ListingProblem::Unusable(format!(
            "{} isn't there. Is the disk connected?",
            place.display()
        )));
    }
    match &listing {
        Listing::Import { source, .. } => {
            engine.scan_names(source, &ScanOptions::default());
            already_imported = ImportHistory::open(history_path)
                .ok()
                .and_then(|history| {
                    let options = ImportOptions {
                        use_file_dates: true,
                        ..Default::default()
                    };
                    plan_import(&engine.scan_response, source, &options, Some(&history)).ok()
                })
                .map(|plan| plan.skipped_duplicates.into_iter().collect())
                .unwrap_or_default();
        }
        Listing::Folder(folder) => {
            engine.scan_names(folder, &ScanOptions::default());
        }
        Listing::Past { log, import } => {
            let copies = read_proofs(log)
                .map_err(|err| ListingProblem::Unusable(err.to_string()))?
                .unwrap_or_default();
            if copies.is_empty() {
                // Made before the copies were noted. The folder may well hold photos that
                // aren't Ingot's, so nothing is written there.
                engine.scan_names(&import.destination, &ScanOptions::default());
            } else {
                known = known_about(&copies);
                let mut files: Vec<PathBuf> = copies
                    .iter()
                    .filter(|copy| copy.replica.target() == PRIMARY)
                    .filter_map(|copy| Some(copy.local_path()?.to_path_buf()))
                    .collect();
                // The same photo twice on the card shares one copy.
                files.sort();
                files.dedup();
                engine.scan_file_list(&files);
                own_copies = true;
                past = copies;
            }
        }
    }

    let importing = matches!(listing, Listing::Import { .. });
    let (ignored, errors) = {
        let scan = engine
            .scan_response
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if scan.assets.is_empty() {
            let why = match scan.errors.first() {
                Some(err) => format!("Could not read {}: {err}", place.display()),
                None => format!("No photos found in {}.", place.display()),
            };
            return Err(ListingProblem::Unusable(why));
        }
        if !importing {
            // In a folder the walk saw every sidecar, so only photos that have one cost
            // a read. A list of files says nothing about its sidecars.
            let seen: HashSet<&PathBuf> = scan.ignored.iter().collect();
            for (key, asset) in &scan.assets {
                let photo = asset.files.get_prioritized().1;
                if (seen.is_empty() || seen.contains(&sidecar_path(photo)))
                    && let Some(record) = read_sidecar(photo)
                {
                    known.sidecars.insert(key.clone(), record);
                }
            }
        }
        // Only an import can leave a file behind, so only then is it worth saying.
        let ignored = if importing { scan.ignored.len() } else { 0 };
        (ignored, scan.errors.len())
    };

    if let Listing::Import {
        source,
        destinations,
        check_space: true,
        only_new,
    } = &listing
    {
        let needed = {
            let scan = engine
                .scan_response
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            scan.file_meta
                .iter()
                .filter(|(file, _)| !(*only_new && already_imported.contains(*file)))
                .map(|(_, meta)| meta.size)
                .sum()
        };
        if let Some(why) = space_problem(needed, destinations, |folder| {
            disk_space(folder).ok().map(|disk| (disk.device, disk.free))
        }) {
            return Err(ListingProblem::NoSpace {
                why,
                source: source.clone(),
                destinations: destinations.clone(),
            });
        }
    }
    let reopened = match listing {
        Listing::Past { log, import } if own_copies && !import.finalized => {
            let shown: HashSet<PathBuf> = {
                let scan = engine
                    .scan_response
                    .read()
                    .unwrap_or_else(PoisonError::into_inner);
                scan.file_meta.keys().cloned().collect()
            };
            Some(Reopened::new(import, &log, past, &shown))
        }
        _ => None,
    };
    Ok(Listed {
        engine: Arc::new(engine),
        already_imported,
        known,
        own_copies,
        reopened,
        ignored,
        errors,
    })
}

/// What an import's log says about its photos.
fn known_about(copies: &[SavedCopy]) -> Known {
    let mut known = Known::default();
    let mut elsewhere: HashMap<&Path, Vec<PathBuf>> = HashMap::new();
    for copy in copies {
        if copy.replica.target() != PRIMARY
            && let Some(path) = copy.local_path()
            && path.exists()
        {
            let others = elsewhere.entry(copy.replica.source()).or_default();
            others.push(path.to_path_buf());
        }
    }
    for copy in copies {
        let Some(path) = copy.local_path() else {
            continue;
        };
        if copy.replica.target() != PRIMARY {
            continue;
        }
        if let Some(key) = &copy.facts.decided_as {
            let keys = known.decided_as.entry(path.to_path_buf()).or_default();
            if !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        if let Some(others) = elsewhere.remove(copy.replica.source()) {
            let copies = known.other_copies.entry(path.to_path_buf()).or_default();
            copies.extend(others);
        }
    }
    known
}

/// Moves every copy that isn't of a file in `keep` to the Trash, and notes the outcome.
fn take_back(
    replicas: &[VerifiedReplica],
    keep: &HashSet<PathBuf>,
    remover: Remover,
    result: &mut FinalizeResult,
) {
    let plan = plan_removal(replicas, keep);
    result.already_there = plan.already_there.len();
    let removal = remover(&plan);
    result.sidecars_trashed = removal.sidecars_trashed.len();
    for (path, why) in &removal.failures {
        result.problems.push(format!("{}: {why}", path.display()));
    }
    result.trashed = removal.trashed;
}

/// The end of an import. An error means nothing was removed or recorded.
fn finalize(
    mut job: FinalizeJob,
    history_path: PathBuf,
    remover: Remover,
    progress: crossbeam_channel::Sender<ReplicationEvent>,
) -> Result<FinalizeResult, String> {
    // Again, though a reopened import did this when it opened: another one may have run
    // since.
    leave_shared(&mut job.removable, &job.log).map_err(io_err)?;
    let keep = &job.keep;
    let mut result = FinalizeResult {
        kept_photos: job.kept_photos,
        problems: job.problems,
        ..Default::default()
    };
    take_back(&job.removable, keep, remover, &mut result);

    // What opening this import again will show.
    let trashed: HashSet<&Path> = result.trashed.iter().map(PathBuf::as_path).collect();
    let mut kept = job.copies;
    kept.retain(|copy| {
        keep.contains(copy.replica.source())
            && copy
                .local_path()
                .is_some_and(|path| !trashed.contains(path))
    });
    if let Err(err) = write_proofs(&job.log, &kept) {
        result.problems.push(format!("Import list: {err}"));
    }

    let mut uploaded: HashSet<PathBuf> = HashSet::new();
    if let Some(drive) = job.drive {
        let mut files = vec![];
        for copy in &kept {
            let Some(local) = copy.local_path() else {
                continue;
            };
            if copy.replica.target() != PRIMARY {
                continue;
            }
            let Ok(relative) = local.strip_prefix(&job.destination) else {
                result.problems.push(format!(
                    "{} is outside the destination, so it wasn't uploaded",
                    local.display()
                ));
                continue;
            };
            files.push(UploadFile {
                info: FileInfo {
                    source: copy.replica.source().to_path_buf(),
                    relative: relative.to_path_buf(),
                    modified: copy.facts.modified,
                    src_hash: copy.replica.hash(),
                },
                local: local.to_path_buf(),
            });
        }
        let upload = upload_blocking(drive, files, Some(progress));
        for replica in &upload.verified {
            uploaded.insert(replica.source().to_path_buf());
        }
        result.uploaded = upload.verified.len();
        for failure in &upload.failures {
            result.problems.push(failure.error.to_string());
        }
    }

    // Only what was kept, and only once it is everywhere it should be.
    // By target, since a resumed import can reach the same one twice.
    let mut reached: HashMap<&Path, HashSet<TargetId>> = HashMap::new();
    for copy in &kept {
        let targets = reached.entry(copy.replica.source()).or_default();
        targets.insert(copy.replica.target());
    }
    let done: HashMap<&Path, &DuplicateKey> = kept
        .iter()
        .filter(|copy| {
            let source = copy.replica.source();
            reached[source].len() >= job.local_targets
                && (!job.wants_drive || uploaded.contains(source))
        })
        .filter_map(|copy| Some((copy.replica.source(), copy.facts.duplicate_key.as_ref()?)))
        .collect();
    let recorded = ImportHistory::open(history_path)
        .and_then(|mut history| history.record(done.into_values().cloned()));
    if let Err(err) = recorded {
        result.problems.push(format!("Import history: {err}"));
    }
    Ok(result)
}

/// Why `needed` bytes won't fit on every destination, or `None` if they will. Two
/// destinations on one disk need room for both. A disk that can't be asked is let
/// through, and the copy itself will tell.
fn space_problem(
    needed: u64,
    destinations: &[PathBuf],
    disk: impl Fn(&Path) -> Option<(u64, u64)>,
) -> Option<String> {
    let disks: Vec<Option<(u64, u64)>> = destinations.iter().map(|to| disk(to)).collect();
    destinations.iter().zip(&disks).find_map(|(to, at)| {
        let (device, free) = (*at)?;
        let copies = disks
            .iter()
            .flatten()
            .filter(|(other, _)| *other == device)
            .count() as u64;
        let total = needed.saturating_mul(copies);
        (total > free).then(|| {
            format!(
                "There isn't enough space for {}: the photos need {}, and {} is free.",
                to.display(),
                format_size(total),
                format_size(free)
            )
        })
    })
}

/// The real path of a folder that may not exist yet: its nearest existing parent is
/// resolved, so links and letter case can't hide where it is.
fn resolved(path: &Path) -> PathBuf {
    let mut rest = vec![];
    let mut at = path;
    loop {
        if let Ok(real) = at.canonicalize() {
            return rest.iter().rev().fold(real, |path, part| path.join(part));
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                at = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

fn is_inside(child: &Path, parent: &Path) -> bool {
    resolved(child).starts_with(resolved(parent))
}

/// Whether writing to `folder` would write to the source: inside the folder being
/// imported, or anywhere on a camera card.
fn on_source(folder: &Path, source: &Path) -> bool {
    if is_inside(folder, source) {
        return true;
    }
    let source = resolved(source);
    source
        .ancestors()
        .find(|at| {
            at.file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("DCIM"))
        })
        .and_then(Path::parent)
        .filter(|card| card.parent() == Some(Path::new("/Volumes")))
        .is_some_and(|card| resolved(folder).starts_with(card))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use egui_kittest::{Harness, kittest::Queryable};
    use tempfile::TempDir;

    use super::*;

    fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/ingot_core/testdata/test_exif_read")
    }

    fn paths(tmp: &TempDir) -> AppPaths {
        AppPaths {
            triage: tmp.path().join("triage.jsonl"),
            history: tmp.path().join("history.jsonl"),
            imports: tmp.path().join("imports.json"),
            settings: tmp.path().join("settings.json"),
            gdrive: tmp.path().join("missing-gdrive.json"),
        }
    }

    /// Runs frames until `done`, since background threads need real time.
    fn wait_until(
        harness: &mut Harness<'_, IngotApp>,
        what: &str,
        done: impl Fn(&IngotApp) -> bool,
    ) {
        for _ in 0..600 {
            harness.step();
            if done(harness.state()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting for: {what}");
    }

    fn harness(tmp: &TempDir, folder: Option<PathBuf>) -> Harness<'static, IngotApp> {
        let ctx = egui::Context::default();
        let app = IngotApp::new(&ctx, paths(tmp), folder);
        Harness::builder()
            .with_size(Vec2::new(1280.0, 800.0))
            .build_ui_state(|ui, app: &mut IngotApp| app.show(ui), app)
    }

    /// Fake removal: the real one fills the user's Trash. A real removal is covered by
    /// the ignored test in `sweep.rs`.
    fn delete_for_test(plan: &RemovalPlan<'_>) -> SweepReport {
        let mut report = SweepReport::default();
        for path in plan.paths() {
            std::fs::remove_file(path).unwrap();
            report.trashed.push(path.to_path_buf());
        }
        report
    }

    /// A harness with the destination chosen and the source picked: the import runs.
    fn imported(tmp: &TempDir, dest: &Path) -> Harness<'static, IngotApp> {
        let mut harness = harness(tmp, None);
        harness.state_mut().remover = delete_for_test;
        harness.state_mut().form.destination = dest.display().to_string();
        harness.state_mut().choose_source(fixture());
        wait_until(&mut harness, "the import to start", |app| {
            app.session.is_some()
        });
        harness
    }

    fn all_copied(app: &IngotApp) -> bool {
        app.library
            .as_ref()
            .is_some_and(|library| library.import_counts().pending() == 0)
    }

    fn phase(harness: &Harness<'static, IngotApp>) -> Phase {
        harness.state().session.as_ref().unwrap().phase
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .filter(|name| !name.ends_with(".tmp") && !name.ends_with(".xmp"))
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn focus_on(harness: &mut Harness<'static, IngotApp>, name: &str) {
        let library = harness.state_mut().library.as_mut().unwrap();
        let position = library
            .visible
            .iter()
            .position(|index| library.photos[*index].name == name)
            .unwrap();
        library.jump(position);
        library.selected.clear();
    }

    fn pick(harness: &mut Harness<'static, IngotApp>, name: &str) {
        focus_on(harness, name);
        harness.state_mut().apply_flag(TriageState::Accepted, false);
    }

    fn finalize(harness: &mut Harness<'static, IngotApp>, keep_unflagged: bool) {
        wait_until(harness, "the copy", all_copied);
        harness.state_mut().confirm_finalize(keep_unflagged);
        wait_until(harness, "finalize", |app| {
            app.session
                .as_ref()
                .is_some_and(|session| session.phase == Phase::Finalized)
        });
    }

    #[test]
    fn the_first_screen_asks_for_a_destination_then_a_source() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = harness(&tmp, None);
        harness.step();
        harness.step();
        harness.get_by_label_contains("Choose where the photos go");
        harness.get_by_label("Choose a destination first.");
        assert!(!harness.state().form.name.is_empty());
    }

    #[test]
    fn choosing_a_source_without_a_destination_starts_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = harness(&tmp, None);
        harness.state_mut().choose_source(fixture());
        assert!(harness.state().form.error.is_some());
        for _ in 0..20 {
            harness.step();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(harness.state().library.is_none());
        assert!(harness.state().session.is_none());
    }

    #[test]
    fn a_folder_from_the_command_line_waits_for_the_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = harness(&tmp, Some(fixture()));
        for _ in 0..10 {
            harness.step();
        }
        assert!(harness.state().session.is_none());
        assert_eq!(harness.state().suggested_source, Some(fixture()));
    }

    #[test]
    fn choosing_the_source_starts_copying_everything_and_opens_the_grid() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported(&tmp, &dest);
        assert_eq!(harness.state().view, View::Grid);
        assert_eq!(phase(&harness), Phase::Copying);
        wait_until(&mut harness, "the copy", all_copied);
        assert_eq!(files_in(&dest).len(), 4);
        assert_eq!(harness.state().copy.failed, 0);
        // The session waits for Finalize, and the import is on the list.
        assert_eq!(phase(&harness), Phase::Copying);
        assert_eq!(harness.state().imports.entries.len(), 1);
    }

    #[test]
    fn finalize_keeps_picks_and_takes_back_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported(&tmp, &dest);
        pick(&mut harness, "IMG_1800.CR2");
        finalize(&mut harness, false);

        assert_eq!(files_in(&dest), ["IMG_1800.CR2", "IMG_1800.JPG"]);
        let result = harness.state().finalize_result.clone().unwrap();
        assert_eq!(result.kept_photos, 1);
        assert_eq!(result.trashed.len(), 2);
        assert!(result.problems.is_empty(), "{:?}", result.problems);
        assert!(harness.state().imports.entries[0].finalized);
        assert_eq!(harness.state().imports.entries[0].photos, 1);
        // The source is untouched.
        assert_eq!(files_in(&fixture()).len(), 4);
    }

    #[test]
    fn finalize_can_keep_unflagged_photos() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported(&tmp, &dest);
        focus_on(&mut harness, "IMG_1868.JPG");
        harness.state_mut().apply_flag(TriageState::Rejected, false);
        // A rejected photo may already be copied; Finalize takes it back either way.
        harness.state_mut().confirm_finalize(true);
        wait_until(&mut harness, "finalize", |app| {
            app.session
                .as_ref()
                .is_some_and(|session| session.phase == Phase::Finalized)
        });
        assert_eq!(
            files_in(&dest),
            ["IMG_1800.CR2", "IMG_1800.JPG", "IMG_1939.CR2"]
        );
    }

    #[test]
    fn finalize_never_takes_a_file_that_was_already_there() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::copy(fixture().join("IMG_1868.JPG"), dest.join("IMG_1868.JPG")).unwrap();
        let mut harness = imported(&tmp, &dest);
        pick(&mut harness, "IMG_1800.CR2");
        finalize(&mut harness, false);

        assert!(dest.join("IMG_1868.JPG").exists());
        assert!(!dest.join("IMG_1939.CR2").exists());
        assert_eq!(
            harness
                .state()
                .finalize_result
                .as_ref()
                .unwrap()
                .already_there,
            1
        );
    }

    #[test]
    fn a_rejected_photo_is_held_back_and_returns_when_unflagged() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = harness(&tmp, None);
        harness.state_mut().form.destination = dest.display().to_string();
        harness.state_mut().choose_source(fixture());
        wait_until(&mut harness, "start", |app| app.session.is_some());
        harness.state_mut().library.as_mut().unwrap().jump(2);
        harness.state_mut().apply_flag(TriageState::Rejected, false);
        let held_or_done = {
            let counts = harness.state().library.as_ref().unwrap().import_counts();
            counts.rejects == 1 && counts.pending() <= 3
        };
        assert!(held_or_done);
        // Clearing the flag brings it back, so everything ends up copied.
        harness.state_mut().apply_flag(TriageState::Rejected, false);
        wait_until(&mut harness, "the copy", all_copied);
        wait_until(&mut harness, "all files", |_| files_in(&dest).len() == 4);
    }

    #[test]
    fn drive_gets_nothing_until_finalize_and_then_only_what_was_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let drive_root = tmp.path().join("drive");
        let mut harness = harness(&tmp, None);
        harness.state_mut().remover = delete_for_test;
        harness.state_mut().drive_override = Some(Arc::new(LocalTarget::new(
            TargetId(DRIVE_TARGET_ID),
            Target {
                root: drive_root.clone(),
                kind: TargetKind::Network,
                write_permits: 2,
            },
        )));
        harness.state_mut().form.gdrive = true;
        harness.state_mut().form.destination = dest.display().to_string();
        harness.state_mut().choose_source(fixture());
        wait_until(&mut harness, "start", |app| app.session.is_some());

        wait_until(&mut harness, "the copy", all_copied);
        assert_eq!(files_in(&dest).len(), 4);
        assert!(files_in(&drive_root).is_empty());

        pick(&mut harness, "IMG_1939.CR2");
        finalize(&mut harness, false);
        assert_eq!(files_in(&drive_root), ["IMG_1939.CR2"]);
        assert_eq!(files_in(&dest), ["IMG_1939.CR2"]);
        assert_eq!(
            harness.state().finalize_result.as_ref().unwrap().uploaded,
            1
        );
    }

    #[test]
    fn a_second_copy_follows_the_same_removal_rule() {
        let tmp = tempfile::tempdir().unwrap();
        let (dest, second) = (tmp.path().join("photos"), tmp.path().join("backup"));
        let mut harness = harness(&tmp, None);
        harness.state_mut().remover = delete_for_test;
        harness.state_mut().form.second_copy = second.display().to_string();
        harness.state_mut().form.destination = dest.display().to_string();
        harness.state_mut().choose_source(fixture());
        wait_until(&mut harness, "start", |app| app.session.is_some());
        pick(&mut harness, "IMG_1939.CR2");
        finalize(&mut harness, false);
        assert_eq!(files_in(&dest), ["IMG_1939.CR2"]);
        assert_eq!(files_in(&second), ["IMG_1939.CR2"]);
    }

    /// The real flow on a simulated 20 MB/s card, where the copy of these 77 MB takes
    /// seconds. Warm fixtures alone hid the bug where pictures never seemed to come.
    fn imported_on_slow_card(tmp: &TempDir, dest: &Path) -> Harness<'static, IngotApp> {
        imported_on_card_at(tmp, dest, 20_000_000)
    }

    /// Stop tests use a slower card. After the first copy lands, this leaves about 6 s
    /// for the stop to arrive, even with the whole suite loading the machine.
    fn imported_on_card_at(
        tmp: &TempDir,
        dest: &Path,
        bytes_per_second: u64,
    ) -> Harness<'static, IngotApp> {
        let mut harness = harness(tmp, None);
        harness.state_mut().remover = delete_for_test;
        harness.state_mut().engine_config = EngineConfig {
            simulated_card_speed: Some(bytes_per_second),
            ..Default::default()
        };
        harness.state_mut().form.destination = dest.display().to_string();
        harness.state_mut().choose_source(fixture());
        wait_until(&mut harness, "start", |app| app.session.is_some());
        harness
    }

    #[test]
    fn thumbnails_show_in_the_grid_while_the_copy_is_still_running() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported_on_slow_card(&tmp, &dest);
        wait_until(&mut harness, "thumbnails", |app| app.headers_done);
        // A texture reached the grid for each photo on screen, not just the store.
        let textures = {
            let app = harness.state_mut();
            let photos = app.library.as_ref().unwrap().photos.clone();
            let ctx = app.ctx.clone();
            let mut count = 0;
            for _ in 0..200 {
                app.images.collect(&ctx);
                count = photos
                    .iter()
                    .filter(|photo| app.texture_for(photo, false).is_some())
                    .count();
                if count == photos.len() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            count
        };
        assert_eq!(textures, 3);
        let counts = harness.state().library.as_ref().unwrap().import_counts();
        assert!(counts.pending() > 0, "the copy had already finished");
        assert!(!harness.state().previews_done);
    }

    #[test]
    fn stopping_keeps_finished_copies_and_culling_and_can_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported_on_card_at(&tmp, &dest, 8_000_000);
        wait_until(&mut harness, "one copy", |app| {
            app.library.as_ref().unwrap().import_counts().copied >= 1
        });
        harness.state_mut().stop_import(false);
        wait_until(&mut harness, "stopped", |app| {
            app.session.as_ref().unwrap().phase == Phase::Stopped
        });
        harness.state_mut().stop_result = None;
        let (copied, kept) = {
            let library = harness.state().library.as_ref().unwrap();
            (library.import_counts().copied, files_in(&dest).len())
        };
        assert!(copied < 4, "{copied}");
        assert_eq!(kept, copied);
        assert!(
            std::fs::read_dir(&dest)
                .unwrap()
                .flatten()
                .all(|entry| { entry.path().extension().is_none_or(|x| x != "tmp") })
        );

        // Culling isn't affected, and the photos are still open.
        harness.key_press(Key::Num3);
        harness.step();
        let library = harness.state().library.as_ref().unwrap();
        assert_eq!(library.import_counts().rated, 1);
        assert_eq!(library.photos.len(), 3);

        // Resuming copies only what is missing.
        harness.state_mut().resume_import();
        assert_eq!(phase(&harness), Phase::Copying);
        wait_until(&mut harness, "the rest", all_copied);
        assert_eq!(files_in(&dest).len(), 4);
        let library = harness.state().library.as_ref().unwrap();
        assert!(
            library
                .replicas
                .iter()
                .all(|replica| replica.newly_written())
        );
    }

    #[test]
    fn stopping_can_take_back_the_copies_made() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported_on_card_at(&tmp, &dest, 8_000_000);
        wait_until(&mut harness, "one copy", |app| {
            app.library.as_ref().unwrap().import_counts().copied >= 1
        });
        harness.state_mut().stop_import(true);
        wait_until(&mut harness, "stopped", |app| {
            app.session.as_ref().unwrap().phase == Phase::Stopped
        });
        assert!(files_in(&dest).is_empty());
        assert!(
            !harness
                .state()
                .stop_result
                .as_ref()
                .unwrap()
                .trashed
                .is_empty()
        );
        assert_eq!(files_in(&fixture()).len(), 4);
    }

    #[test]
    fn finalize_after_a_stop_finishes_what_was_chosen() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported_on_slow_card(&tmp, &dest);
        pick(&mut harness, "IMG_1939.CR2");
        harness.state_mut().stop_import(false);
        wait_until(&mut harness, "stopped", |app| {
            app.session.as_ref().unwrap().phase == Phase::Stopped
        });
        harness.state_mut().stop_result = None;
        harness.state_mut().confirm_finalize(false);
        wait_until(&mut harness, "finalize", |app| {
            app.session.as_ref().unwrap().phase == Phase::Finalized
        });
        assert_eq!(files_in(&dest), ["IMG_1939.CR2"]);
    }

    #[test]
    fn the_finalize_dialog_shows_what_will_be_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported(&tmp, &dest);
        wait_until(&mut harness, "the copy", all_copied);
        pick(&mut harness, "IMG_1800.CR2");
        harness.state_mut().finalize = Some(FinalizeDialog {
            keep_unflagged: false,
        });
        for _ in 0..5 {
            harness.step();
        }
        assert!(harness.get_all_by_label("Finalize import").count() >= 1);
        harness.get_by_label("These go to the Trash:");
        harness.get_by_label_contains("IMG_1939.CR2");
        assert!(dest.join("IMG_1939.CR2").exists());
        // Nothing has happened yet.
        assert_eq!(phase(&harness), Phase::Copying);
    }

    #[test]
    fn only_kept_photos_count_as_imported_next_time() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported(&tmp, &dest);
        pick(&mut harness, "IMG_1800.CR2");
        finalize(&mut harness, false);
        harness.state_mut().finalize_result = None;

        harness.state_mut().form.destination = tmp.path().join("again").display().to_string();
        harness.state_mut().choose_source(fixture());
        wait_until(&mut harness, "the second import", |app| {
            app.session
                .as_ref()
                .is_some_and(|session| session.phase == Phase::Copying)
        });
        let library = harness.state().library.as_ref().unwrap();
        assert_eq!(library.already_imported.len(), 1);
    }

    #[test]
    fn a_new_import_is_refused_while_files_are_still_copying() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported(&tmp, &dest);
        wait_until(&mut harness, "the copy", all_copied);
        // Asking for a target no file has reached leaves every file on its way.
        harness.state_mut().library.as_mut().unwrap().target_count = 99;
        assert!(!harness.state_mut().leave_session());
        assert!(harness.state().session.is_some());

        harness.state_mut().library.as_mut().unwrap().target_count = 1;
        harness.state_mut().session.as_mut().unwrap().phase = Phase::Finalizing;
        assert!(!harness.state_mut().leave_session());
        harness.state_mut().session.as_mut().unwrap().phase = Phase::Copying;
        assert!(harness.state_mut().leave_session());
    }

    #[test]
    fn imports_are_named_and_renamed_and_survive_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = harness(&tmp, None);
        harness.state_mut().form.name = "Wedding".to_string();
        harness.state_mut().form.destination = dest.display().to_string();
        harness.state_mut().choose_source(fixture());
        wait_until(&mut harness, "start", |app| app.session.is_some());
        harness.step();
        assert!(harness.get_all_by_label("Wedding").count() >= 1);
        assert_eq!(harness.state().session.as_ref().unwrap().name, "Wedding");

        let id = harness.state().session.as_ref().unwrap().id;
        harness
            .state_mut()
            .imports
            .rename(id, "Anna and Tom")
            .unwrap();
        let log = ImportLog::open(paths(&tmp).imports);
        assert_eq!(log.entries[0].name, "Anna and Tom");
    }

    #[test]
    fn culling_works_while_previews_arrive_and_develop_renders() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported(&tmp, &dest);

        // Rate before previews or copies have finished.
        harness.key_press(Key::Num4);
        harness.step();
        harness.key_press(Key::X);
        harness.step();
        {
            let library = harness.state().library.as_ref().unwrap();
            assert_eq!(library.import_counts().rejects, 1);
            let first = library.photos[library.visible[0]].key.clone();
            assert_eq!(library.decisions(&first).0, 4);
            // Rejecting moved on to the next photo.
            assert_eq!(library.focus, 1);
        }

        wait_until(&mut harness, "previews", |app| app.previews_done);

        harness.key_press(Key::E);
        harness.step();
        assert_eq!(harness.state().view, View::Loupe);
        harness.key_press(Key::Z);
        wait_until(&mut harness, "1:1 image", |app| app.full.is_some());
        harness.key_press(Key::Escape);
        harness.step();

        let raw_position = {
            let library = harness.state().library.as_ref().unwrap();
            library
                .visible
                .iter()
                .position(|i| library.photos[*i].raw.is_some())
                .unwrap()
        };
        harness
            .state_mut()
            .library
            .as_mut()
            .unwrap()
            .jump(raw_position);
        harness.key_press(Key::D);
        wait_until(&mut harness, "develop render", |app| app.rendered.is_some());
        harness.get_by_label("Exposure");

        harness.state_mut().params.exposure = 1.0;
        harness.state_mut().commit_params();
        harness.step();
        harness.step();
        let photo = {
            let library = harness.state().library.as_ref().unwrap();
            library.focused().unwrap().clone()
        };
        let saved = harness
            .state()
            .library
            .as_ref()
            .unwrap()
            .develop_params(&photo);
        assert_eq!(saved.exposure, 1.0);
    }

    /// A second card, with a different photo at the same path as one on the first.
    fn put_card(at: &Path, from: &str, to: &str, taken: u64) {
        let _ = std::fs::remove_dir_all(at);
        std::fs::create_dir_all(at).unwrap();
        std::fs::copy(fixture().join(from), at.join(to)).unwrap();
        // The fixtures all carry the time they were checked out.
        let taken = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + taken);
        let file = std::fs::File::options().write(true).open(at.join(to));
        file.unwrap().set_modified(taken).unwrap();
    }

    fn picture_of(harness: &mut Harness<'static, IngotApp>, index: usize) -> [usize; 2] {
        for _ in 0..400 {
            harness.step();
            let app = harness.state_mut();
            let photo = app.library.as_ref().unwrap().photos[index].clone();
            if let Some(texture) = app.texture_for(&photo, false) {
                return texture.size();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("no picture arrived");
    }

    #[test]
    fn a_second_card_with_the_same_file_names_shows_its_own_photos_and_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let card = tmp.path().join("EOS_DIGITAL/DCIM");
        // A portrait first, then a landscape under the same name.
        put_card(&card, "IMG_1800.JPG", "IMG_0001.JPG", 0);
        let mut harness = harness(&tmp, None);
        harness.state_mut().form.destination = tmp.path().join("a").display().to_string();
        harness.state_mut().choose_source(card.clone());
        wait_until(&mut harness, "the first card", |app| {
            app.previews_done && all_copied(app)
        });
        let [width, height] = picture_of(&mut harness, 0);
        assert!(height > width);
        harness.state_mut().params.exposure = 3.0;
        harness.state_mut().commit_params();
        harness.step();

        put_card(&card, "IMG_1868.JPG", "IMG_0001.JPG", 3600);
        harness.state_mut().form.destination = tmp.path().join("b").display().to_string();
        harness.state_mut().choose_source(card);
        wait_until(&mut harness, "the second card", |app| {
            app.library.is_some() && app.previews_done
        });
        let [width, height] = picture_of(&mut harness, 0);
        assert!(width > height, "the first card's photo is still showing");
        assert_eq!(harness.state().params, DevelopParams::default());
    }

    #[test]
    fn late_results_from_the_folder_before_are_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = imported(&tmp, &tmp.path().join("photos"));
        wait_until(&mut harness, "previews", |app| app.previews_done);
        let before = harness.state().outbox();
        harness.state_mut().opened += 1;
        harness.state_mut().previews_done = false;
        before.send(Msg::Load(LoadEvent::PreviewsDone));
        harness.step();
        assert!(!harness.state().previews_done);
        harness
            .state()
            .outbox()
            .send(Msg::Load(LoadEvent::PreviewsDone));
        harness.step();
        assert!(harness.state().previews_done);
    }

    #[test]
    fn culling_keys_still_work_after_tab_hides_the_panels() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = imported(&tmp, &tmp.path().join("photos"));
        harness.step();
        harness.key_press(Key::Tab);
        for _ in 0..4 {
            harness.step();
        }
        assert!(!harness.state().show_panels);
        harness.key_press(Key::Num5);
        harness.step();
        // Space would otherwise press whichever button Tab had reached.
        harness.key_press(Key::Space);
        harness.step();
        harness.step();
        let counts = harness.state().library.as_ref().unwrap().import_counts();
        assert_eq!((counts.rated, counts.picks), (1, 1));
        assert!(!harness.state().import_open);
    }

    #[test]
    fn before_and_after_shows_the_photo_without_its_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = imported(&tmp, &tmp.path().join("photos"));
        focus_on(&mut harness, "IMG_1939.CR2");
        harness.key_press(Key::D);
        wait_until(&mut harness, "the first render", |app| {
            app.rendered.is_some()
        });
        let histogram = |app: &IngotApp| {
            app.rendered
                .as_ref()
                .map(|(_, _, histogram)| histogram.clone())
        };
        let plain = histogram(harness.state());

        harness.state_mut().params.exposure = 3.0;
        harness.state_mut().commit_params();
        wait_until(&mut harness, "the edit", |app| histogram(app) != plain);
        harness.key_press(Key::Backslash);
        wait_until(&mut harness, "before", |app| histogram(app) == plain);
        harness.key_press(Key::Backslash);
        wait_until(&mut harness, "after", |app| histogram(app) != plain);
    }

    #[test]
    fn a_photo_that_cannot_be_zoomed_is_read_once_and_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        let card = tmp.path().join("card");
        std::fs::create_dir_all(&card).unwrap();
        std::fs::write(card.join("BAD.JPG"), b"not a photo").unwrap();
        let mut harness = harness(&tmp, None);
        harness.state_mut().open_folder(card);
        wait_until(&mut harness, "the folder", |app| app.previews_done);
        harness.key_press(Key::Z);
        wait_until(&mut harness, "the failure", |app| app.full_error.is_some());
        for _ in 0..5 {
            harness.step();
            assert!(harness.state().full_loading.is_none(), "it tried again");
        }
    }

    #[test]
    fn rejecting_in_compare_rejects_one_photo() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = imported(&tmp, &tmp.path().join("photos"));
        harness.state_mut().library.as_mut().unwrap().select_all();
        harness.key_press(Key::N);
        harness.step();
        harness.key_press(Key::ArrowRight);
        harness.step();
        harness.key_press(Key::X);
        harness.step();
        let app = harness.state();
        let library = app.library.as_ref().unwrap();
        assert_eq!(library.import_counts().rejects, 1);
        assert_eq!(
            library.decisions(&library.photos[1].key).1,
            TriageState::Rejected
        );
        // Still comparing all three, on the same one.
        assert_eq!((app.survey.len(), app.survey_focus), (3, 1));
    }

    #[test]
    fn undo_brings_a_rejected_photo_back_into_the_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported_on_card_at(&tmp, &dest, 8_000_000);
        harness.state_mut().library.as_mut().unwrap().jump(2);
        harness.key_press(Key::X);
        harness.step();
        let rejects = |harness: &Harness<'static, IngotApp>| {
            let library = harness.state().library.as_ref().unwrap();
            library.import_counts().rejects
        };
        assert_eq!(rejects(&harness), 1);
        let command = egui::Modifiers::COMMAND;
        harness.key_press_modifiers(command, Key::Z);
        harness.step();
        assert_eq!(rejects(&harness), 0);
        wait_until(&mut harness, "every file", |app| {
            all_copied(app) && files_in(&dest).len() == 4
        });
    }

    #[test]
    fn settings_paste_onto_the_whole_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = imported(&tmp, &tmp.path().join("photos"));
        harness.step();
        harness.state_mut().params.exposure = 2.0;
        harness.state_mut().commit_params();
        harness.step();
        let both = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
        harness.key_press_modifiers(both, Key::C);
        harness.step();
        harness.key_press_modifiers(egui::Modifiers::COMMAND, Key::A);
        harness.step();
        harness.key_press_modifiers(both, Key::V);
        harness.step();
        harness.step();
        let library = harness.state().library.as_ref().unwrap();
        for photo in &library.photos {
            assert_eq!(
                library.develop_params(photo).exposure,
                2.0,
                "{}",
                photo.name
            );
        }
    }

    #[test]
    fn an_import_can_be_opened_again_with_its_ratings_after_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        // Something else in the same folder, which isn't part of the import.
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::copy(fixture().join("IMG_1868.JPG"), dest.join("OTHER.JPG")).unwrap();
        {
            let mut harness = harness(&tmp, None);
            harness.state_mut().remover = delete_for_test;
            // Renaming changes what the saved ratings are found by.
            harness.state_mut().form.rename = true;
            harness.state_mut().form.template = "trip-{seq:3}".to_string();
            harness.state_mut().form.destination = dest.display().to_string();
            harness.state_mut().choose_source(fixture());
            wait_until(&mut harness, "start", |app| app.session.is_some());
            pick(&mut harness, "IMG_1800.CR2");
            harness.state_mut().library.as_mut().unwrap().rate(4, false);
            finalize(&mut harness, false);
            harness.state_mut().shut_down();
        }

        let mut harness = harness(&tmp, None);
        // The destination is remembered, so the next import needs only a source.
        assert_eq!(harness.state().form.destination, dest.display().to_string());
        let id = harness.state().imports.entries[0].id;
        harness.state_mut().open_import(id);
        wait_until(&mut harness, "the import", |app| app.previews_done);
        let app = harness.state();
        assert!(app.session.is_none());
        let library = app.library.as_ref().unwrap();
        assert_eq!(library.photos.len(), 1);
        let photo = library.photos[0].clone();
        assert_eq!(photo.files.len(), 2);
        assert_eq!(library.decisions(&photo.key), (4, TriageState::Accepted));

        // Culling carries on, and lands in the sidecar beside the copies.
        harness.key_press(Key::Num2);
        harness.step();
        let library = harness.state().library.as_ref().unwrap();
        library.sidecars_flushed().recv().unwrap();
        let record = ingot_core::read_sidecar(&photo.files[0]).unwrap();
        assert_eq!(record.rating, 2);
    }

    #[test]
    fn an_import_cut_short_can_still_be_opened() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        {
            let mut harness = imported(&tmp, &dest);
            wait_until(&mut harness, "the copy", all_copied);
        }
        let mut harness = harness(&tmp, None);
        let id = harness.state().imports.entries[0].id;
        harness.state_mut().open_import(id);
        wait_until(&mut harness, "the import", |app| app.library.is_some());
        assert_eq!(harness.state().library.as_ref().unwrap().photos.len(), 3);
        assert!(harness.state().reopened.is_some());
    }

    #[test]
    fn an_old_import_without_a_file_list_opens_but_nothing_is_written_beside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("photos");
        std::fs::create_dir_all(&folder).unwrap();
        // Not necessarily Ingot's copy: without a list there is no telling.
        std::fs::copy(fixture().join("IMG_1868.JPG"), folder.join("A.JPG")).unwrap();
        let mut harness = harness(&tmp, None);
        let entry = ImportEntry {
            id: 5,
            name: "Old".into(),
            destination: folder.clone(),
            photos: 1,
            finalized: false,
            second_copy: None,
            gdrive: false,
        };
        harness.state_mut().imports.add(entry).unwrap();
        harness.state_mut().open_import(5);
        wait_until(&mut harness, "the import", |app| app.library.is_some());
        harness.key_press(Key::Num5);
        harness.key_press(Key::A);
        harness.step();
        let library = harness.state().library.as_ref().unwrap();
        assert_eq!(library.import_counts().rated, 1);
        assert!(!library.auto_advance);
        library.sidecars_flushed().recv().unwrap();
        assert!(!folder.join("A.xmp").exists());
        // Without proofs there is nothing Finalize may take back.
        assert!(harness.state().reopened.is_none());

        // How the photographer works carries over to the next folder.
        harness.state_mut().open_folder(fixture());
        wait_until(&mut harness, "the folder", |app| app.library.is_some());
        assert!(!harness.state().library.as_ref().unwrap().auto_advance);
    }

    #[test]
    fn opening_a_folder_copies_nothing_and_writes_nothing_there() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("old photos");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::copy(fixture().join("IMG_1868.JPG"), folder.join("A.JPG")).unwrap();
        let mut harness = harness(&tmp, None);
        harness.state_mut().open_folder(folder.clone());
        wait_until(&mut harness, "the folder", |app| app.previews_done);
        harness.key_press(Key::Num5);
        harness.key_press(Key::P);
        harness.step();
        let app = harness.state();
        assert!(app.session.is_none() && app.imports.entries.is_empty());
        let library = app.library.as_ref().unwrap();
        assert_eq!(library.import_counts().picks, 1);
        library.sidecars_flushed().recv().unwrap();
        let names: Vec<_> = std::fs::read_dir(&folder).unwrap().flatten().collect();
        assert_eq!(names.len(), 1, "{names:?}");

        // The next visit remembers.
        harness.state_mut().open_folder(folder);
        wait_until(&mut harness, "the folder again", |app| {
            app.library.is_some()
        });
        let library = harness.state().library.as_ref().unwrap();
        assert_eq!(library.import_counts().rated, 1);
    }

    #[test]
    fn folders_that_cannot_be_opened_say_why_and_start_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let mut harness = harness(&tmp, None);
        harness.state_mut().form.destination = tmp.path().join("out").display().to_string();
        for (source, why) in [
            (empty, "No photos found"),
            (tmp.path().join("unplugged"), "Is the disk connected?"),
        ] {
            harness.state_mut().choose_source(source);
            wait_until(&mut harness, "the answer", |app| !app.scanning);
            let app = harness.state();
            assert!(app.form.error.as_ref().unwrap().contains(why));
            assert!(app.library.is_none() && app.session.is_none());
            assert!(app.imports.entries.is_empty());
        }
        assert!(!tmp.path().join("out").exists());
    }

    #[test]
    fn a_destination_on_the_source_or_not_a_full_path_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = harness(&tmp, None);
        let mut refused = |destination: String, second: String| {
            let app = harness.state_mut();
            app.form.destination = destination;
            app.form.second_copy = second;
            app.choose_source(fixture());
            assert!(!app.scanning, "it started");
            app.form.error.clone().unwrap()
        };
        let inside = fixture().join("copies").display().to_string();
        let fine = tmp.path().join("a").display().to_string();
        assert!(refused(inside.clone(), String::new()).contains("never writes there"));
        assert!(refused(fine.clone(), inside).contains("never writes there"));
        assert!(refused(fine.clone(), fine).contains("same folder"));
        assert!(refused("Photos".into(), String::new()).contains("full folder path"));
        assert!(!fixture().join("copies").exists());
    }

    #[test]
    fn a_camera_card_is_off_limits_as_a_whole() {
        let source = Path::new("/Volumes/EOS_DIGITAL/DCIM/100CANON");
        assert!(on_source(Path::new("/Volumes/EOS_DIGITAL/backup"), source));
        assert!(!on_source(Path::new("/Volumes/Photos/backup"), source));
        // One folder of an ordinary disk to another is fine.
        let folder = Path::new("/Volumes/Photos/old");
        assert!(!on_source(Path::new("/Volumes/Photos/new"), folder));
        assert!(on_source(Path::new("/Volumes/Photos/old/new"), folder));
    }

    #[test]
    fn a_full_disk_is_noticed_before_copying() {
        let folders = [PathBuf::from("/a"), PathBuf::from("/b")];
        let disks = |a, b| move |path: &Path| Some(if path == Path::new("/a") { a } else { b });
        assert_eq!(space_problem(50, &folders, disks((1, 60), (2, 60))), None);
        // Two copies on one disk need twice the room.
        assert!(space_problem(50, &folders, disks((1, 60), (1, 60))).is_some());
        let why = space_problem(
            50_000_000,
            &folders,
            disks((1, 60_000_000), (2, 10_000_000)),
        );
        assert!(why.unwrap().contains("/b"));
        assert_eq!(space_problem(u64::MAX, &folders, |_| None), None);
    }

    #[test]
    fn picks_export_with_their_edits_and_never_to_the_source() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("exports");
        let mut harness = imported(&tmp, &tmp.path().join("photos"));
        // Edited and picked, then left out of the export itself: developing a whole RAW
        // takes half a minute in a debug build, and `export.rs` tests that.
        pick(&mut harness, "IMG_1939.CR2");
        harness.step();
        harness.state_mut().params.exposure = 2.0;
        harness.state_mut().commit_params();
        harness.step();
        let items = harness.state().export_items(ExportScope::Picks);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].params.exposure, 2.0);
        assert!(items[0].raw.is_some());
        harness.state_mut().apply_flag(TriageState::Pending, false);

        pick(&mut harness, "IMG_1868.JPG");
        harness.state_mut().open_export();
        harness.step();
        {
            let form = harness.state_mut().export_form.as_mut().unwrap();
            form.scope = ExportScope::Picks;
            form.long_edge = Some(1080);
            form.folder = fixture().join("exports").display().to_string();
        }
        harness.state_mut().start_export();
        let error = harness.state().export_form.as_ref().unwrap().error.clone();
        assert!(error.unwrap().contains("card"));
        assert!(!fixture().join("exports").exists());

        harness.state_mut().export_form.as_mut().unwrap().folder = out.display().to_string();
        harness.state_mut().start_export();
        assert!(harness.state().is_busy());
        wait_until(&mut harness, "the export", |app| app.export.is_none());
        assert_eq!(files_in(&out), ["IMG_1868.jpg"]);
        assert_eq!(harness.state().settings.export_long_edge, Some(1080));
    }

    #[test]
    fn quitting_asks_only_while_something_is_running() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = imported_on_card_at(&tmp, &tmp.path().join("photos"), 1_000_000);
        assert!(harness.state().is_busy());
        harness.state_mut().quit_dialog = true;
        for _ in 0..4 {
            harness.step();
        }
        harness.get_by_label_contains("still being copied");
        harness.get_by_label("Keep working").click();
        harness.step();
        harness.step();
        assert!(!harness.state().quit_dialog && !harness.state().quit_confirmed);

        // Esc is the safe way out of any dialog.
        harness.state_mut().finalize = Some(FinalizeDialog {
            keep_unflagged: false,
        });
        harness.state_mut().quit_dialog = true;
        for _ in 0..4 {
            harness.key_press(Key::Escape);
            harness.step();
            harness.step();
        }
        assert!(harness.state().finalize.is_none() && !harness.state().quit_dialog);
        assert_eq!(phase(&harness), Phase::Copying);

        // Once everything is copied there is nothing to lose: Finalize can wait.
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = imported(&tmp, &tmp.path().join("photos"));
        wait_until(&mut harness, "the copy", all_copied);
        assert!(!harness.state().is_busy());
    }

    /// Starts Ingot again and opens the first import on the list.
    fn reopened(tmp: &TempDir) -> Harness<'static, IngotApp> {
        let mut harness = harness(tmp, None);
        harness.state_mut().remover = delete_for_test;
        let id = harness.state().imports.entries[0].id;
        harness.state_mut().open_import(id);
        wait_until(&mut harness, "the import", |app| app.library.is_some());
        harness
    }

    fn finalize_again(harness: &mut Harness<'static, IngotApp>, keep_unflagged: bool) {
        assert!(harness.state().reopened.is_some());
        harness.state_mut().confirm_finalize(keep_unflagged);
        assert!(harness.state().is_busy());
        wait_until(harness, "finalize", |app| {
            app.finalize_result.is_some() && !app.scanning
        });
    }

    #[test]
    fn an_import_closed_before_finalize_can_be_finalized_after_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let (dest, second) = (tmp.path().join("photos"), tmp.path().join("backup"));
        // Not part of the import, so never to be touched.
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::copy(fixture().join("IMG_1868.JPG"), dest.join("OTHER.JPG")).unwrap();
        {
            let mut harness = harness(&tmp, None);
            let form = &mut harness.state_mut().form;
            form.rename = true;
            form.template = "trip-{seq:3}".to_string();
            form.second_copy = second.display().to_string();
            form.destination = dest.display().to_string();
            harness.state_mut().choose_source(fixture());
            wait_until(&mut harness, "start", |app| app.session.is_some());
            pick(&mut harness, "IMG_1800.CR2");
            wait_until(&mut harness, "the copy", all_copied);
            harness.state_mut().shut_down();
        }
        assert_eq!((files_in(&dest).len(), files_in(&second).len()), (5, 4));
        // The pick has to be found by the photo's name on the card, not only in a sidecar.
        for dir in [&dest, &second] {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                if entry.path().extension().is_some_and(|e| e == "xmp") {
                    std::fs::remove_file(entry.path()).unwrap();
                }
            }
        }

        let mut harness = reopened(&tmp);
        let library = harness.state().library.as_ref().unwrap();
        assert_eq!(library.photos.len(), 3);
        assert_eq!(library.import_counts().picks, 1);
        let picked = library
            .photos
            .iter()
            .find(|photo| library.decisions(&photo.key).1 == TriageState::Accepted)
            .unwrap()
            .clone();
        assert_eq!(picked.files.len(), 2);

        // A rating given now reaches the second copy too.
        focus_on(&mut harness, &picked.name);
        let library = harness.state_mut().library.as_mut().unwrap();
        library.rate(5, false);
        library.sidecars_flushed().recv().unwrap();
        let sidecar = Path::new(&picked.name).with_extension("xmp");
        for dir in [&dest, &second] {
            let record = read_sidecar(&dir.join(&sidecar)).unwrap();
            assert_eq!((record.rating, record.state), (5, TriageState::Accepted));
        }

        // The window says what will go before anything does.
        harness.state_mut().finalize = Some(FinalizeDialog {
            keep_unflagged: false,
        });
        for _ in 0..4 {
            harness.step();
        }
        harness.get_by_label("4");
        harness.get_by_label("copies to Trash");
        harness.state_mut().finalize = None;
        finalize_again(&mut harness, false);

        let mut kept: Vec<String> = picked
            .files
            .iter()
            .map(|file| file.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        kept.sort();
        assert_eq!(files_in(&second), kept);
        kept.insert(0, "OTHER.JPG".to_string());
        assert_eq!(files_in(&dest), kept);
        assert_eq!(files_in(&fixture()).len(), 4);

        let app = harness.state();
        let result = app.finalize_result.as_ref().unwrap();
        assert_eq!((result.kept_photos, result.trashed.len()), (1, 4));
        assert!(result.problems.is_empty(), "{:?}", result.problems);
        let entry = &app.imports.entries[0];
        assert!(entry.finalized);
        assert_eq!(entry.photos, 1);
        // What is on screen is what is left, and it can't be finalized twice.
        assert_eq!(app.library.as_ref().unwrap().photos.len(), 1);
        assert!(app.reopened.is_none());

        // Only what was kept counts as imported.
        let history = std::fs::read_to_string(tmp.path().join("history.jsonl")).unwrap();
        assert_eq!(history.lines().count(), 2);
        assert!(history.to_lowercase().contains("img_1800"));
    }

    #[test]
    fn a_reopened_import_leaves_what_another_import_counts_on() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        {
            let mut harness = imported(&tmp, &dest);
            pick(&mut harness, "IMG_1939.CR2");
            wait_until(&mut harness, "the copy", all_copied);
            harness.state_mut().shut_down();
        }
        // The same card imported again to the same place. It finds everything there.
        {
            let mut harness = imported(&tmp, &dest);
            wait_until(&mut harness, "the copy", all_copied);
            harness.state_mut().shut_down();
        }
        let mut harness = reopened(&tmp);
        finalize_again(&mut harness, false);
        assert_eq!(files_in(&dest).len(), 4);
        let result = harness.state().finalize_result.clone().unwrap();
        assert_eq!((result.trashed.len(), result.already_there), (0, 3));
    }

    #[test]
    fn a_reopened_import_touches_nothing_it_cannot_show() {
        let tmp = tempfile::tempdir().unwrap();
        let (dest, second) = (tmp.path().join("photos"), tmp.path().join("backup"));
        {
            let mut harness = harness(&tmp, None);
            harness.state_mut().form.second_copy = second.display().to_string();
            harness.state_mut().form.destination = dest.display().to_string();
            harness.state_mut().choose_source(fixture());
            wait_until(&mut harness, "start", |app| app.session.is_some());
            pick(&mut harness, "IMG_1939.CR2");
            wait_until(&mut harness, "the copy", all_copied);
            harness.state_mut().shut_down();
        }
        // Lost from the first disk, so the second copy is the only one left.
        std::fs::remove_file(dest.join("IMG_1868.JPG")).unwrap();
        let mut harness = reopened(&tmp);
        finalize_again(&mut harness, false);
        assert_eq!(files_in(&dest), ["IMG_1939.CR2"]);
        assert_eq!(files_in(&second), ["IMG_1868.JPG", "IMG_1939.CR2"]);
    }

    #[test]
    fn a_second_disk_that_is_not_connected_is_said_and_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let (dest, second) = (tmp.path().join("photos"), tmp.path().join("backup"));
        {
            let mut harness = harness(&tmp, None);
            harness.state_mut().form.second_copy = second.display().to_string();
            harness.state_mut().form.destination = dest.display().to_string();
            harness.state_mut().choose_source(fixture());
            wait_until(&mut harness, "start", |app| app.session.is_some());
            pick(&mut harness, "IMG_1939.CR2");
            wait_until(&mut harness, "the copy", all_copied);
            harness.state_mut().shut_down();
        }
        let away = tmp.path().join("unplugged");
        std::fs::rename(&second, &away).unwrap();
        let mut harness = reopened(&tmp);
        harness.state_mut().finalize = Some(FinalizeDialog {
            keep_unflagged: false,
        });
        for _ in 0..4 {
            harness.step();
        }
        harness.get_by_label_contains("isn't connected");
        harness.state_mut().finalize = None;
        finalize_again(&mut harness, false);
        assert_eq!(files_in(&dest), ["IMG_1939.CR2"]);
        assert_eq!(files_in(&away).len(), 4);
    }

    #[test]
    fn a_reopened_import_sends_drive_only_what_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let (dest, drive_root) = (tmp.path().join("photos"), tmp.path().join("drive"));
        let drive = || -> Arc<dyn ReplicationTarget> {
            Arc::new(LocalTarget::new(
                TargetId(DRIVE_TARGET_ID),
                Target {
                    root: drive_root.clone(),
                    kind: TargetKind::Network,
                    write_permits: 2,
                },
            ))
        };
        {
            let mut harness = harness(&tmp, None);
            harness.state_mut().drive_override = Some(drive());
            harness.state_mut().form.gdrive = true;
            harness.state_mut().form.destination = dest.display().to_string();
            harness.state_mut().choose_source(fixture());
            wait_until(&mut harness, "start", |app| app.session.is_some());
            pick(&mut harness, "IMG_1939.CR2");
            wait_until(&mut harness, "the copy", all_copied);
            harness.state_mut().shut_down();
        }
        // Not signed in any more: said before, and nothing counts as finished.
        let harness_without = reopened(&tmp);
        let notes = &harness_without.state().reopened.as_ref().unwrap().notes;
        assert!(notes.iter().any(|note| note.contains("Google Drive")));
        drop(harness_without);

        let mut harness = harness(&tmp, None);
        harness.state_mut().remover = delete_for_test;
        harness.state_mut().drive_override = Some(drive());
        let id = harness.state().imports.entries[0].id;
        harness.state_mut().open_import(id);
        wait_until(&mut harness, "the import", |app| app.library.is_some());
        assert!(files_in(&drive_root).is_empty());
        finalize_again(&mut harness, false);
        assert_eq!(files_in(&drive_root), ["IMG_1939.CR2"]);
        assert_eq!(files_in(&dest), ["IMG_1939.CR2"]);
    }

    #[test]
    fn finalize_removes_nothing_if_it_cannot_tell_what_is_shared() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported(&tmp, &dest);
        pick(&mut harness, "IMG_1939.CR2");
        wait_until(&mut harness, "the copy", all_copied);
        let unreadable = tmp.path().join("imports/broken.jsonl");
        std::fs::create_dir_all(&unreadable).unwrap();
        harness.state_mut().confirm_finalize(false);
        wait_until(&mut harness, "the refusal", |app| {
            app.session.as_ref().unwrap().phase == Phase::Stopped
        });
        assert_eq!(files_in(&dest).len(), 4);
        assert!(!harness.state().imports.entries[0].finalized);

        std::fs::remove_dir(&unreadable).unwrap();
        finalize(&mut harness, false);
        assert_eq!(files_in(&dest), ["IMG_1939.CR2"]);
    }

    #[test]
    fn a_file_that_missed_its_second_copy_does_not_count_as_imported() {
        let tmp = tempfile::tempdir().unwrap();
        let replica = |target| {
            let root = tmp.path().join("photos");
            let file = root.join("A.JPG");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(&file, b"photo").unwrap();
            let log = tmp.path().join("one.jsonl");
            let hash = "0".repeat(64);
            let at = r#"{"secs_since_epoch":1000,"nanos_since_epoch":0}"#;
            let line = format!(
                r#"{{"source":"/card/A.JPG","target":{target},"copy":{file:?},"size":5,"newly_written":true,"verified_at":{at},"hash":"{hash}","modified":null,"duplicate_key":{{"name":"a.jpg","taken":"2026-01-10T12:00:00","size":5}},"decided_as":null}}"#
            );
            std::fs::write(&log, line).unwrap();
            read_proofs(&log).unwrap().unwrap().remove(0)
        };
        let history = tmp.path().join("history.jsonl");
        let run = |copies: Vec<SavedCopy>| {
            let job = FinalizeJob {
                copies,
                removable: vec![],
                keep: HashSet::from([PathBuf::from("/card/A.JPG")]),
                kept_photos: 1,
                destination: tmp.path().join("photos"),
                local_targets: 2,
                wants_drive: false,
                drive: None,
                log: tmp.path().join("imports/1.jsonl"),
                problems: vec![],
            };
            let (progress, _events) = crossbeam_channel::unbounded();
            let result = super::finalize(job, history.clone(), delete_for_test, progress).unwrap();
            assert!(result.problems.is_empty(), "{:?}", result.problems);
            std::fs::read_to_string(&history).unwrap_or_default()
        };
        // Twice on the first disk, as after a stop and resume, is still one disk.
        assert_eq!(run(vec![replica(1), replica(1)]), "");
        assert_eq!(run(vec![replica(1), replica(2)]).lines().count(), 1);
    }

    #[test]
    fn picking_one_of_two_identical_photos_keeps_their_shared_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let card = tmp.path().join("card");
        for folder in ["100CANON", "101CANON"] {
            std::fs::create_dir_all(card.join(folder)).unwrap();
            for name in ["IMG_1868.JPG", "IMG_1800.JPG"] {
                std::fs::copy(fixture().join(name), card.join(folder).join(name)).unwrap();
            }
        }
        let mut harness = imported_from(&tmp, card);
        harness.state_mut().remover = delete_for_test;
        assert_eq!(harness.state().library.as_ref().unwrap().photos.len(), 4);
        pick(&mut harness, "IMG_1868.JPG");
        finalize(&mut harness, false);
        assert_eq!(files_in(&tmp.path().join("photos")), ["IMG_1868.JPG"]);
    }

    /// How long a frame takes with a big shoot open, printed for comparison:
    /// `cargo test --release --workspace frame_time -- --ignored --nocapture`
    #[test]
    #[ignore = "a measurement, not a check"]
    fn frame_time_with_a_large_shoot() {
        const PHOTOS: usize = 2_000;
        let tmp = tempfile::tempdir().unwrap();
        let card = tmp.path().join("card");
        std::fs::create_dir_all(&card).unwrap();
        for index in 0..PHOTOS {
            let name = format!("IMG_{index:05}.JPG");
            std::fs::write(card.join(&name), &name).unwrap();
        }
        let mut harness = imported_from(&tmp, card);
        let deadline = Instant::now() + Duration::from_secs(120);
        while !(harness.state().previews_done && all_copied(harness.state())) {
            assert!(Instant::now() < deadline, "the import took too long");
            harness.step();
            std::thread::sleep(Duration::from_millis(20));
        }
        let frames = |harness: &mut Harness<'static, IngotApp>, what: &str| {
            let mut times: Vec<Duration> = (0..40)
                .map(|_| {
                    let started = Instant::now();
                    harness.step();
                    started.elapsed()
                })
                .collect();
            times.sort_unstable();
            println!("{what}: median {:.1?}, worst {:.1?}", times[20], times[39]);
        };
        frames(&mut harness, "frame, grid");
        harness.state_mut().finalize = Some(FinalizeDialog {
            keep_unflagged: false,
        });
        frames(&mut harness, "frame, finalize window");
        harness.state_mut().finalize = None;
        // One at a time, as when culling: a key, then the frame that shows it.
        let mut times: Vec<Duration> = (0..40)
            .map(|index| {
                let started = Instant::now();
                harness.key_press(if index % 2 == 0 { Key::Num3 } else { Key::Num4 });
                harness.step();
                started.elapsed()
            })
            .collect();
        times.sort_unstable();
        println!(
            "rating one photo: median {:.1?}, worst {:.1?}",
            times[20], times[39]
        );
        let started = Instant::now();
        let library = harness.state_mut().library.as_mut().unwrap();
        library.select_all();
        library.rate(4, false);
        println!("rating {PHOTOS} photos: {:.1?}", started.elapsed());
    }

    fn imported_from(tmp: &TempDir, card: PathBuf) -> Harness<'static, IngotApp> {
        let mut harness = harness(tmp, None);
        harness.state_mut().form.destination = tmp.path().join("photos").display().to_string();
        harness.state_mut().choose_source(card);
        wait_until(&mut harness, "start", |app| app.session.is_some());
        harness
    }

    #[test]
    fn stars_in_compare_run_from_left_to_right() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = imported(&tmp, &tmp.path().join("photos"));
        harness.state_mut().show_panels = false;
        harness.key_press(Key::N);
        for _ in 0..3 {
            harness.step();
        }
        let left_edges = |harness: &Harness<'static, IngotApp>, star: u8| -> Vec<f32> {
            harness
                .get_all_by_label(&format!("{star} stars"))
                .map(|node| node.rect().min.x)
                .collect()
        };
        let (first, last) = (left_edges(&harness, 1), left_edges(&harness, 5));
        assert_eq!(first.len(), 3);
        for (first, last) in first.iter().zip(&last) {
            assert!(first < last, "{first} {last}");
        }
    }

    #[test]
    fn compare_opens_on_the_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported(&tmp, &dest);
        {
            let library = harness.state_mut().library.as_mut().unwrap();
            library.click(0, false, false);
            library.click(1, true, false);
        }
        harness.key_press(Key::N);
        harness.step();
        assert_eq!(harness.state().view, View::Survey);
        assert_eq!(harness.state().survey, [0, 1]);
        harness.step();
    }

    #[test]
    fn clusters_regroup_on_the_slider_and_keys_still_cull() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported(&tmp, &dest);
        wait_until(&mut harness, "every fingerprint", |app| {
            app.library.as_ref().unwrap().fingerprint_count() == 3
        });

        harness.key_press(Key::L);
        harness.step();
        assert_eq!(harness.state().view, View::Clusters);
        harness.get_by_label("Sensitivity");

        let groups_at = |harness: &mut Harness<'static, IngotApp>, sensitivity: f32| {
            let library = harness.state_mut().library.as_mut().unwrap();
            library.set_sensitivity(sensitivity);
            library.clusters().len()
        };
        let low = groups_at(&mut harness, 0.0);
        let high = groups_at(&mut harness, 100.0);
        assert!(low <= high, "{low} {high}");
        assert_eq!(high, 3);
        assert_eq!(
            harness
                .state()
                .library
                .as_ref()
                .unwrap()
                .fingerprint_count(),
            3
        );
        harness.step();

        harness.key_press(Key::Num3);
        harness.step();
        let library = harness.state().library.as_ref().unwrap();
        let key = library.focused().unwrap().key.clone();
        assert_eq!(library.decisions(&key).0, 3);
    }

    #[test]
    fn ratings_reach_a_sidecar_next_to_the_copies() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = imported(&tmp, &dest);
        wait_until(&mut harness, "the copy", all_copied);

        harness.state_mut().library.as_mut().unwrap().jump(0);
        harness.state_mut().library.as_mut().unwrap().rate(5, false);
        // Written off the UI thread.
        wait_until(&mut harness, "sidecar", |_| {
            std::fs::read_dir(&dest)
                .unwrap()
                .flatten()
                .any(|entry| entry.path().extension().is_some_and(|x| x == "xmp"))
        });

        // Nothing is rejected, so the sweep offers nothing.
        harness.state_mut().open_sweep();
        wait_until(&mut harness, "sweep plan", |app| {
            app.sweep.as_ref().is_some_and(|sweep| !sweep.planning)
        });
        assert!(harness.state().sweep.as_ref().unwrap().paths.is_empty());
    }

    #[test]
    fn destination_summary_abbreviates_home_and_long_paths() {
        let home = Path::new("/Users/anna");
        let path = Path::new("/Users/anna/Photos/Wedding/2026/2026-05-22/IMG_0001.CR2");
        assert_eq!(
            destination_summary(path, 879, Some(home)),
            "~/Photos/Wedding/2026/2026-05-22/IMG_0001.CR2 … (879 files)"
        );
        assert_eq!(
            destination_summary(path, 1, Some(home)),
            "~/Photos/Wedding/2026/2026-05-22/IMG_0001.CR2"
        );
        let long = Path::new(
            "/Volumes/Backup/Clients/2026/A very long client name/Wedding/Second day/IMG_0001.CR2",
        );
        assert_eq!(
            destination_summary(long, 2, None),
            "/Volumes/…/Second day/IMG_0001.CR2 … (2 files)"
        );
    }

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(format_size(500_000_000), "500 MB");
        assert_eq!(format_size(30_500_000_000), "30.5 GB");
    }

    #[test]
    fn oversized_images_are_shrunk_to_fit_the_graphics_card() {
        let image = egui::ColorImage::from_rgb([100, 40], &vec![9u8; 100 * 40 * 3]);
        assert_eq!(fit_texture(image.clone(), 200).size, [100, 40]);
        assert_eq!(fit_texture(image, 30).size, [25, 10]);
    }

    fn shoot(harness: &mut Harness<'_, IngotApp>, name: &str) {
        for _ in 0..20 {
            harness.step();
            std::thread::sleep(Duration::from_millis(20));
        }
        let dir = PathBuf::from(std::env::var("INGOT_SHOTS").unwrap());
        let image = harness.render().unwrap();
        image.save(dir.join(format!("{name}.png"))).unwrap();
    }

    /// The screens outside an import, and the smallest window. See `render_views`.
    #[test]
    #[ignore = "writes images; needs a GPU"]
    fn render_views_after_an_import() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        {
            let mut harness = harness(&tmp, None);
            harness.state_mut().remover = delete_for_test;
            harness.state_mut().form.name = "Anna and Tom, wedding".to_string();
            harness.state_mut().form.destination = dest.display().to_string();
            harness.state_mut().choose_source(fixture());
            wait_until(&mut harness, "start", |app| app.session.is_some());
            pick(&mut harness, "IMG_1800.CR2");
            wait_until(&mut harness, "the copy", all_copied);
            harness.state_mut().shut_down();
        }
        {
            let mut harness = reopened(&tmp);
            wait_until(&mut harness, "previews", |app| app.previews_done);
            shoot(&mut harness, "reopened");
            harness.state_mut().finalize = Some(FinalizeDialog {
                keep_unflagged: false,
            });
            shoot(&mut harness, "reopened_finalize");
            harness.state_mut().finalize = None;
            finalize_again(&mut harness, true);
            shoot(&mut harness, "reopened_finalized");
            harness.state_mut().shut_down();
        }
        let mut harness = harness(&tmp, None);
        shoot(&mut harness, "start");
        let id = harness.state().imports.entries[0].id;
        harness.state_mut().open_import(id);
        wait_until(&mut harness, "the import", |app| app.previews_done);
        harness.state_mut().open_export();
        shoot(&mut harness, "export");
        harness.state_mut().export_form = None;
        focus_on(&mut harness, "IMG_1939.CR2");
        harness.set_size(Vec2::new(900.0, 560.0));
        harness.key_press(Key::D);
        wait_until(&mut harness, "develop", |app| app.rendered.is_some());
        harness.state_mut().params.exposure = 1.2;
        harness.state_mut().params.shadows = 40.0;
        harness.state_mut().commit_params();
        shoot(&mut harness, "small_develop");
        harness.key_press(Key::G);
        shoot(&mut harness, "small_grid");

        // The fullest the top bar gets, in the smallest window: a running copy.
        let slow = tempfile::tempdir().unwrap();
        let mut harness = imported_on_card_at(&slow, &slow.path().join("photos"), 1_000_000);
        harness.set_size(Vec2::new(900.0, 560.0));
        shoot(&mut harness, "small_copying");
    }

    /// Renders each view to PNGs for a person to look at:
    /// `INGOT_SHOTS=<dir> cargo test --bin ingot render_views -- --ignored`
    #[test]
    #[ignore = "writes images; needs a GPU"]
    fn render_views() {
        let dir = PathBuf::from(std::env::var("INGOT_SHOTS").unwrap());
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("photos");
        let mut harness = harness(&tmp, Some(fixture()));
        harness.state_mut().remover = delete_for_test;
        harness.state_mut().form.destination = dest.display().to_string();
        harness.state_mut().form.subfolder = "Wedding".to_string();
        harness.state_mut().form.organize = 2;
        shoot(&mut harness, "launchpad");

        harness.state_mut().engine_config.simulated_card_speed = Some(20_000_000);
        harness.state_mut().choose_source(fixture());
        wait_until(&mut harness, "start", |app| app.session.is_some());
        wait_until(&mut harness, "thumbnails", |app| app.headers_ready >= 1);
        let image = {
            for _ in 0..8 {
                harness.step();
                std::thread::sleep(Duration::from_millis(5));
            }
            harness.render().unwrap()
        };
        image.save(dir.join("loading.png")).unwrap();
        wait_until(&mut harness, "previews", |app| app.previews_done);
        harness.key_press(Key::Num4);
        harness.key_press(Key::P);
        shoot(&mut harness, "grid");
        harness.key_press(Key::L);
        shoot(&mut harness, "clusters");
        harness.state_mut().library.as_mut().unwrap().jump(0);
        harness.key_press(Key::E);
        shoot(&mut harness, "loupe");
        {
            let library = harness.state_mut().library.as_mut().unwrap();
            library.click(0, false, false);
            library.click(2, false, true);
        }
        harness.key_press(Key::N);
        shoot(&mut harness, "survey");
        harness.key_press(Key::Escape);
        harness
            .state_mut()
            .library
            .as_mut()
            .unwrap()
            .clear_selection();
        let raw = {
            let library = harness.state().library.as_ref().unwrap();
            library
                .visible
                .iter()
                .position(|i| library.photos[*i].raw.is_some())
                .unwrap()
        };
        harness.state_mut().library.as_mut().unwrap().jump(raw);
        harness.key_press(Key::D);
        wait_until(&mut harness, "develop", |app| app.rendered.is_some());
        shoot(&mut harness, "develop");
        harness.key_press(Key::G);
        harness.step();
        harness.state_mut().finalize = Some(FinalizeDialog {
            keep_unflagged: false,
        });
        shoot(&mut harness, "finalize");
        harness.state_mut().finalize = None;
        harness.state_mut().confirm_finalize(false);
        wait_until(&mut harness, "finalized", |app| {
            app.finalize_result.is_some()
        });
        shoot(&mut harness, "finalized");
        harness.state_mut().finalize_result = None;
        harness.state_mut().show_help = true;
        shoot(&mut harness, "help");
    }

    #[test]
    fn cards_are_found_by_their_dcim_folder() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("EOS_DIGITAL/DCIM")).unwrap();
        std::fs::create_dir_all(tmp.path().join("Backup")).unwrap();
        assert_eq!(
            find_cards(tmp.path()),
            [tmp.path().join("EOS_DIGITAL/DCIM")]
        );
        assert!(find_cards(&tmp.path().join("nope")).is_empty());
    }
}

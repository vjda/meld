//! Folder comparison (`dirdiff.py`, `dirdiff.ui`, `dirdiff-actions.ui`,
//! the presentation parts of `tree.py`).
//!
//! Two or three folder trees side by side, sharing rows: row `n` is the
//! same entry in every pane, shown struck through and greyed where it
//! doesn't exist. Folders are scanned on a background thread
//! ([`scan`]), filling in the shared [`model::Tree`] as they arrive;
//! copying, deleting and re-reading rows also run off the UI thread.
//! Link maps between the panes ([`linkmap`]) mark the differing rows;
//! archives open as folders ([`archive`]).

mod archive;
mod exclusion_panel;
mod exclusions;
mod format;
mod keys;
mod linkmap;
mod model;
mod scan;
mod scroll;

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use iced::futures::{Stream, StreamExt};
#[cfg(test)]
use iced::futures::{channel::oneshot, stream::BoxStream};
use iced::keyboard::{Key, Modifiers, key::Named};
use iced::widget::{
    Space, button, column, container, mouse_area, row, scrollable, stack, text, tooltip,
};
use iced::{Background, Border, Color, Element, Font, Length, Point, Subscription, Task, Theme};
use meld_config::{FilterSetting, Settings, StatusColors};
use meld_files::dirdiff::{PaneStatus, Row, RowStatus, ScanIssues};
use meld_files::{
    CompareArgs, CopyOutcome, ExternalEditorSettings, FileOpError, FilterEntry, FilterKind,
    FolderComparison, FolderOptions, State, StatusFilters, TrashError,
};

use crate::command::{Bindings, Command};
use crate::comparison::Comparison;
use crate::shared::Shared;
use crate::ui::search::{self, EntryKey, Step, TreeSearch};
use crate::ui::{self, BannerKind, icon, menu, pathlabel};
use crate::views::Event;

use model::{Kind, NodeId, Selection, Tree, Visible};
use scan::{ScanEvent, background};

/// Width of one indentation level.
const INDENT: f32 = 16.0;
/// Rows rendered above and below the visible area.
const OVERSCAN: usize = 8;
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

const FOLDER_GLYPH: &str = "🗀";
const FILE_GLYPH: &str = "🗎";
const ERROR_GLYPH: &str = "⚠";

/// The optional columns of `folder-columns`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Column {
    Size,
    Time,
    IsoTime,
    Permissions,
}

impl Column {
    fn from_settings(settings: &Settings) -> Vec<Column> {
        settings
            .folder_columns
            .iter()
            .filter(|c| c.visible)
            .filter_map(|c| match c.name.as_str() {
                "size" => Some(Column::Size),
                "modification time" => Some(Column::Time),
                "iso-time" => Some(Column::IsoTime),
                "permissions" => Some(Column::Permissions),
                other => {
                    log::warn!("Invalid column {other} in settings");
                    None
                }
            })
            .collect()
    }

    fn title(self) -> &'static str {
        match self {
            Column::Size => tr!("Size"),
            Column::Time => tr!("Modification time"),
            Column::IsoTime => tr!("Modification time (ISO)"),
            Column::Permissions => tr!("Permissions"),
        }
    }

    fn width(self) -> f32 {
        match self {
            Column::Size => 72.0,
            Column::Time => 176.0,
            Column::IsoTime => 150.0,
            Column::Permissions => 84.0,
        }
    }

    fn value(self, pane: &PaneStatus) -> String {
        match self {
            Column::Size => pane.size.map(format::byte_size).unwrap_or_default(),
            Column::Time | Column::IsoTime => pane
                .mtime
                .and_then(format::LocalTime::from_system_time)
                .map(|t| {
                    if self == Column::Time {
                        t.format()
                    } else {
                        t.format_iso()
                    }
                })
                .unwrap_or_default(),
            Column::Permissions => pane.mode.map(format::file_mode).unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    Same,
    New,
    Modified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nav {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    PaneLeft,
    PaneRight,
    Expand,
    Collapse,
    ExpandAll,
    Parent,
    SelectAll,
}

/// A queued file operation.
#[derive(Debug, Clone)]
pub enum Op {
    Copy {
        node: NodeId,
        src: PathBuf,
        dst: PathBuf,
        replace: bool,
    },
    Delete {
        node: NodeId,
        path: PathBuf,
        permanently: bool,
    },
}

#[derive(Debug, Clone)]
pub enum OpResult {
    Copied {
        node: NodeId,
        outcome: CopyOutcome,
    },
    /// `still_present`: the entry still exists in another pane.
    Deleted {
        node: NodeId,
        still_present: bool,
    },
    FolderExists(Op),
    NeedsConfirmation(Op),
    Failed {
        title: String,
        message: String,
        stop: bool,
    },
}

#[derive(Debug, Clone)]
pub enum Message {
    Scan(u64, ScanEvent),
    StatusesUpdated(u64, Vec<(NodeId, RowStatus)>),
    Browse(usize),
    Browsed(usize, Option<PathBuf>),
    RowPressed(usize, NodeId),
    RowRightPressed(usize, NodeId),
    ToggleExpand(NodeId),
    ContextMenu(Point),
    Nav(Nav, bool),
    Modifiers(Modifiers),
    Scrolled(scrollable::Viewport),
    Compare,
    /// Exclude the selected rows from this comparison (S1).
    Exclude,
    Copy(isize),
    Delete,
    CollapseRecursive,
    ExpandRecursive,
    OpenExternal,
    OpenedExternal(Vec<String>),
    CopyPaths,
    Swap,
    Refresh,
    Stop,
    Change(bool),
    ToggleFilterMenu,
    ToggleExclusions,
    RestoreExclusion(Vec<String>),
    RestoreAllExclusions,
    ClosePopup,
    ToggleStatus(StatusKind),
    ToggleNameFilter(usize),
    ToggleIgnoreCase,
    ToggleNormalize,
    ToggleTextFilters,
    OpFinished(u64, OpResult),
    DialogAnswer(bool),
    HideBanners,
    /// Type-to-search: start with this text, the entry's text changed, a
    /// key in the entry, and the inactivity timer.
    SearchStart(String),
    SearchInput(String),
    SearchKey(EntryKey),
    SearchTick,
    /// The path label drop-down of a pane, picking one of its segments,
    /// copying the picked path, showing its containing folder.
    PathLabel(usize),
    PathPick(usize),
    PathCopy,
    PathOpenFolder,
    /// An archive pane finished opening (pane, generation).
    ArchiveOpened(usize, u64, Result<archive::Opened, String>),
}

struct Job {
    id: u64,
    base: NodeId,
    root: bool,
    cancel: Arc<AtomicBool>,
    differences: bool,
}

enum Dialog {
    ReplaceFolder {
        op: Op,
        name: String,
        parent: String,
    },
    DeletePermanently {
        op: Op,
        path: String,
    },
    Error {
        title: String,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Popup {
    Filters,
    Exclusions,
    Context(Point),
    /// A pane's path label drop-down, with the picked path segment.
    Path {
        pane: usize,
        picked: Option<usize>,
    },
}

#[derive(Default)]
struct Banners {
    identical: Option<String>,
    duplicate: Option<PathBuf>,
    /// Tree-wide scan problems, per pane: (heading, details).
    pane_errors: Vec<Option<(String, String)>>,
    cancelled: bool,
}

/// What to restore after a refresh.
struct Restore {
    expanded: HashSet<Vec<String>>,
    cursor: Option<Vec<String>>,
}

pub struct DirDiff {
    roots: Vec<PathBuf>,
    labels: Vec<String>,
    auto_compare: bool,
    ignore_case: bool,
    normalize_encoding: bool,
    apply_text_filters: bool,
    name_filters: Vec<FilterEntry>,
    text_filters: Vec<FilterEntry>,
    name_filter_settings: Vec<FilterSetting>,
    text_filter_settings: Vec<FilterSetting>,
    columns: Vec<Column>,
    comparison: FolderComparison,
    tree: Tree,
    visible: Vec<Visible>,
    visible_ids: Vec<NodeId>,
    sel: Selection,
    model_gen: u64,
    jobs: Vec<Job>,
    next_job: u64,
    progress: String,
    issues: ScanIssues,
    banners: Banners,
    dialog: Option<Dialog>,
    popup: Option<Popup>,
    ops: VecDeque<Op>,
    op_running: bool,
    modifiers: Modifiers,
    scroll_id: iced::widget::Id,
    scroll_y: f32,
    view_height: f32,
    row_height: f32,
    text_size: f32,
    last_click: Option<(usize, NodeId, Instant)>,
    restore: Option<Restore>,
    last_folder: Option<PathBuf>,
    search: Option<TreeSearch>,
    /// A row was right-clicked: the next context menu request opens.
    context_pending: bool,
    /// Panes showing archives.
    archives: Vec<Option<archive::ArchivePane>>,
    next_archive: u64,
    /// Row keys hidden in every pane of this tab (S2, S4).
    exclusions: Vec<Vec<String>>,
    exclusion_panes_reversed: bool,
    #[cfg(test)]
    root_scan_capture: Option<oneshot::Sender<BoxStream<'static, Message>>>,
}

fn filters_from(settings: &[FilterSetting], kind: FilterKind) -> Vec<FilterEntry> {
    settings
        .iter()
        .map(|f| FilterEntry::new(&f.name, f.active, &f.pattern, kind))
        .collect()
}

fn active_patterns(filters: &[FilterEntry]) -> Vec<&str> {
    filters
        .iter()
        .filter(|f| f.active)
        .map(|f| f.filter_string.as_str())
        .collect()
}

/// A root row to show until the scan has read the folders.
fn provisional_row(roots: &[PathBuf]) -> Row {
    let names = roots
        .iter()
        .map(|r| {
            r.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| r.display().to_string())
        })
        .collect();
    Row {
        names,
        exclusion_name_index: 0,
        paths: roots.to_vec(),
        blocked_panes: Vec::new(),
        is_dir: true,
        status: RowStatus {
            state: State::Normal,
            panes: roots
                .iter()
                .map(|_| PaneStatus {
                    state: State::Normal,
                    exists: true,
                    is_dir: true,
                    size: None,
                    mtime: None,
                    mode: None,
                    symlink_target: None,
                })
                .collect(),
            different: false,
        },
    }
}

impl DirDiff {
    pub fn new(
        paths: Vec<PathBuf>,
        labels: Vec<String>,
        auto_compare: bool,
        shared: &mut Shared,
    ) -> (Self, Task<Message>) {
        let settings = &shared.settings;
        let n = paths.len().clamp(1, 3);
        let mut roots: Vec<PathBuf> = paths.into_iter().take(3).map(|p| absolute(&p)).collect();
        roots.resize(n, PathBuf::new());
        let mut labels = labels;
        labels.resize(n, String::new());
        let name_filters = filters_from(&settings.filename_filters, FilterKind::Shell);
        let text_filters = filters_from(&settings.text_filters, FilterKind::Regex);
        let mut tab = DirDiff {
            roots,
            labels,
            auto_compare,
            ignore_case: false,
            normalize_encoding: false,
            apply_text_filters: settings.folder_filter_text,
            name_filters,
            text_filters,
            name_filter_settings: settings.filename_filters.clone(),
            text_filter_settings: settings.text_filters.clone(),
            columns: Column::from_settings(settings),
            comparison: FolderComparison::new(FolderOptions::default(), Vec::new(), Vec::new()),
            tree: Tree::new(),
            visible: Vec::new(),
            visible_ids: Vec::new(),
            sel: Selection::default(),
            model_gen: 0,
            jobs: Vec::new(),
            next_job: 1,
            progress: String::new(),
            issues: ScanIssues::default(),
            banners: Banners::default(),
            dialog: None,
            popup: None,
            ops: VecDeque::new(),
            op_running: false,
            modifiers: Modifiers::empty(),
            scroll_id: iced::widget::Id::unique(),
            scroll_y: 0.0,
            view_height: 1200.0,
            row_height: 24.0,
            text_size: 13.0,
            last_click: None,
            restore: None,
            last_folder: None,
            search: None,
            context_pending: false,
            archives: (0..n).map(|_| None).collect(),
            next_archive: 1,
            exclusions: Vec::new(),
            exclusion_panes_reversed: false,
            #[cfg(test)]
            root_scan_capture: None,
        };
        tab.update_metrics(shared);
        tab.comparison = FolderComparison::new(
            tab.folder_options(&shared.settings),
            tab.name_filters.clone(),
            tab.text_filters.clone(),
        );
        let mut tasks = Vec::new();
        for pane in 0..n {
            if meld_files::is_archive(&tab.roots[pane]) {
                tasks.push(tab.open_archive(pane));
            }
        }
        tasks.push(tab.start_scan(false));
        (tab, Task::batch(tasks))
    }

    /// Starts opening the archive given for `pane` as a folder.
    fn open_archive(&mut self, pane: usize) -> Task<Message> {
        let path = self.roots[pane].clone();
        // Opening an archive clears the tab's exclusions (S10).
        self.clear_exclusions();
        let generation = self.next_archive;
        self.next_archive += 1;
        self.archives[pane] = Some(archive::ArchivePane {
            archive: path.clone(),
            generation,
            folder: None,
        });
        Task::perform(background(move || archive::open(&path)), move |result| {
            Message::ArchiveOpened(
                pane,
                generation,
                result.unwrap_or_else(|| Err(tr!("the archive could not be opened").into())),
            )
        })
    }

    fn archive_opened(
        &mut self,
        pane: usize,
        generation: u64,
        result: Result<archive::Opened, String>,
    ) -> Task<Message> {
        let Some(slot) = self.archives.get_mut(pane) else {
            return Task::none();
        };
        if slot.as_ref().is_none_or(|a| a.generation != generation) {
            // The pane changed in the meantime; dropping the folder
            // cleans it up.
            return Task::none();
        }
        match result.map(|opened| opened.take()) {
            Ok(Some(folder)) => {
                self.roots[pane] = folder.root.clone();
                if let Some(a) = slot.as_mut() {
                    a.folder = Some(folder);
                }
            }
            Ok(None) => return Task::none(),
            Err(error) => {
                let uri = slot
                    .as_ref()
                    .map(|a| meld_files::archive::file_uri(&a.archive))
                    .unwrap_or_default();
                *slot = None;
                self.roots[pane] = PathBuf::new();
                self.dialog = Some(Dialog::Error {
                    title: tr!("Failed to mount archive").into(),
                    message: tr!(
                        "Error mounting archive {uri}: {error}",
                        uri = uri,
                        error = error
                    ),
                });
            }
        }
        self.start_scan(false)
    }

    fn opening_archives(&self) -> bool {
        self.archives
            .iter()
            .flatten()
            .any(archive::ArchivePane::opening)
    }

    /// The path a pane shows: its archive, or its folder.
    fn shown_path(&self, pane: usize) -> &Path {
        match self.archives.get(pane).and_then(Option::as_ref) {
            Some(a) => &a.archive,
            None => &self.roots[pane],
        }
    }

    fn shown_paths(&self) -> Vec<PathBuf> {
        (0..self.panes())
            .map(|p| self.shown_path(p).to_path_buf())
            .collect()
    }

    fn panes(&self) -> usize {
        self.roots.len()
    }

    fn ready(&self) -> bool {
        self.roots.iter().all(|r| !r.as_os_str().is_empty()) && !self.opening_archives()
    }

    fn busy(&self) -> bool {
        !self.jobs.is_empty()
    }

    fn display_names(&self) -> Vec<String> {
        (0..self.panes())
            .map(|p| self.shown_path(p))
            .map(|r| {
                if r.as_os_str().is_empty() {
                    tr!("No folder").to_string()
                } else {
                    r.display().to_string()
                }
            })
            .collect()
    }

    pub fn title(&self) -> String {
        let names = self.display_names();
        let short = meld_files::shorten_names(&names);
        short
            .iter()
            .zip(&self.labels)
            .map(|(name, label)| {
                if label.is_empty() {
                    name.clone()
                } else {
                    label.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" : ")
    }

    pub fn tooltip(&self) -> String {
        let names: Vec<String> = self
            .display_names()
            .into_iter()
            .zip(&self.labels)
            .map(|(name, label)| {
                if label.is_empty() {
                    name
                } else {
                    label.clone()
                }
            })
            .collect();
        format!("{}\n{}", tr!("Folder comparison:"), names.join("\n"))
    }

    pub fn unsaved(&self) -> Vec<String> {
        Vec::new()
    }

    fn update_metrics(&mut self, shared: &Shared) {
        self.text_size = (13.0 + shared.zoom).clamp(8.0, 40.0);
        self.row_height = (self.text_size * 1.75).round();
    }

    fn folder_options(&self, settings: &Settings) -> FolderOptions {
        FolderOptions {
            ignore_case: self.ignore_case,
            normalize_encoding: self.normalize_encoding,
            ignore_symlinks: settings.folder_ignore_symlinks,
            compare: CompareArgs {
                shallow_comparison: settings.folder_shallow_comparison,
                time_resolution_ns: i64::from(settings.folder_time_resolution),
                ignore_blank_lines: settings.ignore_blank_lines,
                apply_text_filters: self.apply_text_filters,
            },
            status_filters: StatusFilters::from_names(&settings.folder_status_filters),
            ..FolderOptions::default()
        }
    }

    fn rebuild_comparison(&mut self, settings: &Settings) {
        self.comparison = FolderComparison::new(
            self.folder_options(settings),
            self.name_filters.clone(),
            self.text_filters.clone(),
        );
    }

    // --- Exclusions -------------------------------------------------------

    /// Hides the rows of `keys` in every pane and rescans once (S2, S4, S5).
    fn exclude_rows(&mut self, keys: &[Vec<String>], settings: &Settings) -> Task<Message> {
        let mut additions = exclusions::top_level(keys);
        additions.retain(|key| !exclusions::hides(&self.exclusions, key));
        if additions.is_empty() {
            return Task::none();
        }

        for key in &additions {
            exclusions::absorb(&mut self.exclusions, key);
        }
        self.rebuild_comparison(settings);
        self.start_scan(true)
    }

    fn rescan_after_restore(&mut self, settings: &Settings) -> Task<Message> {
        if self.exclusions.is_empty() && self.popup == Some(Popup::Exclusions) {
            self.popup = None;
        }
        self.rebuild_comparison(settings);
        self.start_scan(true)
    }

    /// Drops the tab's exclusions: the folders it compared changed (S10).
    fn clear_exclusions(&mut self) {
        self.exclusions.clear();
        self.exclusion_panes_reversed = false;
    }

    fn selected_keys(&self) -> Vec<Vec<String>> {
        let root = self.tree.root();
        self.selected()
            .into_iter()
            .filter(|&id| Some(id) != root && self.tree.row(id).is_some())
            .map(|id| self.tree.exclusion_key(id))
            .collect()
    }

    // --- Scanning ---------------------------------------------------------

    /// Starts scanning from the top (`set_locations()`), keeping the
    /// expanded folders and cursor when `keep_state` is set.
    fn start_scan(&mut self, keep_state: bool) -> Task<Message> {
        for job in self.jobs.drain(..) {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.restore = if keep_state && self.tree.root().is_some() {
            Some(Restore {
                expanded: self.tree.expanded_keys(),
                cursor: self
                    .sel
                    .cursor
                    .filter(|&c| self.tree.get(c).is_some())
                    .map(|c| self.tree.key(c)),
            })
        } else {
            None
        };
        self.banners = Banners::default();
        self.issues = ScanIssues::default();
        self.ops.clear();
        self.last_click = None;
        self.model_gen += 1;
        let pane = self.sel.pane.min(self.panes() - 1);
        self.sel = Selection::default();
        self.sel.pane = pane;
        if !self.ready() {
            self.tree.clear();
            self.refresh_visible();
            return Task::none();
        }
        self.comparison.cache().clear();
        let root = self.tree.set_root(provisional_row(&self.roots));
        self.tree.node_mut(root).scanning = true;
        self.refresh_visible();
        let roots = self.roots.clone();
        let worker = self.spawn_job(root, roots, true);
        #[cfg(test)]
        if let Some(capture) = self.root_scan_capture.take() {
            assert!(capture.send(worker.boxed()).is_ok());
            return Task::none();
        }
        Task::stream(worker)
    }

    /// Takes an owned exclusion snapshot for a full or partial scan.
    fn comparison_for_scan(&self, subtree: Option<NodeId>) -> FolderComparison {
        let mut comparison = self.comparison.clone();
        comparison.options.exclusion_panes_reversed = self.exclusion_panes_reversed;
        comparison.options.excluded = match subtree {
            Some(base) if !self.exclusions.is_empty() => {
                // A nested walk starts at this folder, not the comparison root.
                let prefix = self.tree.exclusion_key(base);
                self.exclusions
                    .iter()
                    .filter_map(|key| key.strip_prefix(prefix.as_slice()))
                    .filter(|suffix| !suffix.is_empty())
                    .map(<[_]>::to_vec)
                    .collect()
            }
            _ => self.exclusions.clone(),
        };
        comparison
    }

    fn spawn_job(
        &mut self,
        base: NodeId,
        roots: Vec<PathBuf>,
        root: bool,
    ) -> impl Stream<Item = Message> + use<> {
        let id = self.next_job;
        self.next_job += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        self.jobs.push(Job {
            id,
            base,
            root,
            cancel: cancel.clone(),
            differences: false,
        });
        let comparison = self.comparison_for_scan((!root).then_some(base));
        let blocked_panes = self
            .tree
            .row(base)
            .map(|row| row.blocked_panes.clone())
            .unwrap_or_default();
        scan::start(comparison, roots, blocked_panes, cancel)
            .map(move |event| Message::Scan(id, event))
    }

    /// Rescans one folder row (`recursively_update()`).
    fn rescan_row(&mut self, id: NodeId) -> Task<Message> {
        let Some(row) = self.tree.row(id) else {
            return Task::none();
        };
        let paths = row.paths.clone();
        self.tree.clear_children(id);
        self.tree.node_mut(id).scanning = true;
        self.refresh_visible();
        Task::stream(self.spawn_job(id, paths, false))
    }

    fn handle_scan(
        &mut self,
        job_id: u64,
        event: ScanEvent,
        events: &mut Vec<Event>,
    ) -> Task<Message> {
        let Some(index) = self.jobs.iter().position(|j| j.id == job_id) else {
            return Task::none();
        };
        let base = self.jobs[index].base;
        match event {
            ScanEvent::Base(row) => {
                if self.tree.get(base).is_some() {
                    if self.jobs[index].root {
                        self.tree.set_row(base, *row);
                    } else {
                        self.tree.set_status(base, row.status);
                    }
                }
            }
            ScanEvent::Items(items, current) => {
                self.progress = current;
                let items = Arc::try_unwrap(items).unwrap_or_else(|shared| (*shared).clone());
                let mut differences = false;
                for item in items {
                    let Some(id) = self.tree.resolve(base, &item.tree_path) else {
                        continue;
                    };
                    let mut scan = item.scan;
                    self.issues
                        .invalid_filenames
                        .append(&mut scan.invalid_filenames);
                    self.issues.shadowed.append(&mut scan.shadowed);
                    self.issues.whitespace.append(&mut scan.whitespace);
                    differences |= self.tree.apply_scan(id, scan);
                }
                self.jobs[index].differences |= differences;
                self.refresh_visible();
            }
            ScanEvent::Done { cancelled } => {
                let job = self.jobs.remove(index);
                if self.tree.get(base).is_some() {
                    self.tree.node_mut(base).scanning = false;
                }
                if job.root {
                    self.finish_root_scan(cancelled, job.differences, events);
                }
                if self.jobs.is_empty() {
                    self.progress.clear();
                }
                self.refresh_visible();
            }
        }
        Task::none()
    }

    fn finish_root_scan(&mut self, cancelled: bool, differences: bool, events: &mut Vec<Event>) {
        if cancelled {
            self.banners.cancelled = true;
            return;
        }
        let mut seen = HashSet::new();
        let duplicate = self
            .roots
            .iter()
            .map(|r| meld_files::iohelpers::canonicalize_lexically(r))
            .find(|r| !seen.insert(r.clone()));
        if !self.issues.is_empty() {
            self.banners.pane_errors = self.tree_wide_errors();
        } else if let Some(dup) = duplicate {
            self.banners.duplicate = Some(dup);
        } else if !differences {
            self.banners.identical = Some(self.identical_note());
        }

        if let Some(restore) = self.restore.take() {
            for id in self.tree.all_rows() {
                if self.tree.has_children(id) && restore.expanded.contains(&self.tree.key(id)) {
                    self.tree.set_expanded(id, true);
                }
            }
            if let Some(key) = restore.cursor
                && let Some(id) = self
                    .tree
                    .all_rows()
                    .into_iter()
                    .find(|&id| self.tree.key(id) == key)
            {
                self.tree.expand_to(id);
                self.sel.set(id);
            }
        }
        if self.sel.cursor.is_none()
            && let Some(root) = self.tree.root()
        {
            self.sel.set(root);
        }

        if std::mem::take(&mut self.auto_compare) {
            for id in self
                .tree
                .rows_in_states(&[State::Modified, State::Conflict])
            {
                if let Some(comparison) = self.comparison_for(id) {
                    events.push(Event::Open(comparison));
                }
            }
        }
    }

    fn identical_note(&self) -> String {
        let shallow = self.comparison.options.compare.shallow_comparison;
        let mut secondary = vec![if shallow {
            tr!("Scanned files in folders appear identical, but contents have not been scanned.")
        } else {
            tr!("Contents of scanned files in folders are identical.")
        }];
        if self.name_filters.iter().any(|f| f.active) {
            secondary.push(tr!(
                "File filters are in use, so not all files have been scanned."
            ));
        }
        if !shallow && self.text_filters.iter().any(|f| f.active) {
            secondary.push(tr!(
                "Text filters are in use and may be masking content differences."
            ));
        }
        secondary.join(" ")
    }

    /// `_show_tree_wide_errors()`
    fn tree_wide_errors(&self) -> Vec<Option<(String, String)>> {
        let n = self.panes();
        let mut invalid = vec![Vec::new(); n];
        for issue in &self.issues.invalid_filenames {
            if let Some(list) = invalid.get_mut(issue.pane) {
                list.push(issue.root.join(&issue.name).display().to_string());
            }
        }
        let mut shadowed = vec![Vec::new(); n];
        for entry in &self.issues.shadowed {
            if let Some(list) = shadowed.get_mut(entry.pane) {
                list.push(tr!(
                    "“{first_file}” hidden by “{second_file}”",
                    first_file = entry.root.join(&entry.hidden).display(),
                    second_file = entry.root.join(&entry.by).display()
                ));
            }
        }
        let mut whitespace = vec![Vec::new(); n];
        for issue in &self.issues.whitespace {
            for list in whitespace.iter_mut() {
                list.push(issue.root.join(&issue.name).display().to_string());
            }
        }
        (0..n)
            .map(|pane| {
                let kinds = [
                    (
                        &invalid[pane],
                        tr!("Files with invalid encodings found"),
                        tr!("Some files were in an incorrect encoding. The names are something like:"),
                    ),
                    (
                        &shadowed[pane],
                        tr!("Files hidden by case insensitive comparison"),
                        tr!("You are running a case insensitive comparison on a case sensitive filesystem. The following files in this folder are hidden:"),
                    ),
                    (
                        &whitespace[pane],
                        tr!("Files had mismatched leading or trailing whitespace"),
                        tr!("This comparison found some files that differed only in leading or trailing whitespace. Their names appear as:"),
                    ),
                ];
                let present: Vec<_> = kinds.iter().filter(|(list, _, _)| !list.is_empty()).collect();
                if present.is_empty() {
                    return None;
                }
                let header = if present.len() == 1 {
                    present[0].1.to_string()
                } else {
                    tr!("Multiple errors occurred while scanning this folder").to_string()
                };
                let mut messages = Vec::new();
                for (list, _, secondary) in &present {
                    messages.push(secondary.to_string());
                    messages.push(list.join("\n"));
                    messages.push(String::new());
                }
                Some((header, messages.join("\n").trim().to_string()))
            })
            .collect()
    }

    /// Another tab saved `path`: refresh the rows showing it and their
    /// folders (`on_file_changed()`).
    pub fn file_changed(&mut self, path: &std::path::Path) -> Task<Message> {
        let ids: Vec<NodeId> = self
            .tree
            .all_rows()
            .into_iter()
            .filter(|&id| {
                self.tree
                    .row(id)
                    .is_some_and(|row| row.paths.iter().any(|p| p == path))
            })
            .flat_map(|id| self.tree.with_ancestors(id))
            .collect();
        self.refresh_rows(ids)
    }

    /// Re-reads the state of rows (`_update_item_state()`).
    fn refresh_rows(&self, ids: Vec<NodeId>) -> Task<Message> {
        let rows: Vec<_> = ids
            .into_iter()
            .filter_map(|id| {
                let row = self.tree.row(id)?;
                Some((id, row.paths.clone(), row.blocked_panes.clone()))
            })
            .collect();
        if rows.is_empty() {
            return Task::none();
        }
        let comparison = self.comparison.clone();
        let generation = self.model_gen;
        Task::perform(
            background(move || {
                rows.into_iter()
                    .map(|(id, paths, blocked)| {
                        (
                            id,
                            comparison.row_status_with_blocked_panes(&paths, &blocked),
                        )
                    })
                    .collect::<Vec<_>>()
            }),
            move |statuses| Message::StatusesUpdated(generation, statuses.unwrap_or_default()),
        )
    }

    fn refresh_visible(&mut self) {
        let previous = std::mem::take(&mut self.visible_ids);
        self.visible = self.tree.flatten();
        self.visible_ids = self.visible.iter().map(|v| v.id).collect();
        // A cursor hidden by collapsing moves to the collapsed row.
        if let Some(cursor) = self.sel.cursor
            && self.tree.get(cursor).is_some()
            && !self.visible_ids.contains(&cursor)
            && let Some(ancestor) = self
                .tree
                .with_ancestors(cursor)
                .into_iter()
                .find(|a| self.visible_ids.contains(a))
        {
            self.sel.set(ancestor);
        }
        self.sel.retain_visible(&self.visible_ids, &previous);
    }

    // --- Selection and navigation ---------------------------------------

    fn selected(&self) -> Vec<NodeId> {
        self.sel.selected(&self.visible_ids)
    }

    /// Whether the selection can be copied, deleted or opened: every
    /// selected row exists in the focused pane and no scan is running.
    fn selection_valid(&self) -> bool {
        let selected = self.selected();
        !selected.is_empty()
            && !self.busy()
            && selected.iter().all(|&id| {
                matches!(&self.tree.node(id).kind, Kind::Entry(row)
                    if row.status.panes.get(self.sel.pane).is_some_and(|p| p.exists && p.state != State::Error))
            })
    }

    fn scroll_to_row(&mut self, id: NodeId) -> Task<Message> {
        let Some(index) = self.visible_ids.iter().position(|&r| r == id) else {
            return Task::none();
        };
        let top = index as f32 * self.row_height;
        let target = if top < self.scroll_y {
            top
        } else if top + self.row_height > self.scroll_y + self.view_height {
            top + self.row_height - self.view_height
        } else {
            return Task::none();
        };
        self.scroll_y = target.max(0.0);
        iced::widget::operation::scroll_to(
            self.scroll_id.clone(),
            iced::widget::operation::AbsoluteOffset {
                x: None,
                y: Some(self.scroll_y),
            },
        )
    }

    fn navigate(&mut self, nav: Nav, extend: bool) -> Task<Message> {
        let rows = self.visible_ids.clone();
        let page = ((self.view_height / self.row_height) as isize - 1).max(1);
        match nav {
            Nav::Up => self.sel.move_by(&rows, -1, extend),
            Nav::Down => self.sel.move_by(&rows, 1, extend),
            Nav::PageUp => self.sel.move_by(&rows, -page, extend),
            Nav::PageDown => self.sel.move_by(&rows, page, extend),
            Nav::Home => self.sel.move_to(&rows, 0, extend),
            Nav::End => self
                .sel
                .move_to(&rows, rows.len().saturating_sub(1), extend),
            Nav::PaneLeft | Nav::PaneRight => {
                let target = self.sel.pane as isize + if nav == Nav::PaneRight { 1 } else { -1 };
                if (0..self.panes() as isize).contains(&target) {
                    self.sel.partner = None;
                    self.sel.pane = target as usize;
                }
                return Task::none();
            }
            Nav::Expand | Nav::Collapse | Nav::ExpandAll => {
                if let Some(cursor) = self.sel.cursor {
                    match nav {
                        Nav::Expand => self.tree.set_expanded(cursor, true),
                        Nav::Collapse => self.tree.set_expanded(cursor, false),
                        _ => self.tree.set_expanded_recursive(cursor, true),
                    }
                    self.refresh_visible();
                }
                return Task::none();
            }
            Nav::Parent => {
                if let Some(parent) = self.sel.cursor.and_then(|c| self.tree.node(c).parent) {
                    self.sel.set(parent);
                }
            }
            Nav::SelectAll => {
                self.sel.select_all(&rows);
                return Task::none();
            }
        }
        match self.sel.cursor {
            Some(cursor) => self.scroll_to_row(cursor),
            None => Task::none(),
        }
    }

    fn change_focus_pane(&mut self, delta: isize) {
        let n = self.panes() as isize;
        self.sel.partner = None;
        self.sel.pane = ((self.sel.pane as isize + delta).rem_euclid(n)) as usize;
    }

    /// `next_diff()`
    fn go_to_change(&mut self, forward: bool) -> Task<Message> {
        match self.tree.find_change(self.sel.cursor, forward) {
            Some(id) => {
                self.tree.expand_to(id);
                self.refresh_visible();
                self.sel.set(id);
                self.scroll_to_row(id)
            }
            None => Task::none(),
        }
    }

    // --- Opening comparisons ---------------------------------------------

    /// `run_diff_from_iter()`: compares a row's files, or its folders.
    fn comparison_for(&self, id: NodeId) -> Option<Comparison> {
        let row = self.tree.row(id)?;
        let first = row.status.panes.iter().find(|p| p.exists)?;
        if first.is_dir {
            let paths = row
                .paths
                .iter()
                .zip(&row.status.panes)
                .map(|(path, pane)| {
                    if pane.exists && pane.is_dir {
                        path.clone()
                    } else {
                        PathBuf::new()
                    }
                })
                .collect();
            Some(Comparison::Folders {
                paths,
                labels: Vec::new(),
                auto_compare: false,
            })
        } else {
            let paths: Vec<Option<PathBuf>> = row
                .paths
                .iter()
                .zip(&row.status.panes)
                .map(|(path, pane)| (pane.exists && !pane.is_dir).then(|| path.clone()))
                .collect();
            // Archives are compared as folders, as on the command line.
            if paths.iter().flatten().count() > 1
                && archive::all_archives(&paths.iter().map(Option::as_deref).collect::<Vec<_>>())
            {
                return Some(Comparison::Folders {
                    paths: paths.into_iter().map(Option::unwrap_or_default).collect(),
                    labels: Vec::new(),
                    auto_compare: false,
                });
            }
            Comparison::from_paths(paths, false).ok()
        }
    }

    fn comparable_row(&self, id: NodeId) -> Option<&Row> {
        let row = self.tree.row(id)?;
        let panes = &row.status.panes;
        if panes.iter().any(|p| p.state == State::Error) {
            return None;
        }
        if panes.iter().any(|p| p.is_dir) {
            // Archive folders are tied to this tab's lifetime.
            return (matches!(self.panes(), 2 | 3)
                && self.archives.iter().all(Option::is_none)
                && Some(id) != self.tree.root()
                && panes.len() == self.panes()
                && panes.iter().all(|p| p.exists && p.is_dir))
            .then_some(row);
        }
        panes.iter().any(|p| p.exists).then_some(row)
    }

    fn paired_paths(&self) -> Option<([&PathBuf; 2], bool)> {
        let (other, id) = self.sel.partner?;
        let entry = |pane: usize, id| {
            let row = self.tree.row(id)?;
            let status = row.status.panes.get(pane)?;
            if !status.exists || status.state == State::Error {
                return None;
            }
            // Archive subfolders cannot outlive this tab.
            if status.is_dir && (Some(id) == self.tree.root() || self.archives.get(pane)?.is_some())
            {
                return None;
            }
            Some((row.path(pane)?, status.is_dir))
        };
        let (first, is_dir) = entry(other, id)?;
        let (second, second_is_dir) = entry(self.sel.pane, self.sel.cursor?)?;
        if is_dir != second_is_dir {
            return None;
        }
        let paths = if other < self.sel.pane {
            [first, second]
        } else {
            [second, first]
        };
        Some((paths, is_dir))
    }

    fn can_compare(&self) -> bool {
        if self.sel.partner.is_some() {
            self.paired_paths().is_some()
        } else {
            self.selected()
                .into_iter()
                .any(|id| self.comparable_row(id).is_some())
        }
    }

    fn compare_selected(&self, events: &mut Vec<Event>) {
        // Recheck the paths at dispatch, not while rendering menus.
        if self.sel.partner.is_some() {
            if let Some((paths, is_dir)) = self.paired_paths()
                && paths.iter().all(|path| {
                    if is_dir {
                        path.is_dir()
                    } else {
                        path.is_file()
                    }
                })
                && let Ok(comparison) =
                    Comparison::from_paths(paths.map(|path| Some(path.clone())).into(), false)
            {
                events.push(Event::Open(comparison));
            }
            return;
        }
        for id in self.selected() {
            if let Some(row) = self.comparable_row(id)
                && row.status.panes.iter().enumerate().all(|(pane, status)| {
                    !status.exists
                        || row.path(pane).is_some_and(|path| {
                            if status.is_dir {
                                path.is_dir()
                            } else {
                                path.is_file()
                            }
                        })
                })
                && let Some(comparison) = self.comparison_for(id)
            {
                events.push(Event::Open(comparison));
            }
        }
    }

    /// `on_treeview_row_activated()`: files are compared, folders expand
    /// or collapse; a missing entry uses the neighbouring pane.
    fn activate(&mut self, id: NodeId, pane: usize, events: &mut Vec<Event>) {
        let Some(row) = self.tree.row(id) else {
            return;
        };
        const ORDERING: [[usize; 3]; 3] = [[0, 1, 2], [1, 2, 0], [2, 1, 0]];
        let n = self.panes();
        let Some(pane) = ORDERING[pane.min(2)]
            .iter()
            .copied()
            .find(|&p| p < n && row.status.panes.get(p).is_some_and(|s| s.exists))
        else {
            return;
        };
        if row.status.panes[pane].is_dir {
            let expanded = self.tree.node(id).expanded;
            self.tree.set_expanded(id, !expanded);
            self.refresh_visible();
        } else if let Some(comparison) = self.comparison_for(id) {
            events.push(Event::Open(comparison));
        }
    }

    // --- File operations --------------------------------------------------

    fn copy_destination(&self, direction: isize) -> Option<usize> {
        let dst = self.sel.pane.checked_add_signed(direction)?;
        (dst < self.panes()
            && self.selection_valid()
            && self
                .selected()
                .into_iter()
                .all(|id| self.tree.row(id).is_some_and(|row| row.path(dst).is_some())))
        .then_some(dst)
    }

    fn queue_copy(&mut self, direction: isize) -> Task<Message> {
        let src = self.sel.pane;
        let Some(dst) = self.copy_destination(direction) else {
            return Task::none();
        };
        for id in self.selected().into_iter().rev() {
            let Some(row) = self.tree.row(id) else {
                continue;
            };
            self.ops.push_back(Op::Copy {
                node: id,
                src: row.paths[src].clone(),
                dst: row.paths[dst].clone(),
                replace: false,
            });
        }
        self.run_ops()
    }

    fn queue_delete(&mut self) -> Task<Message> {
        if self.search.is_some() || self.dialog.is_some() || !self.selection_valid() {
            return Task::none();
        }
        let pane = self.sel.pane;
        for id in self.selected().into_iter().rev() {
            if Some(id) == self.tree.root() {
                continue;
            }
            let Some(row) = self.tree.row(id) else {
                continue;
            };
            self.ops.push_back(Op::Delete {
                node: id,
                path: row.paths[pane].clone(),
                permanently: false,
            });
        }
        self.run_ops()
    }

    fn has_pending_file_operations(&self) -> bool {
        self.op_running
            || !self.ops.is_empty()
            || matches!(
                self.dialog,
                Some(Dialog::ReplaceFolder { .. } | Dialog::DeletePermanently { .. })
            )
    }

    fn run_ops(&mut self) -> Task<Message> {
        if self.op_running || self.dialog.is_some() {
            return Task::none();
        }
        let Some(op) = self.ops.pop_front() else {
            return Task::none();
        };
        self.op_running = true;
        let others: Vec<PathBuf> = match &op {
            Op::Delete { node, path, .. } => self
                .tree
                .row(*node)
                .map(|row| {
                    (0..row.paths.len())
                        .filter_map(|pane| row.path(pane))
                        .filter(|other| *other != path)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
            Op::Copy { .. } => Vec::new(),
        };
        let generation = self.model_gen;
        Task::perform(background(move || execute(op, &others)), move |result| {
            Message::OpFinished(
                generation,
                result.unwrap_or(OpResult::Failed {
                    title: tr!("Error").into(),
                    message: tr!("The operation was interrupted").into(),
                    stop: true,
                }),
            )
        })
    }

    fn op_finished(&mut self, generation: u64, result: OpResult) -> Task<Message> {
        self.op_running = false;
        if generation != self.model_gen {
            return self.run_ops();
        }
        let mut tasks = Vec::new();
        match result {
            OpResult::Copied { node, outcome } => match outcome {
                // `file_created()`: the row and its folders change state
                CopyOutcome::File => tasks.push(self.refresh_rows(self.tree.with_ancestors(node))),
                CopyOutcome::Folder => {
                    tasks.push(self.rescan_row(node));
                    let ancestors = self.tree.with_ancestors(node).into_iter().skip(1).collect();
                    tasks.push(self.refresh_rows(ancestors));
                }
                CopyOutcome::Nothing => {}
            },
            OpResult::Deleted {
                node,
                still_present,
            } => {
                // `file_deleted()`
                if still_present {
                    tasks.push(self.refresh_rows(self.tree.with_ancestors(node)));
                } else if self.tree.get(node).is_some() {
                    let ancestors: Vec<NodeId> =
                        self.tree.with_ancestors(node).into_iter().skip(1).collect();
                    self.tree.remove(node);
                    self.refresh_visible();
                    tasks.push(self.refresh_rows(ancestors));
                }
            }
            OpResult::FolderExists(op) => {
                if let Op::Copy { dst, .. } = &op {
                    let name = dst
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let parent = dst
                        .parent()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    self.dialog = Some(Dialog::ReplaceFolder { op, name, parent });
                }
            }
            OpResult::NeedsConfirmation(op) => {
                if let Op::Delete { path, .. } = &op {
                    let path = path.display().to_string();
                    self.dialog = Some(Dialog::DeletePermanently { op, path });
                }
            }
            OpResult::Failed {
                title,
                message,
                stop,
            } => {
                if stop {
                    self.ops.retain(|op| !matches!(op, Op::Delete { .. }));
                }
                self.dialog = Some(Dialog::Error { title, message });
            }
        }
        tasks.push(self.run_ops());
        Task::batch(tasks)
    }

    fn answer_dialog(&mut self, yes: bool) -> Task<Message> {
        match self.dialog.take() {
            Some(Dialog::ReplaceFolder { op, .. }) => {
                if yes && let Op::Copy { node, src, dst, .. } = op {
                    self.ops.push_front(Op::Copy {
                        node,
                        src,
                        dst,
                        replace: true,
                    });
                }
            }
            Some(Dialog::DeletePermanently { op, .. }) => {
                if yes && let Op::Delete { node, path, .. } = op {
                    self.ops.push_front(Op::Delete {
                        node,
                        path,
                        permanently: true,
                    });
                } else {
                    self.ops.retain(|op| !matches!(op, Op::Delete { .. }));
                }
            }
            Some(Dialog::Error { .. }) | None => {}
        }
        self.run_ops()
    }

    fn open_external(&self, shared: &Shared) -> Task<Message> {
        if !self.selection_valid() {
            return Task::none();
        }
        let pane = self.sel.pane;
        let paths: Vec<PathBuf> = self
            .selected()
            .into_iter()
            .filter_map(|id| self.tree.row(id).map(|r| r.paths[pane].clone()))
            .collect();
        let settings = ExternalEditorSettings {
            use_system_editor: shared.settings.use_system_editor,
            custom_editor_command: shared.settings.custom_editor_command.clone(),
        };
        Task::perform(
            background(move || {
                paths
                    .iter()
                    .filter_map(|path| {
                        let result = meld_files::open_external_command(path, 1, &settings, false)
                            .map_err(|e| e.to_string())
                            .and_then(|argv| {
                                meld_files::spawn_detached(&argv).map_err(|e| e.to_string())
                            });
                        result.err()
                    })
                    .collect::<Vec<_>>()
            }),
            |errors| Message::OpenedExternal(errors.unwrap_or_default()),
        )
    }

    fn copy_paths(&self) -> Task<Message> {
        let pane = self.sel.pane;
        let paths: Vec<String> = self
            .selected()
            .into_iter()
            .filter_map(|id| self.tree.row(id))
            .filter(|r| r.status.panes.get(pane).is_some_and(|p| p.exists))
            .map(|r| r.paths[pane].display().to_string())
            .collect();
        if paths.is_empty() {
            return Task::none();
        }
        iced::clipboard::write(paths.join("\n"))
    }

    fn expand_selected(&mut self, expanded: bool) {
        let selected = self.selected();
        let targets = if selected.is_empty() {
            self.tree.root().into_iter().collect()
        } else {
            selected
        };
        for id in targets {
            self.tree.set_expanded_recursive(id, expanded);
        }
        if let Some(root) = self.tree.root() {
            self.tree.set_expanded(root, true);
        }
        self.refresh_visible();
    }

    // --- Update -----------------------------------------------------------

    pub fn update(
        &mut self,
        message: Message,
        shared: &mut Shared,
        events: &mut Vec<Event>,
    ) -> Task<Message> {
        match message {
            Message::Scan(job, event) => return self.handle_scan(job, event, events),
            Message::StatusesUpdated(generation, statuses) => {
                if generation == self.model_gen {
                    for (id, status) in statuses {
                        if self.tree.get(id).is_some() {
                            self.tree.set_status(id, status);
                        }
                    }
                }
            }
            Message::Browse(pane) => {
                // Starts next to the current folder, like `set_file()` did.
                let start = self
                    .roots
                    .get(pane)
                    .filter(|r| !r.as_os_str().is_empty())
                    .and_then(|r| r.parent().map(Path::to_path_buf))
                    .or_else(|| self.last_folder.clone())
                    .or_else(ui::chooser::default_folder);
                return ui::chooser::pick_folder(tr!("Select Folder"), start)
                    .map(move |path| Message::Browsed(pane, path));
            }
            Message::Browsed(pane, path) => {
                let Some(path) = path else {
                    return Task::none();
                };
                if pane >= self.panes() {
                    return Task::none();
                }
                self.last_folder = path.parent().map(Path::to_path_buf);
                self.roots[pane] = path;
                self.labels[pane].clear();
                // Unmounts or deletes a previously opened archive.
                self.archives[pane] = None;
                self.clear_exclusions();
                if self.ready() {
                    events.push(Event::Recent(Comparison::Folders {
                        paths: self.shown_paths(),
                        labels: Vec::new(),
                        auto_compare: false,
                    }));
                }
                return self.start_scan(false);
            }
            Message::RowPressed(pane, id) => {
                self.popup = None;
                self.search = None;
                let Some(index) = self.visible_ids.iter().position(|&r| r == id) else {
                    return Task::none();
                };
                let command = self.modifiers.command();
                let shift = self.modifiers.shift();
                let plain = !command && !shift;
                let double = plain
                    && self.last_click.is_some_and(|(p, r, t)| {
                        p == pane && r == id && t.elapsed() < DOUBLE_CLICK
                    });
                if double {
                    self.last_click = None;
                    self.sel.select_cell(pane, id, false);
                    self.activate(id, pane, events);
                } else {
                    if pane != self.sel.pane {
                        let pair = command && !shift && self.sel.cursor != self.tree.root();
                        self.sel.select_cell(pane, id, pair);
                    } else {
                        self.sel.click(&self.visible_ids, index, command, shift);
                    }
                    self.last_click = plain.then(|| (pane, id, Instant::now()));
                }
            }
            Message::RowRightPressed(pane, id) => {
                let selected = self.sel.is_selected(pane, id);
                if pane != self.sel.pane || !selected {
                    self.sel.select_cell(pane, id, selected);
                }
                self.search = None;
                self.context_pending = true;
            }
            Message::ContextMenu(point) => {
                if std::mem::take(&mut self.context_pending) && !self.sel.is_empty() {
                    self.popup = Some(Popup::Context(point));
                }
            }
            Message::ToggleExpand(id) => {
                let expanded = self.tree.node(id).expanded;
                self.tree.set_expanded(id, !expanded);
                self.refresh_visible();
            }
            Message::Nav(nav, extend) => {
                if self.dialog.is_some() {
                    return Task::none();
                }
                self.popup = None;
                self.search = None;
                return self.navigate(nav, extend);
            }
            Message::Modifiers(modifiers) => self.modifiers = modifiers,
            Message::Scrolled(viewport) => {
                self.scroll_y = viewport.absolute_offset().y;
                self.view_height = viewport.bounds().height.max(self.row_height);
            }
            Message::Compare => {
                self.popup = None;
                self.compare_selected(events);
            }
            Message::Exclude => {
                if self.has_pending_file_operations() {
                    return Task::none();
                }
                self.popup = None;
                let keys = self.selected_keys();
                return self.exclude_rows(&keys, &shared.settings);
            }
            Message::Copy(direction) => {
                self.popup = None;
                return self.queue_copy(direction);
            }
            Message::Delete => {
                self.popup = None;
                return self.queue_delete();
            }
            Message::CollapseRecursive => {
                self.popup = None;
                self.expand_selected(false);
            }
            Message::ExpandRecursive => {
                self.popup = None;
                self.expand_selected(true);
            }
            Message::OpenExternal => {
                self.popup = None;
                return self.open_external(shared);
            }
            Message::OpenedExternal(errors) => {
                if !errors.is_empty() {
                    events.push(Event::Notify(errors.join("\n")));
                }
            }
            Message::CopyPaths => {
                self.popup = None;
                return self.copy_paths();
            }
            Message::Swap => {
                self.popup = None;
                if self.panes() == 2 {
                    self.roots.reverse();
                    self.labels.reverse();
                    self.archives.reverse();
                    self.exclusion_panes_reversed ^= true;
                    return self.start_scan(true);
                }
            }
            Message::Refresh => {
                self.popup = None;
                return self.start_scan(true);
            }
            Message::Stop => {
                for job in &self.jobs {
                    job.cancel.store(true, Ordering::Relaxed);
                }
            }
            Message::Change(forward) => return self.go_to_change(forward),
            Message::ToggleFilterMenu => {
                self.popup = if self.popup == Some(Popup::Filters) {
                    None
                } else {
                    Some(Popup::Filters)
                };
            }
            Message::ToggleExclusions => {
                if self.popup == Some(Popup::Exclusions) {
                    self.popup = None;
                } else if !self.exclusions.is_empty() {
                    self.search = None;
                    self.popup = Some(Popup::Exclusions);
                }
            }
            Message::RestoreExclusion(_) | Message::RestoreAllExclusions
                if self.has_pending_file_operations() =>
            {
                return Task::none();
            }
            Message::RestoreExclusion(key) => {
                if self.exclusions.contains(&key) {
                    exclusions::restore(&mut self.exclusions, &key);
                    return self.rescan_after_restore(&shared.settings);
                }
            }
            Message::RestoreAllExclusions => {
                if !self.exclusions.is_empty() {
                    self.exclusions.clear();
                    return self.rescan_after_restore(&shared.settings);
                }
            }
            Message::ClosePopup => self.popup = None,
            Message::ToggleStatus(kind) => {
                // The status filters are a setting shared by every folder
                // comparison; the settings change rescans.
                let mut filters = StatusFilters::from_names(&shared.settings.folder_status_filters);
                match kind {
                    StatusKind::Same => filters.normal = !filters.normal,
                    StatusKind::New => filters.new = !filters.new,
                    StatusKind::Modified => filters.modified = !filters.modified,
                }
                shared.settings.folder_status_filters =
                    filters.names().into_iter().map(String::from).collect();
                events.push(Event::SettingsChanged);
            }
            Message::ToggleNameFilter(index) => {
                if let Some(filter) = self.name_filters.get_mut(index) {
                    let active = filter.active;
                    filter.set_active(!active);
                    self.rebuild_comparison(&shared.settings);
                    return self.start_scan(true);
                }
            }
            Message::ToggleIgnoreCase | Message::ToggleNormalize | Message::ToggleTextFilters => {
                match message {
                    Message::ToggleIgnoreCase => self.ignore_case = !self.ignore_case,
                    Message::ToggleNormalize => self.normalize_encoding = !self.normalize_encoding,
                    _ => self.apply_text_filters = !self.apply_text_filters,
                }
                self.rebuild_comparison(&shared.settings);
                return self.start_scan(true);
            }
            Message::OpFinished(generation, result) => return self.op_finished(generation, result),
            Message::DialogAnswer(yes) => return self.answer_dialog(yes),
            Message::HideBanners => self.banners = Banners::default(),
            Message::SearchStart(text) => return self.start_search(text),
            Message::SearchInput(text) => {
                if let Some(search) = &mut self.search {
                    search.set_text(text);
                    return self.search_step(Step::First);
                }
            }
            Message::SearchKey(key) => match key {
                EntryKey::Close => self.search = None,
                EntryKey::Step(step) => {
                    if let Some(search) = &mut self.search {
                        search.touch();
                    }
                    return self.search_step(step);
                }
                EntryKey::Activate => {
                    self.search = None;
                    self.compare_selected(events);
                }
            },
            Message::SearchTick => {
                if self.search.as_ref().is_some_and(TreeSearch::expired) {
                    self.search = None;
                }
            }
            Message::PathLabel(pane) => {
                self.popup = match self.popup {
                    Some(Popup::Path { pane: p, .. }) if p == pane => None,
                    _ if pane < self.panes() && !self.shown_path(pane).as_os_str().is_empty() => {
                        Some(Popup::Path { pane, picked: None })
                    }
                    _ => None,
                };
            }
            Message::PathPick(index) => {
                if let Some(Popup::Path { picked, .. }) = &mut self.popup {
                    *picked = Some(index);
                }
            }
            Message::PathCopy | Message::PathOpenFolder => {
                let Some(path) = self.picked_path() else {
                    return Task::none();
                };
                self.popup = None;
                if matches!(message, Message::PathCopy) {
                    return iced::clipboard::write(path.display().to_string());
                }
                return Task::perform(
                    background(move || {
                        meld_files::spawn_detached(
                            &meld_files::external::open_containing_folder_command(&path),
                        )
                        .err()
                        .map(|e| e.to_string())
                    }),
                    |error| Message::OpenedExternal(error.flatten().into_iter().collect()),
                );
            }
            Message::ArchiveOpened(pane, generation, result) => {
                return self.archive_opened(pane, generation, result);
            }
        }
        Task::none()
    }

    // --- Type-to-search ---------------------------------------------------

    fn start_search(&mut self, text: String) -> Task<Message> {
        if !self.ready() || self.dialog.is_some() {
            return Task::none();
        }
        self.popup = None;
        self.search = Some(TreeSearch::new(text));
        Task::batch([
            iced::widget::operation::focus(search::INPUT_ID),
            self.search_step(Step::First),
        ])
    }

    /// The names searched in: the focused pane's names of the shown rows.
    fn search_names(&self) -> Vec<String> {
        let pane = self.sel.pane;
        self.visible_ids
            .iter()
            .map(|&id| match &self.tree.node(id).kind {
                Kind::Entry(row) => row.names.get(pane).cloned().unwrap_or_default(),
                _ => String::new(),
            })
            .collect()
    }

    fn search_step(&mut self, step: Step) -> Task<Message> {
        let Some(search) = &self.search else {
            return Task::none();
        };
        let current = self.sel.cursor_index(&self.visible_ids);
        match search::find_row(&self.search_names(), &search.text, current, step) {
            Some(index) => {
                let id = self.visible_ids[index];
                self.sel.set(id);
                self.scroll_to_row(id)
            }
            None => Task::none(),
        }
    }

    /// The path picked in the open path label drop-down.
    fn picked_path(&self) -> Option<PathBuf> {
        let Some(Popup::Path { pane, picked }) = self.popup else {
            return None;
        };
        let path = self.shown_path(pane);
        let segments = pathlabel::segments(path);
        match picked {
            Some(i) => segments.get(i).cloned(),
            None => Some(path.to_path_buf()),
        }
    }

    pub(crate) fn dismiss_filters_on_unbound_key(
        &mut self,
        bindings: &Bindings,
        key: &Key,
        modifiers: Modifiers,
    ) {
        // Dismiss the anchored panels without invoking Stop's dialog or job handling.
        if bindings.customized("stop")
            && *key == Key::Named(Named::Escape)
            && modifiers.is_empty()
            && self.dialog.is_none()
            && matches!(self.popup, Some(Popup::Filters | Popup::Exclusions))
        {
            self.popup = None;
        }
    }

    pub fn command(
        &mut self,
        command: Command,
        shared: &mut Shared,
        events: &mut Vec<Event>,
    ) -> Task<Message> {
        if self.dialog.is_some() {
            return match command {
                Command::Stop => self.answer_dialog(false),
                Command::Activate => self.answer_dialog(true),
                _ => Task::none(),
            };
        }
        match command {
            Command::Stop => {
                if self.popup.is_some() || self.search.is_some() {
                    self.popup = None;
                    self.search = None;
                    Task::none()
                } else {
                    self.update(Message::Stop, shared, events)
                }
            }
            Command::Activate => self.update(Message::Compare, shared, events),
            Command::PushLeft => self.update(Message::Copy(-1), shared, events),
            Command::PushRight => self.update(Message::Copy(1), shared, events),
            Command::Delete => self.update(Message::Delete, shared, events),
            Command::OpenExternal => self.update(Message::OpenExternal, shared, events),
            Command::NextChange => self.go_to_change(true),
            Command::PreviousChange => self.go_to_change(false),
            Command::SwapPanes => self.update(Message::Swap, shared, events),
            Command::Refresh => self.update(Message::Refresh, shared, events),
            Command::Filter => self.update(Message::ToggleFilterMenu, shared, events),
            Command::Find => self.start_search(String::new()),
            Command::NextPane => {
                self.change_focus_pane(1);
                Task::none()
            }
            Command::PreviousPane => {
                self.change_focus_pane(-1);
                Task::none()
            }
            _ => Task::none(),
        }
    }

    pub fn request_close(
        &mut self,
        _shared: &mut Shared,
        events: &mut Vec<Event>,
    ) -> Task<Message> {
        for job in &self.jobs {
            job.cancel.store(true, Ordering::Relaxed);
        }
        events.push(Event::Close { status: 0 });
        Task::none()
    }

    pub fn settings_changed(&mut self, shared: &Shared) -> Task<Message> {
        let settings = &shared.settings;
        self.update_metrics(shared);
        self.columns = Column::from_settings(settings);

        let mut filters_changed = false;
        if settings.filename_filters != self.name_filter_settings {
            let new = filters_from(&settings.filename_filters, FilterKind::Shell);
            filters_changed |= active_patterns(&new) != active_patterns(&self.name_filters);
            self.name_filters = new;
            self.name_filter_settings = settings.filename_filters.clone();
        }
        if settings.text_filters != self.text_filter_settings {
            let new = filters_from(&settings.text_filters, FilterKind::Regex);
            filters_changed |= active_patterns(&new) != active_patterns(&self.text_filters);
            self.text_filters = new;
            self.text_filter_settings = settings.text_filters.clone();
        }
        let options = self.folder_options(settings);
        if filters_changed || options != self.comparison.options {
            self.rebuild_comparison(settings);
            return self.start_scan(true);
        }
        Task::none()
    }

    pub fn subscription(&self) -> Subscription<Message> {
        if self.search.is_some() {
            iced::time::every(Duration::from_millis(500)).map(|_| Message::SearchTick)
        } else {
            Subscription::none()
        }
    }

    // --- View -------------------------------------------------------------

    pub fn toolbar<'a>(&'a self, shared: &'a Shared) -> Element<'a, Message> {
        let valid = self.selection_valid();
        let mut r = row![].spacing(2).align_y(iced::Center);
        r = r.push(ui::tool_button(
            "⇔",
            shared
                .shortcuts
                .tip(tr!("Compare Selected"), "folder-compare"),
            self.can_compare().then_some(Message::Compare),
        ));
        r = r.push(ui::tool_button(
            icon::LEFT,
            shared
                .shortcuts
                .tip(tr!("Copy to left"), "folder-copy-left"),
            self.copy_destination(-1).map(|_| Message::Copy(-1)),
        ));
        r = r.push(ui::tool_button(
            icon::RIGHT,
            shared
                .shortcuts
                .tip(tr!("Copy to right"), "folder-copy-right"),
            self.copy_destination(1).map(|_| Message::Copy(1)),
        ));
        r = r.push(ui::tool_button(
            "✖",
            shared
                .shortcuts
                .tip(tr!("Delete selected"), "folder-delete"),
            valid.then_some(Message::Delete),
        ));
        r = r.push(ui::tool_button(
            icon::FILTER,
            shared.shortcuts.tip(tr!("Filters"), "filter"),
            Some(Message::ToggleFilterMenu),
        ));
        if self.busy() {
            r = r.push(ui::tool_button(
                icon::STOP,
                shared.shortcuts.tip(tr!("Stop scanning"), "stop"),
                Some(Message::Stop),
            ));
        } else {
            r = r.push(ui::tool_button(
                icon::REFRESH,
                shared.shortcuts.tip(tr!("Refresh"), "refresh"),
                Some(Message::Refresh),
            ));
        }
        r.into()
    }

    pub fn menu_items(&self, shared: &Shared) -> Vec<menu::Item<Message>> {
        self.action_items(true, &shared.shortcuts)
    }

    fn action_items(
        &self,
        full: bool,
        bindings: &crate::command::Bindings,
    ) -> Vec<menu::Item<Message>> {
        let item = |label: &str, id: Option<&str>, message| {
            menu::Item::with_hint(label, id.and_then(|id| bindings.labels(id)), message)
        };
        let valid = self.selection_valid();
        let has_selection = !self.sel.is_empty();
        let n = self.panes();
        let single_folder = self.sel.len() == 1
            && self
                .selected()
                .first()
                .is_some_and(|&id| self.tree.has_children(id));
        let mut items = vec![
            item(
                tr!("Compare Selected"),
                Some("folder-compare"),
                self.can_compare().then_some(Message::Compare),
            ),
            menu::Item::Separator,
            item(
                tr!("Copy to Left"),
                Some("folder-copy-left"),
                self.copy_destination(-1).map(|_| Message::Copy(-1)),
            ),
            item(
                tr!("Copy to Right"),
                Some("folder-copy-right"),
                self.copy_destination(1).map(|_| Message::Copy(1)),
            ),
            item(
                tr!("Delete Selected"),
                Some("folder-delete"),
                valid.then_some(Message::Delete),
            ),
            menu::Item::Separator,
            item(
                tr!("Collapse Recursively"),
                None,
                single_folder.then_some(Message::CollapseRecursive),
            ),
            item(
                tr!("Expand Recursively"),
                None,
                single_folder.then_some(Message::ExpandRecursive),
            ),
            menu::Item::Separator,
            item(
                tr!("Open Externally"),
                Some("open-external"),
                valid.then_some(Message::OpenExternal),
            ),
            item(
                tr!("Copy File Paths"),
                None,
                has_selection.then_some(Message::CopyPaths),
            ),
        ];
        if !full {
            // S1: the context menu is the only entry point.
            let count = exclusions::top_level(&self.selected_keys()).len();
            items.push(menu::Item::Separator);
            items.push(item(
                &tr!("Exclude from this comparison ({count})", count = count),
                None,
                (count > 0 && !self.has_pending_file_operations()).then_some(Message::Exclude),
            ));
        }
        if full {
            items.extend([
                menu::Item::Separator,
                item(
                    tr!("Previous Change"),
                    Some("previous-change"),
                    Some(Message::Change(false)),
                ),
                item(
                    tr!("Next Change"),
                    Some("next-change"),
                    Some(Message::Change(true)),
                ),
                item(
                    tr!("Swap Panes"),
                    Some("swap-panes"),
                    (n == 2).then_some(Message::Swap),
                ),
                item(tr!("Refresh"), Some("refresh"), Some(Message::Refresh)),
                item(
                    tr!("Filters"),
                    Some("filter"),
                    Some(Message::ToggleFilterMenu),
                ),
            ]);
        }
        items
    }

    fn filter_items(&self, settings_filters: StatusFilters) -> Vec<menu::Item<Message>> {
        let mut items = vec![
            menu::Item::Heading(tr!("File Status").into()),
            menu::Item::toggle(
                tr!("Same"),
                settings_filters.normal,
                Message::ToggleStatus(StatusKind::Same),
            ),
            menu::Item::toggle(
                tr!("New"),
                settings_filters.new,
                Message::ToggleStatus(StatusKind::New),
            ),
            menu::Item::toggle(
                tr!("Modified"),
                settings_filters.modified,
                Message::ToggleStatus(StatusKind::Modified),
            ),
            menu::Item::Separator,
        ];
        if !self.name_filters.is_empty() {
            items.push(menu::Item::Heading(tr!("Filename Filters").into()));
            for (i, filter) in self.name_filters.iter().enumerate() {
                if filter.is_valid() {
                    items.push(menu::Item::toggle(
                        filter.label.clone(),
                        filter.active,
                        Message::ToggleNameFilter(i),
                    ));
                } else {
                    items.push(menu::Item::disabled(tr!("{} (invalid)", filter.label)));
                }
            }
            items.push(menu::Item::Separator);
        }
        items.push(menu::Item::toggle(
            tr!("Ignore Filename Case"),
            self.ignore_case,
            Message::ToggleIgnoreCase,
        ));
        items.push(menu::Item::toggle(
            tr!("Normalize Unicode Paths"),
            self.normalize_encoding,
            Message::ToggleNormalize,
        ));
        items.push(menu::Item::toggle(
            tr!("Apply Text Filters"),
            self.apply_text_filters,
            Message::ToggleTextFilters,
        ));
        items
    }

    pub fn view<'a>(&'a self, shared: &'a Shared) -> Element<'a, Message> {
        let colors = shared.style.status_colors();
        let mut content = column![].width(Length::Fill).height(Length::Fill);

        if let Some(note) = &self.banners.identical {
            let headline = if self.exclusions.is_empty() {
                tr!("Folders have no differences")
            } else {
                tr!("No differences found among visible items")
            };
            content = content.push(ui::banner(
                BannerKind::Info,
                headline,
                Some(note.clone()),
                vec![(tr!("Hide").to_string(), Message::HideBanners)],
            ));
        }
        if let Some(dup) = &self.banners.duplicate {
            content = content.push(ui::banner(
                BannerKind::Warning,
                tr!("Folder {} is being compared to itself", dup.display()),
                None,
                vec![(tr!("Hide").to_string(), Message::HideBanners)],
            ));
        }
        if self.banners.cancelled {
            content = content.push(ui::banner(
                BannerKind::Warning,
                tr!("Folder scan stopped"),
                Some(tr!("Not all folders have been compared.").to_string()),
                vec![
                    (tr!("Refresh").to_string(), Message::Refresh),
                    (tr!("Hide").to_string(), Message::HideBanners),
                ],
            ));
        }

        let headers = self.pane_headers();

        let mut lower = column![].width(Length::Fill).height(Length::Fill);
        if self.banners.pane_errors.iter().any(Option::is_some) {
            let mut errors = row![].spacing(linkmap::WIDTH).width(Length::Fill);
            for error in &self.banners.pane_errors {
                let cell: Element<'_, Message> = match error {
                    Some((heading, details)) => ui::banner(
                        BannerKind::Error,
                        heading.as_str(),
                        Some(details.clone()),
                        vec![(tr!("Hide").to_string(), Message::HideBanners)],
                    ),
                    None => Space::new().width(Length::Fill).into(),
                };
                errors = errors.push(container(cell).width(Length::FillPortion(1)));
            }
            lower = lower.push(errors);
        }

        if !self.ready() {
            let note = if self.opening_archives() {
                tr!("Opening archive…")
            } else {
                tr!("Select a folder for each pane to compare")
            };
            lower = lower.push(ui::separator(false));
            lower = lower.push(container(text(note).style(ui::dim_text)).center(Length::Fill));
        } else {
            let links =
                linkmap::Colors::new(&shared.style.diff_colors(shared.settings.diff_colors, None));
            lower = lower.push(iced::widget::responsive(move |size| {
                let columns = self.fitting_columns(size.width);
                let mut area = column![].width(Length::Fill).height(Length::Fill);
                if !columns.is_empty() {
                    area = area.push(self.column_headers(&columns));
                }
                area.push(ui::separator(false))
                    .push(self.rows_view(shared, &colors, links, columns, size.width))
                    .into()
            }));
        }

        if self.busy() {
            let label = if self.progress.is_empty() {
                tr!("Scanning…").to_string()
            } else {
                tr!("Scanning {}", self.progress)
            };
            lower = lower.push(
                container(
                    row![
                        text(label)
                            .size(13)
                            .width(Length::Fill)
                            .wrapping(text::Wrapping::None),
                        ui::text_button(tr!("Stop"), Some(Message::Stop)),
                    ]
                    .spacing(8)
                    .align_y(iced::Center),
                )
                .padding([2, 10])
                .width(Length::Fill)
                .clip(true)
                .style(ui::header_bar),
            );
        }

        let lower = match self.popup {
            Some(Popup::Path { pane, picked }) => self.path_popover(lower, pane, picked),
            _ => lower.into(),
        };
        content = if self.exclusions.is_empty() {
            content.push(headers).push(lower)
        } else {
            let open = self.popup == Some(Popup::Exclusions) && self.dialog.is_none();
            let can_change_exclusions = !self.has_pending_file_operations();
            content
                .push(exclusion_panel::bar(self.exclusions.len()))
                .push(exclusion_panel::below_bar(
                    column![headers, lower],
                    &self.exclusions,
                    open,
                    can_change_exclusions,
                ))
        };

        // Right clicks on rows open the context menu where they happened.
        let mut base: Element<'_, Message> = keys::KeyListener::new(content, |_, _| None)
            .on_right_click(Message::ContextMenu)
            .into();

        match self.popup {
            Some(Popup::Filters) => {
                let filters = StatusFilters::from_names(&shared.settings.folder_status_filters);
                base = menu::overlay(
                    base,
                    self.filter_items(filters),
                    menu::Anchor::TopRight(8.0),
                    Message::ClosePopup,
                );
            }
            Some(Popup::Context(point)) => {
                base = menu::context(
                    base,
                    self.action_items(false, &shared.shortcuts),
                    point,
                    Message::ClosePopup,
                );
            }
            Some(Popup::Exclusions | Popup::Path { .. }) | None => {}
        }

        match &self.dialog {
            None => base,
            Some(dialog) => {
                ui::modal::modal(base, self.dialog_view(dialog), Message::DialogAnswer(false))
            }
        }
    }

    fn dialog_view<'a>(&'a self, dialog: &'a Dialog) -> Element<'a, Message> {
        let cancel = || {
            button(text(tr!("Cancel")))
                .style(button::secondary)
                .on_press(Message::DialogAnswer(false))
        };
        match dialog {
            Dialog::ReplaceFolder { name, parent, .. } => ui::modal::dialog(
                tr!("Replace folder “{}”?", name),
                text(tr!(
                    "Another folder with the same name already exists in “{}”.\nIf you replace the existing folder, all files in it will be lost.",
                    parent
                )),
                vec![
                    cancel().into(),
                    button(text(tr!("Replace")))
                        .style(button::danger)
                        .on_press(Message::DialogAnswer(true))
                        .into(),
                ],
            ),
            Dialog::DeletePermanently { path, .. } => ui::modal::dialog(
                tr!("Delete Permanently?"),
                text(tr!(
                    "“{}” can’t be put in the trash. Do you want to delete it immediately?",
                    path
                )),
                vec![
                    cancel().into(),
                    button(text(tr!("Delete Permanently")))
                        .style(button::danger)
                        .on_press(Message::DialogAnswer(true))
                        .into(),
                ],
            ),
            Dialog::Error { title, message } => ui::modal::dialog(
                title.as_str(),
                text(message.as_str()),
                vec![
                    button(text(tr!("OK")))
                        .on_press(Message::DialogAnswer(false))
                        .into(),
                ],
            ),
        }
    }

    /// The path label drop-down of `pane`, below its header.
    fn path_popover<'a>(
        &'a self,
        base: impl Into<Element<'a, Message>>,
        pane: usize,
        picked: Option<usize>,
    ) -> Element<'a, Message> {
        let mut popover = Some(pathlabel::popover(
            self.shown_path(pane),
            picked,
            pathlabel::Actions {
                pick: Box::new(Message::PathPick),
                copy: Message::PathCopy,
                open_folder: Message::PathOpenFolder,
            },
        ));
        let mut layer = row![]
            .spacing(linkmap::WIDTH)
            .width(Length::Fill)
            .padding([2, 4]);
        for p in 0..self.panes() {
            layer = layer.push(match if p == pane { popover.take() } else { None } {
                Some(popover) => Element::from(
                    container(iced::widget::opaque(popover)).width(Length::FillPortion(1)),
                ),
                None => Space::new().width(Length::FillPortion(1)).into(),
            });
        }
        stack![
            base.into(),
            mouse_area(container(layer).width(Length::Fill).height(Length::Fill))
                .on_press(Message::ClosePopup),
        ]
        .into()
    }

    fn pane_headers(&self) -> Element<'_, Message> {
        let shown = self.shown_paths();
        let parent = if self.ready() {
            meld_files::find_shared_parent_path(&shown.iter().map(Some).collect::<Vec<_>>())
        } else {
            None
        };
        let mut headers = row![].width(Length::Fill);
        for (pane, root) in shown.iter().enumerate() {
            if pane > 0 {
                // The link map's part of the header bar
                headers = headers.push(
                    container(Space::new())
                        .width(linkmap::WIDTH)
                        .height(Length::Fill)
                        .style(ui::header_bar),
                );
            }
            let label = if !self.labels[pane].is_empty() {
                self.labels[pane].clone()
            } else if root.as_os_str().is_empty() {
                match pane {
                    0 => tr!("Folder 1"),
                    1 => tr!("Folder 2"),
                    _ => tr!("Folder 3"),
                }
                .to_string()
            } else {
                parent
                    .as_ref()
                    .and_then(|p| meld_files::format_parent_relative_path(p, root).ok())
                    .unwrap_or_else(|| meld_files::format_home_relative_path(root))
            };
            let full = if root.as_os_str().is_empty() {
                tr!("No folder selected").to_string()
            } else {
                root.display().to_string()
            };
            let focused = pane == self.sel.pane;
            let open = matches!(self.popup, Some(Popup::Path { pane: p, .. }) if p == pane);
            let label_button = button(
                row![
                    container(
                        text(label)
                            .size(13)
                            .wrapping(text::Wrapping::None)
                            .font(if focused { ui::bold() } else { Font::DEFAULT })
                    )
                    .width(Length::Fill)
                    .clip(true),
                    text(if open { "▴" } else { "▾" })
                        .size(12)
                        .style(ui::dim_text),
                ]
                .spacing(4)
                .align_y(iced::Center),
            )
            .padding([3, 6])
            .width(Length::Fill)
            .style(ui::tab_button(open))
            .on_press_maybe((!root.as_os_str().is_empty()).then_some(Message::PathLabel(pane)));
            // The drop-down shows the full path; the tooltip would cover it.
            let label: Element<'_, Message> = if open {
                label_button.into()
            } else {
                tooltip(
                    label_button,
                    container(text(full).size(13))
                        .padding([4, 8])
                        .style(ui::tooltip_box),
                    tooltip::Position::Bottom,
                )
                .into()
            };
            headers = headers.push(
                container(
                    row![
                        ui::tool_button(
                            icon::FOLDER,
                            tr!("Select folder to open in this pane"),
                            Some(Message::Browse(pane))
                        ),
                        label,
                    ]
                    .spacing(4)
                    .align_y(iced::Center),
                )
                .padding([2, 4])
                .width(Length::FillPortion(1))
                .style(ui::header_bar),
            );
        }
        headers.height(Length::Shrink).into()
    }

    /// The configured columns that fit next to a usable name column.
    fn fitting_columns(&self, width: f32) -> Vec<Column> {
        let pane_width = self.pane_width(width);
        let mut available = pane_width - 16.0 - 160.0;
        let mut out = Vec::new();
        for &column in &self.columns {
            let needed = column.width() + 6.0;
            if needed > available {
                break;
            }
            available -= needed;
            out.push(column);
        }
        out
    }

    /// The width of one pane when the panes and link maps share `width`.
    fn pane_width(&self, width: f32) -> f32 {
        let n = self.panes() as f32;
        ((width - (n - 1.0) * linkmap::WIDTH) / n).max(0.0)
    }

    fn column_headers(&self, columns: &[Column]) -> Element<'_, Message> {
        let header_text = |label: &'static str| {
            text(label)
                .size(12)
                .font(ui::bold())
                .wrapping(text::Wrapping::None)
        };
        let name = tr!("Name");
        let mut panes = row![].width(Length::Fill);
        for pane in 0..self.panes() {
            if pane > 0 {
                panes = panes.push(Space::new().width(linkmap::WIDTH));
            }
            let mut r = row![container(header_text(name)).width(Length::Fill).clip(true)]
                .spacing(6)
                .padding([3, 8]);
            for column in columns {
                r = r.push(
                    container(header_text(column.title()))
                        .width(column.width())
                        .clip(true),
                );
            }
            panes = panes.push(container(r).width(Length::FillPortion(1)));
        }
        container(panes.height(Length::Shrink))
            .width(Length::Fill)
            .into()
    }

    fn rows_view<'a>(
        &'a self,
        shared: &'a Shared,
        colors: &StatusColors,
        link_colors: linkmap::Colors,
        columns: Vec<Column>,
        width: f32,
    ) -> Element<'a, Message> {
        let pane_width = self.pane_width(width);
        let name_width = pane_width - 12.0 - columns.iter().map(|c| c.width() + 6.0).sum::<f32>();
        let total = self.visible.len();
        let first = ((self.scroll_y / self.row_height).floor() as usize)
            .saturating_sub(OVERSCAN)
            .min(total);
        let count = (self.view_height / self.row_height).ceil() as usize + 2 * OVERSCAN;
        let last = (first + count).min(total);

        // The link maps' bands, including a row beyond each end of the
        // rendered rows so that bands continue past them.
        let lo = first.saturating_sub(1);
        let hi = (last + 1).min(total);
        let bands: Vec<Vec<(Option<linkmap::Link>, bool, bool)>> = (1..self.panes())
            .map(|right| {
                let links: Vec<_> = self.visible[lo..hi]
                    .iter()
                    .map(|v| linkmap::link(&self.tree.node(v.id).kind, right - 1, right))
                    .collect();
                linkmap::bands(&links)
            })
            .collect();

        let mut list =
            column![Space::new().height(first as f32 * self.row_height)].width(Length::Fill);
        for (index, visible) in self.visible[first..last].iter().enumerate() {
            let mut cells = row![].width(Length::Fill).height(self.row_height);
            for pane in 0..self.panes() {
                if pane > 0 {
                    let (link, top, bottom) = bands[pane - 1][first + index - lo];
                    cells = cells.push(
                        iced::widget::canvas(linkmap::Cell {
                            link,
                            top,
                            bottom,
                            colors: link_colors,
                            on_scroll: (Message::Change(false), Message::Change(true)),
                        })
                        .width(linkmap::WIDTH)
                        .height(Length::Fill),
                    );
                }
                cells = cells.push(self.cell(shared, colors, &columns, name_width, pane, *visible));
            }
            list = list.push(cells);
        }
        list = list.push(Space::new().height((total - last) as f32 * self.row_height));

        let scroller = scroll::restore_on_mount(
            scrollable(list)
                .on_scroll(Message::Scrolled)
                .width(Length::Fill)
                .height(Length::Fill),
            self.scroll_id.clone(),
            self.scroll_y,
        );

        let searching = self.search.is_some();
        let dialog_open = self.dialog.is_some();
        keys::KeyListener::new(
            search::overlay(scroller, self.search.as_ref(), Message::SearchInput),
            move |key, modifiers| {
                tree_key_with_bindings(&shared.shortcuts, key, modifiers, searching, dialog_open)
            },
        )
        .intercept(move |key, modifiers| {
            if searching {
                search::entry_key_with_bindings(
                    &shared.shortcuts,
                    crate::command::Context::Folder,
                    key,
                    modifiers,
                )
                .map(Message::SearchKey)
            } else {
                None
            }
        })
        .on_modifiers(Message::Modifiers)
        .into()
    }

    fn cell<'a>(
        &'a self,
        _shared: &'a Shared,
        colors: &StatusColors,
        columns: &[Column],
        name_width: f32,
        pane: usize,
        visible: Visible,
    ) -> Element<'a, Message> {
        let id = visible.id;
        let node = self.tree.node(id);
        let size = self.text_size;
        let selected = self.sel.is_selected(pane, id);
        let cursor_elsewhere =
            self.sel.partner.is_none() && pane != self.sel.pane && self.sel.cursor == Some(id);

        let expander: Element<'a, Message> = if self.tree.has_children(id) {
            mouse_area(
                container(text(if node.expanded { "▾" } else { "▸" }).size(size))
                    .width(INDENT)
                    .center_x(INDENT),
            )
            .on_press(Message::ToggleExpand(id))
            .interaction(iced::mouse::Interaction::Pointer)
            .into()
        } else {
            Space::new().width(INDENT).into()
        };

        let mut line = row![Space::new().width(visible.depth as f32 * INDENT), expander]
            .spacing(2)
            .align_y(iced::Center)
            .height(Length::Fill);

        let state = self.tree.pane_state(id, pane);
        let style = state.map(|s| state_style(s, colors));
        let (name, glyph): (String, Option<&'static str>) = match &node.kind {
            Kind::Entry(row) => {
                let pane_status = &row.status.panes[pane];
                let mut name = row.names[pane].clone();
                // The root of an archive pane shows the archive
                if Some(id) == self.tree.root()
                    && let Some(Some(a)) = self.archives.get(pane)
                {
                    name = a.archive.display().to_string();
                }
                if let Some(target) = &pane_status.symlink_target {
                    name = format!("{name} ⟶ {}", target.display());
                }
                if node.scanning {
                    name = tr!("{} (scanning…)", name);
                }
                let glyph = if row.is_dir || pane_status.is_dir {
                    Some(FOLDER_GLYPH)
                } else if pane_status.exists {
                    Some(FILE_GLYPH)
                } else {
                    None
                };
                (name, glyph)
            }
            Kind::Empty => (tr!("empty folder").to_string(), None),
            Kind::Error { pane: p, message } if *p == pane => (message.clone(), Some(ERROR_GLYPH)),
            Kind::Error { .. } => (String::new(), None),
        };
        let (fg, italic, bold, strike) = style.unwrap_or_default();
        let fg = if node.scanning { None } else { fg };
        let italic = italic || node.scanning;
        let icon_color = match (&node.kind, state) {
            (
                Kind::Entry(_),
                Some(State::New | State::Modified | State::Conflict | State::NonExist),
            ) => fg,
            (Kind::Error { .. }, _) => fg,
            _ => None,
        };
        line = line.push(
            container(match glyph {
                Some(g) => Element::from(text(g).size(size + 1.0).color_maybe(icon_color)),
                None => Space::new().into(),
            })
            .width(size + 6.0)
            .center_x(size + 6.0),
        );
        let font = Font {
            weight: if bold {
                iced::font::Weight::Bold
            } else {
                iced::font::Weight::Normal
            },
            style: if italic {
                iced::font::Style::Italic
            } else {
                iced::font::Style::Normal
            },
            ..Font::DEFAULT
        };
        let name_widget: Element<'a, Message> = if strike {
            // Strikethrough lines aren't clipped with the text, so keep
            // struck-through names within their column.
            let available =
                name_width - (visible.depth as f32 + 1.0) * INDENT - size - 6.0 - 3.0 * 6.0;
            let max_chars = (available / (size * 0.62)).floor().max(1.0) as usize;
            let name = if name.chars().count() > max_chars {
                let mut short: String = name.chars().take(max_chars.saturating_sub(1)).collect();
                short.push('…');
                short
            } else {
                name
            };
            iced::widget::rich_text([iced::widget::span::<(), Font>(name)
                .color_maybe(fg)
                .strikethrough(true)
                .font(font)])
            .size(size)
            .wrapping(text::Wrapping::None)
            .into()
        } else {
            text(name)
                .size(size)
                .font(font)
                .color_maybe(fg)
                .wrapping(text::Wrapping::None)
                .into()
        };
        line = line.push(container(name_widget).width(Length::Fill).clip(true));

        if let Kind::Entry(row) = &node.kind {
            let pane_status = &row.status.panes[pane];
            for column in columns {
                let value = if pane_status.exists && !node.scanning {
                    column.value(pane_status)
                } else {
                    String::new()
                };
                line = line.push(
                    container(text(value).size(size - 1.0).wrapping(text::Wrapping::None))
                        .width(column.width())
                        .clip(true),
                );
            }
        } else {
            for column in columns {
                line = line.push(Space::new().width(column.width()));
            }
        }

        let body = container(line.spacing(6))
            .padding([0, 6])
            .width(Length::Fill)
            .height(Length::Fill)
            .style(move |theme: &Theme| {
                let palette = theme.extended_palette();
                let background = if selected {
                    Some(Background::Color(
                        palette.primary.base.color.scale_alpha(0.35),
                    ))
                } else if cursor_elsewhere {
                    Some(Background::Color(
                        palette.background.strong.color.scale_alpha(0.35),
                    ))
                } else {
                    None
                };
                container::Style {
                    background,
                    border: Border::default(),
                    ..container::Style::default()
                }
            });
        mouse_area(body)
            .on_press(Message::RowPressed(pane, id))
            .on_right_press(Message::RowRightPressed(pane, id))
            .into()
    }
}

/// Routes unconsumed tree keys, leaving deletion to focused inputs and dialogs.
fn tree_key_with_bindings(
    bindings: &crate::command::Bindings,
    key: &Key,
    modifiers: Modifiers,
    searching: bool,
    dialog_open: bool,
) -> Option<Message> {
    on_key(key, modifiers)
        .filter(|message| {
            !matches!(message, Message::Delete)
                || !searching && !dialog_open && bindings.mac_folder_delete(key, modifiers)
        })
        .or_else(|| {
            if searching {
                None
            } else {
                search::start_key(key, modifiers).map(Message::SearchStart)
            }
        })
}

/// Keys handled by the trees themselves, when no other widget took them.
fn on_key(key: &Key, modifiers: Modifiers) -> Option<Message> {
    if ui::unsupported_tree_modifiers(modifiers) {
        return None;
    }
    if cfg!(target_os = "macos") && modifiers.command() {
        match key {
            Key::Named(Named::Backspace) if modifiers == Modifiers::COMMAND => {
                return Some(Message::Delete);
            }
            Key::Character(c) if modifiers == Modifiers::COMMAND && c.eq_ignore_ascii_case("a") => {
            }
            _ => return None,
        }
    }
    let shift = modifiers.shift();
    let ctrl = modifiers.command();
    let nav = match key {
        Key::Named(Named::ArrowUp) if !ctrl => Nav::Up,
        Key::Named(Named::ArrowDown) if !ctrl => Nav::Down,
        Key::Named(Named::PageUp) if !ctrl => Nav::PageUp,
        Key::Named(Named::PageDown) if !ctrl => Nav::PageDown,
        Key::Named(Named::Home) => Nav::Home,
        Key::Named(Named::End) => Nav::End,
        Key::Named(Named::ArrowLeft) if !ctrl && !shift => Nav::PaneLeft,
        Key::Named(Named::ArrowRight) if !ctrl && !shift => Nav::PaneRight,
        Key::Named(Named::ArrowLeft) if shift => Nav::Collapse,
        Key::Named(Named::ArrowRight) if shift => Nav::Expand,
        Key::Named(Named::Backspace) if !cfg!(target_os = "macos") || !ctrl => Nav::Parent,
        Key::Character(c) if !ctrl => match c.as_str() {
            "+" | "=" => Nav::Expand,
            "-" => Nav::Collapse,
            "*" => Nav::ExpandAll,
            _ => return None,
        },
        Key::Character(c) if ctrl && c.as_str().eq_ignore_ascii_case("a") => Nav::SelectAll,
        _ => return None,
    };
    let extend = shift
        && matches!(
            nav,
            Nav::Up | Nav::Down | Nav::PageUp | Nav::PageDown | Nav::Home | Nav::End
        );
    Some(Message::Nav(nav, extend))
}

/// Text attributes for a state (`text_attributes` in `tree.py`):
/// foreground, italic, bold, strikethrough.
fn state_style(state: State, colors: &StatusColors) -> (Option<Color>, bool, bool, bool) {
    let c = |rgba| Some(crate::shared::color(rgba));
    match state {
        State::Ignored | State::None => (c(colors.unknown), false, false, false),
        State::Normal => (None, false, false, false),
        State::NoChange => (None, true, false, false),
        State::Error => (c(colors.error), false, true, false),
        State::Empty => (c(colors.unknown), true, false, false),
        State::New => (c(colors.new), false, true, false),
        State::Modified => (c(colors.modified), false, true, false),
        State::Renamed => (c(colors.modified), false, false, false),
        State::Conflict => (c(colors.conflict), false, true, false),
        State::Removed | State::Missing => (c(colors.removed), false, true, true),
        State::NonExist => (c(colors.unknown), false, false, true),
        State::Spinner => (None, true, false, false),
    }
}

fn absolute(path: &Path) -> PathBuf {
    if path.as_os_str().is_empty() || path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

/// A toolbar button like [`ui::tool_button`], whose tooltip is the
/// translated `tip` followed by its shortcut.

/// Runs a file operation (on a background thread).
fn execute(op: Op, other_paths: &[PathBuf]) -> OpResult {
    match op {
        Op::Copy {
            node,
            ref src,
            ref dst,
            replace,
        } => match meld_files::copy_entry(src, dst, replace) {
            Ok(outcome) => OpResult::Copied { node, outcome },
            Err(FileOpError::FolderExists { .. }) => OpResult::FolderExists(op),
            Err(err) => OpResult::Failed {
                title: tr!("Error copying file").into(),
                message: err.to_string(),
                stop: false,
            },
        },
        Op::Delete {
            node,
            ref path,
            permanently,
        } => {
            let result = if permanently {
                meld_files::delete_permanently(path).map_err(|e| e.to_string())
            } else {
                match meld_files::trash_or_confirm(path) {
                    Ok(_) => Ok(()),
                    Err(TrashError::NeedsConfirmation { .. }) => {
                        return OpResult::NeedsConfirmation(op);
                    }
                    Err(err) => Err(err.to_string()),
                }
            };
            match result {
                Ok(()) => OpResult::Deleted {
                    node,
                    still_present: other_paths.iter().any(|p| p.exists()),
                },
                Err(message) => OpResult::Failed {
                    title: tr!("Error deleting {}", path.display()),
                    message,
                    stop: true,
                },
            }
        }
    }
}

#[cfg(test)]
impl DirDiff {
    pub(crate) fn populated_for_scroll_test(roots: Vec<PathBuf>, shared: &mut Shared) -> Self {
        let (mut folder, _) = Self::new(roots, Vec::new(), false, shared);
        let items = folder
            .comparison_for_scan(None)
            .walk(&folder.roots)
            .collect();
        let job = folder.jobs[0].id;
        let mut events = Vec::new();
        let _ = folder.handle_scan(
            job,
            ScanEvent::Items(Arc::new(items), String::new()),
            &mut events,
        );
        let _ = folder.handle_scan(job, ScanEvent::Done { cancelled: false }, &mut events);
        folder
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_bindings() {
        let none = Modifiers::empty();
        assert!(matches!(
            on_key(&Key::Named(Named::ArrowDown), none),
            Some(Message::Nav(Nav::Down, false))
        ));
        assert!(matches!(
            on_key(&Key::Named(Named::ArrowDown), Modifiers::SHIFT),
            Some(Message::Nav(Nav::Down, true))
        ));
        assert!(on_key(&Key::Named(Named::ArrowDown), Modifiers::ALT).is_none());
        assert!(on_key(&Key::Named(Named::Enter), none).is_none());
        assert!(matches!(
            on_key(&Key::Character("a".into()), Modifiers::COMMAND),
            Some(Message::Nav(Nav::SelectAll, false))
        ));
    }

    #[test]
    fn mac_shortcut_regression_folder_keys_are_contextual_and_exact() {
        let backspace = Key::Named(Named::Backspace);
        assert!(matches!(
            on_key(&backspace, Modifiers::empty()),
            Some(Message::Nav(Nav::Parent, false))
        ));
        assert!(matches!(
            on_key(&Key::Character("a".into()), Modifiers::COMMAND),
            Some(Message::Nav(Nav::SelectAll, false))
        ));
        if cfg!(target_os = "macos") {
            for key in [Named::ArrowDown, Named::Home, Named::End] {
                assert!(on_key(&Key::Named(key), Modifiers::COMMAND).is_none());
            }
            assert!(
                on_key(
                    &Key::Named(Named::ArrowLeft),
                    Modifiers::COMMAND | Modifiers::SHIFT
                )
                .is_none()
            );
            assert!(matches!(
                on_key(&backspace, Modifiers::COMMAND),
                Some(Message::Delete)
            ));
            for extra in [Modifiers::SHIFT, Modifiers::ALT, Modifiers::CTRL] {
                assert!(!matches!(
                    on_key(&backspace, Modifiers::COMMAND | extra),
                    Some(Message::Delete)
                ));
            }
        } else {
            assert!(!matches!(
                on_key(&backspace, Modifiers::COMMAND),
                Some(Message::Delete)
            ));
            assert!(on_key(&Key::Character("a".into()), Modifiers::LOGO).is_none());
        }
        assert!(
            on_key(
                &Key::Character("a".into()),
                Modifiers::COMMAND | Modifiers::ALT
            )
            .is_none()
        );
    }

    fn folder_fixture(roots: Vec<PathBuf>) -> (DirDiff, NodeId, NodeId) {
        use meld_files::dirdiff::{DirScan, ScanOutcome};

        let mut tree = Tree::new();
        let root = tree.set_root(provisional_row(&roots));
        let child_paths: Vec<_> = roots.iter().map(|path| path.join("file")).collect();
        tree.apply_scan(
            root,
            DirScan {
                roots: Vec::new(),
                children: vec![provisional_row(&child_paths)],
                errors: Vec::new(),
                invalid_filenames: Vec::new(),
                shadowed: Vec::new(),
                whitespace: Vec::new(),
                outcome: ScanOutcome::Entries,
                differences: false,
            },
        );
        let child = tree.resolve(root, &[0]).unwrap();
        let visible = tree.flatten();
        let visible_ids = visible.iter().map(|row| row.id).collect();
        let mut sel = Selection::default();
        sel.set(child);
        let tab = DirDiff {
            roots,
            labels: vec![String::new(), String::new()],
            auto_compare: false,
            ignore_case: false,
            normalize_encoding: false,
            apply_text_filters: false,
            name_filters: Vec::new(),
            text_filters: Vec::new(),
            name_filter_settings: Vec::new(),
            text_filter_settings: Vec::new(),
            columns: Vec::new(),
            comparison: FolderComparison::new(FolderOptions::default(), Vec::new(), Vec::new()),
            tree,
            visible,
            visible_ids,
            sel,
            model_gen: 0,
            jobs: Vec::new(),
            next_job: 1,
            progress: String::new(),
            issues: ScanIssues::default(),
            banners: Banners::default(),
            dialog: None,
            popup: None,
            ops: VecDeque::new(),
            op_running: true,
            modifiers: Modifiers::empty(),
            scroll_id: iced::widget::Id::unique(),
            scroll_y: 0.0,
            view_height: 100.0,
            row_height: 24.0,
            text_size: 13.0,
            last_click: None,
            restore: None,
            last_folder: None,
            search: None,
            context_pending: false,
            archives: vec![None, None],
            next_archive: 1,
            exclusions: Vec::new(),
            exclusion_panes_reversed: false,
            root_scan_capture: None,
        };
        (tab, root, child)
    }

    fn compare_action(items: Vec<menu::Item<Message>>) -> Option<Message> {
        items.into_iter().find_map(|item| match item {
            menu::Item::Action { label, message, .. } if label == tr!("Compare Selected") => {
                message
            }
            _ => None,
        })
    }

    #[test]
    fn compare_selected_opens_an_ordered_folder_pair_from_either_pane() {
        let dir = tempfile::tempdir().unwrap();
        let roots = vec![dir.path().join("left"), dir.path().join("right")];
        let paths: Vec<_> = roots.iter().map(|root| root.join("file")).collect();
        for path in &paths {
            std::fs::create_dir_all(path).unwrap();
        }
        let (mut tab, root, child) = folder_fixture(roots);
        let mut shared = Shared::for_test();
        let original = tab.tooltip();
        assert!(compare_action(tab.menu_items(&shared)).is_some());
        for pane in [0, 1] {
            tab.sel.set(root);
            let mut events = Vec::new();
            let _ = tab.update(
                Message::RowRightPressed(pane, child),
                &mut shared,
                &mut events,
            );
            let point = Point::ORIGIN;
            let _ = tab.update(Message::ContextMenu(point), &mut shared, &mut events);
            assert_eq!(tab.popup, Some(Popup::Context(point)));
            let action = compare_action(tab.action_items(false, &shared.shortcuts))
                .expect("a paired subfolder row offers Compare Selected");
            let _ = tab.update(action, &mut shared, &mut events);
            assert!(
                matches!(events.as_slice(), [Event::Open(Comparison::Folders {
                paths: opened, labels, auto_compare: false,
            })] if opened == &paths && labels.is_empty())
            );
            assert_eq!(tab.tooltip(), original);
            assert_eq!(tab.selected(), [child]);
            assert_eq!(tab.popup, None);
        }
    }

    #[test]
    fn compare_selected_and_enter_open_three_subfolders_in_pane_order() {
        let dir = tempfile::tempdir().unwrap();
        let roots = ["left", "middle", "right"].map(|name| dir.path().join(name));
        let paths = roots.each_ref().map(|root| root.join("subfolder"));
        for path in &paths {
            std::fs::create_dir_all(path).unwrap();
        }
        let mut shared = Shared::for_test();
        let (mut tab, _) = DirDiff::new(roots.into(), Vec::new(), false, &mut shared);
        finish_scan(&mut tab);
        let child = row_of(&tab, &["subfolder"]);
        let mut events = Vec::new();
        let _ = tab.update(Message::RowPressed(2, child), &mut shared, &mut events);
        let action = compare_action(tab.menu_items(&shared)).expect("three matching subfolders");
        let _ = tab.update(action, &mut shared, &mut events);
        assert_eq!(events.len(), 1);
        let _ = tab.command(Command::Activate, &mut shared, &mut events);
        assert_eq!(events.len(), 2);
        for event in events {
            assert!(
                matches!(event, Event::Open(Comparison::Folders { paths: opened, .. })
                if opened == paths)
            );
        }
    }

    #[test]
    fn compare_selected_opens_a_file_and_subfolder_selected_in_one_pane() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tab, mut shared) = marked_tab(dir.path());
        let mut events = Vec::new();
        for message in [
            Message::RowPressed(0, row_of(&tab, &["keep"])),
            Message::Modifiers(Modifiers::COMMAND),
            Message::RowPressed(0, row_of(&tab, &["skip"])),
            Message::Modifiers(Modifiers::empty()),
        ] {
            let _ = tab.update(message, &mut shared, &mut events);
        }
        assert!(events.is_empty());
        let action = compare_action(tab.menu_items(&shared)).unwrap();
        let _ = tab.update(action, &mut shared, &mut events);
        let files: Vec<_> = tab
            .roots
            .iter()
            .map(|root| Some(root.join("keep")))
            .collect();
        let folders: Vec<_> = tab.roots.iter().map(|root| root.join("skip")).collect();
        assert_eq!(events.len(), 2);
        assert!(events.iter().any(|event| {
            matches!(event, Event::Open(Comparison::Files { paths, .. }) if paths == &files)
        }));
        assert!(events.iter().any(|event| {
            matches!(event, Event::Open(Comparison::Folders { paths, .. }) if paths == &folders)
        }));
    }

    #[test]
    fn compare_selected_requires_paired_subfolders_and_skips_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let roots = vec![dir.path().join("left"), dir.path().join("right")];
        for root in &roots {
            std::fs::create_dir_all(root.join("file")).unwrap();
        }
        let mut shared = Shared::for_test();
        let (tab, _, _) = folder_fixture(roots[..1].to_vec());
        assert!(compare_action(tab.action_items(false, &shared.shortcuts)).is_none());
        let (mut tab, root, child) = folder_fixture(roots.clone());
        let action = compare_action(tab.action_items(false, &shared.shortcuts))
            .expect("a paired subfolder row offers Compare Selected");
        let mut events = Vec::new();
        tab.sel.set(root);
        assert!(compare_action(tab.action_items(false, &shared.shortcuts)).is_none());
        let _ = tab.update(action.clone(), &mut shared, &mut events);
        assert!(events.is_empty());
        tab.sel.select_all(&tab.visible_ids);
        assert!(compare_action(tab.action_items(false, &shared.shortcuts)).is_some());
        let _ = tab.update(action.clone(), &mut shared, &mut events);
        let folders: Vec<_> = roots.iter().map(|root| root.join("file")).collect();
        assert!(
            matches!(events.as_slice(), [Event::Open(Comparison::Folders { paths, .. })]
            if paths == &folders)
        );
        events.clear();
        tab.sel.set(child);

        // The row still shows two directories when one disappears from disk.
        let right = roots[1].join("file");
        std::fs::rename(&right, roots[1].join("renamed")).unwrap();
        let _ = tab.update(action.clone(), &mut shared, &mut events);
        let paths = &tab.tree.row(child).unwrap().paths;
        tab.tree.set_status(child, tab.comparison.row_status(paths));
        assert!(compare_action(tab.action_items(false, &shared.shortcuts)).is_none());
        let _ = tab.update(action.clone(), &mut shared, &mut events);

        // A file in the right pane must not become a folder comparison.
        std::fs::write(right, "contents").unwrap();
        let paths = &tab.tree.row(child).unwrap().paths;
        tab.tree.set_status(child, tab.comparison.row_status(paths));
        assert!(compare_action(tab.action_items(false, &shared.shortcuts)).is_none());
        let _ = tab.update(action, &mut shared, &mut events);
        assert!(events.is_empty());
        assert_eq!(tab.selected(), [child]);
    }

    #[test]
    fn compare_selected_preserves_context_file_comparison() {
        let dir = tempfile::tempdir().unwrap();
        let roots = vec![dir.path().join("left"), dir.path().join("right")];
        let paths: Vec<_> = roots.iter().map(|root| Some(root.join("file"))).collect();
        for (root, path) in roots.iter().zip(paths.iter().flatten()) {
            std::fs::create_dir(root).unwrap();
            std::fs::write(path, "contents").unwrap();
        }
        let (mut tab, _, child) = folder_fixture(roots);
        let row = tab.tree.row(child).unwrap();
        tab.tree
            .set_status(child, tab.comparison.row_status(&row.paths));
        let mut shared = Shared::for_test();
        let items = tab.action_items(false, &shared.shortcuts);
        let action = compare_action(items);
        let mut events = Vec::new();
        let _ = tab.update(action.unwrap(), &mut shared, &mut events);
        assert!(
            matches!(events.as_slice(), [Event::Open(Comparison::Files { paths: opened, .. })]
            if opened == &paths)
        );
    }

    #[test]
    fn enter_and_search_compare_folders_without_toggling_expansion() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tab, mut shared) = marked_tab(dir.path());
        let folder = row_of(&tab, &["skip"]);
        let paths: Vec<_> = tab.roots.iter().map(|root| root.join("skip")).collect();
        let mut events = Vec::new();
        let _ = tab.update(Message::RowPressed(0, folder), &mut shared, &mut events);
        let expanded = tab.tree.node(folder).expanded;
        let _ = tab.update(Message::RowPressed(0, folder), &mut shared, &mut events);
        assert_ne!(tab.tree.node(folder).expanded, expanded);
        let _ = tab.update(Message::ToggleExpand(folder), &mut shared, &mut events);
        assert_eq!(tab.tree.node(folder).expanded, expanded);
        assert!(events.is_empty());
        let _ = tab.command(Command::Activate, &mut shared, &mut events);
        assert_eq!(events.len(), 1);
        assert_eq!(tab.tree.node(folder).expanded, expanded);
        let _ = tab.update(
            Message::SearchStart("skip".into()),
            &mut shared,
            &mut events,
        );
        let _ = tab.update(
            Message::SearchKey(EntryKey::Activate),
            &mut shared,
            &mut events,
        );
        assert_eq!(events.len(), 2);
        for event in events {
            assert!(
                matches!(event, Event::Open(Comparison::Folders { paths: opened, .. })
                if opened == paths)
            );
        }
        assert_eq!(tab.tree.node(folder).expanded, expanded);
    }

    #[test]
    fn command_click_compares_only_the_two_files_in_pane_order() {
        let dir = tempfile::tempdir().unwrap();
        let roots = vec![dir.path().join("left"), dir.path().join("right")];
        let files = [roots[0].join("old"), roots[1].join("new")];
        for (root, path) in roots.iter().zip(&files) {
            std::fs::create_dir(root).unwrap();
            std::fs::write(path, "contents").unwrap();
        }
        let mut shared = Shared::for_test();
        let (mut tab, _) = DirDiff::new(roots, Vec::new(), false, &mut shared);
        finish_scan(&mut tab);
        let ids = [row_of(&tab, &["old"]), row_of(&tab, &["new"])];
        for first in [0, 1] {
            let second = 1 - first;
            let mut events = Vec::new();
            for message in [
                Message::RowPressed(first, ids[first]),
                Message::Modifiers(Modifiers::COMMAND),
                Message::RowPressed(second, ids[second]),
                Message::Modifiers(Modifiers::empty()),
            ] {
                let _ = tab.update(message, &mut shared, &mut events);
            }
            assert!(events.is_empty());
            assert_eq!(
                tab.selected(),
                [ids[second]],
                "only the focused file is actionable"
            );
            let _ = tab.command(Command::Activate, &mut shared, &mut events);
            assert_eq!(events.len(), 1);
            let _ = tab.update(
                Message::RowRightPressed(first, ids[first]),
                &mut shared,
                &mut events,
            );
            let action = compare_action(tab.action_items(false, &shared.shortcuts)).unwrap();
            let _ = tab.update(action, &mut shared, &mut events);
            assert_eq!(events.len(), 2);
            for event in events {
                assert!(matches!(event, Event::Open(Comparison::Files { paths, .. })
                    if paths == files.clone().map(Some)));
            }
        }
        std::fs::rename(&files[0], dir.path().join("moved")).unwrap();
        let mut events = Vec::new();
        let _ = tab.command(Command::Activate, &mut shared, &mut events);
        assert!(events.is_empty(), "never open just the surviving file");
    }

    #[test]
    fn command_click_compares_differently_named_folders_in_pane_order() {
        let dir = tempfile::tempdir().unwrap();
        let roots = vec![dir.path().join("left"), dir.path().join("right")];
        let folders = [roots[0].join("extensions"), roots[1].join("gentle-ai")];
        for path in &folders {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(roots[1].join("file"), "contents").unwrap();
        let mut shared = Shared::for_test();
        let (mut tab, _) = DirDiff::new(roots, Vec::new(), false, &mut shared);
        finish_scan(&mut tab);
        let left = row_of(&tab, &["extensions"]);
        let right = row_of(&tab, &["gentle-ai"]);
        let file = row_of(&tab, &["file"]);
        let mut events = Vec::new();
        for (pane, first, second) in [(0, left, file), (0, left, right), (1, right, left)] {
            for message in [
                Message::RowPressed(pane, first),
                Message::Modifiers(Modifiers::COMMAND),
                Message::RowPressed(1 - pane, second),
                Message::Modifiers(Modifiers::empty()),
                Message::RowRightPressed(1 - pane, second),
            ] {
                let _ = tab.update(message, &mut shared, &mut events);
            }
            assert!(events.is_empty());
            let action = compare_action(tab.action_items(false, &shared.shortcuts));
            let _ = tab.command(Command::Activate, &mut shared, &mut events);
            if second == file {
                assert!(action.is_none());
                assert!(events.is_empty());
                continue;
            }
            assert_eq!((action.is_some(), events.len()), (true, 1));
            let _ = tab.update(action.unwrap(), &mut shared, &mut events);
            assert_eq!(events.len(), 2);
            for event in events.drain(..) {
                assert!(
                    matches!(event, Event::Open(Comparison::Folders { paths, .. })
                    if paths == folders)
                );
            }
        }
        std::fs::rename(&folders[0], dir.path().join("moved")).unwrap();
        let _ = tab.command(Command::Activate, &mut shared, &mut events);
        assert!(events.is_empty(), "the folder vanished after the scan");

        std::fs::rename(dir.path().join("moved"), &folders[0]).unwrap();
        let _ = tab.open_archive(1);
        assert!(compare_action(tab.menu_items(&shared)).is_none());
        let _ = tab.command(Command::Activate, &mut shared, &mut events);
        assert!(events.is_empty(), "archive subfolders belong to this tab");
    }

    #[test]
    fn compare_selected_replaces_the_subfolder_and_mark_actions() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tab, shared) = marked_tab(dir.path());
        tab.sel.set(row_of(&tab, &["skip"]));
        for full in [false, true] {
            let items = tab.action_items(full, &shared.shortcuts);
            assert!(!items.iter().any(|item| matches!(item,
                menu::Item::Action { label, .. } if matches!(label.as_str(),
                    "Compare Subfolders" | "Mark Selected File" | "Compare with Marked File")
            )));
            assert!(compare_action(items).is_some());
        }
    }

    fn shortcuts_with_remapped_stop() -> Bindings {
        use crate::command::{Alternative, Chord};

        Bindings::default()
            .edited(
                "stop",
                Some(vec![Alternative::Custom(Chord::parse("F7").unwrap())]),
            )
            .unwrap()
    }

    #[test]
    fn shortcut_plain_escape_dismisses_only_filters_when_stop_is_remapped() {
        use crate::command::Context;

        let (mut tab, root, _) = folder_fixture(vec!["left".into(), "right".into()]);
        let default = Bindings::default();
        let remapped = shortcuts_with_remapped_stop();
        let escape = Key::Named(Named::Escape);
        let plain = Modifiers::empty();
        tab.popup = Some(Popup::Filters);
        tab.search = Some(TreeSearch::new("query".into()));
        let canceled = Arc::new(AtomicBool::new(false));
        tab.jobs.push(Job {
            id: 1,
            base: root,
            root: true,
            cancel: canceled.clone(),
            differences: false,
        });

        assert_eq!(
            default.resolve(Context::Folder, &escape, plain),
            Some(Command::Stop)
        );
        tab.dismiss_filters_on_unbound_key(&default, &escape, plain);
        assert_eq!(tab.popup, Some(Popup::Filters));
        assert_eq!(
            remapped.resolve(Context::Folder, &Key::Named(Named::F7), plain),
            Some(Command::Stop)
        );
        for modified in [
            Modifiers::SHIFT,
            Modifiers::ALT,
            Modifiers::CTRL,
            Modifiers::LOGO,
        ] {
            tab.dismiss_filters_on_unbound_key(&remapped, &escape, modified);
            assert_eq!(tab.popup, Some(Popup::Filters));
        }
        assert_eq!(remapped.resolve(Context::Folder, &escape, plain), None);
        tab.dismiss_filters_on_unbound_key(&remapped, &escape, plain);
        assert_eq!(
            tab.popup, None,
            "plain Escape must dismiss Filters after remapping Stop"
        );
        assert!(tab.search.is_some());
        assert!(!canceled.load(Ordering::Relaxed));

        // A second Escape with no Filters must not affect search or a scan.
        tab.dismiss_filters_on_unbound_key(&remapped, &escape, plain);
        assert!(tab.search.is_some());
        assert!(!canceled.load(Ordering::Relaxed));
        let other = Popup::Context(Point::ORIGIN);
        tab.popup = Some(other);
        tab.dismiss_filters_on_unbound_key(&remapped, &escape, plain);
        assert_eq!(tab.popup, Some(other));
    }

    #[test]
    fn shortcut_plain_escape_preserves_folder_confirmation_and_queue() {
        let (mut tab, _, node) = folder_fixture(vec!["left".into(), "right".into()]);
        let delete = |path: &str| Op::Delete {
            node,
            path: path.into(),
            permanently: false,
        };
        tab.dialog = Some(Dialog::DeletePermanently {
            op: delete("left/file"),
            path: "left/file".into(),
        });
        tab.ops.push_back(delete("right/file"));
        tab.popup = Some(Popup::Filters);

        tab.dismiss_filters_on_unbound_key(
            &shortcuts_with_remapped_stop(),
            &Key::Named(Named::Escape),
            Modifiers::empty(),
        );
        assert_eq!(tab.popup, Some(Popup::Filters));
        assert!(matches!(tab.dialog, Some(Dialog::DeletePermanently { .. })));
        assert_eq!(tab.ops.len(), 1);
        assert!(
            matches!(tab.ops.front(), Some(Op::Delete { path, .. }) if path == Path::new("right/file"))
        );
    }

    #[test]
    fn mac_shortcut_regression_folder_activation_compares_selected_files() {
        let dir = tempfile::tempdir().unwrap();
        let roots = vec![dir.path().join("left"), dir.path().join("right")];
        for root in &roots {
            std::fs::create_dir(root).unwrap();
            std::fs::write(root.join("file"), "contents").unwrap();
        }
        let (mut tab, _, child) = folder_fixture(roots.clone());
        if let Kind::Entry(row) = &mut tab.tree.node_mut(child).kind {
            row.is_dir = false;
            for pane in &mut row.status.panes {
                pane.is_dir = false;
            }
        }
        let mut events = Vec::new();
        tab.activate(child, 0, &mut events);
        assert!(
            matches!(events.as_slice(), [Event::Open(Comparison::Files { paths, .. })]
            if paths == &roots.iter().map(|root| Some(root.join("file"))).collect::<Vec<_>>())
        );
    }

    #[test]
    fn mac_shortcut_regression_delete_respects_existing_safeguards() {
        let dir = tempfile::tempdir().unwrap();
        let roots = vec![dir.path().join("left"), dir.path().join("right")];
        for root in &roots {
            std::fs::create_dir(root).unwrap();
            std::fs::write(root.join("file"), "contents").unwrap();
        }
        let (mut tab, root, child) = folder_fixture(roots.clone());
        let bindings = crate::command::Bindings::default();
        let delete_item = tab
            .action_items(false, &bindings)
            .into_iter()
            .find(|item| {
                matches!(
                    item,
                    menu::Item::Action {
                        message: Some(Message::Delete),
                        ..
                    }
                )
            })
            .unwrap();
        assert!(matches!(
            delete_item,
            menu::Item::Action {
                shortcut: Some(keys),
                ..
            } if keys == if cfg!(target_os = "macos") { "Delete, Cmd+Delete" } else { "Delete" }
        ));
        tab.sel.clear();
        let _ = tab.queue_delete();
        assert!(tab.ops.is_empty());
        tab.sel.set(root);
        let _ = tab.queue_delete();
        assert!(tab.ops.is_empty());
        tab.sel.set(child);
        tab.jobs.push(Job {
            id: 1,
            base: root,
            root: true,
            cancel: Arc::new(AtomicBool::new(false)),
            differences: false,
        });
        let _ = tab.queue_delete();
        assert!(tab.ops.is_empty());
        tab.jobs.clear();
        if let Kind::Entry(row) = &mut tab.tree.node_mut(child).kind {
            row.status.panes[0].exists = false;
        }
        let _ = tab.queue_delete();
        assert!(tab.ops.is_empty());
        if let Kind::Entry(row) = &mut tab.tree.node_mut(child).kind {
            row.status.panes[0].exists = true;
        }
        let _ = tab.queue_delete();
        assert!(
            matches!(tab.ops.front(), Some(Op::Delete { node, path, permanently: false, .. }) if *node == child && *path == roots[0].join("file"))
        );
        for root in &roots {
            assert_eq!(
                std::fs::read_to_string(root.join("file")).unwrap(),
                "contents"
            );
        }
    }

    #[test]
    fn mac_shortcut_regression_delete_is_blocked_during_search_or_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let roots = vec![dir.path().join("left"), dir.path().join("right")];
        for root in &roots {
            std::fs::create_dir(root).unwrap();
            std::fs::write(root.join("file"), "contents").unwrap();
        }
        let (mut tab, _, _) = folder_fixture(roots.clone());
        tab.search = Some(TreeSearch::new("query".into()));
        let _ = tab.queue_delete();
        assert!(tab.ops.is_empty(), "search must not queue deletion");
        tab.search = None;
        tab.dialog = Some(Dialog::Error {
            title: "error".into(),
            message: "error".into(),
        });
        let _ = tab.queue_delete();
        assert!(tab.ops.is_empty(), "dialog must not queue deletion");
        for root in &roots {
            assert_eq!(
                std::fs::read_to_string(root.join("file")).unwrap(),
                "contents"
            );
        }
    }

    #[test]
    fn columns_follow_settings() {
        let mut settings = Settings::default();
        assert_eq!(
            Column::from_settings(&settings),
            [Column::Size, Column::Time]
        );
        settings.folder_columns.reverse();
        settings.folder_columns[0].visible = true;
        assert_eq!(
            Column::from_settings(&settings),
            [Column::Permissions, Column::Time, Column::Size]
        );
    }

    #[test]
    fn copy_and_delete_operations() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::create_dir_all(a.join("sub")).unwrap();
        std::fs::create_dir_all(b.join("sub")).unwrap();
        std::fs::write(a.join("f"), "x").unwrap();
        let result = execute(
            Op::Copy {
                node: 1,
                src: a.join("f"),
                dst: b.join("f"),
                replace: false,
            },
            &[],
        );
        assert!(matches!(
            result,
            OpResult::Copied {
                node: 1,
                outcome: CopyOutcome::File
            }
        ));
        assert_eq!(std::fs::read(b.join("f")).unwrap(), b"x");
        let result = execute(
            Op::Copy {
                node: 2,
                src: a.join("sub"),
                dst: b.join("sub"),
                replace: false,
            },
            &[],
        );
        assert!(matches!(
            result,
            OpResult::FolderExists(Op::Copy { node: 2, .. })
        ));
        let result = execute(
            Op::Delete {
                node: 3,
                path: b.join("f"),
                permanently: true,
            },
            &[a.join("f")],
        );
        assert!(matches!(
            result,
            OpResult::Deleted {
                node: 3,
                still_present: true
            }
        ));
        assert!(!b.join("f").exists());
    }

    #[test]
    fn provisional_rows_name_the_folders() {
        let row = provisional_row(&[PathBuf::from("/x/left"), PathBuf::from("/y/right")]);
        assert_eq!(row.names, ["left", "right"]);
        assert!(row.is_dir);
        assert_eq!(row.status.panes.len(), 2);
    }

    fn exclusion_key(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// A tab whose root row holds the rows named by `names`, and one
    /// child row under the folder given by `child` (S1, S5 fixtures).
    fn exclusion_tab(dir: &Path, names: &[&str], child: Option<(&str, &str)>) -> DirDiff {
        use meld_files::dirdiff::{DirScan, ScanOutcome};

        let left = dir.join("left");
        let (mut tab, root, _) = folder_fixture(vec![left.clone(), dir.join("right")]);
        tab.op_running = false;
        let scan = |children: Vec<Row>| DirScan {
            roots: Vec::new(),
            children,
            errors: Vec::new(),
            invalid_filenames: Vec::new(),
            shadowed: Vec::new(),
            whitespace: Vec::new(),
            outcome: ScanOutcome::Entries,
            differences: false,
        };
        let rows = names
            .iter()
            .map(|name| provisional_row(std::slice::from_ref(&left.join(name))))
            .collect();
        tab.tree.apply_scan(root, scan(rows));
        if let Some((folder, name)) = child {
            let index = names.iter().position(|n| n == &folder).unwrap();
            let id = tab.tree.resolve(root, &[index]).unwrap();
            let path = left.join(folder).join(name);
            tab.tree
                .apply_scan(id, scan(vec![provisional_row(std::slice::from_ref(&path))]));
        }
        tab.refresh_visible();
        tab.sel.clear();
        tab
    }

    fn row_of(tab: &DirDiff, names: &[&str]) -> NodeId {
        let key = exclusion_key(names);
        tab.visible_ids
            .iter()
            .copied()
            .find(|&id| tab.tree.key(id) == key)
            .expect("the row is visible")
    }

    /// Walks the live tab state synchronously and injects Items and Done.
    /// Does not drain the launched worker or apply its Base event.
    fn finish_scan(tab: &mut DirDiff) {
        let items = tab.comparison_for_scan(None).walk(&tab.roots).collect();
        let job = tab
            .jobs
            .iter()
            .find(|job| job.root)
            .expect("a root scan is running")
            .id;
        let mut events = Vec::new();
        let _ = tab.handle_scan(
            job,
            ScanEvent::Items(Arc::new(items), String::new()),
            &mut events,
        );
        let _ = tab.handle_scan(job, ScanEvent::Done { cancelled: false }, &mut events);
    }

    /// Two pane folders holding `skip`, `keep` and `noise`.
    fn marked_tab(dir: &Path) -> (DirDiff, Shared) {
        let roots = vec![dir.join("left"), dir.join("right")];
        for root in &roots {
            std::fs::create_dir_all(root.join("skip")).unwrap();
            std::fs::write(root.join("keep"), "x").unwrap();
            std::fs::write(root.join("noise"), "x").unwrap();
        }
        let mut shared = Shared::for_test();
        let (mut tab, _) = DirDiff::new(roots, Vec::new(), false, &mut shared);
        finish_scan(&mut tab);
        (tab, shared)
    }

    /// The label and the message of the exclusion context menu item.
    fn exclude_item(tab: &DirDiff) -> (String, Option<Message>) {
        let shared = Shared::for_test();
        tab.action_items(false, &shared.shortcuts)
            .into_iter()
            .find_map(|item| match item {
                menu::Item::Action { label, message, .. }
                    if label.contains("Exclude from this comparison") =>
                {
                    Some((label, message))
                }
                _ => None,
            })
            .expect("the context menu has the exclusion item")
    }

    #[test]
    fn exclusion_menu_counts_keys_and_excluding_rescans_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut shared = Shared::for_test();
        let mut tab = exclusion_tab(dir.path(), &["skip", "noise.log"], Some(("skip", "deep")));
        let skip = row_of(&tab, &["skip"]);
        tab.tree.set_expanded(skip, true);
        tab.refresh_visible();
        let visible = tab.visible_ids.clone();
        let deep = row_of(&tab, &["skip", "deep"]);
        tab.sel.set(skip);
        let index = visible.iter().position(|&id| id == deep).unwrap();
        tab.sel.click(&visible, index, true, false);

        let (label, message) = exclude_item(&tab);
        assert_eq!(
            label,
            tr!("Exclude from this comparison ({count})", count = 1),
            "a folder and its selected child store one key (S1, S4)"
        );
        assert!(
            matches!(message, Some(Message::Exclude)),
            "the item runs the action with no confirmation (S1)"
        );

        tab.sel.select_all(&visible);
        assert_eq!(
            visible.len(),
            4,
            "the fixture shows the root, the folder, its child and the file"
        );

        let mut events = Vec::new();
        let _ = tab.update(message.unwrap(), &mut shared, &mut events);
        assert_eq!(
            tab.exclusions,
            [exclusion_key(&["skip"]), exclusion_key(&["noise.log"])],
            "the root leaves and the folder absorbs its child (S3, S4)"
        );
        assert_eq!(tab.jobs.len(), 1, "one exclusion batch rescans once (S5)");
    }

    #[test]
    fn the_exclusion_item_is_disabled_without_a_stored_key() {
        let dir = tempfile::tempdir().unwrap();
        let mut tab = exclusion_tab(dir.path(), &["noise.log"], None);
        let root = tab.tree.root().unwrap();
        tab.sel.set(root);
        let (label, message) = exclude_item(&tab);
        assert_eq!(
            label,
            tr!("Exclude from this comparison ({count})", count = 0),
            "only the root stores no key (S3)"
        );
        assert!(message.is_none(), "only the root disables the item (S3)");

        tab.sel.clear();
        let (label, message) = exclude_item(&tab);
        assert_eq!(
            label,
            tr!("Exclude from this comparison ({count})", count = 0)
        );
        assert!(message.is_none(), "nothing selected disables the item (S3)");
    }

    #[test]
    fn exclusion_menu_and_dispatch_ignore_synthetic_rows() {
        use meld_files::dirdiff::{DirScan, ScanError, ScanOutcome};

        let dir = tempfile::tempdir().unwrap();
        let mut tab = exclusion_tab(dir.path(), &["empty", "keep.txt"], None);
        let mut shared = Shared::for_test();
        let folder = row_of(&tab, &["empty"]);
        tab.tree.apply_scan(
            folder,
            DirScan {
                roots: Vec::new(),
                children: Vec::new(),
                errors: vec![ScanError {
                    pane: 0,
                    message: "Cannot read folder".into(),
                }],
                invalid_filenames: Vec::new(),
                shadowed: Vec::new(),
                whitespace: Vec::new(),
                outcome: ScanOutcome::Empty,
                differences: false,
            },
        );
        tab.tree.set_expanded(folder, true);
        tab.refresh_visible();
        let visible = tab.visible_ids.clone();
        let synthetic: Vec<_> = visible
            .iter()
            .copied()
            .filter(|&id| matches!(tab.tree.node(id).kind, Kind::Empty | Kind::Error { .. }))
            .collect();
        assert_eq!(synthetic.len(), 2);

        let mut events = Vec::new();
        let first = tab.next_job;
        let inactive: Vec<_> = synthetic
            .iter()
            .map(|&id| {
                tab.sel.set(id);
                let (label, message) = exclude_item(&tab);
                (label, message.is_none())
            })
            .collect();
        let disabled = tr!("Exclude from this comparison ({count})", count = 0);
        assert_eq!(
            inactive,
            [(disabled.clone(), true), (disabled, true)],
            "synthetic rows must not be offered as exclusions"
        );
        for id in synthetic {
            tab.sel.set(id);
            let task = tab.update(Message::Exclude, &mut shared, &mut events);
            assert_eq!(task.units(), 0);
            assert!(events.is_empty());
            assert!(tab.exclusions.is_empty());
            assert_eq!(tab.next_job, first);
        }

        let real = row_of(&tab, &["keep.txt"]);
        let index = visible.iter().position(|&id| id == real).unwrap();
        tab.sel.click(&visible, index, true, false);
        let (label, message) = exclude_item(&tab);
        assert_eq!(
            label,
            tr!("Exclude from this comparison ({count})", count = 1)
        );
        let _ = tab.update(message.unwrap(), &mut shared, &mut events);
        assert_eq!(tab.exclusions, [exclusion_key(&["keep.txt"])]);
        assert_eq!(tab.next_job, first + 1);
        assert!(events.is_empty());
    }

    #[test]
    fn nested_scan_keeps_exclusions_relative_to_the_comparison_root() {
        let dir = tempfile::tempdir().unwrap();
        let roots = vec![dir.path().join("left"), dir.path().join("right")];
        for (pane, root) in roots.iter().enumerate() {
            std::fs::create_dir_all(root.join("box")).unwrap();
            for path in ["twin", "box/gone", "box/twin", "box/keep"] {
                std::fs::write(root.join(path), pane.to_string()).unwrap();
            }
        }
        let mut shared = Shared::for_test();
        let (mut tab, _) = DirDiff::new(roots.clone(), Vec::new(), false, &mut shared);
        finish_scan(&mut tab);
        let mut events = Vec::new();
        let folder = row_of(&tab, &["box"]);
        if !tab.tree.node(folder).expanded {
            let _ = tab.update(Message::ToggleExpand(folder), &mut shared, &mut events);
        }
        for key in [&["twin"][..], &["box", "gone"][..]] {
            tab.sel.set(row_of(&tab, key));
            let _ = tab.update(Message::Exclude, &mut shared, &mut events);
            finish_scan(&mut tab);
        }
        let visible = |tab: &DirDiff, relative: &str| {
            let path = roots[0].join(relative);
            tab.visible_ids.iter().any(|&id| {
                tab.tree
                    .row(id)
                    .is_some_and(|row| row.paths.contains(&path))
            })
        };
        let children = |tab: &DirDiff| {
            (
                visible(tab, "box/gone"),
                visible(tab, "box/twin"),
                visible(tab, "box/keep"),
            )
        };
        assert_eq!(children(&tab), (false, true, true), "full scan control");
        assert!(!visible(&tab, "twin"));

        let folder = row_of(&tab, &["box"]);
        let paths = tab.tree.row(folder).unwrap().paths.clone();
        let scan = tab.spawn_job(folder, paths, false);
        assert!(!tab.jobs[0].root);
        for message in iced::futures::executor::block_on(scan.collect::<Vec<_>>()) {
            let _ = tab.update(message, &mut shared, &mut events);
        }
        assert!(tab.jobs.is_empty());
        assert!(!visible(&tab, "twin"));
        assert_eq!(
            tab.exclusions,
            [exclusion_key(&["twin"]), exclusion_key(&["box", "gone"])]
        );
        assert_eq!(
            children(&tab),
            (false, true, true),
            "nested scan visibility (excluded child, same-named sibling, control)"
        );
    }

    #[test]
    fn excluding_a_row_uses_normal_cursor_fallback_and_resets_the_pair() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tab, mut shared) = marked_tab(dir.path());
        let mut events = Vec::new();
        let noise = row_of(&tab, &["noise"]);
        let keep = row_of(&tab, &["keep"]);
        for message in [
            Message::RowPressed(1, noise),
            Message::Modifiers(Modifiers::COMMAND),
            Message::RowPressed(0, keep),
        ] {
            let _ = tab.update(message, &mut shared, &mut events);
        }
        assert!(tab.sel.is_selected(1, noise));
        assert!(tab.sel.is_selected(0, keep));

        let _ = tab.update(Message::Exclude, &mut shared, &mut events);
        finish_scan(&mut tab);
        assert_eq!(
            tab.sel.cursor,
            tab.tree.root(),
            "use the normal scan fallback"
        );
        assert!(!tab.sel.is_selected(1, row_of(&tab, &["noise"])));
    }

    mod exclusion_panel_tests {
        use super::*;
        use crate::command::Context;
        use iced::advanced::layout::{Layout, Limits};
        use iced::advanced::renderer::Headless;
        use iced::advanced::widget::{Id, Operation, Tree};
        use iced::advanced::{Shell, clipboard, mouse};
        use iced::{Pixels, Rectangle, Renderer, Size};

        const SIZE: Size = Size::new(820.0, 480.0);

        #[derive(Default)]
        struct Labels(Vec<(String, Rectangle)>);

        impl Operation for Labels {
            fn traverse(&mut self, children: &mut dyn FnMut(&mut dyn Operation)) {
                children(self);
            }

            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, text: &str) {
                self.0.push((text.into(), bounds));
            }
        }

        impl Labels {
            fn find(&self, text: &str) -> Option<Rectangle> {
                self.0
                    .iter()
                    .find(|(label, _)| label == text)
                    .map(|(_, bounds)| *bounds)
            }

            fn required(&self, text: &str) -> Rectangle {
                self.find(text)
                    .unwrap_or_else(|| panic!("missing view label: {text}"))
            }
        }

        struct View(Renderer);

        impl View {
            fn new() -> Self {
                Self(
                    iced::futures::executor::block_on(<Renderer as Headless>::new(
                        Font::DEFAULT,
                        Pixels(16.0),
                        Some("tiny-skia"),
                    ))
                    .expect("software renderer"),
                )
            }

            fn frame(
                &self,
                tab: &DirDiff,
                shared: &Shared,
                run: impl FnOnce(
                    &mut dyn iced::advanced::Widget<Message, Theme, Renderer>,
                    &mut Tree,
                    Layout<'_>,
                ),
            ) {
                let mut view = tab.view(shared);
                let widget = view.as_widget_mut();
                let mut tree = Tree::new(&*widget);
                let node = widget.layout(&mut tree, &self.0, &Limits::new(Size::ZERO, SIZE));
                run(widget, &mut tree, Layout::new(&node));
            }

            fn labels(&self, tab: &DirDiff, shared: &Shared) -> Labels {
                let mut labels = Labels::default();
                self.frame(tab, shared, |widget, tree, layout| {
                    widget.operate(tree, layout, &self.0, &mut labels);
                });
                labels
            }

            fn click(&self, tab: &mut DirDiff, shared: &mut Shared, point: Point) -> usize {
                let message = self.click_message(tab, shared, point);
                dispatch(tab, shared, message)
            }

            fn click_message(&self, tab: &DirDiff, shared: &Shared, point: Point) -> Message {
                let mut messages = self.click_messages(tab, shared, point);
                assert_eq!(
                    messages.len(),
                    1,
                    "click must publish one message: {messages:?}"
                );
                messages.pop().unwrap()
            }

            fn click_messages(&self, tab: &DirDiff, shared: &Shared, point: Point) -> Vec<Message> {
                let mut messages = Vec::new();
                self.frame(tab, shared, |widget, tree, layout| {
                    for event in [
                        mouse::Event::ButtonPressed(mouse::Button::Left),
                        mouse::Event::ButtonReleased(mouse::Button::Left),
                    ] {
                        widget.update(
                            tree,
                            &iced::Event::Mouse(event),
                            layout,
                            mouse::Cursor::Available(point),
                            &self.0,
                            &mut clipboard::Null,
                            &mut Shell::new(&mut messages),
                            &Rectangle::with_size(SIZE),
                        );
                    }
                });
                messages
            }
        }

        fn dispatch(tab: &mut DirDiff, shared: &mut Shared, message: Message) -> usize {
            let mut events = Vec::new();
            let units = tab.update(message, shared, &mut events).units();
            assert!(events.is_empty());
            units
        }

        fn select(tab: &mut DirDiff, shared: &mut Shared, key: &[&str], pane: usize) {
            let row = row_of(tab, key);
            assert_eq!(dispatch(tab, shared, Message::RowPressed(pane, row)), 0);
        }

        fn modifiers(tab: &mut DirDiff, shared: &mut Shared, modifiers: Modifiers) {
            assert_eq!(dispatch(tab, shared, Message::Modifiers(modifiers)), 0);
        }

        const IDENTICAL_NOTE_WITH_NAME_FILTERS: &str = concat!(
            "Contents of scanned files in folders are identical. ",
            "File filters are in use, so not all files have been scanned."
        );

        #[test]
        fn t6b_identical_banner_without_exclusions_keeps_its_headline_and_note() {
            let dir = tempfile::tempdir().unwrap();
            let (tab, shared) = marked_tab(dir.path());
            let labels = View::new().labels(&tab, &shared);
            labels.required("Folders have no differences");
            labels.required(IDENTICAL_NOTE_WITH_NAME_FILTERS);
            assert!(labels.find("Manage").is_none());
        }

        #[test]
        fn t17_identical_banner_describes_visible_items_without_count() {
            let dir = tempfile::tempdir().unwrap();
            let (mut tab, mut shared) = marked_tab(dir.path());
            let view = View::new();
            for root in &tab.roots {
                std::fs::write(root.join("skip/deep"), "x").unwrap();
            }
            std::fs::write(tab.roots[0].join("noise"), "different").unwrap();
            assert_eq!(dispatch(&mut tab, &mut shared, Message::Refresh), 1);
            finish_scan(&mut tab);
            let skip = row_of(&tab, &["skip"]);
            if !tab.tree.node(skip).expanded {
                dispatch(&mut tab, &mut shared, Message::ToggleExpand(skip));
            }
            for key in [&["skip", "deep"][..], &["skip"][..]] {
                select(&mut tab, &mut shared, key, 0);
                assert_eq!(dispatch(&mut tab, &mut shared, Message::Exclude), 1);
                finish_scan(&mut tab);
                let labels = view.labels(&tab, &shared);
                assert!(labels.find("Folders have no differences").is_none());
                assert!(
                    !labels
                        .0
                        .iter()
                        .any(|(label, _)| label == "No differences found among visible items")
                );
            }
            select(&mut tab, &mut shared, &["noise"], 0);
            assert_eq!(dispatch(&mut tab, &mut shared, Message::Exclude), 1);
            finish_scan(&mut tab);

            let headline = "No differences found among visible items";
            let note = IDENTICAL_NOTE_WITH_NAME_FILTERS;
            let labels = view.labels(&tab, &shared);
            labels.required(headline);
            labels.required(note);
            assert!(labels.find("Folders have no differences").is_none());
            assert_eq!(
                view.click(&mut tab, &mut shared, labels.required("Hide").center()),
                0
            );
            let labels = view.labels(&tab, &shared);
            assert!(labels.find(headline).is_none());
            assert!(labels.find(note).is_none());
            labels.required("2 exclusions in this comparison");

            // A duplicate root still takes priority over the identical banner.
            tab.roots[1] = tab.roots[0].clone();
            assert_eq!(dispatch(&mut tab, &mut shared, Message::Refresh), 1);
            finish_scan(&mut tab);
            let labels = view.labels(&tab, &shared);
            labels.required(&format!(
                "Folder {} is being compared to itself",
                tab.roots[0].display()
            ));
            assert!(labels.find(headline).is_none());
        }

        fn assert_exclude_message_blocked(tab: &mut DirDiff, shared: &mut Shared, key: &[&str]) {
            let next_job = tab.next_job;
            let exclusions = tab.exclusions.clone();
            assert_eq!(dispatch(tab, shared, Message::Exclude), 0);
            assert_eq!(tab.next_job, next_job);
            assert_eq!(tab.exclusions, exclusions);
            assert_eq!(tab.selected_keys(), [exclusion_key(key)]);
            assert!(exclude_item(tab).1.is_none());
        }

        #[test]
        fn t6b_queued_copy_or_delete_disables_the_exclusion_item() {
            for message in [Message::Copy(1), Message::Delete] {
                let dir = tempfile::tempdir().unwrap();
                let (mut tab, mut shared) = marked_tab(dir.path());
                select(&mut tab, &mut shared, &["keep"], 0);
                tab.op_running = true; // Hold the runner before enqueueing either operation.
                assert_eq!(dispatch(&mut tab, &mut shared, message), 0);
                assert_eq!(tab.ops.len(), 1);
                tab.op_running = false; // Isolate queued work from an active worker.
                select(&mut tab, &mut shared, &["noise"], 0);
                assert!(exclude_item(&tab).1.is_none());
                assert_exclude_message_blocked(&mut tab, &mut shared, &["noise"]);
                assert_eq!(tab.ops.len(), 1);
            }
        }

        #[test]
        fn running_work_blocks_exclude_until_it_finishes() {
            let dir = tempfile::tempdir().unwrap();
            let (mut tab, mut shared) = marked_tab(dir.path());
            select(&mut tab, &mut shared, &["noise"], 0);
            let (_, action) = exclude_item(&tab);
            assert!(matches!(action, Some(Message::Exclude)));
            tab.op_running = true;
            let next_job = tab.next_job;
            assert_exclude_message_blocked(&mut tab, &mut shared, &["noise"]);
            assert!(tab.exclusions.is_empty());
            assert_eq!(tab.next_job, next_job);

            let (mut other, _) = DirDiff::new(tab.roots.clone(), Vec::new(), false, &mut shared);
            finish_scan(&mut other);
            select(&mut other, &mut shared, &["noise"], 0);
            assert!(matches!(exclude_item(&other).1, Some(Message::Exclude)));

            let done = Message::OpFinished(
                tab.model_gen,
                OpResult::Copied {
                    node: row_of(&tab, &["keep"]),
                    outcome: CopyOutcome::Nothing,
                },
            );
            assert_eq!(dispatch(&mut tab, &mut shared, done), 0);
            assert!(matches!(exclude_item(&tab).1, Some(Message::Exclude)));
            assert_eq!(dispatch(&mut tab, &mut shared, Message::Exclude), 1);
            assert_eq!(tab.next_job, next_job + 1);
            finish_scan(&mut tab);
            assert!(!tab.search_names().contains(&"noise".into()));
        }

        #[test]
        fn t6b_copy_and_delete_confirmations_block_exclude_until_cancelled() {
            let dir = tempfile::tempdir().unwrap();
            let (mut tab, mut shared) = marked_tab(dir.path());
            let node = row_of(&tab, &["keep"]);
            select(&mut tab, &mut shared, &["noise"], 0);
            for confirmation in [
                OpResult::FolderExists(Op::Copy {
                    node,
                    src: tab.roots[0].join("keep"),
                    dst: tab.roots[1].join("keep"),
                    replace: false,
                }),
                OpResult::NeedsConfirmation(Op::Delete {
                    node,
                    path: tab.roots[0].join("keep"),
                    permanently: false,
                }),
            ] {
                tab.op_running = true;
                let result = Message::OpFinished(tab.model_gen, confirmation);
                assert_eq!(dispatch(&mut tab, &mut shared, result), 0);
                assert_exclude_message_blocked(&mut tab, &mut shared, &["noise"]);
                assert!(tab.ops.is_empty());
                assert_eq!(
                    dispatch(&mut tab, &mut shared, Message::DialogAnswer(false)),
                    0
                );
                assert!(matches!(exclude_item(&tab).1, Some(Message::Exclude)));
            }
        }

        fn tab_with_exclusions(dir: &Path) -> (DirDiff, Shared) {
            let roots = vec![dir.join("left"), dir.join("right")];
            std::fs::create_dir_all(roots[0].join("box")).unwrap();
            std::fs::create_dir(&roots[1]).unwrap();
            for name in ["box/hidden", "keep", "noise"] {
                std::fs::write(roots[0].join(name), "keep on disk").unwrap();
            }
            let (mut tab, _, _) = folder_fixture(roots);
            let mut shared = Shared::for_test();
            tab.exclusions = vec![exclusion_key(&["box", "hidden"])];
            tab.rebuild_comparison(&shared.settings);
            dispatch(&mut tab, &mut shared, Message::Refresh);
            finish_scan(&mut tab);
            tab.op_running = false;
            tab.sel.set(row_of(&tab, &["noise"]));
            assert_eq!(dispatch(&mut tab, &mut shared, Message::Exclude), 1);
            finish_scan(&mut tab);
            (tab, shared)
        }

        fn assert_pending_action_blocked(
            tab: &mut DirDiff,
            shared: &mut Shared,
            action: Message,
            clicks: Vec<Message>,
        ) {
            let generation = tab.model_gen;
            let next_job = tab.next_job;
            let keys = tab.exclusions.clone();
            let queued = tab.ops.len();
            let running = tab.op_running;
            let units = dispatch(tab, shared, action.clone());
            assert!(
                clicks.is_empty() && units == 0,
                "pending {action:?}: button published {clicks:?}; direct dispatch scheduled {units} task units"
            );
            assert_eq!(tab.model_gen, generation);
            assert_eq!(tab.next_job, next_job);
            assert!(!tab.busy());
            assert_eq!(tab.exclusions, keys);
            assert_eq!(tab.ops.len(), queued);
            assert_eq!(tab.op_running, running);
            assert!(tab.popup == Some(Popup::Exclusions));
        }

        #[test]
        fn t10_restore_one_blocks_for_queued_work_without_blocking_another_tab() {
            let dir = tempfile::tempdir().unwrap();
            let (mut tab, mut shared) = tab_with_exclusions(dir.path());
            let node = row_of(&tab, &["keep"]);
            tab.sel.set(node);
            tab.op_running = true; // Stage operations without starting a worker.
            assert_eq!(dispatch(&mut tab, &mut shared, Message::Copy(1)), 0);
            assert_eq!(dispatch(&mut tab, &mut shared, Message::Delete), 0);
            tab.op_running = false; // Isolate the queued work.

            let view = View::new();
            let manage = view.labels(&tab, &shared).required("Manage");
            assert_eq!(view.click(&mut tab, &mut shared, manage.center()), 0);
            let labels = view.labels(&tab, &shared);
            let restore = labels.required("Restore");
            let clicks = view.click_messages(&tab, &shared, restore.center());
            assert_pending_action_blocked(
                &mut tab,
                &mut shared,
                Message::RestoreExclusion(exclusion_key(&["box", "hidden"])),
                clicks,
            );
            let queued: Vec<_> = tab.ops.iter().collect();
            assert!(matches!(
                queued.as_slice(),
                [Op::Copy { node: copied, replace: false, .. }, Op::Delete { node: deleted, permanently: false, .. }]
                    if *copied == node && *deleted == node
            ));

            let (mut other, _) = DirDiff::new(tab.roots.clone(), Vec::new(), false, &mut shared);
            finish_scan(&mut other);
            other.sel.set(row_of(&other, &["noise"]));
            assert_eq!(dispatch(&mut other, &mut shared, Message::Exclude), 1);
            finish_scan(&mut other);
            let manage = view.labels(&other, &shared).required("Manage");
            assert_eq!(view.click(&mut other, &mut shared, manage.center()), 0);
            let restore = view.labels(&other, &shared).required("Restore");
            assert_eq!(view.click(&mut other, &mut shared, restore.center()), 1);
            assert!(other.exclusions.is_empty());
            assert!(other.popup.is_none());
            assert_eq!(tab.exclusions.len(), 2);
            assert_eq!(tab.ops.len(), 2);
        }

        #[test]
        fn restore_actions_block_during_delete_confirmation() {
            let dir = tempfile::tempdir().unwrap();
            let (mut tab, mut shared) = tab_with_exclusions(dir.path());
            let node = row_of(&tab, &["box"]);
            tab.sel.set(node);
            tab.op_running = true;
            let view = View::new();
            assert_eq!(
                dispatch(&mut tab, &mut shared, Message::ToggleExclusions),
                0
            );
            let confirmation = Message::OpFinished(
                tab.model_gen,
                OpResult::NeedsConfirmation(Op::Delete {
                    node,
                    path: tab.roots[0].join("box"),
                    permanently: false,
                }),
            );
            assert_eq!(dispatch(&mut tab, &mut shared, confirmation), 0);
            assert!(matches!(tab.dialog, Some(Dialog::DeletePermanently { .. })));
            assert!(!tab.op_running);
            assert!(tab.ops.is_empty());
            for action in [
                Message::RestoreExclusion(exclusion_key(&["box", "hidden"])),
                Message::RestoreAllExclusions,
            ] {
                assert_pending_action_blocked(&mut tab, &mut shared, action, Vec::new());
            }
            let next_job = tab.next_job;
            assert_eq!(
                dispatch(&mut tab, &mut shared, Message::DialogAnswer(false)),
                0
            );
            assert_eq!(tab.next_job, next_job);
            assert_eq!(tab.exclusions.len(), 2);
            let restore = view.labels(&tab, &shared).required("Restore all");
            assert_eq!(view.click(&mut tab, &mut shared, restore.center()), 1);
            assert_eq!(tab.next_job, next_job + 1);
            assert!(tab.exclusions.is_empty());
            assert!(tab.popup.is_none());
        }

        #[test]
        fn restore_all_waits_until_the_active_operation_finishes() {
            let dir = tempfile::tempdir().unwrap();
            let (mut tab, mut shared) = tab_with_exclusions(dir.path());
            tab.op_running = true;
            assert!(tab.ops.is_empty());
            let view = View::new();
            let manage = view.labels(&tab, &shared).required("Manage");
            assert_eq!(view.click(&mut tab, &mut shared, manage.center()), 0);
            let restore_all = view.labels(&tab, &shared).required("Restore all");
            let clicks = view.click_messages(&tab, &shared, restore_all.center());
            assert_pending_action_blocked(
                &mut tab,
                &mut shared,
                Message::RestoreAllExclusions,
                clicks,
            );

            let next_job = tab.next_job;
            let done = Message::OpFinished(
                tab.model_gen,
                OpResult::Copied {
                    node: row_of(&tab, &["keep"]),
                    outcome: CopyOutcome::Nothing,
                },
            );
            assert_eq!(dispatch(&mut tab, &mut shared, done), 0);
            assert_eq!(tab.next_job, next_job);
            assert_eq!(tab.exclusions.len(), 2);

            let restore_all = view.labels(&tab, &shared).required("Restore all");
            assert_eq!(view.click(&mut tab, &mut shared, restore_all.center()), 1);
            assert_eq!(tab.next_job, next_job + 1);
            assert!(tab.exclusions.is_empty());
            assert!(tab.popup.is_none());
        }

        #[test]
        fn folder_delete_uses_existing_queue_with_filters() {
            let dir = tempfile::tempdir().unwrap();
            let roots = vec![dir.path().join("left"), dir.path().join("right")];
            std::fs::create_dir(&roots[0]).unwrap();
            std::fs::create_dir_all(roots[1].join("box")).unwrap();
            let hidden = roots[1].join("box/.DS_Store");
            std::fs::write(&hidden, "hidden by the default name filter").unwrap();
            std::fs::write(roots[1].join("ordinary"), "ordinary file").unwrap();
            let mut shared = Shared::for_test();
            let (mut tab, _) = DirDiff::new(roots, Vec::new(), false, &mut shared);
            finish_scan(&mut tab);
            tab.op_running = true;
            select(&mut tab, &mut shared, &["box"], 1);
            modifiers(&mut tab, &mut shared, Modifiers::COMMAND);
            select(&mut tab, &mut shared, &["ordinary"], 1);
            modifiers(&mut tab, &mut shared, Modifiers::empty());

            assert_eq!(dispatch(&mut tab, &mut shared, Message::Delete), 0);
            assert_trash_paths(
                &tab,
                &[tab.roots[1].join("ordinary"), tab.roots[1].join("box")],
            );
            assert!(tab.op_running);
            assert!(tab.dialog.is_none());
            assert!(hidden.is_file());
            assert!(tab.roots[1].join("ordinary").is_file());
        }

        fn assert_trash_paths(tab: &DirDiff, paths: &[PathBuf]) {
            assert_eq!(tab.ops.len(), paths.len());
            for (op, expected) in tab.ops.iter().zip(paths) {
                assert!(
                    matches!(op, Op::Delete { path, permanently: false, .. } if path == expected)
                );
            }
        }

        #[test]
        fn ordinary_delete_permanent_fallback_preserves_queued_copy() {
            let dir = tempfile::tempdir().unwrap();
            let (mut tab, mut shared) = tab_with_exclusions(dir.path());
            tab.op_running = true;
            select(&mut tab, &mut shared, &["keep"], 0);
            assert_eq!(dispatch(&mut tab, &mut shared, Message::Delete), 0);
            assert_trash_paths(&tab, &[tab.roots[0].join("keep")]);
            select(&mut tab, &mut shared, &["box"], 0);
            assert_eq!(dispatch(&mut tab, &mut shared, Message::Copy(1)), 0);
            assert!(tab.dialog.is_none());
            assert!(
                matches!(&tab.ops[1], Op::Copy { src, dst, replace: false, .. }
                if *src == tab.roots[0].join("box") && *dst == tab.roots[1].join("box"))
            );

            let trash = tab.ops.pop_front().unwrap();
            let failure = Message::OpFinished(tab.model_gen, OpResult::NeedsConfirmation(trash));
            assert_eq!(dispatch(&mut tab, &mut shared, failure), 0);
            let view = View::new();
            let labels = view.labels(&tab, &shared);
            labels.required("Delete Permanently?");
            let permanent = labels.required("Delete Permanently");
            tab.op_running = true;
            assert_eq!(view.click(&mut tab, &mut shared, permanent.center()), 0);
            assert!(tab.dialog.is_none());
            assert_eq!(tab.ops.len(), 2);
            assert!(
                matches!(&tab.ops[0], Op::Delete { path, permanently: true, .. } if *path == tab.roots[0].join("keep"))
            );
            assert!(matches!(&tab.ops[1], Op::Copy { replace: false, .. }));
            assert_eq!(
                std::fs::read_to_string(tab.roots[0].join("keep")).unwrap(),
                "keep on disk"
            );
        }

        #[test]
        fn restore_all_stays_visible_and_clickable_with_32_exclusions_in_short_views() {
            let dir = tempfile::tempdir().unwrap();
            let (mut tab, mut shared) = marked_tab(dir.path());
            for root in &tab.roots {
                // The fixture already has three entries.
                for i in 0..29 {
                    std::fs::write(root.join(format!("generated-{i:02}")), "x").unwrap();
                }
            }
            assert_eq!(dispatch(&mut tab, &mut shared, Message::Refresh), 1);
            finish_scan(&mut tab);
            tab.sel.select_all(&tab.visible_ids);
            assert_eq!(dispatch(&mut tab, &mut shared, Message::Exclude), 1);
            finish_scan(&mut tab);
            assert_eq!(
                dispatch(&mut tab, &mut shared, Message::ToggleExclusions),
                0
            );

            let view = View::new();
            let mut unusable = Vec::new();
            for height in [480.0, 350.0, 280.0] {
                let size = Size::new(500.0, height);
                let mut element = tab.view(&shared);
                let widget = element.as_widget_mut();
                let mut tree = Tree::new(&*widget);
                let node = widget.layout(&mut tree, &view.0, &Limits::new(Size::ZERO, size));
                let layout = Layout::new(&node);
                let mut labels = Labels::default();
                widget.operate(&mut tree, layout, &view.0, &mut labels);
                labels.required("32 exclusions in this comparison");
                labels.required("Exclusions in this comparison");
                let footer = labels.required("Restore all");
                let mut messages = Vec::new();
                for event in [
                    mouse::Event::ButtonPressed(mouse::Button::Left),
                    mouse::Event::ButtonReleased(mouse::Button::Left),
                ] {
                    widget.update(
                        &mut tree,
                        &iced::Event::Mouse(event),
                        layout,
                        mouse::Cursor::Available(footer.center()),
                        &view.0,
                        &mut clipboard::Null,
                        &mut Shell::new(&mut messages),
                        &Rectangle::with_size(size),
                    );
                }
                if footer.height < 14.0
                    || footer.y + footer.height > height
                    || !matches!(messages.as_slice(), [Message::RestoreAllExclusions])
                {
                    unusable.push((height, footer, messages));
                }
            }
            assert!(unusable.is_empty(), "unusable Restore all: {unusable:?}");
        }

        #[test]
        fn t17_exclusion_bar_has_one_count_without_undo() {
            let dir = tempfile::tempdir().unwrap();
            let (mut tab, mut shared) = marked_tab(dir.path());
            let view = View::new();
            let labels = view.labels(&tab, &shared);
            assert!(labels.find("Manage").is_none());
            labels.required("Folders have no differences");
            for root in &tab.roots {
                std::fs::write(root.join("skip/deep"), "x").unwrap();
            }
            dispatch(&mut tab, &mut shared, Message::Refresh);
            finish_scan(&mut tab);
            let skip = row_of(&tab, &["skip"]);
            dispatch(&mut tab, &mut shared, Message::ToggleExpand(skip));
            select(&mut tab, &mut shared, &["skip"], 0);
            modifiers(&mut tab, &mut shared, Modifiers::COMMAND);
            select(&mut tab, &mut shared, &["skip", "deep"], 0);
            dispatch(&mut tab, &mut shared, Message::Exclude);
            finish_scan(&mut tab);

            let labels = view.labels(&tab, &shared);
            assert!(
                labels.find("Undo").is_none(),
                "do not offer Undo for exclusions"
            );
            let headline = "No differences found among visible items";
            let banner = labels.required(headline);
            let count = labels.required("1 exclusions in this comparison");
            let manage = labels.required("Manage");
            assert!(
                count.y >= banner.y + banner.height
                    && (manage.center_y() - count.center_y()).abs() < 2.0
            );
            assert!(labels.find("Exclusions in this comparison").is_none());
            let hide = labels.required("Hide");
            assert_eq!(view.click(&mut tab, &mut shared, hide.center()), 0);
            let labels = view.labels(&tab, &shared);
            assert!(labels.find(headline).is_none());
            labels.required("1 exclusions in this comparison");
        }

        #[test]
        fn exclusion_panel_keeps_absent_keys_and_restores_a_row_or_the_whole_batch() {
            let dir = tempfile::tempdir().unwrap();
            let (mut tab, mut shared) = marked_tab(dir.path());
            let view = View::new();
            for root in &tab.roots {
                std::fs::write(root.join("skip/deep"), "x").unwrap();
                std::fs::write(root.join("gone"), "x").unwrap();
            }
            dispatch(&mut tab, &mut shared, Message::Refresh);
            finish_scan(&mut tab);
            let skip = row_of(&tab, &["skip"]);
            dispatch(&mut tab, &mut shared, Message::ToggleExpand(skip));
            select(&mut tab, &mut shared, &["gone"], 0);
            modifiers(&mut tab, &mut shared, Modifiers::COMMAND);
            select(&mut tab, &mut shared, &["noise"], 0);
            select(&mut tab, &mut shared, &["skip", "deep"], 0);
            dispatch(&mut tab, &mut shared, Message::Exclude);
            modifiers(&mut tab, &mut shared, Modifiers::empty());
            finish_scan(&mut tab);
            for (pane, root) in tab.roots.iter().enumerate() {
                std::fs::rename(root.join("gone"), dir.path().join(format!("moved-{pane}")))
                    .unwrap();
            }
            assert_eq!(dispatch(&mut tab, &mut shared, Message::Refresh), 1);
            finish_scan(&mut tab);

            let labels = view.labels(&tab, &shared);
            let manage = labels.required("Manage");
            assert_eq!(view.click(&mut tab, &mut shared, manage.center()), 0);
            let labels = view.labels(&tab, &shared);
            let title = labels.required("Exclusions in this comparison");
            assert!(title.y >= manage.y + manage.height && title.y - manage.y < 48.0);
            assert!((labels.required("Restore").center_x() - manage.center_x()).abs() < 32.0);
            labels.required("3 exclusions in this comparison");
            labels.required("gone");
            assert!(
                labels.find("no longer exists").is_none(),
                "an absent saved key has no special label"
            );
            labels.required(&["skip", "deep"].join(std::path::MAIN_SEPARATOR_STR));
            labels.required("Restore all");

            for root in &tab.roots {
                std::fs::write(root.join("gone"), "back").unwrap();
            }
            assert_eq!(dispatch(&mut tab, &mut shared, Message::Refresh), 1);
            finish_scan(&mut tab);
            assert!(!tab.search_names().contains(&"gone".into()));
            let manage = view.labels(&tab, &shared).required("Manage");
            view.click(&mut tab, &mut shared, manage.center());
            let labels = view.labels(&tab, &shared);
            labels.required("3 exclusions in this comparison");
            labels.required("gone");
            assert!(labels.find("no longer exists").is_none());
            dispatch(&mut tab, &mut shared, Message::ClosePopup);

            view.click(&mut tab, &mut shared, manage.center());
            let labels = view.labels(&tab, &shared);
            let gone = labels.required("gone");
            let restore = labels
                .0
                .iter()
                .find(|(text, bounds)| {
                    text == "Restore" && (bounds.center_y() - gone.center_y()).abs() < 2.0
                })
                .map(|(_, bounds)| *bounds)
                .expect("the row has a Restore button");
            assert_eq!(view.click(&mut tab, &mut shared, restore.center()), 1);
            finish_scan(&mut tab);
            assert!(tab.search_names().contains(&"gone".into()));
            assert!(!tab.search_names().contains(&"noise".into()));
            let labels = view.labels(&tab, &shared);
            labels.required("2 exclusions in this comparison");
            let restore_all = labels.required("Restore all");
            assert_eq!(view.click(&mut tab, &mut shared, restore_all.center()), 1);
            finish_scan(&mut tab);
            let labels = view.labels(&tab, &shared);
            assert!(labels.find("Manage").is_none());
            assert!(labels.find("Restore all").is_none());
            assert!(tab.search_names().contains(&"noise".into()));
            row_of(&tab, &["skip", "deep"]);
        }

        #[test]
        fn exclusion_panel_restore_all_replaces_a_running_restore() {
            let dir = tempfile::tempdir().unwrap();
            let (mut tab, mut shared) = marked_tab(dir.path());
            let view = View::new();
            select(&mut tab, &mut shared, &["noise"], 0);
            modifiers(&mut tab, &mut shared, Modifiers::COMMAND);
            select(&mut tab, &mut shared, &["skip"], 0);
            dispatch(&mut tab, &mut shared, Message::Exclude);
            modifiers(&mut tab, &mut shared, Modifiers::empty());
            finish_scan(&mut tab);
            select(&mut tab, &mut shared, &["keep"], 1);
            let manage = view.labels(&tab, &shared).required("Manage");
            view.click(&mut tab, &mut shared, manage.center());

            let restore = view.labels(&tab, &shared).required("Restore");
            assert_eq!(view.click(&mut tab, &mut shared, restore.center()), 1);
            let cancel = tab.jobs[0].cancel.clone();
            let next_job = tab.next_job;
            let absent = Message::RestoreExclusion(exclusion_key(&["absent"]));
            assert_eq!(dispatch(&mut tab, &mut shared, absent), 0);
            assert_eq!(tab.next_job, next_job);
            assert!(!cancel.load(Ordering::Relaxed));
            let labels = view.labels(&tab, &shared);
            labels.required("1 exclusions in this comparison");
            let restore_all = labels.required("Restore all");
            assert_eq!(view.click(&mut tab, &mut shared, restore_all.center()), 1);
            assert!(cancel.load(Ordering::Relaxed));
            finish_scan(&mut tab);

            let labels = view.labels(&tab, &shared);
            assert!(labels.find("Manage").is_none());
            assert_eq!(
                dispatch(&mut tab, &mut shared, Message::RestoreAllExclusions),
                0
            );
        }

        #[test]
        fn exclusion_panel_escape_dismisses_with_default_or_remapped_stop() {
            let dir = tempfile::tempdir().unwrap();
            let (mut tab, mut shared) = marked_tab(dir.path());
            let view = View::new();
            select(&mut tab, &mut shared, &["noise"], 0);
            dispatch(&mut tab, &mut shared, Message::Exclude);
            let scan = tab.jobs[0].cancel.clone();
            let escape = Key::Named(Named::Escape);
            let press = |tab: &mut DirDiff, shared: &mut Shared, modifiers| {
                // App ignored-key dispatch: resolve the binding first, then use the folder fallback.
                if let Some(command) = shared
                    .shortcuts
                    .resolve(Context::Folder, &escape, modifiers)
                {
                    let mut events = Vec::new();
                    assert_eq!(tab.command(command, shared, &mut events).units(), 0);
                    assert!(events.is_empty());
                } else {
                    tab.dismiss_filters_on_unbound_key(&shared.shortcuts, &escape, modifiers);
                }
            };
            for bindings in [Bindings::default(), shortcuts_with_remapped_stop()] {
                shared.shortcuts = bindings;
                let manage = view.labels(&tab, &shared).required("Manage");
                assert_eq!(view.click(&mut tab, &mut shared, manage.center()), 0);
                press(&mut tab, &mut shared, Modifiers::SHIFT);
                view.labels(&tab, &shared)
                    .required("Exclusions in this comparison");
                press(&mut tab, &mut shared, Modifiers::empty());
                let labels = view.labels(&tab, &shared);
                assert!(labels.find("Exclusions in this comparison").is_none());
                labels.required("1 exclusions in this comparison");

                assert_eq!(
                    dispatch(&mut tab, &mut shared, Message::ToggleFilterMenu),
                    0
                );
                view.labels(&tab, &shared).required("File Status");
                press(&mut tab, &mut shared, Modifiers::empty());
                assert!(view.labels(&tab, &shared).find("File Status").is_none());
                assert!(
                    !scan.load(Ordering::Relaxed),
                    "Escape only dismisses the popover"
                );
            }
        }
    }

    #[test]
    fn the_tab_menu_keeps_its_previous_items() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tab, shared) = marked_tab(dir.path());
        tab.sel.set(row_of(&tab, &["noise"]));

        assert!(compare_action(tab.action_items(false, &shared.shortcuts)).is_some());
        assert!(
            !tab.menu_items(&shared).iter().any(|item| matches!(
                item,
                menu::Item::Action { label, .. }
                    if label.contains("Exclude from this comparison")
            )),
            "the tab menu does not gain the context menu item (S1)"
        );
    }

    #[test]
    fn type_to_search_matches_visible_rows_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut tab = exclusion_tab(dir.path(), &["skip", "needle"], Some(("skip", "target")));
        let skip = row_of(&tab, &["skip"]);
        assert!(!tab.tree.node(skip).expanded, "the child stays collapsed");

        let _ = tab.start_search("target".into());
        assert!(
            tab.sel.cursor.is_none(),
            "a row hidden by collapsing never matches (S5)"
        );

        let _ = tab.start_search("needle".into());
        assert_eq!(
            tab.sel.cursor,
            Some(row_of(&tab, &["needle"])),
            "a visible row matches (S5)"
        );
    }

    fn two_folder_fixture(dir: &Path) -> (DirDiff, Vec<PathBuf>) {
        let roots = vec![dir.join("left"), dir.join("right")];
        for root in &roots {
            std::fs::create_dir_all(root).unwrap();
        }
        let (tab, _, _) = folder_fixture(roots.clone());
        (tab, roots)
    }

    #[test]
    fn a_new_tab_starts_without_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let roots = vec![dir.path().join("left"), dir.path().join("right")];
        for root in &roots {
            std::fs::create_dir_all(root).unwrap();
        }
        let mut shared = Shared::for_test();
        let (mut tab, _) = DirDiff::new(roots, Vec::new(), false, &mut shared);
        assert!(tab.exclusions.is_empty(), "a new tab starts empty (S10)");
        assert!(tab.comparison_for_scan(None).options.excluded.is_empty());
        let keys = [exclusion_key(&["noise"]), exclusion_key(&["skip", "deep"])];
        let _ = tab.exclude_rows(&keys, &shared.settings);
        let snapshot = tab.comparison_for_scan(None);
        assert_eq!(snapshot.options.excluded, keys);
        assert!(!snapshot.options.exclusion_panes_reversed);
        let mut events = Vec::new();
        let _ = tab.update(Message::Swap, &mut shared, &mut events);
        let _ = tab.update(
            Message::RestoreExclusion(keys[0].clone()),
            &mut shared,
            &mut events,
        );
        let current = tab.comparison_for_scan(None);
        assert_eq!(current.options.excluded, [keys[1].clone()]);
        assert!(current.options.exclusion_panes_reversed);
        assert_eq!(snapshot.options.excluded, keys);
        assert!(!snapshot.options.exclusion_panes_reversed);
        assert!(tab.comparison.options.excluded.is_empty());
        assert!(!tab.comparison.options.exclusion_panes_reversed);
    }

    #[test]
    fn excluding_rows_absorbs_the_keys_and_rescans_once() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tab, _) = two_folder_fixture(dir.path());
        tab.op_running = false;
        let mut shared = Shared::for_test();
        let first = tab.next_job;
        let _ = tab.exclude_rows(
            &[exclusion_key(&["skip"]), exclusion_key(&["skip", "deep"])],
            &shared.settings,
        );
        assert_eq!(tab.exclusions, [exclusion_key(&["skip"])]);
        assert_eq!(tab.jobs.len(), 1, "one exclusion batch rescans once (S5)");
        assert_eq!(tab.jobs[0].id, first);

        let mut events = Vec::new();
        let _ = tab.update(
            Message::RestoreExclusion(exclusion_key(&["skip"])),
            &mut shared,
            &mut events,
        );
        assert!(tab.exclusions.is_empty());
        assert_eq!(tab.jobs.len(), 1, "one restore rescans once (S5)");
        assert_eq!(tab.jobs[0].id, first + 1);
    }

    #[test]
    fn refresh_swap_and_filter_changes_keep_the_tab_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let roots = vec![dir.path().join("left"), dir.path().join("right")];
        let names = ["MiXeD.txt", "mixed.txt"];
        let paths = [roots[0].join(names[0]), roots[1].join(names[1])];
        for (root, path) in roots.iter().zip(&paths) {
            std::fs::create_dir(root).unwrap();
            std::fs::write(path, "excluded").unwrap();
            std::fs::write(root.join("keep.txt"), "visible").unwrap();
        }
        let mut shared = Shared::for_test();
        let (mut tab, _) = DirDiff::new(roots.clone(), Vec::new(), false, &mut shared);
        finish_scan(&mut tab);
        let mut update = |tab: &mut DirDiff, message| {
            let _ = tab.update(message, &mut shared, &mut Vec::new());
            finish_scan(tab);
        };
        if !tab.ignore_case {
            update(&mut tab, Message::ToggleIgnoreCase);
        }
        let row = row_of(&tab, &[names[0]]);
        assert_eq!(tab.tree.row(row).unwrap().paths, paths);
        tab.sel.set(row);
        update(&mut tab, Message::Exclude);

        let key = exclusion_key(&[names[0]]);
        for message in [
            Message::Refresh,
            Message::Swap,
            Message::ToggleTextFilters,
            Message::ToggleIgnoreCase,
            Message::ToggleIgnoreCase,
        ] {
            let context = format!("{message:?}");
            update(&mut tab, message);
            assert_eq!(tab.exclusions, [key.clone()], "{context} keeps the key");
            let expected = if tab.ignore_case {
                vec!["keep.txt"]
            } else {
                vec!["keep.txt", names[1]]
            };
            assert_eq!(
                &tab.search_names()[1..],
                expected,
                "{context} keeps the row hidden"
            );
        }
        assert_eq!(tab.roots, [roots[1].clone(), roots[0].clone()]);

        update(&mut tab, Message::RestoreExclusion(key.clone()));
        let row = row_of(&tab, &[names[1]]);
        assert_eq!(
            tab.tree.row(row).unwrap().paths,
            [paths[1].clone(), paths[0].clone()]
        );
        tab.sel.set(row);
        update(&mut tab, Message::Exclude);
        assert_eq!(tab.exclusions, [key]);
        update(&mut tab, Message::Swap);
        assert_eq!(tab.roots, roots);
        assert_eq!(&tab.search_names()[1..], ["keep.txt"]);
    }

    #[test]
    fn root_worker_uses_exclusion_snapshot_after_swap_and_restore() {
        let dir = tempfile::tempdir().unwrap();
        let roots = [dir.path().join("left"), dir.path().join("right")];
        let names = [["MiXeD.txt", "mixed.txt"], ["ReStOrE.txt", "restore.txt"]];
        for (pane, root) in roots.iter().enumerate() {
            std::fs::create_dir(root).unwrap();
            std::fs::write(root.join("keep.txt"), "visible").unwrap();
            for names in names {
                std::fs::write(root.join(names[pane]), "contents").unwrap();
            }
        }
        let mut shared = Shared::for_test();
        let (mut tab, _) = DirDiff::new(roots.to_vec(), Vec::new(), false, &mut shared);
        let mut events = Vec::new();
        let _ = tab.update(Message::ToggleIgnoreCase, &mut shared, &mut events);
        finish_scan(&mut tab);
        for [left, right] in names {
            let id = row_of(&tab, &[left]);
            assert_eq!(
                tab.tree.row(id).unwrap().paths,
                [roots[0].join(left), roots[1].join(right)]
            );
            tab.sel.set(id);
            let _ = tab.update(Message::Exclude, &mut shared, &mut events);
            finish_scan(&mut tab);
        }

        let mut run_root_worker = |tab: &mut DirDiff, message| {
            let (capture, mut worker) = oneshot::channel();
            tab.root_scan_capture = Some(capture);
            let task = tab.update(message, &mut shared, &mut events);
            assert_eq!(task.units(), 0);
            let [job] = tab.jobs.as_slice() else {
                panic!("expected one scan job")
            };
            assert!(job.root);
            let worker = worker
                .try_recv()
                .unwrap()
                .expect("root worker was not captured");
            let messages = iced::futures::executor::block_on(worker.collect::<Vec<_>>());
            assert!(
                matches!(messages.last(), Some(Message::Scan(id, ScanEvent::Done { cancelled: false })) if *id == job.id)
            );
            for message in messages {
                let _ = tab.update(message, &mut shared, &mut events);
            }
            assert!(tab.jobs.is_empty());
            assert!(events.is_empty());
        };

        run_root_worker(&mut tab, Message::Swap);
        assert_eq!(
            &tab.search_names()[1..],
            ["keep.txt"],
            "the Swap worker must keep both rows excluded"
        );
        run_root_worker(
            &mut tab,
            Message::RestoreExclusion(exclusion_key(&[names[1][0]])),
        );
        assert_eq!(tab.exclusions, [exclusion_key(&[names[0][0]])]);
        assert_eq!(&tab.search_names()[1..], ["keep.txt", names[1][1]]);
        let restored = tab.tree.row(row_of(&tab, &[names[1][1]])).unwrap();
        assert_eq!(
            restored.paths,
            [roots[1].join(names[1][1]), roots[0].join(names[1][0])]
        );
    }

    fn mixed_kind_rows_fixture(
        dir: &Path,
        folder_name: &str,
    ) -> (DirDiff, Shared, PathBuf, PathBuf) {
        let roots = vec![dir.join("left"), dir.join("right")];
        let folder = roots[0].join(folder_name);
        let file = roots[1].join("pack");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir(&roots[1]).unwrap();
        std::fs::write(folder.join("hidden.txt"), "directory contents").unwrap();
        std::fs::write(&file, "file in the other pane").unwrap();
        std::fs::write(roots[1].join("keep.txt"), "unrelated file").unwrap();
        let mut shared = Shared::for_test();
        let (mut tab, _scan) = DirDiff::new(roots, Vec::new(), false, &mut shared);
        finish_scan(&mut tab);
        (tab, shared, folder, file)
    }

    #[test]
    fn mixed_kind_exclusion_cannot_queue_the_hidden_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tab, mut shared, folder, file) = mixed_kind_rows_fixture(dir.path(), "pack");
        let rows: Vec<_> = tab
            .visible_ids
            .iter()
            .filter_map(|&id| Some((id, tab.tree.row(id)?)))
            .filter(|(_, row)| row.paths[0] == folder && row.paths[1] == file)
            .map(|(id, row)| (id, row.is_dir))
            .collect();
        let [(folder_id, true), (_, false)] = rows.as_slice() else {
            panic!("expected separate directory and file rows before exclusion: {rows:?}");
        };
        tab.sel.pane = 0;
        tab.sel.set(*folder_id);
        let mut events = Vec::new();
        let _scan = tab.update(Message::Exclude, &mut shared, &mut events);
        finish_scan(&mut tab);
        assert_eq!(tab.exclusions, [vec![String::from("pack")]]);
        assert!(tab.search_names().contains(&"keep.txt".into()));

        let remaining: Vec<_> = tab
            .visible_ids
            .iter()
            .copied()
            .filter(|&id| {
                tab.tree
                    .row(id)
                    .is_some_and(|row| row.paths[0] == folder || row.paths[1] == file)
            })
            .collect();
        // Keep the runner held even if a remaining row queues a delete.
        tab.op_running = true;
        for &id in &remaining {
            tab.sel.set(id);
            let task = tab.update(Message::Delete, &mut shared, &mut events);
            assert_eq!(task.units(), 0);
        }
        assert!(tab.op_running);
        assert_eq!(
            std::fs::read_to_string(folder.join("hidden.txt")).unwrap(),
            "directory contents"
        );
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            "file in the other pane"
        );
        assert!(
            tab.ops.is_empty(),
            "an excluded directory must not be queued for deletion from the surviving file row"
        );
        assert!(
            remaining.is_empty(),
            "all rows with the excluded key must be hidden"
        );
    }

    #[test]
    fn mixed_kind_exclusion_blocks_operations_through_a_case_alias() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tab, mut shared, folder, file) = mixed_kind_rows_fixture(dir.path(), "Pack");
        let left = folder.parent().unwrap();
        let alias = left.join("pack");
        let aliases_directory = alias.is_dir();
        let mut events = Vec::new();
        tab.sel.set(row_of(&tab, &["Pack"]));
        let _ = tab.update(Message::Exclude, &mut shared, &mut events);
        finish_scan(&mut tab);
        assert_eq!(tab.exclusions, [exclusion_key(&["Pack"])]);
        assert!(tab.search_names().contains(&"keep.txt".into()));

        let surviving = row_of(&tab, &["pack"]);
        let row = tab.tree.row(surviving).unwrap();
        assert!(!row.is_dir);
        assert_eq!(row.paths[1], file);
        assert!(row.status.panes[1].exists);
        let left_exists = row.status.panes[0].exists;
        let left_state = row.status.panes[0].state;
        assert!(tab.ops.is_empty());
        // Observe queue admission only. Do not execute Copy or Delete.
        tab.op_running = true;
        tab.sel.set(surviving);
        let blocked = [
            (0, Message::Delete),
            (0, Message::Copy(1)),
            (1, Message::Copy(-1)),
        ]
        .map(|(pane, message)| {
            tab.sel.pane = pane;
            let task = tab.update(message, &mut shared, &mut events);
            assert_eq!(task.units(), 0);
            std::mem::take(&mut tab.ops).len()
        });
        assert_eq!(
            (left_exists, left_state, blocked),
            (
                false,
                State::NonExist,
                [0, 0, usize::from(!aliases_directory)]
            ),
            "the surviving file must not admit operations through an excluded alias"
        );
        assert!(events.is_empty());

        let task = tab.update(Message::Delete, &mut shared, &mut events);
        assert_eq!(task.units(), 0);
        assert!(
            matches!(tab.ops.pop_front(), Some(Op::Delete { path, permanently: false, .. }) if path == file)
        );
        assert!(tab.ops.is_empty());
        assert!(events.is_empty());

        tab.sel.set(row_of(&tab, &["keep.txt"]));
        let task = tab.update(Message::Copy(-1), &mut shared, &mut events);
        assert_eq!(task.units(), 0);
        assert!(
            matches!(tab.ops.pop_front(), Some(Op::Copy { dst, replace: false, .. }) if dst == left.join("keep.txt"))
        );
        assert!(tab.ops.is_empty());
        assert!(events.is_empty());
        assert!(tab.op_running);
    }

    #[test]
    fn browsing_a_pane_clears_the_tab_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tab, roots) = two_folder_fixture(dir.path());
        let mut shared = Shared::for_test();
        let replacement = dir.path().join("replacement");
        std::fs::create_dir(&replacement).unwrap();
        std::fs::write(roots[1].join("noise.txt"), "old folder").unwrap();
        std::fs::write(replacement.join("noise.txt"), "replacement folder").unwrap();
        tab.exclusions = vec![exclusion_key(&["noise.txt"])];
        tab.rebuild_comparison(&shared.settings);
        let mut events = Vec::new();
        assert_eq!(
            tab.update(Message::Refresh, &mut shared, &mut events)
                .units(),
            1
        );
        finish_scan(&mut tab);
        assert!(!tab.search_names().contains(&"noise.txt".into()));

        let scan = tab.update(
            Message::Browsed(1, Some(replacement.clone())),
            &mut shared,
            &mut events,
        );
        assert_eq!(scan.units(), 1);
        assert_eq!(tab.roots[1], replacement);
        assert!(
            tab.exclusions.is_empty(),
            "changing a pane's folder clears them (S10)"
        );
        finish_scan(&mut tab);
        assert!(
            tab.search_names().contains(&"noise.txt".into()),
            "the first scan must show the previously excluded name in the new folder (S10)"
        );
    }

    #[test]
    fn browsing_without_exclusions_shows_the_new_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tab, roots) = two_folder_fixture(dir.path());
        let mut shared = Shared::for_test();
        let replacement = dir.path().join("replacement");
        std::fs::create_dir(&replacement).unwrap();
        std::fs::write(roots[1].join("old.txt"), "old folder").unwrap();
        std::fs::write(replacement.join("new.txt"), "replacement folder").unwrap();
        let mut events = Vec::new();
        let scan = tab.update(
            Message::Browsed(1, Some(replacement.clone())),
            &mut shared,
            &mut events,
        );
        assert_eq!(scan.units(), 1);
        assert_eq!(tab.roots[1], replacement);
        finish_scan(&mut tab);
        let names = tab.search_names();
        assert!(names.contains(&"new.txt".into()));
        assert!(!names.contains(&"old.txt".into()));
        assert!(tab.exclusions.is_empty());
    }

    #[test]
    fn opening_an_archive_clears_the_tab_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tab, roots) = two_folder_fixture(dir.path());
        tab.exclusions = vec![exclusion_key(&["skip"])];
        let _ = tab.open_archive(0);
        assert!(
            tab.exclusions.is_empty(),
            "opening an archive clears them (S10)"
        );
        assert_eq!(tab.shown_path(0), roots[0]);
    }
}

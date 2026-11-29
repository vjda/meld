//! Folder comparison
//!
//! The GUI-free logic of `meld/dirdiff.py`: comparing files
//! ([`files_same`]), listing folders in parallel with case-insensitive
//! and Unicode-normalised matching
//! ([`FolderComparison::scan_dir_cancellable`]), computing row states
//! ([`FolderComparison::row_status`]) and status filtering. Scans are
//! synchronous; run them on a background task.
//!
//! [`FolderComparison::walk`] is a depth-first iterator over every
//! folder level, matching the order of Meld's incremental scan.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use unicode_normalization::UnicodeNormalization;

use crate::filters::{ByteRegex, FilterEntry};
use crate::misc::apply_byte_filters;
use crate::state::State;

/// Block size used for comparing file contents
pub const CHUNK_SIZE: usize = 4096;

/// Files larger than this aren't read into memory for text-filtered
/// comparisons; they give [`FileComparison::DodgySame`] or
/// [`FileComparison::DodgyDifferent`] instead (Python's `MemoryError`
/// fallback)
pub const MAX_FILTERED_FILE_SIZE: u64 = 256 * 1024 * 1024;

/// The result of comparing a set of files
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FileComparison {
    /// The files are the same
    Same,
    /// The files are identical only after filtering
    SameFiltered,
    /// The files are superficially the same (type, size, mtime)
    DodgySame,
    /// The files are superficially different
    DodgyDifferent,
    /// The files are different
    Different,
    /// There was a problem reading one or more of the files
    FileError,
}

/// Options for comparing file contents
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CompareArgs {
    /// `folder-shallow-comparison`: compare only size and mtime
    pub shallow_comparison: bool,
    /// `folder-time-resolution`: mtime granularity in nanoseconds for
    /// shallow comparisons; -1 ignores timestamps
    pub time_resolution_ns: i64,
    /// `ignore-blank-lines`
    pub ignore_blank_lines: bool,
    /// `folder-filter-text`: apply text filters (and ignore newline
    /// differences) when comparing contents
    pub apply_text_filters: bool,
}

impl Default for CompareArgs {
    fn default() -> Self {
        CompareArgs {
            shallow_comparison: false,
            time_resolution_ns: 100,
            ignore_blank_lines: false,
            apply_text_filters: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum FileKind {
    Dir,
    Regular,
    Other,
}

/// Type, size and mtime of a file; `StatItem`
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct StatItem {
    kind: FileKind,
    size: u64,
    /// Nanoseconds since the epoch
    mtime_ns: i128,
}

impl StatItem {
    fn from_metadata(meta: &fs::Metadata) -> StatItem {
        let kind = if meta.is_dir() {
            FileKind::Dir
        } else if meta.is_file() {
            FileKind::Regular
        } else {
            FileKind::Other
        };
        let mtime_ns = meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128;
        StatItem {
            kind,
            size: meta.size(),
            mtime_ns,
        }
    }

    fn shallow_equal(&self, other: &StatItem, time_resolution_ns: i64) -> bool {
        if self.size != other.size {
            return false;
        }
        // Check for the ignore-timestamp configuration first
        if time_resolution_ns == -1 {
            return true;
        }
        // 2 seconds is our current accuracy threshold (for VFAT)
        if (self.mtime_ns - other.mtime_ns).abs() > 2_000_000_000 {
            return false;
        }
        let resolution = i128::from(time_resolution_ns.max(1));
        self.mtime_ns.div_euclid(resolution) == other.mtime_ns.div_euclid(resolution)
    }
}

type CacheKey = (Vec<PathBuf>, bool, Vec<String>, bool);
type CacheMap = HashMap<CacheKey, (Vec<StatItem>, FileComparison)>;

/// A cache of [`files_same`] results, invalidated by file stats
#[derive(Clone, Debug, Default)]
pub struct ComparisonCache {
    inner: Arc<Mutex<CacheMap>>,
}

impl ComparisonCache {
    /// An empty cache
    pub fn new() -> ComparisonCache {
        ComparisonCache::default()
    }

    /// Forget all cached results
    pub fn clear(&self) {
        if let Ok(mut map) = self.inner.lock() {
            map.clear();
        }
    }
}

/// Split bytes like Python's `bytes.splitlines()` (`\n`, `\r\n`, `\r`)
fn bytes_splitlines(text: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < text.len() {
        match text[i] {
            b'\n' => {
                lines.push(&text[start..i]);
                start = i + 1;
            }
            b'\r' => {
                lines.push(&text[start..i]);
                if text.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Remove blank lines from text, normalising line endings to `\n`
pub fn remove_blank_lines(text: &[u8]) -> Vec<u8> {
    bytes_splitlines(text)
        .into_iter()
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(&b"\n"[..])
}

fn normalize(content: &[u8], ignore_blank_lines: bool, regexes: &[&ByteRegex]) -> Vec<u8> {
    // For probable text files, discard newline differences to match
    let mut content = if ignore_blank_lines {
        remove_blank_lines(content)
    } else {
        bytes_splitlines(content).join(&b"\n"[..])
    };
    if !regexes.is_empty() {
        // Filters matching across lines can't be applied; compare the
        // unfiltered text instead
        if let Ok(filtered) = apply_byte_filters(&content, regexes.iter().copied()) {
            content = filtered;
        }
        if ignore_blank_lines {
            // Applying text filters may have made more lines blank
            content = remove_blank_lines(&content);
        }
    }
    content
}

/// Compare the contents of same-size files chunk by chunk
fn contents_same(files: &[PathBuf]) -> io::Result<bool> {
    let mut handles = files
        .iter()
        .map(File::open)
        .collect::<io::Result<Vec<_>>>()?;
    let mut first = vec![0u8; CHUNK_SIZE * 4];
    let mut other = vec![0u8; CHUNK_SIZE * 4];
    loop {
        let n = read_full(&mut handles[0], &mut first)?;
        for handle in &mut handles[1..] {
            let m = read_full(handle, &mut other[..n.max(1)])?;
            if m != n || first[..n] != other[..n] {
                return Ok(false);
            }
        }
        if n == 0 {
            return Ok(true);
        }
    }
}

fn read_full(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

fn looks_binary(path: &Path) -> io::Result<bool> {
    let mut buf = vec![0u8; CHUNK_SIZE];
    let n = read_full(&mut File::open(path)?, &mut buf)?;
    Ok(buf[..n].contains(&0))
}

fn files_same_uncached(
    files: &[PathBuf],
    stats: &[StatItem],
    regexes: &[&ByteRegex],
    args: &CompareArgs,
    need_contents: bool,
) -> io::Result<FileComparison> {
    let same_size = stats.windows(2).all(|w| w[0].size == w[1].size);
    let mut result = if same_size {
        if contents_same(files)? {
            FileComparison::Same
        } else {
            FileComparison::Different
        }
    } else {
        FileComparison::Different
    };

    if result == FileComparison::Different && need_contents {
        let mut is_bin = false;
        for file in files {
            is_bin |= looks_binary(file)?;
        }
        if !is_bin {
            if stats.iter().any(|s| s.size > MAX_FILTERED_FILE_SIZE) {
                // Files are too large; we can't apply filters
                let all_same = stats.windows(2).all(|w| w[0] == w[1]);
                return Ok(if all_same {
                    FileComparison::DodgySame
                } else {
                    FileComparison::DodgyDifferent
                });
            }
            let mut normalized = Vec::with_capacity(files.len());
            for file in files {
                normalized.push(normalize(
                    &fs::read(file)?,
                    args.ignore_blank_lines,
                    regexes,
                ));
            }
            let all_same = normalized.windows(2).all(|w| w[0] == w[1]);
            result = if all_same {
                FileComparison::SameFiltered
            } else {
                FileComparison::Different
            };
        }
    }
    Ok(result)
}

/// Determine whether a list of files are the same; `_files_same()`
///
/// Folders are all the same; a folder and a file, or anything that
/// isn't a regular file, are different. With `shallow_comparison` only
/// size and mtime are compared. Otherwise contents are compared chunk
/// by chunk and, if they differ and text filtering or blank line
/// trimming is enabled, compared again after normalising line endings,
/// removing blank lines and applying `regexes` (unless a file looks
/// binary). Results are cached in `cache`, if given, until a file's
/// stats change.
pub fn files_same<P: AsRef<Path>>(
    files: &[P],
    regexes: &[&ByteRegex],
    args: &CompareArgs,
    cache: Option<&ComparisonCache>,
) -> FileComparison {
    let files: Vec<PathBuf> = files.iter().map(|f| f.as_ref().to_path_buf()).collect();
    if files.windows(2).all(|w| w[0] == w[1]) {
        return FileComparison::Same;
    }

    let mut stats = Vec::with_capacity(files.len());
    for file in &files {
        match fs::metadata(file) {
            Ok(meta) => stats.push(StatItem::from_metadata(&meta)),
            Err(_) => return FileComparison::FileError,
        }
    }

    let need_contents = args.ignore_blank_lines || args.apply_text_filters;
    let regexes: &[&ByteRegex] = if args.apply_text_filters {
        regexes
    } else {
        &[]
    };

    // If all entries are directories, they are considered to be the same
    if stats.iter().all(|s| s.kind == FileKind::Dir) {
        return FileComparison::Same;
    }
    // If any entries are not regular files, consider them different
    if !stats.iter().all(|s| s.kind == FileKind::Regular) {
        return FileComparison::Different;
    }

    // Compare files superficially if the options tells us to
    if args.shallow_comparison {
        let same = stats[1..]
            .iter()
            .all(|s| s.shallow_equal(&stats[0], args.time_resolution_ns));
        return if same {
            FileComparison::DodgySame
        } else {
            FileComparison::Different
        };
    }

    // If there are no text filters, unequal sizes imply a difference
    let same_size = stats.windows(2).all(|w| w[0].size == w[1].size);
    if !need_contents && !same_size {
        return FileComparison::Different;
    }

    let key: CacheKey = (
        files.clone(),
        need_contents,
        regexes.iter().map(|r| r.as_str().to_string()).collect(),
        args.ignore_blank_lines,
    );
    if let Some(cache) = cache
        && let Ok(map) = cache.inner.lock()
        && let Some((cached_stats, result)) = map.get(&key)
        && *cached_stats == stats
    {
        return *result;
    }

    match files_same_uncached(&files, &stats, regexes, args, need_contents) {
        Ok(result) => {
            if let Some(cache) = cache
                && let Ok(mut map) = cache.inner.lock()
            {
                map.insert(key, (stats, result));
            }
            result
        }
        // Don't cache generic errors as results
        Err(_) => FileComparison::FileError,
    }
}

/// Which row states are shown; the `folder-status-filters` setting
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StatusFilters {
    /// `"normal"`: identical rows (normal and no-change states)
    pub normal: bool,
    /// `"new"`: rows missing from some panes
    pub new: bool,
    /// `"modified"`: rows that differ
    pub modified: bool,
}

impl Default for StatusFilters {
    fn default() -> Self {
        StatusFilters {
            normal: true,
            new: true,
            modified: true,
        }
    }
}

impl StatusFilters {
    /// Parse the setting's strings; unknown names are ignored
    pub fn from_names<S: AsRef<str>>(names: &[S]) -> StatusFilters {
        let has = |n: &str| names.iter().any(|s| s.as_ref() == n);
        StatusFilters {
            normal: has("normal"),
            new: has("new"),
            modified: has("modified"),
        }
    }

    /// The setting's strings
    pub fn names(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.normal {
            names.push("normal");
        }
        if self.modified {
            names.push("modified");
        }
        if self.new {
            names.push("new");
        }
        names
    }

    /// Whether rows in this state are shown
    pub fn shows(&self, state: State) -> bool {
        match state {
            State::Normal | State::NoChange => self.normal,
            State::New => self.new,
            State::Modified => self.modified,
            _ => false,
        }
    }
}

/// Options for a folder comparison
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderOptions {
    /// Match names case-insensitively
    pub ignore_case: bool,
    /// Match names after Unicode NFC normalisation
    pub normalize_encoding: bool,
    /// `folder-ignore-symlinks`: skip symbolic links entirely
    pub ignore_symlinks: bool,
    /// How file contents are compared
    pub compare: CompareArgs,
    /// Which states are shown
    pub status_filters: StatusFilters,
    /// Row keys hidden in every pane: names from the compared roots
    /// down, matched exactly against the first pane's spelling
    pub excluded: Vec<Vec<String>>,
}

impl FolderOptions {
    /// The key used to match a filename across panes, not a stored row key.
    pub fn name_key(&self, name: &str) -> String {
        let mut key = if self.ignore_case {
            name.to_lowercase()
        } else {
            name.to_string()
        };
        if self.normalize_encoding {
            // NFC or NFD would work; this is for matching only
            key = key.nfc().collect();
        }
        key
    }

    /// Whether a row key is excluded; names match exactly
    ///
    /// The empty key names the root row, which is never excluded (S3)
    pub fn is_excluded(&self, key: &[String]) -> bool {
        !key.is_empty() && self.excluded.iter().any(|e| e.as_slice() == key)
    }

    /// The stored exclusions in the form a [`Walk`] matches them: every
    /// key once, in stored order, and no empty key
    ///
    /// A key stored twice would otherwise be matched by one row and
    /// still be reported stale, because each row removes one copy only
    fn normalized_excluded(excluded: &[Vec<String>]) -> Vec<Vec<String>> {
        let mut seen: HashSet<&[String]> = HashSet::new();
        excluded
            .iter()
            .filter(|key| !key.is_empty())
            .filter(|key| seen.insert(key.as_slice()))
            .cloned()
            .collect()
    }
}

/// Identity of the entry at a path, without following a final symlink.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryIdentity {
    device: u64,
    inode: u64,
    kind: fs::FileType,
}

impl EntryIdentity {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            kind: meta.file_type(),
        }
    }

    pub fn is_dir(self) -> bool {
        self.kind.is_dir()
    }

    /// Compare the entry itself. This does not make later pathname operations atomic.
    pub fn matches(self, path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| Self::from_metadata(&meta) == self)
    }
}

/// One pane's details for a row
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneStatus {
    /// The pane's state: the row's state, or [`State::NonExist`]
    pub state: State,
    /// Whether the path exists (following symlinks)
    pub exists: bool,
    /// Whether the path is a folder (following symlinks)
    pub is_dir: bool,
    /// Size in bytes, if the path exists
    pub size: Option<u64>,
    /// Modification time, if the path exists
    pub mtime: Option<SystemTime>,
    /// `st_mode` (type and permission bits), if the path exists
    pub mode: Option<u32>,
    /// Identity from the no-follow metadata, if available.
    pub identity: Option<EntryIdentity>,
    /// The link target if the path is a symlink (shown as
    /// "name ⟶ target")
    pub symlink_target: Option<PathBuf>,
}

/// The state of a comparison row; `_update_item_state()`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowStatus {
    /// The state of every pane where the path exists
    pub state: State,
    /// Per-pane details
    pub panes: Vec<PaneStatus>,
    /// Whether the row counts as a difference (not normal/no-change)
    pub different: bool,
}

/// A row in a folder comparison
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// The entry's name in each pane; panes without the entry use the
    /// name from another pane
    pub names: Vec<String>,
    /// The entry's path in each pane
    pub paths: Vec<PathBuf>,
    /// Whether this is a folder row (listed as a folder in some pane)
    pub is_dir: bool,
    /// The row's state
    pub status: RowStatus,
}

/// A problem listing a folder, shown as an error row in a pane
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanError {
    /// The pane the error belongs to
    pub pane: usize,
    /// The error message
    pub message: String,
}

/// A file whose name was hidden by another (e.g., `A` and `a` in a
/// case-insensitive comparison)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShadowedEntry {
    /// The pane
    pub pane: usize,
    /// The folder containing both entries
    pub root: PathBuf,
    /// The hidden entry
    pub hidden: String,
    /// The entry hiding it
    pub by: String,
}

/// A file name problem found while scanning
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NameIssue {
    /// The pane
    pub pane: usize,
    /// The folder containing the entry
    pub root: PathBuf,
    /// The (printable) entry name
    pub name: String,
}

/// What to do with a scanned folder's row
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanOutcome {
    /// The folder has child rows (or error rows)
    Entries,
    /// The folder is empty, or filtered to be empty; show an "empty
    /// folder" placeholder row
    Empty,
    /// The folder is filtered to be empty and the status filters hide
    /// identical rows; remove its row, and then any ancestors left
    /// without children (except the root, which gets a placeholder)
    Prune,
}

/// The result of listing one folder level in every pane
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirScan {
    /// The folder's path in each pane
    pub roots: Vec<PathBuf>,
    /// Child rows: folders first, then files, each sorted by name
    pub children: Vec<Row>,
    /// Errors to show as error rows under this folder
    pub errors: Vec<ScanError>,
    /// Entries with names that aren't valid UTF-8 (skipped)
    pub invalid_filenames: Vec<NameIssue>,
    /// Entries hidden by case-insensitive or normalised matching
    pub shadowed: Vec<ShadowedEntry>,
    /// Entries that differ from another only in surrounding whitespace
    pub whitespace: Vec<NameIssue>,
    /// What to do with the folder's row
    pub outcome: ScanOutcome,
    /// Whether any child differs or an error occurred; Meld expands
    /// such rows
    pub differences: bool,
}

/// Symlinks already followed during a scan, so that each is followed
/// only once (which also stops symlink loops)
#[derive(Clone, Debug, Default)]
pub struct SymlinkTracker {
    followed: HashSet<(u64, u64)>,
}

/// Multi-pane listing with canonicalised matching and error detection
struct CanonicalListing<'a> {
    n: usize,
    options: &'a FolderOptions,
    index: HashMap<String, usize>,
    items: Vec<Vec<Option<String>>>,
    stripped_items: HashMap<String, String>,
    errors: Vec<(usize, String, String)>,
    whitespace: Vec<(usize, String)>,
}

impl<'a> CanonicalListing<'a> {
    fn new(n: usize, options: &'a FolderOptions) -> Self {
        CanonicalListing {
            n,
            options,
            index: HashMap::new(),
            items: Vec::new(),
            stripped_items: HashMap::new(),
            errors: Vec::new(),
            whitespace: Vec::new(),
        }
    }

    fn add(&mut self, pane: usize, item: &str) {
        let ci = self.options.name_key(item);
        let idx = *self.index.entry(ci.clone()).or_insert_with(|| {
            self.items.push(vec![None; self.n]);
            self.items.len() - 1
        });
        match &self.items[idx][pane] {
            None => self.items[idx][pane] = Some(item.to_string()),
            Some(existing) => self.errors.push((pane, item.to_string(), existing.clone())),
        }

        let stripped = ci.trim().to_string();
        match self.stripped_items.get(&stripped) {
            // An existing stripped item with a different unstripped
            // value is a case of misleading whitespace
            Some(existing) if *existing != ci => self.whitespace.push((pane, item.to_string())),
            Some(_) => {}
            None => {
                self.stripped_items.insert(stripped, ci);
            }
        }
    }

    fn get(&self) -> Vec<Vec<String>> {
        let mut out: Vec<Vec<String>> = self
            .items
            .iter()
            .map(|seq| {
                let fill = seq
                    .iter()
                    .flatten()
                    .find(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_default();
                seq.iter()
                    .map(|s| {
                        s.clone()
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| fill.clone())
                    })
                    .collect()
            })
            .collect();
        out.sort();
        out
    }
}

/// Render invalid UTF-8 like Python's "backslashreplace" handler
fn printable_name(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        for b in chunk.invalid() {
            out.push_str(&format!("\\x{b:02x}"));
        }
    }
    out
}

fn io_message(err: &io::Error) -> String {
    // Python shows strerror, without the "(os error N)" suffix
    let text = err.to_string();
    match text.find(" (os error") {
        Some(i) => text[..i].to_string(),
        None => text,
    }
}

fn system_time(meta: &fs::Metadata) -> SystemTime {
    let secs = meta.mtime();
    let nanos = meta.mtime_nsec().clamp(0, 999_999_999) as u32;
    if secs >= 0 {
        UNIX_EPOCH + std::time::Duration::new(secs as u64, nanos)
    } else {
        UNIX_EPOCH - std::time::Duration::from_secs(secs.unsigned_abs())
            + std::time::Duration::from_nanos(nanos.into())
    }
}

/// A folder comparison: options, filters and a result cache
///
/// Cloning is cheap and shares the cache, so a clone can be moved to a
/// background thread.
#[derive(Clone, Debug)]
pub struct FolderComparison {
    /// Comparison options
    pub options: FolderOptions,
    /// Filename filters; active ones hide matching entries
    pub name_filters: Vec<FilterEntry>,
    /// Text filters; active ones apply to content comparisons
    pub text_filters: Vec<FilterEntry>,
    cache: ComparisonCache,
}

impl FolderComparison {
    /// A comparison with the given options and filters
    pub fn new(
        options: FolderOptions,
        name_filters: Vec<FilterEntry>,
        text_filters: Vec<FilterEntry>,
    ) -> Self {
        FolderComparison {
            options,
            name_filters,
            text_filters,
            cache: ComparisonCache::new(),
        }
    }

    /// The shared comparison cache
    pub fn cache(&self) -> &ComparisonCache {
        &self.cache
    }

    fn regexes(&self) -> Vec<&ByteRegex> {
        self.text_filters
            .iter()
            .filter(|f| f.active)
            .filter_map(FilterEntry::byte_regex)
            .collect()
    }

    /// Compare files with this comparison's options, filters and cache
    pub fn compare<P: AsRef<Path>>(&self, files: &[P]) -> FileComparison {
        files_same(
            files,
            &self.regexes(),
            &self.options.compare,
            Some(&self.cache),
        )
    }

    /// Whether a name is hidden by an active filename filter
    pub fn is_filtered_name(&self, name: &str) -> bool {
        self.name_filters
            .iter()
            .any(|f| f.active && f.is_valid() && f.matches_name(name))
    }

    /// The top-level row for the compared folders
    pub fn root_row(&self, roots: &[PathBuf]) -> Row {
        let names = roots
            .iter()
            .map(|r| {
                let canonical = crate::iohelpers::canonicalize_lexically(r);
                canonical
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| canonical.to_string_lossy().into_owned())
            })
            .collect();
        Row {
            names,
            paths: roots.to_vec(),
            is_dir: true,
            status: self.row_status(roots),
        }
    }

    /// Compute a row's state from the files on disk
    pub fn row_status(&self, files: &[PathBuf]) -> RowStatus {
        let stats: Vec<Option<fs::Metadata>> = files.iter().map(|f| fs::metadata(f).ok()).collect();
        let lstats: Vec<Option<fs::Metadata>> =
            files.iter().map(|f| fs::symlink_metadata(f).ok()).collect();

        let (all_same, all_present_same) = if stats.iter().all(Option::is_some) {
            let result = self.compare(files);
            (result, result)
        } else {
            let present: Vec<&PathBuf> = files
                .iter()
                .zip(&stats)
                .filter(|(_, s)| {
                    s.as_ref()
                        .is_some_and(|m| m.mtime() != 0 || m.mtime_nsec() != 0)
                })
                .map(|(f, _)| f)
                .collect();
            (FileComparison::Different, self.compare(&present))
        };

        use FileComparison::*;
        let state = if matches!(all_same, Same | DodgySame) {
            State::Normal
        } else if all_same == SameFiltered {
            State::NoChange
        } else if matches!(all_present_same, Same | SameFiltered | DodgySame) {
            State::New
        } else if all_same == FileError || all_present_same == FileError {
            State::Error
        } else {
            State::Modified
        };
        let different = !matches!(state, State::Normal | State::NoChange);

        let any_dir = stats.iter().flatten().any(fs::Metadata::is_dir);
        let panes = files
            .iter()
            .zip(stats.iter().zip(&lstats))
            .map(|(file, (stat, lstat))| {
                let identity = lstat.as_ref().map(EntryIdentity::from_metadata);
                let symlink_target = lstat
                    .as_ref()
                    .filter(|m| m.file_type().is_symlink())
                    .and_then(|_| fs::read_link(file).ok());
                match stat {
                    Some(meta) => PaneStatus {
                        state,
                        exists: true,
                        is_dir: meta.is_dir(),
                        size: Some(meta.size()),
                        mtime: Some(system_time(meta)),
                        mode: Some(meta.mode()),
                        identity,
                        symlink_target,
                    },
                    None => PaneStatus {
                        state: State::NonExist,
                        exists: false,
                        is_dir: any_dir,
                        size: None,
                        mtime: None,
                        mode: None,
                        identity,
                        symlink_target,
                    },
                }
            })
            .collect();

        RowStatus {
            state,
            panes,
            different,
        }
    }

    /// The states of an entry for status filtering; `_filter_on_state()`
    ///
    /// Returns whether the row should be listed: its states match the
    /// status filters, or it is a folder in every pane where it exists
    /// (such folders are pruned later if they end up empty).
    fn passes_status_filters(&self, files: &[PathBuf]) -> bool {
        let present: Vec<&PathBuf> = files.iter().filter(|f| f.exists()).collect();
        let states: &[State] = if present.len() == files.len() {
            match self.compare(files) {
                FileComparison::Same | FileComparison::DodgySame => &[State::Normal],
                FileComparison::SameFiltered => &[State::NoChange],
                _ => &[State::Modified],
            }
        } else if present.len() > 1 {
            // In a three-way comparison, files in panes 1 and 2 can
            // differ with no file in pane 3: both modified and new
            match self.compare(&present) {
                FileComparison::Same | FileComparison::DodgySame | FileComparison::SameFiltered => {
                    &[State::New]
                }
                _ => &[State::New, State::Modified],
            }
        } else {
            &[State::New]
        };
        let checked: Vec<&PathBuf> = if present.len() > 1 && present.len() < files.len() {
            present
        } else {
            files.iter().collect()
        };
        let all_folders = checked.iter().all(|f| f.is_dir());
        let filters = self.options.status_filters;
        states.iter().any(|s| filters.shows(*s)) || all_folders
    }

    /// [`scan_dir_cancellable`](Self::scan_dir_cancellable) without a
    /// cancel flag
    #[cfg(test)]
    pub fn scan_dir(&self, roots: &[PathBuf], symlinks: &mut SymlinkTracker) -> DirScan {
        self.scan_dir_cancellable(roots, symlinks, None)
            .unwrap_or_else(|| unreachable!("scans without a cancel flag finish"))
    }

    /// List one folder level in every pane, giving up, returning `None`,
    /// as soon as `cancel` is set; it is checked between folder entries
    /// and between file comparisons.
    ///
    /// `roots` are the folder's paths in each pane (some may not exist).
    /// `symlinks` tracks followed symlinks across a scan; pass a fresh
    /// tracker when expanding a single row.
    ///
    /// The folders are treated as the comparison's top level, so only
    /// exclusions one key deep can match; use [`walk`](Self::walk) for
    /// exclusions at every depth.
    pub fn scan_dir_cancellable(
        &self,
        roots: &[PathBuf],
        symlinks: &mut SymlinkTracker,
        cancel: Option<&AtomicBool>,
    ) -> Option<DirScan> {
        self.scan_level(roots, symlinks, cancel, &[])
            .map(|level| level.scan)
    }

    /// Scan one folder level whose row key is `key`, also deciding the
    /// excluded keys one name below that key
    fn scan_level(
        &self,
        roots: &[PathBuf],
        symlinks: &mut SymlinkTracker,
        cancel: Option<&AtomicBool>,
        key: &[String],
    ) -> Option<LevelScan> {
        let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
        let n = roots.len();
        let mut errors = Vec::new();
        let mut invalid_filenames = Vec::new();
        let mut differences = false;
        let mut dirs = CanonicalListing::new(n, &self.options);
        let mut files = CanonicalListing::new(n, &self.options);
        // Entries a pane lists but this scan skips for a filter or policy
        // reason. They exist, so an exclusion of that name is not stale,
        // but they give no row, so keys below them stay undecided
        let mut skipped: Vec<String> = Vec::new();
        // A pane that fails to list the folder, or fails to read one of
        // its entries, leaves names this level cannot determine, so a key
        // one name below it is undecided, not stale
        let mut partial = false;

        for (pane, root) in roots.iter().enumerate() {
            if !root.is_dir() {
                continue;
            }
            let entries = match fs::read_dir(root) {
                Ok(entries) => entries,
                Err(err) => {
                    errors.push(ScanError {
                        pane,
                        message: io_message(&err),
                    });
                    differences = true;
                    partial = true;
                    continue;
                }
            };
            for entry in entries {
                if cancelled() {
                    return None;
                }
                let Ok(entry) = entry else {
                    partial = true;
                    continue;
                };
                let os_name = entry.file_name();
                let Some(name) = os_name.to_str() else {
                    use std::os::unix::ffi::OsStrExt;
                    invalid_filenames.push(NameIssue {
                        pane,
                        root: root.clone(),
                        name: printable_name(os_name.as_bytes()),
                    });
                    continue;
                };
                if self.is_filtered_name(name) {
                    skipped.push(name.to_string());
                    continue;
                }
                let path = root.join(name);
                let meta = match fs::symlink_metadata(&path) {
                    Ok(meta) => meta,
                    // Covers certain unreadable symlink cases; see bgo#585895
                    Err(err) => {
                        errors.push(ScanError {
                            pane,
                            message: format!("{name}: {}", io_message(&err)),
                        });
                        skipped.push(name.to_string());
                        continue;
                    }
                };
                let file_type = meta.file_type();
                if file_type.is_symlink() {
                    if self.options.ignore_symlinks {
                        skipped.push(name.to_string());
                        continue;
                    }
                    if !symlinks.followed.insert((meta.dev(), meta.ino())) {
                        skipped.push(name.to_string());
                        continue;
                    }
                    match fs::metadata(&path) {
                        Ok(target) if target.is_file() => files.add(pane, name),
                        Ok(target) if target.is_dir() => dirs.add(pane, name),
                        Ok(_) => skipped.push(name.to_string()),
                        Err(err) => {
                            let message = if err.kind() == io::ErrorKind::NotFound {
                                format!("{name}: Dangling symlink")
                            } else {
                                format!("{name}: {}", io_message(&err))
                            };
                            errors.push(ScanError { pane, message });
                            differences = true;
                            // The symlink entry itself exists, so its key
                            // is not stale and a key below it is undecided
                            skipped.push(name.to_string());
                        }
                    }
                } else if file_type.is_file() {
                    files.add(pane, name);
                } else if file_type.is_dir() {
                    dirs.add(pane, name);
                } else {
                    // Other file types (devices, sockets, ...) are ignored
                    skipped.push(name.to_string());
                }
            }
        }

        let shadowed = dirs
            .errors
            .iter()
            .chain(&files.errors)
            .map(|(pane, hidden, by)| ShadowedEntry {
                pane: *pane,
                root: roots[*pane].clone(),
                hidden: hidden.clone(),
                by: by.clone(),
            })
            .collect();
        let whitespace = dirs
            .whitespace
            .iter()
            .chain(&files.whitespace)
            .map(|(pane, name)| NameIssue {
                pane: *pane,
                root: roots[*pane].clone(),
                name: name.clone(),
            })
            .collect();

        let join = |names: &[String]| -> Vec<PathBuf> {
            roots.iter().zip(names).map(|(r, n)| r.join(n)).collect()
        };
        // Keep each matching key active across both the directory and file groups.
        let level = key.len();
        let mut excluded_here: Vec<_> = self
            .options
            .excluded
            .iter()
            .filter(|e| e.len() == level + 1 && e[..level] == *key)
            .map(|e| (e, false))
            .collect();
        let mut children = Vec::new();
        let mut filtered = Vec::new();
        for (names, is_dir) in dirs
            .get()
            .into_iter()
            .map(|n| (n, true))
            .chain(files.get().into_iter().map(|n| (n, false)))
        {
            if cancelled() {
                return None;
            }
            // Record presence without consuming the exclusion: another group can share this key.
            if let Some((_, matched)) = excluded_here.iter_mut().find(|(e, _)| e[level] == names[0])
            {
                *matched = true;
                continue;
            }
            let paths = join(&names);
            if !self.passes_status_filters(&paths) {
                // Kept, so an exclusion below a hidden folder can still
                // be checked against the rows this level lists
                filtered.push(names);
                continue;
            }
            let status = self.row_status(&paths);
            differences |= status.different;
            children.push(Row {
                names,
                paths,
                is_dir,
                status,
            });
        }
        // A partial listing cannot prove absence. Filtered or skipped entries still exist.
        let stale = if partial {
            Vec::new()
        } else {
            excluded_here
                .into_iter()
                .filter(|(e, matched)| !matched && !skipped.iter().any(|name| name == &e[level]))
                .map(|(e, _)| e.clone())
                .collect()
        };

        let outcome = if !children.is_empty() {
            ScanOutcome::Entries
        } else if self.options.status_filters.normal || !roots.iter().all(|r| r.is_dir()) {
            ScanOutcome::Empty
        } else if !errors.is_empty() {
            ScanOutcome::Entries
        } else {
            ScanOutcome::Prune
        };

        Some(LevelScan {
            scan: DirScan {
                roots: roots.to_vec(),
                children,
                errors,
                invalid_filenames,
                shadowed,
                whitespace,
                outcome,
                differences,
            },
            stale,
            filtered,
            skipped,
            partial,
        })
    }

    /// Scan every folder level depth-first, in the order Meld does
    ///
    /// The iterator owns a clone of the comparison, so it can be moved
    /// to another thread.
    pub fn walk(&self, roots: &[PathBuf]) -> Walk {
        // Normalising once at the start keeps every stale and pending list
        // free of empty and repeated keys, so a key stored twice is matched
        // and reported at most once
        let mut comparison = self.clone();
        comparison.options.excluded = FolderOptions::normalized_excluded(&self.options.excluded);
        let excluded = &comparison.options.excluded;
        let pending: Vec<Vec<String>> = excluded
            .iter()
            .filter(|key| {
                // An excluded ancestor already hides every key below it
                !excluded.iter().any(|ancestor| {
                    ancestor.len() < key.len() && key[..ancestor.len()] == ancestor[..]
                })
            })
            .cloned()
            .collect();
        Walk {
            comparison,
            roots: roots.to_vec(),
            stack: vec![(Vec::new(), roots.to_vec(), Vec::new())],
            symlinks: SymlinkTracker::default(),
            cancel: None,
            stale: Vec::new(),
            pending,
            finished: false,
        }
    }

    /// [`walk`](Self::walk) that stops as soon as `cancel` is set, even
    /// in the middle of a folder: the folder being scanned is dropped
    /// and the iterator ends. [`Walk::cancelled`] tells the two endings
    /// apart.
    pub fn walk_cancellable(&self, roots: &[PathBuf], cancel: Arc<AtomicBool>) -> Walk {
        Walk {
            cancel: Some(cancel),
            ..self.walk(roots)
        }
    }
}

/// One scanned folder level, plus what it decided about exclusions
struct LevelScan {
    /// The level's scan
    scan: DirScan,
    /// Excluded keys one name below this level that it found no entry for
    stale: Vec<Vec<String>>,
    /// Per-pane canonical names of the rows the status filters hide, so
    /// exclusions below them are checked against the rows that exist
    filtered: Vec<Vec<String>>,
    /// Names of entries a pane lists but the scan skips for a filter or
    /// policy reason; such a key is not stale, and a key below the entry
    /// is undecided
    skipped: Vec<String>,
    /// Whether a pane failed to list the folder or to read one of its
    /// entries, so this level cannot decide every name below it
    partial: bool,
}

/// One scanned folder from [`Walk`]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalkItem {
    /// The folder's position: indices into each ancestor's
    /// [`DirScan::children`], empty for the root
    pub tree_path: Vec<usize>,
    /// The scan of the folder
    pub scan: DirScan,
}

/// Depth-first iterator over every folder level of a comparison
///
/// Rows are never removed by the iterator itself; apply
/// [`ScanOutcome::Prune`] in the consumer.
#[derive(Debug)]
pub struct Walk {
    comparison: FolderComparison,
    roots: Vec<PathBuf>,
    stack: Vec<(Vec<usize>, Vec<PathBuf>, Vec<String>)>,
    symlinks: SymlinkTracker,
    cancel: Option<Arc<AtomicBool>>,
    stale: Vec<Vec<String>>,
    /// Stored keys whose level the walk has not scanned yet
    pending: Vec<Vec<String>>,
    finished: bool,
}

/// Folders a [`Walk`] lists to decide its pending keys
///
/// `Missing` records a key prefix no pane has, so it is listed once.
type FoundFolders = HashMap<Vec<String>, Prefix>;

/// What a stored key prefix names across the panes
#[derive(Clone)]
enum Prefix {
    /// Every pane lists the prefix; these are its paths there
    Found(Vec<PathBuf>),
    /// A component is hidden or skipped for a filter or policy reason, so
    /// the prefix cannot be decided without listing a folder the scan
    /// hides or cannot list
    Undecided,
    /// No pane lists the prefix
    Missing,
}

/// What a stored exclusion key names
#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyState {
    /// Some pane lists every component
    Present,
    /// Some component no longer exists, or is no longer a folder
    Stale,
    /// A component is hidden or skipped for a filter or policy reason, or
    /// the folder holding it cannot be listed completely
    Undecided,
}

impl Walk {
    /// Whether the walk was cancelled through its cancel flag.
    pub fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
    }

    /// Excluded keys that no folder row matched, so the paths no longer
    /// exist.
    ///
    /// Every stored key is checked: a key below a folder the walk never
    /// reached is stale unless every component still names a row, so a
    /// path deleted outside Meld is reported. An entry a filter or a
    /// symlink policy skipped still exists, so its key is not stale; a key
    /// below such an entry is undecided and is not reported, because
    /// deciding it would list a folder the scan hides. A folder a pane
    /// cannot list, or lists only partially, leaves its children unknown,
    /// so no key below it is reported either. Keys below an
    /// excluded folder are absorbed and never reported. The list is
    /// complete once the walk has ended; a cancelled walk reports only
    /// what it checked.
    pub fn stale_exclusions(&self) -> &[Vec<String>] {
        &self.stale
    }

    /// Decide the stored keys whose level the walk never scanned, such
    /// as keys below a folder no pane has, by listing each ancestor
    /// folder from the roots down
    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let mut folders = FoundFolders::new();
        folders.insert(Vec::new(), Prefix::Found(self.roots.clone()));
        for key in std::mem::take(&mut self.pending) {
            let state = self.resolve(&key, &mut folders);
            if self.cancelled() {
                return;
            }
            if state == KeyState::Stale {
                self.stale.push(key);
            }
        }
    }

    /// What `key` names, in the canonical, first-pane spelling
    /// [`scan_level`] uses
    fn resolve(&self, key: &[String], folders: &mut FoundFolders) -> KeyState {
        let Some((name, parent)) = key.split_last() else {
            return KeyState::Stale;
        };
        match self.folder(parent, folders) {
            Prefix::Undecided => KeyState::Undecided,
            Prefix::Missing => KeyState::Stale,
            Prefix::Found(roots) => {
                let Some(level) = self.comparison.scan_level(
                    &roots,
                    &mut SymlinkTracker::default(),
                    self.cancel.as_deref(),
                    parent,
                ) else {
                    return KeyState::Undecided;
                };
                if level.scan.children.iter().any(|row| row.names[0] == *name)
                    || level.filtered.iter().any(|names| names[0] == *name)
                    || level.skipped.iter().any(|skipped| skipped == name)
                {
                    KeyState::Present
                } else if level.partial {
                    // A failed or partial listing may have held the name
                    KeyState::Undecided
                } else {
                    KeyState::Stale
                }
            }
        }
    }

    /// The paths of the folder a key prefix names in each pane, listing
    /// every ancestor level; `Missing` when no pane has that folder
    fn folder(&self, prefix: &[String], folders: &mut FoundFolders) -> Prefix {
        if let Some(found) = folders.get(prefix) {
            return found.clone();
        }
        let Some((name, parent)) = prefix.split_last() else {
            return Prefix::Missing;
        };
        let found = match self.folder(parent, folders) {
            Prefix::Found(roots) if !roots.iter().any(|r| r.is_dir()) => Prefix::Missing,
            Prefix::Found(roots) => {
                let level = self.comparison.scan_level(
                    &roots,
                    &mut SymlinkTracker::default(),
                    self.cancel.as_deref(),
                    parent,
                );
                match level {
                    // A cancelled walk decides nothing
                    None => Prefix::Undecided,
                    Some(level) => {
                        if let Some(row) =
                            level.scan.children.iter().find(|row| row.names[0] == *name)
                        {
                            Prefix::Found(row.paths.clone())
                        } else if let Some(names) =
                            level.filtered.iter().find(|names| names[0] == *name)
                        {
                            Prefix::Found(roots.iter().zip(names).map(|(r, n)| r.join(n)).collect())
                        } else if level.skipped.iter().any(|skipped| skipped == name) {
                            // Deciding this key would mean listing a folder
                            // the scan hides, so it stays undecided
                            Prefix::Undecided
                        } else if level.partial {
                            // The level could not read every name, so this
                            // one may still exist
                            Prefix::Undecided
                        } else {
                            Prefix::Missing
                        }
                    }
                }
            }
            // An undecided or missing ancestor decides its descendants
            other => other,
        };
        folders.insert(prefix.to_vec(), found.clone());
        found
    }
}

impl Iterator for Walk {
    type Item = WalkItem;

    fn next(&mut self) -> Option<WalkItem> {
        loop {
            if self.cancelled() {
                return None;
            }
            let Some((tree_path, roots, key)) = self.stack.pop() else {
                self.finish();
                return None;
            };
            // Rows whose folders have vanished are skipped
            if !roots.iter().any(|r| r.is_dir()) {
                continue;
            }
            let level = self.comparison.scan_level(
                &roots,
                &mut self.symlinks,
                self.cancel.as_deref(),
                &key,
            )?;
            let scan = level.scan;
            self.stale.extend(level.stale);
            // This level decided the keys one name below it
            let depth = key.len();
            self.pending
                .retain(|e| !(e.len() == depth + 1 && e[..depth] == key[..]));
            for (i, child) in scan.children.iter().enumerate().rev() {
                if child.is_dir {
                    let mut path = tree_path.clone();
                    path.push(i);
                    let mut child_key = key.clone();
                    child_key.push(child.names[0].clone());
                    self.stack.push((path, child.paths.clone(), child_key));
                }
            }
            return Some(WalkItem { tree_path, scan });
        }
    }
}

/// File name problems found anywhere in a scan, for Meld's tree-wide
/// warnings
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanIssues {
    /// Names that aren't valid UTF-8
    pub invalid_filenames: Vec<NameIssue>,
    /// Entries hidden by case-insensitive or normalised matching
    pub shadowed: Vec<ShadowedEntry>,
    /// Names differing only in surrounding whitespace
    pub whitespace: Vec<NameIssue>,
}

impl ScanIssues {
    /// Whether any issue was found
    pub fn is_empty(&self) -> bool {
        self.invalid_filenames.is_empty() && self.shadowed.is_empty() && self.whitespace.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::{FilterKind, default_filename_filters};

    const TEST_CHUNK: usize = 4096 * 10;

    enum Def {
        File(Vec<u8>),
        Dir(Vec<(&'static str, Def)>),
    }

    fn file(data: &[u8]) -> Def {
        Def::File(data.to_vec())
    }

    fn populate(defs: &[(&'static str, Def)], path: &Path) {
        for (name, def) in defs {
            let p = path.join(name);
            match def {
                Def::File(data) => fs::write(&p, data).unwrap(),
                Def::Dir(children) => {
                    fs::create_dir(&p).unwrap();
                    populate(children, &p);
                }
            }
        }
    }

    /// test/dirdiff/conftest.py
    fn create_sample_dir() -> tempfile::TempDir {
        let d = |c: u8| vec![c; TEST_CHUNK];
        let with = |mut v: Vec<u8>, c: u8| {
            v.push(c);
            v
        };
        let defs = vec![
            (
                "a",
                Def::Dir(vec![
                    ("a.txt", file(b"")),
                    ("c", Def::Dir(vec![("c.txt", file(b""))])),
                    (
                        "d",
                        Def::Dir(vec![("d.txt", Def::File(with(d(b'd'), b'd')))]),
                    ),
                    (
                        "e",
                        Def::Dir(vec![
                            ("f", Def::Dir(vec![])),
                            ("g", Def::Dir(vec![("g.txt", file(b"g"))])),
                            ("h", Def::Dir(vec![("h.txt", file(b"h"))])),
                            ("e.txt", file(b"")),
                        ]),
                    ),
                    ("crlf.txt", file(b"foo\r\nbar\r\n")),
                    ("crlftrailing.txt", file(b"foo\r\nbar\r\n\r\n")),
                ]),
            ),
            (
                "b",
                Def::Dir(vec![
                    ("b.txt", file(b"")),
                    ("c", Def::Dir(vec![("c.txt", file(b""))])),
                    (
                        "d",
                        Def::Dir(vec![
                            ("d.txt", Def::File(with(d(b'd'), b'd'))),
                            ("d.1.txt", Def::File(with(d(b'D'), b'D'))),
                            ("d.2.txt", Def::File(with(d(b'd'), b'D'))),
                        ]),
                    ),
                    (
                        "e",
                        Def::Dir(vec![
                            ("f", Def::Dir(vec![("f.txt", file(b""))])),
                            ("g", Def::Dir(vec![("g.txt", file(b""))])),
                            ("h", Def::Dir(vec![("h.txt", file(b"h"))])),
                            ("e.txt", file(b"")),
                        ]),
                    ),
                    ("lf.txt", file(b"foo\nbar\n")),
                    ("lftrailing.txt", file(b"foo\nbar\n\n")),
                ]),
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        populate(&defs, dir.path());
        // The shallow comparison case needs matching mtimes, which
        // Python's test gets from creating the files quickly
        let mtime = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        for f in ["a/d/d.txt", "b/d/d.1.txt"] {
            File::options()
                .write(true)
                .open(dir.path().join(f))
                .unwrap()
                .set_modified(mtime)
                .unwrap();
        }
        dir
    }

    /// test/dirdiff/test_files_same.py
    #[test]
    fn files_same_cases() {
        use FileComparison::*;
        let cmp = CompareArgs {
            shallow_comparison: false,
            time_resolution_ns: 10_000_000_000,
            ignore_blank_lines: true,
            apply_text_filters: true,
        };
        let no_ignore = CompareArgs {
            ignore_blank_lines: false,
            apply_text_filters: false,
            ..cmp
        };
        let dodgy = CompareArgs {
            shallow_comparison: true,
            ..cmp
        };

        let cases: &[(&[&str], CompareArgs, FileComparison)] = &[
            (&[], cmp, Same),
            (&["a", "b"], cmp, Same),
            (&["a", "b/b.txt"], cmp, Different),
            (&["a/d/d.txt", "b/d/d.1.txt"], dodgy, DodgySame),
            (&["a/c/c.txt", "b/c/c.txt"], cmp, Same),
            (&["a/d/d.txt", "b/d/d.txt"], cmp, Same),
            (&["a/d/d.txt", "b/d/d.1.txt"], cmp, Different),
            (&["a/d/d.txt", "b/d/d.2.txt"], cmp, Different),
            (&["a/e/g/g.txt", "b/e/g/g.txt"], cmp, Different),
            (&["a/crlf.txt", "a/crlftrailing.txt"], cmp, SameFiltered),
            (&["a/crlf.txt", "a/crlftrailing.txt"], no_ignore, Different),
            (&["b/lf.txt", "b/lftrailing.txt"], cmp, SameFiltered),
            (&["b/lf.txt", "b/lftrailing.txt"], no_ignore, Different),
            (&["a/crlf.txt", "b/lf.txt"], cmp, SameFiltered),
            (&["a/crlf.txt", "b/lf.txt"], no_ignore, Different),
            (
                &["a/crlftrailing.txt", "b/lftrailing.txt"],
                cmp,
                SameFiltered,
            ),
            (
                &["a/crlftrailing.txt", "b/lftrailing.txt"],
                no_ignore,
                Different,
            ),
        ];
        let dir = create_sample_dir();
        let cache = ComparisonCache::new();
        for (files, args, expected) in cases {
            let paths: Vec<PathBuf> = files.iter().map(|f| dir.path().join(f)).collect();
            assert_eq!(files_same(&paths, &[], args, None), *expected, "{files:?}");
            // ... and the same again through the cache
            assert_eq!(
                files_same(&paths, &[], args, Some(&cache)),
                *expected,
                "{files:?}"
            );
            assert_eq!(
                files_same(&paths, &[], args, Some(&cache)),
                *expected,
                "{files:?}"
            );
        }
    }

    /// test/dirdiff/test_remove_blank_lines.py
    #[test]
    fn remove_blank_lines_cases() {
        let cases: &[(&[u8], &[u8])] = &[
            (b"", b""),
            (b" ", b" "),
            (b"\n", b""),
            (b"\n ", b" "),
            (b" \n", b" "),
            (b" \n ", b" \n "),
            (b"\n\n", b""),
            (b"\n\n ", b" "),
            (b"\n \n", b" "),
            (b"\n \n ", b" \n "),
            (b" \n \n ", b" \n \n "),
            (b" content", b" content"),
            (b"content\n\ncontent", b"content\ncontent"),
            (b"\n\n\ncontent\n\n\ncontent\n\n\n", b"content\ncontent"),
        ];
        for (text, expected) in cases {
            assert_eq!(remove_blank_lines(text), *expected, "{text:?}");
        }
    }

    #[test]
    fn text_filters_in_comparison() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.py");
        let b = dir.path().join("b.py");
        fs::write(&a, b"x = 1  # one\n").unwrap();
        fs::write(&b, b"x = 1  # two\n").unwrap();
        let filter = FilterEntry::new("Script Comment", true, "#.*", FilterKind::Regex);
        let regexes = [filter.byte_regex().unwrap()];
        let args = CompareArgs::default();
        assert_eq!(
            files_same(&[&a, &b], &regexes, &args, None),
            FileComparison::SameFiltered
        );
        assert_eq!(
            files_same(&[&a, &b], &[], &args, None),
            FileComparison::Different
        );
        let unfiltered = CompareArgs {
            apply_text_filters: false,
            ..args
        };
        assert_eq!(
            files_same(&[&a, &b], &regexes, &unfiltered, None),
            FileComparison::Different
        );

        // Binary files aren't filtered
        fs::write(&a, b"\0x # one\n").unwrap();
        fs::write(&b, b"\0x # two!\n").unwrap();
        assert_eq!(
            files_same(&[&a, &b], &regexes, &args, None),
            FileComparison::Different
        );
    }

    #[test]
    fn shallow_time_resolution() {
        let s = |size, secs: i128, nanos: i128| StatItem {
            kind: FileKind::Regular,
            size,
            mtime_ns: secs * 1_000_000_000 + nanos,
        };
        assert!(s(1, 10, 50).shallow_equal(&s(1, 10, 99), 100));
        assert!(!s(1, 10, 50).shallow_equal(&s(1, 10, 150), 100));
        assert!(!s(1, 10, 0).shallow_equal(&s(2, 10, 0), 100));
        assert!(s(1, 10, 0).shallow_equal(&s(1, 99, 0), -1));
        assert!(!s(1, 10, 0).shallow_equal(&s(1, 13, 0), 10_000_000_000));
    }

    fn comparison(status_filters: StatusFilters) -> FolderComparison {
        let options = FolderOptions {
            status_filters,
            ..FolderOptions::default()
        };
        FolderComparison::new(options, default_filename_filters(), Vec::new())
    }

    fn excluded_comparison(
        excluded: &[&[&str]],
        status_filters: StatusFilters,
    ) -> FolderComparison {
        let options = FolderOptions {
            status_filters,
            excluded: excluded
                .iter()
                .map(|k| k.iter().map(|s| s.to_string()).collect())
                .collect(),
            ..FolderOptions::default()
        };
        FolderComparison::new(options, Vec::new(), Vec::new())
    }

    fn names(scan: &DirScan) -> Vec<(String, bool, State)> {
        scan.children
            .iter()
            .map(|r| (r.names[0].clone(), r.is_dir, r.status.state))
            .collect()
    }

    #[test]
    fn scan_level_states() {
        let dir = create_sample_dir();
        let roots = vec![dir.path().join("a"), dir.path().join("b")];
        let cmp = comparison(StatusFilters::default());
        let scan = cmp.scan_dir(&roots, &mut SymlinkTracker::default());
        assert_eq!(
            names(&scan),
            vec![
                ("c".into(), true, State::Normal),
                ("d".into(), true, State::Normal),
                ("e".into(), true, State::Normal),
                ("a.txt".into(), false, State::New),
                ("b.txt".into(), false, State::New),
                ("crlf.txt".into(), false, State::New),
                ("crlftrailing.txt".into(), false, State::New),
                ("lf.txt".into(), false, State::New),
                ("lftrailing.txt".into(), false, State::New),
            ]
        );
        assert!(scan.differences);
        assert_eq!(scan.outcome, ScanOutcome::Entries);
        let a_txt = &scan.children[3];
        assert!(a_txt.status.panes[0].exists);
        assert_eq!(a_txt.status.panes[1].state, State::NonExist);
        assert_eq!(a_txt.names, vec!["a.txt", "a.txt"]);

        let d = cmp.scan_dir(&scan.children[1].paths, &mut SymlinkTracker::default());
        assert_eq!(
            names(&d),
            vec![
                ("d.1.txt".into(), false, State::New),
                ("d.2.txt".into(), false, State::New),
                ("d.txt".into(), false, State::Normal),
            ]
        );
        let e_f = cmp.scan_dir(
            &[dir.path().join("a/e/f"), dir.path().join("b/e/f")],
            &mut SymlinkTracker::default(),
        );
        assert_eq!(names(&e_f), vec![("f.txt".into(), false, State::New)]);
        let e_g = cmp.scan_dir(
            &[dir.path().join("a/e/g"), dir.path().join("b/e/g")],
            &mut SymlinkTracker::default(),
        );
        assert_eq!(names(&e_g), vec![("g.txt".into(), false, State::Modified)]);
    }

    #[test]
    fn empty_folders() {
        let dir = tempfile::tempdir().unwrap();
        for p in ["a/x", "b/x"] {
            fs::create_dir_all(dir.path().join(p)).unwrap();
        }
        let roots = vec![dir.path().join("a"), dir.path().join("b")];

        // Hiding identical rows prunes x; the walk reports the prune for
        // the consumer to apply
        let walk: Vec<WalkItem> = comparison(StatusFilters {
            normal: false,
            ..Default::default()
        })
        .walk(&roots)
        .collect();
        assert_eq!(walk.len(), 2);
        assert_eq!(walk[0].tree_path, Vec::<usize>::new());
        assert_eq!(walk[1].tree_path, vec![0]);
        assert_eq!(walk[1].scan.outcome, ScanOutcome::Prune);
    }

    #[test]
    fn walk_is_depth_first() {
        let dir = create_sample_dir();
        let roots = vec![dir.path().join("a"), dir.path().join("b")];
        let paths: Vec<Vec<usize>> = comparison(StatusFilters::default())
            .walk(&roots)
            .map(|w| w.tree_path)
            .collect();
        assert_eq!(
            paths,
            vec![
                vec![],
                vec![0],
                vec![1],
                vec![2],
                vec![2, 0],
                vec![2, 1],
                vec![2, 2]
            ]
        );
    }

    #[test]
    fn cancelled_walks_stop() {
        let dir = create_sample_dir();
        let roots = vec![dir.path().join("a"), dir.path().join("b")];
        let cancel = Arc::new(AtomicBool::new(false));
        let mut walk =
            comparison(StatusFilters::default()).walk_cancellable(&roots, cancel.clone());
        assert_eq!(walk.next().map(|w| w.tree_path), Some(vec![]));
        assert!(!walk.cancelled());
        cancel.store(true, Ordering::Relaxed);
        assert!(walk.next().is_none());
        assert!(walk.cancelled());
        // A cancelled folder scan gives nothing rather than a partial scan
        let scan = comparison(StatusFilters::default()).scan_dir_cancellable(
            &roots,
            &mut SymlinkTracker::default(),
            Some(&cancel),
        );
        assert!(scan.is_none());
    }

    #[test]
    fn case_insensitive_matching_and_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("Readme"), b"x").unwrap();
        fs::write(a.join("README"), b"y").unwrap();
        fs::write(b.join("readme"), b"x").unwrap();
        fs::write(a.join(" name"), b"").unwrap();
        fs::write(b.join("name"), b"").unwrap();

        let roots = vec![a.clone(), b.clone()];
        let sensitive = comparison(StatusFilters::default());
        let scan = sensitive.scan_dir(&roots, &mut SymlinkTracker::default());
        assert_eq!(scan.children.len(), 5);
        assert!(scan.shadowed.is_empty());
        assert_eq!(scan.whitespace.len(), 1);
        assert_eq!(scan.whitespace[0].name.trim(), "name");

        let options = FolderOptions {
            ignore_case: true,
            ..FolderOptions::default()
        };
        let insensitive = FolderComparison::new(options, Vec::new(), Vec::new());
        let scan = insensitive.scan_dir(&roots, &mut SymlinkTracker::default());
        let readme = scan
            .children
            .iter()
            .find(|r| r.names[1] == "readme")
            .unwrap();
        assert_eq!(readme.names[0].to_lowercase(), "readme");
        assert_eq!(scan.shadowed.len(), 1);
        assert_eq!(scan.shadowed[0].pane, 0);
    }

    #[test]
    fn unicode_normalisation_matching() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("caf\u{e9}"), b"").unwrap();
        fs::write(b.join("cafe\u{301}"), b"").unwrap();
        let roots = vec![a, b];
        assert_eq!(
            comparison(StatusFilters::default())
                .scan_dir(&roots, &mut SymlinkTracker::default())
                .children
                .len(),
            2
        );
        let options = FolderOptions {
            normalize_encoding: true,
            ..FolderOptions::default()
        };
        let cmp = FolderComparison::new(options, Vec::new(), Vec::new());
        let scan = cmp.scan_dir(&roots, &mut SymlinkTracker::default());
        assert_eq!(scan.children.len(), 1);
        assert_eq!(scan.children[0].status.state, State::Normal);
    }

    #[test]
    fn filters_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir_all(a.join(".git")).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("x.orig"), b"").unwrap();
        fs::write(a.join("target"), b"t").unwrap();
        std::os::unix::fs::symlink("target", a.join("link")).unwrap();
        std::os::unix::fs::symlink("missing", a.join("dangling")).unwrap();
        // A symlink loop is followed once only
        std::os::unix::fs::symlink(".", a.join("loop")).unwrap();

        let roots = vec![a.clone(), b.clone()];
        let cmp = comparison(StatusFilters::default());
        let scan = cmp.scan_dir(&roots, &mut SymlinkTracker::default());
        let listed: Vec<&str> = scan.children.iter().map(|r| r.names[0].as_str()).collect();
        assert_eq!(listed, vec!["loop", "link", "target"]);
        assert_eq!(
            scan.errors,
            vec![ScanError {
                pane: 0,
                message: "dangling: Dangling symlink".into()
            }]
        );
        let link = &scan.children[1];
        assert_eq!(
            link.status.panes[0].symlink_target,
            Some(PathBuf::from("target"))
        );

        let walked: Vec<WalkItem> = cmp.walk(&roots).collect();
        assert_eq!(walked.len(), 2, "the loop is followed only once");

        let options = FolderOptions {
            ignore_symlinks: true,
            ..FolderOptions::default()
        };
        let cmp = FolderComparison::new(options, default_filename_filters(), Vec::new());
        let scan = cmp.scan_dir(&roots, &mut SymlinkTracker::default());
        let listed: Vec<&str> = scan.children.iter().map(|r| r.names[0].as_str()).collect();
        assert_eq!(listed, vec!["target"]);
        assert!(scan.errors.is_empty());
    }

    #[test]
    fn three_way_states() {
        let dir = tempfile::tempdir().unwrap();
        let roots: Vec<PathBuf> = ["a", "b", "c"].iter().map(|p| dir.path().join(p)).collect();
        for r in &roots {
            fs::create_dir_all(r).unwrap();
        }
        fs::write(roots[0].join("f"), b"1").unwrap();
        fs::write(roots[1].join("f"), b"2").unwrap();
        fs::write(roots[0].join("g"), b"1").unwrap();
        fs::write(roots[1].join("g"), b"1").unwrap();

        // f is both new and modified; only showing modified keeps it
        let cmp = comparison(StatusFilters {
            normal: false,
            new: false,
            modified: true,
        });
        let scan = cmp.scan_dir(&roots, &mut SymlinkTracker::default());
        let listed: Vec<(&str, State)> = scan
            .children
            .iter()
            .map(|r| (r.names[0].as_str(), r.status.state))
            .collect();
        assert_eq!(listed, vec![("f", State::Modified)]);

        let all =
            comparison(StatusFilters::default()).scan_dir(&roots, &mut SymlinkTracker::default());
        let g = &all.children[1];
        assert_eq!(g.status.state, State::New);
        assert_eq!(g.status.panes[2].state, State::NonExist);
    }

    #[test]
    fn status_filter_names() {
        let filters = StatusFilters::from_names(&["normal", "modified", "new"]);
        assert_eq!(filters, StatusFilters::default());
        assert_eq!(filters.names(), vec!["normal", "modified", "new"]);
        assert!(StatusFilters::from_names(&["new"]).shows(State::New));
        assert!(!StatusFilters::from_names(&["new"]).shows(State::NoChange));
    }

    #[test]
    fn excluded_file_is_skipped_in_every_pane() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("keep.txt"), b"x").unwrap();
        fs::write(b.join("keep.txt"), b"x").unwrap();
        fs::write(a.join("noise.log"), b"one").unwrap();
        fs::write(b.join("noise.log"), b"two").unwrap();
        let roots = vec![a, b];

        let all =
            comparison(StatusFilters::default()).scan_dir(&roots, &mut SymlinkTracker::default());
        assert_eq!(all.children.len(), 2);
        assert!(all.differences);

        let cmp = excluded_comparison(&[&["noise.log"]], StatusFilters::default());
        let scan = cmp.scan_dir(&roots, &mut SymlinkTracker::default());
        assert_eq!(
            names(&scan),
            vec![("keep.txt".into(), false, State::Normal)]
        );
        assert!(!scan.differences);
        assert_eq!(scan.outcome, ScanOutcome::Entries);
    }

    #[test]
    fn excluded_folder_subtree_is_not_walked() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for root in [&a, &b] {
            fs::create_dir_all(root.join("keep")).unwrap();
            fs::create_dir_all(root.join("skip")).unwrap();
            fs::write(root.join("keep/f.txt"), b"x").unwrap();
            fs::write(root.join("skip/s.txt"), b"one").unwrap();
        }
        fs::write(b.join("skip/s.txt"), b"two").unwrap();
        let roots = vec![a, b];

        let cmp = excluded_comparison(&[&["skip"]], StatusFilters::default());
        let mut walk = cmp.walk(&roots);
        let items: Vec<WalkItem> = walk.by_ref().collect();
        let listed: Vec<&str> = items[0]
            .scan
            .children
            .iter()
            .map(|r| r.names[0].as_str())
            .collect();
        assert_eq!(listed, vec!["keep"]);
        assert_eq!(items.len(), 2, "only the root and keep are scanned");
        assert!(
            items
                .iter()
                .all(|i| !i.scan.roots.iter().any(|r| r.ends_with("skip"))),
            "the excluded folder is never scanned"
        );
        assert!(walk.stale_exclusions().is_empty());
    }

    #[test]
    fn exclusion_matching_is_exact_with_ignore_case_on() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("Readme"), b"x").unwrap();
        fs::write(b.join("readme"), b"x").unwrap();
        let roots = vec![a, b];

        let insensitive = |excluded: &[&[&str]]| {
            let options = FolderOptions {
                ignore_case: true,
                excluded: excluded
                    .iter()
                    .map(|k| k.iter().map(|s| s.to_string()).collect())
                    .collect(),
                ..FolderOptions::default()
            };
            FolderComparison::new(options, Vec::new(), Vec::new())
        };

        // The other pane's spelling is not the row key
        let scan = insensitive(&[&["readme"]]).scan_dir(&roots, &mut SymlinkTracker::default());
        assert_eq!(scan.children.len(), 1);
        assert_eq!(scan.children[0].names[0], "Readme");

        // The canonical, first-pane spelling is the key
        let scan = insensitive(&[&["Readme"]]).scan_dir(&roots, &mut SymlinkTracker::default());
        assert!(scan.children.is_empty());
    }

    #[test]
    fn stale_exclusions_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for root in [&a, &b] {
            fs::create_dir_all(root.join("dir")).unwrap();
            fs::write(root.join("here.txt"), b"x").unwrap();
            fs::write(root.join("dir/kept.txt"), b"x").unwrap();
        }
        let roots = vec![a, b];
        let cmp = excluded_comparison(
            &[
                &["here.txt"],
                &["gone"],
                &["dir", "kept.txt"],
                &["dir", "gone.txt"],
            ],
            StatusFilters::default(),
        );
        let mut walk = cmp.walk(&roots);
        let _items: Vec<WalkItem> = walk.by_ref().collect();
        let mut stale = walk.stale_exclusions().to_vec();
        stale.sort();
        assert_eq!(
            stale,
            vec![
                vec!["dir".to_string(), "gone.txt".to_string()],
                vec!["gone".to_string()]
            ],
            "only keys no pane matched are stale"
        );
    }

    #[test]
    fn exclusion_below_a_vanished_folder_is_stale() {
        // S8, rule 1: the walk never reaches a level whose ancestor
        // folder no pane has, or whose ancestor is no longer a folder
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for root in [&a, &b] {
            fs::create_dir_all(root.join("keep")).unwrap();
            fs::write(root.join("keep/f.txt"), b"x").unwrap();
            fs::create_dir_all(root.join("skip")).unwrap();
            fs::write(root.join("skip/child.txt"), b"x").unwrap();
        }
        let roots = vec![a, b];
        let cmp = excluded_comparison(
            &[
                &["gone", "deep.txt"],
                &["keep", "f.txt", "inside.txt"],
                &["skip"],
                &["skip", "child.txt"],
            ],
            StatusFilters::default(),
        );
        let mut walk = cmp.walk(&roots);
        let _items: Vec<WalkItem> = walk.by_ref().collect();
        let mut stale = walk.stale_exclusions().to_vec();
        stale.sort();
        assert_eq!(
            stale,
            vec![
                vec!["gone".to_string(), "deep.txt".to_string()],
                vec![
                    "keep".to_string(),
                    "f.txt".to_string(),
                    "inside.txt".to_string()
                ],
            ],
            "a folder no pane has and a file are not folders, so their keys are \
             stale, while the key below the excluded folder is absorbed"
        );
    }

    #[test]
    fn every_exclusion_is_stale_without_a_root_folder() {
        // S8, rule 3: no pane root is a folder, so no key exists
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::write(&b, b"x").unwrap();
        let roots = vec![a, b];
        let cmp = excluded_comparison(
            &[&["gone.txt"], &["dir", "f.txt"]],
            StatusFilters::default(),
        );
        let mut walk = cmp.walk(&roots);
        assert!(walk.next().is_none(), "no level is scanned");
        assert_eq!(
            walk.stale_exclusions(),
            [
                vec!["gone.txt".to_string()],
                vec!["dir".to_string(), "f.txt".to_string()]
            ],
            "every stored key is stale"
        );
    }

    #[test]
    fn exclusion_whose_row_still_exists_is_not_stale() {
        // S8, rule 4: a key whose row exists is not stale, whether the
        // walk reached its level or the check below a vanished folder
        // listed the rows that still hold it
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for root in [&a, &b] {
            fs::create_dir_all(root.join("dir")).unwrap();
            fs::write(root.join("dir/one.txt"), b"x").unwrap();
            fs::write(root.join("dir/two.txt"), b"x").unwrap();
        }
        let roots = vec![a, b];
        let cmp = excluded_comparison(
            &[
                &["ghost", "gone.txt"],
                &["dir", "one.txt"],
                &["dir", "two.txt"],
            ],
            StatusFilters::default(),
        );
        let mut walk = cmp.walk(&roots);
        let _items: Vec<WalkItem> = walk.by_ref().collect();
        assert_eq!(
            walk.stale_exclusions(),
            [vec!["ghost".to_string(), "gone.txt".to_string()]],
            "only the key no row holds is stale"
        );
    }

    #[test]
    fn exclusion_of_a_name_filtered_folder_is_not_reported() {
        // S8, rules 1 and 2: a folder an active name filter hides still
        // exists, so its key is not stale, and a key below it is
        // undecided; the hidden folder is never listed to decide it
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for root in [&a, &b] {
            fs::create_dir_all(root.join("hidden")).unwrap();
            fs::write(root.join("hidden/noise.txt"), b"x").unwrap();
            fs::write(root.join("kept.txt"), b"x").unwrap();
        }
        let roots = vec![a, b];
        let stale_of = |excluded: &[&[&str]]| {
            let options = FolderOptions {
                excluded: excluded
                    .iter()
                    .map(|k| k.iter().map(|s| s.to_string()).collect())
                    .collect(),
                ..FolderOptions::default()
            };
            let filters = vec![FilterEntry::new(
                "Hidden",
                true,
                "hidden",
                FilterKind::Shell,
            )];
            let cmp = FolderComparison::new(options, filters, Vec::new());
            let mut walk = cmp.walk(&roots);
            let items: Vec<WalkItem> = walk.by_ref().collect();
            assert!(
                items
                    .iter()
                    .all(|item| !item.scan.roots.iter().any(|r| r.ends_with("hidden"))),
                "the hidden folder is never listed"
            );
            walk.stale_exclusions().to_vec()
        };

        assert_eq!(
            stale_of(&[&["hidden"][..]]),
            Vec::<Vec<String>>::new(),
            "a folder a name filter hides is not stale"
        );
        assert_eq!(
            stale_of(&[&["hidden", "noise.txt"][..], &["hidden", "gone.txt"]]),
            Vec::<Vec<String>>::new(),
            "a key below a folder a name filter hides is undecided, so it is not reported"
        );
    }

    #[test]
    fn exclusion_of_an_ignored_symlink_is_not_reported() {
        // S8, rules 1 and 2: ignore_symlinks skips the entry, so its key
        // is not stale and a key below it stays undecided
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for root in [&a, &b] {
            fs::create_dir_all(root.join("real")).unwrap();
            fs::write(root.join("real/x.txt"), b"x").unwrap();
            std::os::unix::fs::symlink("real", root.join("link")).unwrap();
        }
        let roots = vec![a, b];
        let stale_of = |excluded: &[&[&str]]| {
            let options = FolderOptions {
                ignore_symlinks: true,
                excluded: excluded
                    .iter()
                    .map(|k| k.iter().map(|s| s.to_string()).collect())
                    .collect(),
                ..FolderOptions::default()
            };
            let cmp = FolderComparison::new(options, default_filename_filters(), Vec::new());
            let mut walk = cmp.walk(&roots);
            let items: Vec<WalkItem> = walk.by_ref().collect();
            assert!(
                items
                    .iter()
                    .all(|item| { item.scan.children.iter().all(|row| row.names[0] != "link") }),
                "the ignored symlink is never listed"
            );
            walk.stale_exclusions().to_vec()
        };

        assert_eq!(
            stale_of(&[&["link"][..]]),
            Vec::<Vec<String>>::new(),
            "an ignored symlink entry exists, so its key is not stale"
        );
        assert_eq!(
            stale_of(&[&["link", "x.txt"][..]]),
            Vec::<Vec<String>>::new(),
            "a key below an ignored symlink is undecided, so it is not reported"
        );
    }

    #[test]
    fn exclusion_of_an_other_file_type_entry_is_not_reported() {
        // S8, rule 1: a socket is skipped as neither a file nor a folder,
        // but the entry exists, so its key is not stale
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for root in [&a, &b] {
            fs::create_dir_all(root).unwrap();
        }
        let _listeners: Vec<std::os::unix::net::UnixListener> = [&a, &b]
            .iter()
            .filter_map(|root| std::os::unix::net::UnixListener::bind(root.join("sock")).ok())
            .collect();
        if _listeners.len() != 2 {
            return; // This volume does not allow unix sockets
        }
        let roots = vec![a, b];
        let cmp = excluded_comparison(&[&["sock"][..]], StatusFilters::default());
        let mut walk = cmp.walk(&roots);
        let items: Vec<WalkItem> = walk.by_ref().collect();
        assert!(
            items
                .iter()
                .all(|item| { item.scan.children.iter().all(|row| row.names[0] != "sock") }),
            "a socket is not a row"
        );
        assert_eq!(
            walk.stale_exclusions(),
            Vec::<Vec<String>>::new(),
            "the socket entry exists, so its key is not stale"
        );
    }

    #[test]
    #[cfg(unix)]
    fn exclusion_of_a_dangling_symlink_is_not_reported() {
        // S8, rules 1 and 2: the symlink entry exists even when its
        // target does not, so its key is not stale and a key below it is
        // undecided
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for root in [&a, &b] {
            fs::create_dir_all(root).unwrap();
            fs::write(root.join("kept.txt"), b"x").unwrap();
            std::os::unix::fs::symlink(root.join("no-target"), root.join("dangling")).unwrap();
        }
        let roots = vec![a, b];
        let cmp = excluded_comparison(
            &[&["dangling"][..], &["dangling", "child.txt"]],
            StatusFilters::default(),
        );
        let mut walk = cmp.walk(&roots);
        let items: Vec<WalkItem> = walk.by_ref().collect();
        assert!(
            items.iter().all(|item| item
                .scan
                .children
                .iter()
                .all(|row| row.names[0] != "dangling")),
            "a dangling symlink gives no row"
        );
        assert_eq!(
            walk.stale_exclusions(),
            Vec::<Vec<String>>::new(),
            "a dangling symlink entry exists, so its key is not stale"
        );
    }

    #[test]
    #[cfg(unix)]
    fn exclusion_below_an_unlistable_folder_is_not_reported() {
        // S8, rules 1 and 2: a pane that cannot list a folder leaves its
        // children unknown, so a key below it and a key below those are
        // undecided, and the folder is never listed to decide them
        use std::os::unix::fs::PermissionsExt;

        /// Puts the folder's permissions back when the test ends
        struct Restore(PathBuf, fs::Permissions);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, self.1.clone());
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir_all(a.join("locked/deep")).unwrap();
        fs::write(a.join("locked/kept.txt"), b"x").unwrap();
        fs::write(a.join("locked/deep/x.txt"), b"x").unwrap();
        fs::create_dir_all(&b).unwrap();
        let roots = vec![a.clone(), b];

        let locked = a.join("locked");
        let original = fs::metadata(&locked).unwrap().permissions();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let _restore = Restore(locked.clone(), original);
        if fs::read_dir(&locked).is_ok() {
            eprintln!("this volume lists a folder without its read permission");
            return;
        }

        let cmp = excluded_comparison(
            &[
                &["locked", "kept.txt"][..],
                &["locked", "gone.txt"],
                &["locked", "deep", "x.txt"],
                &["locked", "deep", "gone.txt"],
            ],
            StatusFilters::default(),
        );
        let mut walk = cmp.walk(&roots);
        let _items: Vec<WalkItem> = walk.by_ref().collect();
        assert_eq!(
            walk.stale_exclusions(),
            Vec::<Vec<String>>::new(),
            "a folder a pane cannot list leaves its children undecided at every depth"
        );
    }

    #[test]
    fn exclusion_of_a_missing_child_of_a_listed_folder_is_stale() {
        // S8, rule 3: the T1b rule is unchanged where a folder is listed
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for root in [&a, &b] {
            fs::create_dir_all(root.join("sub")).unwrap();
            fs::write(root.join("sub/kept.txt"), b"x").unwrap();
        }
        let roots = vec![a, b];
        let cmp = excluded_comparison(
            &[&["sub", "kept.txt"][..], &["sub", "gone.txt"]],
            StatusFilters::default(),
        );
        let mut walk = cmp.walk(&roots);
        let _items: Vec<WalkItem> = walk.by_ref().collect();
        assert_eq!(
            walk.stale_exclusions(),
            [vec!["sub".to_string(), "gone.txt".to_string()]],
            "a child no pane lists is stale, while the listed ones are not"
        );
    }

    #[test]
    fn unreached_exclusion_keys_keep_exact_matching_with_ignore_case_on() {
        // S2, S8, rule 1: the key uses the canonical row name, so a key
        // spelled differently is stale even with ignore-case on
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for root in [&a, &b] {
            fs::create_dir_all(root.join("Dir")).unwrap();
            fs::write(root.join("Dir/x.txt"), b"x").unwrap();
        }
        fs::write(a.join("Readme"), b"x").unwrap();
        fs::write(b.join("readme"), b"x").unwrap();
        fs::create_dir_all(b.join("dir")).unwrap();
        fs::write(b.join("dir/x.txt"), b"x").unwrap();
        let roots = vec![a, b];

        let insensitive = |excluded: &[&[&str]]| {
            let options = FolderOptions {
                ignore_case: true,
                excluded: excluded
                    .iter()
                    .map(|k| k.iter().map(|s| s.to_string()).collect())
                    .collect(),
                ..FolderOptions::default()
            };
            FolderComparison::new(options, Vec::new(), Vec::new())
        };
        let stale_of = |cmp: FolderComparison| {
            let mut walk = cmp.walk(&roots);
            let _items: Vec<WalkItem> = walk.by_ref().collect();
            let mut stale = walk.stale_exclusions().to_vec();
            stale.sort();
            stale
        };

        // The first pane's spelling is the key at every depth
        assert_eq!(
            stale_of(insensitive(&[&["Readme"], &["Dir", "x.txt"]])),
            Vec::<Vec<String>>::new(),
            "the canonical spelling matches"
        );
        assert_eq!(
            stale_of(insensitive(&[&["readme"], &["dir", "x.txt"]])),
            vec![
                vec!["dir".to_string(), "x.txt".to_string()],
                vec!["readme".to_string()],
            ],
            "a differently spelled key is stale"
        );
    }

    #[test]
    fn exclusion_keeps_the_empty_folder_outcome_rule() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("noise.txt"), b"one").unwrap();
        fs::write(b.join("noise.txt"), b"two").unwrap();
        let roots = vec![a, b];

        // The row is a difference, so it is listed without the exclusion
        let listed =
            comparison(StatusFilters::default()).scan_dir(&roots, &mut SymlinkTracker::default());
        assert_eq!(listed.outcome, ScanOutcome::Entries);

        // Default filters: the emptied, identical folder keeps its placeholder
        let cmp = excluded_comparison(&[&["noise.txt"]], StatusFilters::default());
        let scan = cmp.scan_dir(&roots, &mut SymlinkTracker::default());
        assert!(scan.children.is_empty());
        assert_eq!(scan.outcome, ScanOutcome::Empty);

        // Normal status filter off: the emptied folder is pruned
        let hidden = StatusFilters {
            normal: false,
            new: true,
            modified: true,
        };
        let cmp = excluded_comparison(&[&["noise.txt"]], hidden);
        let scan = cmp.scan_dir(&roots, &mut SymlinkTracker::default());
        assert!(scan.children.is_empty());
        assert_eq!(scan.outcome, ScanOutcome::Prune);
    }

    #[test]
    fn empty_exclusion_set_changes_nothing() {
        assert!(FolderOptions::default().excluded.is_empty());
        let dir = create_sample_dir();
        let roots = vec![dir.path().join("a"), dir.path().join("b")];
        let cmp = comparison(StatusFilters::default());
        let scan = cmp.scan_dir(&roots, &mut SymlinkTracker::default());
        assert_eq!(
            names(&scan),
            vec![
                ("c".into(), true, State::Normal),
                ("d".into(), true, State::Normal),
                ("e".into(), true, State::Normal),
                ("a.txt".into(), false, State::New),
                ("b.txt".into(), false, State::New),
                ("crlf.txt".into(), false, State::New),
                ("crlftrailing.txt".into(), false, State::New),
                ("lf.txt".into(), false, State::New),
                ("lftrailing.txt".into(), false, State::New),
            ]
        );
        let mut walk = cmp.walk(&roots);
        let items: Vec<WalkItem> = walk.by_ref().collect();
        assert_eq!(items.len(), 7);
        assert!(walk.stale_exclusions().is_empty());
    }

    #[test]
    fn duplicate_exclusion_keys_do_not_report_false_stale() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for root in [&a, &b] {
            fs::create_dir_all(root).unwrap();
            fs::write(root.join("keep.txt"), b"x").unwrap();
        }
        let roots = vec![a, b];
        let cmp = excluded_comparison(&[&["keep.txt"], &["keep.txt"]], StatusFilters::default());
        let mut walk = cmp.walk(&roots);
        let _items: Vec<WalkItem> = walk.by_ref().collect();
        assert!(
            walk.stale_exclusions().is_empty(),
            "a stored key that still names a row is never stale, even stored twice: {:?}",
            walk.stale_exclusions()
        );
    }

    #[test]
    fn an_empty_exclusion_key_never_excludes_the_root() {
        let cmp = excluded_comparison(&[&[]], StatusFilters::default());
        assert!(!cmp.options.is_excluded(&[]));
        assert!(!cmp.options.is_excluded(&["a".to_string()]));
    }

    #[test]
    fn non_utf8_names_are_reported() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        fs::create_dir_all(&a).unwrap();
        let bad = a.join(std::ffi::OsStr::from_bytes(b"bad\xffname"));
        if fs::write(&bad, b"").is_err() {
            return; // File system doesn't allow non-UTF-8 names
        }
        let scan = comparison(StatusFilters::default())
            .scan_dir(&[a.clone(), a], &mut SymlinkTracker::default());
        assert_eq!(scan.invalid_filenames.len(), 2);
        assert_eq!(scan.invalid_filenames[0].name, "bad\\xffname");
    }
}

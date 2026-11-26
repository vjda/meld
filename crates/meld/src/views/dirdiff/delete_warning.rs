//! Pre-trash confirmation for a selection that covers hidden entries.

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iced::widget::{button, text};
use iced::{Element, Task};
use meld_files::FolderComparison;

use super::{Message, Op, scan::background};
use crate::ui;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    device: u64,
    inode: u64,
    kind: fs::FileType,
}

impl Identity {
    pub fn read(path: &Path) -> Option<Self> {
        let metadata = fs::symlink_metadata(path).ok()?;
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            kind: metadata.file_type(),
        })
    }
}

#[derive(Debug)]
pub(super) struct Check {
    pub excluded: Vec<Vec<String>>,
    pub targets: Vec<(Vec<String>, Vec<PathBuf>)>,
    pub pane: usize,
    pub comparison: FolderComparison,
    pub visible: HashMap<PathBuf, VisibleKind>,
}

/// The evidence to recheck before using an unconfirmed zero-impact decision.
#[derive(Debug, Clone)]
pub struct ZeroImpact {
    check: Arc<Check>,
    target: usize,
}

impl ZeroImpact {
    pub(super) fn new(check: &Arc<Check>, target: usize) -> Self {
        Self {
            check: Arc::clone(check),
            target,
        }
    }

    pub(super) fn still_clear(&self) -> bool {
        // Earlier targets may already be gone. Check the current target's full
        // subtree, including paths that were independently selected earlier.
        !self
            .check
            .impact(std::slice::from_ref(&self.check.targets[self.target]))
            .needs_warning()
    }
}

#[derive(Debug, Clone)]
pub struct Checked {
    pub impact: Impact,
    pub identities: Vec<Identity>,
}

impl Check {
    pub fn run(&self) -> Option<Checked> {
        // Capture before probing. Acceptance must not substitute a newer object.
        let identities = self
            .targets
            .iter()
            .map(|(_, paths)| Identity::read(&paths[self.pane]))
            .collect::<Option<_>>()?;
        let impact = self.impact(&self.targets);
        Some(Checked { impact, identities })
    }

    fn impact(&self, targets: &[(Vec<String>, Vec<PathBuf>)]) -> Impact {
        assess(
            &self.excluded,
            targets
                .iter()
                .map(|(key, paths)| (key.as_slice(), paths.as_slice())),
            self.pane,
            &self.comparison,
            &self.visible,
        )
    }
}

pub(super) enum Phase {
    Checking(Arc<Check>),
    Confirming(Impact),
    Validating,
}

/// Owns the original batch through the off-thread check and confirmation.
pub(super) struct Warning {
    pub id: u64,
    pub phase: Phase,
    pub ops: Vec<Op>,
}

impl Warning {
    pub fn probe(&self) -> Task<Message> {
        let Phase::Checking(check) = &self.phase else {
            return Task::none();
        };
        let check = Arc::clone(check);
        let id = self.id;
        Task::perform(
            async move { background(move || check.run()).await.flatten() },
            move |result| Message::DeleteProbeFinished(id, result),
        )
    }

    pub fn impact(&self) -> Option<Impact> {
        match self.phase {
            Phase::Confirming(impact) => Some(impact),
            _ => None,
        }
    }

    pub fn validate(&self) -> Task<Message> {
        let ops = self.ops.clone();
        let id = self.id;
        Task::perform(
            async move { background(move || valid_targets(&ops)).await },
            move |result| Message::DeleteValidationFinished(id, result == Some(true)),
        )
    }

    pub fn view(&self, impact: Impact) -> Element<'_, Message> {
        let mut body = Vec::new();
        if impact.count > 0 {
            body.push(tr!(
                "The selection contains {count} exclusions from this comparison; their hidden contents will also be deleted",
                count = impact.count
            ));
        }
        if impact.possible {
            body.push(tr!(
                "The selection may contain hidden contents from this comparison's exclusions; these contents will also be deleted"
            ).to_string());
        }
        ui::modal::dialog(
            tr!("Move to Trash?"),
            text(body.join("\n\n")),
            vec![
                button(text(tr!("Cancel")))
                    .style(button::secondary)
                    .on_press(Message::DeleteWarningAnswer(self.id, false))
                    .into(),
                button(text(tr!("Move to Trash")))
                    .style(button::danger)
                    .on_press(Message::DeleteWarningAnswer(self.id, true))
                    .into(),
            ],
        )
    }
}

pub(super) fn valid_targets(ops: &[Op]) -> bool {
    ops.iter().all(Op::target_unchanged)
}

pub(super) fn targets_changed() -> String {
    tr!(
        "The selected paths changed or could not be verified. Refresh the comparison and try again."
    )
    .into()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Impact {
    pub count: usize,
    pub possible: bool,
}

impl Impact {
    pub fn needs_warning(self) -> bool {
        self.count > 0 || self.possible
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Presence {
    Absent,
    Possible,
    Exact,
}

/// A modeled entry can rule out a hidden match only for the same kind on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VisibleKind {
    Directory,
    File,
    Symlink,
}

impl VisibleKind {
    fn from_file_type(kind: fs::FileType) -> Option<Self> {
        if kind.is_dir() {
            Some(Self::Directory)
        } else if kind.is_file() {
            Some(Self::File)
        } else if kind.is_symlink() {
            Some(Self::Symlink)
        } else {
            None
        }
    }
}

/// Check distinct stored keys below the targets. Other panes provide spelling
/// evidence, but cannot rule out contents still hidden in the displayed model.
pub(super) fn assess<'a>(
    excluded: &[Vec<String>],
    targets: impl IntoIterator<Item = (&'a [String], &'a [PathBuf])>,
    pane: usize,
    comparison: &FolderComparison,
    visible: &HashMap<PathBuf, VisibleKind>,
) -> Impact {
    let mut probe = Probe {
        comparison,
        visible,
        directories: HashMap::new(),
    };
    let mut affected = HashMap::new();
    let match_names = comparison.options.ignore_case || comparison.options.normalize_encoding;
    for (parent, paths) in targets {
        let earlier: Vec<_> = if match_names {
            paths[..pane].iter().cloned().map(Peer::Directory).collect()
        } else {
            Vec::new()
        };
        for key in excluded.iter().map(Vec::as_slice) {
            if let Some(suffix) = key.strip_prefix(parent) {
                let presence = affected.entry(key).or_insert(Presence::Absent);
                if *presence != Presence::Exact {
                    *presence = (*presence).max(probe.presence(&paths[pane], &earlier, suffix));
                }
            }
        }
    }
    Impact {
        count: affected.values().filter(|&&p| p == Presence::Exact).count(),
        possible: affected.values().any(|&p| p == Presence::Possible),
    }
}

#[derive(Clone)]
struct Entry {
    name: String,
    path: PathBuf,
    file_type: Option<fs::FileType>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Directory,
    File,
}

impl Entry {
    fn groups(&self, comparison: &FolderComparison) -> &'static [Group] {
        use Group::{Directory, File};
        if comparison.is_filtered_name(&self.name) {
            return &[];
        }
        match self.file_type {
            Some(kind) if kind.is_dir() => &[Directory],
            Some(kind) if kind.is_file() => &[File],
            // Do not follow links for spelling evidence. A link that the
            // scanner could follow may belong to either group.
            Some(kind) if kind.is_symlink() && !comparison.options.ignore_symlinks => {
                &[Directory, File]
            }
            None => &[Directory, File],
            _ => &[],
        }
    }
}

enum Peer {
    Directory(PathBuf),
    Unknown,
}

#[derive(Default)]
struct Listing {
    matches: HashMap<String, Vec<Entry>>,
    partial: bool,
    symlink: bool,
}

impl Listing {
    fn read(path: &Path, comparison: &FolderComparison) -> Self {
        let mut listing = Self::default();
        // Trash moves a symlink itself, not the directory it points to.
        // Apply the same rule at every level below the actual target.
        let entries = fs::symlink_metadata(path).and_then(|meta| {
            if meta.is_dir() {
                fs::read_dir(path).map(Some)
            } else {
                listing.symlink = meta.file_type().is_symlink();
                Ok(None)
            }
        });
        match entries {
            Ok(Some(entries)) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => {
                            // The scanner cannot form a row key from a non-UTF-8 name.
                            if let Some(name) = entry.file_name().to_str() {
                                listing
                                    .matches
                                    .entry(comparison.options.name_key(name))
                                    .or_default()
                                    .push(Entry {
                                        name: name.to_owned(),
                                        path: entry.path(),
                                        file_type: entry.file_type().ok(),
                                    });
                            }
                        }
                        Err(_) => listing.partial = true,
                    }
                }
            }
            Ok(None) => {}
            Err(err) => {
                listing.partial =
                    !matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory);
            }
        }
        listing
    }
}

struct Probe<'a> {
    comparison: &'a FolderComparison,
    visible: &'a HashMap<PathBuf, VisibleKind>,
    directories: HashMap<PathBuf, Listing>,
}

impl Probe<'_> {
    fn listing(&mut self, path: &Path) -> &Listing {
        self.directories
            .entry(path.to_owned())
            .or_insert_with(|| Listing::read(path, self.comparison))
    }

    fn presence(&mut self, path: &Path, earlier: &[Peer], suffix: &[String]) -> Presence {
        let [name, rest @ ..] = suffix else {
            return Presence::Absent;
        };
        let folded = self.comparison.options.name_key(name);
        let listing = self.listing(path);
        if listing.partial {
            // An incomplete target listing cannot rule out a matching entry.
            return Presence::Possible;
        }
        let Some(matches) = listing.matches.get(&folded).cloned() else {
            return Presence::Absent;
        };
        matches
            .iter()
            .map(|entry| self.entry_presence(entry, earlier, &folded, name, rest))
            .max()
            .unwrap_or(Presence::Absent)
    }

    fn entry_presence(
        &mut self,
        entry: &Entry,
        earlier: &[Peer],
        folded: &str,
        name: &str,
        rest: &[String],
    ) -> Presence {
        let leaf = rest.is_empty();
        if leaf {
            if let Some(&visible) = self.visible.get(&entry.path) {
                match entry.file_type {
                    Some(kind) if VisibleKind::from_file_type(kind) == Some(visible) => {
                        return Presence::Absent;
                    }
                    None => return Presence::Possible,
                    _ => {}
                }
            }
        } else if entry.file_type.is_some_and(|kind| !kind.is_dir()) {
            return Presence::Absent;
        }
        let descend = |probe: &mut Self, exact: bool, peers: &[Peer]| {
            let child = if leaf {
                Presence::Exact
            } else {
                probe.presence(&entry.path, peers, rest)
            };
            if exact {
                child
            } else {
                child.min(Presence::Possible)
            }
        };
        if earlier.is_empty() {
            return descend(self, entry.name == name, &[]);
        }
        let groups = entry.groups(self.comparison);
        // Skipped entries can still be present, including dangling symlinks.
        let mut presence = if groups.len() != 1 {
            descend(self, entry.name == name, &[])
        } else {
            Presence::Absent
        };
        for &group in groups {
            if leaf || group == Group::Directory {
                let (exact, next) = self.peer_spelling(earlier, folded, name, entry, group);
                // Peer drift can change the live spelling, not the model. Without
                // positive evidence of a visible row, keep this as a possible match.
                presence = presence.max(descend(self, exact, &next));
            }
        }
        presence
    }

    fn peer_listing(&mut self, peer: &Peer) -> Option<&Listing> {
        let Peer::Directory(path) = peer else {
            return None;
        };
        let ignore_symlinks = self.comparison.options.ignore_symlinks;
        let listing = self.listing(path);
        (!listing.partial && (!listing.symlink || ignore_symlinks)).then_some(listing)
    }

    fn peer_spelling(
        &mut self,
        earlier: &[Peer],
        folded: &str,
        name: &str,
        target: &Entry,
        group: Group,
    ) -> (bool, Vec<Peer>) {
        let comparison = self.comparison;
        let mut first = None;
        let mut uncertain_first = false;
        let mut next = Vec::new();
        for peer in earlier {
            let Some(listing) = self.peer_listing(peer) else {
                uncertain_first |= first.is_none();
                next.push(Peer::Unknown);
                continue;
            };
            let mut uncertain = false;
            for entry in listing.matches.get(folded).into_iter().flatten() {
                let groups = entry.groups(comparison);
                if !groups.contains(&group) {
                    continue;
                }
                if groups.len() == 1 {
                    // Like the scanner, use the first matching pane's spelling
                    // for row identity, and the local spelling to descend.
                    first.get_or_insert(entry.name == name);
                    if !uncertain && group == Group::Directory {
                        next.push(Peer::Directory(entry.path.clone()));
                    }
                    break;
                }
                uncertain_first |= first.is_none();
                if !uncertain && group == Group::Directory {
                    next.push(Peer::Unknown);
                }
                uncertain = true;
            }
        }
        (
            !uncertain_first && first.unwrap_or(target.name == name),
            next,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meld_files::FolderOptions;

    #[test]
    fn delete_warning_does_not_count_a_case_only_replacement_of_an_excluded_key() {
        let dir = tempfile::tempdir().unwrap();
        let parent = vec!["pack".into()];
        let excluded = [vec!["pack".into(), "token.dat".into()]];
        let comparison = FolderComparison::new(
            FolderOptions {
                ignore_case: true,
                ..FolderOptions::default()
            },
            Vec::new(),
            Vec::new(),
        );

        for (fixture, north_name, expected) in [
            ("replacement", "TOKEN.dat", 0),
            ("reappeared", "token.dat", 1),
        ] {
            let base = dir.path().join(fixture);
            let paths = [base.join("north/pack"), base.join("south/PACK")];
            for (path, name) in paths.iter().zip([north_name, "TOKEN.dat"]) {
                fs::create_dir_all(path).unwrap();
                fs::write(path.join(name), "contents").unwrap();
            }
            for pane in 0..paths.len() {
                let visible = if fixture == "replacement" {
                    HashMap::from([(paths[pane].join("TOKEN.dat"), VisibleKind::File)])
                } else {
                    HashMap::new()
                };
                assert_eq!(
                    assess(
                        &excluded,
                        [(parent.as_slice(), paths.as_slice())],
                        pane,
                        &comparison,
                        &visible,
                    ),
                    Impact {
                        count: expected,
                        possible: false
                    },
                    "{fixture}, pane {pane}"
                );
            }
        }
    }
}

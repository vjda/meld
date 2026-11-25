//! Pre-trash confirmation for a selection that covers hidden entries.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use iced::Element;
use iced::widget::{button, text};
use meld_files::FolderComparison;

use super::{Message, Op};
use crate::ui;

/// A warning owns the original batch, independently of file operation dialogs.
pub(super) struct Warning {
    pub id: u64,
    pub count: usize,
    pub ops: Vec<Op>,
}

impl Warning {
    pub fn view(&self) -> Element<'_, Message> {
        ui::modal::dialog(
            tr!("Move to Trash?"),
            text(tr!(
                "The selection contains {count} exclusions from this comparison; their hidden contents will also be deleted",
                count = self.count
            )),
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

/// Count distinct excluded keys strictly below the selected targets in this pane.
/// The other paths provide spelling evidence, not additional deletion targets.
pub(super) fn affected_count<'a>(
    excluded: &[Vec<String>],
    targets: impl IntoIterator<Item = (Vec<String>, &'a [PathBuf])>,
    pane: usize,
    comparison: &FolderComparison,
) -> usize {
    if excluded.is_empty() {
        return 0;
    }
    let mut probe = Probe {
        comparison,
        directories: HashMap::new(),
    };
    let mut affected = HashSet::new();
    let match_names = comparison.options.ignore_case || comparison.options.normalize_encoding;
    for (parent, paths) in targets {
        let earlier: Vec<_> = if match_names {
            paths[..pane].iter().cloned().map(Peer::Directory).collect()
        } else {
            Vec::new()
        };
        for key in excluded.iter().map(Vec::as_slice) {
            if !affected.contains(key)
                && let Some(suffix) = key.strip_prefix(parent.as_slice())
                && probe.may_contain(&paths[pane], &earlier, suffix)
            {
                affected.insert(key);
            }
        }
    }
    affected.len()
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
    directories: HashMap<PathBuf, Listing>,
}

impl Probe<'_> {
    fn listing(&mut self, path: &Path) -> &Listing {
        self.directories
            .entry(path.to_owned())
            .or_insert_with(|| Listing::read(path, self.comparison))
    }

    fn may_contain(&mut self, path: &Path, earlier: &[Peer], suffix: &[String]) -> bool {
        let [name, rest @ ..] = suffix else {
            return false;
        };
        let folded = self.comparison.options.name_key(name);
        let listing = self.listing(path);
        if listing.partial {
            // An incomplete target listing cannot rule out a matching entry.
            return true;
        }
        let Some(matches) = listing.matches.get(&folded).cloned() else {
            return false;
        };
        matches
            .iter()
            .any(|entry| self.entry_may_match(entry, earlier, &folded, name, rest))
    }

    fn entry_may_match(
        &mut self,
        entry: &Entry,
        earlier: &[Peer],
        folded: &str,
        name: &str,
        rest: &[String],
    ) -> bool {
        let leaf = rest.is_empty();
        if !leaf && entry.file_type.is_some_and(|kind| !kind.is_dir()) {
            return false;
        }
        // With no earlier peers, the target supplies the row spelling itself.
        if earlier.is_empty() {
            return entry.name == name && (leaf || self.may_contain(&entry.path, &[], rest));
        }
        let groups = entry.groups(self.comparison);
        // Exact skipped entries still count, including dangling symlinks.
        if groups.len() != 1
            && entry.name == name
            && (leaf || self.may_contain(&entry.path, &[], rest))
        {
            return true;
        }
        groups.iter().any(|&group| {
            if !leaf && group != Group::Directory {
                return false;
            }
            let (exact, next) = self.peer_spelling(earlier, folded, name, entry, group);
            exact && (leaf || self.may_contain(&entry.path, &next, rest))
        })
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
        let mut possible_exact = false;
        let mut next = Vec::new();
        for peer in earlier {
            let Some(listing) = self.peer_listing(peer) else {
                possible_exact |= first.is_none();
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
                possible_exact |= first.is_none() && entry.name == name;
                if !uncertain && group == Group::Directory {
                    next.push(Peer::Unknown);
                }
                uncertain = true;
            }
        }
        (possible_exact || first.unwrap_or(target.name == name), next)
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
                assert_eq!(
                    affected_count(
                        &excluded,
                        [(parent.clone(), paths.as_slice())],
                        pane,
                        &comparison,
                    ),
                    expected,
                    "{fixture}, pane {pane}"
                );
            }
        }
    }
}

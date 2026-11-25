//! Pre-trash confirmation for a selection that covers hidden entries.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use iced::Element;
use iced::widget::{button, text};
use meld_files::FolderOptions;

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
/// A target's row key identifies descendants; its actual path gives this pane's spelling.
pub(super) fn affected_count<'a>(
    excluded: &[Vec<String>],
    targets: impl IntoIterator<Item = (Vec<String>, &'a Path)>,
    options: &FolderOptions,
) -> usize {
    if excluded.is_empty() {
        return 0;
    }
    let mut probe = Probe {
        options,
        directories: HashMap::new(),
    };
    let mut affected = HashSet::new();
    for (parent, path) in targets {
        for key in excluded.iter().map(Vec::as_slice) {
            if !affected.contains(key)
                && let Some(suffix) = key.strip_prefix(parent.as_slice())
                && !suffix.is_empty()
                && probe.may_contain(path, suffix)
            {
                affected.insert(key);
            }
        }
    }
    affected.len()
}

#[derive(Default)]
struct Listing {
    matches: HashMap<String, Vec<PathBuf>>,
    partial: bool,
}

impl Listing {
    fn read(path: &Path, options: &FolderOptions) -> Self {
        let mut listing = Self::default();
        // Trash moves a symlink itself, not the directory it points to.
        // Apply the same rule at every level below the actual target.
        let entries = fs::symlink_metadata(path).and_then(|meta| {
            if meta.is_dir() {
                fs::read_dir(path).map(Some)
            } else {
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
                                    .entry(options.name_key(name))
                                    .or_default()
                                    .push(entry.path());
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
    options: &'a FolderOptions,
    directories: HashMap<PathBuf, Listing>,
}

impl Probe<'_> {
    fn may_contain(&mut self, path: &Path, suffix: &[String]) -> bool {
        let [name, rest @ ..] = suffix else {
            return false;
        };
        let listing = self
            .directories
            .entry(path.to_owned())
            .or_insert_with(|| Listing::read(path, self.options));
        if listing.partial {
            // An incomplete listing cannot rule out a matching entry.
            return true;
        }
        let Some(matches) = listing.matches.get(&self.options.name_key(name)) else {
            return false;
        };
        // A leaf entry counts even when it is a dangling symlink.
        rest.is_empty()
            || matches
                .clone()
                .into_iter()
                .any(|path| self.may_contain(&path, rest))
    }
}

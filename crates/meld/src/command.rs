//! Window-level commands and their keyboard shortcuts (`accelerators.py`).
//!
//! A shortcut maps to one command; the active tab decides what a command
//! means for it (Alt+Left pushes a chunk in a file comparison and copies a
//! file in a folder comparison, F9 toggles the overview map or the console).

use iced::keyboard::{Key, Modifiers, key::Named};

mod bindings;
pub use bindings::{ACTIONS, Alternative, BindingError, Bindings, Chord, Context};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Quit,
    Help,
    Preferences,
    Find,
    FindNext,
    FindPrevious,
    FindReplace,
    GoToLine,
    NextChange,
    PreviousChange,
    NextPane,
    PreviousPane,
    OpenExternal,
    Undo,
    Redo,
    Refresh,
    Save,
    SaveAll,
    SaveAs,
    NextFile,
    PreviousFile,
    CloseTab,
    GearMenu,
    Fullscreen,
    NewTab,
    NewBlankFile2Way,
    NewBlankFile3Way,
    NewBlankFolder2Way,
    NewBlankFolder3Way,
    NextTab,
    PreviousTab,
    SelectTab(usize),
    Stop,
    Filter,
    PreviousConflict,
    NextConflict,
    PushLeft,
    PushRight,
    PullLeft,
    PullRight,
    CopyLeftUp,
    CopyRightUp,
    CopyLeftDown,
    CopyRightDown,
    DeleteChange,
    /// F9: the overview map in file comparisons, the console in VC views.
    TogglePanel,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Activate,
    Delete,
    Commit,
    SwapPanes,
    /// Excludes the selected folder rows from this comparison only (S1).
    ExcludeFromComparison,
}

/// Maps a key press to a command. Only key presses no widget consumed reach
/// this, so plain keys like Return and Delete only act when no text field
/// has focus.
pub fn from_key(key: &Key, modifiers: Modifiers) -> Option<Command> {
    use Command::*;

    let ctrl = modifiers.command();
    let shift = modifiers.shift();
    let alt = modifiers.alt();

    if let Key::Named(named) = key {
        let command = match (named, ctrl, alt, shift) {
            (Named::F1, false, false, false) => Help,
            (Named::F3, false, false, false) => FindNext,
            (Named::F3, false, false, true) => FindPrevious,
            (Named::F5, false, false, false) => Refresh,
            (Named::F7, false, true, false) => NextFile,
            (Named::F7, false, true, true) => PreviousFile,
            (Named::F8, false, false, false) => Filter,
            (Named::F9, false, false, false) => TogglePanel,
            (Named::F10, false, false, false) => GearMenu,
            (Named::F11, false, false, false) => Fullscreen,
            (Named::Escape, false, false, false) => Stop,
            (Named::ArrowDown, false, true, false) => NextChange,
            (Named::ArrowUp, false, true, false) => PreviousChange,
            (Named::PageDown, false, true, false) => NextPane,
            (Named::PageUp, false, true, false) => PreviousPane,
            (Named::PageDown, true, false, false) => NextTab,
            (Named::PageUp, true, false, false) => PreviousTab,
            (Named::Tab, true, false, false) => NextTab,
            (Named::Tab, true, false, true) => PreviousTab,
            (Named::ArrowLeft, false, true, false) => PushLeft,
            (Named::ArrowRight, false, true, false) => PushRight,
            (Named::ArrowRight, false, true, true) => PullLeft,
            (Named::ArrowLeft, false, true, true) => PullRight,
            (Named::Delete, false, true, false) => DeleteChange,
            (Named::Delete, false, false, false) => Delete,
            (Named::Enter, false, false, false) => Activate,
            _ => return None,
        };
        return Some(command);
    }

    let Key::Character(c) = key else {
        return None;
    };
    let c = c.to_lowercase();
    let command = match (c.as_str(), ctrl, alt, shift) {
        ("q", true, false, false) => Quit,
        (",", true, false, false) => Preferences,
        ("f", true, false, false) => Find,
        ("g", true, false, false) => FindNext,
        ("g", true, false, true) => FindPrevious,
        ("h", true, false, false) => FindReplace,
        ("i", true, false, false) => GoToLine,
        ("d", true, false, false) => NextChange,
        ("e", true, false, false) => PreviousChange,
        ("o", true, false, true) => OpenExternal,
        ("z", true, false, false) => Undo,
        ("z", true, false, true) => Redo,
        ("r", true, false, false) => Refresh,
        ("s", true, false, false) => Save,
        ("l", true, false, true) => SaveAll,
        ("s", true, false, true) => SaveAs,
        ("w", true, false, false) => CloseTab,
        ("n", true, false, false) => NewTab,
        ("j", true, false, false) => PreviousConflict,
        ("k", true, false, false) => NextConflict,
        ("[", false, true, false) => CopyLeftUp,
        ("]", false, true, false) => CopyRightUp,
        (";", false, true, false) => CopyLeftDown,
        ("'", false, true, false) => CopyRightDown,
        ("+" | "=", true, false, _) => ZoomIn,
        ("-", true, false, false) => ZoomOut,
        ("0", true, false, false) => ZoomReset,
        ("m", true, false, false) => Commit,
        ("\\", false, true, false) => SwapPanes,
        (d, false, true, false) if d.len() == 1 && d.as_bytes()[0].is_ascii_digit() => {
            let n = (d.as_bytes()[0] - b'0') as usize;
            SelectTab(if n == 0 { 9 } else { n - 1 })
        }
        _ => return None,
    };
    Some(command)
}

/// Legacy display fixture for regression tests.
#[cfg(test)]
pub type ShortcutGroup = (&'static str, Vec<(&'static str, &'static str)>);

#[cfg(test)]
pub fn shortcuts() -> Vec<ShortcutGroup> {
    vec![
        (
            trc!("shortcut window", "Windows and Tabs"),
            vec![
                ("Ctrl+N", trc!("shortcut window", "New comparison")),
                ("Ctrl+W", trc!("shortcut window", "Close a comparison")),
                ("Ctrl+Q", trc!("shortcut window", "Quit Meld")),
                (
                    "Ctrl+PgUp, Ctrl+Shift+Tab",
                    trc!("shortcut window", "Go to previous tab"),
                ),
                (
                    "Ctrl+PgDn, Ctrl+Tab",
                    trc!("shortcut window", "Go to next tab"),
                ),
                ("Alt+1…9", trc!("shortcut window", "Switch to tab")),
            ],
        ),
        (
            trc!("shortcut window", "General"),
            vec![
                ("F1", trc!("shortcut window", "Show help")),
                ("Ctrl+,", trc!("shortcut window", "Show preferences")),
                ("F10", trc!("shortcut window", "Open menu")),
                ("F11", trc!("shortcut window", "Fullscreen")),
            ],
        ),
        (
            trc!("shortcut window", "Common Actions"),
            vec![
                ("Escape", trc!("shortcut window", "Stop the current action")),
                ("Ctrl+R, F5", trc!("shortcut window", "Refresh comparison")),
                ("Ctrl+Shift+O", trc!("shortcut window", "Open externally")),
                ("F8", trc!("shortcut window", "Filters")),
                (
                    "Ctrl+= / Ctrl+- / Ctrl+0",
                    trc!("shortcut window", "Zoom in / out / reset"),
                ),
            ],
        ),
        (
            trc!("shortcut window", "Panes"),
            vec![
                (
                    "Alt+PgUp",
                    trc!("shortcut window", "Previous comparison pane"),
                ),
                ("Alt+PgDn", trc!("shortcut window", "Next comparison pane")),
                (
                    "Alt+\\",
                    trc!("shortcut window", "Swap left and right panes"),
                ),
            ],
        ),
        (
            trc!("shortcut window", "Changes"),
            vec![
                (
                    "Alt+Up, Ctrl+E",
                    trc!("shortcut window", "Go to previous change"),
                ),
                (
                    "Alt+Down, Ctrl+D",
                    trc!("shortcut window", "Go to next change"),
                ),
            ],
        ),
        (
            trc!("shortcut window", "Editing"),
            vec![
                ("Ctrl+Z", trc!("shortcut window", "Undo")),
                ("Ctrl+Shift+Z", trc!("shortcut window", "Redo")),
                ("Ctrl+F", trc!("shortcut window", "Find")),
                ("Ctrl+G, F3", trc!("shortcut window", "Find Next")),
                (
                    "Ctrl+Shift+G, Shift+F3",
                    trc!("shortcut window", "Find Previous"),
                ),
                ("Ctrl+H", trc!("shortcut window", "Replace")),
                ("Ctrl+I", trc!("shortcut window", "Go to line")),
            ],
        ),
        (
            trc!("shortcut window", "File comparison"),
            vec![
                ("Ctrl+S", trc!("shortcut window", "Save current file")),
                (
                    "Ctrl+Shift+S",
                    trc!("shortcut window", "Save current file to new path"),
                ),
                (
                    "Ctrl+Shift+L",
                    trc!("shortcut window", "Save all files in comparison"),
                ),
                ("Ctrl+J", trc!("shortcut window", "Previous conflict")),
                ("Ctrl+K", trc!("shortcut window", "Next conflict")),
                ("Alt+Left", trc!("shortcut window", "Push change to left")),
                ("Alt+Right", trc!("shortcut window", "Push change to right")),
                (
                    "Alt+Shift+Right",
                    trc!("shortcut window", "Pull change from left"),
                ),
                (
                    "Alt+Shift+Left",
                    trc!("shortcut window", "Pull change from right"),
                ),
                ("Alt+[", trc!("shortcut window", "Copy change above left")),
                ("Alt+;", trc!("shortcut window", "Copy change below left")),
                ("Alt+]", trc!("shortcut window", "Copy change above right")),
                ("Alt+'", trc!("shortcut window", "Copy change below right")),
                ("Alt+Delete", trc!("shortcut window", "Delete change")),
                ("F9", trc!("shortcut window", "Show overview map")),
            ],
        ),
        (
            trc!("shortcut window", "Folder comparison"),
            vec![
                ("Return", trc!("shortcut window", "Compare selected")),
                ("Alt+Left", trc!("shortcut window", "Copy to left")),
                ("Alt+Right", trc!("shortcut window", "Copy to right")),
                (
                    crate::ui::FOLDER_DELETE_SHORTCUT,
                    trc!("shortcut window", "Delete selected"),
                ),
            ],
        ),
        (
            trc!("shortcut window", "Version control comparison"),
            vec![
                (
                    "Ctrl+M",
                    trc!("shortcut window", "Commit to version control"),
                ),
                ("F9", trc!("shortcut window", "Show/hide console output")),
            ],
        ),
        (
            trc!("shortcut window", "Git Compare"),
            vec![(
                "Alt+F7 / Alt+Shift+F7",
                trc!("shortcut window", "Next / previous changed file"),
            )],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_exclude_command_is_one_editable_action_without_a_default() {
        let action = ACTIONS
            .iter()
            .find(|action| action.id == "exclude-from-comparison")
            .expect("the actions table lists the exclusion command (S1)");
        assert_eq!(
            (action.label)(),
            trc!("shortcut window", "Exclude from this comparison")
        );
        assert!(
            action.defaults().is_empty(),
            "the exclusion command has no default binding (S1)"
        );

        let bindings = Bindings::default();
        assert!(
            bindings.labels("exclude-from-comparison").is_none(),
            "no keys are shown before one is chosen (S1)"
        );
        assert_eq!(
            bindings.tip("Exclude from this comparison", "exclude-from-comparison"),
            "Exclude from this comparison"
        );
        let chord = Alternative::Custom(Chord::parse("Primary+Shift+H").unwrap());
        assert!(
            bindings
                .edited("exclude-from-comparison", Some(vec![chord.clone()]))
                .is_ok(),
            "the shortcuts editor can bind the command (S1)"
        );
        assert!(
            matches!(
                bindings.edited(
                    "exclude-from-comparison",
                    Some(vec![Alternative::Custom(
                        Chord::parse("Primary+S").unwrap()
                    )])
                ),
                Err(BindingError::Conflict {
                    action: "save",
                    context: Context::File
                })
            ),
            "the command is validated in file comparisons too (S1)"
        );
    }

    #[test]
    fn mac_shortcut_regression_preserves_global_shortcuts_and_return() {
        let command = Modifiers::COMMAND;
        for (key, expected) in [
            ("s", Command::Save),
            ("z", Command::Undo),
            ("f", Command::Find),
            ("i", Command::GoToLine),
            ("n", Command::NewTab),
            (",", Command::Preferences),
        ] {
            assert_eq!(
                from_key(&Key::Character(key.into()), command),
                Some(expected)
            );
        }
        assert_eq!(
            from_key(&Key::Named(Named::Enter), Modifiers::empty()),
            Some(Command::Activate)
        );
        assert_eq!(from_key(&Key::Named(Named::Backspace), command), None);
    }

    #[test]
    fn mac_shortcut_regression_folder_overlay_delete_is_contextual() {
        let groups = shortcuts();
        let folder = groups
            .iter()
            .find(|(heading, _)| *heading == trc!("shortcut window", "Folder comparison"))
            .unwrap();
        let file = groups
            .iter()
            .find(|(heading, _)| *heading == trc!("shortcut window", "File comparison"))
            .unwrap();
        let expected = if cfg!(target_os = "macos") {
            "Cmd+Delete"
        } else {
            "Delete"
        };
        assert!(folder.1.iter().any(|(keys, _)| *keys == expected));
        assert!(file.1.iter().any(|(keys, _)| *keys == "Alt+Delete"));
    }

    #[test]
    fn shortcut_unbound_help_does_not_dispatch() {
        let settings = meld_config::Settings::from_toml_str("[shortcuts]\nhelp = []").unwrap();
        assert!(settings.to_toml_string().unwrap().contains("help = []"));
        assert_eq!(
            Bindings::load(&settings.shortcuts).resolve(
                Context::New,
                &Key::Named(Named::F1),
                Modifiers::empty()
            ),
            None
        );
    }

    #[test]
    fn shortcut_individual_restore_and_overlapping_routes() {
        let custom = |chord| Alternative::Custom(Chord::parse(chord).unwrap());
        let defaults = Bindings::default();
        let changed = defaults
            .edited("refresh", Some(vec![custom("F6")]))
            .unwrap();
        let restored = changed
            .edited("refresh", Some(vec![custom("F6"), Alternative::Default(1)]))
            .unwrap();
        for (key, modifiers, command) in [
            (
                Key::Named(Named::F6),
                Modifiers::empty(),
                Some(Command::Refresh),
            ),
            (
                Key::Named(Named::F5),
                Modifiers::empty(),
                Some(Command::Refresh),
            ),
            (Key::Character("r".into()), Modifiers::COMMAND, None),
        ] {
            assert_eq!(restored.resolve(Context::File, &key, modifiers), command);
            assert_eq!(
                Bindings::load(&restored.overrides()).resolve(Context::File, &key, modifiers),
                command
            );
        }
        let edited = defaults
            .edited("push-left", Some(vec![custom("F6")]))
            .unwrap()
            .edited("folder-copy-left", Some(vec![custom("F6")]))
            .unwrap();
        assert_eq!(
            edited.resolve(Context::Folder, &Key::Named(Named::F6), Modifiers::empty()),
            Some(Command::PushLeft)
        );
        assert_eq!(
            edited.resolve(Context::GitDiff, &Key::Named(Named::F6), Modifiers::empty()),
            Some(Command::PushLeft)
        );
        assert!(matches!(
            edited.edited("help", Some(vec![custom("F6")])),
            Err(BindingError::Conflict { .. })
        ));
        assert!(matches!(
            edited.edited("folder-delete", Some(vec![custom("Backspace")])),
            Err(BindingError::Reserved { .. })
        ));
        assert!(matches!(
            edited.edited("help", Some(vec![custom("Primary+Shift+=")])),
            Err(BindingError::Conflict {
                action: "zoom-in",
                ..
            })
        ));
        let reassigned = defaults
            .edited("refresh", Some(vec![]))
            .unwrap()
            .edited("help", Some(vec![custom("F5")]))
            .unwrap();
        assert!(matches!(
            reassigned.edited("refresh", None),
            Err(BindingError::Conflict { action: "help", .. })
        ));
        let disk = meld_config::Settings::from_toml_str("indent-width = 3\n[shortcuts]\nquit = ['Invalid key']\nhelp = ['F10']\nrefresh = ['F6']").unwrap();
        let map = Bindings::load(&disk.shortcuts);
        assert_eq!(disk.indent_width, 3);
        assert_eq!(
            map.resolve(Context::Folder, &Key::Named(Named::F10), Modifiers::empty()),
            Some(Command::GearMenu)
        );
        assert_eq!(
            map.resolve(Context::Folder, &Key::Named(Named::F6), Modifiers::empty()),
            Some(Command::Refresh)
        );
    }

    #[test]
    fn maps_meld_accelerators() {
        let ctrl = Modifiers::COMMAND;
        assert_eq!(
            from_key(&Key::Character("s".into()), ctrl),
            Some(Command::Save)
        );
        assert_eq!(
            from_key(&Key::Character("S".into()), ctrl | Modifiers::SHIFT),
            Some(Command::SaveAs)
        );
        assert_eq!(
            from_key(&Key::Named(Named::ArrowDown), Modifiers::ALT),
            Some(Command::NextChange)
        );
        assert_eq!(
            from_key(
                &Key::Named(Named::ArrowLeft),
                Modifiers::ALT | Modifiers::SHIFT
            ),
            Some(Command::PullRight)
        );
        assert_eq!(
            from_key(&Key::Character("3".into()), Modifiers::ALT),
            Some(Command::SelectTab(2))
        );
        assert_eq!(
            from_key(&Key::Character("x".into()), Modifiers::empty()),
            None
        );
    }
}

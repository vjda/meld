use super::super::{
    Act, Action, Command, FileComparison, FileDiff, FindMessage, Message, Shared, TextBuffer, io,
};
use super::*;
use meld_widgets::{EditAction, Position};

fn lines(count: usize) -> Vec<String> {
    (0..count).map(|i| i.to_string()).collect()
}

fn recompute(folds: &mut Folds, panes: &[Vec<String>], context: usize) {
    recompute_filtered(folds, panes, context, false);
}

fn recompute_filtered(
    folds: &mut Folds,
    panes: &[Vec<String>],
    context: usize,
    ignore_blanks: bool,
) {
    let mut differ = Differ::new();
    differ.ignore_blanks = ignore_blanks;
    differ.set_sequences(panes).unwrap();
    let counts: Vec<_> = panes.iter().map(Vec::len).collect();
    folds.recompute(&differ, &counts, context);
}

fn hidden(folds: &Folds, pane: usize) -> Vec<Range<usize>> {
    folds.pane(pane).filter_map(|f| f.hidden).collect()
}

#[test]
fn identical_files_have_no_candidates_even_with_zero_context() {
    let mut folds = Folds::new(true);
    recompute(&mut folds, &[lines(20), lines(20)], 0);
    assert_eq!(folds.pane(0).count(), 0);
    recompute(&mut folds, &[lines(20), lines(20), lines(20)], 0);
    assert_eq!(folds.pane(1).count(), 0);
}

#[test]
fn ignored_blanks_stay_in_one_fold_with_per_pane_counts_and_shared_reveals() {
    let mut left = lines(29);
    left[4] = "first".into();
    left[24] = "last".into();
    for i in [27, 10, 2] {
        left.insert(i, String::new());
    }
    let panes = [left, lines(29)];
    let mut folds = Folds::new(true);
    recompute_filtered(&mut folds, &panes, 1, true);
    assert_eq!(hidden(&folds, 0), [0..4, 7..25, 28..32]);
    assert_eq!(hidden(&folds, 1), [0..3, 6..23, 26..29]);
    folds.reveal_more(1, true);
    folds.reveal_more(1, false);
    recompute_filtered(&mut folds, &panes, 1, true);
    assert_eq!(hidden(&folds, 0)[1], 12..20);
    assert_eq!(hidden(&folds, 1)[1], 11..18);
    // Five more would leave only two lines in pane 1. Expand both.
    folds.reveal_more(1, false);
    assert_eq!(hidden(&folds, 0), [0..4, 28..32]);
    assert_eq!(hidden(&folds, 1), [0..3, 26..29]);
    folds.toggle(1);
    assert_eq!(hidden(&folds, 1)[1], 6..23);
    assert!(folds.reveal_line(0, 24));
    assert_eq!(hidden(&folds, 1), [0..3, 26..29]);
}

#[test]
fn ignored_blanks_alone_do_not_create_folds_or_meet_the_minimum_for_another_pane() {
    let mut base = lines(10);
    base.insert(1, String::new());
    let mut panes = [lines(10), base];
    let mut folds = Folds::new(true);
    recompute_filtered(&mut folds, &panes, 1, true);
    assert_eq!(folds.pane(0).count(), 0);
    panes[0][3] = "changed".into();
    recompute_filtered(&mut folds, &panes, 1, true);
    assert_eq!(hidden(&folds, 0), [5..10]);
    assert_eq!(hidden(&folds, 1), [6..11]);
    recompute_filtered(&mut folds, &panes, 0, true);
    assert_eq!(hidden(&folds, 0), [0..3, 4..10]);
    assert_eq!(hidden(&folds, 1), [0..4, 5..11]);
    recompute(&mut folds, &panes, 0);
    assert_eq!(hidden(&folds, 0), [4..10]);
    assert_eq!(hidden(&folds, 1), [5..11]);
}

#[test]
fn three_way_keeps_both_insertions_visible_at_a_trimmed_base_boundary() {
    let mut left = lines(12);
    left.insert(6, "L".into());
    let mut base = lines(12);
    base.insert(6, String::new());
    let mut right = base.clone();
    right.splice(7..7, ["R1", "R2", "R3", "R4"].map(String::from));
    let mut folds = Folds::new(true);
    recompute_filtered(&mut folds, &[left, base, right], 3, true);
    assert_eq!(hidden(&folds, 0), [0..3, 10..13]);
    assert_eq!(hidden(&folds, 1), [0..4, 10..13]);
    assert_eq!(hidden(&folds, 2), [0..4, 14..17]);
}

#[test]
fn three_way_keeps_context_after_an_insertion_and_replacement_at_the_same_boundary() {
    let mut left = lines(13);
    left.splice(6..6, ["L1", "L2", "L3", "L4"].map(String::from));
    let mut right = lines(13);
    right[6] = "changed".into();
    let mut folds = Folds::new(true);
    recompute(&mut folds, &[left, lines(13), right], 3);
    assert_eq!(hidden(&folds, 0), [0..3, 14..17]);
    assert_eq!(hidden(&folds, 1), [0..3, 10..13]);
    assert_eq!(hidden(&folds, 2), [0..3, 10..13]);
}

#[test]
fn three_way_maps_one_sided_changes_across_ignored_blanks() {
    let mut left = lines(30);
    left[9] = "left".into();
    left.insert(14, String::new());
    let mut right = lines(30);
    right[19] = "right".into();
    right.insert(4, String::new());
    let mut base = lines(30);
    base.insert(25, String::new());
    let mut folds = Folds::new(true);
    recompute_filtered(&mut folds, &[left, base, right], 1, true);
    assert_eq!(hidden(&folds, 0), [0..8, 11..19, 22..31]);
    assert_eq!(hidden(&folds, 1), [0..8, 11..18, 21..31]);
    assert_eq!(hidden(&folds, 2), [0..9, 12..19, 22..31]);
    assert!(folds.reveal_line(2, 8));
    for pane in 0..3 {
        assert_eq!(folds.pane(pane).next().unwrap().hidden, None);
    }
}

#[test]
fn keep_context_only_at_changes_and_require_three_remaining_lines() {
    let mut left = lines(35);
    for line in [6, 10, 19, 29] {
        left[line] = "changed".into();
    }
    let panes = [left, lines(35)];
    let mut folds = Folds::new(true);
    recompute(&mut folds, &panes, 3);
    // The first two contexts overlap. The next gap and tail leave two lines.
    assert_eq!(hidden(&folds, 0), [0..3, 23..26]);
    assert_eq!(hidden(&folds, 1), [0..3, 23..26]);
    recompute(&mut folds, &panes, 0);
    assert_eq!(hidden(&folds, 0), [0..6, 7..10, 11..19, 20..29, 30..35]);
    recompute(&mut folds, &panes, 100);
    assert_eq!(folds.pane(0).count(), 0);
}

#[test]
fn insertions_at_both_file_edges_still_get_context() {
    let mut left = lines(12);
    left.insert(0, "before".into());
    left.push("after".into());
    let mut folds = Folds::new(true);
    recompute(&mut folds, &[left, lines(12)], 2);
    assert_eq!(hidden(&folds, 0), [3..11]);
    assert_eq!(hidden(&folds, 1), [2..10]);
}

#[test]
fn three_way_intersects_one_sided_edits_and_overlapping_changes() {
    let mut left = lines(40);
    left.insert(5, "extra".into());
    left[22..25].fill("left".into());
    let mut right = lines(40);
    right[23..26].fill("right".into());
    right.drain(12..14);
    let mut folds = Folds::new(true);
    recompute(&mut folds, &[left, lines(40), right], 1);
    assert_eq!(hidden(&folds, 0), [0..4, 7..12, 16..21, 28..41]);
    assert_eq!(hidden(&folds, 1), [0..4, 6..11, 15..20, 27..40]);
    assert_eq!(hidden(&folds, 2), [0..4, 6..11, 13..18, 25..38]);
    folds.toggle(2);
    assert_eq!(hidden(&folds, 0), [0..4, 7..12, 28..41]);
    assert_eq!(hidden(&folds, 1), [0..4, 6..11, 27..40]);
    assert_eq!(hidden(&folds, 2), [0..4, 6..11, 25..38]);
}

#[test]
fn expanded_candidates_support_manual_folding_and_reveal_in_side_coordinates() {
    let mut left = lines(20);
    left.insert(6, "extra".into());
    let panes = [left, lines(20)];
    let mut folds = Folds::new(false);
    recompute(&mut folds, &panes, 1);
    assert!(hidden(&folds, 0).is_empty());
    assert_eq!(folds.pane(0).nth(1).unwrap().candidate, 8..21);
    folds.toggle(1);
    recompute(&mut folds, &panes, 2);
    assert_eq!(hidden(&folds, 0), [9..21]);
    assert_eq!(hidden(&folds, 1), [8..20]);
    assert!(!folds.reveal_line(0, 8));
    assert!(folds.reveal_line(0, 20));
    assert!(hidden(&folds, 1).is_empty());
    folds.set_all(true);
    assert_eq!(hidden(&folds, 1), [0..4, 8..20]);
    folds.set_all(false);
    assert!(hidden(&folds, 0).is_empty());
    assert_eq!(folds.pane(1).count(), 2);
}

#[test]
fn reveal_five_from_either_end_then_expand_a_short_remainder() {
    let mut left = lines(18);
    left.insert(0, "extra".into());
    let panes = [left, lines(18)];
    let mut folds = Folds::new(true);
    recompute(&mut folds, &panes, 1);
    folds.reveal_more(0, true);
    assert_eq!(hidden(&folds, 0), [7..19]);
    folds.reveal_more(0, false);
    recompute(&mut folds, &panes, 1);
    assert_eq!(
        folds.pane(1).next(),
        Some(Fold {
            candidate: 1..18,
            hidden: Some(6..13),
        })
    );
    folds.reveal_more(0, false);
    assert!(hidden(&folds, 0).is_empty());
    folds.toggle(0);
    assert_eq!(hidden(&folds, 1), [1..18]);
}

#[test]
fn manual_expansion_survives_a_new_change_splitting_the_run() {
    let mut left = lines(32);
    left[7] = "first".into();
    let mut folds = Folds::new(true);
    recompute(&mut folds, &[left.clone(), lines(32)], 1);
    folds.toggle(1);
    left[16] = "second".into();
    recompute(&mut folds, &[left, lines(32)], 2);
    assert_eq!(folds.pane(1).count(), 3);
    assert_eq!(hidden(&folds, 1), [0..5]);
    folds.set_all(true);
    assert_eq!(hidden(&folds, 1), [0..5, 10..14, 19..32]);
}

/// Deliver an initial comparison as the file loader does, without disk I/O.
fn comparison(n: usize, collapsed: bool) -> (FileDiff, Shared) {
    let mut shared = Shared::for_test();
    shared.settings.collapse_unchanged = collapsed;
    let mut diff = FileDiff::with_panes(n, &shared);
    let mut buffers = Vec::new();
    for (i, pane) in diff.panes.iter_mut().enumerate() {
        let mut text = lines(50);
        if i == 0 {
            text[20] = "changed".into();
        }
        buffers.push(TextBuffer::from_text(&text.join("\n")));
        pane.buffer.set_lines(text);
    }
    let (cmp, _) = FileComparison::new_cancellable(buffers, vec![], false, &|| false).unwrap();
    let done = io::DiffDone {
        kind: io::DiffKind::Initial,
        comparison: Box::new(cmp),
        languages: None,
        self_compare: None,
    };
    let _ = diff.update(
        Message::Diffed(0, Ok(Box::new(done))),
        &mut shared,
        &mut vec![],
    );
    (diff, shared)
}

#[test]
fn expanding_a_region_survives_an_insertion_larger_than_the_region_in_the_base() {
    let (mut diff, mut shared) = comparison(2, true);
    assert_eq!(diff.cursor_line(), Some((1, 20)));
    let _ = diff.update(
        Message::Pane(1, Action::ToggleFold(1)),
        &mut shared,
        &mut vec![],
    );
    let _ = diff.update(
        Message::Paste(1, Some("extra\n".repeat(30))),
        &mut shared,
        &mut vec![],
    );
    for (pane, range) in [(0, 24..50), (1, 54..80)] {
        let folds = diff.panes[pane].wrap.folds();
        assert_eq!(folds[0].hidden, Some(0..17));
        assert_eq!(folds[1].candidate, range);
        assert_eq!(folds[1].hidden, None);
    }
}

#[test]
fn expanding_resyncs_the_shorter_pane_without_moving_the_scroll_source() {
    for locked in [false, true] {
        let (mut diff, mut shared) = comparison(2, true);
        let lh = diff.pane_geometry(1).unwrap().line_height;
        let size = iced::Size::new(400.0, lh * 10.0);
        for message in [
            Message::Pane(0, Action::Resized(size)),
            Message::Pane(1, Action::Resized(size)),
            Message::Paste(1, Some("extra\n".repeat(20))),
            Message::Pane(
                1,
                Action::Scrolled {
                    x: 0.0,
                    y: 8.0 * lh,
                },
            ),
        ] {
            let _ = diff.update(message, &mut shared, &mut vec![]);
        }
        if locked {
            let _ = diff.update(
                Message::Act(Act::ToggleLockScrolling),
                &mut shared,
                &mut vec![],
            );
        }
        let anchor = diff.pane_geometry(1).unwrap().line_y(24);
        assert_eq!(anchor, 0.0);
        let _ = diff.command(Command::ExpandUnchanged, &mut shared, &mut vec![]);
        assert_eq!(diff.pane_geometry(1).unwrap().line_y(24), anchor);
        let left = diff.pane_geometry(0).unwrap();
        if locked {
            assert_eq!(left.scroll_y, 0.0);
        } else {
            assert!((0.0..size.height).contains(&left.line_y(20)));
        }
    }
}

#[test]
fn gutter_and_bar_actions_preserve_cursor_and_synchronize_three_panes() {
    let (mut diff, mut shared) = comparison(3, false);
    let cursor = diff.cursor_line();
    assert_eq!(cursor, Some((1, 20)));
    for (action, expected) in [
        (Action::ToggleFold(0), Some(0..17)),
        (
            Action::RevealFold {
                index: 0,
                from_start: true,
            },
            Some(5..17),
        ),
        (
            Action::RevealFold {
                index: 0,
                from_start: false,
            },
            Some(5..12),
        ),
        (Action::ToggleFold(0), None),
    ] {
        let _ = diff.update(Message::Pane(2, action), &mut shared, &mut vec![]);
        assert_eq!(diff.cursor_line(), cursor);
        for p in &diff.panes {
            assert_eq!(p.wrap.folds()[0].hidden, expected);
            assert_eq!(p.wrap.folds()[1].hidden, None);
        }
        assert!(diff.unsaved().is_empty());
    }
}

#[test]
fn fold_shortcuts_keep_the_fractional_scroll_anchor_and_leave_other_tabs_alone() {
    use crate::command::{Bindings, Context};
    use iced::keyboard::{Key, Modifiers, key::Named};
    let (mut diff, mut shared) = comparison(2, false);
    let (other, _) = comparison(2, false);
    let keys = Bindings::load(
        &[
            ("collapse-unchanged".into(), vec!["F6".into()]),
            ("expand-unchanged".into(), vec!["F7".into()]),
        ]
        .into(),
    );
    let lh = diff.pane_geometry(0).unwrap().line_height;
    for i in 0..2 {
        let _ = diff.update(
            Message::Pane(i, Action::Resized(iced::Size::new(200.0, lh * 4.0))),
            &mut shared,
            &mut vec![],
        );
    }
    let _ = diff.update(
        Message::Pane(
            0,
            Action::Scrolled {
                x: 7.0,
                y: lh * 18.0 + 0.5,
            },
        ),
        &mut shared,
        &mut vec![],
    );
    for (key, collapsed) in [(Named::F6, true), (Named::F7, false)] {
        let resolve = |scope| keys.resolve(scope, &Key::Named(key), Modifiers::empty());
        assert_eq!(resolve(Context::Folder), None);
        let command = resolve(Context::File).unwrap();
        assert_eq!(resolve(Context::GitDiff), Some(command));
        let mut events = vec![];
        let _ = diff.command(command, &mut shared, &mut events);
        let g = diff.pane_geometry(0).unwrap();
        assert_eq!(g.wrap.is_some(), collapsed);
        assert_eq!(g.line_y(18), -0.5);
        assert_eq!(diff.panes[0].scroll.x, 7.0);
        assert!(events.is_empty());
        assert!(!shared.settings.collapse_unchanged);
        assert!(other.pane_geometry(0).unwrap().wrap.is_none());
    }
}

#[test]
fn temporary_context_survives_unrelated_settings_until_the_preference_changes() {
    let (mut diff, mut shared) = comparison(2, false);
    let mut events = vec![];
    let _ = diff.update(
        Message::Act(Act::SetContextLines(0)),
        &mut shared,
        &mut events,
    );
    let _ = diff.command(Command::CollapseUnchanged, &mut shared, &mut events);
    assert!(events.is_empty());
    assert_eq!(shared.settings.context_lines, 3);
    shared.settings.show_line_numbers = !shared.settings.show_line_numbers;
    let _ = diff.settings_changed(&shared);
    assert_eq!(diff.panes[1].wrap.folds()[0].hidden, Some(0..20));
    shared.settings.context_lines = 5;
    let _ = diff.settings_changed(&shared);
    assert_eq!(diff.panes[1].wrap.folds()[0].hidden, Some(0..15));
    let _ = diff.update(
        Message::Act(Act::SetContextLines(100)),
        &mut shared,
        &mut events,
    );
    assert!(diff.panes[1].wrap.folds().is_empty());
    assert_eq!(shared.settings.context_lines, 5);
}

#[test]
fn paste_replaces_a_folded_selection_once_and_undo_restores_the_text() {
    let (mut diff, mut shared) = comparison(2, false);
    for message in [
        Message::Find(FindMessage::Text("42".into())),
        Message::Act(Act::SetAllCollapsed(true)),
    ] {
        let _ = diff.update(message, &mut shared, &mut vec![]);
    }
    assert_eq!(diff.panes[1].buffer.selected_text().as_deref(), Some("42"));
    assert!(diff.panes[1].wrap.hidden_range(42).is_some());
    let _ = diff.update(
        Message::Paste(1, Some("replacement".into())),
        &mut shared,
        &mut vec![],
    );
    assert_eq!(diff.panes[1].buffer.line(42), "replacement");
    assert!(diff.panes[1].buffer.selection().is_none());
    assert!(diff.panes[1].wrap.hidden_range(42).is_none());
    let _ = diff.command(Command::Undo, &mut shared, &mut vec![]);
    assert_eq!(diff.panes[1].buffer.lines(), lines(50));
    assert!(diff.unsaved().is_empty());
}

#[test]
fn search_and_go_to_line_reveal_targets_before_centering() {
    let (mut diff, mut shared) = comparison(2, true);
    assert_eq!(diff.panes[0].wrap.folds()[1].hidden, Some(24..50));
    let _ = diff.update(
        Message::Find(FindMessage::Text("42".into())),
        &mut shared,
        &mut vec![],
    );
    assert_eq!(diff.panes[1].buffer.selected_text().as_deref(), Some("42"));
    assert_eq!(diff.panes[0].wrap.folds()[1].hidden, None);
    assert_eq!(diff.panes[0].wrap.folds()[0].hidden, Some(0..17));
    let _ = diff.command(Command::GoToLine, &mut shared, &mut vec![]);
    let _ = diff.update(Message::GoToLine("8".into()), &mut shared, &mut vec![]);
    assert_eq!(diff.cursor_line(), Some((1, 7)));
    assert!(diff.pane_geometry(0).unwrap().wrap.is_none());
}

#[test]
fn first_input_at_a_hidden_caret_reveals_and_edits_exactly_once() {
    for (input, expected) in [
        (
            Message::Pane(1, Action::Edit(EditAction::Insert('x'))),
            "x6",
        ),
        (Message::Paste(1, Some("paste".into())), "paste6"),
    ] {
        let (mut diff, mut shared) = comparison(2, false);
        let pos = Position::new(6, 0);
        for action in [Action::Click(pos), Action::ToggleFold(0)] {
            let _ = diff.update(Message::Pane(1, action), &mut shared, &mut vec![]);
        }
        assert_eq!(diff.panes[1].buffer.cursor(), pos);
        assert!(diff.panes[1].wrap.hidden_range(6).is_some());
        let _ = diff.update(input, &mut shared, &mut vec![]);
        assert_eq!(diff.panes[1].buffer.line(6), expected);
        assert!(diff.panes.iter().all(|p| p.wrap.hidden_range(6).is_none()));
        let _ = diff.command(Command::Undo, &mut shared, &mut vec![]);
        assert_eq!(diff.panes[1].buffer.lines(), lines(50));
        assert_eq!(diff.panes[1].buffer.cursor(), pos);
        assert!(diff.unsaved().is_empty());
        assert!(diff.panes[1].wrap.hidden_range(6).is_none());
        let _ = diff.command(Command::Redo, &mut shared, &mut vec![]);
        assert_eq!(diff.panes[1].buffer.line(6), expected);
    }
}

#[test]
fn shrinking_to_one_line_discards_the_fold_at_eof_and_undo_restores_the_text() {
    let (mut diff, mut shared) = comparison(2, true);
    assert!(diff.panes[1].wrap.hidden_range(49).is_some());
    let _ = diff.update(
        Message::Pane(1, Action::SelectAll),
        &mut shared,
        &mut vec![],
    );
    assert_eq!(
        diff.panes[1].buffer.selected_text(),
        Some(lines(50).join("\n"))
    );
    let _ = diff.update(
        Message::Paste(1, Some("single".into())),
        &mut shared,
        &mut vec![],
    );
    assert_eq!(diff.panes[1].buffer.lines(), ["single"]);
    let g = diff.pane_geometry(1).unwrap();
    assert_eq!(g.line_count, 1);
    assert_eq!(g.line_y(1) - g.line_y(0), g.line_height);
    assert!(g.wrap.is_none());
    assert!(diff.panes.iter().all(|p| p.wrap.folds().is_empty()));
    let _ = diff.command(Command::Undo, &mut shared, &mut vec![]);
    assert_eq!(diff.panes[1].buffer.lines(), lines(50));
    // Undo restores the end of the old selection, not the current change.
    let _ = diff.command(Command::PreviousChange, &mut shared, &mut vec![]);
    assert_eq!(diff.cursor_line(), Some((1, 20)));
    let _ = diff.command(Command::PullLeft, &mut shared, &mut vec![]);
    assert_eq!(diff.panes[1].buffer.lines(), diff.panes[0].buffer.lines());
    assert!(diff.panes.iter().all(|p| p.wrap.folds().is_empty()));
}

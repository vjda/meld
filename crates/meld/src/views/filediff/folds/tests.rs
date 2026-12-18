use super::*;

fn lines(count: usize) -> Vec<String> {
    (0..count).map(|i| i.to_string()).collect()
}

fn recompute(folds: &mut Folds, panes: &[Vec<String>], context: usize) {
    let mut differ = Differ::new();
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

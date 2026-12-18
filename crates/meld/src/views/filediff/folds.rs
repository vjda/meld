//! Synchronized unchanged regions in real, zero-based line coordinates.

use std::ops::Range;

use meld_diff::{Differ, MergedChunk};
use meld_widgets::Fold;

use super::chunks::pair_chunk;

const MIN_LINES: usize = 3;
const REVEAL_LINES: usize = 5;

/// A shared region has one length and one hidden range relative to its start.
#[derive(Debug)]
struct Region {
    starts: [usize; 3],
    len: usize,
    hidden: Option<Range<usize>>,
}

impl Region {
    fn fold(&self, pane: usize) -> Fold {
        let start = self.starts[pane];
        Fold {
            candidate: start..start + self.len,
            hidden: self.hidden.as_ref().map(|r| start + r.start..start + r.end),
        }
    }

    fn set_collapsed(&mut self, collapsed: bool) {
        self.hidden = collapsed.then_some(0..self.len);
    }
}

/// Equal spans between pane 1 and one neighbour. Trim context only at
/// changes, including zero-width changes at the very start or end.
fn gaps(
    changes: &[MergedChunk],
    pane: usize,
    counts: &[usize],
    context: usize,
) -> impl Iterator<Item = (Range<usize>, usize)> {
    let base_len = counts[1];
    let side_len = counts.get(pane).copied().unwrap_or(base_len);
    let (mut base, mut side, mut leading) = (0, 0, 0);
    changes
        .iter()
        .filter_map(move |m| pair_chunk(m, 1, pane))
        .map(Some)
        .chain([None])
        .filter_map(move |change| {
            let (end, side_end, trailing) = change
                .map(|c| (c.start_a, c.start_b, context))
                .unwrap_or((base_len, side_len, 0));
            // Ignored blank lines can leave unequal gaps. Their alignment
            // is ambiguous, so do not project one onto the other.
            let aligned = end.checked_sub(base) == side_end.checked_sub(side);
            let range = base + leading..end.saturating_sub(trailing);
            let start = side + leading;
            if let Some(c) = change {
                (base, side, leading) = (c.end_a, c.end_b, context);
            }
            (aligned && range.len() >= MIN_LINES).then_some((range, start))
        })
}

/// Intersect both streams in pane 1 coordinates. An absent right pane
/// contributes a single uninterrupted span of the base file.
fn plan(changes: &[MergedChunk], counts: &[usize], context: usize) -> Vec<Region> {
    let mut regions = Vec::new();
    if changes.is_empty() || counts.len() < 2 {
        return regions;
    }
    let mut right = gaps(changes, 2, counts, context).peekable();
    for (a, left_start) in gaps(changes, 0, counts, context) {
        while let Some((b, right_start)) = right.peek() {
            let start = a.start.max(b.start);
            let len = a.end.min(b.end).saturating_sub(start);
            if len >= MIN_LINES {
                let left = left_start + (start - a.start);
                let right = right_start + (start - b.start);
                regions.push(Region {
                    starts: [left, start, right],
                    len,
                    hidden: None,
                });
            }
            if b.end > a.end {
                break;
            }
            right.next();
        }
    }
    regions
}

#[derive(Debug)]
pub struct Folds {
    collapsed: bool,
    base_len: usize,
    regions: Vec<Region>,
}

impl Folds {
    pub fn new(collapsed: bool) -> Self {
        Self {
            collapsed,
            base_len: 0,
            regions: Vec::new(),
        }
    }

    /// A different file cannot inherit overrides from the previous comparison.
    pub fn clear(&mut self) {
        self.regions.clear();
    }

    /// Match overrides by overlap, not by index. A new change can split
    /// an expanded region into two or shift the indices of later regions.
    pub fn recompute(&mut self, differ: &Differ, counts: &[usize], context: usize) {
        let mut regions = plan(differ.all_changes(), counts, context);
        // An edit changes one pane. If it shifted base coordinates, match
        // overrides on the unchanged left pane instead.
        let base_len = counts.get(1).copied().unwrap_or_default();
        let anchor = if base_len == self.base_len { 1 } else { 0 };
        self.base_len = base_len;
        let mut overrides = self
            .regions
            .iter()
            .filter(|r| {
                r.hidden.is_some() != self.collapsed
                    || r.hidden.as_ref().is_some_and(|h| h.len() < r.len)
            })
            .peekable();
        for region in &mut regions {
            let start = region.starts[anchor];
            while overrides
                .peek()
                .is_some_and(|r| r.starts[anchor] + r.len <= start)
            {
                overrides.next();
            }
            if let Some(old) = overrides.peek()
                && old.starts[anchor] < start + region.len
            {
                // Keep the number of lines revealed at each edge.
                region.hidden = old.hidden.as_ref().and_then(|h| {
                    let range = h.start..region.len.saturating_sub(old.len - h.end);
                    (range.len() >= MIN_LINES).then_some(range)
                });
            } else {
                region.set_collapsed(self.collapsed);
            }
        }
        self.regions = regions;
    }

    /// Enumerate before filtering: expanded regions retain their shared index.
    pub fn pane(&self, pane: usize) -> impl Iterator<Item = Fold> {
        self.regions.iter().map(move |r| r.fold(pane))
    }

    pub fn set_all(&mut self, collapsed: bool) {
        self.collapsed = collapsed;
        for region in &mut self.regions {
            region.set_collapsed(collapsed);
        }
    }

    pub fn toggle(&mut self, index: usize) {
        if let Some(region) = self.regions.get_mut(index) {
            region.set_collapsed(region.hidden.is_none());
        }
    }

    pub fn reveal_more(&mut self, index: usize, from_start: bool) {
        let Some(region) = self.regions.get_mut(index) else {
            return;
        };
        let Some(hidden) = &mut region.hidden else {
            return;
        };
        if hidden.len() < REVEAL_LINES + MIN_LINES {
            region.hidden = None;
        } else if from_start {
            hidden.start += REVEAL_LINES;
        } else {
            hidden.end -= REVEAL_LINES;
        }
    }

    /// Return whether a hidden line became visible in all panes.
    pub fn reveal_line(&mut self, pane: usize, line: usize) -> bool {
        self.reveal_lines(pane, line..line.saturating_add(1))
    }

    /// A multiline match may cross several collapsed regions.
    pub fn reveal_lines(&mut self, pane: usize, lines: Range<usize>) -> bool {
        let i = self
            .regions
            .partition_point(|r| r.starts[pane] + r.len <= lines.start);
        let mut changed = false;
        for region in &mut self.regions[i..] {
            if region.starts[pane] >= lines.end {
                break;
            }
            if region
                .fold(pane)
                .hidden
                .is_some_and(|h| h.start < lines.end && lines.start < h.end)
            {
                region.hidden = None;
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests;

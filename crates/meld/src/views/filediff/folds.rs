//! Synchronized unchanged regions in real, zero-based line coordinates.

use std::ops::Range;

use meld_diff::{Differ, merged_chunk_order};
use meld_widgets::Fold;

use super::chunks::pair_chunk;

const MIN_LINES: usize = 3;
const REVEAL_LINES: usize = 5;

/// Candidates share the number of lines revealed at each edge, not their length.
#[derive(Debug)]
struct Region {
    candidates: [Range<usize>; 3],
    revealed: Option<(usize, usize)>, // None when fully expanded
}

impl Region {
    fn fold(&self, pane: usize) -> Fold {
        let candidate = self.candidates[pane].clone();
        let hidden = self
            .revealed
            .map(|(top, bottom)| candidate.start + top..candidate.end - bottom);
        Fold { candidate, hidden }
    }

    fn set_collapsed(&mut self, collapsed: bool) {
        self.revealed = collapsed.then_some((0, 0));
    }

    fn set_revealed(&mut self, top: usize, bottom: usize) {
        self.revealed = self
            .candidates
            .iter()
            .all(|r| r.len() >= top + bottom + MIN_LINES)
            .then_some((top, bottom));
    }
}

/// Only filtered changes split a region. Keep context in each pane's real lines.
fn plan(differ: &Differ, counts: &[usize], context: usize) -> Vec<Region> {
    let mut regions = Vec::new();
    if differ.all_changes().is_empty() || counts.len() < 2 {
        return regions;
    }
    // In a two-way comparison the unused right pane mirrors the base.
    let lengths = [
        counts[0],
        counts[1],
        counts.get(2).copied().unwrap_or(counts[1]),
    ];
    let mut add_gap = |starts: [usize; 3], ends: [usize; 3], trailing: usize| {
        let candidates = std::array::from_fn(|i| starts[i]..ends[i].saturating_sub(trailing));
        if candidates.iter().all(|r| r.len() >= MIN_LINES) {
            regions.push(Region {
                candidates,
                revealed: None,
            });
        }
    };
    let mut starts = [0; 3];
    // Trimming blanks can put separate insertions at the same base boundary.
    // Use each pane's explicit span before projecting any missing side.
    for group in differ
        .all_changes()
        .chunk_by(|a, b| merged_chunk_order(a) == merged_chunk_order(b))
    {
        let Some(change) = group
            .iter()
            .filter_map(|m| m[0].or(m[1]))
            .max_by_key(|c| c.end_a)
        else {
            continue;
        };
        let base = change.start_a..change.end_a;
        let side = |pane| {
            let mut chunks = group.iter().filter_map(|m| pair_chunk(m, 1, pane));
            if let Some(first) = chunks.next() {
                let last = chunks.next_back().unwrap_or(first);
                // An insertion can precede a replacement on the other side.
                return first.start_b..last.end_b + (base.end - last.end_a);
            }
            // The opposite pane matches the base across this change, but
            // ignored blank lines before it can shift the entire span.
            let start = differ.map_base_line(pane, base.start);
            start..start + base.len()
        };
        let spans = [side(0), base.clone(), side(2)];
        add_gap(starts, spans.each_ref().map(|r| r.start), context);
        starts = spans.map(|r| r.end + context);
    }
    add_gap(starts, lengths, 0);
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
        let mut regions = plan(differ, counts, context);
        // An edit changes one pane. If it shifted base coordinates, match
        // overrides on the unchanged left pane instead.
        let base_len = counts.get(1).copied().unwrap_or_default();
        let anchor = if base_len == self.base_len { 1 } else { 0 };
        self.base_len = base_len;
        let mut overrides = self
            .regions
            .iter()
            .filter(|r| {
                r.revealed.is_some() != self.collapsed
                    || r.revealed.is_some_and(|edges| edges != (0, 0))
            })
            .peekable();
        for region in &mut regions {
            let candidate = &region.candidates[anchor];
            while overrides
                .peek()
                .is_some_and(|r| r.candidates[anchor].end <= candidate.start)
            {
                overrides.next();
            }
            if let Some(old) = overrides.peek()
                && old.candidates[anchor].start < candidate.end
            {
                if let Some((top, bottom)) = old.revealed {
                    region.set_revealed(top, bottom);
                }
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
            region.set_collapsed(region.revealed.is_none());
        }
    }

    pub fn reveal_more(&mut self, index: usize, from_start: bool) {
        let Some(region) = self.regions.get_mut(index) else {
            return;
        };
        let Some((top, bottom)) = region.revealed else {
            return;
        };
        if from_start {
            region.set_revealed(top + REVEAL_LINES, bottom);
        } else {
            region.set_revealed(top, bottom + REVEAL_LINES);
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
            .partition_point(|r| r.candidates[pane].end <= lines.start);
        let mut changed = false;
        for region in &mut self.regions[i..] {
            if region.candidates[pane].start >= lines.end {
                break;
            }
            if region
                .fold(pane)
                .hidden
                .is_some_and(|h| h.start < lines.end && lines.start < h.end)
            {
                region.set_collapsed(false);
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests;

//! A code view/editor for one side of a comparison (replaces
//! `MeldSourceView` and `GutterRendererChunkLines`).
//!
//! The application owns a [`Buffer`] and the scroll offsets. The widget
//! draws only the visible lines, caches shaped paragraphs per line, and
//! emits [`Action`]s:
//!
//! - text/cursor actions go to [`Buffer::perform`], which returns the
//!   [`Edit`](crate::buffer::Edit) for the diff engine, undo stack and
//!   [`Highlighter::edit`];
//! - [`Action::Scrolled`] carries the new (clamped) scroll offsets; the
//!   application stores them and syncs the other panes (see
//!   [`crate::scroll_sync`]). The pane also emits `Scrolled` by itself to
//!   reveal the cursor after it moved;
//! - [`Action::Resized`] reports the text area size so the application
//!   knows the page height for syncing and the chunk map.
//!
//! The pane draws no vertical scrollbar: Meld's [`chunk_map`](crate::chunk_map)
//! overview next to it is the vertical scrolling control. A thin horizontal
//! scrollbar appears at the bottom when lines are wider than the view.
//!
//! With a [`WrapLayout`] that wraps ([`TextPane::wrap`]), long lines are
//! laid out on several visual rows: the pane reports how many character
//! cells fit a row with [`Action::WrapColumns`], draws, hit-tests and
//! moves the cursor up and down by visual row, numbers only the first row
//! of each line, and shows no horizontal scrollbar. Pass the same layout
//! to the link maps, gutters, chunk maps and [`crate::scroll_sync`] so
//! everything stays aligned.
//!
//! Fold candidates in the layout add gutter controls. A hidden range
//! occupies one clickable row. Handle [`Action::ToggleFold`] and
//! [`Action::RevealFold`] in the application, not the document.
//!
//! Key presses the pane does not act on (Command/Ctrl+S, Command/Ctrl+Z,
//! Alt+arrows, F-keys, Escape, ...) are left uncaptured so that
//! `iced::keyboard::listen()` sees them.

mod folds;

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use iced::advanced::clipboard::{self, Clipboard};
use iced::advanced::input_method::{self, InputMethod};
use iced::advanced::layout::{self, Layout};
use iced::advanced::renderer::{self, Quad};
use iced::advanced::text::{self, Span};
use iced::advanced::widget::{self, Tree, Widget, operation, tree};
use iced::advanced::{Shell, mouse};
use iced::keyboard::{self, key};
use iced::time::Instant;
use iced::{
    Border, Color, Element, Event, Font, Length, Pixels, Point, Rectangle, Size, Vector, window,
};
use unicode_segmentation::UnicodeSegmentation;

pub use crate::buffer::{Action, Buffer, EditAction, Motion, Position};
use crate::buffer::{char_len, column_for_display};
use crate::chunk::{InlineHighlight, LineFlash, LineHighlight};
use crate::highlight::Highlighter;
use crate::style::{PaneStyle, TextStyle};
use crate::wrap::{WrapLayout, or_identity, wrap_line};

/// Text size and line height in logical pixels. Use the same metrics for
/// the panes, link maps and gutters so that they line up.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    /// Font size.
    pub text_size: f32,
    /// Height of one line.
    pub line_height: f32,
}

impl Metrics {
    /// Metrics for a text size, with a line height of 1.35× rounded to
    /// whole pixels.
    pub fn new(text_size: f32) -> Self {
        Self::with_line_height(text_size, 1.35)
    }

    /// Metrics for a line height given as a multiple of the text size.
    pub fn with_line_height(text_size: f32, multiplier: f32) -> Self {
        Self {
            text_size,
            line_height: (text_size * multiplier).round().max(1.0),
        }
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new(14.0)
    }
}

/// Default number of lines that can be scrolled past the end
/// (Meld's `overscroll-num-lines`).
pub const DEFAULT_OVERSCROLL_LINES: usize = 5;

/// Height of the scrollable content: all lines plus the overscroll margin.
pub fn content_height(line_count: usize, line_height: f32, overscroll_lines: usize) -> f32 {
    (line_count.max(1) + overscroll_lines) as f32 * line_height
}

/// Largest valid vertical scroll offset.
pub fn max_scroll_y(
    line_count: usize,
    line_height: f32,
    overscroll_lines: usize,
    viewport_height: f32,
) -> f32 {
    (content_height(line_count, line_height, overscroll_lines) - viewport_height).max(0.0)
}

/// Lines (partially) visible at a scroll offset, clamped to `line_count`
/// (at least line 0).
pub fn visible_lines(
    scroll_y: f32,
    viewport_height: f32,
    line_height: f32,
    line_count: usize,
) -> Range<usize> {
    let count = line_count.max(1);
    let first = ((scroll_y / line_height).floor().max(0.0) as usize).min(count);
    let last = (((scroll_y + viewport_height) / line_height).ceil().max(0.0) as usize).min(count);
    first..last.max(first)
}

const TEXT_MARGIN: f32 = 4.0;
const GUTTER_PAD: f32 = 4.0;
const SCROLLBAR_HEIGHT: f32 = 7.0;
const WHEEL_LINES: f32 = 3.0;
const HIGHLIGHT_BUDGET: Duration = Duration::from_millis(8);
const CURSOR_BLINK_MS: u128 = 500;

/// Creates a [`TextPane`].
pub fn text_pane<'a, Message>(buffer: &'a Buffer, style: &'a PaneStyle) -> TextPane<'a, Message> {
    TextPane::new(buffer, style)
}

/// The text pane widget. See the module docs.
pub struct TextPane<'a, Message> {
    buffer: &'a Buffer,
    style: &'a PaneStyle,
    on_action: Option<Box<dyn Fn(Action) -> Message + 'a>>,
    id: Option<widget::Id>,
    font: Font,
    metrics: Metrics,
    scroll: Vector,
    highlights: &'a [LineHighlight],
    inline: &'a [InlineHighlight],
    sync_points: &'a [usize],
    syntax: Option<&'a Highlighter>,
    show_line_numbers: bool,
    show_whitespace: bool,
    highlight_current_line: bool,
    overscroll_lines: usize,
    wrap: Option<&'a WrapLayout>,
    dimmed: &'a [InlineHighlight],
    matches: &'a [InlineHighlight],
    flashes: &'a [LineFlash],
}

impl<'a, Message> TextPane<'a, Message> {
    /// Creates a pane showing `buffer`.
    pub fn new(buffer: &'a Buffer, style: &'a PaneStyle) -> Self {
        Self {
            buffer,
            style,
            on_action: None,
            id: None,
            font: Font::MONOSPACE,
            metrics: Metrics::default(),
            scroll: Vector::ZERO,
            highlights: &[],
            inline: &[],
            sync_points: &[],
            syntax: None,
            show_line_numbers: true,
            show_whitespace: false,
            highlight_current_line: false,
            overscroll_lines: DEFAULT_OVERSCROLL_LINES,
            wrap: None,
            dimmed: &[],
            matches: &[],
            flashes: &[],
        }
    }

    /// Sets the message produced for each [`Action`]. Without it the pane
    /// is display-only and ignores input.
    pub fn on_action(mut self, f: impl Fn(Action) -> Message + 'a) -> Self {
        self.on_action = Some(Box::new(f));
        self
    }

    /// Sets the widget id (for focus operations).
    pub fn id(mut self, id: impl Into<widget::Id>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Sets the font (should be monospace).
    pub fn font(mut self, font: Font) -> Self {
        self.font = font;
        self
    }

    /// Sets text size and line height.
    pub fn metrics(mut self, metrics: Metrics) -> Self {
        self.metrics = metrics;
        self
    }

    /// Sets both scroll offsets in pixels.
    pub fn scroll(mut self, scroll: Vector) -> Self {
        self.scroll = scroll;
        self
    }

    /// Chunk backgrounds (empty ranges draw zero-height markers).
    pub fn highlights(mut self, highlights: &'a [LineHighlight]) -> Self {
        self.highlights = highlights;
        self
    }

    /// Intraline change highlights.
    pub fn inline_highlights(mut self, inline: &'a [InlineHighlight]) -> Self {
        self.inline = inline;
        self
    }

    /// Lines with a sync point (outline drawn at the top of the line).
    pub fn sync_points(mut self, lines: &'a [usize]) -> Self {
        self.sync_points = lines;
        self
    }

    /// Syntax highlighter for the buffer.
    pub fn syntax(mut self, highlighter: &'a Highlighter) -> Self {
        self.syntax = Some(highlighter);
        self
    }

    /// Shows or hides the line number gutter.
    pub fn show_line_numbers(mut self, show: bool) -> Self {
        self.show_line_numbers = show;
        self
    }

    /// Draws markers for spaces and tabs.
    pub fn show_whitespace(mut self, show: bool) -> Self {
        self.show_whitespace = show;
        self
    }

    /// Highlights the cursor line.
    pub fn highlight_current_line(mut self, highlight: bool) -> Self {
        self.highlight_current_line = highlight;
        self
    }

    /// Number of lines that can be scrolled past the end.
    pub fn overscroll_lines(mut self, lines: usize) -> Self {
        self.overscroll_lines = lines;
        self
    }

    /// Projects wrapped lines and folds using `layout`. Only wrapping
    /// requests the layout's width with [`Action::WrapColumns`].
    pub fn wrap(mut self, layout: &'a WrapLayout) -> Self {
        self.wrap = Some(layout);
        self
    }

    /// Character ranges drawn in the dimmed colour (text hidden from the
    /// comparison by text filters), sorted by line.
    pub fn dimmed(mut self, ranges: &'a [InlineHighlight]) -> Self {
        self.dimmed = ranges;
        self
    }

    /// Find matches, drawn with the search-match background.
    pub fn search_matches(mut self, matches: &'a [InlineHighlight]) -> Self {
        self.matches = matches;
        self
    }

    /// Fading highlights drawn over the chunks.
    pub fn flashes(mut self, flashes: &'a [LineFlash]) -> Self {
        self.flashes = flashes;
        self
    }
}

#[derive(Debug, Clone, Copy)]
struct Focus {
    updated_at: Instant,
    now: Instant,
    is_window_focused: bool,
}

impl Focus {
    fn now() -> Self {
        let now = Instant::now();
        Self {
            updated_at: now,
            now,
            is_window_focused: true,
        }
    }

    fn is_cursor_visible(&self) -> bool {
        self.is_window_focused
            && ((self.now - self.updated_at).as_millis() / CURSOR_BLINK_MS).is_multiple_of(2)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Drag {
    Text,
    Gutter,
    HScrollbar { grab_x: f32, start: f32 },
}

/// One visual row of a shaped line.
struct RowLayout<P> {
    paragraph: P,
    /// Expanded display text of the row (tabs as spaces).
    display: String,
    /// Character column of the line where the row starts.
    start: usize,
    /// Display byte offset of each source char boundary of the row
    /// (`chars + 1`).
    offsets: Vec<u32>,
    /// Display column (from the row start) of each char boundary.
    columns: Vec<u32>,
    /// Row text is ASCII: positions follow the monospace grid.
    ascii: bool,
}

impl<P> RowLayout<P> {
    /// Character column of the line where the row ends.
    fn end(&self) -> usize {
        self.start + self.offsets.len() - 1
    }
}

/// A shaped line: one row, or several when wrapped.
struct LineLayout<P> {
    rows: Vec<RowLayout<P>>,
    /// Background quads from syntax styles: char ranges and colours.
    backgrounds: Vec<(Range<usize>, Color)>,
}

impl<P> LineLayout<P> {
    /// The row showing character column `col` (a column at a row
    /// boundary belongs to the later row).
    fn row_of(&self, col: usize) -> usize {
        self.rows
            .partition_point(|r| r.start <= col)
            .saturating_sub(1)
    }
}

/// X of character column `col` within `row`, relative to the text origin.
fn x_in_row<P: text::Paragraph>(row: &RowLayout<P>, col: usize, cw: f32) -> f32 {
    let rel = col.saturating_sub(row.start).min(row.offsets.len() - 1);
    if row.ascii || rel == 0 {
        return row.columns[rel] as f32 * cw;
    }
    let byte = row.offsets[rel] as usize;
    let graphemes = row.display[..byte].graphemes(true).count();
    row.paragraph
        .grapheme_position(0, graphemes)
        .map_or(row.columns[rel] as f32 * cw, |p| p.x)
}

struct CacheEntry<P> {
    layout: LineLayout<P>,
    last_used: u64,
}

struct LineCache<P> {
    entries: HashMap<u64, CacheEntry<P>>,
    frame: u64,
    char_width: f32,
    measured: Option<(Font, u32)>,
}

impl<P> Default for LineCache<P> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            frame: 0,
            char_width: 8.0,
            measured: None,
        }
    }
}

/// Widget state (tree state of a [`TextPane`]).
pub struct State<P> {
    focus: Option<Focus>,
    last_click: Option<mouse::Click>,
    drag: Option<Drag>,
    last_cursor_rev: Option<u64>,
    last_size: Option<Size>,
    last_text_size: Option<f32>,
    /// Wrap columns last asked for with `Action::WrapColumns`.
    reported_columns: Option<usize>,
    /// Expected cursor revision and position after a vertical move, plus
    /// the preferred x to keep through shorter rows.
    goal: Option<(u64, Position, f32)>,
    preedit: Option<input_method::Preedit>,
    modifiers: keyboard::Modifiers,
    cache: RefCell<LineCache<P>>,
}

impl<P> operation::Focusable for State<P> {
    fn is_focused(&self) -> bool {
        self.focus.is_some()
    }

    fn focus(&mut self) {
        self.focus = Some(Focus::now());
    }

    fn unfocus(&mut self) {
        self.focus = None;
    }
}

/// Pixel geometry of one frame.
#[derive(Debug, Clone, Copy)]
struct Geometry<'w> {
    bounds: Rectangle,
    gutter: Rectangle,
    text: Rectangle,
    origin_x: f32,
    lh: f32,
    cw: f32,
    scroll: Vector,
    wrap: &'w WrapLayout,
}

impl Geometry<'_> {
    /// Top of `line` (of its first row) in window coordinates.
    fn line_y(&self, line: usize) -> f32 {
        self.bounds.y + self.wrap.y_for_line(line, self.lh) - self.scroll.y
    }

    fn row_at(&self, point: Point) -> (usize, usize) {
        let y = point.y - self.bounds.y + self.scroll.y;
        self.wrap.line_at_row((y / self.lh) as usize)
    }

    /// Top of row `row` of `line`.
    fn row_y(&self, line: usize, row: usize) -> f32 {
        self.line_y(line) + row as f32 * self.lh
    }
}

impl<'a, Message> TextPane<'a, Message> {
    fn wrapping(&self) -> bool {
        self.wrap.is_some_and(WrapLayout::is_wrapping)
    }

    fn fold_width(&self) -> f32 {
        if self.wrap.is_some_and(|w| !w.folds().is_empty()) {
            self.metrics.line_height
        } else {
            0.0
        }
    }

    fn gutter_width(&self, cw: f32) -> f32 {
        if !self.show_line_numbers {
            return self.fold_width();
        }
        let digits = digits(self.buffer.line_count().max(99));
        digits as f32 * cw + 2.0 * GUTTER_PAD + 2.0 + self.fold_width()
    }

    fn geometry(&self, bounds: Rectangle, cw: f32) -> Geometry<'a> {
        let gw = self.gutter_width(cw);
        let gutter = Rectangle {
            width: gw,
            ..bounds
        };
        let text = Rectangle {
            x: bounds.x + gw,
            width: (bounds.width - gw).max(0.0),
            ..bounds
        };
        let wrapping = self.wrapping();
        let scroll = Vector::new(if wrapping { 0.0 } else { self.scroll.x }, self.scroll.y);
        Geometry {
            bounds,
            gutter,
            text,
            origin_x: text.x + TEXT_MARGIN - scroll.x,
            lh: self.metrics.line_height,
            cw,
            scroll,
            wrap: or_identity(self.wrap),
        }
    }

    /// Cells that fit a row of the text area (for wrapping), keeping room
    /// for the cursor.
    fn wrap_columns(&self, g: &Geometry<'_>) -> Option<usize> {
        let usable = g.text.width - 2.0 * TEXT_MARGIN - g.cw;
        (g.text.width > 0.0).then(|| ((usable / g.cw).floor().max(1.0)) as usize)
    }

    fn content_width(&self, cw: f32) -> f32 {
        self.buffer.max_display_columns() as f32 * cw + 2.0 * TEXT_MARGIN + cw
    }

    fn max_scroll(&self, g: &Geometry<'_>) -> Vector {
        let x = if self.wrapping() {
            0.0
        } else {
            (self.content_width(g.cw) - g.text.width).max(0.0)
        };
        let y = (g
            .wrap
            .content_height(self.buffer.line_count(), g.lh, self.overscroll_lines)
            - g.bounds.height)
            .max(0.0);
        Vector::new(x, y)
    }

    fn clamp_scroll(&self, g: &Geometry<'_>, s: Vector) -> Vector {
        let max = self.max_scroll(g);
        Vector::new(s.x.clamp(0.0, max.x), s.y.clamp(0.0, max.y))
    }

    fn hscrollbar(&self, g: &Geometry<'_>) -> Option<(Rectangle, Rectangle)> {
        if self.wrapping() {
            return None;
        }
        let content = self.content_width(g.cw);
        if content <= g.text.width || g.text.width <= 0.0 {
            return None;
        }
        let track = Rectangle {
            x: g.text.x,
            y: g.text.y + g.text.height - SCROLLBAR_HEIGHT,
            width: g.text.width,
            height: SCROLLBAR_HEIGHT,
        };
        let thumb_w = (g.text.width / content * track.width)
            .max(20.0)
            .min(track.width);
        let max = content - g.text.width;
        let frac = (g.scroll.x / max).clamp(0.0, 1.0);
        let thumb = Rectangle {
            x: track.x + frac * (track.width - thumb_w),
            width: thumb_w,
            ..track
        };
        Some((track, thumb))
    }

    /// Dimmed ranges of `line`.
    fn dimmed_on(&self, line: usize) -> impl Iterator<Item = &'a InlineHighlight> + 'a {
        let start = self.dimmed.partition_point(|h| h.line < line);
        self.dimmed[start..]
            .iter()
            .take_while(move |h| h.line == line)
    }

    fn line_key(&self, line: usize, text: &str) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        self.buffer.tab_width().hash(&mut h);
        self.metrics.text_size.to_bits().hash(&mut h);
        self.metrics.line_height.to_bits().hash(&mut h);
        hash_font(&self.font, &mut h);
        self.style.text.r.to_bits().hash(&mut h);
        if let Some(w) = self.wrap.filter(|w| w.is_wrapping()) {
            (w.columns(), w.mode()).hash(&mut h);
        }
        let mut dimmed = self.dimmed_on(line).peekable();
        if dimmed.peek().is_some() {
            for d in dimmed {
                d.columns.hash(&mut h);
            }
            hash_color(self.style.dimmed, &mut h);
        }
        if let Some(hl) = self.syntax {
            hl.with_line_spans(line, |spans| {
                for s in spans {
                    s.hash(&mut h);
                    if let Some(st) = self.style.syntax_style(s.style.name()) {
                        hash_text_style(&st, &mut h);
                    }
                }
            });
        }
        h.finish()
    }

    /// Ensures the layout for `line` is cached; returns its key.
    fn ensure_line<P: text::Paragraph<Font = Font>>(
        &self,
        cache: &mut LineCache<P>,
        line: usize,
    ) -> u64 {
        let text = self.buffer.line(line);
        let key = self.line_key(line, text);
        let frame = cache.frame;
        if let Some(e) = cache.entries.get_mut(&key) {
            e.last_used = frame;
            return key;
        }
        let layout = self.build_line::<P>(line, text);
        cache.entries.insert(
            key,
            CacheEntry {
                layout,
                last_used: frame,
            },
        );
        key
    }

    fn build_line<P: text::Paragraph<Font = Font>>(
        &self,
        line: usize,
        text: &str,
    ) -> LineLayout<P> {
        let tab = self.buffer.tab_width().max(1);
        let chars: Vec<char> = text.chars().collect();
        let n = chars.len();
        let starts = match self.wrap.filter(|w| w.is_wrapping()) {
            Some(w) => wrap_line(text, tab, w.columns(), w.mode()),
            None => vec![0],
        };

        // Syntax spans (character ranges).
        let mut styled: Vec<(Range<usize>, TextStyle)> = Vec::new();
        if let Some(hl) = self.syntax {
            hl.with_line_spans(line, |spans| {
                for s in spans {
                    let (a, b) = ((s.start as usize).min(n), (s.end as usize).min(n));
                    if a < b
                        && let Some(st) = self.style.syntax_style(s.style.name())
                    {
                        styled.push((a..b, st));
                    }
                }
            });
        }
        let backgrounds = styled
            .iter()
            .filter_map(|(r, st)| st.bg.map(|bg| (r.clone(), bg)))
            .collect();
        // Style and dimming of each character.
        const PLAIN: u32 = u32::MAX;
        let mut style_at = vec![PLAIN; n];
        for (k, (r, _)) in styled.iter().enumerate() {
            for s in &mut style_at[r.clone()] {
                if *s == PLAIN {
                    *s = k as u32;
                }
            }
        }
        let mut dim = vec![false; n];
        for d in self.dimmed_on(line) {
            let (a, b) = (d.columns.start.min(n), d.columns.end.min(n));
            dim[a..b.max(a)].fill(true);
        }

        let mut rows = Vec::with_capacity(starts.len());
        for (ri, &s) in starts.iter().enumerate() {
            let e = starts.get(ri + 1).copied().unwrap_or(n).clamp(s, n);
            let mut display = String::with_capacity(e - s);
            let mut offsets = Vec::with_capacity(e - s + 1);
            let mut columns = Vec::with_capacity(e - s + 1);
            let mut col = 0usize;
            for &ch in &chars[s..e] {
                offsets.push(display.len() as u32);
                columns.push(col as u32);
                if ch == '\t' {
                    let k = tab - col % tab;
                    display.extend(std::iter::repeat_n(' ', k));
                    col += k;
                } else {
                    display.push(ch);
                    col += 1;
                }
            }
            offsets.push(display.len() as u32);
            columns.push(col as u32);

            let paragraph = {
                let mut spans: Vec<Span<'_, (), Font>> = Vec::new();
                let mut i = s;
                while i < e {
                    let key = (style_at[i], dim[i]);
                    let mut j = i + 1;
                    while j < e && (style_at[j], dim[j]) == key {
                        j += 1;
                    }
                    let (a, b) = (offsets[i - s] as usize, offsets[j - s] as usize);
                    let st = (key.0 != PLAIN).then(|| styled[key.0 as usize].1);
                    spans.push(self.styled_span(&display[a..b], st, key.1));
                    i = j;
                }
                if spans.is_empty() {
                    spans.push(Span::new(""));
                }
                P::with_spans(text::Text {
                    content: spans.as_slice(),
                    bounds: Size::new(f32::INFINITY, self.metrics.line_height),
                    size: Pixels(self.metrics.text_size),
                    line_height: text::LineHeight::Absolute(Pixels(self.metrics.line_height)),
                    font: self.font,
                    align_x: text::Alignment::Left,
                    align_y: iced::alignment::Vertical::Top,
                    shaping: if display.is_ascii() {
                        text::Shaping::Basic
                    } else {
                        text::Shaping::Advanced
                    },
                    wrapping: text::Wrapping::None,
                })
            };
            let ascii = chars[s..e].iter().all(char::is_ascii);
            rows.push(RowLayout {
                paragraph,
                display,
                start: s,
                offsets,
                columns,
                ascii,
            });
        }

        LineLayout { rows, backgrounds }
    }

    fn styled_span<'s>(
        &self,
        text: &'s str,
        st: Option<TextStyle>,
        dim: bool,
    ) -> Span<'s, (), Font> {
        let mut span = Span::new(text);
        if let Some(st) = st {
            let mut font = self.font;
            if st.bold {
                font.weight = iced::font::Weight::Bold;
            }
            if st.italic {
                font.style = iced::font::Style::Italic;
            }
            span = span.underline(st.underline).strikethrough(st.strikethrough);
            if let Some(fg) = st.fg {
                span = span.color(fg);
            }
            if font != self.font {
                span = span.font(font);
            }
        }
        if dim {
            span = span.color(self.style.dimmed);
        }
        span
    }

    fn measure<P: text::Paragraph<Font = Font>>(&self, cache: &mut LineCache<P>) {
        let id = (self.font, self.metrics.text_size.to_bits());
        if cache.measured == Some(id) {
            return;
        }
        let sample = "0123456789".repeat(4);
        let p = P::with_text(text::Text {
            content: sample.as_str(),
            bounds: Size::new(f32::INFINITY, f32::INFINITY),
            size: Pixels(self.metrics.text_size),
            line_height: text::LineHeight::Absolute(Pixels(self.metrics.line_height)),
            font: self.font,
            align_x: text::Alignment::Left,
            align_y: iced::alignment::Vertical::Top,
            shaping: text::Shaping::Basic,
            wrapping: text::Wrapping::None,
        });
        let w = p.min_width() / sample.len() as f32;
        cache.char_width = if w > 0.0 {
            w
        } else {
            self.metrics.text_size * 0.6
        };
        cache.measured = Some(id);
        cache.entries.clear();
    }

    /// Character column under `x` (window coordinates) on visual row
    /// `row` of `line`.
    fn column_at<P: text::Paragraph<Font = Font>>(
        &self,
        cache: &mut LineCache<P>,
        g: &Geometry<'_>,
        line: usize,
        row: usize,
        x: f32,
    ) -> usize {
        let rel = x - g.origin_x;
        let text = self.buffer.line(line);
        if !self.wrapping() && text.is_ascii() {
            if rel <= 0.0 {
                return 0;
            }
            let dcol = (rel / g.cw).round() as usize;
            return column_for_display(text, dcol, self.buffer.tab_width());
        }
        let key = self.ensure_line(cache, line);
        let layout = &cache.entries[&key].layout;
        let k = row.min(layout.rows.len() - 1);
        let r = &layout.rows[k];
        let len = r.offsets.len() - 1;
        let mut i = if rel <= 0.0 {
            0
        } else if r.ascii {
            let target = rel / g.cw;
            let p = r.columns.partition_point(|&c| (c as f32) < target);
            if p == 0 {
                0
            } else if p > len {
                len
            } else if target - r.columns[p - 1] as f32 <= r.columns[p] as f32 - target {
                p - 1
            } else {
                p
            }
        } else {
            match r.paragraph.hit_test(Point::new(rel, g.lh / 2.0)) {
                None => len,
                Some(hit) => {
                    let byte = hit.cursor() as u32;
                    let i = r.offsets.partition_point(|o| *o <= byte).saturating_sub(1);
                    if i < len {
                        let (a, b) = (r.offsets[i], r.offsets[i + 1]);
                        if byte - a > (b - a) / 2 { i + 1 } else { i }
                    } else {
                        i
                    }
                }
            }
        };
        // Past the end of a wrapped row: before its last character, since
        // the row's end is the start of the next row.
        if k + 1 < layout.rows.len() && i >= len && len > 0 {
            i = len - 1;
        }
        (r.start + i).min(char_len(text))
    }

    fn position_at<P: text::Paragraph<Font = Font>>(
        &self,
        cache: &mut LineCache<P>,
        g: &Geometry<'_>,
        point: Point,
    ) -> Position {
        let y = point.y - g.bounds.y + g.scroll.y;
        if y < 0.0 {
            return Position::new(0, 0);
        }
        let (line, row) = g.row_at(point);
        if line >= self.buffer.line_count() {
            return self.buffer.end_position();
        }
        // A drag crossing a bar selects the whole hidden range.
        if let Some(h) = g.wrap.hidden_range(line) {
            let anchor = self.buffer.anchor().unwrap_or(self.buffer.cursor());
            if anchor.line < h.start {
                return if h.end >= self.buffer.line_count() {
                    self.buffer.end_position()
                } else {
                    Position::new(h.end, 0)
                };
            }
            return Position::new(h.start, 0);
        }
        Position::new(line, self.column_at(cache, g, line, row, point.x))
    }

    /// The cursor's visual row within its line and its x (relative to the
    /// text origin).
    fn cursor_location<P: text::Paragraph<Font = Font>>(
        &self,
        cache: &mut LineCache<P>,
        g: &Geometry<'_>,
    ) -> (usize, f32) {
        let c = self.buffer.cursor();
        if g.wrap.hidden_range(c.line).is_some() {
            return (0, 0.0);
        }
        let key = self.ensure_line(cache, c.line);
        let layout = &cache.entries[&key].layout;
        let k = layout.row_of(c.column);
        (k, x_in_row(&layout.rows[k], c.column, g.cw))
    }

    fn publish(&self, shell: &mut Shell<'_, Message>, action: Action) {
        if let Some(f) = &self.on_action {
            shell.publish(f(action));
        }
    }

    fn scroll_to(&self, shell: &mut Shell<'_, Message>, g: &Geometry<'_>, target: Vector) {
        let target = self.clamp_scroll(g, target);
        if (target.x - self.scroll.x).abs() > 0.01 || (target.y - self.scroll.y).abs() > 0.01 {
            self.publish(
                shell,
                Action::Scrolled {
                    x: target.x,
                    y: target.y,
                },
            );
        }
    }

    /// Scroll offsets that bring the cursor into view.
    fn reveal_cursor<P: text::Paragraph<Font = Font>>(
        &self,
        cache: &mut LineCache<P>,
        g: &Geometry<'_>,
    ) -> Vector {
        let c = self.buffer.cursor();
        let (row, x) = self.cursor_location(cache, g);
        let mut s = self.scroll;
        let top = g.wrap.y_for_line(c.line, g.lh) + row as f32 * g.lh;
        let view_h = g.bounds.height;
        if top < s.y {
            s.y = top;
        } else if top + g.lh > s.y + view_h {
            s.y = top + g.lh - view_h;
        }
        if self.wrapping() {
            s.x = 0.0;
            return s;
        }
        let x = x + TEXT_MARGIN;
        let view_w = g.text.width;
        if x - TEXT_MARGIN < s.x {
            s.x = (x - TEXT_MARGIN - 4.0 * g.cw).max(0.0);
        } else if x + 2.0 * g.cw > s.x + view_w {
            s.x = x + 4.0 * g.cw - view_w;
        }
        s
    }

    fn page_lines(&self, g: &Geometry<'_>) -> usize {
        ((g.bounds.height / g.lh).floor() as usize)
            .saturating_sub(1)
            .max(1)
    }

    /// Where moving `delta` visual rows from the cursor lands, keeping
    /// the goal x of earlier moves.
    fn vertical_target<P: text::Paragraph<Font = Font>>(
        &self,
        cache: &mut LineCache<P>,
        g: &Geometry<'_>,
        goal: Option<(u64, Position, f32)>,
        delta: isize,
    ) -> (Position, f32) {
        let c = self.buffer.cursor();
        let (k, x) = self.cursor_location(cache, g);
        let goal = match goal {
            Some((rev, p, gx)) if rev == self.buffer.cursor_revision() && p == c => gx,
            _ => x,
        };
        let current = g.wrap.hidden_range(c.line).map_or(c.line, |h| h.start);
        let mut row = (g.wrap.rows_before(current) + k) as isize + delta;
        let total = g.wrap.total_rows(self.buffer.line_count()) as isize;
        // A bar is not a cursor stop. Skip it in the motion direction.
        // At a folded file edge, stop at the nearest visible text instead.
        let mut step = delta.signum();
        let (line, k2) = loop {
            if row < 0 || row >= total {
                let edge = if row < 0 {
                    Position::default()
                } else {
                    self.buffer.end_position()
                };
                if g.wrap.hidden_range(edge.line).is_none() {
                    return (edge, goal);
                }
                if step != delta.signum() {
                    return (c, goal);
                }
                row = row.clamp(0, total - 1);
                step = -step;
            }
            let target = g.wrap.line_at_row(row as usize);
            if g.wrap.hidden_range(target.0).is_none() {
                break target;
            }
            row += step;
        };
        let column = self.column_at(cache, g, line, k2, g.origin_x + goal);
        (Position::new(line, column), goal)
    }

    fn handle_key<P: text::Paragraph<Font = Font>>(
        &self,
        (key, physical_key, modifiers, text): KeyInput<'_>,
        g: &Geometry<'_>,
        state: &mut State<P>,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) {
        let ctrl = modifiers.command();
        let shift = modifiers.shift();
        // Other Logo combinations previously fell through, including macOS
        // Command navigation and shortcuts with additional modifiers.
        let mac_edit_shortcut = modifiers.macos_command()
            && modifiers == keyboard::Modifiers::COMMAND
            && matches!(key.to_latin(physical_key), Some('a' | 'c' | 'x' | 'v'));
        // Let the layout produce text with Option or Option+Shift before
        // the application handles shortcuts such as Alt+1.
        let mac_option_text = cfg!(target_os = "macos")
            && !modifiers.control()
            && matches!(key, keyboard::Key::Character(_));
        if (modifiers.alt() && !mac_option_text) || (modifiers.logo() && !mac_edit_shortcut) {
            return;
        }
        let editable = !self.buffer.is_read_only();
        let mut actions: Vec<Action> = Vec::new();

        if ctrl {
            match key.to_latin(physical_key) {
                Some('c') => {
                    if let Some(sel) = self.buffer.selected_text() {
                        clipboard.write(clipboard::Kind::Standard, sel);
                        shell.capture_event();
                    }
                    return;
                }
                Some('x') if editable => {
                    if let Some(sel) = self.buffer.selected_text() {
                        clipboard.write(clipboard::Kind::Standard, sel);
                        actions.push(Action::Edit(EditAction::Delete));
                    }
                }
                Some('v') if editable && !shift => {
                    if let Some(text) = clipboard.read(clipboard::Kind::Standard) {
                        actions.push(Action::Edit(EditAction::Paste(Arc::new(text))));
                    }
                    shell.capture_event();
                }
                Some('a') if !shift => actions.push(Action::SelectAll),
                _ => {}
            }
            if !actions.is_empty() {
                shell.capture_event();
                for a in actions {
                    self.publish(shell, a);
                }
                return;
            }
        }

        use key::Named;
        // Up/down by visual row when wrapping or folding.
        if g.wrap.is_projected()
            && !ctrl
            && let keyboard::Key::Named(
                named @ (Named::ArrowUp | Named::ArrowDown | Named::PageUp | Named::PageDown),
            ) = key.as_ref()
        {
            let page = self.page_lines(g) as isize;
            let delta = match named {
                Named::ArrowUp => -1,
                Named::ArrowDown => 1,
                Named::PageUp => -page,
                _ => page,
            };
            let goal = state.goal;
            let (target, goal) = self.vertical_target(state.cache.get_mut(), g, goal, delta);
            // Click and ExtendTo each advance the cursor revision once.
            // Moving away and back must not restore an old preferred x.
            state.goal = Some((self.buffer.cursor_revision() + 1, target, goal));
            shell.capture_event();
            self.publish(
                shell,
                if shift {
                    Action::ExtendTo(target)
                } else {
                    Action::Click(target)
                },
            );
            return;
        }
        let motion = |m: Motion| {
            if shift {
                Action::Select(m)
            } else {
                Action::Move(m)
            }
        };
        let action = match key.as_ref() {
            keyboard::Key::Named(named) => match named {
                Named::ArrowLeft => {
                    Some(motion(if ctrl { Motion::WordLeft } else { Motion::Left }))
                }
                Named::ArrowRight => Some(motion(if ctrl {
                    Motion::WordRight
                } else {
                    Motion::Right
                })),
                Named::ArrowUp if !ctrl => Some(motion(Motion::Up)),
                Named::ArrowDown if !ctrl => Some(motion(Motion::Down)),
                Named::Home => Some(motion(if ctrl {
                    Motion::DocumentStart
                } else {
                    Motion::Home
                })),
                Named::End => Some(motion(if ctrl {
                    Motion::DocumentEnd
                } else {
                    Motion::End
                })),
                Named::PageUp if !ctrl => Some(motion(Motion::PageUp(self.page_lines(g)))),
                Named::PageDown if !ctrl => Some(motion(Motion::PageDown(self.page_lines(g)))),
                Named::Insert if ctrl && !shift => {
                    if let Some(sel) = self.buffer.selected_text() {
                        clipboard.write(clipboard::Kind::Standard, sel);
                    }
                    shell.capture_event();
                    None
                }
                Named::Insert if shift && !ctrl && editable => clipboard
                    .read(clipboard::Kind::Standard)
                    .map(|t| Action::Edit(EditAction::Paste(Arc::new(t)))),
                Named::Enter if !ctrl && editable => Some(Action::Edit(EditAction::Enter)),
                Named::Backspace if editable => Some(Action::Edit(if ctrl {
                    EditAction::DeleteWordBackward
                } else {
                    EditAction::Backspace
                })),
                Named::Delete if shift && !ctrl && editable => {
                    if let Some(sel) = self.buffer.selected_text() {
                        clipboard.write(clipboard::Kind::Standard, sel);
                        Some(Action::Edit(EditAction::Delete))
                    } else {
                        None
                    }
                }
                Named::Delete if editable => Some(Action::Edit(if ctrl {
                    EditAction::DeleteWordForward
                } else {
                    EditAction::Delete
                })),
                Named::Tab if !ctrl && editable => Some(Action::Edit(if shift {
                    EditAction::Unindent
                } else {
                    EditAction::Tab
                })),
                Named::Space if !ctrl && editable => Some(Action::Edit(EditAction::Insert(' '))),
                _ => None,
            },
            _ => None,
        };
        let action = action.or_else(|| {
            if ctrl || !editable {
                return None;
            }
            let text = text?;
            let text: String = text.chars().filter(|c| !c.is_control()).collect();
            let mut chars = text.chars();
            match (chars.next(), chars.next()) {
                (None, _) => None,
                (Some(c), None) => Some(Action::Edit(EditAction::Insert(c))),
                _ => Some(Action::Edit(EditAction::Paste(Arc::new(text)))),
            }
        });
        if let Some(action) = action {
            shell.capture_event();
            self.publish(shell, action);
        }
    }
}

/// Key, physical key, modifiers and produced text of a key press.
type KeyInput<'a> = (
    &'a keyboard::Key,
    key::Physical,
    keyboard::Modifiers,
    Option<&'a str>,
);

fn digits(n: usize) -> usize {
    n.max(1).ilog10() as usize + 1
}

fn hash_font(font: &Font, h: &mut impl Hasher) {
    // Font implements Hash.
    font.hash(h);
}

fn hash_color(c: Color, h: &mut impl Hasher) {
    c.r.to_bits().hash(h);
    c.g.to_bits().hash(h);
    c.b.to_bits().hash(h);
    c.a.to_bits().hash(h);
}

fn hash_text_style(st: &TextStyle, h: &mut impl Hasher) {
    for c in [st.fg, st.bg].into_iter().flatten() {
        hash_color(c, h);
    }
    (st.bold, st.italic, st.underline, st.strikethrough).hash(h);
}

fn quad(bounds: Rectangle) -> Quad {
    Quad {
        bounds,
        border: Border::default(),
        ..Quad::default()
    }
}

/// Column ranges of `line` in `list` (sorted by line).
fn ranges_on(list: &[InlineHighlight], line: usize) -> Vec<Range<usize>> {
    let start = list.partition_point(|h| h.line < line);
    list[start..]
        .iter()
        .take_while(|h| h.line == line)
        .map(|h| h.columns.clone())
        .collect()
}

/// The part of `row` covering line columns `a..b`, as a rectangle at
/// `y` (`None` when the row has none of it).
fn span_rect<P: text::Paragraph>(
    row: &RowLayout<P>,
    g: &Geometry<'_>,
    y: f32,
    a: usize,
    b: usize,
) -> Option<Rectangle> {
    let (a, b) = (a.max(row.start), b.min(row.end()));
    if a >= b {
        return None;
    }
    let (xa, xb) = (x_in_row(row, a, g.cw), x_in_row(row, b, g.cw));
    Some(Rectangle::new(
        Point::new(g.origin_x + xa, y),
        Size::new(xb - xa, g.lh),
    ))
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer> for TextPane<'_, Message>
where
    Renderer: text::Renderer<Font = Font>,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State<Renderer::Paragraph>>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::<Renderer::Paragraph> {
            focus: None,
            last_click: None,
            drag: None,
            last_cursor_rev: None,
            last_size: None,
            last_text_size: None,
            reported_columns: None,
            goal: None,
            preedit: None,
            modifiers: keyboard::Modifiers::empty(),
            cache: RefCell::new(LineCache::default()),
        })
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let state = tree.state.downcast_mut::<State<Renderer::Paragraph>>();
        self.measure(state.cache.get_mut());
        layout::Node::new(limits.resolve(Length::Fill, Length::Fill, Size::ZERO))
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        let state = tree.state.downcast_mut::<State<Renderer::Paragraph>>();
        operation.focusable(self.id.as_ref(), layout.bounds(), state);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        if self.on_action.is_none() {
            return;
        }
        let state = tree.state.downcast_mut::<State<Renderer::Paragraph>>();
        let bounds = layout.bounds();
        let cw = state.cache.get_mut().char_width;
        let g = self.geometry(bounds, cw);

        match event {
            Event::Window(window::Event::Unfocused) => {
                if let Some(f) = &mut state.focus {
                    f.is_window_focused = false;
                }
            }
            Event::Window(window::Event::Focused) => {
                if let Some(f) = &mut state.focus {
                    f.is_window_focused = true;
                    f.updated_at = Instant::now();
                    shell.request_redraw();
                }
            }
            Event::Window(window::Event::RedrawRequested(now)) => {
                if let Some(f) = &mut state.focus
                    && f.is_window_focused
                {
                    f.now = *now;
                    let ms = CURSOR_BLINK_MS - (f.now - f.updated_at).as_millis() % CURSOR_BLINK_MS;
                    shell.request_redraw_at(f.now + Duration::from_millis(ms as u64));
                }
                let size = g.text.size();
                if state.last_size != Some(size) {
                    state.last_size = Some(size);
                    self.publish(shell, Action::Resized(size));
                }
                let zoomed = state
                    .last_text_size
                    .replace(self.metrics.text_size)
                    .is_some_and(|size| size != self.metrics.text_size);
                if let Some(w) = self
                    .wrap
                    .filter(|w| w.mode() != crate::wrap::WrapMode::None)
                    && let Some(cols) = self.wrap_columns(&g)
                {
                    if w.columns() == cols {
                        state.reported_columns = None;
                        // Finish the zoom even when it did not change the column count.
                        if zoomed {
                            self.publish(shell, Action::WrapColumns(cols));
                        }
                    } else if state.reported_columns != Some(cols) {
                        state.reported_columns = Some(cols);
                        self.publish(shell, Action::WrapColumns(cols));
                    }
                }
                let rev = self.buffer.cursor_revision();
                if state.last_cursor_rev != Some(rev) {
                    let first = state.last_cursor_rev.is_none();
                    state.last_cursor_rev = Some(rev);
                    if !first {
                        let target = self.reveal_cursor(state.cache.get_mut(), &g);
                        self.scroll_to(shell, &g, target);
                    }
                }
                if let Some(hl) = self.syntax {
                    let vis = g.wrap.visible_lines(
                        self.scroll.y,
                        bounds.height,
                        g.lh,
                        self.buffer.line_count(),
                    );
                    if !hl.is_valid_through(vis.end) {
                        shell.request_redraw();
                    }
                }
                if let Some(f) = &state.focus
                    && f.is_window_focused
                {
                    let c = self.buffer.cursor();
                    let (row, x) = self.cursor_location(state.cache.get_mut(), &g);
                    let y = g.row_y(c.line, row);
                    shell.request_input_method(&InputMethod::Enabled {
                        cursor: Rectangle::new(Point::new(g.origin_x + x, y), Size::new(1.0, g.lh)),
                        purpose: input_method::Purpose::Normal,
                        preedit: state.preedit.as_ref().map(input_method::Preedit::as_ref),
                    });
                }
            }
            Event::Mouse(mouse::Event::ButtonPressed(button)) => {
                let Some(pos) = cursor.position_over(bounds) else {
                    if *button == mouse::Button::Left && state.focus.is_some() {
                        state.focus = None;
                        state.drag = None;
                        self.publish(shell, Action::Focused(false));
                    }
                    return;
                };
                let was_focused = state.focus.is_some();
                state.focus = Some(Focus::now());
                if !was_focused {
                    self.publish(shell, Action::Focused(true));
                }
                let scrollbar = self.hscrollbar(&g).filter(|(track, _)| track.contains(pos));
                if scrollbar.is_none()
                    && let Some(action) = g.fold_action(pos)
                {
                    if *button == mouse::Button::Left {
                        state.last_click = None;
                        state.drag = None;
                        self.publish(shell, action);
                    }
                    shell.capture_event();
                    return;
                }
                let cache = state.cache.get_mut();
                match button {
                    mouse::Button::Left => {
                        if let Some((_, thumb)) = scrollbar {
                            if !thumb.contains(pos) {
                                // Page towards the click.
                                let page = g.text.width * 0.9;
                                let dx = if pos.x < thumb.x { -page } else { page };
                                self.scroll_to(
                                    shell,
                                    &g,
                                    Vector::new(self.scroll.x + dx, self.scroll.y),
                                );
                            }
                            state.drag = Some(Drag::HScrollbar {
                                grab_x: pos.x,
                                start: self.scroll.x,
                            });
                            shell.capture_event();
                            return;
                        }
                        if g.gutter.contains(pos) && g.gutter.width > 0.0 {
                            let p = self.position_at(cache, &g, pos);
                            self.publish(shell, Action::SelectLine(p));
                            state.drag = Some(Drag::Gutter);
                            state.last_click = None;
                            shell.capture_event();
                            return;
                        }
                        let click = mouse::Click::new(pos, mouse::Button::Left, state.last_click);
                        state.last_click = Some(click);
                        let p = self.position_at(cache, &g, pos);
                        let action = match click.kind() {
                            mouse::click::Kind::Single => {
                                state.drag = Some(Drag::Text);
                                let shift = state.modifiers.shift();
                                if shift {
                                    Action::ExtendTo(p)
                                } else {
                                    Action::Click(p)
                                }
                            }
                            mouse::click::Kind::Double => Action::SelectWord(p),
                            mouse::click::Kind::Triple => Action::SelectLine(p),
                        };
                        self.publish(shell, action);
                        shell.capture_event();
                    }
                    mouse::Button::Middle => {
                        if !self.buffer.is_read_only()
                            && g.text.contains(pos)
                            && let Some(text) = clipboard.read(clipboard::Kind::Primary)
                        {
                            let p = self.position_at(cache, &g, pos);
                            self.publish(shell, Action::Click(p));
                            self.publish(shell, Action::Edit(EditAction::Paste(Arc::new(text))));
                        }
                        shell.capture_event();
                    }
                    mouse::Button::Right => {
                        let p = self.position_at(cache, &g, pos);
                        self.publish(shell, Action::ContextMenu(p, pos));
                        shell.capture_event();
                    }
                    _ => {}
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { position }) => match state.drag {
                Some(Drag::Text) => {
                    let p = self.position_at(state.cache.get_mut(), &g, *position);
                    self.publish(shell, Action::ExtendTo(p));
                }
                Some(Drag::Gutter) => {
                    let mut p = self.position_at(state.cache.get_mut(), &g, *position);
                    // position_at already chose the selection boundary on a bar.
                    if g.wrap.hidden_range(g.row_at(*position).0).is_none() {
                        p.column = 0;
                        if p.line + 1 < self.buffer.line_count()
                            && self.buffer.anchor().is_some_and(|a| a.line <= p.line)
                        {
                            p.line += 1;
                        }
                    }
                    self.publish(shell, Action::ExtendTo(p));
                }
                Some(Drag::HScrollbar { grab_x, start }) => {
                    if let Some((track, thumb)) = self.hscrollbar(&g) {
                        let max = self.content_width(g.cw) - g.text.width;
                        let span = (track.width - thumb.width).max(1.0);
                        let x = start + (position.x - grab_x) / span * max;
                        self.scroll_to(shell, &g, Vector::new(x, self.scroll.y));
                    }
                }
                None => {}
            },
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                if state.drag.take() == Some(Drag::Text)
                    && let Some(sel) = self.buffer.selected_text()
                {
                    clipboard.write(clipboard::Kind::Primary, sel);
                }
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) if cursor.is_over(bounds) => {
                let (mut dx, mut dy) = match delta {
                    mouse::ScrollDelta::Lines { x, y } => {
                        (-x * WHEEL_LINES * g.cw * 2.0, -y * WHEEL_LINES * g.lh)
                    }
                    mouse::ScrollDelta::Pixels { x, y } => (-x, -y),
                };
                if state.modifiers.shift() && dx == 0.0 {
                    std::mem::swap(&mut dx, &mut dy);
                }
                self.scroll_to(
                    shell,
                    &g,
                    Vector::new(self.scroll.x + dx, self.scroll.y + dy),
                );
                shell.capture_event();
            }
            Event::Keyboard(keyboard::Event::ModifiersChanged(m)) => {
                state.modifiers = *m;
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                physical_key,
                modifiers,
                text,
                ..
            }) if state.focus.is_some() => {
                state.modifiers = *modifiers;
                if let Some(f) = &mut state.focus {
                    f.updated_at = Instant::now();
                }
                self.handle_key(
                    (key, *physical_key, *modifiers, text.as_deref()),
                    &g,
                    state,
                    clipboard,
                    shell,
                );
            }
            Event::InputMethod(ime) if state.focus.is_some() => match ime {
                input_method::Event::Opened => {
                    state.preedit = Some(input_method::Preedit::new());
                }
                input_method::Event::Closed => {
                    state.preedit = None;
                }
                input_method::Event::Preedit(content, selection) => {
                    state.preedit = Some(input_method::Preedit {
                        content: content.clone(),
                        selection: selection.clone(),
                        text_size: Some(Pixels(self.metrics.text_size)),
                    });
                    shell.request_redraw();
                }
                input_method::Event::Commit(text) => {
                    if !self.buffer.is_read_only() && !text.is_empty() {
                        self.publish(
                            shell,
                            Action::Edit(EditAction::Paste(Arc::new(text.clone()))),
                        );
                        shell.capture_event();
                    }
                }
            },
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        let state = tree.state.downcast_ref::<State<Renderer::Paragraph>>();
        let cw = state.cache.borrow().char_width;
        let g = self.geometry(layout.bounds(), cw);
        match cursor.position_over(layout.bounds()) {
            Some(p) if self.on_action.is_some() => {
                if self.hscrollbar(&g).is_some_and(|(t, _)| t.contains(p)) {
                    mouse::Interaction::Idle
                } else if g.fold_action(p).is_some() {
                    mouse::Interaction::Pointer
                } else if g.gutter.contains(p) {
                    mouse::Interaction::Idle
                } else {
                    mouse::Interaction::Text
                }
            }
            _ => mouse::Interaction::default(),
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<State<Renderer::Paragraph>>();
        let bounds = layout.bounds();
        let Some(clip) = bounds.intersection(viewport) else {
            return;
        };
        let style = self.style;
        let mut guard = state.cache.borrow_mut();
        guard.frame += 1;
        let g = self.geometry(bounds, guard.char_width);
        let lh = g.lh;
        let line_count = self.buffer.line_count();
        let vis = g
            .wrap
            .visible_lines(self.scroll.y, bounds.height, lh, line_count);

        if let Some(hl) = self.syntax {
            hl.highlight_visible(self.buffer.lines(), vis.clone(), Some(HIGHLIGHT_BUDGET));
        }

        let cursor_pos = self.buffer.cursor();
        renderer.with_layer(clip, |renderer| {
            renderer.fill_quad(quad(bounds), style.background);
            if g.gutter.width > 0.0 {
                renderer.fill_quad(quad(g.gutter), style.gutter_background);
            }

            // Chunk backgrounds and outlines (Meld's do_snapshot_layer).
            let full_x = bounds.x;
            let full_w = bounds.width;
            for h in self.highlights {
                let (start, end) = (h.lines.start, h.lines.end);
                if end < vis.start || start > vis.end {
                    continue;
                }
                let colors = style.chunks.get(h.kind);
                let y0 = g.line_y(start);
                let y1 = g.line_y(end);
                if start != end {
                    let r =
                        Rectangle::new(Point::new(full_x, y0), Size::new(full_w, y1 - y0 + 1.0));
                    renderer.fill_quad(quad(r), colors.fill);
                    if h.current {
                        renderer.fill_quad(quad(r), style.chunks.current_chunk);
                    }
                }
                let y1 = if start == end { y0 + 1.0 } else { y1 };
                for y in [y0, y1] {
                    renderer.fill_quad(
                        quad(Rectangle::new(
                            Point::new(full_x, y),
                            Size::new(full_w, 1.0),
                        )),
                        colors.line,
                    );
                }
            }

            // Overscroll area below the last line.
            let end_y = g.line_y(line_count.max(1)) + 2.0;
            let bottom = bounds.y + bounds.height;
            if end_y < bottom {
                renderer.fill_quad(
                    quad(Rectangle::new(
                        Point::new(g.text.x, end_y),
                        Size::new(g.text.width, bottom - end_y),
                    )),
                    style.overscroll,
                );
            }

            if self.highlight_current_line && vis.contains(&cursor_pos.line) {
                renderer.fill_quad(
                    quad(Rectangle::new(
                        Point::new(g.text.x, g.line_y(cursor_pos.line)),
                        Size::new(g.text.width, g.wrap.line_height(cursor_pos.line, lh)),
                    )),
                    style.current_line,
                );
            }

            for &line in self.sync_points {
                if line >= vis.start && line <= vis.end {
                    renderer.fill_quad(
                        quad(Rectangle::new(
                            Point::new(g.text.x, g.line_y(line) - 0.5),
                            Size::new(g.text.width, 1.0),
                        )),
                        style.sync_point,
                    );
                }
            }

            // Fading highlights (Meld's animating_chunks).
            for f in self.flashes {
                if f.end < vis.start || f.start > vis.end || f.color.a <= 0.0 {
                    continue;
                }
                let mut y0 = g.line_y(f.start);
                let y1 = g.line_y(f.end);
                if y0 == y1 {
                    y0 -= 1.0;
                }
                let r = Rectangle::new(Point::new(full_x, y0), Size::new(full_w, y1 - y0 + 1.0));
                if f.stroke {
                    for edge in [
                        Rectangle { height: 1.0, ..r },
                        Rectangle {
                            y: r.y + r.height - 1.0,
                            height: 1.0,
                            ..r
                        },
                        Rectangle { width: 1.0, ..r },
                        Rectangle {
                            x: r.x + r.width - 1.0,
                            width: 1.0,
                            ..r
                        },
                    ] {
                        renderer.fill_quad(quad(edge), f.color);
                    }
                } else {
                    renderer.fill_quad(quad(r), f.color);
                }
            }
            self.draw_folds(renderer, &g, vis.clone(), clip);
        });

        // Skip hidden lines before shaping or caching their text.
        let keys: Vec<(usize, u64)> = g
            .wrap
            .text_lines(vis.clone())
            .filter(|l| *l < line_count)
            .map(|l| (l, self.ensure_line(&mut guard, l)))
            .collect();
        let cache = &*guard;

        let focused = state.focus.is_some();
        let selection = self.buffer.selection();
        let inline_sorted = self.inline.is_sorted_by_key(|h| h.line);
        let top = bounds.y;
        let bottom = bounds.y + bounds.height;

        if let Some(text_clip) = g.text.intersection(&clip) {
            renderer.with_layer(text_clip, |renderer| {
                for &(line, key) in &keys {
                    let layout = &cache.entries[&key].layout;
                    let n = layout.rows.last().map_or(0, RowLayout::end);
                    let last_row = layout.rows.len() - 1;
                    // Inline changes are usually few; avoid assuming order.
                    let inline: Vec<Range<usize>> = if inline_sorted {
                        ranges_on(self.inline, line)
                    } else {
                        self.inline
                            .iter()
                            .filter(|h| h.line == line)
                            .map(|h| h.columns.clone())
                            .collect()
                    };
                    let matches = ranges_on(self.matches, line);
                    let sel = selection.and_then(|(s, e)| {
                        (line >= s.line && line <= e.line).then(|| {
                            let a = if line == s.line { s.column } else { 0 };
                            let (b, extra) = if line == e.line {
                                (e.column, false)
                            } else {
                                (n, true)
                            };
                            (a, b, extra)
                        })
                    });
                    for (k, row) in layout.rows.iter().enumerate() {
                        let y = g.row_y(line, k);
                        if y > bottom || y + lh < top {
                            continue;
                        }
                        for r in &inline {
                            if let Some(rect) = span_rect(row, &g, y, r.start, r.end) {
                                renderer.fill_quad(quad(rect), style.inline);
                            }
                        }
                        for r in &matches {
                            if let Some(rect) = span_rect(row, &g, y, r.start, r.end) {
                                renderer.fill_quad(quad(rect), style.search_match);
                            }
                        }
                        for (r, bg) in &layout.backgrounds {
                            if let Some(rect) = span_rect(row, &g, y, r.start, r.end) {
                                renderer.fill_quad(quad(rect), *bg);
                            }
                        }
                        if let Some((a, b, extra)) = sel {
                            let color = if focused {
                                style.selection
                            } else {
                                style.selection_unfocused
                            };
                            let mut rect = span_rect(row, &g, y, a, b);
                            if extra && k == last_row && a <= n {
                                let x = g.origin_x + x_in_row(row, b.min(n), g.cw);
                                let r = rect.get_or_insert(Rectangle::new(
                                    Point::new(x, y),
                                    Size::new(0.0, lh),
                                ));
                                r.width += g.cw;
                            }
                            if let Some(r) = rect.filter(|r| r.width > 0.0) {
                                renderer.fill_quad(quad(r), color);
                            }
                        }
                        if self.show_whitespace {
                            let text = self.buffer.line(line);
                            for (i, ch) in text.chars().enumerate().take(row.end()).skip(row.start)
                            {
                                let xa = g.origin_x + x_in_row(row, i, g.cw);
                                let xb = g.origin_x + x_in_row(row, i + 1, g.cw);
                                if ch == ' ' {
                                    let d = (g.cw * 0.18).clamp(1.5, 3.0);
                                    renderer.fill_quad(
                                        quad(Rectangle::new(
                                            Point::new((xa + xb - d) / 2.0, y + (lh - d) / 2.0),
                                            Size::new(d, d),
                                        )),
                                        style.whitespace,
                                    );
                                } else if ch == '\t' {
                                    renderer.fill_quad(
                                        quad(Rectangle::new(
                                            Point::new(xa + 2.0, (y + lh / 2.0).floor()),
                                            Size::new((xb - xa - 4.0).max(1.0), 1.0),
                                        )),
                                        style.whitespace,
                                    );
                                    renderer.fill_quad(
                                        quad(Rectangle::new(
                                            Point::new(xb - 3.0, (y + lh / 2.0).floor() - 2.0),
                                            Size::new(1.0, 5.0),
                                        )),
                                        style.whitespace,
                                    );
                                }
                            }
                        }
                        renderer.fill_paragraph(
                            &row.paragraph,
                            Point::new(g.origin_x, y),
                            style.text,
                            text_clip,
                        );
                    }
                }

                if let Some(f) = &state.focus
                    && f.is_cursor_visible()
                    && state.preedit.as_ref().is_none_or(|p| p.content.is_empty())
                    && let Some(&(_, key)) = keys.iter().find(|(l, _)| *l == cursor_pos.line)
                {
                    let layout = &cache.entries[&key].layout;
                    let k = layout.row_of(cursor_pos.column);
                    let x = g.origin_x + x_in_row(&layout.rows[k], cursor_pos.column, g.cw);
                    renderer.fill_quad(
                        quad(Rectangle::new(
                            Point::new(x.floor(), g.row_y(cursor_pos.line, k)),
                            Size::new(1.5, lh),
                        )),
                        style.cursor,
                    );
                } else if line_count == 0
                    && state.focus.as_ref().is_some_and(Focus::is_cursor_visible)
                {
                    renderer.fill_quad(
                        quad(Rectangle::new(
                            Point::new(g.origin_x.floor(), g.line_y(0)),
                            Size::new(1.5, lh),
                        )),
                        style.cursor,
                    );
                }
            });
        }

        if self.show_line_numbers
            && let Some(gutter_clip) = g.gutter.intersection(&clip)
        {
            renderer.with_layer(gutter_clip, |renderer| {
                let bold = Font {
                    weight: iced::font::Weight::Bold,
                    ..self.font
                };
                let right = g.gutter.x + g.gutter.width - self.fold_width() - GUTTER_PAD - 2.0;
                for line in g.wrap.text_lines(vis.clone()) {
                    let label = (line + 1).to_string();
                    let w = label.len() as f32 * g.cw;
                    let color = if line == cursor_pos.line {
                        style.line_number_current
                    } else {
                        style.line_number
                    };
                    renderer.fill_text(
                        text::Text {
                            content: label,
                            bounds: Size::new(w + g.cw, lh),
                            size: Pixels(self.metrics.text_size),
                            line_height: text::LineHeight::Absolute(Pixels(lh)),
                            font: bold,
                            align_x: text::Alignment::Left,
                            align_y: iced::alignment::Vertical::Top,
                            shaping: text::Shaping::Basic,
                            wrapping: text::Wrapping::None,
                        },
                        Point::new(right - w, g.line_y(line)),
                        color,
                        gutter_clip,
                    );
                }
            });
        }

        if let Some((_track, thumb)) = self.hscrollbar(&g) {
            renderer.with_layer(clip, |renderer| {
                renderer.fill_quad(
                    Quad {
                        bounds: Rectangle {
                            y: thumb.y + 1.0,
                            height: thumb.height - 2.0,
                            ..thumb
                        },
                        border: Border {
                            radius: 3.0.into(),
                            ..Border::default()
                        },
                        ..Quad::default()
                    },
                    style.scrollbar,
                );
            });
        }

        // Evict stale shaped lines.
        let frame = guard.frame;
        let limit = 4 * (keys.len() + 16);
        if guard.entries.len() > limit {
            guard.entries.retain(|_, e| e.last_used + 2 >= frame);
        }
    }
}

impl<'a, Message, Theme, Renderer> From<TextPane<'a, Message>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Renderer: text::Renderer<Font = Font> + 'a,
    Theme: 'a,
{
    fn from(pane: TextPane<'a, Message>) -> Self {
        Element::new(pane)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_round_line_height_and_keep_the_existing_default() {
        assert_eq!(Metrics::new(15.0).line_height, 20.0);
        let metrics = Metrics::with_line_height(15.0, 1.50);
        assert_eq!(metrics.text_size, 15.0);
        assert_eq!(metrics.line_height, 23.0);
        assert_eq!(Metrics::with_line_height(15.0, 1.00).line_height, 15.0);
        assert_eq!(Metrics::with_line_height(128.0, 2.50).line_height, 320.0);
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct TestClipboard {
        standard: Option<String>,
        primary: Option<String>,
        reads: RefCell<Vec<clipboard::Kind>>,
        writes: Vec<(clipboard::Kind, String)>,
    }

    impl Clipboard for TestClipboard {
        fn read(&self, kind: clipboard::Kind) -> Option<String> {
            self.reads.borrow_mut().push(kind);
            match kind {
                clipboard::Kind::Standard => self.standard.clone(),
                clipboard::Kind::Primary => self.primary.clone(),
            }
        }

        fn write(&mut self, kind: clipboard::Kind, contents: String) {
            self.writes.push((kind, contents.clone()));
            match kind {
                clipboard::Kind::Standard => self.standard = Some(contents),
                clipboard::Kind::Primary => self.primary = Some(contents),
            }
        }
    }

    fn renderer() -> iced::Renderer {
        iced::futures::executor::block_on(<iced::Renderer as renderer::Headless>::new(
            Font::MONOSPACE,
            Pixels(14.0),
            Some("tiny-skia"),
        ))
        .expect("the tiny-skia headless renderer is enabled")
    }

    fn letter(c: char, modifiers: keyboard::Modifiers, text: Option<&str>) -> Event {
        let code = match c {
            '1' => key::Code::Digit1,
            '2' => key::Code::Digit2,
            '3' => key::Code::Digit3,
            '4' => key::Code::Digit4,
            'a' => key::Code::KeyA,
            'c' => key::Code::KeyC,
            'f' => key::Code::KeyF,
            'i' => key::Code::KeyI,
            's' => key::Code::KeyS,
            'v' => key::Code::KeyV,
            'x' => key::Code::KeyX,
            'z' => key::Code::KeyZ,
            _ => panic!("unexpected test key {c}"),
        };
        let key = keyboard::Key::Character(c.to_string().into());
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: key::Physical::Code(code),
            location: keyboard::Location::Standard,
            modifiers,
            text: text.map(Into::into),
            repeat: false,
        })
    }

    fn named(key: key::Named, modifiers: keyboard::Modifiers) -> Event {
        let key = keyboard::Key::Named(key);
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        })
    }

    // Deliver events through the widget, then apply its published actions as
    // the application does. Focus is obtained through an ordinary mouse click.
    fn send(
        buffer: &mut Buffer,
        clipboard: &mut TestClipboard,
        renderer: &iced::Renderer,
        event: Event,
        focused: bool,
        interactive: bool,
    ) -> (bool, Vec<Action>) {
        let style = PaneStyle::default();
        let mut pane = TextPane::new(buffer, &style);
        if interactive {
            pane = pane.on_action(|action| action);
        }
        let widget: &mut dyn Widget<Action, iced::Theme, iced::Renderer> = &mut pane;
        let mut tree = Tree::new(&*widget);
        let node = layout::Node::new(Size::new(400.0, 200.0));
        let bounds = Rectangle::new(Point::new(0.0, 0.0), Size::new(400.0, 200.0));
        let cursor = mouse::Cursor::Available(Point::new(60.0, 10.0));
        let mut actions = Vec::new();
        if focused {
            let mut shell = Shell::new(&mut actions);
            widget.update(
                &mut tree,
                &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Layout::new(&node),
                cursor,
                renderer,
                clipboard,
                &mut shell,
                &bounds,
            );
            actions.clear();
        }
        let mut shell = Shell::new(&mut actions);
        widget.update(
            &mut tree,
            &event,
            Layout::new(&node),
            cursor,
            renderer,
            clipboard,
            &mut shell,
            &bounds,
        );
        let captured = shell.is_event_captured();
        drop(pane);
        for action in &actions {
            buffer.perform(action.clone());
        }
        (captured, actions)
    }

    fn selected_buffer() -> Buffer {
        let mut buffer = Buffer::from_text("alpha\nbeta");
        buffer.select(Position::new(0, 1), Position::new(1, 2));
        buffer
    }

    fn snapshot(buffer: &Buffer) -> (Vec<String>, Position, Option<Position>, u64, u64) {
        (
            buffer.lines().to_vec(),
            buffer.cursor(),
            buffer.anchor(),
            buffer.revision(),
            buffer.cursor_revision(),
        )
    }

    fn clipboard() -> TestClipboard {
        TestClipboard {
            standard: Some("X\r\nY".into()),
            primary: Some("primary".into()),
            ..TestClipboard::default()
        }
    }

    #[test]
    fn zoom_confirms_unchanged_wrap_columns_once() {
        let renderer = renderer();
        let buffer = Buffer::from_text("short");
        let style = PaneStyle::default();
        let mut wrap = WrapLayout::new(crate::wrap::WrapMode::Char);
        wrap.set_columns(1);
        let mut pane = TextPane::new(&buffer, &style)
            .show_line_numbers(false)
            .wrap(&wrap)
            .on_action(|a| a);
        let widget: &dyn Widget<Action, iced::Theme, iced::Renderer> = &pane;
        let mut tree = Tree::new(widget);
        let bounds = Rectangle::with_size(Size::new(8.0, 100.0));
        for (size, reports) in [(15.0, 0), (16.0, 1), (16.0, 0)] {
            pane = pane.metrics(Metrics::new(size));
            let widget: &mut dyn Widget<Action, iced::Theme, iced::Renderer> = &mut pane;
            let limits = layout::Limits::new(Size::ZERO, bounds.size());
            let node = widget.layout(&mut tree, &renderer, &limits);
            let mut actions = Vec::new();
            widget.update(
                &mut tree,
                &Event::Window(window::Event::RedrawRequested(Instant::now())),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard(),
                &mut Shell::new(&mut actions),
                &bounds,
            );
            actions.retain(|a| matches!(a, Action::WrapColumns(_)));
            assert_eq!(actions.len(), reports);
            assert!(actions.iter().all(|a| matches!(a, Action::WrapColumns(1))));
        }
    }

    #[test]
    fn command_select_all_through_key_pressed() {
        let mut buffer = Buffer::from_text("alpha\nbeta");
        let mut clipboard = clipboard();
        let before_clipboard = clipboard.clone();
        let (captured, actions) = send(
            &mut buffer,
            &mut clipboard,
            &renderer(),
            letter('a', keyboard::Modifiers::COMMAND, Some("a")),
            true,
            true,
        );
        assert!(captured);
        assert_eq!(actions, vec![Action::SelectAll]);
        assert_eq!(buffer.selected_text().as_deref(), Some("alpha\nbeta"));
        assert_eq!((buffer.revision(), buffer.cursor_revision()), (0, 1));
        assert_eq!(clipboard, before_clipboard);
    }

    #[test]
    fn command_copy_through_key_pressed() {
        let mut buffer = selected_buffer();
        let before = snapshot(&buffer);
        let mut clipboard = clipboard();
        let (captured, actions) = send(
            &mut buffer,
            &mut clipboard,
            &renderer(),
            letter('c', keyboard::Modifiers::COMMAND, Some("c")),
            true,
            true,
        );
        assert!(captured);
        assert!(actions.is_empty());
        assert_eq!(snapshot(&buffer), before);
        assert_eq!(clipboard.standard.as_deref(), Some("lpha\nbe"));
        assert_eq!(clipboard.primary.as_deref(), Some("primary"));
        assert!(clipboard.reads.borrow().is_empty());
        assert_eq!(
            clipboard.writes,
            vec![(clipboard::Kind::Standard, "lpha\nbe".into())]
        );
    }

    #[test]
    fn command_cut_through_key_pressed() {
        let mut buffer = selected_buffer();
        let mut clipboard = clipboard();
        let (captured, actions) = send(
            &mut buffer,
            &mut clipboard,
            &renderer(),
            letter('x', keyboard::Modifiers::COMMAND, Some("x")),
            true,
            true,
        );
        assert!(captured);
        assert_eq!(actions, vec![Action::Edit(EditAction::Delete)]);
        assert_eq!(buffer.lines(), &["ata"]);
        assert_eq!(buffer.cursor(), Position::new(0, 1));
        assert_eq!((buffer.revision(), buffer.cursor_revision()), (1, 2));
        assert_eq!(clipboard.standard.as_deref(), Some("lpha\nbe"));
        assert_eq!(clipboard.primary.as_deref(), Some("primary"));
        assert!(clipboard.reads.borrow().is_empty());
        assert_eq!(
            clipboard.writes,
            vec![(clipboard::Kind::Standard, "lpha\nbe".into())]
        );
    }

    #[test]
    fn command_paste_through_key_pressed() {
        let mut buffer = selected_buffer();
        let mut clipboard = clipboard();
        let (captured, actions) = send(
            &mut buffer,
            &mut clipboard,
            &renderer(),
            letter('v', keyboard::Modifiers::COMMAND, Some("v")),
            true,
            true,
        );
        assert!(captured);
        assert_eq!(
            actions,
            vec![Action::Edit(EditAction::Paste(Arc::new("X\r\nY".into())))]
        );
        assert_eq!(buffer.lines(), &["aX", "Yta"]);
        assert_eq!(buffer.cursor(), Position::new(1, 1));
        assert_eq!((buffer.revision(), buffer.cursor_revision()), (1, 2));
        assert_eq!(*clipboard.reads.borrow(), vec![clipboard::Kind::Standard]);
        assert!(clipboard.writes.is_empty());
        assert_eq!(clipboard.standard.as_deref(), Some("X\r\nY"));
        assert_eq!(clipboard.primary.as_deref(), Some("primary"));
    }

    #[test]
    fn read_only_allows_select_and_copy_but_not_cut_or_paste() {
        let renderer = renderer();
        let mut buffer = Buffer::from_text("alpha\nbeta");
        buffer.set_read_only(true);
        let mut clipboard = clipboard();
        let (captured, actions) = send(
            &mut buffer,
            &mut clipboard,
            &renderer,
            letter('a', keyboard::Modifiers::COMMAND, Some("a")),
            true,
            true,
        );
        assert!(captured);
        assert_eq!(actions, vec![Action::SelectAll]);
        assert_eq!(buffer.selected_text().as_deref(), Some("alpha\nbeta"));
        let (captured, actions) = send(
            &mut buffer,
            &mut clipboard,
            &renderer,
            letter('c', keyboard::Modifiers::COMMAND, Some("c")),
            true,
            true,
        );
        assert!(captured);
        assert!(actions.is_empty());
        assert_eq!(clipboard.standard.as_deref(), Some("alpha\nbeta"));
        assert_eq!(
            clipboard.writes,
            vec![(clipboard::Kind::Standard, "alpha\nbeta".into())]
        );
        let before = snapshot(&buffer);
        let before_clipboard = clipboard.clone();
        for c in ['x', 'v'] {
            let (captured, actions) = send(
                &mut buffer,
                &mut clipboard,
                &renderer,
                letter(c, keyboard::Modifiers::COMMAND, Some(&c.to_string())),
                true,
                true,
            );
            assert!(!captured, "read-only {c}");
            assert!(actions.is_empty());
            assert_eq!(snapshot(&buffer), before);
            assert_eq!(clipboard, before_clipboard);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_option_text_takes_priority_over_tab_shortcuts() {
        use keyboard::Modifiers;
        let renderer = renderer();
        let mut buffer = Buffer::from_text("");
        let mut clipboard = clipboard();
        let before_clipboard = clipboard.clone();
        for (digit, modifiers, symbol) in [
            ('1', Modifiers::ALT, '|'),
            ('2', Modifiers::ALT, '@'),
            ('3', Modifiers::ALT, '#'),
            ('4', Modifiers::ALT | Modifiers::SHIFT, '¢'),
        ] {
            let (captured, actions) = send(
                &mut buffer,
                &mut clipboard,
                &renderer,
                letter(digit, modifiers, Some(&symbol.to_string())),
                true,
                true,
            );
            assert!(captured, "{modifiers:?}+{digit}");
            assert_eq!(actions, vec![Action::Edit(EditAction::Insert(symbol))]);
        }
        assert_eq!(buffer.lines(), &["|@#¢"]);
        assert_eq!(clipboard, before_clipboard);
    }

    #[test]
    fn alt_shortcuts_fall_through_without_editable_text_input() {
        use keyboard::Modifiers;
        let renderer = renderer();
        let alt = Modifiers::ALT;
        for (event, focused, read_only) in [
            (letter('2', alt, Some("@")), false, false),
            (letter('2', alt, Some("@")), true, true),
            (letter('2', alt, None), true, false),
            (letter('2', alt, Some("\u{1}")), true, false),
            (named(key::Named::ArrowDown, alt), true, false),
            (
                named(key::Named::ArrowLeft, alt | Modifiers::SHIFT),
                true,
                false,
            ),
        ] {
            let mut buffer = selected_buffer();
            buffer.set_read_only(read_only);
            let before = snapshot(&buffer);
            let mut clipboard = clipboard();
            let before_clipboard = clipboard.clone();
            let (captured, actions) =
                send(&mut buffer, &mut clipboard, &renderer, event, focused, true);
            assert!(!captured);
            assert!(actions.is_empty());
            assert_eq!(snapshot(&buffer), before);
            assert_eq!(clipboard, before_clipboard);
        }
    }

    #[test]
    fn unsupported_modifiers_leave_events_and_state_untouched() {
        let renderer = renderer();
        let mut modifiers = vec![
            keyboard::Modifiers::ALT | keyboard::Modifiers::CTRL,
            keyboard::Modifiers::ALT | keyboard::Modifiers::LOGO,
        ];
        if !cfg!(target_os = "macos") {
            modifiers.extend([
                keyboard::Modifiers::ALT,
                keyboard::Modifiers::ALT | keyboard::Modifiers::SHIFT,
                keyboard::Modifiers::LOGO,
                keyboard::Modifiers::LOGO | keyboard::Modifiers::CTRL,
            ]);
        }
        for modifier in modifiers {
            for c in ['a', 'c', 'x', 'v'] {
                let mut buffer = selected_buffer();
                let before = snapshot(&buffer);
                let mut clipboard = clipboard();
                let before_clipboard = clipboard.clone();
                let (captured, actions) = send(
                    &mut buffer,
                    &mut clipboard,
                    &renderer,
                    letter(c, modifier, Some(&c.to_string())),
                    true,
                    true,
                );
                assert!(!captured, "{modifier:?}+{c}");
                assert!(actions.is_empty());
                assert_eq!(snapshot(&buffer), before);
                assert_eq!(clipboard, before_clipboard);
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_command_named_keys_keep_previous_fallthrough() {
        let renderer = renderer();
        for key in [
            key::Named::Backspace,
            key::Named::Delete,
            key::Named::ArrowLeft,
            key::Named::ArrowRight,
            key::Named::ArrowUp,
            key::Named::ArrowDown,
            key::Named::Home,
            key::Named::End,
            key::Named::Insert,
            key::Named::PageUp,
            key::Named::PageDown,
        ] {
            for modifiers in [
                keyboard::Modifiers::COMMAND,
                keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT,
            ] {
                let mut buffer = selected_buffer();
                let before = snapshot(&buffer);
                let mut clipboard = clipboard();
                let before_clipboard = clipboard.clone();
                let (captured, actions) = send(
                    &mut buffer,
                    &mut clipboard,
                    &renderer,
                    named(key, modifiers),
                    true,
                    true,
                );
                assert!(!captured, "{modifiers:?}+{key:?}");
                assert!(actions.is_empty(), "{modifiers:?}+{key:?}: {actions:?}");
                assert_eq!(snapshot(&buffer), before, "{modifiers:?}+{key:?}");
                assert_eq!(clipboard, before_clipboard, "{modifiers:?}+{key:?}");
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn assert_mac_command_letters_with_extra_modifier_are_ignored(extra: keyboard::Modifiers) {
        let renderer = renderer();
        for c in ['c', 'x', 'a', 'v'] {
            let mut buffer = selected_buffer();
            let before = snapshot(&buffer);
            let mut clipboard = clipboard();
            let before_clipboard = clipboard.clone();
            let (captured, actions) = send(
                &mut buffer,
                &mut clipboard,
                &renderer,
                letter(
                    c,
                    keyboard::Modifiers::COMMAND | extra,
                    Some(&c.to_string()),
                ),
                true,
                true,
            );
            assert!(!captured, "Command+{extra:?}+{c}");
            assert!(actions.is_empty());
            assert_eq!(snapshot(&buffer), before);
            assert_eq!(clipboard, before_clipboard);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_command_shift_letters_keep_previous_fallthrough() {
        assert_mac_command_letters_with_extra_modifier_are_ignored(keyboard::Modifiers::SHIFT);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_command_control_letters_keep_previous_fallthrough() {
        assert_mac_command_letters_with_extra_modifier_are_ignored(keyboard::Modifiers::CTRL);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn control_is_not_a_command_alias_on_mac() {
        let renderer = renderer();
        for (c, text) in [
            ('a', "\u{1}"),
            ('c', "\u{3}"),
            ('x', "\u{18}"),
            ('v', "\u{16}"),
        ] {
            let mut buffer = selected_buffer();
            let before = snapshot(&buffer);
            let mut clipboard = clipboard();
            let before_clipboard = clipboard.clone();
            let (captured, actions) = send(
                &mut buffer,
                &mut clipboard,
                &renderer,
                letter(c, keyboard::Modifiers::CTRL, Some(text)),
                true,
                true,
            );
            assert!(!captured, "Ctrl+{c}");
            assert!(actions.is_empty());
            assert_eq!(snapshot(&buffer), before);
            assert_eq!(clipboard, before_clipboard);
        }
    }

    #[test]
    fn shortcuts_require_focus_and_an_action_handler() {
        let renderer = renderer();
        for (focused, interactive) in [(false, true), (true, false)] {
            for c in ['a', 'c', 'x', 'v'] {
                let mut buffer = selected_buffer();
                let before = snapshot(&buffer);
                let mut clipboard = clipboard();
                let before_clipboard = clipboard.clone();
                let (captured, actions) = send(
                    &mut buffer,
                    &mut clipboard,
                    &renderer,
                    letter(c, keyboard::Modifiers::COMMAND, Some(&c.to_string())),
                    focused,
                    interactive,
                );
                assert!(
                    !captured,
                    "focused={focused}, interactive={interactive}, {c}"
                );
                assert!(actions.is_empty());
                assert_eq!(snapshot(&buffer), before);
                assert_eq!(clipboard, before_clipboard);
            }
        }
    }

    #[test]
    fn application_shortcuts_fall_through_the_editor() {
        let renderer = renderer();
        for c in ['s', 'z', 'f', 'i'] {
            let mut buffer = selected_buffer();
            let before = snapshot(&buffer);
            let mut clipboard = clipboard();
            let before_clipboard = clipboard.clone();
            let (captured, actions) = send(
                &mut buffer,
                &mut clipboard,
                &renderer,
                letter(c, keyboard::Modifiers::COMMAND, Some(&c.to_string())),
                true,
                true,
            );
            assert!(!captured, "Command+{c}");
            assert!(actions.is_empty());
            assert_eq!(snapshot(&buffer), before);
            assert_eq!(clipboard, before_clipboard);
        }
    }

    #[test]
    fn previous_text_navigation_and_shift_clipboard_shortcuts_still_work() {
        let renderer = renderer();
        let mut buffer = selected_buffer();
        let mut clipboard = clipboard();
        let (captured, actions) = send(
            &mut buffer,
            &mut clipboard,
            &renderer,
            named(key::Named::Delete, keyboard::Modifiers::SHIFT),
            true,
            true,
        );
        assert!(captured);
        assert_eq!(actions, vec![Action::Edit(EditAction::Delete)]);
        assert_eq!(buffer.lines(), &["ata"]);
        assert_eq!(clipboard.standard.as_deref(), Some("lpha\nbe"));
        let (captured, actions) = send(
            &mut buffer,
            &mut clipboard,
            &renderer,
            named(key::Named::Insert, keyboard::Modifiers::SHIFT),
            true,
            true,
        );
        assert!(captured);
        assert_eq!(
            actions,
            vec![Action::Edit(EditAction::Paste(Arc::new("lpha\nbe".into())))]
        );
        assert_eq!(buffer.lines(), &["alpha", "beta"]);
        let (captured, actions) = send(
            &mut buffer,
            &mut clipboard,
            &renderer,
            named(key::Named::Home, keyboard::Modifiers::empty()),
            true,
            true,
        );
        assert!(captured);
        assert_eq!(actions, vec![Action::Move(Motion::Home)]);
        assert_eq!(buffer.cursor(), Position::new(1, 0));
        let (captured, actions) = send(
            &mut buffer,
            &mut clipboard,
            &renderer,
            letter('a', keyboard::Modifiers::empty(), Some("a")),
            true,
            true,
        );
        assert!(captured);
        assert_eq!(actions, vec![Action::Edit(EditAction::Insert('a'))]);
        assert_eq!(buffer.lines(), &["alpha", "abeta"]);
    }

    #[test]
    fn fold_controls_keep_shared_indices_and_leave_the_selection_intact() {
        let renderer = renderer();
        let style = PaneStyle::default();
        let mut b = Buffer::from_text("a\nb\nc\nd\ne\nf\ng\nh\ni\nj");
        b.select(Position::new(1, 0), Position::new(8, 1));
        let before = snapshot(&b);
        let mut w = WrapLayout::default();
        w.set_folds(vec![
            crate::Fold {
                candidate: 1..4,
                hidden: None,
            },
            crate::Fold {
                candidate: 4..9,
                hidden: Some(5..8),
            },
        ]);
        w.update(&b);
        let mut pane = text_pane(&b, &style)
            .show_line_numbers(false)
            .wrap(&w)
            .scroll(Vector::new(8.0, 19.0))
            .on_action(|a| a);
        let widget: &mut dyn Widget<Action, iced::Theme, iced::Renderer> = &mut pane;
        let mut tree = Tree::new(&*widget);
        let node = layout::Node::new(Size::new(400.0, 200.0));
        let mut clicks = vec![];
        for (x, y) in [
            (8.0, 9.0),
            (8.0, 85.0),
            (25.0, 85.0),
            (200.0, 85.0),
            (390.0, 85.0),
        ] {
            let mut shell = Shell::new(&mut clicks);
            widget.update(
                &mut tree,
                &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Layout::new(&node),
                mouse::Cursor::Available(Point::new(x, y)),
                &renderer,
                &mut clipboard(),
                &mut shell,
                &Rectangle::with_size(node.size()),
            );
            assert!(shell.is_event_captured());
        }
        drop(pane);
        assert_eq!(
            clicks,
            vec![
                Action::Focused(true),
                Action::ToggleFold(0),
                Action::ToggleFold(1),
                Action::RevealFold {
                    index: 1,
                    from_start: true
                },
                Action::ToggleFold(1),
                Action::RevealFold {
                    index: 1,
                    from_start: false
                },
            ]
        );
        for action in clicks {
            assert_eq!(b.perform(action), None);
        }
        assert_eq!(snapshot(&b), before);
    }

    #[test]
    fn gutter_drag_over_bar_selects_through_fold_not_next_line() {
        let renderer = renderer();
        let style = PaneStyle::default();
        let mut b = Buffer::from_text("a\nb\nc\nd\ne\nf");
        b.select(Position::default(), Position::new(1, 0));
        let mut w = WrapLayout::default();
        w.set_folds(vec![crate::Fold {
            candidate: 1..4,
            hidden: Some(1..4),
        }]);
        w.update(&b);
        let mut pane = text_pane(&b, &style).wrap(&w).on_action(|a| a);
        let widget: &mut dyn Widget<Action, iced::Theme, iced::Renderer> = &mut pane;
        let mut tree = Tree::new(&*widget);
        let node = layout::Node::new(Size::new(400.0, 200.0));
        let mut actions = vec![];
        for event in [
            mouse::Event::ButtonPressed(mouse::Button::Left),
            mouse::Event::CursorMoved {
                position: Point::new(4.0, 25.0),
            },
        ] {
            widget.update(
                &mut tree,
                &Event::Mouse(event),
                Layout::new(&node),
                mouse::Cursor::Available(Point::new(4.0, 5.0)),
                &renderer,
                &mut clipboard(),
                &mut Shell::new(&mut actions),
                &Rectangle::with_size(node.size()),
            );
        }
        drop(pane);
        for action in actions {
            b.perform(action);
        }
        assert_eq!(b.selected_text().as_deref(), Some("a\nb\nc\nd\n"));
    }

    #[test]
    fn folded_vertical_goal_expires_after_horizontal_motion() {
        use key::Named::{ArrowDown, ArrowLeft, ArrowRight};

        let renderer = renderer();
        let style = PaneStyle::default();
        let mut b = Buffer::from_text("abcdef\nx\nabcdef\na\nb\nc");
        let mut w = WrapLayout::default();
        w.set_folds(vec![crate::Fold {
            candidate: 3..6,
            hidden: Some(3..6),
        }]);
        w.update(&b);
        let node = layout::Node::new(Size::new(400.0, 200.0));
        let mut tree = Tree::empty();
        let mut send_event = |b: &mut Buffer, event: Event| {
            let mut pane = text_pane(b, &style).wrap(&w).on_action(|a| a);
            let widget: &mut dyn Widget<Action, iced::Theme, iced::Renderer> = &mut pane;
            tree.diff(&*widget);
            let mut actions = Vec::new();
            let mut shell = Shell::new(&mut actions);
            widget.update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(Point::new(60.0, 5.0)),
                &renderer,
                &mut clipboard(),
                &mut shell,
                &Rectangle::with_size(node.size()),
            );
            assert!(shell.is_event_captured());
            drop(pane);
            for action in actions {
                assert_eq!(b.perform(action), None);
            }
        };
        send_event(
            &mut b,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        );
        for (keys, column) in [
            (&[ArrowDown, ArrowDown][..], 5),
            (&[ArrowDown, ArrowLeft, ArrowRight, ArrowDown][..], 1),
        ] {
            b.set_cursor(Position::new(0, 5), false);
            for &key in keys {
                send_event(&mut b, named(key, keyboard::Modifiers::empty()));
            }
            assert_eq!(b.cursor(), Position::new(2, column));
        }
    }

    #[test]
    fn folded_navigation_and_hit_testing_skip_hidden_text() {
        let style = PaneStyle::default();
        let mut b = Buffer::from_text("abcd\n1\n2\n3\nefgh");
        b.set_cursor(Position::new(0, 2), false);
        let mut w = WrapLayout::default();
        w.set_folds(vec![crate::Fold {
            candidate: 1..4,
            hidden: Some(1..4),
        }]);
        for mode in [crate::WrapMode::None, crate::WrapMode::Char] {
            w.set_mode(mode);
            w.set_columns(2);
            w.update(&b);
            let pane = text_pane::<Action>(&b, &style)
                .wrap(&w)
                .scroll(Vector::new(8.0, 0.0));
            let g = pane.geometry(Rectangle::with_size(Size::new(400.0, 200.0)), 8.0);
            let mut cache = LineCache::<<iced::Renderer as text::Renderer>::Paragraph>::default();
            let col = if w.is_wrapping() { 0 } else { 2 };
            assert_eq!(g.scroll.x, if w.is_wrapping() { 0.0 } else { 8.0 });
            assert_eq!(
                pane.vertical_target(&mut cache, &g, None, 1).0,
                Position::new(4, col)
            );
            let point = Point::new(g.origin_x + 8.0, g.line_y(4) + 1.0);
            assert_eq!(pane.position_at(&mut cache, &g, point), Position::new(4, 1));
        }
    }

    #[test]
    fn visible_line_math() {
        assert_eq!(visible_lines(0.0, 100.0, 20.0, 100), 0..5);
        assert_eq!(visible_lines(10.0, 100.0, 20.0, 100), 0..6);
        assert_eq!(visible_lines(1990.0, 100.0, 20.0, 100), 99..100);
        assert_eq!(visible_lines(0.0, 100.0, 20.0, 0), 0..1);
        assert_eq!(content_height(10, 20.0, 5), 300.0);
        assert_eq!(max_scroll_y(10, 20.0, 5, 100.0), 200.0);
        assert_eq!(max_scroll_y(1, 20.0, 0, 100.0), 0.0);
    }

    #[test]
    fn digit_count() {
        assert_eq!(digits(0), 1);
        assert_eq!(digits(9), 1);
        assert_eq!(digits(99), 2);
        assert_eq!(digits(100), 3);
    }
}

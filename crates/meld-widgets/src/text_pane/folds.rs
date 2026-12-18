//! Fold controls use window coordinates. They stay fixed during horizontal scrolling.

use super::*;
use crate::Fold;

fn marker(fold: &Fold) -> usize {
    fold.hidden.as_ref().unwrap_or(&fold.candidate).start
}

impl Geometry<'_> {
    fn edge_width(&self) -> f32 {
        (4.0 * self.cw).min(self.text.width / 4.0)
    }

    pub(super) fn fold_action(&self, pos: Point) -> Option<Action> {
        let (line, row) = self.row_at(pos);
        let (index, fold) = self.wrap.fold_at(line)?;
        if row != 0 || line != marker(fold) {
            return None;
        }
        if pos.x < self.text.x {
            // A bar has no line number to select.
            return (fold.hidden.is_some() || pos.x >= self.text.x - self.lh)
                .then_some(Action::ToggleFold(index));
        }
        fold.hidden.as_ref()?;
        let x = pos.x - self.text.x;
        let edge = self.edge_width();
        if x < edge || x >= self.text.width - edge {
            Some(Action::RevealFold {
                index,
                from_start: x < edge,
            })
        } else {
            Some(Action::ToggleFold(index))
        }
    }
}

impl<Message> TextPane<'_, Message> {
    pub(super) fn draw_folds<R: text::Renderer<Font = Font>>(
        &self,
        renderer: &mut R,
        g: &Geometry<'_>,
        visible: Range<usize>,
        clip: Rectangle,
    ) {
        let folds = g.wrap.folds();
        let start = folds.partition_point(|f| marker(f) < visible.start);
        for fold in folds[start..]
            .iter()
            .take_while(|f| marker(f) < visible.end)
        {
            let y = g.line_y(marker(fold));
            let label = |renderer: &mut R, x: f32, width: f32, content: String| {
                let bounds = Rectangle::new(Point::new(x, y), Size::new(width, g.lh));
                if let Some(clip) = bounds.intersection(&clip) {
                    renderer.fill_text(
                        text::Text {
                            content,
                            bounds: bounds.size(),
                            size: Pixels(self.metrics.text_size),
                            line_height: text::LineHeight::Absolute(Pixels(g.lh)),
                            font: self.font,
                            align_x: text::Alignment::Center,
                            align_y: iced::alignment::Vertical::Top,
                            shaping: text::Shaping::Advanced,
                            wrapping: text::Wrapping::None,
                        },
                        Point::new(bounds.center_x(), y),
                        self.style.text,
                        clip,
                    );
                }
            };
            let x = g.text.x;
            let Some(hidden) = &fold.hidden else {
                label(renderer, x - g.lh, g.lh, "▾".into());
                continue;
            };
            label(renderer, x - g.lh, g.lh, "▸".into());
            let bar = Rectangle::new(Point::new(x, y), Size::new(g.text.width, g.lh));
            let selected = self
                .buffer
                .selection()
                .is_some_and(|(a, b)| a.line < hidden.end && b > Position::new(hidden.start, 0));
            renderer.fill_quad(
                quad(bar),
                if selected {
                    self.style.selection
                } else {
                    self.style.gutter_background
                },
            );
            let edge = g.edge_width();
            let width = bar.width - 2.0 * edge;
            let mut count = format!("{} hidden lines", hidden.len());
            if count.len() as f32 * g.cw > width {
                count = hidden.len().to_string();
            }
            label(renderer, x, edge, "↓ 5".into());
            label(renderer, x + edge, width, count);
            label(renderer, x + bar.width - edge, edge, "5 ↑".into());
        }
    }
}

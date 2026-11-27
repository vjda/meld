//! The temporary exclusion count and its anchored management panel.

use std::collections::HashSet;

use iced::widget::{column, container, mouse_area, opaque, row, scrollable, stack, text};
use iced::{Element, Length};

use super::Message;
use crate::ui;

pub(super) fn bar(
    count: usize,
    added: Option<usize>,
    can_change: bool,
) -> Element<'static, Message> {
    let mut bar = row![
        text(tr!("{count} exclusions in this comparison", count = count))
            .size(14)
            .width(Length::Fill)
    ]
    .spacing(8)
    .align_y(iced::Center);
    if let Some(added) = added {
        bar = bar
            .push(text(tr!("{count} exclusions added ·", count = added)).size(14))
            .push(ui::text_button(
                tr!("Undo"),
                can_change.then_some(Message::UndoExclusion),
            ));
    }
    let manage = ui::text_button(tr!("Manage"), Some(Message::ToggleExclusions));
    container(bar.push(manage))
        .padding([4, 12])
        .width(Length::Fill)
        .style(ui::header_bar)
        .into()
}

/// The base starts just below the bar. Keep its layout when the panel opens.
pub(super) fn below_bar<'a>(
    base: impl Into<Element<'a, Message>>,
    excluded: &[Vec<String>],
    stale: &[Vec<String>],
    open: bool,
    can_change: bool,
) -> Element<'a, Message> {
    let mut layers = stack![base.into()];
    if open {
        let panel = panel(excluded, stale, can_change);
        let layer = container(opaque(panel))
            .padding([4, 12])
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(iced::Right);
        layers = layers.push(
            mouse_area(layer)
                .on_press(Message::ClosePopup)
                .on_right_press(Message::ClosePopup),
        );
    }
    layers.into()
}

fn panel(
    excluded: &[Vec<String>],
    stale: &[Vec<String>],
    can_change: bool,
) -> Element<'static, Message> {
    let stale: HashSet<_> = stale.iter().map(Vec::as_slice).collect();
    let mut entries = column![].spacing(4).width(Length::Fill);
    for key in excluded {
        let mut path =
            column![text(key.join(std::path::MAIN_SEPARATOR_STR)).size(14)].width(Length::Fill);
        if stale.contains(key.as_slice()) {
            path = path.push(text(tr!("no longer exists")).size(13).style(ui::dim_text));
        }
        entries = entries.push(
            row![
                path,
                ui::text_button(
                    tr!("Restore"),
                    can_change.then(|| Message::RestoreExclusion(key.clone())),
                ),
            ]
            .spacing(8)
            .align_y(iced::Center),
        );
    }

    container(
        column![
            text(tr!("Exclusions in this comparison"))
                .size(15)
                .font(ui::bold()),
            // Reserve space for the title and footer before sizing the scrollable list.
            container(scrollable(entries).height(Length::Fill)).max_height(320),
            ui::separator(false),
            ui::text_button(
                tr!("Restore all"),
                can_change.then_some(Message::RestoreAllExclusions),
            ),
        ]
        .spacing(8),
    )
    .padding(12)
    .max_width(420)
    .style(ui::popover)
    .into()
}

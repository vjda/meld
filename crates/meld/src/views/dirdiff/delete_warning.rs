//! Pre-trash confirmation for folders in a comparison that can hide entries.

use iced::widget::{button, text};
use iced::{Element, Task};

use super::{Message, Op, scan::background};
use crate::ui;

/// Holds the original batch until the user answers the warning.
pub(super) struct Warning {
    pub id: u64,
    pub ops: Vec<Op>,
    pub validating: bool,
}

impl Warning {
    pub fn validate(&self) -> Task<Message> {
        let ops = self.ops.clone();
        let id = self.id;
        Task::perform(
            async move { background(move || valid_targets(&ops)).await },
            move |result| Message::DeleteValidationFinished(id, result == Some(true)),
        )
    }

    pub fn view(&self) -> Element<'_, Message> {
        ui::modal::dialog(
            tr!("Move to Trash?"),
            text(tr!(
                "Deleting a folder may also delete items not shown in the comparison."
            )),
            vec![
                button(text(tr!("Cancel")))
                    .style(button::secondary)
                    .on_press(Message::DeleteWarningAnswer(self.id, false))
                    .into(),
                button(text(tr!("Move to Trash")))
                    .style(button::danger)
                    .on_press_maybe(
                        (!self.validating).then_some(Message::DeleteWarningAnswer(self.id, true)),
                    )
                    .into(),
            ],
        )
    }
}

pub(super) fn valid_targets(ops: &[Op]) -> bool {
    ops.iter().all(|op| {
        matches!(
            op,
            Op::Delete {
                expected: Some(_),
                ..
            }
        ) && op.target_unchanged()
    })
}

pub(super) fn targets_changed() -> String {
    tr!(
        "The selected paths changed or could not be verified. Refresh the comparison and try again."
    )
    .into()
}

use std::rc::Rc;

use gpui::{
    App, ClickEvent, CursorStyle, Role, SharedString, Toggled, Window, div, prelude::*, px,
};
use noon::{
    Badge, BadgeTone, FontWeight, Icon, IconName, NoonColors, ProjectHue, Radius, SemanticPalette,
    TypeScale,
};
use pigeon_core::model::RsvpStatus;

const CHOICE_HEIGHT: f32 = 28.0;

/// The answers to an invitation, in the order they are offered.
const CHOICES: [(RsvpStatus, &str); 3] = [
    (RsvpStatus::Accepted, "Accept"),
    (RsvpStatus::Tentative, "Maybe"),
    (RsvpStatus::Declined, "Decline"),
];

type AnswerHandler = Rc<dyn Fn(RsvpStatus, &mut Window, &mut App)>;

/// Accept in green, Maybe in amber and Decline in red. The answer that was given has its color and
/// a check mark, and the others stay neutral.
pub(crate) struct RsvpControl {
    /// One for each choice, in the order of [`CHOICES`].
    pub ids: [&'static str; 3],
    pub status: RsvpStatus,
    pub is_disabled: bool,
    pub on_answer: AnswerHandler,
}

pub(crate) fn rsvp_badge() -> Badge {
    Badge::new("RSVP").tone(BadgeTone::Default)
}

/// What the user has answered so far.
pub(crate) fn answer_sentence(status: RsvpStatus) -> &'static str {
    match status {
        RsvpStatus::Accepted => "You accepted",
        RsvpStatus::Tentative => "You replied maybe",
        RsvpStatus::Declined => "You declined",
        RsvpStatus::NeedsAction => "Waiting for your answer",
    }
}

/// The answer of a guest.
pub(crate) fn answer_badge(status: RsvpStatus) -> Badge {
    match status {
        RsvpStatus::Accepted => Badge::new("Accepted")
            .tone(BadgeTone::Ok)
            .icon(IconName::Check),
        RsvpStatus::Tentative => Badge::new("Maybe").tone(BadgeTone::Project(ProjectHue::Amber)),
        RsvpStatus::Declined => Badge::new("Declined")
            .tone(BadgeTone::Danger)
            .icon(IconName::X),
        RsvpStatus::NeedsAction => Badge::new("No reply yet"),
    }
}

fn answer_palette(status: RsvpStatus, colors: &NoonColors) -> SemanticPalette {
    match status {
        RsvpStatus::Accepted | RsvpStatus::NeedsAction => colors.ok,
        RsvpStatus::Tentative => colors.tentative,
        RsvpStatus::Declined => colors.danger,
    }
}

impl RsvpControl {
    pub fn render(self, colors: &NoonColors) -> gpui::Div {
        let choices = CHOICES
            .into_iter()
            .zip(self.ids)
            .map(|((response, label), id)| {
                let is_chosen = self.status == response;
                let palette = answer_palette(response, colors);
                let choice = div()
                    .id(id)
                    .debug_selector(move || id.to_string())
                    .role(Role::RadioButton)
                    .aria_label(SharedString::from(label))
                    .aria_toggled(if is_chosen {
                        Toggled::True
                    } else {
                        Toggled::False
                    })
                    .h(px(CHOICE_HEIGHT))
                    .px(px(14.0))
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(6.0))
                    .rounded(px(Radius::FULL))
                    .border_1()
                    .text_size(px(TypeScale::SM))
                    .font_weight(FontWeight::MEDIUM)
                    .map(|el| {
                        if is_chosen {
                            el.bg(palette.soft)
                                .border_color(palette.base)
                                .text_color(palette.text)
                                .child(Icon::new(IconName::Check).size(14.0).color(palette.text))
                        } else {
                            el.border_color(colors.input).text_color(colors.text_1)
                        }
                    })
                    .child(label);
                if self.is_disabled {
                    return choice.opacity(0.5).cursor(CursorStyle::OperationNotAllowed);
                }
                let on_answer = self.on_answer.clone();
                // An answer shows its color only once the pointer is on it or it was given.
                choice
                    .cursor_pointer()
                    .hover(move |style| style.bg(palette.soft).border_color(palette.base))
                    .on_click(move |_: &ClickEvent, window, cx| on_answer(response, window, cx))
            });
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .children(choices)
    }
}

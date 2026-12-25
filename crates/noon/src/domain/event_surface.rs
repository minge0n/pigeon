use gpui::{ParentElement, Pixels, Styled, div, px};

use crate::tokens::{NoonColors, ProjectHue};

const CORNER_PX: f32 = 5.0;
const SPINE_WIDTH_PX: f32 = 3.0;
/// Keeps the spine clear of the rounded corners.
const SPINE_INSET_PX: f32 = 3.0;
const DECLINED_OPACITY: f32 = 0.6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventLook {
    /// A tinted card for an event with a time of day. It runs from top to bottom.
    Card,
    /// A filled bar for an event that takes whole days. It runs from left to right.
    Bar,
}

/// How sure it is that the event takes place for the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EventAnswer {
    #[default]
    Going,
    /// Drawn hollow with a dashed outline.
    Open,
    Declined,
}

/// The surface of an event in a calendar: fill, outline and an inset spine in the color of its
/// calendar. An event that goes on past an edge is open there: square, without an outline.
#[derive(Debug, Clone, Copy)]
pub struct EventSurface {
    hue: ProjectHue,
    look: EventLook,
    answer: EventAnswer,
    is_selected: bool,
    starts_before: bool,
    ends_after: bool,
}

impl EventSurface {
    /// Where the text starts, clear of the spine.
    pub const TEXT_INSET_PX: f32 = SPINE_INSET_PX + SPINE_WIDTH_PX + 4.0;

    pub fn new(hue: ProjectHue, look: EventLook) -> Self {
        Self {
            hue,
            look,
            answer: EventAnswer::Going,
            is_selected: false,
            starts_before: false,
            ends_after: false,
        }
    }

    pub fn answer(mut self, answer: EventAnswer) -> Self {
        self.answer = answer;
        self
    }

    pub fn selected(mut self, is_selected: bool) -> Self {
        self.is_selected = is_selected;
        self
    }

    pub fn starts_before(mut self, starts_before: bool) -> Self {
        self.starts_before = starts_before;
        self
    }

    pub fn ends_after(mut self, ends_after: bool) -> Self {
        self.ends_after = ends_after;
        self
    }

    fn is_filled_bar(self) -> bool {
        self.look == EventLook::Bar && self.answer == EventAnswer::Going
    }

    pub fn text_color(self, colors: &NoonColors) -> gpui::Hsla {
        match self.answer {
            EventAnswer::Declined => colors.text_2,
            _ if self.is_filled_bar() => colors.calendar.event(self.hue).bar_fg,
            _ => colors.text_1,
        }
    }

    /// For the time and the place, next to a title in [`Self::text_color`].
    pub fn detail_color(self, colors: &NoonColors) -> gpui::Hsla {
        if self.is_filled_bar() {
            colors.calendar.event(self.hue).bar_fg
        } else {
            colors.text_2
        }
    }

    pub fn hover_fill(self, colors: &NoonColors) -> gpui::Hsla {
        let event = colors.calendar.event(self.hue);
        if self.is_filled_bar() {
            event.bar_hover
        } else {
            event.fill_hover
        }
    }

    pub fn paint<E: Styled + ParentElement>(self, element: E, colors: &NoonColors) -> E {
        let event = colors.calendar.event(self.hue);
        let (fill, border) = match (self.answer, self.look) {
            (EventAnswer::Going, EventLook::Card) => (event.fill, event.border),
            (EventAnswer::Going, EventLook::Bar) => (event.bar, event.bar),
            (EventAnswer::Open, _) => (colors.calendar.work, event.spine),
            (EventAnswer::Declined, _) => (colors.calendar.work, event.border),
        };
        let border = if self.is_selected {
            colors.text_1
        } else {
            border
        };
        let mut element = element
            .relative()
            .overflow_hidden()
            .bg(fill)
            .border_1()
            .border_color(border)
            .text_color(self.text_color(colors));
        if self.answer == EventAnswer::Open {
            element = element.border_dashed();
        }
        if self.answer == EventAnswer::Declined {
            element = element.opacity(DECLINED_OPACITY);
        }

        let corner = |is_open: bool| px(if is_open { 0.0 } else { CORNER_PX });
        let (start, end) = (corner(self.starts_before), corner(self.ends_after));
        element = match self.look {
            EventLook::Card => element
                .rounded_t(start)
                .rounded_b(end)
                .border_t(outline(self.starts_before))
                .border_b(outline(self.ends_after)),
            EventLook::Bar => element
                .rounded_l(start)
                .rounded_r(end)
                .border_l(outline(self.starts_before))
                .border_r(outline(self.ends_after)),
        };

        let has_spine = self.look == EventLook::Card || !self.starts_before;
        if !has_spine {
            return element;
        }
        let is_card = self.look == EventLook::Card;
        let inset = |is_open: bool| {
            px(if is_open && is_card {
                0.0
            } else {
                SPINE_INSET_PX
            })
        };
        element.child(
            div()
                .absolute()
                .left(px(SPINE_INSET_PX))
                .top(inset(self.starts_before))
                .bottom(inset(self.ends_after))
                .w(px(SPINE_WIDTH_PX))
                .rounded_full()
                .bg(event.spine),
        )
    }
}

fn outline(is_open: bool) -> Pixels {
    px(if is_open { 0.0 } else { 1.0 })
}

use gpui::{
    AnyElement, App, ClickEvent, CursorStyle, ElementId, InteractiveElement, IntoElement,
    ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::components::badge::{Badge, BadgeTone};
use crate::components::button::IconButton;
use crate::components::dot::Dot;
use crate::components::kbd::Kbd;
use crate::components::spinner::Spinner;
use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, ProjectHue, Radius, TypeScale, tabular_nums};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuickAddVariant {
    #[default]
    Inline,
    Modal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickAddChipKind {
    Date,
    Time,
    Project,
    Priority,
    Fixed,
    Estimate,
}

impl QuickAddChipKind {
    pub const fn icon(self) -> IconName {
        match self {
            Self::Date => IconName::Calendar,
            Self::Time => IconName::Clock,
            Self::Project => IconName::Hash,
            Self::Priority => IconName::Flag,
            Self::Fixed => IconName::Pin,
            Self::Estimate => IconName::Timer,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickAddChipData {
    pub kind: QuickAddChipKind,
    pub label: SharedString,
    pub tone: BadgeTone,
    pub project_hue: Option<ProjectHue>,
}

impl QuickAddChipData {
    pub fn new(kind: QuickAddChipKind, label: impl Into<SharedString>, tone: BadgeTone) -> Self {
        Self {
            kind,
            label: label.into(),
            tone,
            project_hue: None,
        }
    }

    pub fn project_hue(mut self, hue: ProjectHue) -> Self {
        self.project_hue = Some(hue);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickAddOddsTone {
    Ok,
    Warn,
    Danger,
    Muted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickAddOdds {
    pub percent: SharedString,
    pub tone: QuickAddOddsTone,
    pub harmed: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickAddJevKind {
    Project,
    Priority,
    Fixed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuickAddJevOffer {
    pub kind: QuickAddJevKind,
    pub label: SharedString,
    pub confidence: f32,
    pub active: bool,
    pub project_hue: Option<ProjectHue>,
}

#[derive(IntoElement)]
pub struct QuickAdd {
    id: ElementId,
    variant: QuickAddVariant,
    active: bool,
    busy: bool,
    can_submit: bool,
    has_text: bool,
    placeholder: SharedString,
    input: Option<AnyElement>,
    chips: Vec<QuickAddChipData>,
    default_date: Option<SharedString>,
    odds: Option<QuickAddOdds>,
    jev_offers: Vec<QuickAddJevOffer>,
    jev_thinking: bool,
    help_open: bool,
    on_submit: Option<ClickHandler>,
    on_help_toggle: Option<ClickHandler>,
}

pub type QuickAddComposer = QuickAdd;

impl QuickAdd {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            variant: QuickAddVariant::Inline,
            active: false,
            busy: false,
            can_submit: true,
            has_text: false,
            placeholder: "Add a task (e.g. Draft brief tomorrow #work !high)".into(),
            input: None,
            chips: Vec::new(),
            default_date: None,
            odds: None,
            jev_offers: Vec::new(),
            jev_thinking: false,
            help_open: false,
            on_submit: None,
            on_help_toggle: None,
        }
    }

    pub fn variant(mut self, variant: QuickAddVariant) -> Self {
        self.variant = variant;
        self
    }

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    pub fn busy(mut self, busy: bool) -> Self {
        self.busy = busy;
        self
    }

    pub fn can_submit(mut self, can_submit: bool) -> Self {
        self.can_submit = can_submit;
        self
    }

    pub fn has_text(mut self, has_text: bool) -> Self {
        self.has_text = has_text;
        self
    }

    pub fn placeholder(mut self, placeholder: impl Into<SharedString>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    pub fn input(mut self, element: impl IntoElement) -> Self {
        self.input = Some(element.into_any_element());
        self
    }

    pub fn chips(mut self, chips: Vec<QuickAddChipData>) -> Self {
        self.chips = chips;
        self
    }

    pub fn default_date(mut self, date: impl Into<SharedString>) -> Self {
        self.default_date = Some(date.into());
        self
    }

    pub fn odds(mut self, odds: QuickAddOdds) -> Self {
        self.odds = Some(odds);
        self
    }

    pub fn jev_offers(mut self, offers: Vec<QuickAddJevOffer>) -> Self {
        self.jev_offers = offers;
        self
    }

    pub fn jev_thinking(mut self, thinking: bool) -> Self {
        self.jev_thinking = thinking;
        self
    }

    pub fn help_open(mut self, open: bool) -> Self {
        self.help_open = open;
        self
    }

    pub fn on_submit(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_submit = Some(Box::new(handler));
        self
    }

    pub fn on_help_toggle(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_help_toggle = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for QuickAdd {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tokens = cx.noon();
        let colors = tokens.colors;
        let is_modal = self.variant == QuickAddVariant::Modal;
        let field_h = if is_modal { 52.0 } else { 48.0 };
        let field_r = if is_modal { 26.0 } else { 24.0 };
        let border_color = if self.active {
            colors.ring_color
        } else {
            colors.input
        };

        let leading = if self.busy {
            Spinner::new()
                .size(16.0)
                .color(colors.text_2)
                .into_any_element()
        } else {
            Icon::new(IconName::Plus)
                .size(16.0)
                .color(if self.active {
                    colors.text_1
                } else {
                    colors.text_3
                })
                .into_any_element()
        };

        let middle = if let Some(input) = self.input {
            div().flex_1().min_w_0().child(input)
        } else {
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .text_size(px(if is_modal {
                    TypeScale::LG
                } else {
                    TypeScale::BASE
                }))
                .text_color(colors.text_3)
                .child(self.placeholder)
        };

        let submit_id = ElementId::Name(format!("{}-submit", self.id).into());
        let help_id = ElementId::Name(format!("{}-help", self.id).into());

        let mut field = div()
            .id(self.id)
            .flex()
            .items_center()
            .gap(px(10.0))
            .w_full()
            .h(px(field_h))
            .pl(px(if is_modal { 18.0 } else { 16.0 }))
            .pr(px(if is_modal { 10.0 } else { 8.0 }))
            .rounded(px(field_r))
            .border_1()
            .border_color(border_color)
            .bg(colors.bg)
            .child(leading)
            .child(middle);

        if self.active {
            field = field.shadow(tokens.shadows.ring);
        }

        if self.has_text {
            let disabled = self.busy || !self.can_submit;
            let btn_size = if is_modal { 34.0 } else { 32.0 };
            let mut submit = div()
                .id(submit_id)
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .size(px(btn_size))
                .rounded(px(Radius::FULL))
                .bg(if disabled {
                    colors.surface_3
                } else {
                    colors.accent
                })
                .child(Icon::new(IconName::ArrowUp).size(16.0).color(if disabled {
                    colors.text_3
                } else {
                    colors.accent_fg
                }));
            if disabled {
                submit = submit.cursor(CursorStyle::OperationNotAllowed);
            } else {
                let hover_bg = colors.accent_hover;
                submit = submit.cursor_pointer().hover(move |s| s.bg(hover_bg));
                if let Some(handler) = self.on_submit {
                    submit = submit.on_click(move |event, window, cx| handler(event, window, cx));
                }
            }
            field = field.child(submit);
        } else {
            let mut trailing = div().flex().items_center().gap(px(6.0));
            trailing = trailing.child(Kbd::new("↵"));
            if let Some(on_help) = self.on_help_toggle {
                trailing = trailing.child(
                    IconButton::new(help_id, IconName::Help)
                        .size(28.0)
                        .icon_size(14.0)
                        .active(self.help_open)
                        .on_click(move |event, window, cx| on_help(event, window, cx)),
                );
            }
            field = field.child(trailing);
        }

        let mut root = div().flex().flex_col().w_full().min_w_0().child(field);

        if !self.chips.is_empty() || self.default_date.is_some() || self.odds.is_some() {
            let mut chip_row = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .pt(px(10.0));

            for chip in self.chips {
                if let Some(hue) = chip.project_hue {
                    chip_row = chip_row.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .h(px(24.0))
                            .px(px(8.0))
                            .rounded(px(Radius::XS))
                            .border_1()
                            .border_color(colors.border)
                            .text_size(px(TypeScale::XS))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.text_1)
                            .child(Dot::project(hue).size(6.0))
                            .child(chip.label),
                    );
                } else {
                    chip_row = chip_row.child(
                        Badge::new(chip.label)
                            .tone(chip.tone)
                            .icon(chip.kind.icon()),
                    );
                }
            }

            if let Some(default_date) = self.default_date {
                chip_row = chip_row.child(
                    Badge::new(format!("{default_date} · Default"))
                        .tone(BadgeTone::Outline)
                        .icon(IconName::Calendar),
                );
            }

            if let Some(odds) = self.odds {
                let (bg, fg) = match odds.tone {
                    QuickAddOddsTone::Ok => (colors.ok.soft, colors.ok.text),
                    QuickAddOddsTone::Warn => (colors.warn.soft, colors.warn.text),
                    QuickAddOddsTone::Danger => (colors.danger.soft, colors.danger.text),
                    QuickAddOddsTone::Muted => (colors.surface_2, colors.text_3),
                };
                let mut badge = div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .h(px(24.0))
                    .px(px(8.0))
                    .rounded(px(Radius::FULL))
                    .bg(bg)
                    .text_color(fg)
                    .text_size(px(TypeScale::XS))
                    .font_weight(FontWeight::MEDIUM)
                    .child(Icon::new(IconName::Target).size(12.0).color(fg))
                    .child(format!("On time {}", odds.percent));
                if odds.harmed > 0 {
                    badge = badge.child(
                        div()
                            .text_color(colors.text_3)
                            .child(format!("· {} at risk", odds.harmed)),
                    );
                }
                badge.style().text.font_features = Some(tabular_nums());
                chip_row = chip_row.child(badge);
            }

            root = root.child(chip_row);
        }

        if !self.jev_offers.is_empty() || self.jev_thinking {
            let mut jev_row = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .pt(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .h(px(24.0))
                        .text_size(px(TypeScale::XS))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.text_2)
                        .child(if self.jev_thinking {
                            Spinner::new()
                                .size(12.0)
                                .color(colors.text_2)
                                .into_any_element()
                        } else {
                            Icon::new(IconName::Scale)
                                .size(13.0)
                                .color(colors.text_2)
                                .into_any_element()
                        })
                        .child("Jev"),
                );

            let has_inactive = self.jev_offers.iter().any(|o| !o.active);
            for offer in self.jev_offers {
                let mut chip = div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .h(px(24.0))
                    .px(px(8.0))
                    .rounded(px(Radius::XS))
                    .text_size(px(TypeScale::XS))
                    .font_weight(FontWeight::MEDIUM)
                    .border_1();

                if offer.active {
                    chip = chip
                        .border_color(colors.input_bg)
                        .bg(colors.surface_3)
                        .text_color(colors.text_1);
                } else {
                    chip = chip
                        .border_color(colors.border_strong)
                        .bg(colors.input_bg)
                        .text_color(colors.text_2);
                }

                if let Some(hue) = offer.project_hue {
                    chip = chip.child(Dot::project(hue).size(6.0));
                } else {
                    let icon = match offer.kind {
                        QuickAddJevKind::Fixed => IconName::Pin,
                        QuickAddJevKind::Priority => IconName::Flag,
                        QuickAddJevKind::Project => IconName::Hash,
                    };
                    chip = chip.child(Icon::new(icon).size(12.0).color(colors.text_2));
                }

                chip = chip.child(offer.label).child(
                    Icon::new(if offer.active {
                        IconName::Check
                    } else {
                        IconName::Plus
                    })
                    .size(12.0)
                    .color(colors.text_2),
                );
                jev_row = jev_row.child(chip);
            }

            if has_inactive {
                jev_row = jev_row.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .child(Kbd::new("Tab"))
                        .child("Apply all"),
                );
            }

            root = root.child(jev_row);
        }

        if self.help_open {
            root = root.child(QuickAddSyntaxHelp::new());
        }

        root
    }
}

#[derive(IntoElement)]
pub struct QuickAddSyntaxHelp;

impl QuickAddSyntaxHelp {
    pub fn new() -> Self {
        Self
    }
}

impl Default for QuickAddSyntaxHelp {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for QuickAddSyntaxHelp {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let rows = [
            (IconName::Calendar, "Date", "today, tomorrow, fri, 12/25"),
            (IconName::Clock, "Time", "15:30, 3pm, 10:00-11:00"),
            (IconName::Hash, "Project", "#work"),
            (IconName::Flag, "Priority", "!high, !medium, !low"),
            (IconName::Timer, "Estimate", "~30m, ~1h30m"),
            (IconName::Pin, "Fixed", "@fixed"),
        ];

        let mut list = div().flex().flex_col().gap(px(6.0));
        for (icon, label, examples) in rows {
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .text_size(px(TypeScale::XS))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .w(px(88.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.text_2)
                            .child(Icon::new(icon).size(13.0).color(colors.text_3))
                            .child(label),
                    )
                    .child(div().text_color(colors.text_1).child(examples)),
            );
        }

        div()
            .mt(px(10.0))
            .py(px(14.0))
            .px(px(16.0))
            .rounded(px(Radius::LG))
            .bg(colors.tint)
            .border_1()
            .border_color(colors.border)
            .child(list)
    }
}

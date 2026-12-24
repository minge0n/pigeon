use gpui::{
    App, IntoElement, ParentElement, RenderOnce, SharedString, Styled, Window, div, px, relative,
};

use crate::components::dot::Dot;
use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, Radius, TypeScale, tabular_nums};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SignalTone {
    #[default]
    Neutral,
    Info,
    Ok,
    Warn,
    Danger,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignalItem {
    pub label: SharedString,
    pub value: SharedString,
    pub tone: SignalTone,
    pub meta: Option<SharedString>,
}

impl SignalItem {
    pub fn new(label: impl Into<SharedString>, value: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            tone: SignalTone::Neutral,
            meta: None,
        }
    }

    pub fn tone(mut self, tone: SignalTone) -> Self {
        self.tone = tone;
        self
    }

    pub fn meta(mut self, meta: impl Into<SharedString>) -> Self {
        self.meta = Some(meta.into());
        self
    }
}

#[derive(IntoElement)]
pub struct Signals {
    items: Vec<SignalItem>,
}

impl Signals {
    pub fn new(items: Vec<SignalItem>) -> Self {
        Self { items }
    }

    pub fn item(mut self, item: SignalItem) -> Self {
        self.items.push(item);
        self
    }
}

impl RenderOnce for Signals {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let mut strip = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(14.0))
            .py(px(8.0))
            .px(px(12.0))
            .rounded(px(Radius::MD))
            .border_1()
            .border_color(colors.border)
            .bg(colors.surface);

        for (idx, item) in self.items.into_iter().enumerate() {
            if idx > 0 {
                strip = strip.child(div().w(px(1.0)).h(px(14.0)).bg(colors.border));
            }
            let dot = match item.tone {
                SignalTone::Neutral => Dot::muted().size(6.0),
                SignalTone::Info => Dot::info().size(6.0),
                SignalTone::Ok => Dot::ok().size(6.0),
                SignalTone::Warn => Dot::warn().size(6.0),
                SignalTone::Danger => Dot::danger().size(6.0),
            };
            let mut val_el = div()
                .text_size(px(TypeScale::SM))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors.text_1)
                .whitespace_nowrap()
                .child(item.value);
            val_el.style().text.font_features = Some(tabular_nums());

            let mut entry = div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(dot)
                .child(
                    div()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .whitespace_nowrap()
                        .child(item.label),
                )
                .child(val_el);

            if let Some(meta) = item.meta {
                entry = entry.child(
                    div()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .whitespace_nowrap()
                        .child(meta),
                );
            }

            strip = strip.child(entry);
        }

        strip
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OddsTone {
    Ok,
    Warn,
    Danger,
    Muted,
}

pub fn odds_tone(probability: Option<f32>) -> OddsTone {
    match probability {
        None => OddsTone::Muted,
        Some(p) if p >= 0.8 => OddsTone::Ok,
        Some(p) if p >= 0.5 => OddsTone::Warn,
        Some(_) => OddsTone::Danger,
    }
}

#[derive(IntoElement)]
pub struct OddsBadge {
    on_time: Option<f32>,
    compact: bool,
}

impl OddsBadge {
    pub fn new(on_time: Option<f32>) -> Self {
        Self {
            on_time,
            compact: false,
        }
    }

    pub fn compact(mut self, compact: bool) -> Self {
        self.compact = compact;
        self
    }
}

impl RenderOnce for OddsBadge {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(p) = self.on_time else {
            return div();
        };
        let colors = cx.noon().colors;
        let pct = (p.clamp(0.0, 1.0) * 100.0).round() as i32;
        let label = if self.compact {
            format!("{pct}%")
        } else {
            format!("On time {pct}%")
        };
        let (bg, fg) = match odds_tone(Some(p)) {
            OddsTone::Ok => (colors.ok.soft, colors.ok.text),
            OddsTone::Warn => (colors.warn.soft, colors.warn.text),
            OddsTone::Danger => (colors.danger.soft, colors.danger.text),
            OddsTone::Muted => (colors.surface_2, colors.text_3),
        };
        let mut el = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .h(px(22.0))
            .px(px(8.0))
            .rounded(px(Radius::FULL))
            .bg(bg)
            .text_color(fg)
            .text_size(px(TypeScale::XS))
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap()
            .child(label);
        el.style().text.font_features = Some(tabular_nums());
        el
    }
}

#[derive(IntoElement)]
pub struct PriorityPill {
    priority: u8,
    strong: bool,
    label: Option<SharedString>,
}

impl PriorityPill {
    pub fn new(priority: u8) -> Self {
        Self {
            priority: priority.min(3),
            strong: false,
            label: None,
        }
    }

    pub fn strong(mut self, strong: bool) -> Self {
        self.strong = strong;
        self
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }
}

impl RenderOnce for PriorityPill {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let flag_color = match self.priority {
            3 => colors.danger.base,
            2 => colors.warn.base,
            1 => colors.info.base,
            _ => colors.text_3,
        };
        let text = self.label.unwrap_or_else(|| match self.priority {
            3 => "High".into(),
            2 => "Medium".into(),
            1 => "Low".into(),
            _ => "None".into(),
        });

        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(4.0))
            .h(px(20.0))
            .text_size(px(TypeScale::XS))
            .font_weight(if self.strong {
                FontWeight::MEDIUM
            } else {
                FontWeight::REGULAR
            })
            .text_color(if self.strong {
                colors.text_1
            } else {
                colors.text_3
            })
            .whitespace_nowrap()
            .child(Icon::new(IconName::Flag).size(12.0).color(flag_color))
            .child(text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JevMarkSize {
    Sm,
    #[default]
    Md,
}

#[derive(IntoElement)]
pub struct JevMark {
    size: JevMarkSize,
}

impl JevMark {
    pub fn new() -> Self {
        Self {
            size: JevMarkSize::Md,
        }
    }

    pub fn size(mut self, size: JevMarkSize) -> Self {
        self.size = size;
        self
    }
}

impl Default for JevMark {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for JevMark {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let icon_px = match self.size {
            JevMarkSize::Sm => 13.0,
            JevMarkSize::Md => 16.0,
        };
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .child(
                Icon::new(IconName::Scale)
                    .size(icon_px)
                    .color(cx.noon().colors.text_2),
            )
    }
}

#[derive(IntoElement)]
pub struct Confidence {
    value: f32,
    sure: Option<bool>,
}

impl Confidence {
    pub fn new(value: f32) -> Self {
        Self {
            value: value.clamp(0.0, 1.0),
            sure: None,
        }
    }

    pub fn sure(mut self, sure: bool) -> Self {
        self.sure = Some(sure);
        self
    }
}

impl RenderOnce for Confidence {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let pct = (self.value * 100.0).round() as i32;
        let is_sure = self.sure.unwrap_or(self.value >= 0.8);
        let bar_color = if is_sure {
            colors.text_1
        } else {
            colors.text_3
        };

        let mut el = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_end()
            .gap(px(6.0))
            .min_w(px(64.0))
            .text_size(px(TypeScale::XS))
            .text_color(if is_sure {
                colors.text_2
            } else {
                colors.text_3
            })
            .child(
                div()
                    .w(px(28.0))
                    .h(px(4.0))
                    .rounded(px(Radius::FULL))
                    .bg(colors.surface_3)
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .w(relative(self.value))
                            .rounded(px(Radius::FULL))
                            .bg(bar_color),
                    ),
            )
            .child(format!("{pct}%"));
        el.style().text.font_features = Some(tabular_nums());
        el
    }
}

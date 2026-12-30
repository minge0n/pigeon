use gpui::{
    AnyView, App, AppContext, Context, Global, InteractiveElement, IntoElement, ParentElement,
    Pixels, Point, Render, RenderOnce, SharedString, Styled, Window, anchored, deferred, div, px,
};

use crate::components::kbd::Kbd;
use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, Radius, TypeScale, tabular_nums};

#[derive(Debug, Clone)]
pub struct TooltipPayload {
    pub label: SharedString,
    pub meta: Option<SharedString>,
    pub kbd: Option<SharedString>,
    pub position: Point<Pixels>,
}

#[derive(Debug, Default)]
pub struct TooltipState {
    pub active: Option<TooltipPayload>,
}

impl Global for TooltipState {}

impl TooltipState {
    pub fn show(payload: TooltipPayload, cx: &mut App) {
        cx.set_global(Self {
            active: Some(payload),
        });
    }

    pub fn hide(cx: &mut App) {
        cx.set_global(Self { active: None });
    }
}

#[derive(IntoElement)]
pub struct Tooltip {
    label: SharedString,
    meta: Option<SharedString>,
    kbd: Option<SharedString>,
}

impl Tooltip {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            meta: None,
            kbd: None,
        }
    }

    pub fn meta(mut self, meta: impl Into<SharedString>) -> Self {
        self.meta = Some(meta.into());
        self
    }

    pub fn kbd(mut self, kbd: impl Into<SharedString>) -> Self {
        self.kbd = Some(kbd.into());
        self
    }
}

impl RenderOnce for Tooltip {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tokens = cx.noon();
        let colors = tokens.colors;
        let selector = format!(
            "tooltip-{}-{}",
            self.label,
            self.kbd.as_deref().unwrap_or("none")
        );

        let mut pill = div()
            .debug_selector(move || selector)
            .flex()
            .items_center()
            .gap(px(8.0))
            .max_w(px(280.0))
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(Radius::MD))
            .bg(colors.accent)
            .text_color(colors.accent_fg)
            .font(cx.noon_fonts().ui)
            .text_size(px(TypeScale::XS))
            .font_weight(FontWeight::MEDIUM)
            .shadow(tokens.shadows.popover)
            .child(div().min_w_0().child(self.label));

        if let Some(meta) = self.meta {
            let mut meta_el = div().opacity(0.6).child(meta);
            meta_el.style().text.font_features = Some(tabular_nums());
            pill = pill.child(meta_el);
        }

        if let Some(kbd) = self.kbd {
            pill = pill.child(Kbd::new(kbd).inverted(true));
        }

        pill
    }
}

pub(crate) struct TooltipView {
    label: SharedString,
    kbd: Option<SharedString>,
}

impl Render for TooltipView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let tooltip = Tooltip::new(self.label.clone());
        match self.kbd.clone() {
            Some(kbd) => tooltip.kbd(kbd),
            None => tooltip,
        }
    }
}

/// Builds a hover tooltip view for GPUI's `.tooltip(...)` element hook.
pub fn tooltip_view(
    label: impl Into<SharedString>,
    kbd: Option<SharedString>,
    cx: &mut App,
) -> AnyView {
    let label = label.into();
    cx.new(move |_| TooltipView { label, kbd }).into()
}

#[derive(IntoElement)]
pub struct NoonTooltipOverlay;

impl NoonTooltipOverlay {
    pub fn new() -> Self {
        Self
    }
}

impl Default for NoonTooltipOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for NoonTooltipOverlay {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(payload) = cx
            .try_global::<TooltipState>()
            .and_then(|state| state.active.clone())
        else {
            return div().into_any_element();
        };

        let mut tip = Tooltip::new(payload.label);
        if let Some(meta) = payload.meta {
            tip = tip.meta(meta);
        }
        if let Some(kbd) = payload.kbd {
            tip = tip.kbd(kbd);
        }

        deferred(
            anchored()
                .position(payload.position)
                .snap_to_window_with_margin(px(8.0))
                .child(tip),
        )
        .with_priority(100)
        .into_any_element()
    }
}

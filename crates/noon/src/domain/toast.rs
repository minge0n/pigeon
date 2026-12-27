use gpui::{
    App, ClickEvent, ElementId, InteractiveElement, IntoElement, ParentElement, Pixels, RenderOnce,
    SharedString, Styled, Window, deferred, div, px, relative,
};

use crate::components::button::{Button, ButtonSize, IconButton};
use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, Radius, TypeScale};
use crate::utils::motion::{MotionDuration, MotionExt, TOAST_RISE_PX};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// The room between toasts and the edges of their window.
const TOAST_INSET_PX: f32 = 16.0;
pub const MAX_VISIBLE_TOASTS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToastTone {
    #[default]
    Default,
    Success,
    Error,
}

pub struct ToastAction {
    pub id: ElementId,
    pub label: SharedString,
    pub on_click: Option<ClickHandler>,
}

impl ToastAction {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            on_click: None,
        }
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

#[derive(IntoElement)]
pub struct Toast {
    message: SharedString,
    tone: ToastTone,
    action: Option<ToastAction>,
    secondary: Option<ToastAction>,
    progress: Option<f32>,
    dismiss_id: Option<ElementId>,
    on_dismiss: Option<ClickHandler>,
    entrance_key: Option<ElementId>,
}

impl Toast {
    pub fn new(message: impl Into<SharedString>) -> Self {
        Self {
            message: message.into(),
            tone: ToastTone::Default,
            action: None,
            secondary: None,
            progress: None,
            dismiss_id: None,
            on_dismiss: None,
            entrance_key: None,
        }
    }

    /// Plays the slide-up entrance once per distinct key.
    pub fn entrance_key(mut self, key: impl Into<ElementId>) -> Self {
        self.entrance_key = Some(key.into());
        self
    }

    pub fn tone(mut self, tone: ToastTone) -> Self {
        self.tone = tone;
        self
    }

    pub fn action(mut self, action: ToastAction) -> Self {
        self.action = Some(action);
        self
    }

    pub fn secondary(mut self, action: ToastAction) -> Self {
        self.secondary = Some(action);
        self
    }

    pub fn progress(mut self, remaining_ratio: f32) -> Self {
        self.progress = Some(remaining_ratio.clamp(0.0, 1.0));
        self
    }

    pub fn dismissible(mut self, id: impl Into<ElementId>) -> Self {
        self.dismiss_id = Some(id.into());
        self
    }

    pub fn on_dismiss(
        mut self,
        id: impl Into<ElementId>,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.dismiss_id = Some(id.into());
        self.on_dismiss = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for Toast {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tokens = cx.noon();
        let colors = tokens.colors;

        let mut row = div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .w_full()
            .min_h(px(52.0))
            .pl(px(16.0))
            .pr(px(8.0))
            .py(px(8.0));

        match self.tone {
            ToastTone::Success => {
                row = row.child(
                    Icon::new(IconName::CheckCircle)
                        .size(16.0)
                        .color(colors.ok.base),
                );
            }
            ToastTone::Error => {
                row = row.child(
                    Icon::new(IconName::AlertCircle)
                        .size(16.0)
                        .color(colors.danger.base),
                );
            }
            ToastTone::Default => {}
        }

        row = row.child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(TypeScale::SM))
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.text_1)
                .child(self.message),
        );

        if let Some(secondary) = self.secondary {
            let mut btn = Button::ghost(secondary.id, secondary.label).size(ButtonSize::Xs);
            if let Some(handler) = secondary.on_click {
                btn = btn.on_click(move |event, window, cx| handler(event, window, cx));
            }
            row = row.child(btn);
        }

        if let Some(action) = self.action {
            let mut btn = Button::ghost(action.id, action.label).size(ButtonSize::Xs);
            if let Some(handler) = action.on_click {
                btn = btn.on_click(move |event, window, cx| handler(event, window, cx));
            }
            row = row.child(btn);
        }

        if let Some(dismiss_id) = self.dismiss_id {
            let mut close = IconButton::new(dismiss_id, IconName::X)
                .size(24.0)
                .icon_size(14.0)
                .tooltip("Dismiss");
            if let Some(handler) = self.on_dismiss {
                close = close.on_click(move |event, window, cx| handler(event, window, cx));
            }
            row = row.child(close);
        }

        let mut card = div()
            .flex()
            .flex_col()
            .w_full()
            .rounded(px(Radius::LG))
            .bg(colors.surface)
            .text_color(colors.text_1)
            .shadow(tokens.shadows.popover)
            .overflow_hidden()
            .child(row);

        if let Some(ratio) = self.progress {
            let bar_color = match self.tone {
                ToastTone::Default => colors.text_3,
                ToastTone::Success => colors.ok.base,
                ToastTone::Error => colors.danger.base,
            };
            card = card.child(
                div()
                    .w_full()
                    .h(px(2.0))
                    .bg(colors.surface_2)
                    .child(div().h_full().w(relative(ratio)).bg(bar_color)),
            );
        }

        match self.entrance_key {
            Some(key) => card
                .rise_in(key, TOAST_RISE_PX, MotionDuration::TOAST)
                .into_any_element(),
            None => card.into_any_element(),
        }
    }
}

/// Toasts in the bottom right corner of a window, the newest at the bottom.
#[derive(IntoElement)]
pub struct ToastStack {
    toasts: Vec<Toast>,
    dock_active: bool,
    bottom_offset: Option<Pixels>,
    width_px: f32,
}

impl ToastStack {
    pub fn new(toasts: Vec<Toast>) -> Self {
        Self {
            toasts,
            dock_active: false,
            bottom_offset: None,
            width_px: 400.0,
        }
    }

    pub fn dock_active(mut self, active: bool) -> Self {
        self.dock_active = active;
        self
    }

    pub fn bottom_offset(mut self, offset: Pixels) -> Self {
        self.bottom_offset = Some(offset);
        self
    }

    pub fn width(mut self, width_px: f32) -> Self {
        self.width_px = width_px.max(240.0);
        self
    }

    pub fn visible_count(&self) -> usize {
        self.toasts.len().min(MAX_VISIBLE_TOASTS)
    }

    pub fn into_deferred(self) -> impl IntoElement {
        deferred(self).with_priority(80)
    }
}

impl RenderOnce for ToastStack {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let bottom = self.bottom_offset.unwrap_or(px(if self.dock_active {
            84.0
        } else {
            TOAST_INSET_PX
        }));
        let keep_from = self.toasts.len().saturating_sub(MAX_VISIBLE_TOASTS);
        let visible = self.toasts.into_iter().skip(keep_from);

        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom(bottom)
            .flex()
            .justify_end()
            .px(px(TOAST_INSET_PX))
            .child(
                div()
                    .debug_selector(|| "toast-stack".to_string())
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap(px(8.0))
                    .w(px(self.width_px))
                    .max_w_full()
                    .children(visible),
            )
    }
}

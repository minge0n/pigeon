use gpui::{
    AnimationExt, AnyElement, App, ClickEvent, ElementId, InteractiveElement, IntoElement,
    MouseDownEvent, ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled,
    Window, deferred, div, px,
};

use crate::components::button::{Button, ButtonSize, IconButton};
use crate::icons::IconName;
use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, Radius, TypeScale};
use crate::utils::motion::{CubicBezier, MotionDuration, MotionExt, OVERLAY_RISE_PX, lerp};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;
type PressHandler = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App) + 'static>;

#[derive(IntoElement)]
pub struct ModalOverlay {
    id: ElementId,
    is_centered: bool,
    is_leaving: bool,
    on_dismiss: Option<ClickHandler>,
    capture_press: Option<PressHandler>,
    child: Option<AnyElement>,
}

impl ModalOverlay {
    /// How far below the top of the window the modal starts.
    pub const TOP_INSET_PX: f32 = 88.0;
    pub const EDGE_INSET_PX: f32 = 16.0;

    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            is_centered: false,
            is_leaving: false,
            on_dismiss: None,
            capture_press: None,
            child: None,
        }
    }

    /// Puts the modal in the middle of the window, for one that fills most of its height.
    pub fn centered(mut self, is_centered: bool) -> Self {
        self.is_centered = is_centered;
        self
    }

    /// Plays the way out over [`MotionDuration::OVERLAY`]. The caller removes the modal after
    /// that. What is behind it can be used again at once.
    pub fn leaving(mut self, is_leaving: bool) -> Self {
        self.is_leaving = is_leaving;
        self
    }

    pub fn on_dismiss(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_dismiss = Some(Box::new(handler));
        self
    }

    /// Sees every press on the modal and around it first, and can keep it from both.
    pub fn capture_press(
        mut self,
        handler: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.capture_press = Some(Box::new(handler));
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.child = Some(child.into_any_element());
        self
    }

    pub fn into_deferred(self) -> impl IntoElement {
        deferred(self).with_priority(50)
    }
}

impl RenderOnce for ModalOverlay {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let scrim = cx.noon().colors.overlay;
        let mut el = div()
            .id(self.id)
            .absolute()
            .inset_0()
            .flex()
            .justify_center()
            .px(px(16.0));
        el = if self.is_centered {
            el.items_center().py(px(Self::EDGE_INSET_PX))
        } else {
            el.items_start()
                .pt(px(Self::TOP_INSET_PX))
                .pb(px(Self::EDGE_INSET_PX))
        };

        if self.is_leaving {
            let cover = div().absolute().inset_0().occlude();
            if let Some(child) = self.child {
                el = el.child(
                    div()
                        .relative()
                        .w_full()
                        .flex()
                        .justify_center()
                        .child(child)
                        .child(cover)
                        .with_animation(
                            "modal-surface-out",
                            CubicBezier::EASE_OUT.animation(MotionDuration::OVERLAY),
                            |el, t| el.top(px(lerp(0.0, OVERLAY_RISE_PX, t))).opacity(1.0 - t),
                        ),
                );
            }
            return el.with_animation(
                "modal-scrim-out",
                CubicBezier::EASE_OUT.animation(MotionDuration::OVERLAY),
                move |el, t| el.bg(scrim.opacity(1.0 - t)),
            );
        }

        el = el.occlude();
        if let Some(handler) = self.capture_press {
            el = el.capture_any_mouse_down(handler);
        }
        if let Some(handler) = self.on_dismiss {
            el = el.on_click(move |event, window, cx| handler(event, window, cx));
        }

        if let Some(child) = self.child {
            el = el.child(div().w_full().flex().justify_center().child(child).rise_in(
                "modal-surface",
                OVERLAY_RISE_PX,
                MotionDuration::OVERLAY,
            ));
        }

        el.with_animation(
            "modal-scrim",
            CubicBezier::EASE_OUT.animation(MotionDuration::OVERLAY),
            move |el, t| el.bg(scrim.opacity(t)),
        )
    }
}

#[derive(IntoElement)]
pub struct ModalSurface {
    max_width_px: f32,
    max_height_px: Option<f32>,
    children: Vec<AnyElement>,
}

impl ModalSurface {
    pub fn new() -> Self {
        Self {
            max_width_px: 560.0,
            max_height_px: None,
            children: Vec::new(),
        }
    }

    pub fn max_width(mut self, max_width_px: f32) -> Self {
        self.max_width_px = max_width_px;
        self
    }

    /// Limits the height, for content that has a part that shrinks and scrolls.
    pub fn max_height(mut self, max_height_px: f32) -> Self {
        self.max_height_px = Some(max_height_px);
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }
}

impl Default for ModalSurface {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for ModalSurface {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tokens = cx.noon();
        let mut surface = div();
        if let Some(max_height) = self.max_height_px {
            surface = surface.max_h(px(max_height));
        }
        surface
            .flex()
            .flex_col()
            .w_full()
            .max_w(px(self.max_width_px))
            .rounded(px(Radius::XL))
            .bg(tokens.colors.surface)
            .text_color(tokens.colors.text_1)
            .shadow(tokens.shadows.modal)
            .overflow_hidden()
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .children(self.children)
    }
}

#[derive(IntoElement)]
pub struct Modal {
    title: SharedString,
    description: Option<SharedString>,
    body: Vec<AnyElement>,
    footer: Vec<AnyElement>,
    on_close: Option<ClickHandler>,
}

impl Modal {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            description: None,
            body: Vec::new(),
            footer: Vec::new(),
            on_close: None,
        }
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn body(mut self, child: impl IntoElement) -> Self {
        self.body.push(child.into_any_element());
        self
    }

    pub fn footer(mut self, child: impl IntoElement) -> Self {
        self.footer.push(child.into_any_element());
        self
    }

    pub fn on_close(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_close = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for Modal {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let mut header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .pt(px(20.0))
            .pl(px(24.0))
            .pr(px(20.0))
            .child(
                div()
                    .text_size(px(TypeScale::XL))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(colors.text_1)
                    .child(self.title),
            );

        if let Some(on_close) = self.on_close {
            header = header.child(
                IconButton::new("modal-close", IconName::X)
                    .tooltip("Close")
                    .on_click(move |event, window, cx| on_close(event, window, cx)),
            );
        }

        let mut root = div().flex().flex_col().min_w_0().child(header);

        if let Some(desc) = self.description {
            root = root.child(
                div()
                    .pt(px(6.0))
                    .px(px(24.0))
                    .text_size(px(TypeScale::BASE))
                    .text_color(colors.text_2)
                    .child(desc),
            );
        }

        if !self.body.is_empty() {
            root = root.child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .pt(px(16.0))
                    .px(px(24.0))
                    .pb(px(if self.footer.is_empty() { 24.0 } else { 20.0 }))
                    .children(self.body),
            );
        }

        if !self.footer.is_empty() {
            root = root.child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .px(px(24.0))
                    .pb(px(24.0))
                    .children(self.footer),
            );
        }

        root
    }
}

#[derive(IntoElement)]
pub struct ConfirmModal {
    title: SharedString,
    message: SharedString,
    confirm_label: SharedString,
    cancel_label: SharedString,
    destructive: bool,
    on_confirm: Option<ClickHandler>,
    on_cancel: Option<ClickHandler>,
}

impl ConfirmModal {
    /// `confirm_label` names what happens, like "Delete Forever".
    pub fn new(
        title: impl Into<SharedString>,
        message: impl Into<SharedString>,
        confirm_label: impl Into<SharedString>,
    ) -> Self {
        Self {
            title: title.into(),
            message: message.into(),
            confirm_label: confirm_label.into(),
            cancel_label: "Cancel".into(),
            destructive: false,
            on_confirm: None,
            on_cancel: None,
        }
    }

    pub fn cancel_label(mut self, label: impl Into<SharedString>) -> Self {
        self.cancel_label = label.into();
        self
    }

    pub fn destructive(mut self, destructive: bool) -> Self {
        self.destructive = destructive;
        self
    }

    pub fn on_confirm(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_confirm = Some(Box::new(handler));
        self
    }

    pub fn on_cancel(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_cancel = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for ConfirmModal {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut cancel_btn =
            Button::outline("confirm-cancel", self.cancel_label).size(ButtonSize::Md);
        if let Some(on_cancel) = self.on_cancel {
            cancel_btn = cancel_btn.on_click(move |event, window, cx| on_cancel(event, window, cx));
        }

        let mut confirm_btn = if self.destructive {
            Button::danger("confirm-ok", self.confirm_label)
        } else {
            Button::primary("confirm-ok", self.confirm_label)
        }
        .size(ButtonSize::Md);

        if let Some(on_confirm) = self.on_confirm {
            confirm_btn =
                confirm_btn.on_click(move |event, window, cx| on_confirm(event, window, cx));
        }

        ModalSurface::new().max_width(440.0).child(
            Modal::new(self.title)
                .body(
                    div()
                        .text_size(px(TypeScale::BASE))
                        .text_color(cx.noon().colors.text_2)
                        .child(self.message),
                )
                .footer(cancel_btn)
                .footer(
                    div()
                        .debug_selector(|| "confirm-ok".to_string())
                        .child(confirm_btn),
                ),
        )
    }
}

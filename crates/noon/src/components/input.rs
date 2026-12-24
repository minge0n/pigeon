use gpui::{
    AnyElement, App, CursorStyle, IntoElement, ParentElement, RenderOnce, Styled, Window, div, px,
};

use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{ControlHeight, Radius, TypeScale};

#[derive(IntoElement)]
pub struct InputBox {
    height_px: f32,
    leading_icon: Option<IconName>,
    trailing: Option<AnyElement>,
    focused: bool,
    invalid: bool,
    disabled: bool,
    child: Option<AnyElement>,
}

impl InputBox {
    pub fn new() -> Self {
        Self {
            height_px: ControlHeight::MD,
            leading_icon: None,
            trailing: None,
            focused: false,
            invalid: false,
            disabled: false,
            child: None,
        }
    }

    pub fn height(mut self, height_px: f32) -> Self {
        self.height_px = height_px;
        self
    }

    pub fn sm(self) -> Self {
        self.height(ControlHeight::SM)
    }

    pub fn leading_icon(mut self, icon: IconName) -> Self {
        self.leading_icon = Some(icon);
        self
    }

    pub fn trailing(mut self, element: impl IntoElement) -> Self {
        self.trailing = Some(element.into_any_element());
        self
    }

    pub fn focused(mut self, focused: bool) -> Self {
        self.focused = focused;
        self
    }

    pub fn invalid(mut self, invalid: bool) -> Self {
        self.invalid = invalid;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.child = Some(child.into_any_element());
        self
    }
}

impl Default for InputBox {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for InputBox {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tokens = cx.noon();
        let colors = tokens.colors;
        let border = if self.invalid {
            colors.danger.base
        } else if self.focused {
            colors.ring_color
        } else {
            colors.input
        };

        let mut el = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .w_full()
            .min_w_0()
            .h(px(self.height_px))
            .px(px(12.0))
            .rounded(px(Radius::MD))
            .border_1()
            .border_color(border)
            .bg(colors.input_bg)
            .text_size(px(TypeScale::BASE))
            .text_color(colors.text_1);

        if self.focused && !self.disabled {
            el = el.shadow(tokens.shadows.ring);
        }

        if self.disabled {
            el = el.opacity(0.5).cursor(CursorStyle::OperationNotAllowed);
        }

        if let Some(icon) = self.leading_icon {
            el = el.child(Icon::new(icon).size(15.0).color(colors.text_3));
        }

        if let Some(child) = self.child {
            el = el.child(div().flex_1().min_w_0().child(child));
        }

        if let Some(trailing) = self.trailing {
            el = el.child(div().flex_shrink_0().child(trailing));
        }

        el
    }
}

#[derive(IntoElement)]
pub struct SearchField {
    inner: InputBox,
}

impl SearchField {
    pub fn new() -> Self {
        Self {
            inner: InputBox::new().leading_icon(IconName::Search),
        }
    }

    pub fn sm(mut self) -> Self {
        self.inner = self.inner.sm();
        self
    }

    pub fn focused(mut self, focused: bool) -> Self {
        self.inner = self.inner.focused(focused);
        self
    }

    pub fn trailing(mut self, element: impl IntoElement) -> Self {
        self.inner = self.inner.trailing(element);
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.inner = self.inner.child(child);
        self
    }
}

impl Default for SearchField {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for SearchField {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        self.inner
    }
}

#[derive(IntoElement)]
pub struct TextareaChrome {
    min_height_px: f32,
    focused: bool,
    invalid: bool,
    disabled: bool,
    child: Option<AnyElement>,
}

impl TextareaChrome {
    pub fn new() -> Self {
        Self {
            min_height_px: 96.0,
            focused: false,
            invalid: false,
            disabled: false,
            child: None,
        }
    }

    pub fn min_height(mut self, min_height_px: f32) -> Self {
        self.min_height_px = min_height_px;
        self
    }

    pub fn focused(mut self, focused: bool) -> Self {
        self.focused = focused;
        self
    }

    pub fn invalid(mut self, invalid: bool) -> Self {
        self.invalid = invalid;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.child = Some(child.into_any_element());
        self
    }
}

impl Default for TextareaChrome {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for TextareaChrome {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tokens = cx.noon();
        let colors = tokens.colors;
        let border = if self.invalid {
            colors.danger.base
        } else if self.focused {
            colors.ring_color
        } else {
            colors.input
        };

        let mut el = div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .min_h(px(self.min_height_px))
            .p(px(12.0))
            .rounded(px(Radius::MD))
            .border_1()
            .border_color(border)
            .bg(colors.input_bg)
            .text_size(px(TypeScale::BASE))
            .text_color(colors.text_1);

        if self.focused && !self.disabled {
            el = el.shadow(tokens.shadows.ring);
        }
        if self.disabled {
            el = el.opacity(0.5).cursor(CursorStyle::OperationNotAllowed);
        }
        if let Some(child) = self.child {
            el = el.child(child);
        }
        el
    }
}

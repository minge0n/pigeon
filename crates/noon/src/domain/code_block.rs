use gpui::{
    App, ClickEvent, ElementId, IntoElement, ParentElement, RenderOnce, SharedString, Styled,
    StyledText, Window, div, px,
};

use crate::components::button::{Button, ButtonSize, IconButton};
use crate::components::input::InputBox;
use crate::icons::IconName;
use crate::theme::NoonAppExt;
use crate::tokens::{FontTokens, FontWeight, Radius, TypeScale};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(IntoElement)]
pub struct CodeBlock {
    copy_id: ElementId,
    code: StyledText,
    language: Option<SharedString>,
    copied: bool,
    on_copy: Option<ClickHandler>,
}

impl CodeBlock {
    pub fn new(copy_id: impl Into<ElementId>, code: impl Into<SharedString>) -> Self {
        Self::styled(copy_id, StyledText::new(code))
    }

    /// For code with highlights, such as a selection.
    pub fn styled(copy_id: impl Into<ElementId>, code: StyledText) -> Self {
        Self {
            copy_id: copy_id.into(),
            code,
            language: None,
            copied: false,
            on_copy: None,
        }
    }

    pub fn language(mut self, language: impl Into<SharedString>) -> Self {
        self.language = Some(language.into());
        self
    }

    pub fn copied(mut self, copied: bool) -> Self {
        self.copied = copied;
        self
    }

    pub fn on_copy(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_copy = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for CodeBlock {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let copy_icon = if self.copied {
            IconName::Check
        } else {
            IconName::Copy
        };
        let mut copy_btn = IconButton::new(self.copy_id, copy_icon)
            .size(26.0)
            .icon_size(14.0)
            .active(self.copied)
            .tooltip(if self.copied { "Copied" } else { "Copy" });
        if let Some(handler) = self.on_copy {
            copy_btn = copy_btn.on_click(move |event, window, cx| handler(event, window, cx));
        }

        let mut header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .pl(px(14.0))
            .pr(px(6.0))
            .py(px(6.0))
            .border_b_1()
            .border_color(colors.border)
            .child(
                div()
                    .text_size(px(TypeScale::XS))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(colors.text_3)
                    .child(self.language.unwrap_or_else(|| "text".into())),
            );

        if self.copied {
            header = header.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(TypeScale::XS))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.ok.text)
                            .child("Copied"),
                    )
                    .child(copy_btn),
            );
        } else {
            header = header.child(copy_btn);
        }

        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .rounded(px(Radius::MD))
            .border_1()
            .border_color(colors.border)
            .bg(colors.surface_2)
            .overflow_hidden()
            .child(header)
            .child(
                div()
                    .px(px(14.0))
                    .py(px(12.0))
                    .font_family(FontTokens::MONO_FAMILY)
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_1)
                    .child(self.code),
            )
    }
}

#[derive(IntoElement)]
pub struct CopyField {
    copy_id: ElementId,
    value: SharedString,
    copied: bool,
    on_copy: Option<ClickHandler>,
}

impl CopyField {
    pub fn new(copy_id: impl Into<ElementId>, value: impl Into<SharedString>) -> Self {
        Self {
            copy_id: copy_id.into(),
            value: value.into(),
            copied: false,
            on_copy: None,
        }
    }

    pub fn copied(mut self, copied: bool) -> Self {
        self.copied = copied;
        self
    }

    pub fn on_copy(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_copy = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for CopyField {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let label = if self.copied { "Copied" } else { "Copy" };
        let icon = if self.copied {
            IconName::Check
        } else {
            IconName::Copy
        };

        let mut btn = Button::outline(self.copy_id, label)
            .size(ButtonSize::Md)
            .leading_icon(icon);
        if let Some(handler) = self.on_copy {
            btn = btn.on_click(move |event, window, cx| handler(event, window, cx));
        }

        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .w_full()
            .min_w_0()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .bg(colors.tint)
                    .rounded(px(Radius::MD))
                    .child(
                        InputBox::new().child(
                            div()
                                .font_family(FontTokens::MONO_FAMILY)
                                .text_size(px(TypeScale::SM))
                                .text_color(colors.text_1)
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(self.value),
                        ),
                    ),
            )
            .child(btn)
    }
}

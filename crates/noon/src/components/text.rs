use gpui::{App, IntoElement, ParentElement, RenderOnce, SharedString, Styled, Window, div};

#[derive(IntoElement)]
pub struct Truncate {
    text: SharedString,
}

impl Truncate {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self { text: text.into() }
    }
}

impl RenderOnce for Truncate {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div()
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .child(self.text)
    }
}

use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, RenderOnce, SharedString,
    Styled, Window, div, px,
};

use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, Inset, Radius, TypeScale};

#[derive(IntoElement)]
pub struct Card {
    interactive: bool,
    radius_px: f32,
    children: Vec<AnyElement>,
}

impl Card {
    pub fn new() -> Self {
        Self {
            interactive: false,
            radius_px: Radius::LG,
            children: Vec::new(),
        }
    }

    pub fn interactive(mut self, interactive: bool) -> Self {
        self.interactive = interactive;
        self
    }

    pub fn radius(mut self, radius_px: f32) -> Self {
        self.radius_px = radius_px;
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }
}

impl Default for Card {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for Card {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let mut el = div()
            .flex()
            .flex_col()
            .min_w_0()
            .bg(colors.card_bg)
            .text_color(colors.text_1)
            .border_1()
            .border_color(colors.border)
            .rounded(px(self.radius_px))
            .children(self.children);

        if self.interactive {
            let hover_border = colors.border_strong;
            let hover_bg = colors.tint;
            el = el
                .cursor_pointer()
                .hover(move |s| s.border_color(hover_border).bg(hover_bg));
        }

        el
    }
}

#[derive(IntoElement)]
pub struct CardHeader {
    title: Option<AnyElement>,
    description: Option<AnyElement>,
    action: Option<AnyElement>,
}

impl CardHeader {
    pub fn new() -> Self {
        Self {
            title: None,
            description: None,
            action: None,
        }
    }

    pub fn title(mut self, title: impl IntoElement) -> Self {
        self.title = Some(title.into_any_element());
        self
    }

    pub fn description(mut self, description: impl IntoElement) -> Self {
        self.description = Some(description.into_any_element());
        self
    }

    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.action = Some(action.into_any_element());
        self
    }
}

impl Default for CardHeader {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for CardHeader {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut left = div().flex().flex_col().flex_1().min_w_0().gap(px(4.0));
        if let Some(title) = self.title {
            left = left.child(title);
        }
        if let Some(desc) = self.description {
            left = left.child(desc);
        }

        let mut row = div()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(12.0))
            .px(px(Inset::LG))
            .pt(px(Inset::LG))
            .child(left);

        if let Some(action) = self.action {
            row = row.child(action);
        }

        row
    }
}

#[derive(IntoElement)]
pub struct CardTitle {
    text: SharedString,
}

impl CardTitle {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self { text: text.into() }
    }
}

impl RenderOnce for CardTitle {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .text_size(px(TypeScale::MD))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(cx.noon().colors.text_1)
            .child(self.text)
    }
}

#[derive(IntoElement)]
pub struct CardDescription {
    text: SharedString,
}

impl CardDescription {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self { text: text.into() }
    }
}

impl RenderOnce for CardDescription {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .text_size(px(TypeScale::SM))
            .text_color(cx.noon().colors.text_2)
            .child(self.text)
    }
}

#[derive(IntoElement)]
pub struct CardAction {
    children: Vec<AnyElement>,
}

impl CardAction {
    pub fn new() -> Self {
        Self {
            children: Vec::new(),
        }
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }
}

impl Default for CardAction {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for CardAction {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(6.0))
            .children(self.children)
    }
}

#[derive(IntoElement)]
pub struct CardContent {
    children: Vec<AnyElement>,
}

impl CardContent {
    pub fn new() -> Self {
        Self {
            children: Vec::new(),
        }
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }
}

impl Default for CardContent {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for CardContent {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .p(px(Inset::LG))
            .children(self.children)
    }
}

#[derive(IntoElement)]
pub struct CardFooter {
    children: Vec<AnyElement>,
}

impl CardFooter {
    pub fn new() -> Self {
        Self {
            children: Vec::new(),
        }
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }
}

impl Default for CardFooter {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for CardFooter {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(Inset::LG))
            .pb(px(Inset::LG))
            .children(self.children)
    }
}

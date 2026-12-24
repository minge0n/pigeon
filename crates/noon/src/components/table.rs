use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, RenderOnce, SharedString,
    Styled, Window, div, px,
};

use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, TypeScale, mix_srgb, tabular_nums};

#[derive(IntoElement)]
pub struct TableWrap {
    children: Vec<AnyElement>,
}

impl TableWrap {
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

impl Default for TableWrap {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for TableWrap {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let border = cx.noon().colors.border;
        div()
            .flex()
            .flex_col()
            .w_full()
            .border_t_1()
            .border_b_1()
            .border_color(border)
            .children(self.children)
    }
}

#[derive(IntoElement)]
pub struct Table {
    header: Option<TableRow>,
    rows: Vec<TableRow>,
}

impl Table {
    pub fn new() -> Self {
        Self {
            header: None,
            rows: Vec::new(),
        }
    }

    pub fn header(mut self, row: TableRow) -> Self {
        self.header = Some(row.is_header(true));
        self
    }

    pub fn row(mut self, row: TableRow) -> Self {
        self.rows.push(row);
        self
    }
}

impl Default for Table {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for Table {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut root = div().flex().flex_col().w_full();
        if let Some(header) = self.header {
            root = root.child(header);
        }
        let len = self.rows.len();
        for (idx, row) in self.rows.into_iter().enumerate() {
            root = root.child(row.is_last(idx + 1 == len));
        }
        root
    }
}

#[derive(IntoElement)]
pub struct TableRow {
    is_header: bool,
    is_last: bool,
    cells: Vec<AnyElement>,
}

impl TableRow {
    pub fn new() -> Self {
        Self {
            is_header: false,
            is_last: false,
            cells: Vec::new(),
        }
    }

    pub fn is_header(mut self, header: bool) -> Self {
        self.is_header = header;
        self
    }

    pub fn is_last(mut self, last: bool) -> Self {
        self.is_last = last;
        self
    }

    pub fn child(mut self, cell: impl IntoElement) -> Self {
        self.cells.push(cell.into_any_element());
        self
    }
}

impl Default for TableRow {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for TableRow {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let mut row = div().flex().items_center().w_full().children(self.cells);

        if !self.is_last || self.is_header {
            row = row.border_b_1().border_color(colors.border);
        }
        if !self.is_header {
            let hover_bg = mix_srgb(colors.surface_2, 0.55, colors.input_bg);
            row = row.hover(move |s| s.bg(hover_bg));
        }

        row
    }
}

#[derive(IntoElement)]
pub struct TableHead {
    text: SharedString,
}

impl TableHead {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self { text: text.into() }
    }
}

impl RenderOnce for TableHead {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .h(px(34.0))
            .px(px(8.0))
            .text_size(px(TypeScale::XS))
            .font_weight(FontWeight::MEDIUM)
            .text_color(cx.noon().colors.text_2)
            .whitespace_nowrap()
            .child(self.text)
    }
}

#[derive(IntoElement)]
pub struct TableCell {
    child: AnyElement,
    tabular: bool,
}

impl TableCell {
    pub fn new(child: impl IntoElement) -> Self {
        Self {
            child: child.into_any_element(),
            tabular: false,
        }
    }

    pub fn tabular(mut self, tabular: bool) -> Self {
        self.tabular = tabular;
        self
    }
}

impl RenderOnce for TableCell {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut cell = div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .p(px(8.0))
            .text_size(px(TypeScale::SM))
            .text_color(cx.noon().colors.text_1)
            .child(self.child);
        if self.tabular {
            cell.style().text.font_features = Some(tabular_nums());
        }
        cell
    }
}

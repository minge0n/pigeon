use gpui::{
    App, ClickEvent, ElementId, InteractiveElement, IntoElement, ParentElement, RenderOnce,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::components::badge::{Badge, BadgeTone};
use crate::components::dot::Dot;
use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, ProjectHue, Radius, TypeScale, tabular_nums};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImpactTone {
    Ok,
    Warn,
    Danger,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImpactHeadline {
    pub tone: ImpactTone,
    pub text: SharedString,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImpactCounts {
    pub delayed: usize,
    pub conflicts: usize,
    pub absorbed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImpactSlip {
    pub id: SharedString,
    pub name: SharedString,
    pub hue: ProjectHue,
    pub from: SharedString,
    pub to: SharedString,
    pub shift: SharedString,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImpactRowKind {
    Root,
    Shifted,
    Conflict,
    Absorbed,
    Unscheduled,
}

impl ImpactRowKind {
    pub const fn badge_tone(self) -> BadgeTone {
        match self {
            Self::Root => BadgeTone::Outline,
            Self::Shifted => BadgeTone::Warn,
            Self::Conflict => BadgeTone::Danger,
            Self::Absorbed => BadgeTone::Ok,
            Self::Unscheduled => BadgeTone::Secondary,
        }
    }

    pub const fn default_label(self) -> &'static str {
        match self {
            Self::Root => "Changed",
            Self::Shifted => "Shifted",
            Self::Conflict => "Conflict",
            Self::Absorbed => "Absorbed",
            Self::Unscheduled => "Unscheduled",
        }
    }
}

pub struct ImpactNode {
    pub id: ElementId,
    pub number: Option<u32>,
    pub title: SharedString,
    pub kind: ImpactRowKind,
    pub depth: usize,
    pub label: Option<SharedString>,
    pub amount: SharedString,
    pub from: SharedString,
    pub to: Option<SharedString>,
    pub on_select: Option<ClickHandler>,
}

pub type ImpactRow = ImpactNode;

impl ImpactNode {
    pub fn new(
        id: impl Into<ElementId>,
        title: impl Into<SharedString>,
        kind: ImpactRowKind,
        amount: impl Into<SharedString>,
        from: impl Into<SharedString>,
    ) -> Self {
        Self {
            id: id.into(),
            number: None,
            title: title.into(),
            kind,
            depth: 0,
            label: None,
            amount: amount.into(),
            from: from.into(),
            to: None,
            on_select: None,
        }
    }

    pub fn number(mut self, number: u32) -> Self {
        self.number = Some(number);
        self
    }

    pub fn depth(mut self, depth: usize) -> Self {
        self.depth = depth;
        self
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }

    pub fn to(mut self, to: impl Into<SharedString>) -> Self {
        self.to = Some(to.into());
        self
    }

    pub fn on_select(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_select = Some(Box::new(handler));
        self
    }
}

#[derive(IntoElement)]
pub struct ImpactView {
    headline: Option<ImpactHeadline>,
    counts: Option<ImpactCounts>,
    slips: Vec<ImpactSlip>,
    nodes: Vec<ImpactNode>,
}

impl ImpactView {
    pub fn new(nodes: Vec<ImpactNode>) -> Self {
        Self {
            headline: None,
            counts: None,
            slips: Vec::new(),
            nodes,
        }
    }

    pub fn headline(mut self, tone: ImpactTone, text: impl Into<SharedString>) -> Self {
        self.headline = Some(ImpactHeadline {
            tone,
            text: text.into(),
        });
        self
    }

    pub fn counts(mut self, counts: ImpactCounts) -> Self {
        self.counts = Some(counts);
        self
    }

    pub fn slips(mut self, slips: Vec<ImpactSlip>) -> Self {
        self.slips = slips;
        self
    }
}

impl RenderOnce for ImpactView {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let mut root = div().flex().flex_col().gap(px(12.0)).w_full().min_w_0();

        if let Some(headline) = self.headline {
            let (bg, fg, icon) = match headline.tone {
                ImpactTone::Ok => (colors.ok.soft, colors.ok.text, IconName::CheckCircle),
                ImpactTone::Warn => (colors.warn.soft, colors.warn.text, IconName::Alert),
                ImpactTone::Danger => (colors.danger.soft, colors.danger.text, IconName::Alert),
            };
            let mut body = div().flex().flex_col().min_w_0().child(
                div()
                    .text_size(px(TypeScale::BASE))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(fg)
                    .child(headline.text),
            );
            if let Some(counts) = self.counts {
                let mut stats = div()
                    .mt(px(2.0))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_2)
                    .child(format!("Delayed {}", counts.delayed))
                    .child("·")
                    .child(format!("Conflicts {}", counts.conflicts))
                    .child("·")
                    .child(format!("Absorbed {}", counts.absorbed));
                stats.style().text.font_features = Some(tabular_nums());
                body = body.child(stats);
            }
            root = root.child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(10.0))
                    .py(px(12.0))
                    .px(px(16.0))
                    .rounded(px(Radius::LG))
                    .bg(bg)
                    .child(
                        div()
                            .pt(px(2.0))
                            .child(Icon::new(icon).size(16.0).color(fg)),
                    )
                    .child(body),
            );
        }

        if !self.slips.is_empty() {
            let mut slip_list = div()
                .flex()
                .flex_col()
                .border_t_1()
                .border_b_1()
                .border_color(colors.border);

            for (idx, slip) in self.slips.into_iter().enumerate() {
                let mut dates_el = div()
                    .ml_auto()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_2)
                    .whitespace_nowrap()
                    .child(slip.from)
                    .child(
                        Icon::new(IconName::ArrowRight)
                            .size(12.0)
                            .color(colors.text_3),
                    )
                    .child(slip.to);
                dates_el.style().text.font_features = Some(tabular_nums());

                let mut shift_el = div()
                    .min_w(px(40.0))
                    .text_right()
                    .text_size(px(TypeScale::XS))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(colors.warn.text)
                    .whitespace_nowrap()
                    .child(slip.shift);
                shift_el.style().text.font_features = Some(tabular_nums());

                let mut row = div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .min_h(px(40.0))
                    .py(px(8.0))
                    .child(Dot::project(slip.hue))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(TypeScale::SM))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.text_1)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(slip.name),
                    )
                    .child(dates_el)
                    .child(shift_el);

                if idx > 0 {
                    row = row.border_t_1().border_color(colors.border);
                }
                slip_list = slip_list.child(row);
            }

            root = root.child(slip_list);
        }

        if !self.nodes.is_empty() {
            let mut tree = div().flex().flex_col().gap(px(2.0));
            for node in self.nodes {
                let indent_px = (node.depth as f32) * 16.0;
                let dot = match node.kind {
                    ImpactRowKind::Root => div()
                        .size(px(8.0))
                        .rounded(px(Radius::FULL))
                        .bg(colors.text_1),
                    ImpactRowKind::Shifted => div()
                        .size(px(8.0))
                        .rounded(px(Radius::FULL))
                        .bg(colors.warn.base),
                    ImpactRowKind::Conflict => div()
                        .size(px(8.0))
                        .rounded(px(Radius::FULL))
                        .bg(colors.danger.base),
                    ImpactRowKind::Absorbed => div()
                        .size(px(8.0))
                        .rounded(px(Radius::FULL))
                        .bg(colors.ok.base),
                    ImpactRowKind::Unscheduled => div()
                        .size(px(8.0))
                        .rounded(px(Radius::FULL))
                        .border_1()
                        .border_color(colors.text_4)
                        .bg(colors.surface),
                };

                let title_fg = match node.kind {
                    ImpactRowKind::Absorbed | ImpactRowKind::Unscheduled => colors.text_2,
                    _ => colors.text_1,
                };
                let title_weight = if node.kind == ImpactRowKind::Root {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::REGULAR
                };

                let mut title_row = div().flex().flex_1().min_w_0().items_center().gap(px(6.0));
                if let Some(num) = node.number {
                    let mut num_el = div()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .child(format!("#{num}"));
                    num_el.style().text.font_features = Some(tabular_nums());
                    title_row = title_row.child(num_el);
                }
                title_row = title_row.child(
                    div()
                        .min_w_0()
                        .text_size(px(TypeScale::SM))
                        .font_weight(title_weight)
                        .text_color(title_fg)
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(node.title),
                );

                let mut dates = div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(4.0))
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_2)
                    .whitespace_nowrap();
                dates.style().text.font_features = Some(tabular_nums());

                if let Some(to) = node.to {
                    dates = dates
                        .child(
                            div()
                                .text_color(colors.text_3)
                                .line_through()
                                .child(node.from),
                        )
                        .child(
                            Icon::new(IconName::ArrowRight)
                                .size(12.0)
                                .color(colors.text_3),
                        )
                        .child(to);
                } else {
                    dates = dates.child(node.from);
                }

                let mut amount_el = div()
                    .min_w(px(52.0))
                    .text_right()
                    .text_size(px(TypeScale::XS))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(colors.text_2)
                    .whitespace_nowrap()
                    .child(node.amount);
                amount_el.style().text.font_features = Some(tabular_nums());

                let badge_label = node
                    .label
                    .unwrap_or_else(|| node.kind.default_label().into());

                let hover_bg = colors.surface_2;
                let mut item = div()
                    .id(node.id)
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .pl(px(indent_px + 8.0))
                    .pr(px(8.0))
                    .py(px(6.0))
                    .rounded(px(Radius::SM))
                    .hover(move |s| s.bg(hover_bg));

                if node.depth > 0 {
                    item = item.child(
                        div()
                            .w(px(8.0))
                            .h(px(12.0))
                            .border_l_1()
                            .border_b_1()
                            .border_color(colors.border_strong)
                            .rounded_bl(px(Radius::XS)),
                    );
                }

                item = item
                    .child(dot)
                    .child(title_row)
                    .child(dates)
                    .child(Badge::new(badge_label).tone(node.kind.badge_tone()))
                    .child(amount_el);

                if let Some(on_select) = node.on_select {
                    item = item
                        .cursor_pointer()
                        .on_click(move |e, w, cx| on_select(e, w, cx));
                }

                tree = tree.child(item);
            }
            root = root.child(tree);
        }

        root
    }
}

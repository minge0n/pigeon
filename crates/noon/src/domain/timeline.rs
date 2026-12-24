use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, ElementId, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::components::button::IconButton;
use crate::components::dot::Dot;
use crate::domain::timeline_geometry::{
    DEFAULT_SCALE, HOUR_SCALE, MAX_SCALE, MIN_SCALE, TimelineSpan, bar_time, clamp_scale,
    clock_span, day_span, hour_step,
};
use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, ProjectHue, Radius, TypeScale, mix_srgb, tabular_nums};
use crate::utils::dates::{DAY_MINUTES, add_days, diff_days, to_day, weekday};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;
type RowSelectHandler = Rc<dyn Fn(&str, &mut Window, &mut App) + 'static>;

const ROW_HEIGHT_PX: f32 = 40.0;
const HEADER_HEIGHT_PX: f32 = 52.0;
const LABEL_COL_WIDTH_PX: f32 = 220.0;
const WEEKDAYS: [&str; 7] = ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineImpactKind {
    Root,
    Shifted,
    Conflict,
    Absorbed,
    Unscheduled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineRow {
    pub id: String,
    pub title: SharedString,
    pub span: TimelineSpan,
    pub number: u32,
    pub done: bool,
    pub canceled: bool,
    pub fixed: bool,
    pub hue: Option<ProjectHue>,
    pub impact: Option<TimelineImpactKind>,
}

impl TimelineRow {
    pub fn new(id: impl Into<String>, title: impl Into<SharedString>, span: TimelineSpan) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            span,
            number: 0,
            done: false,
            canceled: false,
            fixed: false,
            hue: None,
            impact: None,
        }
    }

    pub fn hue(mut self, hue: ProjectHue) -> Self {
        self.hue = Some(hue);
        self
    }

    pub fn done(mut self, done: bool) -> Self {
        self.done = done;
        self
    }

    pub fn fixed(mut self, fixed: bool) -> Self {
        self.fixed = fixed;
        self
    }

    pub fn impact(mut self, impact: TimelineImpactKind) -> Self {
        self.impact = Some(impact);
        self
    }
}

#[derive(IntoElement)]
pub struct Timeline {
    id: ElementId,
    rows: Vec<TimelineRow>,
    today: String,
    now_minutes: Option<i64>,
    scale: f32,
    selected_id: Option<String>,
    action_bar: Option<AnyElement>,
    on_select: Option<RowSelectHandler>,
    on_zoom_in: Option<ClickHandler>,
    on_zoom_out: Option<ClickHandler>,
    on_today: Option<ClickHandler>,
}

impl Timeline {
    pub fn new(id: impl Into<ElementId>, today: impl Into<String>, rows: Vec<TimelineRow>) -> Self {
        Self {
            id: id.into(),
            rows,
            today: today.into(),
            now_minutes: None,
            scale: DEFAULT_SCALE,
            selected_id: None,
            action_bar: None,
            on_select: None,
            on_zoom_in: None,
            on_zoom_out: None,
            on_today: None,
        }
    }

    pub fn now_minutes(mut self, minutes: i64) -> Self {
        self.now_minutes = Some(minutes.clamp(0, DAY_MINUTES - 1));
        self
    }

    pub fn scale(mut self, scale: f32) -> Self {
        self.scale = clamp_scale(scale);
        self
    }

    pub fn selected_id(mut self, id: Option<String>) -> Self {
        self.selected_id = id;
        self
    }

    pub fn action_bar(mut self, bar: impl IntoElement) -> Self {
        self.action_bar = Some(bar.into_any_element());
        self
    }

    pub fn on_select(mut self, handler: impl Fn(&str, &mut Window, &mut App) + 'static) -> Self {
        self.on_select = Some(Rc::new(handler));
        self
    }

    pub fn on_zoom_in(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_zoom_in = Some(Box::new(handler));
        self
    }

    pub fn on_zoom_out(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_zoom_out = Some(Box::new(handler));
        self
    }

    pub fn on_today(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_today = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for Timeline {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let scale = self.scale;
        let hour_mode = scale >= HOUR_SCALE;
        let ppm = scale / DAY_MINUTES as f32;

        let mut dated: Vec<TimelineRow> = self
            .rows
            .into_iter()
            .filter(|r| day_span(&r.span).is_some())
            .collect();
        dated.sort_by(|a, b| {
            let ca = clock_span(&a.span);
            let cb = clock_span(&b.span);
            match (ca, cb) {
                (Some(a_sp), Some(b_sp)) => a_sp
                    .start_min
                    .cmp(&b_sp.start_min)
                    .then_with(|| a_sp.end_min.cmp(&b_sp.end_min))
                    .then_with(|| a.number.cmp(&b.number)),
                _ => a.id.cmp(&b.id),
            }
        });

        let mut min_date = add_days(&self.today, -2).unwrap_or_else(|| self.today.clone());
        let mut max_date = add_days(&self.today, 12).unwrap_or_else(|| self.today.clone());
        for row in &dated {
            if let Some(sp) = day_span(&row.span) {
                if sp.start < min_date {
                    min_date = add_days(&sp.start, -1).unwrap_or(sp.start);
                }
                if sp.end > max_date {
                    max_date = add_days(&sp.end, 2).unwrap_or(sp.end);
                }
            }
        }
        let total_days = (diff_days(&max_date, &min_date).unwrap_or(14) + 1).clamp(7, 45) as usize;
        let range_start_day = to_day(&min_date).unwrap_or(0);
        let range_start_min = range_start_day * DAY_MINUTES;
        let tracks_width_px = total_days as f32 * scale;
        let body_height_px = (dated.len().max(1) as f32) * ROW_HEIGHT_PX;

        let zoom_out_id = ElementId::Name(format!("{}-zout", self.id).into());
        let zoom_in_id = ElementId::Name(format!("{}-zin", self.id).into());
        let today_id = ElementId::Name(format!("{}-today", self.id).into());

        let mut zoom_out = IconButton::new(zoom_out_id, IconName::Minus)
            .size(24.0)
            .icon_size(13.0)
            .disabled(scale <= MIN_SCALE + 0.1);
        if let Some(h) = self.on_zoom_out {
            zoom_out = zoom_out.on_click(move |e, w, cx| h(e, w, cx));
        }
        let mut zoom_in = IconButton::new(zoom_in_id, IconName::Plus)
            .size(24.0)
            .icon_size(13.0)
            .disabled(scale >= MAX_SCALE - 0.1);
        if let Some(h) = self.on_zoom_in {
            zoom_in = zoom_in.on_click(move |e, w, cx| h(e, w, cx));
        }

        let hover_bg = colors.surface_2;
        let mut today_btn = div()
            .id(today_id)
            .flex()
            .items_center()
            .h(px(24.0))
            .px(px(10.0))
            .rounded(px(Radius::FULL))
            .border_1()
            .border_color(colors.border)
            .bg(colors.surface)
            .text_size(px(TypeScale::XS))
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.text_2)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .child("Today");
        if let Some(h) = self.on_today {
            today_btn = today_btn.on_click(move |e, w, cx| h(e, w, cx));
        }

        let mut count_el = div()
            .text_size(px(TypeScale::XS))
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.text_3)
            .child(format!("{} tasks", dated.len()));
        count_el.style().text.font_features = Some(tabular_nums());

        let corner = div()
            .flex()
            .flex_shrink_0()
            .items_end()
            .justify_between()
            .gap(px(6.0))
            .w(px(LABEL_COL_WIDTH_PX))
            .h(px(HEADER_HEIGHT_PX))
            .pl(px(14.0))
            .pr(px(10.0))
            .pb(px(8.0))
            .border_r_1()
            .border_color(colors.border)
            .bg(colors.surface)
            .child(count_el)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .child(today_btn)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .rounded(px(Radius::FULL))
                            .border_1()
                            .border_color(colors.border)
                            .child(zoom_out)
                            .child(zoom_in),
                    ),
            );

        let mut days_head = div()
            .relative()
            .w(px(tracks_width_px))
            .h(px(HEADER_HEIGHT_PX))
            .flex();

        let h_step = hour_step(scale);
        for d_idx in 0..total_days {
            let date = add_days(&min_date, d_idx as i64).unwrap_or_else(|| min_date.clone());
            let wd = weekday(&date).unwrap_or(0);
            let is_weekend = wd == 0 || wd == 6;
            let is_today = date == self.today;
            let day_num: u32 = date.get(8..10).and_then(|s| s.parse().ok()).unwrap_or(1);

            let mut cell = div()
                .relative()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .w(px(scale))
                .h_full()
                .border_l_1()
                .border_color(if day_num == 1 {
                    colors.border_strong
                } else {
                    colors.border
                });
            if is_weekend {
                cell = cell.bg(colors.tint);
            }

            if hour_mode {
                let mut label_row = div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .pt(px(6.0))
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_2)
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors.text_1)
                            .child(format!("{day_num}")),
                    )
                    .child(WEEKDAYS[wd as usize]);
                if is_today {
                    label_row = label_row.child(
                        div()
                            .px(px(6.0))
                            .rounded(px(Radius::FULL))
                            .bg(colors.accent)
                            .text_color(colors.accent_fg)
                            .text_size(px(TypeScale::XS2))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Today"),
                    );
                }
                let mut hours_row = div().flex().items_end().mt_auto().pb(px(4.0));
                let mut h = 0;
                while h < 24 {
                    let tick_w = (h_step as f32) * (scale / 24.0);
                    let mut tick = div()
                        .w(px(tick_w))
                        .pl(px(4.0))
                        .text_size(px(TypeScale::XS2))
                        .text_color(colors.text_3)
                        .child(format!("{h:02}:00"));
                    tick.style().text.font_features = Some(tabular_nums());
                    hours_row = hours_row.child(tick);
                    h += h_step;
                }
                cell = cell.child(label_row).child(hours_row);
            } else {
                let mut num_badge = div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(24.0))
                    .h(px(22.0))
                    .rounded(px(if is_today { Radius::FULL } else { Radius::SM }))
                    .bg(if is_today {
                        colors.accent
                    } else {
                        colors.input_bg
                    })
                    .text_size(px(TypeScale::XS))
                    .font_weight(if is_today {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if is_today {
                        colors.accent_fg
                    } else if is_weekend {
                        colors.text_3
                    } else {
                        colors.text_2
                    })
                    .child(day_num.to_string());
                num_badge.style().text.font_features = Some(tabular_nums());

                cell = cell
                    .items_center()
                    .justify_end()
                    .gap(px(2.0))
                    .pb(px(6.0))
                    .child(
                        div()
                            .text_size(px(TypeScale::XS2))
                            .font_weight(if is_today {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::REGULAR
                            })
                            .text_color(if is_today {
                                colors.text_1
                            } else {
                                colors.text_3
                            })
                            .child(if is_today {
                                "Today"
                            } else {
                                WEEKDAYS[wd as usize]
                            }),
                    )
                    .child(num_badge);
            }

            days_head = days_head.child(cell);
        }

        let header = div()
            .flex()
            .border_b_1()
            .border_color(colors.border)
            .child(corner)
            .child(days_head);

        let mut labels_col = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w(px(LABEL_COL_WIDTH_PX))
            .border_r_1()
            .border_color(colors.border)
            .bg(colors.surface);

        let mut tracks_col = div()
            .relative()
            .w(px(tracks_width_px))
            .h(px(body_height_px));

        for d_idx in 0..total_days {
            let date = add_days(&min_date, d_idx as i64).unwrap_or_else(|| min_date.clone());
            let wd = weekday(&date).unwrap_or(0);
            let is_weekend = wd == 0 || wd == 6;
            let is_today = date == self.today;
            let x_px = d_idx as f32 * scale;
            let mut col_bg = div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(x_px))
                .w(px(scale))
                .border_l_1()
                .border_color(colors.border);
            if is_weekend || is_today {
                col_bg = col_bg.bg(colors.tint);
            }
            tracks_col = tracks_col.child(col_bg);
        }

        if let Some(today_day) = to_day(&self.today) {
            let today_offset_days = today_day - range_start_day;
            if today_offset_days >= 0 && (today_offset_days as usize) < total_days {
                let frac = match self.now_minutes {
                    Some(mins) if hour_mode => mins as f32 / DAY_MINUTES as f32,
                    _ => 0.5,
                };
                let marker_x = (today_offset_days as f32 + frac) * scale;
                let mut marker = div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(px(marker_x))
                    .w(px(1.0))
                    .bg(if hour_mode {
                        colors.text_2
                    } else {
                        colors.text_3
                    });
                if hour_mode {
                    marker = marker.child(
                        div()
                            .absolute()
                            .top_0()
                            .left(px(-3.0))
                            .size(px(7.0))
                            .rounded(px(Radius::FULL))
                            .bg(colors.text_2),
                    );
                }
                tracks_col = tracks_col.child(marker);
            }
        }

        for (row_idx, row) in dated.into_iter().enumerate() {
            let is_selected = self.selected_id.as_deref() == Some(row.id.as_str());
            let y_px = row_idx as f32 * ROW_HEIGHT_PX;
            let row_label_id = ElementId::Name(format!("{}-lbl-{}", self.id, row.id).into());
            let row_bar_id = ElementId::Name(format!("{}-bar-{}", self.id, row.id).into());

            let label_bg = match row.impact {
                Some(TimelineImpactKind::Shifted) => colors.warn.soft,
                Some(TimelineImpactKind::Conflict) => colors.danger.soft,
                _ if is_selected => colors.surface_3,
                _ => colors.input_bg,
            };

            let mut title_el = div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .text_size(px(TypeScale::SM))
                .font_weight(if is_selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::REGULAR
                })
                .text_color(if row.done {
                    colors.text_3
                } else {
                    colors.text_1
                })
                .child(row.title.clone());
            if row.done {
                title_el = title_el.line_through();
            }

            let dot_el = match row.hue {
                Some(hue) => Dot::project(hue).into_any_element(),
                None => div()
                    .size(px(8.0))
                    .rounded(px(2.0))
                    .border_1()
                    .border_color(colors.border_strong)
                    .into_any_element(),
            };

            let hover_bg = colors.surface_2;
            let mut lbl = div()
                .id(row_label_id)
                .flex()
                .items_center()
                .gap(px(8.0))
                .w_full()
                .h(px(ROW_HEIGHT_PX))
                .pl(px(14.0))
                .pr(px(10.0))
                .border_b_1()
                .border_color(colors.border)
                .bg(label_bg)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .child(dot_el)
                .child(title_el);

            if row.fixed {
                lbl = lbl.child(Icon::new(IconName::Pin).size(12.0).color(colors.text_3));
            }
            if let Some(ref on_select) = self.on_select {
                let on_select = Rc::clone(on_select);
                let row_id = row.id.clone();
                lbl = lbl.on_click(move |_, w, cx| on_select(&row_id, w, cx));
            }
            labels_col = labels_col.child(lbl);

            tracks_col = tracks_col.child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(y_px + ROW_HEIGHT_PX - 1.0))
                    .h(px(1.0))
                    .bg(colors.border),
            );

            if let Some(sp) = clock_span(&row.span) {
                let (left_px, width_px) = if hour_mode {
                    let left = (sp.start_min - range_start_min) as f32 * ppm;
                    let width = ((sp.end_min - sp.start_min) as f32 * ppm).max(20.0);
                    (left, width)
                } else {
                    let d_sp = day_span(&row.span).expect("dated row has day_span");
                    let start_d = to_day(&d_sp.start).unwrap_or(range_start_day);
                    let end_d = to_day(&d_sp.end).unwrap_or(start_d);
                    let left = (start_d - range_start_day) as f32 * scale + 2.0;
                    let width = (((end_d - start_d + 1).max(1) as f32) * scale - 4.0).max(20.0);
                    (left, width)
                };

                let base_hue = row.hue.unwrap_or(ProjectHue::Slate);
                let bar_ink = colors.project(base_hue).dot;
                let (bar_bg, bar_border) = match row.impact {
                    Some(TimelineImpactKind::Conflict) => (
                        mix_srgb(colors.danger.base, 0.14, colors.surface),
                        colors.danger.base,
                    ),
                    Some(TimelineImpactKind::Shifted) => (
                        mix_srgb(colors.warn.base, 0.16, colors.surface),
                        colors.warn.base,
                    ),
                    Some(TimelineImpactKind::Absorbed) => {
                        (mix_srgb(bar_ink, 0.16, colors.surface), colors.ok.base)
                    }
                    _ => (
                        mix_srgb(bar_ink, 0.16, colors.surface),
                        mix_srgb(bar_ink, 0.42, colors.surface),
                    ),
                };

                let mut bar = div()
                    .id(row_bar_id)
                    .absolute()
                    .top(px(y_px + 6.0))
                    .left(px(left_px.max(0.0)))
                    .w(px(width_px))
                    .h(px(ROW_HEIGHT_PX - 12.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .rounded(px(Radius::SM))
                    .border_1()
                    .border_color(if is_selected {
                        colors.text_1
                    } else {
                        bar_border
                    })
                    .bg(bar_bg)
                    .text_size(px(TypeScale::XS))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(colors.text_1)
                    .overflow_hidden()
                    .cursor_pointer();

                if row.done || row.canceled {
                    bar = bar.opacity(0.45);
                }
                if row.fixed {
                    bar = bar.child(Icon::new(IconName::Pin).size(12.0).color(colors.text_2));
                }
                if hour_mode && let Some(bt) = bar_time(&row.span) {
                    let mut bt_el = div().flex_shrink_0().text_color(colors.text_2).child(bt);
                    bt_el.style().text.font_features = Some(tabular_nums());
                    bar = bar.child(bt_el);
                }
                bar = bar.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(row.title),
                );

                if let Some(ref on_select) = self.on_select {
                    let on_select = Rc::clone(on_select);
                    let row_id = row.id;
                    bar = bar.on_click(move |_, w, cx| on_select(&row_id, w, cx));
                }

                tracks_col = tracks_col.child(bar);
            }
        }

        let scroll_id = ElementId::Name(format!("{}-scroll", self.id).into());
        let scroller = div().id(scroll_id).w_full().overflow_x_scroll().child(
            div()
                .flex()
                .flex_col()
                .min_w(px(LABEL_COL_WIDTH_PX + tracks_width_px))
                .child(header)
                .child(div().flex().child(labels_col).child(tracks_col)),
        );

        let mut wrap = div()
            .id(self.id)
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .rounded(px(Radius::LG))
            .border_1()
            .border_color(colors.border)
            .bg(colors.surface)
            .overflow_hidden()
            .child(scroller);

        if let Some(action_bar) = self.action_bar {
            wrap = wrap.child(action_bar);
        }

        wrap
    }
}

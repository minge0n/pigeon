use std::cell::Cell;
use std::panic::Location;
use std::rc::Rc;

use gpui::{
    AnimationExt, AnyElement, App, AvailableSpace, Bounds, BoxShadow, ClickEvent, CursorStyle, Div,
    Element, ElementId, GlobalElementId, InspectorElementId, LayoutId, Pixels, SharedString, Size,
    SpringAnimation, SpringPlayback, Style, Window, div, prelude::*, px,
};

use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{
    ControlHeight, FontWeight, NoonColors, Radius, TypeScale, mix_srgb, tabular_nums,
};
use crate::utils::motion::{HoverFade, SETTLE_SPRING};

const PADDING_X: f32 = 12.0;
const DENSE_PADDING_X: f32 = 8.0;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SegmentedSize {
    Sm,
    #[default]
    Md,
}

impl SegmentedSize {
    pub const fn height_px(self) -> f32 {
        match self {
            Self::Sm => ControlHeight::SM,
            Self::Md => ControlHeight::MD,
        }
    }
}

pub struct Segment {
    id: ElementId,
    label: SharedString,
    icon: Option<IconName>,
    count: Option<usize>,
    active: bool,
    disabled: bool,
    on_click: Option<ClickHandler>,
}

impl Segment {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            count: None,
            active: false,
            disabled: false,
            on_click: None,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn count(mut self, count: usize) -> Self {
        self.count = Some(count);
        self
    }

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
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
pub struct SegmentedControl {
    id: ElementId,
    size: SegmentedSize,
    full_width: bool,
    dense: bool,
    tab_stop: bool,
    segments: Vec<Segment>,
}

impl SegmentedControl {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            size: SegmentedSize::Md,
            full_width: false,
            dense: false,
            tab_stop: false,
            segments: Vec::new(),
        }
    }

    pub fn size(mut self, size: SegmentedSize) -> Self {
        self.size = size;
        self
    }

    pub fn full_width(mut self, full: bool) -> Self {
        self.full_width = full;
        self
    }

    /// Narrows the space beside each label, for toolbars with little room.
    pub fn dense(mut self, dense: bool) -> Self {
        self.dense = dense;
        self
    }

    /// Lets Tab reach every segment, and Space or Enter choose it.
    pub fn tab_stop(mut self, tab_stop: bool) -> Self {
        self.tab_stop = tab_stop;
        self
    }

    pub fn segment(mut self, segment: Segment) -> Self {
        self.segments.push(segment);
        self
    }

    pub fn segments(mut self, segments: impl IntoIterator<Item = Segment>) -> Self {
        self.segments.extend(segments);
        self
    }
}

impl RenderOnce for SegmentedControl {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tokens = cx.noon();
        let look = SegmentLook {
            padding_x: if self.dense {
                DENSE_PADDING_X
            } else {
                PADDING_X
            },
            full_width: self.full_width,
            tab_stop: self.tab_stop,
            colors: tokens.colors,
            focus_ring: tokens.shadows.focus_ring,
        };
        let active = self.segments.iter().position(|segment| segment.active);
        let landing: Landing = Rc::default();
        let highlight = active.map(|index| SlidingHighlight {
            id: (self.id.clone(), "highlight").into(),
            segment: self.segments[index].id.clone(),
            landing: landing.clone(),
            look: Some(
                div()
                    .rounded(px(Radius::FULL))
                    .bg(tokens.colors.segment_bg)
                    .shadow(tokens.shadows.segment),
            ),
        });

        let row = div()
            .flex()
            .items_center()
            .h_full()
            .gap(px(2.0))
            .when(self.full_width, |row| row.w_full())
            .on_children_prepainted(move |segments, _, _| {
                landing.set(active.and_then(|index| segments.get(index).copied()))
            })
            .children(
                self.segments
                    .into_iter()
                    .map(|segment| render_segment(segment, &look)),
            );

        // The highlight is painted below the segments, but it can only be placed after them.
        let measure_segments_first = |_: &mut Window, _: &mut App| [1, 0].into_iter().collect();
        div()
            .with_dynamic_prepaint_order(measure_segments_first)
            .relative()
            .flex()
            .h(px(self.size.height_px()))
            .p(px(3.0))
            .rounded(px(Radius::FULL))
            .bg(tokens.colors.surface_2)
            .when(self.full_width, |track| track.w_full())
            .child(div().absolute().inset_0().children(highlight))
            .child(row)
            .id(self.id)
    }
}

struct SegmentLook {
    padding_x: f32,
    full_width: bool,
    tab_stop: bool,
    colors: NoonColors,
    focus_ring: Vec<BoxShadow>,
}

fn render_segment(segment: Segment, look: &SegmentLook) -> impl IntoElement + use<> {
    let Segment {
        id,
        label,
        icon,
        count,
        active,
        disabled,
        on_click,
    } = segment;
    let colors = look.colors;
    let selector = id.clone();

    let mut item = div()
        .id(id.clone())
        .debug_selector(move || selector.to_string())
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .h_full()
        .px(px(look.padding_x))
        .rounded(px(Radius::FULL))
        .text_size(px(TypeScale::SM))
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .when(look.full_width, |item| item.flex_1());

    if look.tab_stop && !disabled {
        let focus_ring = look.focus_ring.clone();
        // A shadow shows through a segment that has no background of its own.
        let bg = if active {
            colors.segment_bg
        } else {
            colors.surface_2
        };
        item = item
            .tab_index(0)
            .focus_visible(move |style| style.bg(bg).shadow(focus_ring));
    }

    if disabled {
        item = item.opacity(0.5).cursor(CursorStyle::OperationNotAllowed);
    } else {
        item = item.cursor_pointer();
        if let Some(handler) = on_click {
            item = item.on_click(move |event, window, cx| handler(event, window, cx));
        }
    }

    HoverFade::new((id, "fade"), item, active, move |item, emphasis| {
        let hover = if disabled { 0.0 } else { emphasis.hover };
        let fg = mix_srgb(colors.text_1, hover.max(emphasis.selected), colors.text_2);
        let wash = colors.surface_2.opacity(hover * (1.0 - emphasis.selected));
        item.bg(wash)
            .text_color(fg)
            .children(icon.map(|icon| Icon::new(icon).size(14.0).color(fg)))
            .child(label)
            .children(count.map(|count| {
                div()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .font_features(tabular_nums())
                    .child(count.to_string())
            }))
    })
}

/// Where the active segment is in the current frame.
type Landing = Rc<Cell<Option<Bounds<Pixels>>>>;

/// The highlight behind the active segment. It springs to a segment that was just chosen. When the
/// layout moves the segment, the highlight moves with it at once.
struct SlidingHighlight {
    id: ElementId,
    segment: ElementId,
    landing: Landing,
    look: Option<Div>,
}

#[derive(Clone, PartialEq)]
struct RestingPlace {
    segment: ElementId,
    left: Pixels,
    width: Pixels,
}

impl SlidingHighlight {
    fn spring(target: Pixels, playback: SpringPlayback) -> SpringAnimation<Pixels> {
        SpringAnimation::new(SETTLE_SPRING)
            .to(target)
            .with_epsilon(0.05)
            .playback(playback)
    }
}

impl Element for SlidingHighlight {
    type RequestLayoutState = ();
    type PrepaintState = Option<AnyElement>;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let style = Style {
            size: Size::full(),
            ..Style::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        track: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        let segment = self.landing.get()?;
        let look = self.look.take()?;
        let place = RestingPlace {
            segment: self.segment.clone(),
            left: segment.left() - track.left(),
            width: segment.size.width,
        };
        let (left, width) = (place.left, place.width);
        let playback = window.with_element_state(id?, |last: Option<RestingPlace>, _| {
            let was_moved_by_layout =
                last.is_some_and(|last| last.segment == place.segment && last != place);
            let playback = if was_moved_by_layout {
                SpringPlayback::Completed
            } else {
                SpringPlayback::Running
            };
            (playback, place)
        });

        let selector = self.id.clone();
        let highlight = look
            .debug_selector(move || selector.to_string())
            .absolute()
            .top(segment.top() - track.top())
            .h(segment.size.height)
            .with_spring("left", Self::spring(left, playback), |highlight, left| {
                highlight.left(left)
            })
            .with_spring(
                "width",
                Self::spring(width, playback),
                |highlight, width| highlight.map_element(|highlight| highlight.w(width)),
            );
        let mut layer = div()
            .relative()
            .size_full()
            .child(highlight)
            .into_any_element();
        layer.layout_as_root(track.size.map(AvailableSpace::Definite), window, cx);
        layer.prepaint_at(track.origin, window, cx);
        Some(layer)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        layer: &mut Option<AnyElement>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(layer) = layer {
            layer.paint(window, cx);
        }
    }
}

use gpui::{
    App, ClickEvent, ElementId, InteractiveElement, IntoElement, ParentElement, RenderOnce,
    SharedString, Styled, Window, div, px, relative,
};
use serde::{Deserialize, Serialize};

use crate::components::button::{Button, ButtonSize, IconButton};
use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;
use crate::tokens::{FontWeight, Radius, TypeScale, tabular_nums};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

pub const PHOTO_OUTPUT_PX: u32 = 256;
pub const PHOTO_CROP_RATIO: f32 = 240.0 / 288.0;
pub const PHOTO_MAX_ZOOM: f32 = 5.0;
pub const PHOTO_STAGE_DEFAULT_PX: f32 = 288.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PhotoDimensions {
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PhotoView {
    pub zoom: f32,
    pub offset_x: f32,
    pub offset_y: f32,
}

impl Default for PhotoView {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PhotoCropRect {
    pub x: f32,
    pub y: f32,
    pub side: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PhotoAspect {
    #[default]
    Circle,
    Square,
    Landscape16x9,
    Portrait4x5,
}

impl PhotoAspect {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Circle => "Circle",
            Self::Square => "1:1",
            Self::Landscape16x9 => "16:9",
            Self::Portrait4x5 => "4:5",
        }
    }

    pub const fn crop_dimensions(self, stage_px: f32) -> (f32, f32, f32) {
        let base = stage_px * PHOTO_CROP_RATIO;
        match self {
            Self::Circle => (base, base, Radius::FULL),
            Self::Square => (base, base, Radius::MD),
            Self::Landscape16x9 => (base, base * 9.0 / 16.0, Radius::MD),
            Self::Portrait4x5 => (base * 4.0 / 5.0, base, Radius::MD),
        }
    }
}

pub fn clamp_photo_view(view: PhotoView, dims: PhotoDimensions, stage_px: f32) -> PhotoView {
    let crop = stage_px * PHOTO_CROP_RATIO;
    let min_side = dims.width.min(dims.height).max(1.0);
    let base = crop / min_side;
    let zoom = view.zoom.clamp(1.0, PHOTO_MAX_ZOOM);
    let max_x = ((dims.width * base * zoom - crop) / 2.0).max(0.0);
    let max_y = ((dims.height * base * zoom - crop) / 2.0).max(0.0);
    PhotoView {
        zoom,
        offset_x: view.offset_x.clamp(-max_x, max_x),
        offset_y: view.offset_y.clamp(-max_y, max_y),
    }
}

pub fn zoom_photo_at(
    view: PhotoView,
    next_zoom: f32,
    anchor: (f32, f32),
    dims: PhotoDimensions,
    stage_px: f32,
) -> PhotoView {
    let clamped_zoom = next_zoom.clamp(1.0, PHOTO_MAX_ZOOM);
    let ratio = clamped_zoom / view.zoom.max(1e-4);
    let next = PhotoView {
        zoom: clamped_zoom,
        offset_x: anchor.0 - (anchor.0 - view.offset_x) * ratio,
        offset_y: anchor.1 - (anchor.1 - view.offset_y) * ratio,
    };
    clamp_photo_view(next, dims, stage_px)
}

pub fn compute_crop_rect(view: PhotoView, dims: PhotoDimensions, stage_px: f32) -> PhotoCropRect {
    let crop = stage_px * PHOTO_CROP_RATIO;
    let min_side = dims.width.min(dims.height).max(1.0);
    let scale = (crop / min_side) * view.zoom.clamp(1.0, PHOTO_MAX_ZOOM);
    let side = (crop / scale).min(dims.width).min(dims.height);
    let x = (dims.width / 2.0 - view.offset_x / scale - side / 2.0)
        .clamp(0.0, (dims.width - side).max(0.0));
    let y = (dims.height / 2.0 - view.offset_y / scale - side / 2.0)
        .clamp(0.0, (dims.height - side).max(0.0));
    PhotoCropRect { x, y, side }
}

#[derive(IntoElement)]
pub struct PhotoEditor {
    id: ElementId,
    title: SharedString,
    hint: SharedString,
    stage_px: f32,
    aspect: PhotoAspect,
    view: PhotoView,
    ready: bool,
    saving: bool,
    on_zoom_in: Option<ClickHandler>,
    on_zoom_out: Option<ClickHandler>,
    on_cancel: Option<ClickHandler>,
    on_save: Option<ClickHandler>,
}

impl PhotoEditor {
    pub fn new(id: impl Into<ElementId>, title: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            hint: "Drag to position and use zoom controls to frame the crop.".into(),
            stage_px: PHOTO_STAGE_DEFAULT_PX,
            aspect: PhotoAspect::Circle,
            view: PhotoView::default(),
            ready: true,
            saving: false,
            on_zoom_in: None,
            on_zoom_out: None,
            on_cancel: None,
            on_save: None,
        }
    }

    pub fn aspect(mut self, aspect: PhotoAspect) -> Self {
        self.aspect = aspect;
        self
    }

    pub fn view(mut self, view: PhotoView) -> Self {
        self.view = view;
        self
    }

    pub fn stage_size(mut self, stage_px: f32) -> Self {
        self.stage_px = stage_px.clamp(180.0, 400.0);
        self
    }

    pub fn ready(mut self, ready: bool) -> Self {
        self.ready = ready;
        self
    }

    pub fn saving(mut self, saving: bool) -> Self {
        self.saving = saving;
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

    pub fn on_cancel(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_cancel = Some(Box::new(handler));
        self
    }

    pub fn on_save(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_save = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for PhotoEditor {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.noon().colors;
        let (crop_w, crop_h, crop_r) = self.aspect.crop_dimensions(self.stage_px);
        let zoom = self.view.zoom.clamp(1.0, PHOTO_MAX_ZOOM);
        let zoom_pct = (zoom * 100.0).round() as i32;
        let track_frac = ((zoom - 1.0) / (PHOTO_MAX_ZOOM - 1.0)).clamp(0.0, 1.0);

        let zout_id = ElementId::Name(format!("{}-zout", self.id).into());
        let zin_id = ElementId::Name(format!("{}-zin", self.id).into());
        let cancel_id = ElementId::Name(format!("{}-cancel", self.id).into());
        let save_id = ElementId::Name(format!("{}-save", self.id).into());

        let mut zoom_out = IconButton::new(zout_id, IconName::Minus)
            .size(28.0)
            .icon_size(15.0)
            .disabled(!self.ready || zoom <= 1.0 + 1e-3);
        if let Some(h) = self.on_zoom_out {
            zoom_out = zoom_out.on_click(move |e, w, cx| h(e, w, cx));
        }
        let mut zoom_in = IconButton::new(zin_id, IconName::Plus)
            .size(28.0)
            .icon_size(15.0)
            .disabled(!self.ready || zoom >= PHOTO_MAX_ZOOM - 1e-3);
        if let Some(h) = self.on_zoom_in {
            zoom_in = zoom_in.on_click(move |e, w, cx| h(e, w, cx));
        }

        let mut pct_el = div()
            .min_w(px(40.0))
            .text_right()
            .text_size(px(TypeScale::XS))
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.text_2)
            .child(format!("{zoom_pct}%"));
        pct_el.style().text.font_features = Some(tabular_nums());

        let stage = div()
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .size(px(self.stage_px))
            .rounded(px(Radius::LG))
            .bg(colors.tint)
            .border_1()
            .border_color(colors.border)
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(crop_w))
                    .h(px(crop_h))
                    .rounded(px(crop_r))
                    .border_1()
                    .border_color(colors.border_strong)
                    .bg(colors.surface_2)
                    .child(Icon::new(IconName::Camera).size(22.0).color(colors.text_3)),
            );

        let zoom_bar = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .w(px(self.stage_px))
            .child(zoom_out)
            .child(
                div()
                    .flex_1()
                    .h(px(4.0))
                    .rounded(px(Radius::FULL))
                    .bg(colors.surface_3)
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .w(relative(track_frac))
                            .rounded(px(Radius::FULL))
                            .bg(colors.accent),
                    ),
            )
            .child(zoom_in)
            .child(pct_el);

        let previews = div()
            .flex()
            .items_center()
            .gap(px(12.0))
            .w(px(self.stage_px))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(40.0))
                            .rounded(px(Radius::FULL))
                            .bg(colors.surface_3)
                            .border_1()
                            .border_color(colors.border)
                            .child(Icon::new(IconName::Image).size(16.0).color(colors.text_2)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(24.0))
                            .rounded(px(Radius::FULL))
                            .bg(colors.surface_3)
                            .border_1()
                            .border_color(colors.border)
                            .child(Icon::new(IconName::Image).size(12.0).color(colors.text_2)),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .child(self.hint),
            );

        let mut cancel_btn = Button::outline(cancel_id, "Cancel")
            .size(ButtonSize::Sm)
            .disabled(self.saving);
        if let Some(h) = self.on_cancel {
            cancel_btn = cancel_btn.on_click(move |e, w, cx| h(e, w, cx));
        }

        let mut save_btn = Button::primary(save_id, if self.saving { "Saving" } else { "Save" })
            .size(ButtonSize::Sm)
            .loading(self.saving)
            .disabled(!self.ready);
        if let Some(h) = self.on_save {
            save_btn = save_btn.on_click(move |e, w, cx| h(e, w, cx));
        }

        div()
            .id(self.id)
            .flex()
            .flex_col()
            .items_center()
            .gap(px(14.0))
            .p(px(16.0))
            .rounded(px(Radius::LG))
            .border_1()
            .border_color(colors.border)
            .bg(colors.surface)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .w(px(self.stage_px))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .text_size(px(TypeScale::MD))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors.text_1)
                            .child(Icon::new(IconName::Camera).size(16.0).color(colors.text_2))
                            .child(self.title),
                    )
                    .child(
                        div()
                            .text_size(px(TypeScale::XS))
                            .text_color(colors.text_3)
                            .child(self.aspect.label()),
                    ),
            )
            .child(stage)
            .child(zoom_bar)
            .child(previews)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .w(px(self.stage_px))
                    .pt(px(4.0))
                    .child(cancel_btn)
                    .child(save_btn),
            )
    }
}

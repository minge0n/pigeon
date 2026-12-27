use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use gpui::{AnyElement, ClickEvent, Context, Task, Window, div, prelude::*, px};
use noon::{
    Button, ButtonSize, Icon, IconButton, IconName, MotionDuration, MotionExt, NoonAppExt, Radius,
    Spinner, ToastTone, TypeScale,
};
use pigeon_core::email_ast::OriginalHtml;
use pigeon_core::model::MessageId;

use crate::bridge::MessageDetail;
use crate::preferences::Preferences;
use crate::reader::{format_message_time, newest_html_message, sender_name};
use crate::remote_sources::has_remote_images;
use crate::theme::ThemeMode;
use crate::webview::{
    InlineCidResource, SandboxedMessageDocument, WebViewSlotElement, declares_dark_mode,
};
use crate::workspace::{PigeonWorkspace, WorkspaceMode};

const PAGE_MARGIN: f32 = 12.0;
const PAGE_CORNER_COVER: f32 = 6.0;

/// Which copy of a message a document came from. The download of a body makes a better one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OriginalSource {
    message_id: MessageId,
    is_downloaded: bool,
}

impl OriginalSource {
    fn of(message: &MessageDetail) -> Self {
        Self {
            message_id: message.message.id,
            is_downloaded: message.message.raw_eml_relpath.is_some(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct OriginalDocument {
    source: OriginalSource,
    page: Arc<OriginalHtml>,
    is_dark_aware: bool,
    has_remote_images: bool,
    cid_resources: Arc<HashMap<String, InlineCidResource>>,
}

/// The message behind the Original HTML view. It is read from disk away from the main thread.
#[derive(Debug, Default)]
pub(crate) struct OriginalView {
    document: Option<OriginalDocument>,
    loading: Option<(OriginalSource, Task<()>)>,
}

impl OriginalView {
    pub(crate) fn document(&self, message_id: MessageId) -> Option<&OriginalDocument> {
        self.document
            .as_ref()
            .filter(|document| document.source.message_id == message_id)
    }
}

impl PigeonWorkspace {
    /// Reads the message that the Original HTML view shows, unless that already happened.
    pub(crate) fn load_original(&mut self, cx: &mut Context<Self>) {
        let detail = self.mail.detail.as_ref();
        let Some(message) = detail
            .and_then(newest_html_message)
            .filter(|_| self.reader.html_view)
        else {
            return;
        };
        let source = OriginalSource::of(message);
        let original = &self.reader.original;
        let is_loaded = original
            .document
            .as_ref()
            .is_some_and(|document| document.source == source);
        let is_loading = original
            .loading
            .as_ref()
            .is_some_and(|(loading, _)| *loading == source);
        if is_loaded || is_loading {
            return;
        }

        let backend = self.backend.clone();
        let cleaned = message.ast.sanitized_html.clone().unwrap_or_default();
        let read = cx.background_executor().spawn(async move {
            let html = backend
                .load_original_html(source.message_id)
                .unwrap_or(cleaned);
            let page = OriginalHtml::read(&html);
            OriginalDocument {
                source,
                has_remote_images: has_remote_images(&page),
                page: Arc::new(page),
                is_dark_aware: declares_dark_mode(&html),
                cid_resources: Arc::new(backend.load_message_cid_resources(source.message_id)),
            }
        });
        let show = cx.spawn(async move |this, cx| {
            let document = read.await;
            this.update(cx, |this, cx| {
                this.reader.original.document = Some(document);
                this.reader.original.loading = None;
                cx.notify();
            })
            .ok();
        });
        self.reader.original.loading = Some((source, show));
    }

    pub(crate) fn render_reader_html(
        &self,
        message: &MessageDetail,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let message_id = message.message.id;
        let tz = self.backend.display_timezone();
        let caption = format!(
            "Original HTML · {} · {}",
            sender_name(message),
            format_message_time(message.message.sent_at, Utc::now(), tz)
        );
        let original = self.reader.original.document(message_id);
        let has_remote_images = original.is_some_and(|document| document.has_remote_images);
        let document = original.map(|document| SandboxedMessageDocument {
            message_id,
            page: document.page.clone(),
            cid_resources: document.cid_resources.clone(),
            remote_images_allowed: self.reader.images.allows_remote(message_id),
            strips_link_tracking: Preferences::global(cx).strip_link_tracking,
            theme: ThemeMode::current(cx),
            is_dark_aware: document.is_dark_aware,
            chosen_page: self.reader.chosen_page,
        });
        let page = document.as_ref().map(|document| document.canvas().page);
        let content = match document {
            Some(document) => Self::render_page_frame(document, cx),
            None => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(Spinner::new().size(16.0))
                .fade_in("original-html-loading", MotionDuration::SETTLE)
                .into_any_element(),
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(if compact { 8.0 } else { 16.0 }))
                    .py(px(6.0))
                    .border_b_1()
                    .border_color(colors.border)
                    .child(Icon::new(IconName::Layout).size(14.0).color(colors.text_3))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(TypeScale::XS))
                            .text_color(colors.text_3)
                            .child(caption),
                    )
                    .children(page.map(|page| self.render_page_toggle(page, cx)))
                    .child(
                        Button::ghost("reader-html-back", "Back to reader")
                            .size(ButtonSize::Xs)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.toggle_html_view(window, cx)
                            })),
                    ),
            )
            .children(
                self.render_image_banner(message, has_remote_images, cx)
                    .map(|banner| {
                        div()
                            .flex_shrink_0()
                            .px(px(if compact { 8.0 } else { 16.0 }))
                            .py(px(8.0))
                            .border_b_1()
                            .border_color(colors.border)
                            .child(banner)
                    }),
            )
            .child(content)
            .into_any_element()
    }

    /// The message as a sheet of paper on the reader. The web view has square corners, so a frame in
    /// the color of the reader covers them.
    fn render_page_frame(document: SandboxedMessageDocument, cx: &Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        div()
            .flex_1()
            .min_h_0()
            .p(px(PAGE_MARGIN))
            .flex()
            .flex_col()
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(WebViewSlotElement::new(document))
                    .child(
                        div()
                            .absolute()
                            .inset(px(-PAGE_CORNER_COVER))
                            .rounded(px(Radius::MD + PAGE_CORNER_COVER))
                            .border(px(PAGE_CORNER_COVER))
                            .border_color(colors.bg),
                    )
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .rounded(px(Radius::MD))
                            .border_1()
                            .border_color(colors.border),
                    ),
            )
            .into_any_element()
    }

    fn render_page_toggle(&self, page: ThemeMode, cx: &mut Context<Self>) -> impl IntoElement {
        let (selector, icon, tooltip) = if page.is_dark() {
            ("reader-page-dark", IconName::Sun, "Show on a light page")
        } else {
            ("reader-page-light", IconName::Moon, "Show on a dark page")
        };
        let next = page.toggled(Preferences::global(cx).dark_style);
        div().debug_selector(move || selector.to_string()).child(
            IconButton::new("reader-page-toggle", icon)
                .size(24.0)
                .icon_size(14.0)
                .tooltip(tooltip)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.reader.chosen_page = Some(next);
                    cx.notify();
                })),
        )
    }

    pub(crate) fn toggle_html_view(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != WorkspaceMode::Mail {
            return;
        }
        let has_html = self
            .mail
            .detail
            .as_ref()
            .is_some_and(|detail| newest_html_message(detail).is_some());
        if !has_html {
            self.reader.html_view = false;
            self.push_toast(
                "This conversation has no original HTML",
                ToastTone::Default,
                false,
                cx,
            );
            return;
        }
        self.reader.html_view = !self.reader.html_view;
        self.load_original(cx);
        cx.notify();
    }
}

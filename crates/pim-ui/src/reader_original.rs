use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use gpui::{AnyElement, ClickEvent, Context, Task, Window, div, prelude::*, px};
use noon::{
    Button, ButtonSize, Icon, IconName, MotionDuration, MotionExt, NoonAppExt, Spinner, ToastTone,
    TypeScale,
};
use pim_core::email_ast::OriginalHtml;
use pim_core::model::MessageId;

use crate::bridge::MessageDetail;
use crate::reader::{format_message_time, newest_html_message, sender_name};
use crate::theme::ThemeMode;
use crate::webview::{InlineCidResource, SandboxedMessageDocument, WebViewSlotElement};
use crate::workspace::{PigeonWorkspace, WorkspaceMode};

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
            let html = backend.load_original_html(source.message_id);
            OriginalDocument {
                source,
                page: Arc::new(OriginalHtml::read(&html.unwrap_or(cleaned))),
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
        let content = match self.reader.original.document(message_id) {
            Some(document) => WebViewSlotElement::new(SandboxedMessageDocument {
                message_id,
                page: document.page.clone(),
                cid_resources: document.cid_resources.clone(),
                remote_images_allowed: self.reader.images.allows_remote(message_id),
                theme: ThemeMode::current(cx),
            })
            .into_any_element(),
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
                    .child(
                        Button::ghost("reader-html-back", "Back to reader")
                            .size(ButtonSize::Xs)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.toggle_html_view(window, cx)
                            })),
                    ),
            )
            .children(self.render_image_banner(message, cx).map(|banner| {
                div()
                    .flex_shrink_0()
                    .px(px(if compact { 8.0 } else { 16.0 }))
                    .py(px(8.0))
                    .border_b_1()
                    .border_color(colors.border)
                    .child(banner)
            }))
            .child(content)
            .into_any_element()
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

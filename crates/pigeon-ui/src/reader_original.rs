use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::future::{Either, select};
use gpui::{
    AnyElement, App, ClickEvent, Context, MouseButton, MouseDownEvent, SharedString, Task, Window,
    div, prelude::*, px, relative,
};
use noon::{
    Button, ButtonSize, IconButton, IconName, MotionDuration, MotionExt, NoonAppExt, Radius,
    Spinner, ToastTone, TypeScale,
};
use pigeon_core::email_ast::OriginalHtml;
use pigeon_core::model::MessageId;

use crate::bridge::{MessageDetail, ThreadDetail};
use crate::preferences::Preferences;
use crate::reader::{
    HeaderState, READING_COLUMN_MAX_WIDTH_PX, has_html, has_html_message, sender_name,
};
use crate::remote_sources::has_remote_images;
use crate::theme::ThemeMode;
use crate::webview::{
    InlineCidResource, SandboxedMessageDocument, WebViewSlotElement, declares_dark_mode,
};
use crate::workspace::{PigeonWorkspace, WorkspaceMode};

/// The room that a message without a margin of its own gets on the page, so both line up.
const PAGE_INSET: f32 = 20.0;
const HEADER_MAX_SHARE: f32 = 0.6;
const PAPER_MARGIN: f32 = 12.0;
const PAPER_CORNER_COVER: f32 = 6.0;
const LISTED_MESSAGES: usize = 3;
const MESSAGE_ROW_HEIGHT: f32 = 36.0;
const MESSAGE_LIST_MAX_HEIGHT: f32 = 216.0;
/// Inline images can still be on the server. The text does not wait longer than this for them.
const INLINE_IMAGE_PATIENCE: Duration = Duration::from_millis(300);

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

impl OriginalDocument {
    fn read(source: OriginalSource, html: &str) -> Self {
        let page = OriginalHtml::read(html);
        Self {
            source,
            has_remote_images: has_remote_images(&page),
            is_dark_aware: declares_dark_mode(&page),
            page: Arc::new(page),
            cid_resources: Arc::default(),
        }
    }

    fn names_inline_images(&self) -> bool {
        [&self.page.body, &self.page.css, &self.page.body_attributes]
            .iter()
            .any(|text| text.to_ascii_lowercase().contains("cid:"))
    }
}

/// The message on the page. It is read from disk away from the main thread.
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

    fn has(&self, source: OriginalSource) -> bool {
        let shown = self.document.as_ref().map(|document| document.source);
        let loading = self.loading.as_ref().map(|(source, _)| *source);
        shown == Some(source) || loading == Some(source)
    }
}

impl PigeonWorkspace {
    /// The message on the page: the one that was opened last, or else the newest.
    pub(crate) fn page_message<'a>(
        &self,
        detail: &'a ThreadDetail,
        cx: &App,
    ) -> Option<&'a MessageDetail> {
        let shown = self.shown_messages(detail, cx);
        let opened = self.reader.focused_message;
        shown
            .iter()
            .find(|message| Some(message.message.id) == opened)
            .or_else(|| shown.iter().max_by_key(|message| message.message.sent_at))
            .copied()
    }

    /// Reads the message on the page, unless that already happened.
    pub(crate) fn load_original(&mut self, cx: &mut Context<Self>) {
        let message = self
            .mail
            .detail
            .as_ref()
            .filter(|_| self.reader.html_view)
            .and_then(|detail| self.page_message(detail, cx))
            .filter(|message| has_html(message));
        let Some(message) = message else {
            return;
        };
        let source = OriginalSource::of(message);
        if self.reader.original.has(source) {
            return;
        }

        let backend = self.backend.clone();
        let cleaned = message.ast.sanitized_html.clone().unwrap_or_default();
        let read = cx.background_executor().spawn({
            let backend = backend.clone();
            async move {
                let html = backend
                    .load_original_html(source.message_id)
                    .unwrap_or(cleaned);
                OriginalDocument::read(source, &html)
            }
        });
        let show = cx.spawn(async move |this, cx| {
            let mut document = read.await;
            if document.names_inline_images() {
                let executor = cx.background_executor().clone();
                let images = executor
                    .spawn(async move { backend.load_message_cid_resources(source.message_id) });
                let images = match select(images, executor.timer(INLINE_IMAGE_PATIENCE)).await {
                    Either::Left((images, _)) => images,
                    Either::Right((_, images)) => {
                        let without_images = document.clone();
                        this.update(cx, |this, cx| {
                            this.reader.original.document = Some(without_images);
                            cx.notify();
                        })
                        .ok();
                        images.await
                    }
                };
                document.cid_resources = Arc::new(images);
            }
            this.update(cx, |this, cx| {
                this.reader.original.document = Some(document);
                this.reader.original.loading = None;
                cx.notify();
            })
            .ok();
        });
        self.reader.original.loading = Some((source, show));
    }

    /// One message in the design of its sender, below the same controls that every message has.
    pub(crate) fn render_reader_page(
        &self,
        detail: &ThreadDetail,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.reader.text.texts.clear();
        let colors = cx.noon().colors;
        let Some(message) = self.page_message(detail, cx) else {
            return div().flex_1().into_any_element();
        };
        let message_id = message.message.id;
        let original = self.reader.original.document(message_id);
        let has_remote_images = original.is_some_and(|document| document.has_remote_images);
        let content = if !has_html(message) {
            self.render_page_text(message, cx)
        } else if let Some(document) = original {
            self.render_page(document, cx)
        } else {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(Spinner::new().size(16.0))
                .fade_in("original-html-loading", MotionDuration::SETTLE)
                .into_any_element()
        };

        let invite = detail.correlated_invite.as_ref();
        let extras: Vec<AnyElement> = [
            invite.map(|invite| self.render_invite_card(invite, cx)),
            self.render_draft_button(message, cx),
            self.render_image_banner(message, has_remote_images, cx),
            self.render_attachments(detail, message_id, cx),
        ]
        .into_iter()
        .flatten()
        .collect();
        let header = div()
            .id(SharedString::from(format!(
                "reader-page-header-{message_id}"
            )))
            .debug_selector(|| "reader-page-header".to_string())
            .flex_shrink_0()
            .max_h(relative(HEADER_MAX_SHARE))
            .overflow_y_scroll()
            .border_b_1()
            .border_color(colors.border)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .px(px(PAGE_INSET))
                    .pt(px(14.0))
                    .child(self.render_subject(detail, true, cx))
                    .children(
                        self.render_thread_status(detail, cx)
                            .map(|status| div().pt(px(4.0)).child(status)),
                    )
                    .children(self.render_message_list(detail, message_id, cx))
                    .child(self.render_message_header(message, HeaderState::Alone, cx))
                    .when(!extras.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .gap(px(10.0))
                                .pb(px(12.0))
                                .children(extras),
                        )
                    }),
            );

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header)
            .child(content)
            .into_any_element()
    }

    /// The other messages of the conversation. A click puts one on the page.
    fn render_message_list(
        &self,
        detail: &ThreadDetail,
        open_message: MessageId,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let colors = cx.noon().colors;
        let mut others = self.shown_messages(detail, cx);
        others.retain(|message| message.message.id != open_message);
        if others.is_empty() {
            return None;
        }
        let earlier = others.len().saturating_sub(LISTED_MESSAGES);
        // A row that hides one message takes as much room as the message.
        let hidden = if self.reader.lists_every_message || earlier == 1 {
            0
        } else {
            earlier
        };
        let row = |id: SharedString| {
            div()
                .id(id)
                .role(gpui::Role::Button)
                .h(px(MESSAGE_ROW_HEIGHT))
                .flex_shrink_0()
                .flex()
                .items_center()
                .min_w_0()
                .px(px(10.0))
                .cursor_pointer()
                .hover(|style| style.bg(colors.surface_2))
        };

        let mut rows = Vec::new();
        if hidden > 0 {
            rows.push(
                row("earlier-messages".into())
                    .debug_selector(|| "earlier-messages".to_string())
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_2)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.reader.lists_every_message = true;
                        cx.notify();
                    }))
                    .child(format!("Show {hidden} earlier messages")),
            );
        }
        for (index, message) in others.into_iter().enumerate().skip(hidden) {
            let message_id = message.message.id;
            rows.push(
                row(format!("message-row-{message_id}").into())
                    .debug_selector(move || format!("message-row-{index}"))
                    .aria_label(format!("Open the message from {}", sender_name(message)))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            this.open_message_menu(message_id, event.position, window, cx)
                        }),
                    )
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.reader.focused_message = Some(message_id);
                        this.reader.text.clear();
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.render_closed_header(message, cx)),
                    ),
            );
        }
        let rows = rows.into_iter().enumerate().map(|(index, row)| {
            row.when(index > 0, |row| {
                row.border_t_1().border_color(colors.border)
            })
        });
        Some(
            div()
                .id("reader-message-list")
                .mt(px(10.0))
                .max_h(px(MESSAGE_LIST_MAX_HEIGHT))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .rounded(px(Radius::MD))
                .border_1()
                .border_color(colors.border)
                .children(rows)
                .into_any_element(),
        )
    }

    /// A message without HTML in a conversation that has some.
    fn render_page_text(&self, message: &MessageDetail, cx: &mut Context<Self>) -> AnyElement {
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(self.render_selection_layer(cx))
            .child(
                div()
                    .id(SharedString::from(format!(
                        "reader-page-text-{}",
                        message.message.id
                    )))
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.reader.text.scroll)
                    .child(
                        div()
                            .max_w(px(READING_COLUMN_MAX_WIDTH_PX))
                            .min_w_0()
                            .p(px(PAGE_INSET))
                            .child(self.render_message_text(message, cx)),
                    ),
            )
            .into_any_element()
    }

    /// The page has the color of the reader and fills it. In a dark theme the light one is a sheet
    /// of paper on it. The web view has square corners, so a frame in the color of the reader
    /// covers those of the sheet.
    fn render_page(&self, document: &OriginalDocument, cx: &Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let theme = ThemeMode::current(cx);
        let message_id = document.source.message_id;
        let is_paper = theme.is_dark() && self.reader.shows_light_page;
        let page = WebViewSlotElement::new(SandboxedMessageDocument {
            message_id,
            page: document.page.clone(),
            cid_resources: document.cid_resources.clone(),
            remote_images_allowed: self.reader.images.allows_remote(message_id),
            strips_link_tracking: Preferences::global(cx).strip_link_tracking,
            theme,
            is_dark_aware: document.is_dark_aware,
            chosen_page: is_paper.then_some(ThemeMode::Light),
        });
        let sheet = div()
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(page);
        if !is_paper {
            return sheet.into_any_element();
        }
        let sheet = sheet.child(
            div()
                .absolute()
                .inset(px(-PAPER_CORNER_COVER))
                .rounded(px(Radius::MD + PAPER_CORNER_COVER))
                .border(px(PAPER_CORNER_COVER))
                .border_color(colors.bg),
        );
        div()
            .flex_1()
            .min_h_0()
            .p(px(PAPER_MARGIN))
            .flex()
            .flex_col()
            .child(sheet)
            .into_any_element()
    }

    /// The switch between the two designs, and between light and dark colors in a dark theme.
    /// `None` for a conversation without HTML.
    pub(crate) fn render_view_controls(
        &self,
        detail: &ThreadDetail,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !has_html_message(detail) {
            return None;
        }
        let shows_page = self.reader.html_view;
        let has_two_pages = shows_page
            && ThemeMode::current(cx).is_dark()
            && self.page_message(detail, cx).is_some_and(has_html);
        let (label, hint) = if shows_page {
            ("Simplified", "Show simplified text")
        } else {
            ("HTML", "Show original HTML")
        };
        Some(
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(2.0))
                // The label ends where the text below it does.
                .mr(px(-ButtonSize::Xs.padding_x_px()))
                .children(has_two_pages.then(|| self.render_page_toggle(cx)))
                .child(
                    div()
                        .id("reader-view-tip")
                        .debug_selector(|| "reader-view".to_string())
                        .tooltip(move |_, cx| noon::tooltip_view(hint, Some("⇧⌘O".into()), cx))
                        .child(
                            Button::ghost("reader-view", label)
                                .size(ButtonSize::Xs)
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.toggle_html_view(window, cx)
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_page_toggle(&self, cx: &mut Context<Self>) -> AnyElement {
        let (selector, icon, hint) = if self.reader.shows_light_page {
            ("reader-page-light", IconName::Moon, "Adapt to dark mode")
        } else {
            (
                "reader-page-dark",
                IconName::Sun,
                "Show original light colors",
            )
        };
        div()
            .debug_selector(move || selector.to_string())
            .child(
                IconButton::new("reader-page-toggle", icon)
                    .size(24.0)
                    .icon_size(14.0)
                    .tooltip(hint)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.reader.shows_light_page = !this.reader.shows_light_page;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    pub(crate) fn toggle_html_view(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != WorkspaceMode::Mail {
            return;
        }
        if !self.mail.detail.as_ref().is_some_and(has_html_message) {
            self.push_toast(
                "This conversation has no original HTML",
                ToastTone::Default,
                false,
                cx,
            );
            return;
        }
        self.reader.html_view = !self.reader.html_view;
        if let Some(message_id) = self.reader.focused_message {
            self.reader.expand(message_id, None);
        }
        cx.notify();
    }
}

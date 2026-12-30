use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures::future::{Either, join_all, select};
use gpui::{
    AnyElement, App, BoxShadow, ClickEvent, Context, MouseButton, MouseDownEvent, SharedString,
    Task, Window, div, point, prelude::*, px, relative,
};
use noon::{
    AvatarSize, FontWeight, Icon, IconButton, IconName, MotionDuration, MotionExt, NoonAppExt,
    Radius, Spinner, ToastTone, TypeScale, tabular_nums,
};
use pigeon_core::email_ast::OriginalHtml;
use pigeon_core::model::MessageId;

use crate::actions::{OpenThread, QuickLookAttachment, ToggleOriginalHtml};
use crate::bridge::{MailUiBackend, MessageDetail, ThreadDetail};
use crate::chrome::{toolbar_button, toolbar_group};
use crate::conversation_page::{ConversationMessage, SandboxedConversation, html_from_blocks};
use crate::preferences::Preferences;
use crate::reader::envelope::MessageEnvelope;
use crate::reader::{
    HeaderState, READER_INSET_PX, READING_COLUMN_MAX_WIDTH_PX, format_message_time, has_html,
    has_html_message, sender_name,
};
use crate::reader_selection::{SelectionArea, TextSource, render_selection_layer};
use crate::remote_sources::has_remote_images;
use crate::shortcuts;
use crate::theme::ThemeMode;
use crate::webview::{
    InlineCidResource, SandboxedMessageDocument, SandboxedPage, WebViewSlotElement,
    declares_dark_mode, supports_embedded_webview,
};
use crate::workspace::{PigeonWorkspace, WorkspaceMode};

const HEADER_MAX_SHARE: f32 = 0.6;
/// The list of all messages may take more, because the user asked for it.
const HEADER_WITH_ALL_MESSAGES_MAX_SHARE: f32 = 0.7;
const VIEW_ICON_SIZE: f32 = 15.0;
const MESSAGE_ROW_HEIGHT: f32 = 36.0;
const MESSAGE_ROW_INSET: f32 = 10.0;
const MESSAGE_ROW_GAP: f32 = 10.0;
const MESSAGE_LIST_TOGGLE_HEIGHT: f32 = 28.0;
/// Half of the last row shows, so that a longer list looks like one that scrolls.
const LISTED_ROWS: f32 = 3.5;
const LISTED_ROWS_OF_ALL_MESSAGES: f32 = 12.5;
/// Inline images can still be on the server. The text does not wait longer than this for them.
const INLINE_IMAGE_PATIENCE: Duration = Duration::from_millis(300);

/// How many buttons the controls of the view may take. The ones of a dark theme count also while
/// they are hidden, so that the toolbar stays as it is.
pub(crate) fn view_control_slots(detail: &ThreadDetail, cx: &App) -> usize {
    let has_two_views = supports_embedded_webview() && has_html_message(detail);
    match (has_two_views, ThemeMode::current(cx).is_dark()) {
        (false, _) => 0,
        (true, false) => 1,
        (true, true) => 2,
    }
}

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
struct OriginalDocument {
    source: OriginalSource,
    page: Arc<OriginalHtml>,
    is_dark_aware: bool,
    has_remote_images: bool,
    cid_resources: Arc<HashMap<String, InlineCidResource>>,
    /// Whether the inline images arrived too.
    is_complete: bool,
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
            is_complete: false,
        }
    }

    fn names_inline_images(&self) -> bool {
        [&self.page.body, &self.page.css, &self.page.body_attributes]
            .iter()
            .any(|text| text.to_ascii_lowercase().contains("cid:"))
    }
}

/// A message that still has to be read from disk.
struct UnreadOriginal {
    source: OriginalSource,
    /// What the message says when its source is not on this Mac, or has no HTML.
    fallback: String,
    has_html: bool,
}

impl UnreadOriginal {
    fn of(message: &MessageDetail) -> Self {
        let has_html = has_html(message);
        let cleaned = message.ast.sanitized_html.clone().filter(|_| has_html);
        Self {
            source: OriginalSource::of(message),
            fallback: cleaned.unwrap_or_else(|| html_from_blocks(&message.ast.blocks)),
            has_html,
        }
    }

    fn read(self, backend: &dyn MailUiBackend) -> OriginalDocument {
        let html = self
            .has_html
            .then(|| backend.load_original_html(self.source.message_id))
            .flatten()
            .unwrap_or(self.fallback);
        OriginalDocument::read(self.source, &html)
    }
}

/// The messages of the open conversation as they were sent. They are read from disk away from the
/// main thread.
#[derive(Debug, Default)]
pub(crate) struct OriginalView {
    documents: HashMap<MessageId, OriginalDocument>,
    loading: Option<(Vec<OriginalSource>, Task<()>)>,
}

impl OriginalView {
    fn document(&self, message_id: MessageId) -> Option<&OriginalDocument> {
        self.documents.get(&message_id)
    }

    fn is_complete(&self, source: OriginalSource) -> bool {
        self.document(source.message_id)
            .is_some_and(|document| document.source == source && document.is_complete)
    }

    fn is_loading(&self, source: OriginalSource) -> bool {
        let loading = self.loading.as_ref();
        loading.is_some_and(|(sources, _)| sources.contains(&source))
    }

    fn show(&mut self, documents: Vec<OriginalDocument>) {
        self.documents.extend(
            documents
                .into_iter()
                .map(|document| (document.source.message_id, document)),
        );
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

    /// What the page shows: one message, or all of them.
    fn messages_on_page<'a>(&self, detail: &'a ThreadDetail, cx: &App) -> Vec<&'a MessageDetail> {
        if self.reader.expands_all {
            self.shown_messages(detail, cx)
        } else {
            self.page_message(detail, cx).into_iter().collect()
        }
    }

    /// Reads the messages on the page, unless that already happened.
    pub(crate) fn load_original(&mut self, cx: &mut Context<Self>) {
        let detail = self.mail.detail.as_ref();
        let Some(detail) = detail.filter(|it| self.reader.html_view && has_html_message(it)) else {
            return;
        };
        let original = &self.reader.original;
        let missing: Vec<&MessageDetail> = self
            .messages_on_page(detail, cx)
            .into_iter()
            .filter(|message| self.reader.expands_all || has_html(message))
            .filter(|message| !original.is_complete(OriginalSource::of(message)))
            .collect();
        let is_waited_for =
            |message: &&MessageDetail| original.is_loading(OriginalSource::of(message));
        if missing.iter().all(is_waited_for) {
            return;
        }

        let sources = missing.iter().map(|it| OriginalSource::of(it)).collect();
        let unread: Vec<UnreadOriginal> = missing.into_iter().map(UnreadOriginal::of).collect();
        let backend = self.backend.clone();
        let read = cx.background_executor().spawn({
            let backend = backend.clone();
            async move {
                let documents = unread.into_iter().map(|it| it.read(backend.as_ref()));
                documents.collect::<Vec<_>>()
            }
        });
        let show = cx.spawn(async move |this, cx| {
            let mut documents = read.await;
            let executor = cx.background_executor().clone();
            let with_images = documents.iter().filter(|it| it.names_inline_images());
            let images = join_all(with_images.map(|document| {
                let (backend, id) = (backend.clone(), document.source.message_id);
                executor.spawn(async move { (id, backend.load_message_cid_resources(id)) })
            }));
            let images = match select(images, executor.timer(INLINE_IMAGE_PATIENCE)).await {
                Either::Left((images, _)) => images,
                Either::Right((_, images)) => {
                    let without_images = documents.clone();
                    this.update(cx, |this, cx| {
                        this.reader.original.show(without_images);
                        cx.notify();
                    })
                    .ok();
                    images.await
                }
            };
            let mut images: HashMap<_, _> = images.into_iter().collect();
            for document in &mut documents {
                if let Some(images) = images.remove(&document.source.message_id) {
                    document.cid_resources = Arc::new(images);
                }
                document.is_complete = true;
            }
            this.update(cx, |this, cx| {
                this.reader.original.show(documents);
                this.reader.original.loading = None;
                cx.notify();
            })
            .ok();
        });
        self.reader.original.loading = Some((sources, show));
    }

    /// The web page for what is open. `None` while it is read, and for a message without HTML.
    pub(crate) fn sandboxed_page(&self, detail: &ThreadDetail, cx: &App) -> Option<SandboxedPage> {
        let theme = ThemeMode::current(cx);
        let chosen_page =
            (theme.is_dark() && self.reader.shows_light_page).then_some(ThemeMode::Light);
        let strips_link_tracking = Preferences::global(cx).strip_link_tracking;
        if !self.reader.expands_all {
            let message_id = self.page_message(detail, cx)?.message.id;
            let document = self.reader.original.document(message_id)?;
            return Some(SandboxedPage::from(SandboxedMessageDocument {
                message_id,
                page: document.page.clone(),
                cid_resources: document.cid_resources.clone(),
                remote_images_allowed: self.reader.images.allows_remote(message_id),
                strips_link_tracking,
                theme,
                is_dark_aware: document.is_dark_aware,
                chosen_page,
            }));
        }
        let (now, tz) = (Utc::now(), self.backend.display_timezone());
        let shown = self.shown_messages(detail, cx);
        let envelopes = shown.iter().map(|it| MessageEnvelope::of(&it.message, tz));
        let envelopes = envelopes.collect();
        let messages = shown.into_iter().map(|message| {
            let message_id = message.message.id;
            let document = self.reader.original.document(message_id)?;
            Some(ConversationMessage {
                message_id,
                sender: sender_name(message),
                sent_at: format_message_time(message.message.sent_at, now, tz),
                page: document.page.clone(),
                cid_resources: document.cid_resources.clone(),
                remote_images_allowed: self.reader.images.allows_remote(message_id),
                is_dark_aware: document.is_dark_aware,
            })
        });
        Some(SandboxedPage::from(SandboxedConversation {
            messages: messages.collect::<Option<Vec<_>>>()?,
            envelopes,
            strips_link_tracking,
            theme,
            chosen_page,
        }))
    }

    /// Mail in the design of its sender, below the same controls that every message has.
    pub(crate) fn render_reader_page(
        &self,
        detail: &ThreadDetail,
        page: Option<SandboxedPage>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.reader.text.texts.clear();
        let colors = cx.noon().colors;
        let on_page = self.messages_on_page(detail, cx);
        let Some(first) = on_page.first().copied() else {
            return div().flex_1().into_any_element();
        };
        let expands_all = self.reader.expands_all;
        let content = if let Some(page) = page {
            self.render_page(page)
        } else if !expands_all && !has_html(first) {
            self.render_page_text(first, cx)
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

        let with_remote_images: Vec<&MessageDetail> = on_page
            .iter()
            .copied()
            .filter(|message| {
                let document = self.reader.original.document(message.message.id);
                document.is_some_and(|document| document.has_remote_images)
            })
            .collect();
        let invite = detail.correlated_invite.as_ref();
        let draft = on_page.iter().find(|message| message.message.is_draft);
        let attachments = on_page
            .iter()
            .filter_map(|message| self.render_attachments(detail, message.message.id, cx));
        let attachments: Vec<AnyElement> = attachments.collect();
        let extras: Vec<AnyElement> = [
            self.render_conversation_summary(detail, cx),
            invite.map(|invite| self.render_invite_card(invite, cx)),
            draft.and_then(|message| self.render_draft_button(message, cx)),
            self.render_image_banner(&with_remote_images, cx),
        ]
        .into_iter()
        .flatten()
        .chain(attachments)
        .collect();
        let inset = || div().flex_shrink_0().min_w_0().px(px(READER_INSET_PX));
        let message_list = (!expands_all)
            .then(|| self.render_message_list(detail, first.message.id, cx))
            .flatten();
        let message_header = (!expands_all)
            .then(|| inset().child(self.render_message_header(first, HeaderState::Alone, cx)));
        let extras = (!extras.is_empty()).then(|| {
            inset()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .when(expands_all, |el| el.pt(px(12.0)))
                .children(extras)
        });
        let ends_with_message = message_header.is_some() && extras.is_none();
        let max_share = if self.reader.lists_all_messages && !expands_all {
            HEADER_WITH_ALL_MESSAGES_MAX_SHARE
        } else {
            HEADER_MAX_SHARE
        };
        let header = div()
            .id("reader-page-header")
            .debug_selector(|| "reader-page-header".to_string())
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.reader.page_header)
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(colors.border)
            .when(!ends_with_message, |el| el.pb(px(12.0)))
            .child(
                div()
                    .flex_shrink_0()
                    .child(self.render_conversation_header(detail, cx)),
            )
            .children(message_list)
            .children(message_header)
            .children(extras);
        let area = SelectionArea {
            scroll: self.reader.page_header.clone(),
            holds: |source| source == TextSource::Summary,
        };
        let header = div()
            .relative()
            .flex_shrink_0()
            .max_h(relative(max_share))
            .flex()
            .flex_col()
            .child(render_selection_layer(area, cx))
            .child(header);

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header)
            .child(content)
            .into_any_element()
    }

    /// Every message of the conversation in order. A click puts one on the page, and the one that
    /// is there stands out.
    fn render_message_list(
        &self,
        detail: &ThreadDetail,
        open_message: MessageId,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let colors = cx.noon().colors;
        let messages = self.shown_messages(detail, cx);
        let count = messages.len();
        if count < 2 {
            return None;
        }
        let toggle =
            (count as f32 > LISTED_ROWS).then(|| self.render_message_list_toggle(count, cx));
        let last = count - 1;
        let corner = px(Radius::MD - 1.0);
        // The list clips what is outside of a row, and the ring with it.
        let focus_ring = BoxShadow::new(px(0.0), px(0.0), colors.ring_color)
            .spread_radius(px(2.0))
            .inset();
        let rows =
            messages.into_iter().enumerate().map(|(index, message)| {
                let message_id = message.message.id;
                let is_open = message_id == open_message;
                let note = if is_open {
                    colors.text_2
                } else {
                    colors.text_3
                };
                div()
                    .id(SharedString::from(format!("message-row-{message_id}")))
                    .debug_selector(move || format!("message-row-{index}"))
                    .when_some(self.reader.message_rows.get(index), |row, (_, focus)| {
                        row.track_focus(focus)
                    })
                    .focus_visible({
                        let focus_ring = focus_ring.clone();
                        move |style| style.shadow(vec![focus_ring])
                    })
                    .role(gpui::Role::Button)
                    .aria_label(format!("Open the message from {}", sender_name(message)))
                    .aria_selected(is_open)
                    .h(px(MESSAGE_ROW_HEIGHT))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .px(px(MESSAGE_ROW_INSET))
                    .cursor_pointer()
                    .when(index == 0, |row| row.rounded_t(corner))
                    .when(index == last && toggle.is_none(), |row| {
                        row.rounded_b(corner)
                    })
                    .when(index > 0, |row| {
                        row.border_t_1().border_color(colors.border)
                    })
                    .map(|row| {
                        if is_open {
                            row.bg(colors.row_open).font_weight(FontWeight::MEDIUM)
                        } else {
                            row.hover(|style| style.bg(colors.tint))
                        }
                    })
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            this.open_message_menu(message_id, event.position, window, cx)
                        }),
                    )
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.put_on_page(message_id, cx)
                    }))
                    // Enter and Space mean something else in the rest of the window.
                    .on_action(cx.listener(move |this, _: &OpenThread, _, cx| {
                        this.put_on_page(message_id, cx)
                    }))
                    .on_action(cx.listener(move |this, _: &QuickLookAttachment, _, cx| {
                        this.put_on_page(message_id, cx)
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.render_closed_header(message, note, None, cx)),
                    )
                    .when(is_open, |row| {
                        row.child(
                            div()
                                .debug_selector(move || format!("open-message-row-{index}"))
                                .size_0(),
                        )
                    })
            });
        let max_rows = if self.reader.lists_all_messages {
            LISTED_ROWS_OF_ALL_MESSAGES
        } else {
            LISTED_ROWS
        };
        let toggle_height = toggle.as_ref().map_or(0.0, |_| MESSAGE_LIST_TOGGLE_HEIGHT);
        let min_height = LISTED_ROWS.min(count as f32) * MESSAGE_ROW_HEIGHT + toggle_height + 2.0;
        // The border is not part of what scrolls, or the last row would not scroll into view.
        Some(
            div()
                .debug_selector(|| "reader-message-list".to_string())
                .min_h(px(min_height))
                .mt(px(10.0))
                .mx(px(READER_INSET_PX))
                .rounded(px(Radius::MD))
                .border_1()
                .border_color(colors.border)
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(
                    div()
                        .id("reader-message-list")
                        .max_h(px(max_rows * MESSAGE_ROW_HEIGHT))
                        .overflow_y_scroll()
                        .track_scroll(&self.reader.message_list)
                        .flex()
                        .flex_col()
                        .children(rows),
                )
                .children(toggle)
                .into_any_element(),
        )
    }

    /// Goes below the rows and lines up with their pictures and names.
    fn render_message_list_toggle(&self, count: usize, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let lists_all = self.reader.lists_all_messages;
        let (icon, label) = if lists_all {
            (IconName::ChevronUp, "Show fewer".to_string())
        } else {
            (IconName::ChevronDown, format!("Show all {count} messages"))
        };
        let focus_ring = BoxShadow::new(px(0.0), px(0.0), colors.ring_color)
            .spread_radius(px(2.0))
            .inset();
        div()
            .id("toggle-message-list")
            .debug_selector(|| "toggle-message-list".to_string())
            .role(gpui::Role::Button)
            .aria_label(label.clone())
            .aria_expanded(lists_all)
            .tab_index(0)
            .focus_visible(move |style| style.shadow(vec![focus_ring]))
            .h(px(MESSAGE_LIST_TOGGLE_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(MESSAGE_ROW_GAP))
            .px(px(MESSAGE_ROW_INSET))
            .rounded_b(px(Radius::MD - 1.0))
            .border_t_1()
            .border_color(colors.border)
            .text_size(px(TypeScale::XS))
            .font_weight(FontWeight::MEDIUM)
            .font_features(tabular_nums())
            .text_color(colors.text_2)
            .cursor_pointer()
            .hover(|style| style.bg(colors.tint).text_color(colors.text_1))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_message_list(cx)))
            // Enter and Space mean something else in the rest of the window.
            .on_action(cx.listener(|this, _: &OpenThread, _, cx| this.toggle_message_list(cx)))
            .on_action(
                cx.listener(|this, _: &QuickLookAttachment, _, cx| this.toggle_message_list(cx)),
            )
            .child(
                div()
                    .w(px(AvatarSize::Sm.size_px()))
                    .flex()
                    .justify_center()
                    .child(Icon::new(icon).size(14.0).color(colors.text_3)),
            )
            .child(label)
            .into_any_element()
    }

    fn toggle_message_list(&mut self, cx: &mut Context<Self>) {
        self.reader.lists_all_messages = !self.reader.lists_all_messages;
        // Its row can be outside of the new height, and comes back into view.
        self.reader.listed_message = None;
        cx.notify();
    }

    pub(crate) fn show_focused_message_row(&self, window: &Window) {
        let mut rows = self.reader.message_rows.iter();
        if let Some(index) = rows.position(|(_, focus)| focus.is_focused(window)) {
            self.reader.message_list.scroll_to_item(index);
        }
    }

    pub(crate) fn put_on_page(&mut self, message_id: MessageId, cx: &mut Context<Self>) {
        self.reader.focused_message = Some(message_id);
        self.reader.text.clear();
        cx.notify();
    }

    /// Brings the row of the open message into view when another message was opened.
    pub(crate) fn follow_open_message(&mut self, cx: &App) {
        let Some(detail) = self.mail.detail.as_ref() else {
            return;
        };
        let known = &self.reader.message_rows;
        let rows = self.shown_messages(detail, cx).into_iter().map(|message| {
            let id = message.message.id;
            let row = known.iter().find(|(known, _)| *known == id);
            row.cloned()
                .unwrap_or_else(|| (id, cx.focus_handle().tab_stop(true)))
        });
        self.reader.message_rows = rows.collect();
        let open = self
            .page_message(detail, cx)
            .map(|message| message.message.id);
        if self.reader.listed_message == open {
            return;
        }
        if self.reader.listed_message.is_some() {
            self.reader.page_header.set_offset(point(px(0.0), px(0.0)));
        }
        let messages = self.shown_messages(detail, cx);
        let index = messages.iter().position(|it| Some(it.message.id) == open);
        self.reader.listed_message = open;
        if let Some(index) = index {
            self.reader.message_list.scroll_to_item(index);
        }
    }

    /// A message without HTML in a conversation that has some.
    fn render_page_text(&self, message: &MessageDetail, cx: &mut Context<Self>) -> AnyElement {
        let area = SelectionArea {
            scroll: self.reader.text.scroll.clone(),
            holds: |source| matches!(source, TextSource::Message(_)),
        };
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(render_selection_layer(area, cx))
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
                            .p(px(READER_INSET_PX))
                            .child(self.render_message_text(message, cx)),
                    ),
            )
            .into_any_element()
    }

    /// The page fills the reader in every color, so nothing moves when the color changes.
    fn render_page(&self, page: SandboxedPage) -> AnyElement {
        div()
            .debug_selector(|| "reader-page".to_string())
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(WebViewSlotElement::new(page))
            .into_any_element()
    }

    /// The switches for the original light colors in a dark theme, and for the simplified view.
    /// `None` for a conversation without HTML, and where only the simplified view exists.
    pub(crate) fn render_view_controls(
        &self,
        detail: &ThreadDetail,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !supports_embedded_webview() || !has_html_message(detail) {
            return None;
        }
        let shows_page = self.reader.html_view;
        let has_two_pages = shows_page
            && ThemeMode::current(cx).is_dark()
            && (self.reader.expands_all || self.page_message(detail, cx).is_some_and(has_html));
        let light_page = has_two_pages.then(|| {
            let shows_light_page = self.reader.shows_light_page;
            let state = if shows_light_page { "light" } else { "dark" };
            let button = toolbar_button("reader-page-toggle", IconName::Sun)
                .icon_size(VIEW_ICON_SIZE)
                .active(shows_light_page)
                .tooltip("Original colors")
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.reader.shows_light_page = !this.reader.shows_light_page;
                    cx.notify();
                }));
            div()
                .debug_selector(move || format!("reader-page-{state}"))
                .child(button)
        });
        let simplified = toolbar_button("reader-view", IconName::FileText)
            .icon_size(VIEW_ICON_SIZE)
            .active(!shows_page)
            .tooltip("Simplified view")
            .when_some(
                shortcuts::hint(&ToggleOriginalHtml, cx),
                IconButton::shortcut,
            )
            .on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.toggle_html_view(window, cx)),
            );
        Some(
            toolbar_group()
                .children(light_page)
                .child(
                    div()
                        .debug_selector(|| "reader-view".to_string())
                        .child(simplified),
                )
                .into_any_element(),
        )
    }

    pub(crate) fn toggle_html_view(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != WorkspaceMode::Mail {
            return;
        }
        if !self.mail.detail.as_ref().is_some_and(has_html_message) {
            self.push_toast(
                "This conversation has no original view",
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

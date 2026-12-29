use chrono::Utc;
use gpui::{
    Anchor, AnyElement, App, ClickEvent, Context, SharedString, Window, anchored, canvas, deferred,
    div, point, prelude::*, px,
};
use noon::{
    Button, ButtonSize, FileName, FontWeight, IconButton, IconName, MotionDuration, MotionExt,
    NoonAppExt, OVERLAY_RISE_PX, PopoverSurface, Radius, ToastTone, TypeScale, tabular_nums,
};
use pigeon_core::model::{AttachmentMeta, MessageId};

use crate::actions::{
    CTX_POPOVER, ConfirmItem, OpenThread, QuickLookAttachment, SelectNextItem, SelectPrevItem,
};
use crate::attachment_files::human_size;
use crate::bridge::{MessageDetail, ThreadDetail};
use crate::reader::{
    format_message_time, has_html_message, newest_message_id, previewable_attachments, sender_name,
};
use crate::webview::WindowWebViewRegistry;
use crate::workspace::{Overlay, PigeonWorkspace};

const PANEL_WIDTH_PX: f32 = 420.0;
const PANEL_PADDING_PX: f32 = 6.0;
const PANEL_GAP_PX: f32 = 6.0;
const PANEL_LAYER: usize = 61;
const ROW_INSET_PX: f32 = 10.0;
const FILE_LIST_MAX_HEIGHT_PX: f32 = 340.0;
const ROW_BUTTON_SIZE_PX: f32 = 26.0;
const ROW_ICON_SIZE_PX: f32 = 14.0;
/// Centers the button on the line of names next to it, which is not as high.
const BUTTON_OVERHANG_PX: f32 = 2.0;

/// The open list of the files in a conversation.
#[derive(Debug, Default)]
pub(crate) struct AttachmentPanel {
    /// The row that the arrow keys reached.
    highlighted: Option<usize>,
}

fn count_label(count: usize) -> String {
    match count {
        1 => "1 Attachment".to_string(),
        count => format!("{count} Attachments"),
    }
}

impl PigeonWorkspace {
    /// The files of every message in the order of the conversation. Pictures in the text are not
    /// files of their own.
    fn conversation_files<'a>(
        &self,
        detail: &'a ThreadDetail,
        cx: &App,
    ) -> Vec<(&'a AttachmentMeta, &'a MessageDetail)> {
        let messages = self.shown_messages(detail, cx).into_iter();
        messages
            .flat_map(|message| {
                previewable_attachments(detail)
                    .filter(|file| file.message_id == message.message.id)
                    .map(move |file| (file, message))
            })
            .collect()
    }

    pub(crate) fn show_attachments(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_multi_selecting() {
            return;
        }
        let detail = self.mail.detail.as_ref();
        if detail.is_none_or(|detail| self.conversation_files(detail, cx).is_empty()) {
            self.push_toast(
                "No attachments in this conversation",
                ToastTone::Default,
                false,
                cx,
            );
            return;
        }
        self.overlay = Some(Overlay::Attachments(AttachmentPanel::default()));
        self.focus_primary(window, cx);
        cx.notify();
    }

    /// Closes the list when another conversation opened below it, or its last file is gone.
    pub(crate) fn drop_stale_attachment_panel(&mut self, is_new_thread: bool, cx: &App) {
        if !matches!(self.overlay, Some(Overlay::Attachments(_))) {
            return;
        }
        let detail = self.mail.detail.as_ref();
        if is_new_thread
            || detail.is_none_or(|detail| self.conversation_files(detail, cx).is_empty())
        {
            self.overlay = None;
        }
    }

    /// Goes next to the names in the header. A single message on a page already has its files
    /// there, so only the place for the list is left.
    pub(crate) fn render_attachments_button(
        &self,
        detail: &ThreadDetail,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let count = self.conversation_files(detail, cx).len();
        if count == 0 {
            return None;
        }
        let shows_page = self.reader.html_view && has_html_message(detail);
        let has_button = self.shown_messages(detail, cx).len() > 1 || !shows_page;
        let button =
            has_button.then(|| {
                let label = count_label(count);
                let selector = label.clone();
                div()
                    .debug_selector(|| "conversation-attachments".to_string())
                    // Enter and Space mean something else in the rest of the window.
                    .on_action(cx.listener(|this, _: &OpenThread, window, cx| {
                        this.show_attachments(window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &QuickLookAttachment, window, cx| {
                        this.show_attachments(window, cx)
                    }))
                    .child(
                        div().debug_selector(move || selector).child(
                            Button::outline("conversation-attachments", label)
                                .size(ButtonSize::Xs)
                                .leading_icon(IconName::Paperclip)
                                .tab_stop(true)
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.show_attachments(window, cx)
                                })),
                        ),
                    )
            });
        let place = self.reader.attachments_place.clone();
        let probe = canvas(move |bounds, _, _| place.set(bounds), |_, (), _, _| {});
        Some(
            div()
                .relative()
                .flex_shrink_0()
                .my(px(-BUTTON_OVERHANG_PX))
                .children(button)
                .child(probe.absolute().inset_0())
                .into_any_element(),
        )
    }

    fn move_attachment_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        let detail = self.mail.detail.as_ref();
        let count = detail.map_or(0, |detail| self.conversation_files(detail, cx).len());
        let (Some(Overlay::Attachments(panel)), Some(last)) =
            (&mut self.overlay, count.checked_sub(1))
        else {
            return;
        };
        let next = match panel.highlighted {
            Some(index) => index.saturating_add_signed(delta).min(last),
            None if delta < 0 => last,
            None => 0,
        };
        panel.highlighted = Some(next);
        self.reader.attachment_list.scroll_to_item(next);
        cx.notify();
    }

    fn preview_highlighted_attachment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Overlay::Attachments(panel)) = &self.overlay else {
            return;
        };
        let highlighted = panel.highlighted;
        let file = self.mail.detail.as_ref().and_then(|detail| {
            let files = self.conversation_files(detail, cx);
            files.get(highlighted?).map(|(file, _)| file.id)
        });
        if let Some(attachment_id) = file {
            self.preview_attachment(attachment_id, window, cx);
        }
    }

    fn save_conversation_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(detail) = self.mail.detail.as_ref() else {
            return;
        };
        let files = self.conversation_files(detail, cx);
        let files = files.into_iter().map(|(file, _)| file.clone()).collect();
        self.save_attachments(files, window, cx);
    }

    /// Opens a message of the conversation and brings it into view.
    fn jump_to_message(
        &mut self,
        message_id: MessageId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_overlay(window, cx);
        let Some(detail) = self.mail.detail.as_ref() else {
            return;
        };
        if !self.reader.html_view || !has_html_message(detail) {
            let newest = newest_message_id(detail);
            self.reader.expand(message_id, newest);
            self.reader.scroll_target.set(Some(message_id));
        } else if self.reader.expands_all {
            let messages = self.shown_messages(detail, cx);
            let index = messages.iter().position(|it| it.message.id == message_id);
            let page = WindowWebViewRegistry::slot_for_window(window.window_handle(), cx);
            if let (Some(index), Some(page)) = (index, page) {
                page.read(cx).scroll_to_message(index);
            }
        }
        self.put_on_page(message_id, cx);
    }

    pub(crate) fn render_attachment_panel(
        &self,
        panel: &AttachmentPanel,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let detail = self.mail.detail.as_ref()?;
        let colors = cx.noon().colors;
        let files = self.conversation_files(detail, cx);
        let can_jump = self.shown_messages(detail, cx).len() > 1;
        let save_all = (files.len() > 1).then(|| {
            div()
                .debug_selector(|| "save-all-attachments".to_string())
                .child(
                    Button::ghost("save-all-attachments", "Save All…")
                        .size(ButtonSize::Xs)
                        .leading_icon(IconName::Download)
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.save_conversation_files(window, cx)
                        })),
                )
        });
        let rows: Vec<AnyElement> = files
            .into_iter()
            .enumerate()
            .map(|(index, (file, message))| {
                let is_highlighted = panel.highlighted == Some(index);
                self.render_attachment_row(index, file, message, is_highlighted, can_jump, cx)
            })
            .collect();
        let title = div()
            .flex_1()
            .text_size(px(TypeScale::XS))
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.text_3)
            .child("Attachments");
        let surface = PopoverSurface::new()
            .width(PANEL_WIDTH_PX)
            .padding(PANEL_PADDING_PX)
            .child(
                div()
                    .flex_shrink_0()
                    .h(px(ButtonSize::Xs.height_px()))
                    .mb(px(4.0))
                    .pl(px(ROW_INSET_PX))
                    .flex()
                    .items_center()
                    .child(title)
                    .children(save_all),
            )
            .child(
                div()
                    .id("conversation-attachment-list")
                    .max_h(px(FILE_LIST_MAX_HEIGHT_PX))
                    .overflow_y_scroll()
                    .track_scroll(&self.reader.attachment_list)
                    .flex()
                    .flex_col()
                    .children(rows),
            );
        let place = self.reader.attachments_place.get();
        let content = div()
            .debug_selector(|| "conversation-attachments-panel".to_string())
            .occlude()
            .child(surface)
            .rise_in(
                "conversation-attachments-in",
                OVERLAY_RISE_PX,
                MotionDuration::OVERLAY,
            );
        let panel = deferred(
            anchored()
                .anchor(Anchor::TopRight)
                .position(place.bottom_right() + point(px(0.0), px(PANEL_GAP_PX)))
                .snap_to_window_with_margin(px(8.0))
                .child(content),
        )
        .with_priority(PANEL_LAYER);
        Some(
            div()
                .track_focus(&self.overlay_focus)
                .child(
                    div()
                        .key_context(CTX_POPOVER)
                        .track_focus(&self.popover_focus)
                        .on_action(cx.listener(|this, _: &SelectPrevItem, _, cx| {
                            this.move_attachment_highlight(-1, cx)
                        }))
                        .on_action(cx.listener(|this, _: &SelectNextItem, _, cx| {
                            this.move_attachment_highlight(1, cx)
                        }))
                        .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| {
                            this.preview_highlighted_attachment(window, cx)
                        }))
                        .child(self.render_popover_scrim(window, cx))
                        .child(panel),
                )
                .into_any_element(),
        )
    }

    /// The file, and below it who sent it and when, which tells two versions apart.
    fn render_attachment_row(
        &self,
        index: usize,
        file: &AttachmentMeta,
        message: &MessageDetail,
        is_highlighted: bool,
        can_jump: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let (attachment_id, message_id) = (file.id, file.message_id);
        let availability = self.availability(file);
        let is_downloading = availability.is_downloading();
        let sender = sender_name(message);
        let tz = self.backend.display_timezone();
        let sent_at = format_message_time(message.message.sent_at, Utc::now(), tz);
        let source = format!("{sender}, {sent_at}");
        let label = format!("{}, {source}, {}", file.filename, availability.label());
        let tooltip = format!("{}\n{}", file.filename, availability.hint());
        let row_button = |id: &str, icon, hint: &'static str| {
            IconButton::new(SharedString::from(format!("{id}-{attachment_id}")), icon)
                .size(ROW_BUTTON_SIZE_PX)
                .icon_size(ROW_ICON_SIZE_PX)
                .tooltip(hint)
        };
        let jump = can_jump.then(|| {
            div()
                .debug_selector(move || format!("jump-to-message-{index}"))
                .child(
                    row_button("jump-to-message", IconName::Mail, "Jump to message").on_click(
                        cx.listener(move |this, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            this.jump_to_message(message_id, window, cx)
                        }),
                    ),
                )
        });
        let saved = file.clone();
        let save = div()
            .debug_selector(move || format!("save-conversation-attachment-{index}"))
            .child(
                row_button("save-attachment", IconName::Download, "Save as…")
                    .disabled(is_downloading)
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.save_attachment(&saved, window, cx)
                    })),
            );
        let name = div()
            .flex()
            .items_baseline()
            .gap(px(8.0))
            .min_w_0()
            .child(
                div()
                    .min_w_0()
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.text_1)
                    .child(FileName::new(file.filename.clone())),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .font_features(tabular_nums())
                    .child(human_size(file.byte_size)),
            );
        let origin = div()
            .debug_selector(move || source)
            .flex()
            .gap(px(8.0))
            .min_w_0()
            .text_size(px(TypeScale::XS))
            .text_color(colors.text_3)
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(colors.text_2)
                    .child(sender),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .font_features(tabular_nums())
                    .child(sent_at),
            );
        div()
            .id(SharedString::from(format!(
                "conversation-attachment-{attachment_id}"
            )))
            .debug_selector(move || format!("conversation-attachment-{index}"))
            .role(gpui::Role::Button)
            .aria_label(label)
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(10.0))
            .min_w_0()
            .pl(px(ROW_INSET_PX))
            .pr(px(4.0))
            .py(px(6.0))
            .rounded(px(Radius::SM))
            .when(is_highlighted, |el| el.bg(colors.surface_2))
            .tooltip(move |_, cx| noon::tooltip_view(tooltip.clone(), None, cx))
            .when(!is_downloading, |el| {
                el.cursor_pointer()
                    .hover(|style| style.bg(colors.surface_2))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.preview_attachment(attachment_id, window, cx)
                    }))
            })
            .child(self.render_availability(attachment_id, availability, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(name)
                    .child(origin),
            )
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .gap(px(2.0))
                    .children(jump)
                    .child(save),
            )
            .into_any_element()
    }
}

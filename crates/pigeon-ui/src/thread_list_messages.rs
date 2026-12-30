use chrono::Utc;
use gpui::{
    AnyElement, App, ClickEvent, Context, MouseButton, MouseDownEvent, Role, SharedString, Window,
    div, point, prelude::*, px,
};
use noon::{
    FontWeight, Icon, IconName, MotionExt, NoonAppExt, Radius, ToastTone, TypeScale, tabular_nums,
};
use pigeon_core::model::{MessageId, ThreadId};

use crate::bridge::MessageSummary;
use crate::reader::sender_label;
use crate::secondary_windows::is_being_written;
use crate::thread_list::{
    SENDER_COLUMN_SHARE, STATUS_SLOT_PX, ThreadListDensity, format_thread_timestamp,
};
use crate::workspace::{PigeonWorkspace, WorkspaceMode};

const COUNT_HEIGHT_PX: f32 = 16.0;
/// The button is easier to hit than its outline is high.
const COUNT_REACH_PX: f32 = 5.0;
const RAIL_WIDTH_PX: f32 = 1.0;
const RAIL_TURN_PX: f32 = 8.0;
const ROW_GAP_PX: f32 = 6.0;

/// What one row of the conversation list shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListRow {
    /// A conversation, by its place among the listed ones.
    Thread(usize),
    /// A message below the conversation it belongs to.
    Message {
        thread: usize,
        message_id: MessageId,
        is_last: bool,
    },
}

/// The conversations from top to bottom, each with the messages that are open below it.
#[derive(Debug)]
pub(crate) struct ListRows {
    thread_count: usize,
    expanded: Vec<(usize, Vec<MessageId>)>,
}

impl ListRows {
    pub(crate) fn len(&self) -> usize {
        self.row_of_thread(self.thread_count)
    }

    pub(crate) fn at(&self, row: usize) -> Option<ListRow> {
        let mut messages_above = 0;
        for (thread, messages) in &self.expanded {
            let thread_row = thread + messages_above;
            if row <= thread_row {
                break;
            }
            let place = row - thread_row - 1;
            if let Some(message_id) = messages.get(place) {
                return Some(ListRow::Message {
                    thread: *thread,
                    message_id: *message_id,
                    is_last: place + 1 == messages.len(),
                });
            }
            messages_above += messages.len();
        }
        let thread = row - messages_above;
        (thread < self.thread_count).then_some(ListRow::Thread(thread))
    }

    pub(crate) fn row_of_thread(&self, thread: usize) -> usize {
        let above = self.expanded.iter().take_while(|(it, _)| *it < thread);
        thread + above.map(|(_, messages)| messages.len()).sum::<usize>()
    }

    fn row_of_message(&self, thread: usize, message_id: MessageId) -> Option<usize> {
        let (_, messages) = self.expanded.iter().find(|(it, _)| *it == thread)?;
        let place = messages.iter().position(|it| *it == message_id)?;
        Some(self.row_of_thread(thread) + 1 + place)
    }

    /// How many conversations have their own row above `row`.
    pub(crate) fn threads_above(&self, row: usize) -> usize {
        match self.at(row) {
            Some(ListRow::Thread(thread)) => thread,
            Some(ListRow::Message { thread, .. }) => thread + 1,
            None => self.thread_count,
        }
    }
}

impl PigeonWorkspace {
    /// The rows of the list. A draft that is open in a composer has none, as in the reader.
    pub(crate) fn list_rows(&self, cx: &App) -> ListRows {
        let threads = &self.mail.threads;
        let expanded = &self.mail.expanded;
        let expanded = if expanded.is_empty() {
            Vec::new()
        } else {
            let rows = threads.iter().enumerate().filter_map(|(index, thread)| {
                let messages = expanded.get(&thread.id)?.iter().map(|message| message.id);
                let messages = messages.filter(|id| !is_being_written(*id, cx));
                Some((index, messages.collect()))
            });
            rows.collect()
        };
        ListRows {
            thread_count: threads.len(),
            expanded,
        }
    }

    /// The row of the open conversation, or of its message that the user went to.
    pub(crate) fn current_row(&self, rows: &ListRows) -> Option<usize> {
        let thread = self.mail.selected_index()?;
        let message = self.reader.focused_message;
        message
            .and_then(|message_id| rows.row_of_message(thread, message_id))
            .or_else(|| Some(rows.row_of_thread(thread)))
    }

    pub(crate) fn select_row(&mut self, row: ListRow, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_multi_selection(cx);
        match row {
            ListRow::Thread(index) => {
                self.select_thread_row(self.mail.threads[index].id, window, cx);
            }
            ListRow::Message {
                thread, message_id, ..
            } => self.select_message(self.mail.threads[thread].id, message_id, window, cx),
        }
    }

    /// Opens a conversation. From one of its messages below it, this goes back to all of it.
    pub(crate) fn select_thread_row(
        &mut self,
        thread_id: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_above_message =
            self.mail.selected == Some(thread_id) && self.mail.expanded.contains_key(&thread_id);
        if is_above_message && self.reader.focused_message.take().is_some() {
            self.reader.text.clear();
            self.scroll_to_selected(cx);
            cx.notify();
        }
        self.select_thread(thread_id, window, cx);
    }

    pub(crate) fn select_message(
        &mut self,
        thread_id: ThreadId,
        message_id: MessageId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_thread(thread_id, window, cx);
        self.show_message(message_id, window, cx);
        self.scroll_to_selected(cx);
    }

    /// Opens or closes a conversation in the list. At most one is open.
    fn toggle_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let was_open = self.mail.expanded.contains_key(&thread_id);
        self.close_all_but(Some(thread_id), cx);
        if was_open {
            self.mail.expanded.clear();
        } else {
            let messages = self.backend.thread_messages(thread_id);
            self.mail.expanded.insert(thread_id, messages);
        }
        cx.notify();
    }

    /// Closes the conversation that the user left for the selected one.
    pub(crate) fn close_left_thread(&mut self, cx: &App) {
        self.close_all_but(self.mail.selected, cx);
    }

    /// Closes the other conversations in the list. The row of this one stays where it is on the
    /// screen when the list has enough above it.
    fn close_all_but(&mut self, thread_id: Option<ThreadId>, cx: &App) {
        if self.mail.expanded.keys().all(|id| Some(*id) == thread_id) {
            return;
        }
        let row = |this: &Self| {
            let mut threads = this.mail.threads.iter();
            let index = threads.position(|thread| Some(thread.id) == thread_id)?;
            Some(this.list_rows(cx).row_of_thread(index))
        };
        let before = row(self);
        self.mail.expanded.retain(|id, _| Some(*id) == thread_id);
        let after = row(self);
        if let (Some(before), Some(after)) = (before, after) {
            let closed = px((before - after) as f32 * self.density.row_height());
            let scroll = self.mail.scroll.0.borrow().base_handle.clone();
            let offset = scroll.offset();
            scroll.set_offset(point(offset.x, (offset.y + closed).min(px(0.0))));
        }
    }

    pub(crate) fn toggle_selected_thread(&mut self, cx: &mut Context<Self>) {
        if self.mode != WorkspaceMode::Mail {
            return;
        }
        let Some(thread) = self.mail.selected_summary() else {
            return;
        };
        if thread.message_count > 1 {
            self.toggle_thread(thread.id, cx);
            self.scroll_to_selected(cx);
        } else {
            self.push_toast(
                "This conversation has only one message",
                ToastTone::Default,
                false,
                cx,
            );
        }
    }

    /// Opens the selected conversation in the list, or goes to its first message.
    pub(crate) fn expand_selected_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != WorkspaceMode::Mail {
            return;
        }
        let rows = self.list_rows(cx);
        let Some(row) = self.current_row(&rows) else {
            return;
        };
        let Some(ListRow::Thread(index)) = rows.at(row) else {
            return;
        };
        let thread = &self.mail.threads[index];
        if !self.mail.expanded.contains_key(&thread.id) {
            if thread.message_count > 1 {
                self.toggle_thread(thread.id, cx);
            }
        } else if let Some(message @ ListRow::Message { .. }) = rows.at(row + 1) {
            self.select_row(message, window, cx);
        }
    }

    /// Goes from a message to its conversation, or closes the selected conversation in the list.
    pub(crate) fn collapse_selected_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != WorkspaceMode::Mail {
            return;
        }
        let rows = self.list_rows(cx);
        let row = self.current_row(&rows).and_then(|row| rows.at(row));
        match row {
            Some(ListRow::Message { thread, .. }) => {
                self.select_row(ListRow::Thread(thread), window, cx)
            }
            Some(ListRow::Thread(index)) => {
                let thread_id = self.mail.threads[index].id;
                if self.mail.expanded.remove(&thread_id).is_some() {
                    cx.notify();
                }
            }
            None => {}
        }
    }

    /// Reads the open messages again, and forgets those of conversations that left the list.
    pub(crate) fn refresh_expanded_threads(&mut self) {
        if self.mail.expanded.is_empty() {
            return;
        }
        let threads = self.mail.threads.iter();
        self.mail.expanded = threads
            .filter(|thread| thread.message_count > 1)
            .filter(|thread| self.mail.expanded.contains_key(&thread.id))
            .map(|thread| (thread.id, self.backend.thread_messages(thread.id)))
            .collect();
    }

    /// Tells a conversation from a single message, says how long it is, and opens it in the list.
    pub(crate) fn render_message_count(
        &self,
        thread_id: ThreadId,
        count: u32,
        cx: &Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let is_expanded = self.mail.expanded.contains_key(&thread_id);
        let (label, keys) = if is_expanded {
            ("Collapse conversation", "←")
        } else {
            ("Expand conversation", "→")
        };
        // The key is for the selected conversation only.
        let keys = (self.mail.selected == Some(thread_id)).then(|| SharedString::from(keys));
        let group = SharedString::from(format!("message-count-{thread_id}"));
        let chevron = div().size(px(11.0)).spring_to(
            SharedString::from(format!("message-count-chevron-{thread_id}")),
            if is_expanded { 90.0 } else { 0.0 },
            move |el, degrees| {
                el.child(
                    Icon::new(IconName::ChevronRight)
                        .size(11.0)
                        .color(colors.text_2)
                        .rotate(degrees),
                )
            },
        );
        let pill = div()
            .h(px(COUNT_HEIGHT_PX))
            .pl(px(3.0))
            .pr(px(6.0))
            .flex()
            .items_center()
            .gap(px(1.0))
            .rounded(px(Radius::FULL))
            .border_1()
            .border_color(colors.border_strong)
            .text_size(px(TypeScale::XS2))
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.text_2)
            .font_features(tabular_nums())
            .when(is_expanded, |pill| pill.bg(colors.surface_2))
            .group_hover(group.clone(), |style| {
                style.bg(colors.surface_3).text_color(colors.text_1)
            })
            .child(chevron)
            .child(count.to_string());
        div()
            .id(group.clone())
            .debug_selector(move || format!("message-count-{thread_id}"))
            .group(group)
            .role(Role::Button)
            .aria_label(label)
            .aria_expanded(is_expanded)
            .tooltip(move |_, cx| noon::tooltip_view(label, keys.clone(), cx))
            .flex_shrink_0()
            .m(px(-COUNT_REACH_PX))
            .p(px(COUNT_REACH_PX))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                this.toggle_thread(thread_id, cx);
            }))
            .child(pill)
            .into_any_element()
    }

    pub(crate) fn render_message_row(
        &self,
        thread: usize,
        message_id: MessageId,
        is_last: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let thread_id = self.mail.threads[thread].id;
        let mut messages = self.mail.expanded.get(&thread_id).into_iter().flatten();
        let Some(message) = messages.find(|message| message.id == message_id) else {
            return div().into_any_element();
        };
        let is_marked = self.mail.selection.contains(thread_id);
        let is_open = !self.is_multi_selecting()
            && self.mail.selected == Some(thread_id)
            && self
                .mail
                .detail
                .as_ref()
                .and_then(|detail| self.page_message(detail, cx))
                .is_some_and(|open| open.message.id == message_id);
        let fill = if is_marked {
            colors.info.soft
        } else if is_open {
            colors.row_open
        } else {
            colors.tint
        };
        div()
            .id(SharedString::from(format!("list-message-{message_id}")))
            .debug_selector(move || format!("list-message-{message_id}"))
            .h(px(self.density.row_height()))
            .w_full()
            .overflow_hidden()
            .bg(fill)
            .when(!is_marked && !is_open, |row| {
                row.hover(|style| style.bg(colors.surface_2))
            })
            .role(Role::Button)
            .aria_label(format!(
                "Open the message from {}",
                sender_label(&message.from)
            ))
            .aria_selected(is_open)
            .cursor_pointer()
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.click_message(thread_id, message_id, event, window, cx)
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.open_thread_menu(thread_id, event, window, cx)
                }),
            )
            .child(self.render_message_row_content(message, is_last, is_open, cx))
            .when(is_open, |row| {
                row.child(
                    div()
                        .debug_selector(move || format!("open-list-message-{message_id}"))
                        .size_0(),
                )
            })
            .into_any_element()
    }

    /// A message starts one step to the right of its conversation, next to a rail that holds all
    /// of them together.
    pub(crate) fn render_message_row_content(
        &self,
        message: &MessageSummary,
        is_last: bool,
        is_open: bool,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let colors = cx.noon().colors;
        let tz = self.backend.display_timezone();
        let note = if is_open {
            colors.text_2
        } else {
            colors.text_3
        };
        let weight = if message.is_unread {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        };
        let name_color = if message.is_unread || is_open {
            colors.text_1
        } else {
            colors.text_2
        };
        let is_dense = self.density == ThreadListDensity::UltraDense;
        let (inset, end_inset, line_center) = if is_dense {
            (8.0, 12.0, self.density.row_height() / 2.0)
        } else {
            (10.0, 14.0, 24.0)
        };
        let rail_left = inset + (STATUS_SLOT_PX - RAIL_WIDTH_PX) / 2.0;
        let text_left = inset + STATUS_SLOT_PX + ROW_GAP_PX;
        let rail = div().absolute().top_0().left(px(rail_left));
        let rail = if is_last {
            rail.w(px(RAIL_TURN_PX))
                .h(px(line_center))
                .border_l_1()
                .border_b_1()
                .border_color(colors.text_4)
                .rounded_bl(px(Radius::XS))
        } else {
            rail.w(px(RAIL_WIDTH_PX)).bottom_0().bg(colors.text_4)
        };
        let separator = div()
            .absolute()
            .bottom_0()
            .right_0()
            .left(px(if is_last { 0.0 } else { text_left }))
            .h(px(1.0))
            .bg(colors.border);

        let status = div()
            .size(px(STATUS_SLOT_PX))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .when(message.is_unread, |el| {
                let message_id = message.id;
                el.child(
                    div()
                        .debug_selector(move || format!("unread-list-message-{message_id}"))
                        .size(px(6.0))
                        .rounded_full()
                        .bg(colors.accent),
                )
            });
        let sender = div()
            .min_w_0()
            .truncate()
            .font_weight(weight)
            .text_color(name_color)
            .child(sender_label(&message.from));
        let icon = |name| Icon::new(name).size(12.0).color(colors.text_3);
        let badges = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(6.0))
            .when(message.has_attachments, |el| {
                el.child(icon(IconName::Paperclip))
            })
            .when(message.has_invite, |el| el.child(icon(IconName::Calendar)));
        let time = format_thread_timestamp(message.sent_at, Utc::now(), tz);
        let timestamp = self.render_row_time(time, message.is_unread, note, cx);
        let snippet = message.snippet.split_whitespace().collect::<Vec<_>>();
        let snippet = div()
            .flex_1()
            .min_w_0()
            .truncate()
            .text_color(note)
            .child(snippet.join(" "));

        let row = div()
            .relative()
            .size_full()
            .flex()
            .gap(px(ROW_GAP_PX))
            .pl(px(inset))
            .pr(px(end_inset))
            .text_size(px(TypeScale::SM))
            .child(rail)
            .child(separator)
            .child(div().w(px(STATUS_SLOT_PX)).flex_shrink_0());
        if is_dense {
            return row
                .items_center()
                .child(
                    div()
                        .w(gpui::relative(SENDER_COLUMN_SHARE))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(ROW_GAP_PX))
                        .pr(px(6.0))
                        .child(status)
                        .child(sender),
                )
                .child(snippet)
                .child(badges)
                .child(timestamp);
        }
        row.items_start()
            .py(px(14.0))
            .child(div().pt(px(3.0)).child(status))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(sender.flex_1())
                            .child(badges)
                            .child(timestamp),
                    )
                    .child(div().flex().child(snippet)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_follow_their_conversation_and_move_the_next_ones_down() {
        let ids: [MessageId; 3] = std::array::from_fn(|_| MessageId::new_v7());
        let rows = ListRows {
            thread_count: 3,
            expanded: vec![(0, ids[..2].to_vec()), (2, ids[2..].to_vec())],
        };
        let message = |thread, id: usize, is_last| ListRow::Message {
            thread,
            message_id: ids[id],
            is_last,
        };
        let expected = [
            ListRow::Thread(0),
            message(0, 0, false),
            message(0, 1, true),
            ListRow::Thread(1),
            ListRow::Thread(2),
            message(2, 2, true),
        ];
        assert_eq!(rows.len(), expected.len());
        for (row, expected) in expected.into_iter().enumerate() {
            assert_eq!(rows.at(row), Some(expected), "{row}");
            let place = match expected {
                ListRow::Thread(thread) => Some(rows.row_of_thread(thread)),
                ListRow::Message {
                    thread, message_id, ..
                } => rows.row_of_message(thread, message_id),
            };
            assert_eq!(place, Some(row), "and back");
        }
        assert_eq!(rows.at(expected.len()), None);
        let above = (0..=expected.len()).map(|row| rows.threads_above(row));
        assert_eq!(above.collect::<Vec<_>>(), [0, 1, 1, 1, 2, 3, 3]);
    }
}

use std::collections::HashSet;

use gpui::{Action, AnyElement, ClickEvent, Context, ScrollStrategy, Window, prelude::*};
use noon::{IconName, SelectionBar, SelectionBarButton, SelectionBarDock};
use pigeon_core::model::{MessageId, SystemRole, ThreadId, ThreadSummary};

use crate::actions::{MoveToTrash, SnoozeThread, ToggleDone, TogglePin, ToggleRead, ToggleStar};
use crate::shortcuts;
use crate::thread_list_triage::Triage;
use crate::workspace::{PigeonWorkspace, WorkspaceMode};

const LABELED_BAR_MIN_WIDTH_PX: f32 = 900.0;

/// The conversations picked for a bulk action. It is empty or holds at least two, because one
/// picked conversation is just the current one.
#[derive(Debug, Default)]
pub struct MultiSelection {
    marked: HashSet<ThreadId>,
    /// Where a range starts. Shift moves the other end.
    anchor: Option<ThreadId>,
}

impl MultiSelection {
    pub fn is_active(&self) -> bool {
        !self.marked.is_empty()
    }

    pub fn contains(&self, thread_id: ThreadId) -> bool {
        self.marked.contains(&thread_id)
    }

    pub(crate) fn clear(&mut self) {
        self.marked.clear();
        self.anchor = None;
    }

    pub(crate) fn retain_listed(&mut self, threads: &[ThreadSummary]) {
        self.marked
            .retain(|id| threads.iter().any(|thread| thread.id == *id));
        if self.marked.len() < 2 {
            self.clear();
        }
    }
}

impl PigeonWorkspace {
    /// The conversations a triage command applies to, in list order.
    pub fn selected_threads(&self) -> Vec<ThreadSummary> {
        if self.mail.selection.is_active() {
            return self
                .mail
                .threads
                .iter()
                .filter(|thread| self.mail.selection.contains(thread.id))
                .cloned()
                .collect();
        }
        self.mail.selected_summary().cloned().into_iter().collect()
    }

    pub fn is_multi_selecting(&self) -> bool {
        self.mail.selection.is_active()
    }

    pub(crate) fn selectable_ids(&self) -> Vec<ThreadId> {
        self.mail.threads.iter().map(|thread| thread.id).collect()
    }

    pub(crate) fn click_thread(
        &mut self,
        thread_id: ThreadId,
        event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.click_count() == 2 {
            return;
        }
        self.mail.clicked_row = Some(thread_id);
        self.pick_row(thread_id, event, window, cx);
    }

    /// Runs the second click of a double click on the row that the first one hit. That click can
    /// close a conversation above, and another row or none is under the pointer then.
    pub(crate) fn double_click_row(
        &mut self,
        event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.click_count() == 2
            && let Some(thread_id) = self.mail.clicked_row.take()
        {
            self.pick_row(thread_id, event, window, cx);
        }
    }

    fn pick_row(
        &mut self,
        thread_id: ThreadId,
        event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reader.text.clear();
        let modifiers = event.modifiers();
        if modifiers.secondary(cx) {
            self.toggle_marked(thread_id, window, cx);
        } else if modifiers.shift {
            self.mark_range_to(thread_id, window, cx);
        } else {
            self.clear_multi_selection(cx);
            self.select_thread_row(thread_id, window, cx);
            if event.click_count() == 2 {
                if self.has_draft_open() {
                    self.resume_draft(None, cx);
                } else {
                    self.view_thread(thread_id, cx);
                }
            }
        }
    }

    /// Conversations are picked as a whole, so a click that picks counts for all of its messages.
    pub(crate) fn click_message(
        &mut self,
        thread_id: ThreadId,
        message_id: MessageId,
        event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.modifiers();
        if modifiers.secondary(cx) || modifiers.shift {
            self.click_thread(thread_id, event, window, cx);
        } else {
            self.clear_multi_selection(cx);
            self.select_message(thread_id, message_id, window, cx);
        }
    }

    fn toggle_marked(&mut self, thread_id: ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        let selection = &mut self.mail.selection;
        if !selection.is_active() {
            selection.marked.extend(self.mail.selected);
        }
        let is_marked = selection.marked.insert(thread_id);
        if is_marked {
            selection.anchor = Some(thread_id);
        } else {
            selection.marked.remove(&thread_id);
        }

        let cursor = if is_marked {
            Some(thread_id)
        } else {
            self.selectable_ids()
                .into_iter()
                .find(|id| self.mail.selection.contains(*id))
                .or(self.mail.selected)
        };
        if self.mail.selection.marked.len() < 2 {
            self.mail.selection.clear();
        }
        if let Some(cursor) = cursor {
            self.move_cursor_to(cursor, window, cx);
        }
    }

    fn mark_range_to(&mut self, thread_id: ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        let ids = self.selectable_ids();
        let position = |id: Option<ThreadId>| ids.iter().position(|other| Some(*other) == id);
        let Some(head) = position(Some(thread_id)) else {
            return;
        };
        let anchor = position(self.mail.selection.anchor)
            .or_else(|| position(self.mail.selected))
            .unwrap_or(head);
        self.mail.selection.anchor = Some(ids[anchor]);
        self.mail.selection.marked = ids[anchor.min(head)..=anchor.max(head)]
            .iter()
            .copied()
            .collect();
        if anchor == head {
            self.mail.selection.marked.clear();
        }
        self.move_cursor_to(thread_id, window, cx);
    }

    pub(crate) fn extend_selection(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode != WorkspaceMode::Mail {
            return;
        }
        let ids = self.selectable_ids();
        let Some(last) = ids.len().checked_sub(1) else {
            return;
        };
        let current = self
            .mail
            .selected
            .and_then(|selected| ids.iter().position(|id| *id == selected));
        let next = match (current, &self.mail.resting_at) {
            (Some(index), _) => index.saturating_add_signed(delta),
            (None, Some(place)) => place.step(delta, &self.mail.threads),
            (None, None) => 0,
        };
        self.mark_range_to(ids[next.min(last)], window, cx);
    }

    pub(crate) fn select_all_threads(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ids = self.selectable_ids();
        if ids.len() < 2 {
            return;
        }
        self.mail.selection.anchor = ids.first().copied();
        self.mail.selection.marked = ids.into_iter().collect();
        self.ensure_valid_focus(window, cx);
        cx.notify();
    }

    pub(crate) fn clear_multi_selection(&mut self, cx: &mut Context<Self>) {
        if self.mail.selection.is_active() || self.mail.selection.anchor.is_some() {
            self.mail.selection.clear();
            cx.notify();
        }
    }

    /// Moves the current row without opening it, so picking rows never marks them read.
    fn move_cursor_to(&mut self, thread_id: ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        self.mail.selected = Some(thread_id);
        self.reload_detail(cx);
        if let Some(row) = self.current_row(&self.list_rows(cx)) {
            self.mail
                .scroll
                .scroll_to_item(row, ScrollStrategy::Nearest);
        }
        self.ensure_valid_focus(window, cx);
        cx.notify();
    }

    pub(crate) fn render_selection_bar(
        &self,
        content_width: f32,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.mail.selection.is_active() {
            return None;
        }
        let targets = self.selected_threads();
        let is_compact = content_width < LABELED_BAR_MIN_WIDTH_PX;
        let on = |triage: Triage| triage.turns_on(&targets);
        let triage_button = |id: &'static str,
                             icon: IconName,
                             label: &'static str,
                             action: &dyn Action,
                             triage: Triage| {
            SelectionBarButton::new(id, icon, label)
                .when_some(shortcuts::hint(action, cx), SelectionBarButton::shortcut)
                .compact(is_compact)
                .danger(triage == Triage::Trash)
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.triage_selected(triage, window, cx)
                }))
        };
        let (done_icon, done_label) = if on(Triage::Done) {
            (IconName::Check, "Done")
        } else {
            (IconName::Undo, "Reopen")
        };
        let read_label = if on(Triage::Read) { "Read" } else { "Unread" };
        let pin_label = if on(Triage::Pin) { "Pin" } else { "Unpin" };
        let star_label = if on(Triage::Star) { "Star" } else { "Unstar" };
        let snooze = SelectionBarButton::new("bulk-snooze", IconName::Clock, "Snooze")
            .when_some(
                shortcuts::hint(&SnoozeThread, cx),
                SelectionBarButton::shortcut,
            )
            .compact(is_compact)
            .on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.open_snooze_picker(window, cx)),
            );
        let is_mail = !self.is_showing(SystemRole::Drafts);
        let trash_label = if is_mail { "Trash" } else { "Delete" };
        let bar = SelectionBar::new(targets.len())
            .when(is_mail, |bar| {
                bar.action(triage_button(
                    "bulk-done",
                    done_icon,
                    done_label,
                    &ToggleDone,
                    Triage::Done,
                ))
                .action(snooze)
            })
            .action(triage_button(
                "bulk-read",
                IconName::Mail,
                read_label,
                &ToggleRead,
                Triage::Read,
            ))
            .action(triage_button(
                "bulk-pin",
                IconName::Pin,
                pin_label,
                &TogglePin,
                Triage::Pin,
            ))
            .action(triage_button(
                "bulk-star",
                IconName::Star,
                star_label,
                &ToggleStar,
                Triage::Star,
            ))
            .action(triage_button(
                "bulk-trash",
                IconName::Trash,
                trash_label,
                &MoveToTrash,
                Triage::Trash,
            ))
            .on_clear(cx.listener(|this, _: &ClickEvent, _, cx| this.clear_multi_selection(cx)));
        Some(
            SelectionBarDock::new(bar)
                .into_deferred()
                .into_any_element(),
        )
    }
}

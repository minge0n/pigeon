use gpui::{App, Context, MouseDownEvent, SharedString, Window};
use noon::{IconName, ToastTone};
use pigeon_core::markdown_mime::ComposeMode;
use pigeon_core::model::{InboxFilterMode, SystemRole, ThreadId, ThreadSummary};

use crate::actions::{
    DeleteForever, ForwardThread, MarkAsSpam, MoveToFolder, MoveToTrash, OpenInNewWindow,
    OpenThread, ReplyAllThread, ReplyThread, SnoozeThread, ToggleDone, ToggleMute, TogglePin,
    ToggleRead, ToggleStar,
};
use crate::bridge::{BackendError, ComposerDraftPayload, UndoReceipt};
use crate::composer::{UnsavedEdits, draft_of_message};
use crate::composer_window::HeldDrafts;
use crate::preferences::{AfterFiling, Preferences};
use crate::thread_list::MailFolder;
use crate::thread_list_exit::ExitSide;
use crate::thread_pages::RowPlace;
use crate::workspace::{PigeonWorkspace, UndoEntry, WorkspaceMode};
use crate::workspace_menu::{MenuPlacement, MenuSpec};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Triage {
    Done,
    Read,
    Pin,
    Star,
    Mute,
    Trash,
}

impl Triage {
    /// Whether the command turns its state on. A mixed selection gets the state everywhere, and
    /// only a selection that has it everywhere loses it.
    pub(crate) fn turns_on(self, targets: &[ThreadSummary]) -> bool {
        targets.iter().any(|thread| match self {
            Self::Done => !thread.is_done_archived,
            Self::Read => thread.unread_count > 0,
            Self::Pin => !thread.is_pinned,
            Self::Star => !thread.is_starred,
            Self::Mute => !thread.is_muted,
            Self::Trash => true,
        })
    }

    fn bulk_label(self, count: usize, turns_on: bool) -> SharedString {
        let count = conversations(count);
        let label = match (self, turns_on) {
            (Self::Done, true) => format!("{count} marked as done"),
            (Self::Done, false) => format!("{count} reopened"),
            (Self::Read, true) => format!("{count} marked as read"),
            (Self::Read, false) => format!("{count} marked as unread"),
            (Self::Pin, true) => format!("{count} pinned"),
            (Self::Pin, false) => format!("{count} unpinned"),
            (Self::Star, true) => format!("{count} starred"),
            (Self::Star, false) => format!("{count} unstarred"),
            (Self::Mute, true) => format!("{count} muted"),
            (Self::Mute, false) => format!("{count} unmuted"),
            (Self::Trash, _) => format!("{count} moved to Trash"),
        };
        label.into()
    }
}

pub(crate) fn conversations(count: usize) -> String {
    if count == 1 {
        "1 conversation".to_string()
    } else {
        format!("{count} conversations")
    }
}

impl PigeonWorkspace {
    pub(crate) fn triage_selected(
        &mut self,
        triage: Triage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode == WorkspaceMode::Mail {
            self.triage_targets(triage, self.selected_threads(), window, cx);
        }
    }

    /// Runs a command of the user on `targets`. A draft can only be thrown away, and the mail that
    /// it answers stays where it is.
    fn triage_targets(
        &mut self,
        triage: Triage,
        targets: Vec<ThreadSummary>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets = match triage {
            Triage::Done => self.without_drafts(targets, cx),
            Triage::Trash if self.are_drafts(&targets) => {
                self.delete_drafts(&targets, window, cx);
                return;
            }
            _ => targets,
        };
        self.triage(triage, targets, window, cx);
    }

    pub(crate) fn toggle_done(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.triage_selected(Triage::Done, window, cx);
    }

    pub(crate) fn toggle_pin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.triage_selected(Triage::Pin, window, cx);
    }

    pub(crate) fn toggle_star(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.triage_selected(Triage::Star, window, cx);
    }

    pub(crate) fn toggle_mute(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.triage_selected(Triage::Mute, window, cx);
    }

    pub(crate) fn toggle_read(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.triage_selected(Triage::Read, window, cx);
    }

    /// Mail that is in Trash already can only be deleted for good.
    pub(crate) fn trash_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_showing(SystemRole::Trash) {
            self.delete_selected_forever(window, cx);
        } else {
            self.triage_selected(Triage::Trash, window, cx);
        }
    }

    pub(crate) fn triage(
        &mut self,
        triage: Triage,
        targets: Vec<ThreadSummary>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if targets.is_empty() {
            return;
        }
        let turns_on = triage.turns_on(&targets);
        let backend = self.backend.clone();
        let drafts = if triage == Triage::Trash {
            HeldDrafts::of(&targets, UnsavedEdits::Save, cx)
        } else {
            HeldDrafts::default()
        };
        let results: Vec<_> = targets
            .iter()
            .map(|thread| match triage {
                Triage::Done => backend.set_thread_done(thread.id, turns_on),
                Triage::Read => backend.set_thread_unread(thread.id, !turns_on),
                Triage::Pin => backend.set_thread_pinned(thread.id, turns_on),
                Triage::Star => backend.set_thread_starred(thread.id, turns_on),
                Triage::Mute => backend.set_thread_muted(thread.id, turns_on),
                Triage::Trash => {
                    drafts.ensure_saved(thread.id)?;
                    backend.trash_thread(thread.id)
                }
            })
            .collect();

        let is_active_inbox = self.mail.folder == MailFolder::Inbox
            && self.mail.inbox_filter == InboxFilterMode::ActiveOnly;
        let changed: Vec<ThreadSummary> = targets
            .iter()
            .zip(&results)
            .filter(|(_, result)| result.is_ok())
            .map(|(thread, _)| thread.clone())
            .collect();
        drafts.close_those_of(&changed, cx);
        let shows_only_done = self.mail.folder == MailFolder::Archive
            || self.mail.folder == MailFolder::Inbox
                && self.mail.inbox_filter == InboxFilterMode::DoneOnly;
        let exit = match (triage, turns_on) {
            _ if self.viewed_thread.is_some() => None,
            (Triage::Done | Triage::Mute, true) if is_active_inbox => Some(ExitSide::Right),
            (Triage::Done, false) if shows_only_done => Some(ExitSide::Left),
            (Triage::Trash, _) => Some(ExitSide::Left),
            _ => None,
        };
        let label = triage.bulk_label(changed.len(), turns_on);
        // Opening the next conversation can already reload the list.
        let before = self.list_before_command();
        if exit.is_some() {
            self.advance_past(&changed, window, cx);
        }
        self.record_results(results, label, cx);
        self.reload_snapshot(cx);
        let was_trashed = triage == Triage::Trash && !changed.is_empty();
        if let Some(side) = exit {
            self.begin_row_exit(before, changed, side, cx);
        }
        if was_trashed {
            self.leave_viewer(window, cx);
        }
        self.ensure_valid_focus(window, cx);
        cx.notify();
    }

    /// Files one undo step for the whole command, and reports the first failure.
    pub(crate) fn record_results(
        &mut self,
        results: Vec<Result<UndoReceipt, BackendError>>,
        bulk_label: SharedString,
        cx: &mut Context<Self>,
    ) {
        let mut receipts = Vec::new();
        let mut failure = None;
        for result in results {
            match result {
                Ok(receipt) => receipts.push(receipt),
                Err(err) => failure = failure.or(Some(err)),
            }
        }
        match receipts.len() {
            0 => {}
            1 => self.record_undo(receipts.remove(0), cx),
            _ => {
                self.undo_stack.push(UndoEntry::Bulk(receipts));
                self.push_toast(bulk_label, ToastTone::Default, true, cx);
            }
        }
        if let Some(err) = failure {
            self.push_toast(err.to_string(), ToastTone::Error, false, cx);
        }
    }

    /// Opens what the user wants to see after the open conversation leaves the list: the next one
    /// below, the closest one above, or none. At the end of the list the other neighbor opens.
    pub(crate) fn advance_past(
        &mut self,
        leaving: &[ThreadSummary],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mail.selection.clear();
        if self.viewed_thread.is_some() {
            return;
        }
        let leaves = |id: ThreadId| leaving.iter().any(|thread| thread.id == id);
        if !self.mail.selected.is_some_and(leaves) {
            return;
        }
        self.mail.expanded.retain(|id, _| !leaves(*id));
        let ids = self.selectable_ids();
        let last_leaving = ids.iter().rposition(|id| leaves(*id)).unwrap_or(0);
        let stays = |id: &ThreadId| !leaves(*id);
        let below = ids[last_leaving..].iter().copied().find(stays);
        let above = ids[..last_leaving].iter().rev().copied().find(stays);
        let after_filing = Preferences::global(cx).after_filing;
        let neighbor = match after_filing {
            AfterFiling::NextConversation => below.or(above),
            AfterFiling::PreviousConversation => above.or(below),
            AfterFiling::ReturnToList => None,
        };
        match neighbor {
            Some(neighbor) => self.select_thread(neighbor, window, cx),
            None => {
                self.mail.selected = None;
                self.mail.reading = None;
                let mut leaving = ids.iter().copied().filter(|id| leaves(*id));
                self.mail.resting_at = leaving
                    .next()
                    .filter(|_| after_filing == AfterFiling::ReturnToList)
                    .map(|first| RowPlace::of(first, &ids));
            }
        }
    }

    pub(crate) fn filing_entries(&self, targets: &[ThreadSummary]) -> Vec<MenuSpec> {
        let is_spam = self.is_showing(SystemRole::Spam);
        let is_trash = self.is_showing(SystemRole::Trash);
        let (moved, marked) = (targets.to_vec(), targets.to_vec());
        let mut entries = vec![
            MenuSpec::item("Move to…", IconName::Folder, move |this, window, cx| {
                let moved = this.without_drafts(moved.clone(), cx);
                this.open_folder_picker_for(moved, window, cx)
            })
            .shortcut(MoveToFolder),
        ];
        if !is_trash {
            let label = if is_spam { "Not Spam" } else { "Mark as Spam" };
            entries.push(
                MenuSpec::item(label, IconName::AlertCircle, move |this, window, cx| {
                    let marked = this.without_drafts(marked.clone(), cx);
                    this.set_spam(marked, !is_spam, window, cx)
                })
                .shortcut(MarkAsSpam),
            );
            let trashed = targets.to_vec();
            entries.push(
                MenuSpec::item("Move to Trash", IconName::Trash, move |this, window, cx| {
                    this.triage_targets(Triage::Trash, trashed.clone(), window, cx)
                })
                .shortcut(MoveToTrash)
                .danger(),
            );
        }
        if is_spam || is_trash {
            let deleted = targets.to_vec();
            entries.push(
                MenuSpec::item(
                    "Delete Forever…",
                    IconName::Trash,
                    move |this, window, cx| this.ask_to_delete_forever(deleted.clone(), window, cx),
                )
                .shortcut(DeleteForever)
                .danger(),
            );
        }
        entries
    }

    /// Deletes the drafts of one conversation that the user chose: the one in view, or else the
    /// newest. Of several conversations, all drafts go. Returns what brings them back. A draft that
    /// was never downloaded has nothing to bring back.
    fn delete_drafts_of(
        &self,
        thread_id: ThreadId,
        is_only: bool,
        cx: &App,
    ) -> Result<Vec<ComposerDraftPayload>, BackendError> {
        let missing = || BackendError::NotFound(thread_id.to_string());
        let detail = self.backend.load_thread_detail(thread_id);
        let detail = detail.ok_or_else(missing)?;
        let drafts: Vec<_> = if is_only {
            self.draft_in_view(&detail, cx).into_iter().collect()
        } else {
            let messages = detail.messages.iter();
            messages.filter(|it| it.message.is_draft).collect()
        };
        if drafts.is_empty() {
            return Err(missing());
        }
        let mut deleted = Vec::new();
        for saved in drafts {
            let content = draft_of_message(&detail, saved, self.backend.as_ref());
            let message = &saved.message;
            self.backend.delete_draft(message.account_id, message.id)?;
            match content {
                Ok(content) => deleted.push(ComposerDraftPayload {
                    draft_message_id: None,
                    ..content
                }),
                Err(err) => tracing::warn!(error = %err, "a deleted draft can't be restored"),
            }
        }
        Ok(deleted)
    }

    /// Deletes what the user wrote, and leaves the mail that it answers in place.
    pub(crate) fn delete_drafts(
        &mut self,
        threads: &[ThreadSummary],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let held = HeldDrafts::of(threads, UnsavedEdits::Save, cx);
        let is_only = threads.len() == 1;
        let mut changed = Vec::new();
        let mut deleted = Vec::new();
        let mut failure = None;
        for thread in threads {
            if let Err(err) = held.ensure_saved(thread.id) {
                failure = Some(err.to_string());
                continue;
            }
            match self.delete_drafts_of(thread.id, is_only, cx) {
                Ok(drafts) => {
                    changed.push(thread.clone());
                    deleted.extend(drafts);
                }
                Err(err) => {
                    tracing::warn!(error = %err, "a draft was not deleted");
                    failure = Some("Couldn't delete the draft. Try again.".to_string());
                }
            }
        }
        held.close_those_of(&changed, cx);
        if let Some(message) = failure {
            self.push_toast(message, ToastTone::Error, false, cx);
        }
        if changed.is_empty() {
            return;
        }

        let shows_drafts = self.is_showing(SystemRole::Drafts);
        let mut leaving = changed.clone();
        leaving.retain(|thread| {
            let messages = self.backend.thread_messages(thread.id);
            messages.is_empty() || shows_drafts && !messages.iter().any(|it| it.is_draft)
        });
        let before = self.list_before_command();
        self.advance_past(&leaving, window, cx);
        let label = match changed.len() {
            1 => "Draft deleted".to_string(),
            count => format!("Drafts of {} deleted", conversations(count)),
        };
        let undo = match deleted.len() {
            0 => None,
            1 => deleted.pop().map(Box::new).map(UndoEntry::DiscardedDraft),
            _ => Some(UndoEntry::DiscardedDrafts(deleted)),
        };
        let is_undoable = undo.is_some();
        self.undo_stack.extend(undo);
        self.push_toast(label, ToastTone::Default, is_undoable, cx);
        self.reload_snapshot(cx);
        let is_gone = !leaving.is_empty();
        self.begin_row_exit(before, leaving, ExitSide::Left, cx);
        if is_gone {
            self.leave_viewer(window, cx);
        }
        self.ensure_valid_focus(window, cx);
        cx.notify();
    }

    fn draft_entries(&self, targets: Vec<ThreadSummary>) -> Vec<MenuSpec> {
        let is_only = targets.len() == 1;
        let thread_id = targets[0].id;
        let throw_away = if self.is_showing(SystemRole::Trash) {
            MenuSpec::item(
                "Delete Forever…",
                IconName::Trash,
                move |this, window, cx| this.ask_to_delete_forever(targets.clone(), window, cx),
            )
            .shortcut(DeleteForever)
        } else {
            let label = if is_only {
                "Delete Draft"
            } else {
                "Delete Drafts"
            };
            MenuSpec::item(label, IconName::Trash, move |this, window, cx| {
                this.delete_drafts(&targets, window, cx)
            })
            .shortcut(MoveToTrash)
        };
        if !is_only {
            return vec![throw_away.danger()];
        }
        let edit = MenuSpec::item(
            "Edit Draft",
            IconName::SquarePen,
            move |this, window, cx| {
                this.select_thread(thread_id, window, cx);
                this.resume_draft(None, cx);
            },
        );
        let open = MenuSpec::item(
            "Open in New Window",
            IconName::External,
            move |this, _, cx| this.view_thread(thread_id, cx),
        );
        vec![
            edit.shortcut(OpenThread),
            open.shortcut(OpenInNewWindow),
            MenuSpec::Separator,
            throw_away.danger(),
        ]
    }

    /// A right-click inside the multi-selection acts on all of it. Outside, it acts on that row
    /// alone and leaves the open conversation in place.
    pub(crate) fn open_thread_menu(
        &mut self,
        thread_id: ThreadId,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets = if self.mail.selection.contains(thread_id) {
            self.selected_threads()
        } else {
            let row = self.mail.threads.iter();
            row.filter(|thread| thread.id == thread_id)
                .cloned()
                .collect()
        };
        if targets.is_empty() {
            return;
        }
        if self.are_drafts(&targets) {
            let entries = self.draft_entries(targets);
            let place = MenuPlacement::At(event.position);
            self.open_menu(place, Some(thread_id), entries, window, cx);
            return;
        }
        let is_single = targets.len() == 1;
        let snoozed = targets.clone();
        let command = |label: &'static str, icon: IconName, triage: Triage| {
            let targets = targets.clone();
            MenuSpec::item(label, icon, move |this, window, cx| {
                this.triage_targets(triage, targets.clone(), window, cx)
            })
        };
        let toggle =
            |triage: Triage, on: (&'static str, IconName), off: (&'static str, IconName)| {
                let (label, icon) = if triage.turns_on(&targets) { on } else { off };
                command(label, icon, triage)
            };
        let respond = |label: &'static str, icon: IconName, mode: ComposeMode| {
            MenuSpec::item(label, icon, move |this, window, cx| {
                this.clear_multi_selection(cx);
                this.select_thread(thread_id, window, cx);
                this.open_reply(mode, cx);
            })
        };

        let mut entries = vec![
            toggle(
                Triage::Done,
                ("Mark as Done", IconName::Check),
                ("Reopen", IconName::Undo),
            )
            .shortcut(ToggleDone),
        ];
        if is_single {
            entries.extend([
                respond("Reply", IconName::Reply, ComposeMode::Reply).shortcut(ReplyThread),
                respond("Reply All", IconName::ReplyAll, ComposeMode::ReplyAll)
                    .shortcut(ReplyAllThread),
                respond("Forward", IconName::Forward, ComposeMode::Forward).shortcut(ForwardThread),
            ]);
            entries.push(
                MenuSpec::item(
                    "Open in New Window",
                    IconName::External,
                    move |this, _, cx| this.view_thread(thread_id, cx),
                )
                .shortcut(OpenInNewWindow),
            );
        }
        entries.extend([
            MenuSpec::Separator,
            MenuSpec::item("Snooze…", IconName::Clock, move |this, window, cx| {
                let snoozed = this.without_drafts(snoozed.clone(), cx);
                let ids = snoozed.iter().map(|thread| thread.id).collect();
                this.open_snooze_picker_for(ids, window, cx)
            })
            .shortcut(SnoozeThread),
            toggle(
                Triage::Read,
                ("Mark as Read", IconName::Mail),
                ("Mark as Unread", IconName::Mail),
            )
            .shortcut(ToggleRead),
            toggle(
                Triage::Pin,
                ("Pin", IconName::Pin),
                ("Unpin", IconName::Pin),
            )
            .shortcut(TogglePin),
            toggle(
                Triage::Star,
                ("Star", IconName::Star),
                ("Unstar", IconName::Star),
            )
            .shortcut(ToggleStar),
            toggle(
                Triage::Mute,
                ("Mute", IconName::VolumeOff),
                ("Unmute", IconName::VolumeOff),
            )
            .shortcut(ToggleMute),
            MenuSpec::Separator,
        ]);
        entries.extend(self.filing_entries(&targets));
        self.open_menu(
            MenuPlacement::At(event.position),
            Some(thread_id),
            entries,
            window,
            cx,
        );
    }
}

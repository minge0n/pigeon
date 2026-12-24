use std::sync::Arc;
use std::time::Duration;

use gpui::{Context, MouseDownEvent, SharedString, Window};
use noon::utils::dissolve::{DissolveEffect, DissolveOptions};
use noon::{IconName, MotionDuration, NoonAppExt, ToastTone};
use pim_core::markdown_mime::ComposeMode;
use pim_core::model::{InboxFilterMode, SystemRole, ThreadId, ThreadSummary};

use crate::bridge::{BackendError, UndoReceipt};
use crate::thread_list::{CompletingThread, DISSOLVE_MS, GapClose, MailFolder};
use crate::workspace::{PigeonWorkspace, UndoEntry, WorkspaceMode};
use crate::workspace_menu::{MenuPlacement, MenuSpec};

const DISSOLVE_INK_WIDTH_PX: f32 = 640.0;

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
            (Self::Done, true) => format!("{count} marked done"),
            (Self::Done, false) => format!("{count} reopened"),
            (Self::Read, true) => format!("{count} marked read"),
            (Self::Read, false) => format!("{count} marked unread"),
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
            self.triage(triage, self.selected_threads(), window, cx);
        }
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

    fn triage(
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
        let results: Vec<_> = targets
            .iter()
            .map(|thread| match triage {
                Triage::Done => backend.set_thread_done(thread.id, turns_on),
                Triage::Read => backend.set_thread_unread(thread.id, !turns_on),
                Triage::Pin => backend.set_thread_pinned(thread.id, turns_on),
                Triage::Star => backend.set_thread_starred(thread.id, turns_on),
                Triage::Mute => backend.set_thread_muted(thread.id, turns_on),
                Triage::Trash => backend.trash_thread(thread.id),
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
        let leaves_list = match triage {
            Triage::Done | Triage::Mute => is_active_inbox && turns_on,
            Triage::Trash => true,
            Triage::Read | Triage::Pin | Triage::Star => false,
        };
        let label = triage.bulk_label(changed.len(), turns_on);
        if leaves_list {
            self.advance_past(&changed, window, cx);
        }
        if triage == Triage::Done && leaves_list {
            self.begin_dissolve(changed, cx);
        }
        self.record_results(results, label, cx);
        self.reload_snapshot(cx);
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
                self.undo_stack.push(UndoEntry::Bulk {
                    label: bulk_label.clone(),
                    receipts,
                });
                self.push_toast(bulk_label, ToastTone::Default, true, cx);
            }
        }
        if let Some(err) = failure {
            self.push_toast(err.to_string(), ToastTone::Error, false, cx);
        }
    }

    /// Opens the conversation that takes the place of the ones about to leave the list: the next
    /// one below them, or else the closest one above.
    pub(crate) fn advance_past(
        &mut self,
        leaving: &[ThreadSummary],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mail.selection.clear();
        let leaves = |id: ThreadId| leaving.iter().any(|thread| thread.id == id);
        if !self.mail.selected.is_some_and(leaves) {
            return;
        }
        let ids = self.selectable_ids();
        let last_leaving = ids.iter().rposition(|id| leaves(*id)).unwrap_or(0);
        let next = ids[last_leaving..]
            .iter()
            .chain(ids[..last_leaving].iter().rev())
            .copied()
            .find(|id| !leaves(*id));
        match next {
            Some(next) => self.select_thread(next, window, cx),
            None => self.mail.selected = None,
        }
    }

    fn begin_dissolve(&mut self, leaving: Vec<ThreadSummary>, cx: &mut Context<Self>) {
        let ink = cx.noon().colors.text_3.opacity(0.45);
        let effect = Arc::new(DissolveEffect::from_rect(
            DISSOLVE_INK_WIDTH_PX,
            self.density.row_height(),
            ink,
            DissolveOptions {
                duration_ms: DISSOLVE_MS,
                collapse: false,
                stagger_ms: 30,
            },
        ));
        let ids: Vec<ThreadId> = leaving.iter().map(|thread| thread.id).collect();
        for summary in leaving {
            let index = self
                .mail
                .threads
                .iter()
                .position(|thread| thread.id == summary.id)
                .unwrap_or(0);
            self.mail.completing.insert(
                summary.id,
                CompletingThread {
                    index,
                    summary,
                    effect: effect.clone(),
                },
            );
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(DISSOLVE_MS))
                .await;
            this.update(cx, |this, cx| this.finish_dissolve(&ids, cx))
                .ok();
            cx.background_executor().timer(MotionDuration::PANEL).await;
            this.update(cx, |this, cx| {
                this.mail.gap_close = None;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn finish_dissolve(&mut self, ids: &[ThreadId], cx: &mut Context<Self>) {
        let finished: Vec<ThreadId> = ids
            .iter()
            .copied()
            .filter(|id| self.mail.completing.remove(id).is_some())
            .collect();
        let removed: Vec<usize> = self
            .mail
            .threads
            .iter()
            .enumerate()
            .filter(|(_, thread)| finished.contains(&thread.id))
            .map(|(index, _)| index)
            .collect();
        self.reload_threads(cx);
        if !removed.is_empty() {
            self.mail.gap_generation += 1;
            self.mail.gap_close = Some(GapClose {
                removed,
                generation: self.mail.gap_generation,
            });
        }
        cx.notify();
    }

    pub(crate) fn filing_entries(&self, targets: &[ThreadSummary]) -> Vec<MenuSpec> {
        let is_spam = self.is_showing(SystemRole::Spam);
        let is_trash = self.is_showing(SystemRole::Trash);
        let (moved, marked) = (targets.to_vec(), targets.to_vec());
        let mut entries = vec![
            MenuSpec::item("Move to…", IconName::Folder, move |this, window, cx| {
                this.open_folder_picker_for(moved.clone(), window, cx)
            })
            .keys("V"),
        ];
        if !is_trash {
            let label = if is_spam { "Not Spam" } else { "Mark as Spam" };
            entries.push(
                MenuSpec::item(label, IconName::AlertCircle, move |this, window, cx| {
                    this.set_spam(marked.clone(), !is_spam, window, cx)
                })
                .keys("!"),
            );
            let trashed = targets.to_vec();
            entries.push(
                MenuSpec::item("Move to Trash", IconName::Trash, move |this, window, cx| {
                    this.triage(Triage::Trash, trashed.clone(), window, cx)
                })
                .keys("#")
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
                .keys("⌥⌘⌫")
                .danger(),
            );
        }
        entries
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
        let is_single = targets.len() == 1;
        let ids: Vec<ThreadId> = targets.iter().map(|thread| thread.id).collect();
        let command = |label: &'static str, icon: IconName, triage: Triage| {
            let targets = targets.clone();
            MenuSpec::item(label, icon, move |this, window, cx| {
                this.triage(triage, targets.clone(), window, cx)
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
                this.open_reply(mode, window, cx);
            })
        };

        let mut entries = vec![
            toggle(
                Triage::Done,
                ("Mark Done", IconName::Check),
                ("Reopen", IconName::Undo),
            )
            .keys("E"),
        ];
        if is_single && self.mail.folder == MailFolder::Drafts {
            entries.push(
                MenuSpec::item(
                    "Edit Draft",
                    IconName::SquarePen,
                    move |this, window, cx| {
                        this.select_thread(thread_id, window, cx);
                        this.resume_draft(window, cx);
                    },
                )
                .keys("↵"),
            );
        } else if is_single {
            entries.extend([
                respond("Reply", IconName::Reply, ComposeMode::Reply).keys("R"),
                respond("Reply All", IconName::ReplyAll, ComposeMode::ReplyAll).keys("A"),
                respond("Forward", IconName::Forward, ComposeMode::Forward).keys("F"),
            ]);
        }
        entries.extend([
            MenuSpec::Separator,
            MenuSpec::item("Snooze…", IconName::Clock, move |this, window, cx| {
                this.open_snooze_picker_for(ids.clone(), window, cx)
            })
            .keys("H"),
            toggle(
                Triage::Read,
                ("Mark Read", IconName::Mail),
                ("Mark Unread", IconName::Mail),
            )
            .keys("U"),
            toggle(
                Triage::Pin,
                ("Pin", IconName::Pin),
                ("Unpin", IconName::Pin),
            )
            .keys("P"),
            toggle(
                Triage::Star,
                ("Star", IconName::Star),
                ("Unstar", IconName::Star),
            )
            .keys("S"),
            toggle(
                Triage::Mute,
                ("Mute", IconName::VolumeOff),
                ("Unmute", IconName::VolumeOff),
            )
            .keys("M"),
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

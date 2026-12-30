use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, Render, SharedString, Window, div, prelude::*, px,
};
use noon::{ConfirmModal, Icon, IconName, NoonAppExt, Radius, ToastTone, TypeScale};
use pigeon_core::model::{
    AccountId, Collection, CollectionId, SystemRole, ThreadId, ThreadSummary,
};

use crate::actions::{CTX_POPOVER, ConfirmItem};
use crate::bridge::{BackendError, UndoReceipt};
use crate::composer::UnsavedEdits;
use crate::composer_window::HeldDrafts;
use crate::folder_picker::{FolderPicker, FolderPickerEvent, takes_mail};
use crate::folder_tree::folder_name;
use crate::platform_text::host;
use crate::thread_list::MailFolder;
use crate::thread_list_triage::conversations;
use crate::workspace::{Overlay, PigeonWorkspace, UndoEntry, WorkspaceMode};

/// Where mail can be filed: a role that every account has, or one folder of one account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Destination {
    Role(SystemRole),
    Folder(AccountId, CollectionId),
}

impl Destination {
    /// `account_id` is `None` for conversations of several accounts.
    pub(crate) fn accepts(self, account_id: Option<AccountId>) -> bool {
        match self {
            Self::Role(_) => true,
            Self::Folder(owner, _) => account_id == Some(owner),
        }
    }
}

/// A thread row on its way to a sidebar folder. It stands for the whole multi-selection when it
/// is part of one.
#[derive(Debug, Clone)]
pub(crate) struct DraggedThreads {
    pub(crate) thread_id: ThreadId,
    /// `None` when the selection spans several accounts.
    pub(crate) account_id: Option<AccountId>,
    pub(crate) count: usize,
}

pub(crate) struct DraggedThreadsLabel {
    text: SharedString,
}

impl DraggedThreadsLabel {
    pub(crate) fn new(dragged: &DraggedThreads) -> Self {
        Self {
            text: format!("Move {}", conversations(dragged.count)).into(),
        }
    }
}

impl Render for DraggedThreadsLabel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        div()
            .h(px(32.0))
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .rounded(px(Radius::MD))
            .border_1()
            .border_color(colors.border_strong)
            .bg(colors.surface)
            .text_size(px(TypeScale::SM))
            .text_color(colors.text_1)
            .child(Icon::new(IconName::Mail).size(14.0).color(colors.text_2))
            .child(self.text.clone())
    }
}

type ConfirmedCommand =
    Rc<dyn Fn(&mut PigeonWorkspace, &mut Window, &mut Context<PigeonWorkspace>)>;

/// A question before something that cannot be undone.
pub struct ConfirmPrompt {
    pub(crate) title: SharedString,
    pub(crate) message: SharedString,
    pub(crate) confirm_label: SharedString,
    pub(crate) run: ConfirmedCommand,
}

fn common_account(threads: &[ThreadSummary]) -> Option<AccountId> {
    let account_id = threads.first()?.account_id;
    threads
        .iter()
        .all(|thread| thread.account_id == account_id)
        .then_some(account_id)
}

impl PigeonWorkspace {
    fn collection(&self, id: CollectionId) -> Option<&Collection> {
        self.collections.iter().find(|folder| folder.id == id)
    }

    fn collection_with_role(&self, account_id: AccountId, role: SystemRole) -> Option<&Collection> {
        self.collections
            .iter()
            .find(|folder| folder.account_id == account_id && folder.system_role == Some(role))
    }

    pub(crate) fn role_of(&self, folder: MailFolder) -> Option<SystemRole> {
        match folder {
            MailFolder::Inbox => Some(SystemRole::Inbox),
            MailFolder::Archive => Some(SystemRole::Archive),
            MailFolder::Sent => Some(SystemRole::Sent),
            MailFolder::Drafts => Some(SystemRole::Drafts),
            MailFolder::Spam => Some(SystemRole::Spam),
            MailFolder::Trash => Some(SystemRole::Trash),
            MailFolder::Collection(_, id) => self.collection(id)?.system_role,
            MailFolder::Starred | MailFolder::Pinned | MailFolder::Snoozed => None,
        }
    }

    /// The sidebar folder where the user finds a thread now.
    pub(crate) fn folder_holding(&self, thread: &ThreadSummary) -> MailFolder {
        if thread.in_trash_only {
            return MailFolder::Trash;
        }
        if self.holds_only_drafts(thread.id) {
            return MailFolder::Drafts;
        }
        if thread.snoozed_until.is_some() {
            return MailFolder::Snoozed;
        }
        if thread.in_inbox {
            return MailFolder::Inbox;
        }
        let home = self.backend.home_folder(thread.id);
        match home.and_then(|id| self.collection(id)) {
            Some(folder) if folder.system_role == Some(SystemRole::Spam) => MailFolder::Spam,
            Some(folder) if folder.system_role.is_none() => {
                MailFolder::Collection(thread.account_id, folder.id)
            }
            _ if thread.is_done_archived => MailFolder::Archive,
            Some(folder) => MailFolder::Collection(thread.account_id, folder.id),
            None => MailFolder::Sent,
        }
    }

    /// Whether the user wrote all of a conversation and has sent none of it.
    fn holds_only_drafts(&self, thread_id: ThreadId) -> bool {
        let messages = self.backend.thread_messages(thread_id);
        !messages.is_empty() && messages.iter().all(|message| message.is_draft)
    }

    /// Whether these are drafts to the user, as [`Self::offers_draft_actions`] says for the open
    /// one. In the Drafts folder that is also true for an answer to received mail.
    pub(crate) fn are_drafts(&self, targets: &[ThreadSummary]) -> bool {
        self.is_showing(SystemRole::Drafts)
            || !targets.is_empty() && targets.iter().all(|it| self.holds_only_drafts(it.id))
    }

    /// The conversations that can be filed. Says so when all of them are drafts.
    pub(crate) fn without_drafts(
        &mut self,
        mut targets: Vec<ThreadSummary>,
        cx: &mut Context<Self>,
    ) -> Vec<ThreadSummary> {
        if targets.is_empty() {
            return targets;
        }
        let shows_drafts = self.is_showing(SystemRole::Drafts);
        targets.retain(|thread| !shows_drafts && !self.holds_only_drafts(thread.id));
        if targets.is_empty() {
            self.refuse_for_drafts(cx);
        }
        targets
    }

    pub(crate) fn refuse_for_drafts(&mut self, cx: &mut Context<Self>) {
        let message = "Drafts can't be filed or answered";
        self.push_toast(message, ToastTone::Default, false, cx);
    }

    pub(crate) fn is_showing(&self, role: SystemRole) -> bool {
        self.role_of(self.mail.folder) == Some(role)
    }

    /// Where a drop on this sidebar folder files mail, or `None` when it takes none.
    pub(crate) fn destination_of(
        &self,
        folder: MailFolder,
        account_id: Option<AccountId>,
    ) -> Option<Destination> {
        match folder {
            MailFolder::Collection(account_id, id) => {
                takes_mail(self.role_of(folder)).then_some(Destination::Folder(account_id, id))
            }
            MailFolder::Inbox => match account_id {
                Some(account_id) => self
                    .collection_with_role(account_id, SystemRole::Inbox)
                    .map(|inbox| Destination::Folder(account_id, inbox.id)),
                None => Some(Destination::Role(SystemRole::Inbox)),
            },
            MailFolder::Archive | MailFolder::Spam | MailFolder::Trash => {
                self.role_of(folder).map(Destination::Role)
            }
            MailFolder::Starred
            | MailFolder::Pinned
            | MailFolder::Snoozed
            | MailFolder::Sent
            | MailFolder::Drafts => None,
        }
    }

    pub(crate) fn dragged_threads(&self, thread: &ThreadSummary) -> DraggedThreads {
        if !self.mail.selection.contains(thread.id) {
            return DraggedThreads {
                thread_id: thread.id,
                account_id: Some(thread.account_id),
                count: 1,
            };
        }
        let targets = self.selected_threads();
        DraggedThreads {
            thread_id: thread.id,
            account_id: common_account(&targets),
            count: targets.len(),
        }
    }

    pub(crate) fn drop_threads(
        &mut self,
        dragged: &DraggedThreads,
        destination: Destination,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets = if self.mail.selection.contains(dragged.thread_id) {
            self.selected_threads()
        } else {
            let mut threads = self.mail.threads.iter();
            threads
                .find(|thread| thread.id == dragged.thread_id)
                .cloned()
                .into_iter()
                .collect()
        };
        if self.destination_role(destination) == Some(SystemRole::Trash)
            && self.are_drafts(&targets)
        {
            self.delete_drafts(&targets, window, cx);
            return;
        }
        let targets = self.without_drafts(targets, cx);
        self.file_threads(targets, destination, window, cx);
    }

    fn file_thread(
        &self,
        thread: &ThreadSummary,
        destination: Destination,
    ) -> Result<UndoReceipt, BackendError> {
        let folder = match destination {
            Destination::Role(role) => self
                .collection_with_role(thread.account_id, role)
                .map(|folder| folder.id),
            Destination::Folder(_, id) => Some(id),
        };
        match (self.destination_role(destination), folder) {
            (Some(SystemRole::Spam), _) => self.backend.set_thread_spam(thread.id, true),
            (Some(SystemRole::Trash), _) => self.backend.trash_thread(thread.id),
            (_, Some(folder)) => self.backend.move_thread(thread.id, folder),
            (role, None) => self
                .backend
                .set_thread_done(thread.id, role == Some(SystemRole::Archive)),
        }
    }

    fn destination_role(&self, destination: Destination) -> Option<SystemRole> {
        match destination {
            Destination::Role(role) => Some(role),
            Destination::Folder(_, id) => self.collection(id)?.system_role,
        }
    }

    fn destination_name(&self, destination: Destination) -> String {
        match destination {
            Destination::Role(SystemRole::Inbox) => "Inbox".to_string(),
            Destination::Role(SystemRole::Archive) => "Archive".to_string(),
            Destination::Role(SystemRole::Spam) => "Spam".to_string(),
            Destination::Role(_) => "Trash".to_string(),
            Destination::Folder(_, id) => self
                .collection(id)
                .map_or_else(|| "folder".to_string(), |it| folder_name(it).to_string()),
        }
    }

    pub(crate) fn file_threads(
        &mut self,
        targets: Vec<ThreadSummary>,
        destination: Destination,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if targets.is_empty() {
            return;
        }
        let drafts = if self.destination_role(destination) == Some(SystemRole::Trash) {
            HeldDrafts::of(&targets, UnsavedEdits::Save, cx)
        } else {
            HeldDrafts::default()
        };
        let results: Vec<_> = targets
            .iter()
            .map(|thread| {
                drafts.ensure_saved(thread.id)?;
                self.file_thread(thread, destination)
            })
            .collect();
        let moved = succeeded(&targets, &results);
        drafts.close_those_of(&moved, cx);
        self.advance_past(&moved, window, cx);
        let label = format!(
            "{} moved to {}",
            conversations(moved.len()),
            self.destination_name(destination)
        );
        self.finish_filing(results, label, window, cx);
    }

    fn finish_filing(
        &mut self,
        results: Vec<Result<UndoReceipt, BackendError>>,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.record_results(results, label.into(), cx);
        self.reload_snapshot(cx);
        self.ensure_valid_focus(window, cx);
        cx.notify();
    }

    /// `!` works both ways: in Spam it brings mail back to the inbox.
    pub(crate) fn toggle_spam(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == WorkspaceMode::Mail {
            let is_spam = !self.is_showing(SystemRole::Spam);
            let targets = self.without_drafts(self.selected_threads(), cx);
            self.set_spam(targets, is_spam, window, cx);
        }
    }

    pub(crate) fn set_spam(
        &mut self,
        targets: Vec<ThreadSummary>,
        is_spam: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if targets.is_empty() {
            return;
        }
        let results: Vec<_> = targets
            .iter()
            .map(|thread| self.backend.set_thread_spam(thread.id, is_spam))
            .collect();
        let moved = succeeded(&targets, &results);
        self.advance_past(&moved, window, cx);
        let place = if is_spam { "Spam" } else { "Inbox" };
        let label = format!("{} moved to {place}", conversations(moved.len()));
        self.finish_filing(results, label, window, cx);
        if is_spam && !moved.is_empty() {
            self.leave_viewer(window, cx);
        }
    }

    pub(crate) fn open_folder_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == WorkspaceMode::Mail {
            let targets = self.without_drafts(self.selected_threads(), cx);
            self.open_folder_picker_for(targets, window, cx);
        }
    }

    pub(crate) fn open_folder_picker_for(
        &mut self,
        targets: Vec<ThreadSummary>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if targets.is_empty() {
            return;
        }
        let Some(account_id) = common_account(&targets) else {
            self.push_toast(
                "To move conversations to a folder, select them from one account.",
                ToastTone::Default,
                false,
                cx,
            );
            return;
        };
        let current = match self.mail.folder {
            MailFolder::Collection(_, id) => Some(id),
            folder => self
                .role_of(folder)
                .and_then(|role| self.collection_with_role(account_id, role))
                .map(|folder| folder.id),
        };
        let picker =
            cx.new(|cx| FolderPicker::new(account_id, &self.collections, current, window, cx));
        let subscription = cx.subscribe_in(
            &picker,
            window,
            move |this, _: &Entity<FolderPicker>, event, window, cx| match event {
                FolderPickerEvent::Dismissed => this.close_overlay(window, cx),
                FolderPickerEvent::Picked(folder) => {
                    let destination = Destination::Folder(account_id, *folder);
                    this.close_overlay(window, cx);
                    this.file_threads(targets.clone(), destination, window, cx);
                }
            },
        );
        self.subscriptions.push(subscription);
        self.overlay = Some(Overlay::FolderPicker(picker));
        self.focus_primary(window, cx);
        cx.notify();
    }

    pub fn folder_picker(&self) -> Option<&Entity<FolderPicker>> {
        match &self.overlay {
            Some(Overlay::FolderPicker(picker)) => Some(picker),
            _ => None,
        }
    }

    pub fn confirmation(&self) -> Option<SharedString> {
        match &self.overlay {
            Some(Overlay::Confirm(prompt)) => Some(prompt.title.clone()),
            _ => None,
        }
    }

    pub(crate) fn ask_first(
        &mut self,
        prompt: ConfirmPrompt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.overlay = Some(Overlay::Confirm(prompt));
        self.focus_primary(window, cx);
        cx.notify();
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Overlay::Confirm(prompt)) = &self.overlay else {
            return;
        };
        let run = prompt.run.clone();
        self.close_overlay(window, cx);
        run(self, window, cx);
    }

    pub(crate) fn render_confirmation(
        &self,
        prompt: &ConfirmPrompt,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .debug_selector(|| "confirm-prompt".to_string())
            .key_context(CTX_POPOVER)
            .track_focus(&self.popover_focus)
            .w_full()
            .flex()
            .justify_center()
            .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| this.confirm(window, cx)))
            .child(
                ConfirmModal::new(
                    prompt.title.clone(),
                    prompt.message.clone(),
                    prompt.confirm_label.clone(),
                )
                .destructive(true)
                .on_confirm(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.confirm(window, cx)),
                )
                .on_cancel(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.close_overlay(window, cx)),
                ),
            )
            .into_any_element()
    }

    pub(crate) fn delete_selected_forever(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == WorkspaceMode::Mail {
            self.ask_to_delete_forever(self.selected_threads(), window, cx);
        }
    }

    pub(crate) fn ask_to_delete_forever(
        &mut self,
        targets: Vec<ThreadSummary>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if targets.is_empty() {
            return;
        }
        if !self.is_showing(SystemRole::Trash) && !self.is_showing(SystemRole::Spam) {
            self.push_toast(
                "Only mail in Trash or Spam can be deleted forever",
                ToastTone::Default,
                false,
                cx,
            );
            return;
        }
        let what = match targets.len() {
            1 => "this conversation".to_string(),
            count => conversations(count),
        };
        let prompt = ConfirmPrompt {
            title: format!("Delete {what} forever?").into(),
            message: match targets.len() {
                1 => "This also deletes it from the server. You can't undo this.",
                _ => "This also deletes them from the server. You can't undo this.",
            }
            .into(),
            confirm_label: "Delete Forever".into(),
            run: Rc::new(move |this, window, cx| this.delete_forever(&targets, window, cx)),
        };
        self.ask_first(prompt, window, cx);
    }

    fn delete_forever(
        &mut self,
        targets: &[ThreadSummary],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let drafts = HeldDrafts::of(targets, UnsavedEdits::Drop, cx);
        let results: Vec<_> = targets
            .iter()
            .map(|thread| self.backend.delete_thread_forever(thread.id))
            .collect();
        let deleted = succeeded(targets, &results);
        drafts.close_those_of(&deleted, cx);
        self.advance_past(&deleted, window, cx);
        self.forget_undo_of(&deleted);
        if !deleted.is_empty() {
            let message = format!("{} deleted forever", conversations(deleted.len()));
            self.push_toast(message, ToastTone::Default, false, cx);
        }
        if let Some(err) = results.into_iter().find_map(Result::err) {
            self.push_toast(err.to_string(), ToastTone::Error, false, cx);
        }
        self.reload_snapshot(cx);
        self.ensure_valid_focus(window, cx);
        cx.notify();
        if !deleted.is_empty() {
            self.leave_viewer(window, cx);
        }
    }

    /// A change of a conversation that no longer exists cannot be taken back.
    fn forget_undo_of(&mut self, deleted: &[ThreadSummary]) {
        let deleted: HashSet<ThreadId> = deleted.iter().map(|thread| thread.id).collect();
        let is_gone = |receipt: &UndoReceipt| deleted.contains(&receipt.previous_summary.id);
        self.undo_stack.retain_mut(|entry| match entry {
            UndoEntry::Mutation(receipt) => !is_gone(receipt),
            UndoEntry::Bulk(receipts) => {
                receipts.retain(|receipt| !is_gone(receipt));
                !receipts.is_empty()
            }
            UndoEntry::Send(_)
            | UndoEntry::DiscardedDraft(_)
            | UndoEntry::DiscardedDrafts(_)
            | UndoEntry::Calendar(_) => true,
        });
    }

    /// Empties Trash or Spam, in one account or in all.
    pub(crate) fn ask_to_empty(
        &mut self,
        role: SystemRole,
        account_id: Option<AccountId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mail_accounts.is_empty() {
            self.push_toast("No mail account connected", ToastTone::Default, false, cx);
            return;
        }
        let (name, count) = match role {
            SystemRole::Spam => ("Spam", self.folder_counts.spam),
            _ => ("Trash", self.folder_counts.trash),
        };
        let count = match account_id {
            Some(account_id) => self
                .collection_with_role(account_id, role)
                .map_or(0, |folder| folder.total_threads as usize),
            None => count,
        };
        let account = account_id
            .filter(|_| self.mail_accounts.len() > 1)
            .and_then(|id| self.mail_accounts.iter().find(|account| account.id == id));
        let place = match account {
            Some(account) => format!(" in {}", account.primary_email),
            None if self.mail_accounts.len() > 1 => " in all accounts".to_string(),
            None => String::new(),
        };
        let what = if count == 0 {
            "Everything".to_string()
        } else {
            conversations(count)
        };
        let prompt = ConfirmPrompt {
            title: format!("Empty {name}?").into(),
            message: format!(
                "{what} in {name}{place} will be deleted from this {} and the server. You can't \
                 undo this.",
                host!(computer)
            )
            .into(),
            confirm_label: format!("Empty {name}").into(),
            run: Rc::new(move |this, _, cx| this.empty_folder(role, account_id, cx)),
        };
        self.ask_first(prompt, window, cx);
    }

    fn empty_folder(
        &mut self,
        role: SystemRole,
        account_id: Option<AccountId>,
        cx: &mut Context<Self>,
    ) {
        let backend = self.backend.clone();
        let emptied = cx.background_executor().spawn(async move {
            match role {
                SystemRole::Spam => backend.empty_spam(account_id),
                _ => backend.empty_trash(account_id),
            }
        });
        cx.spawn(async move |this, cx| {
            let emptied = emptied.await;
            this.update(cx, |this, cx| {
                match emptied {
                    Ok(count) => {
                        let message = format!("{} deleted forever", conversations(count));
                        this.push_toast(message, ToastTone::Default, false, cx);
                    }
                    Err(err) => this.push_toast(err.to_string(), ToastTone::Error, false, cx),
                }
                this.reload_snapshot(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

fn succeeded<T>(
    targets: &[ThreadSummary],
    results: &[Result<T, BackendError>],
) -> Vec<ThreadSummary> {
    targets
        .iter()
        .zip(results)
        .filter(|(_, result)| result.is_ok())
        .map(|(thread, _)| thread.clone())
        .collect()
}

pub(crate) fn drag_label(dragged: &DraggedThreads, cx: &mut App) -> Entity<DraggedThreadsLabel> {
    cx.new(|_| DraggedThreadsLabel::new(dragged))
}

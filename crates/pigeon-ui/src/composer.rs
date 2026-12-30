use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use gpui::{
    App, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable, PathPromptOptions,
    Pixels, SharedString, Subscription, Task, Window, prelude::*, px,
};
use pigeon_core::email_ast::{EmailAst, EmailBodyInput, build_email_ast};
use pigeon_core::markdown_mime::{ComposeMode, compile_markdown_to_mime};
use pigeon_core::mime::OutgoingAttachment;
use pigeon_core::model::{
    Account, AccountId, AttachmentMeta, EmailAddress, MessageId, SignatureTemplate, ThreadId,
    ThreadSummary, normalize_filename_nfc,
};
use pigeon_core::text_buffer::TextEdit;

use crate::ai::AiFeatures;
use crate::attachment_files::{
    AttachmentBatch, MAX_TOTAL_ATTACHMENT_BYTES, pasted_images, pasted_paths, read_attachments,
};
use crate::bridge::{
    BackendError, ComposerDraftPayload, MailUiBackend, MessageDetail, SendQueuedReceipt,
    ThreadDetail,
};
use crate::composer_assist::ComposerAssist;
use crate::composer_autosave::DraftSlot;
pub(crate) use crate::composer_draft::draft_of_message;
use crate::composer_draft::{
    blank_draft, default_sender, mailto_draft, response_draft, signature_block, signature_html,
    signature_of_draft,
};
pub use crate::composer_draft::{blocks_to_plain_text, draft_from_saved_message};
use crate::composer_format::{MarkdownFormat, continue_block, shift_list_level, toggle_format};
use crate::external_urls::open_external_web_url;
use crate::multiline_input::{MultilineInputEvent, MultilineTextInput};
use crate::preferences::{PreferenceStore, Preferences};
use crate::reader_body::{MessageBodyHost, QuoteKey};
use crate::recipient_field::{RecipientField, RecipientFieldEvent, is_deliverable};
use crate::select::{Select, SelectEvent, SelectOption};
use crate::text_input::{TextInput, TextInputEvent};
use crate::webview::MailtoTarget;

const CONTACT_POOL_LIMIT: usize = 500;
pub(crate) const MIN_BODY_HEIGHT: f32 = 88.0;
pub const AUTOSAVE_DELAY: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone)]
pub enum ComposeRequest {
    New,
    Mailto(MailtoTarget),
    Respond {
        mode: ComposeMode,
        thread: Box<ThreadDetail>,
        /// The message to answer or forward. `None` picks the newest one.
        message_id: Option<MessageId>,
    },
    Restore(Box<ComposerDraftPayload>),
}

/// What a composer opens with.
#[derive(Debug, Clone)]
pub struct ComposerStart {
    pub(crate) draft: ComposerDraftPayload,
    /// Whether the draft holds something that no mailbox has yet.
    is_unsaved: bool,
    forwarded: Vec<AttachmentMeta>,
}

impl ComposeRequest {
    /// Returns `None` when there is no account to write from.
    pub fn prepare(self, accounts: &[Account], cx: &App) -> Option<ComposerStart> {
        let mut forwarded = Vec::new();
        let (draft, is_unsaved) = match self {
            Self::New => {
                let sender = default_sender(accounts, cx)?;
                (blank_draft(sender, ComposeMode::New, cx), false)
            }
            Self::Mailto(target) => {
                let sender = default_sender(accounts, cx)?;
                (mailto_draft(sender, target, cx), false)
            }
            Self::Respond {
                mode,
                thread,
                message_id,
            } => {
                let parent = answered_message(&thread, message_id);
                if let Some(parent) = parent
                    && mode == ComposeMode::Forward
                {
                    forwarded = attachments_of(&thread, parent.message.id);
                }
                (response_draft(accounts, mode, &thread, parent, cx)?, false)
            }
            Self::Restore(draft) => {
                let is_unsaved = draft.draft_message_id.is_none();
                (*draft, is_unsaved)
            }
        };
        (!accounts.is_empty()).then_some(ComposerStart {
            draft,
            is_unsaved,
            forwarded,
        })
    }
}

#[derive(Debug, Clone)]
pub enum ComposerEvent {
    Closed {
        draft_saved: bool,
    },
    /// Carries the discarded message, unless it was still empty, so the user can take it back.
    Discarded(Option<Box<ComposerDraftPayload>>),
    Sent(Box<SendQueuedReceipt>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ComposerPane {
    #[default]
    Write,
    Preview,
}

const DRAFT_NOT_SAVED: &str = "Couldn't save the draft. Try again.";

/// What happens to the edits of a draft that is about to leave its folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnsavedEdits {
    Save,
    Drop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftStatus {
    Unsaved,
    Saving,
    Saved,
    Failed,
}

pub struct Composer {
    slot: Arc<DraftSlot>,
    backend: Arc<dyn MailUiBackend>,
    pub(crate) accounts: Vec<Account>,
    pub(crate) draft: ComposerDraftPayload,
    /// The account whose mailbox holds the conversation this message answers.
    thread_account: AccountId,
    pub(crate) signature: Option<SignatureTemplate>,
    /// The signature Pigeon last put into the text. The user may have changed the text since. `None`
    /// when a restored draft ends in something else.
    placed_signature: Option<String>,
    /// Whether the user chose the signature, so that another sender keeps it.
    has_chosen_signature: bool,
    pub(crate) signature_picker: Entity<Select>,
    /// What the picker offers after "No signature".
    signature_choices: Vec<SignatureTemplate>,
    was_edited: bool,
    has_unsaved_edits: bool,
    pub(crate) draft_status: DraftStatus,
    autosave: Option<Task<()>>,
    pub(crate) to: Entity<RecipientField>,
    pub(crate) cc: Entity<RecipientField>,
    pub(crate) bcc: Entity<RecipientField>,
    pub(crate) subject: Entity<TextInput>,
    pub(crate) body: Entity<MultilineTextInput>,
    pub(crate) shows_copies: bool,
    active_input: FocusHandle,
    pub(crate) pane: ComposerPane,
    pub(crate) preview: Option<EmailAst>,
    pub(crate) preview_open_quotes: HashSet<QuoteKey>,
    pub(crate) preview_id: MessageId,
    pub(crate) preview_focus: FocusHandle,
    pub(crate) from_menu: Option<usize>,
    pub(crate) from_menu_focus: FocusHandle,
    pub(crate) assist: ComposerAssist,
    pub(crate) loading_attachments: usize,
    pub(crate) is_sending: bool,
    pub(crate) error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ComposerEvent> for Composer {}

impl Composer {
    pub fn open(
        backend: Arc<dyn MailUiBackend>,
        accounts: Vec<Account>,
        start: ComposerStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut composer = Self::new(backend, accounts, start.draft, window, cx);
        if start.is_unsaved {
            composer.mark_edited(cx);
        }
        composer.attach_forwarded(start.forwarded, window, cx);
        composer
    }

    fn new(
        backend: Arc<dyn MailUiBackend>,
        accounts: Vec<Account>,
        mut draft: ComposerDraftPayload,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let sender = accounts
            .iter()
            .find(|account| account.id == draft.account_id);
        let preferences = Preferences::global(cx);
        let expects_text_signature = sender
            .and_then(|sender| preferences.resolve_signature_for(sender, draft.mode))
            .is_some_and(|signature| !signature.is_html);
        let signature = signature_of_draft(&mut draft, sender, preferences);
        let placed_signature = match &signature {
            Some(signature) => Some(signature_block(Some(signature))),
            None if expects_text_signature => None,
            None => Some(String::new()),
        };
        let signature_picker = cx.new(|cx| {
            Select::new("composer-signature", "Signature", Vec::new(), 0, cx)
                .quiet()
                .prefix("Signature")
        });
        let contacts: Rc<[_]> = backend.search_contacts("", CONTACT_POOL_LIMIT).into();
        let recipient_field =
            |label, addresses: &[EmailAddress], window: &mut Window, cx: &mut App| {
                cx.new(|cx| {
                    RecipientField::new(label, contacts.clone(), addresses.to_vec(), window, cx)
                })
            };
        let to = recipient_field("To", &draft.to, window, cx);
        let cc = recipient_field("Cc", &draft.cc, window, cx);
        let bcc = recipient_field("Bcc", &draft.bcc, window, cx);
        let subject = cx.new(|cx| {
            let mut input = TextInput::new("Subject", window, cx).with_borderless(true);
            input.set_text(draft.subject.clone(), window, cx);
            input
        });
        let body = cx.new(|cx| {
            let mut input =
                MultilineTextInput::new("Message", px(MIN_BODY_HEIGHT), Pixels::MAX, window, cx)
                    .filling()
                    .with_newline_rule(continue_block);
            input.set_text(&draft.markdown_body, window, cx);
            input
        });

        let active_input = if draft.to.is_empty() {
            to.focus_handle(cx)
        } else if draft.mode == ComposeMode::New && draft.subject.is_empty() {
            subject.focus_handle(cx)
        } else {
            body.focus_handle(cx)
        };
        let mut subscriptions = vec![
            cx.subscribe_in(&subject, window, Self::on_subject_event),
            cx.subscribe_in(&body, window, Self::on_body_event),
            cx.subscribe_in(&signature_picker, window, Self::on_signature_picked),
            cx.observe_global::<PreferenceStore>(|this, cx| this.refresh_signature_choices(cx)),
            cx.observe_global::<AiFeatures>(Self::follow_ai),
        ];
        for field in [&to, &cc, &bcc] {
            subscriptions.push(cx.subscribe_in(field, window, Self::on_recipient_event));
        }
        for handle in [
            to.focus_handle(cx),
            cc.focus_handle(cx),
            bcc.focus_handle(cx),
            subject.focus_handle(cx),
            body.focus_handle(cx),
        ] {
            let focused = handle.clone();
            subscriptions.push(cx.on_focus(&handle, window, move |this, _, _| {
                this.active_input = focused.clone();
            }));
        }

        let mut composer = Self {
            slot: Arc::new(DraftSlot::new(backend.clone(), &draft)),
            backend,
            accounts,
            shows_copies: !draft.cc.is_empty() || !draft.bcc.is_empty(),
            thread_account: draft.account_id,
            signature,
            placed_signature,
            has_chosen_signature: false,
            signature_picker,
            signature_choices: Vec::new(),
            draft_status: if draft.draft_message_id.is_some() {
                DraftStatus::Saved
            } else {
                DraftStatus::Unsaved
            },
            draft,
            was_edited: false,
            has_unsaved_edits: false,
            autosave: None,
            to,
            cc,
            bcc,
            subject,
            body,
            active_input,
            pane: ComposerPane::Write,
            preview: None,
            preview_open_quotes: HashSet::new(),
            preview_id: MessageId::new_v7(),
            preview_focus: cx.focus_handle(),
            from_menu: None,
            from_menu_focus: cx.focus_handle(),
            assist: ComposerAssist::new(cx),
            loading_attachments: 0,
            is_sending: false,
            error: None,
            _subscriptions: subscriptions,
        };
        composer.refresh_signature_choices(cx);
        composer
    }

    /// The name of the window: the subject, once there is one.
    pub(crate) fn window_title(&self, cx: &App) -> String {
        let subject = self.subject.read(cx).text().trim();
        if subject.is_empty() {
            self.kind().to_string()
        } else {
            subject.to_string()
        }
    }

    pub(crate) fn kind(&self) -> &'static str {
        match self.draft.mode {
            ComposeMode::New => "New Message",
            ComposeMode::Reply => "Reply",
            ComposeMode::ReplyAll => "Reply All",
            ComposeMode::Forward => "Forward",
        }
    }

    pub fn body_text(&self, cx: &App) -> String {
        self.body.read(cx).text().to_string()
    }

    pub fn body(&self) -> &Entity<MultilineTextInput> {
        &self.body
    }

    pub fn recipients(&self, cx: &App) -> Vec<EmailAddress> {
        self.to.read(cx).recipients(cx)
    }

    pub fn attachment_names(&self) -> Vec<String> {
        self.draft
            .attachments
            .iter()
            .map(|file| file.filename.clone())
            .collect()
    }

    pub fn account_id(&self) -> AccountId {
        self.draft.account_id
    }

    pub fn pane(&self) -> ComposerPane {
        self.pane
    }

    pub fn preview(&self) -> Option<&EmailAst> {
        self.preview.as_ref()
    }

    pub fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    pub fn draft_status(&self) -> DraftStatus {
        self.draft_status
    }

    /// The stored draft this composer is editing, which the conversation should not also show.
    pub fn saved_draft_id(&self) -> Option<MessageId> {
        self.slot.saved_message_id()
    }

    /// A finished recipient that no server would accept, across all three fields.
    pub fn invalid_recipient(&self, cx: &App) -> Option<String> {
        [&self.to, &self.cc, &self.bcc]
            .into_iter()
            .find_map(|field| field.read(cx).invalid_recipient())
            .map(|address| address.email.clone())
    }

    pub(crate) fn shows_subject(&self) -> bool {
        !matches!(self.draft.mode, ComposeMode::Reply | ComposeMode::ReplyAll)
    }

    /// The fields on screen, in tab order.
    fn tab_order(&self, cx: &App) -> Vec<FocusHandle> {
        let mut order = vec![self.to.focus_handle(cx)];
        if self.shows_copies {
            order.extend([self.cc.focus_handle(cx), self.bcc.focus_handle(cx)]);
        }
        if self.shows_subject() {
            order.push(self.subject.focus_handle(cx));
        }
        order.push(match self.pane {
            ComposerPane::Write => self.body.focus_handle(cx),
            ComposerPane::Preview => self.preview_focus.clone(),
        });
        order
    }

    fn focus_beside(
        &self,
        current: FocusHandle,
        step: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let order = self.tab_order(cx);
        let index = order
            .iter()
            .position(|handle| *handle == current)
            .unwrap_or(0);
        let next = (index as isize + step).rem_euclid(order.len() as isize) as usize;
        order[next].focus(window, cx);
    }

    fn mark_edited(&mut self, cx: &mut Context<Self>) {
        self.was_edited = true;
        self.has_unsaved_edits = true;
        self.error = None;
        self.schedule_autosave(cx);
        cx.notify();
    }

    fn on_recipient_event(
        &mut self,
        field: &Entity<RecipientField>,
        event: &RecipientFieldEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            RecipientFieldEvent::Changed => self.mark_edited(cx),
            RecipientFieldEvent::Advance => {
                self.focus_beside(field.focus_handle(cx), 1, window, cx)
            }
            RecipientFieldEvent::Retreat => {
                self.focus_beside(field.focus_handle(cx), -1, window, cx)
            }
            RecipientFieldEvent::Cancelled => {
                self.close(window, cx);
            }
        }
    }

    fn on_subject_event(
        &mut self,
        subject: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed(_) => self.mark_edited(cx),
            TextInputEvent::Submitted(_) | TextInputEvent::TabPressed => {
                self.focus_beside(subject.focus_handle(cx), 1, window, cx)
            }
            TextInputEvent::BackTabPressed => {
                self.focus_beside(subject.focus_handle(cx), -1, window, cx)
            }
            TextInputEvent::Cancelled => {
                self.close(window, cx);
            }
            TextInputEvent::BackspaceOnEmpty => {}
        }
    }

    fn on_body_event(
        &mut self,
        body: &Entity<MultilineTextInput>,
        event: &MultilineInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            MultilineInputEvent::Changed => self.mark_edited(cx),
            MultilineInputEvent::Cancelled => {
                self.close(window, cx);
            }
            MultilineInputEvent::TabPressed => {
                if !self.shift_list_level(true, window, cx) {
                    body.update(cx, |body, cx| body.insert_text("  ", window, cx));
                }
            }
            MultilineInputEvent::BackTabPressed => {
                if !self.shift_list_level(false, window, cx) {
                    self.focus_beside(body.focus_handle(cx), -1, window, cx);
                }
            }
            MultilineInputEvent::PastedFiles(item) => self.attach_pasted(item.clone(), window, cx),
            MultilineInputEvent::Submitted | MultilineInputEvent::SelectionChanged => {}
        }
    }

    fn shift_list_level(
        &mut self,
        deeper: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.body.update(cx, |body, cx| {
            let edit = shift_list_level(body.text(), body.selected_range_utf8(), deeper);
            let is_list = edit.is_some();
            if let Some(edit) = edit {
                body.apply_edit(edit, window, cx);
            }
            is_list
        })
    }

    pub(crate) fn format(
        &mut self,
        format: MarkdownFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pane == ComposerPane::Preview {
            return;
        }
        self.body.update(cx, |body, cx| {
            body.commit_preedit(window, cx);
            if let Some(edit) = toggle_format(format, body.text(), body.selected_range_utf8()) {
                body.apply_edit(edit, window, cx);
            }
            body.focus_handle(cx).focus(window, cx);
        });
    }

    /// Formatting keys belong to the message text. In the other fields they do nothing.
    pub(crate) fn format_from_keyboard(
        &mut self,
        format: MarkdownFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.body.focus_handle(cx).is_focused(window) {
            self.format(format, window, cx);
        }
    }

    pub(crate) fn set_pane(
        &mut self,
        pane: ComposerPane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pane == pane {
            return;
        }
        self.pane = pane;
        match pane {
            ComposerPane::Write => {
                self.preview = None;
                self.body.focus_handle(cx).focus(window, cx);
            }
            ComposerPane::Preview => {
                self.body.update(cx, |body, cx| {
                    body.commit_preedit(window, cx);
                });
                self.refresh_preview(cx);
                self.preview_focus.focus(window, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn toggle_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pane = match self.pane {
            ComposerPane::Write => ComposerPane::Preview,
            ComposerPane::Preview => ComposerPane::Write,
        };
        self.set_pane(pane, window, cx);
    }

    /// Runs the message through the same Markdown, MIME, and reader steps a sent one takes.
    fn refresh_preview(&mut self, cx: &App) {
        let Some(account) = self.sending_account() else {
            return;
        };
        let draft = ComposerDraftPayload {
            attachments: Vec::new(),
            ..self.current_draft(cx)
        };
        self.preview = compile_markdown_to_mime(&draft.compose_request(account, Utc::now()))
            .ok()
            .map(|compiled| {
                build_email_ast(&EmailBodyInput {
                    html: Some(&compiled.text_html),
                    plain_text: Some(&compiled.text_plain),
                    known_cids: &Default::default(),
                    calendar_banner: None,
                })
            });
    }

    pub(crate) fn toggle_quoted_original(&mut self, cx: &mut Context<Self>) {
        let Some(quote) = &mut self.draft.quoted_context else {
            return;
        };
        quote.include_in_send = !quote.include_in_send;
        if self.pane == ComposerPane::Preview {
            self.refresh_preview(cx);
        }
        self.mark_edited(cx);
    }

    pub(crate) fn sending_account(&self) -> Option<&Account> {
        self.accounts
            .iter()
            .find(|account| account.id == self.draft.account_id)
    }

    /// Sends from another account, and swaps the signature when the user left it as it was.
    pub(crate) fn set_account(
        &mut self,
        account_id: AccountId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.draft.account_id == account_id {
            return;
        }
        self.draft.account_id = account_id;
        if !self.has_chosen_signature {
            let signature = self.default_signature(cx);
            self.place_signature(signature, window, cx);
        }
        if self.pane == ComposerPane::Preview {
            self.refresh_preview(cx);
        }
        self.mark_edited(cx);
    }

    fn default_signature(&self, cx: &App) -> Option<SignatureTemplate> {
        let sender = self.sending_account()?;
        Preferences::global(cx).resolve_signature_for(sender, self.draft.mode)
    }

    fn refresh_signature_choices(&mut self, cx: &mut Context<Self>) {
        let mut choices: Vec<SignatureTemplate> = Preferences::global(cx)
            .signature_templates
            .iter()
            .filter(|template| !template.is_empty())
            .cloned()
            .collect();
        for extra in [self.default_signature(cx), self.signature.clone()] {
            if let Some(extra) = extra
                && choices.iter().all(|choice| choice.id != extra.id)
            {
                choices.push(extra);
            }
        }
        let selected = self
            .signature
            .as_ref()
            .and_then(|signature| choices.iter().position(|choice| choice.id == signature.id))
            .map_or(0, |index| index + 1);
        let options = std::iter::once(SelectOption::new("No signature"))
            .chain(choices.iter().map(|choice| {
                let option = SelectOption::new(choice.name.clone());
                if choice.is_html {
                    option.hint("HTML")
                } else {
                    option
                }
            }))
            .collect();
        self.signature_choices = choices;
        self.signature_picker
            .update(cx, |picker, cx| picker.set_options(options, selected, cx));
    }

    /// The signature under the message, by the name of its template.
    pub fn signature_name(&self) -> Option<&str> {
        let signature = self.signature.as_ref()?;
        Some(&signature.name)
    }

    pub fn signature_picker(&self) -> &Entity<Select> {
        &self.signature_picker
    }

    fn on_signature_picked(
        &mut self,
        _: &Entity<Select>,
        event: &SelectEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let SelectEvent::Picked(index) = *event;
        let chosen = index
            .checked_sub(1)
            .and_then(|index| self.signature_choices.get(index).cloned());
        self.has_chosen_signature = true;
        // The user asked for this one, so it goes in even below a signature that was edited.
        self.placed_signature.get_or_insert_default();
        let placed = self.placed_signature.clone().unwrap_or_default();
        if !self.body.read(cx).text().ends_with(&placed) {
            self.placed_signature = Some(String::new());
        }
        self.place_signature(chosen, window, cx);
        if self.pane == ComposerPane::Preview {
            self.refresh_preview(cx);
        }
        self.mark_edited(cx);
        self.active_input.focus(window, cx);
    }

    /// Replaces the signature as long as the user left it as it was.
    fn place_signature(
        &mut self,
        signature: Option<SignatureTemplate>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.body.update(cx, |body, cx| {
            body.commit_preedit(window, cx);
        });
        let body = self.body.read(cx);
        let Some(message) = self
            .placed_signature
            .as_ref()
            .and_then(|placed| body.text().strip_suffix(placed.as_str()))
        else {
            return;
        };
        let old = message.len()..body.text().len();
        let caret = body.caret_offset().min(old.start);
        let block = signature_block(signature.as_ref());
        self.placed_signature = Some(block.clone());
        self.draft.signature_html = signature_html(signature.as_ref());
        self.signature = signature;
        self.refresh_signature_choices(cx);
        self.body.update(cx, |body, cx| {
            body.apply_edit(
                TextEdit {
                    selection: caret..caret,
                    range: old,
                    replacement: block,
                },
                window,
                cx,
            );
        });
        cx.notify();
    }

    /// A reply sent from another account cannot join a conversation in this account's mailbox. It
    /// still answers the same message, because the reply headers stay.
    fn thread_id(&self) -> Option<ThreadId> {
        self.draft
            .thread_id
            .filter(|_| self.draft.account_id == self.thread_account)
    }

    pub(crate) fn current_draft(&self, cx: &App) -> ComposerDraftPayload {
        ComposerDraftPayload {
            thread_id: self.thread_id(),
            to: self.to.read(cx).recipients(cx),
            cc: self.cc.read(cx).recipients(cx),
            bcc: self.bcc.read(cx).recipients(cx),
            subject: self.subject.read(cx).text().trim().to_string(),
            markdown_body: self.body.read(cx).text().to_string(),
            ..self.draft.clone()
        }
    }

    /// Whether the user has put nothing of their own into the message yet.
    fn is_blank(&self, draft: &ComposerDraftPayload) -> bool {
        let body = draft.markdown_body.trim();
        let placed = self.placed_signature.as_deref().unwrap_or_default();
        let has_text = !body.is_empty() && body != placed.trim();
        let has_envelope = match draft.mode {
            ComposeMode::New => {
                !draft.subject.is_empty()
                    || !(draft.to.is_empty() && draft.cc.is_empty() && draft.bcc.is_empty())
            }
            ComposeMode::Forward => !draft.to.is_empty(),
            ComposeMode::Reply | ComposeMode::ReplyAll => false,
        };
        !has_text && !has_envelope && draft.attachments.is_empty()
    }

    fn schedule_autosave(&mut self, cx: &mut Context<Self>) {
        self.autosave = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(AUTOSAVE_DELAY).await;
            let prepared = this.update(cx, |this, cx| this.begin_autosave(cx));
            let Ok(Some((slot, draft))) = prepared else {
                return;
            };
            let saved = cx
                .background_executor()
                .spawn(async move { slot.autosave(draft) })
                .await;
            this.update(cx, |this, cx| {
                this.has_unsaved_edits = saved.is_err();
                this.draft_status = match saved {
                    Ok(()) => DraftStatus::Saved,
                    Err(err) => {
                        tracing::warn!(error = %err, "failed autosaving the draft");
                        DraftStatus::Failed
                    }
                };
                cx.notify();
            })
            .ok();
        }));
    }

    fn begin_autosave(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<(Arc<DraftSlot>, ComposerDraftPayload)> {
        if self.is_sending {
            return None;
        }
        let draft = self.draft_worth_saving(cx)?;
        self.draft_status = DraftStatus::Saving;
        cx.notify();
        Some((self.slot.clone(), draft))
    }

    fn draft_worth_saving(&self, cx: &App) -> Option<ComposerDraftPayload> {
        let draft = self.current_draft(cx);
        let is_worth_saving = !self.is_blank(&draft) || self.slot.saved_message_id().is_some();
        is_worth_saving.then_some(draft)
    }

    /// The conversation that holds the draft, or that an unsaved answer will join.
    fn draft_thread_id(&self) -> Option<ThreadId> {
        self.slot.saved_thread_id().or_else(|| self.thread_id())
    }

    /// Ends saving when the draft belongs to one of `threads`, and returns which one. A message on
    /// its way to the server is left alone. When the last edits cannot be saved, the composer goes
    /// on as before and the error comes back with the thread.
    pub(crate) fn hold_draft_of(
        &mut self,
        threads: &[ThreadSummary],
        edits: UnsavedEdits,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(ThreadId, Result<(), BackendError>)> {
        let thread_id = self
            .draft_thread_id()
            .filter(|id| !self.is_sending && threads.iter().any(|thread| thread.id == *id))?;
        self.commit_preedits(window, cx);
        if edits == UnsavedEdits::Save
            && self.has_unsaved_edits
            && let Some(draft) = self.draft_worth_saving(cx)
        {
            if let Err(err) = self.slot.autosave(draft) {
                tracing::warn!(error = %err, "the last edits of a draft were not saved");
                self.show_error(DRAFT_NOT_SAVED, cx);
                let err = BackendError::Failed(DRAFT_NOT_SAVED.to_string());
                return Some((thread_id, Err(err)));
            }
            self.has_unsaved_edits = false;
        }
        self.autosave = None;
        self.slot.retire();
        Some((thread_id, Ok(())))
    }

    /// Goes on saving after [`Self::hold_draft_of`], because the draft stayed where it was.
    pub(crate) fn release_draft(&mut self, cx: &mut Context<Self>) {
        self.slot.resume();
        if self.has_unsaved_edits {
            self.schedule_autosave(cx);
        }
    }

    /// Saves unsent edits. Returns whether a draft is left behind.
    pub fn save_draft(&self, cx: &App) -> Result<bool, BackendError> {
        if !self.was_edited || self.is_sending {
            return Ok(false);
        }
        let draft = self.current_draft(cx);
        if self.is_blank(&draft) {
            self.slot.discard()?;
            return Ok(false);
        }
        if self.has_unsaved_edits {
            self.slot.save(draft)?;
        }
        self.slot.retire();
        Ok(true)
    }

    /// Keeps a syllable that is still being composed, and makes AppKit let go of it.
    fn commit_preedits(&self, window: &mut Window, cx: &mut Context<Self>) {
        for field in [&self.to, &self.cc, &self.bcc] {
            field.update(cx, |field, cx| field.commit_preedit(window, cx));
        }
        self.subject.update(cx, |subject, cx| {
            subject.commit_preedit(window, cx);
        });
        self.body.update(cx, |body, cx| {
            body.commit_preedit(window, cx);
        });
    }

    /// Saves unsent edits as a draft and closes. Stays open when saving fails.
    pub fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.is_sending {
            return false;
        }
        self.commit_preedits(window, cx);
        match self.save_draft(cx) {
            Ok(draft_saved) => {
                self.autosave = None;
                cx.emit(ComposerEvent::Closed { draft_saved });
                true
            }
            Err(err) => {
                tracing::warn!(error = %err, "a draft was not saved");
                self.show_error(DRAFT_NOT_SAVED, cx);
                false
            }
        }
    }

    pub fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_sending {
            return;
        }
        self.commit_preedits(window, cx);
        let draft = self.current_draft(cx);
        if let Err(err) = self.slot.discard() {
            tracing::warn!(error = %err, "a draft was not deleted");
            self.show_error("Couldn't delete the draft. Try again.", cx);
            return;
        }
        self.autosave = None;
        let recoverable =
            (self.was_edited || self.draft.draft_message_id.is_some()) && !self.is_blank(&draft);
        cx.emit(ComposerEvent::Discarded(recoverable.then(|| {
            Box::new(ComposerDraftPayload {
                draft_message_id: None,
                ..draft
            })
        })));
    }

    pub fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_sending {
            return;
        }
        self.commit_preedits(window, cx);
        for field in [&self.to, &self.cc, &self.bcc] {
            field.update(cx, |field, cx| field.tokenize_typed(window, cx));
        }
        let draft = self.current_draft(cx);
        if draft.to.is_empty() && draft.cc.is_empty() && draft.bcc.is_empty() {
            self.show_error("Add at least one recipient", cx);
            self.to.focus_handle(cx).focus(window, cx);
            return;
        }
        let invalid = [
            (&self.to, &draft.to),
            (&self.cc, &draft.cc),
            (&self.bcc, &draft.bcc),
        ]
        .into_iter()
        .find_map(|(field, addresses)| {
            let is_invalid = addresses.iter().any(|address| !is_deliverable(address));
            is_invalid.then(|| field.focus_handle(cx))
        });
        if let Some(field) = invalid {
            field.focus(window, cx);
            self.error = None;
            cx.notify();
            return;
        }
        if self.loading_attachments > 0 {
            self.show_error("Attachments are still loading. Try again in a moment.", cx);
            return;
        }

        self.is_sending = true;
        self.error = None;
        self.autosave = None;
        cx.notify();
        let slot = self.slot.clone();
        let undo_delay_secs = Preferences::global(cx).undo_send_delay_secs;
        cx.spawn_in(window, async move |this, cx| {
            let sent = cx
                .background_executor()
                .spawn(async move { slot.send(draft, undo_delay_secs) })
                .await;
            this.update(cx, |this, cx| match sent {
                Ok(receipt) => cx.emit(ComposerEvent::Sent(Box::new(receipt))),
                Err(err) => {
                    this.is_sending = false;
                    this.schedule_autosave(cx);
                    this.show_error(format!("Couldn't send. {err}"), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn show_error(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.error = Some(message.into());
        cx.notify();
    }

    pub(crate) fn clear_error(&mut self) {
        self.error = None;
    }

    pub(crate) fn backend(&self) -> &dyn MailUiBackend {
        self.backend.as_ref()
    }

    /// The signature under the message, as Pigeon put it there.
    pub(crate) fn placed_signature(&self) -> Option<&str> {
        self.placed_signature.as_deref()
    }

    pub(crate) fn prompt_for_attachments(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let paths = match selection.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Err(err)) => {
                    tracing::warn!(error = %err, "the file picker did not open");
                    this.update(cx, |this, cx| {
                        this.show_error("Couldn't open the file picker. Try again.", cx)
                    })
                    .ok();
                    return;
                }
                _ => return,
            };
            this.update_in(cx, |this, window, cx| this.attach_paths(paths, window, cx))
                .ok();
        })
        .detach();
    }

    fn attachment_budget(&self) -> u64 {
        let used: u64 = self
            .draft
            .attachments
            .iter()
            .map(|file| file.bytes.len() as u64)
            .sum();
        MAX_TOTAL_ATTACHMENT_BYTES.saturating_sub(used)
    }

    pub fn attach_paths(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let budget = self.attachment_budget();
        self.attach_when_ready(
            async move { read_attachments(paths, budget) },
            true,
            window,
            cx,
        );
    }

    fn attach_pasted(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        let paths = pasted_paths(&item);
        if !paths.is_empty() {
            self.attach_paths(paths, window, cx);
            return;
        }
        let mut budget = self.attachment_budget();
        let mut batch = AttachmentBatch::default();
        for image in pasted_images(item) {
            batch.push_within(&mut budget, image);
        }
        self.add_attachments(batch, true, cx);
    }

    fn attach_forwarded(
        &mut self,
        attachments: Vec<AttachmentMeta>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if attachments.is_empty() {
            return;
        }
        let backend = self.backend.clone();
        let mut budget = self.attachment_budget();
        let load = async move {
            let mut batch = AttachmentBatch::default();
            for attachment in attachments {
                let filename = normalize_filename_nfc(&attachment.filename);
                let loaded = backend
                    .stage_attachment_for_preview(attachment.id)
                    .and_then(|staged| {
                        std::fs::read(&staged.local_path)
                            .map_err(|err| BackendError::Failed(err.to_string()))
                    });
                match loaded {
                    Ok(bytes) => batch.push_within(
                        &mut budget,
                        OutgoingAttachment {
                            filename,
                            mime_type: attachment.mime_type,
                            bytes,
                        },
                    ),
                    Err(err) => {
                        tracing::warn!(error = %err, "an attachment was not forwarded");
                        batch.problem.get_or_insert(format!(
                            "Couldn't add \"{filename}\". Close this message and forward it again."
                        ));
                    }
                }
            }
            batch
        };
        self.attach_when_ready(load, false, window, cx);
    }

    fn attach_when_ready(
        &mut self,
        load: impl Future<Output = AttachmentBatch> + Send + 'static,
        is_edit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.loading_attachments += 1;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let batch = cx.background_executor().spawn(load).await;
            this.update(cx, |this, cx| {
                this.loading_attachments -= 1;
                this.add_attachments(batch, is_edit, cx);
            })
            .ok();
        })
        .detach();
    }

    fn add_attachments(&mut self, batch: AttachmentBatch, is_edit: bool, cx: &mut Context<Self>) {
        let mut budget = self.attachment_budget();
        let mut fitting = AttachmentBatch {
            problem: batch.problem,
            ..AttachmentBatch::default()
        };
        for file in batch.files {
            fitting.push_within(&mut budget, file);
        }
        if !fitting.files.is_empty() {
            self.draft.attachments.extend(fitting.files);
            if is_edit {
                self.mark_edited(cx);
            }
        }
        if let Some(problem) = fitting.problem {
            self.show_error(problem, cx);
        }
        cx.notify();
    }

    pub(crate) fn remove_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.draft.attachments.len() {
            self.draft.attachments.remove(index);
            self.mark_edited(cx);
        }
    }

    pub(crate) fn show_copies(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shows_copies = true;
        self.cc.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub(crate) fn open_from_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self
            .accounts
            .iter()
            .position(|account| account.id == self.draft.account_id);
        self.from_menu = Some(current.unwrap_or(0));
        self.from_menu_focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn close_from_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.from_menu = None;
        self.active_input.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn move_from_menu(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.accounts.len() as isize;
        if let Some(highlighted) = &mut self.from_menu {
            *highlighted = (*highlighted as isize + delta).rem_euclid(count) as usize;
            cx.notify();
        }
    }

    pub(crate) fn choose_account(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(account_id) = self.accounts.get(index).map(|account| account.id) {
            self.set_account(account_id, window, cx);
        }
        self.close_from_menu(window, cx);
    }
}

pub(crate) fn invalid_recipient_message(email: &str) -> String {
    format!("\"{email}\" isn't a complete email address")
}

pub(crate) fn answered_message(
    thread: &ThreadDetail,
    message_id: Option<MessageId>,
) -> Option<&MessageDetail> {
    let received = || {
        let messages = thread.messages.iter();
        messages.filter(|detail| !detail.message.is_draft)
    };
    received()
        .find(|detail| Some(detail.message.id) == message_id)
        .or_else(|| received().max_by_key(|detail| detail.message.sent_at))
}

fn attachments_of(thread: &ThreadDetail, message_id: MessageId) -> Vec<AttachmentMeta> {
    thread
        .attachments
        .iter()
        .filter(|attachment| attachment.message_id == message_id && !attachment.is_inline)
        .cloned()
        .collect()
}

impl MessageBodyHost for Composer {
    fn toggle_quote(&mut self, key: QuoteKey, cx: &mut Context<Self>) {
        if !self.preview_open_quotes.remove(&key) {
            self.preview_open_quotes.insert(key);
        }
        cx.notify();
    }

    fn open_link(&mut self, href: &str, _window: &mut Window, cx: &mut Context<Self>) {
        open_external_web_url(href, cx);
    }
}

impl Focusable for Composer {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        match self.pane {
            _ if self.from_menu.is_some() => self.from_menu_focus.clone(),
            _ if let Some(menu) = self.assist.open_menu_focus() => menu.clone(),
            ComposerPane::Preview => self.preview_focus.clone(),
            ComposerPane::Write => self.active_input.clone(),
        }
    }
}

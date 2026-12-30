use std::collections::HashSet;
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use gpui::{
    App, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable, PathPromptOptions,
    ScrollHandle, SharedString, Subscription, Task, Window, prelude::*, px,
};
use noon::ToastTone;
use pigeon_ai::{
    AiCapability, AiChatSession, AiError, ChatTranscriptMessage, ChatTurnEvent, ChatTurnOutcome,
    PendingChatAction, PersistedChatSession, PigeonToolCall, PigeonToolId, parse_pigeon_tool_call,
};
use pigeon_core::email_ast::EmailBlock;
use pigeon_core::model::{MessageId, ThreadId, ThreadSummary};
use pigeon_core::text_buffer::TextEdit;
use pigeon_store::AiWorkspaceContext;

use crate::ai::{self, AiFeatures, AiProblem};
use crate::ai_chat_history::StoredChat;
use crate::ai_chat_images::{ChatImage, ImageSource, MAX_IMAGES, pasted_images, read_image};
use crate::ai_chat_link::ClickedLink;
use crate::ai_chat_mentions::{
    Mention, MentionPicker, MentionPickerEvent, with_links, without_links,
};
use crate::ai_proposals::{Proposal, TriageChange};
use crate::bridge::{ChatQuestion, ComposerDraftPayload, MailUiBackend};
use crate::calendar_change::note_applied_change;
use crate::calendar_editor::EventEditorTarget;
use crate::calendar_layout::instant_at;
use crate::calendar_series::calendar_error_message;
use crate::composer::ComposeRequest;
use crate::event_editor_window::open_event_editor;
use crate::event_prefill::EventPrefill;
use crate::event_scope::{CalendarChange, SeriesScope};
use crate::folder_actions::Destination;
use crate::multiline_input::{MultilineInputEvent, MultilineTextInput};
use crate::preferences::Preferences;
use crate::reader_body::{MessageBodyHost, QuoteKey, is_openable_link};
use crate::reader_selection::{ReaderText, SelectsText, TextSource};
use crate::right_rail::RailContent;
use crate::settings::SettingsTab;
use crate::thread_link::{ThreadLink, answer_blocks};
use crate::thread_list_triage::Triage;
use crate::webview::parse_mailto_url;
use crate::windows::show_settings;
use crate::workspace::{PigeonWorkspace, WorkspaceMode};

const INPUT_MIN_HEIGHT: f32 = 22.0;
const INPUT_MAX_HEIGHT: f32 = 132.0;

/// The first and the last day of a calendar.
type Dates = (NaiveDate, NaiveDate);

/// The calendar that is open next to the chat. Mail that is open is never taken by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChatContext {
    dates: Dates,
    pub(crate) label: SharedString,
    workspace: AiWorkspaceContext,
}

/// What the user asks, and what they put into it.
#[derive(Debug, Clone)]
pub(crate) struct Question {
    pub(crate) text: SharedString,
    pub(crate) mentions: Vec<Mention>,
    pub(crate) images: Vec<ChatImage>,
}

/// The list of conversations to link, while it is open.
pub(crate) struct OpenPicker {
    pub(crate) view: Entity<MentionPicker>,
    /// Where the @ that opened it is in the field.
    sign: Option<usize>,
    _events: Subscription,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepState {
    Running,
    Done,
    Failed,
}

/// One look at the mailbox or the calendar on the way to an answer.
#[derive(Debug, Clone)]
pub(crate) struct ToolStep {
    call_id: String,
    tool: Option<PigeonToolId>,
    name: String,
    /// What was searched for.
    subject: Option<String>,
    pub(crate) state: StepState,
}

impl ToolStep {
    pub(crate) fn label(&self) -> String {
        let words = |running: &str, done: &str, failed: &str| {
            match self.state {
                StepState::Running => running,
                StepState::Done => done,
                StepState::Failed => failed,
            }
            .to_string()
        };
        let label = match self.tool {
            Some(PigeonToolId::GetWorkspaceContext) => words(
                "Looking at what's open…",
                "Looked at what's open",
                "Couldn't see what's open",
            ),
            Some(PigeonToolId::SearchMail) => {
                words("Searching mail…", "Searched mail", "Couldn't search mail")
            }
            Some(PigeonToolId::ReadThread) => words(
                "Reading a conversation…",
                "Read a conversation",
                "Couldn't read the conversation",
            ),
            Some(PigeonToolId::ListThreadAttachments) => words(
                "Checking attachments…",
                "Checked attachments",
                "Couldn't check attachments",
            ),
            Some(PigeonToolId::ListCalendars) => words(
                "Checking calendars…",
                "Checked calendars",
                "Couldn't check calendars",
            ),
            Some(PigeonToolId::ListCalendarEvents) => words(
                "Checking the calendar…",
                "Checked the calendar",
                "Couldn't check the calendar",
            ),
            Some(PigeonToolId::FindFreeSlots) => words(
                "Looking for free time…",
                "Checked free time",
                "Couldn't check free time",
            ),
            Some(PigeonToolId::SearchContacts) => words(
                "Searching contacts…",
                "Searched contacts",
                "Couldn't search contacts",
            ),
            Some(PigeonToolId::ListFolders) => words(
                "Checking folders…",
                "Checked folders",
                "Couldn't check folders",
            ),
            Some(PigeonToolId::DraftEmail) => words(
                "Writing a message…",
                "Wrote a message",
                "Couldn't write the message",
            ),
            Some(PigeonToolId::DraftReply) => words(
                "Writing a reply…",
                "Wrote a reply",
                "Couldn't write the reply",
            ),
            Some(PigeonToolId::ProposeCalendarEvent) => words(
                "Preparing an event…",
                "Prepared an event",
                "Couldn't prepare the event",
            ),
            Some(PigeonToolId::TriageThreads) => words(
                "Preparing a change…",
                "Prepared a change",
                "Couldn't prepare the change",
            ),
            None if self.name == "read_attachment" => words(
                "Reading an attachment…",
                "Read an attachment",
                "Couldn't read the attachment",
            ),
            None => words("Working…", "Done", "That didn't work"),
        };
        match (&self.subject, self.state) {
            (Some(subject), StepState::Done) => format!("{label} for “{subject}”"),
            _ => label,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardState {
    Open,
    Done,
}

#[derive(Debug)]
pub(crate) struct ActionCard {
    action: PendingChatAction,
    pub(crate) proposal: Proposal,
    pub(crate) state: CardState,
    /// For a list that is longer than the card.
    pub(crate) scroll: ScrollHandle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ending {
    Running,
    Answered,
    /// The assistant used up its steps before it had an answer.
    OutOfSteps,
    Stopped,
    Failed(AiProblem),
}

/// A question and all that came back.
#[derive(Debug)]
pub(crate) struct Exchange {
    pub(crate) question: Question,
    pub(crate) steps: Vec<ToolStep>,
    /// Whether the user unfolded the steps.
    pub(crate) shows_steps: bool,
    answer: String,
    pub(crate) blocks: Vec<EmailBlock>,
    /// Names the answer for the text renderer.
    pub(crate) id: MessageId,
    pub(crate) cards: Vec<ActionCard>,
    pub(crate) ending: Ending,
}

impl Exchange {
    fn new(question: Question) -> Self {
        Self {
            question,
            steps: Vec::new(),
            shows_steps: false,
            answer: String::new(),
            blocks: Vec::new(),
            id: MessageId::new_v7(),
            cards: Vec::new(),
            ending: Ending::Running,
        }
    }

    fn write(&mut self, text: &str) {
        self.answer.push_str(text);
        self.blocks = answer_blocks(&self.answer);
    }

    /// How many tools the assistant uses, or used once it is done.
    pub(crate) fn steps_label(&self) -> String {
        let count = self.steps.len();
        let tools = if count == 1 { "tool" } else { "tools" };
        match self.ending {
            Ending::Running => format!("Using {count} {tools}…"),
            _ => format!("Used {count} {tools}"),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.answer.trim().is_empty() && self.cards.is_empty()
    }
}

/// Where a card is: the exchange, and its place in there.
pub(crate) type CardPlace = (usize, usize);

/// What a chat asks the window around it to do.
#[derive(Debug, Clone)]
pub(crate) enum ChatEvent {
    /// Escape in the chat gives the keyboard back to the mail or the calendar.
    Left,
    Compose(ComposeRequest),
    OpenThread(ThreadLink),
    EditEvent(Box<EventPrefill>),
    CreateEvent(CardPlace, Box<EventPrefill>),
    Triage(CardPlace, Vec<ThreadId>, TriageChange),
    OpenSettings,
}

pub struct AiChat {
    pub(crate) backend: Arc<dyn MailUiBackend>,
    session: AiChatSession,
    /// There is one once an answer was finished.
    stored: Option<Arc<StoredChat>>,
    save_count: u64,
    pub(crate) exchanges: Vec<Exchange>,
    pub(crate) input: Entity<MultilineTextInput>,
    /// The calendar that the user has open.
    pub(crate) context: Option<ChatContext>,
    /// What the user took out of the chat. Other days bring the context back.
    detached: Option<Dates>,
    /// The conversation that the user has open, which comes first in the picker.
    open_thread: Option<Mention>,
    /// What the user linked to the next question.
    pub(crate) mentions: Vec<Mention>,
    pub(crate) picker: Option<OpenPicker>,
    /// How long the text in the field was, to tell typing from deleting.
    typed_len: usize,
    /// What the user attached to the next question.
    pub(crate) images: Vec<ChatImage>,
    image_problem: Option<SharedString>,
    /// Images on their way into the next question, one batch after the other.
    reading_images: Option<Task<()>>,
    image_batches: usize,
    /// Return was pressed while an image was still on its way.
    sends_after_images: bool,
    /// The answer on its way. Dropping it stops the assistant.
    running: Option<Task<()>>,
    pub(crate) text: ReaderText,
    pub(crate) open_quotes: HashSet<QuoteKey>,
    pub(crate) clicked_link: Option<ClickedLink>,
    _typing: Subscription,
    _history: Subscription,
    _keyboard_left: Subscription,
}

impl EventEmitter<ChatEvent> for AiChat {}

impl AiChat {
    fn new(backend: Arc<dyn MailUiBackend>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            MultilineTextInput::new(
                "Ask about mail or your calendar",
                px(INPUT_MIN_HEIGHT),
                px(INPUT_MAX_HEIGHT),
                window,
                cx,
            )
            .submitting_on_return()
        });
        let typing = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            MultilineInputEvent::Submitted => this.send(window, cx),
            MultilineInputEvent::Cancelled => match this.text.clear() {
                true => cx.notify(),
                false => cx.emit(ChatEvent::Left),
            },
            MultilineInputEvent::TabPressed => window.focus_next(cx),
            MultilineInputEvent::BackTabPressed => window.focus_prev(cx),
            MultilineInputEvent::Changed => {
                this.text.clear();
                this.sends_after_images = false;
                this.follow_typing(window, cx);
                cx.notify();
            }
            MultilineInputEvent::SelectionChanged => {
                if this.text.clear() {
                    cx.notify();
                }
            }
            MultilineInputEvent::PastedFiles(item) => {
                this.add_images(pasted_images(item.clone()), window, cx)
            }
        });
        let input_focus = input.focus_handle(cx);
        let keyboard_left = cx.on_blur(&input_focus, window, |this, window, cx| {
            if window.is_window_active() && this.text.clear() {
                cx.notify();
            }
        });
        let clearings = ai::history_clearings(cx);
        let history = cx.observe_global::<AiFeatures>(move |this, cx| {
            if ai::history_clearings(cx) != clearings {
                this.forget(cx);
            }
        });
        let mut chat = Self {
            backend,
            session: AiChatSession::new(),
            stored: None,
            save_count: 0,
            exchanges: Vec::new(),
            input,
            context: None,
            detached: None,
            open_thread: None,
            mentions: Vec::new(),
            picker: None,
            typed_len: 0,
            images: Vec::new(),
            image_problem: None,
            reading_images: None,
            image_batches: 0,
            sends_after_images: false,
            running: None,
            text: ReaderText::default(),
            open_quotes: HashSet::new(),
            clicked_link: None,
            _typing: typing,
            _history: history,
            _keyboard_left: keyboard_left,
        };
        match chat.backend.latest_ai_chat() {
            Ok(Some(saved)) => chat.restore(saved, cx),
            Ok(None) => {}
            Err(err) => tracing::warn!(error = %err, "the saved AI chat was not read"),
        }
        chat
    }

    /// Goes through the saved chat the way it once came in. A suggestion comes back only while it
    /// still waits for the user.
    fn restore(&mut self, saved: PersistedChatSession, cx: &mut Context<Self>) {
        self.stored = Some(Arc::new(StoredChat::restored(self.backend.clone(), &saved)));
        self.session = AiChatSession::from_persisted(saved.clone());
        let mut waiting = saved.pending_actions;
        let mut sent_images: Vec<ChatImage> = Vec::new();
        for (index, message) in saved.messages.into_iter().enumerate() {
            match message {
                ChatTranscriptMessage::User { content } => {
                    let (text, threads) = without_links(&content);
                    let threads = threads.into_iter();
                    let threads = threads.filter_map(|id| self.backend.thread_summary(id));
                    let images = saved.message_images.get(&index).into_iter().flatten();
                    let images: Vec<ChatImage> = images.filter_map(ChatImage::saved).collect();
                    sent_images.extend(images.iter().cloned());
                    let question = Question {
                        text: text.to_string().into(),
                        mentions: threads.map(|thread| Mention::of(&thread)).collect(),
                        images,
                    };
                    self.exchanges.push(Exchange {
                        ending: Ending::Answered,
                        ..Exchange::new(question)
                    })
                }
                ChatTranscriptMessage::Assistant { text, tool_calls } if tool_calls.is_empty() => {
                    self.follow(ChatTurnEvent::AssistantTextDelta(text), cx)
                }
                ChatTranscriptMessage::Assistant { tool_calls, .. } => {
                    for call in tool_calls {
                        let place = match parse_pigeon_tool_call(&call) {
                            Ok(PigeonToolCall::Action(action)) => {
                                waiting.iter().position(|it| *it == action)
                            }
                            Ok(PigeonToolCall::Read(_)) | Err(_) => None,
                        };
                        let started = ChatTurnEvent::ToolCallStarted {
                            call_id: call.call_id,
                            tool_name: call.name,
                            arguments: call.arguments,
                        };
                        self.follow(started, cx);
                        if let Some(place) = place {
                            let action = waiting.remove(place);
                            self.follow(ChatTurnEvent::ActionProposed(action), cx);
                        }
                    }
                }
                ChatTranscriptMessage::ToolResult(result) => {
                    self.finish_step(&result.call_id, result.is_error)
                }
            }
        }
        if !sent_images.is_empty() {
            let drawing = cx.background_executor().spawn(async move {
                sent_images.iter().for_each(ChatImage::draw_preview);
            });
            cx.spawn(async move |this, cx| {
                drawing.await;
                this.update(cx, |_, cx| cx.notify()).ok();
            })
            .detach();
        }
    }

    /// Saves what the assistant remembers. An answer that was stopped or failed is not a part of
    /// that.
    fn save(&mut self, cx: &mut Context<Self>) {
        if self.session.messages().is_empty() {
            return;
        }
        let stored = self
            .stored
            .get_or_insert_with(|| Arc::new(StoredChat::new(self.backend.clone())))
            .clone();
        let cards = self.exchanges.iter().flat_map(|exchange| &exchange.cards);
        let waiting = cards.filter(|card| card.state == CardState::Open);
        let waiting = waiting.map(|card| card.action.clone()).collect();
        self.save_count += 1;
        let revision = stored.revision(self.save_count, &self.session, waiting);
        cx.background_executor()
            .spawn(async move {
                if let Err(err) = stored.save(&revision) {
                    tracing::warn!(error = %err, "the AI chat was not saved");
                }
            })
            .detach();
    }

    pub fn input(&self) -> &Entity<MultilineTextInput> {
        &self.input
    }

    pub fn is_answering(&self) -> bool {
        self.running.is_some()
    }

    /// Everything the assistant said, one text for each question.
    pub fn answers(&self) -> Vec<&str> {
        let exchanges = self.exchanges.iter();
        exchanges.map(|exchange| exchange.answer.as_str()).collect()
    }

    /// The steps of the latest answer, as the user reads them.
    pub fn step_labels(&self) -> Vec<String> {
        let latest = self.exchanges.last();
        let steps = latest.map(|exchange| exchange.steps.iter());
        steps.into_iter().flatten().map(ToolStep::label).collect()
    }

    pub(crate) fn attached_context(&self) -> Option<&ChatContext> {
        let context = self.context.as_ref()?;
        (self.detached != Some(context.dates)).then_some(context)
    }

    /// The control that was just used goes away, and the keyboard belongs in the field then.
    pub(crate) fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// An @ that starts a word opens the list of conversations.
    fn follow_typing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.input.read(cx);
        let (text, caret) = (input.text(), input.caret_offset());
        let has_grown = text.len() > std::mem::replace(&mut self.typed_len, text.len());
        let before = text[..caret].strip_suffix('@');
        let starts_word = before.is_some_and(|before| {
            let previous = before.chars().next_back();
            previous.is_none_or(char::is_whitespace)
        });
        if has_grown && starts_word {
            self.open_picker(Some(caret - 1), window, cx);
        }
    }

    pub(crate) fn open_picker(
        &mut self,
        sign: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (backend, open_thread) = (self.backend.clone(), self.open_thread.clone());
        let view = cx.new(|cx| MentionPicker::new(backend, open_thread, window, cx));
        view.focus_handle(cx).focus(window, cx);
        let events = cx.subscribe_in(&view, window, |this, _, event, window, cx| match event {
            MentionPickerEvent::Dismissed => this.close_picker(window, cx),
            MentionPickerEvent::Picked(mention) => this.mention(mention.clone(), window, cx),
        });
        self.picker = Some(OpenPicker {
            view,
            sign,
            _events: events,
        });
        cx.notify();
    }

    pub(crate) fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = None;
        self.focus_input(window, cx);
    }

    fn mention(&mut self, mention: Mention, window: &mut Window, cx: &mut Context<Self>) {
        let sign = self.picker.take().and_then(|picker| picker.sign);
        if let Some(sign) = sign {
            self.input.update(cx, |input, cx| {
                if input.text().get(sign..=sign) == Some("@") {
                    let edit = TextEdit {
                        range: sign..sign + 1,
                        replacement: String::new(),
                        selection: sign..sign,
                    };
                    input.apply_edit(edit, window, cx);
                }
            });
        }
        let mut linked = self.mentions.iter();
        if !linked.any(|it| it.thread_id == mention.thread_id) {
            self.mentions.push(mention);
        }
        self.focus_input(window, cx);
    }

    pub(crate) fn unmention(&mut self, index: usize, cx: &mut Context<Self>) {
        self.mentions.remove(index);
        cx.notify();
    }

    pub(crate) fn prompt_for_images(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
                    return;
                }
                _ => return,
            };
            let images = paths.into_iter().map(ImageSource::File).collect();
            this.update_in(cx, |this, window, cx| this.add_images(images, window, cx))
                .ok();
        })
        .detach();
    }

    /// Reads images away from the window, and adds those that the chat can take.
    fn add_images(
        &mut self,
        mut images: Vec<ImageSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // One too many is enough to know that they are too many.
        images.truncate(MAX_IMAGES + 1);
        let reading = cx.background_executor().spawn(async move {
            let images = images.into_iter().map(read_image);
            images.collect::<Vec<_>>()
        });
        let earlier = self.reading_images.take();
        self.image_batches += 1;
        self.reading_images = Some(cx.spawn_in(window, async move |this, cx| {
            if let Some(earlier) = earlier {
                earlier.await;
            }
            let images = reading.await;
            this.update_in(cx, |this, window, cx| {
                this.image_batches -= 1;
                this.image_problem = None;
                for image in images {
                    match image {
                        Ok(image) if this.images.len() < MAX_IMAGES => this.images.push(image),
                        Ok(_) => {
                            let limit = format!("A question can have up to {MAX_IMAGES} images");
                            this.image_problem = Some(limit.into());
                        }
                        Err(reason) => this.image_problem = Some(reason.into()),
                    }
                }
                if this.image_problem.is_some() {
                    this.sends_after_images = false;
                }
                if !this.is_reading_images() && std::mem::take(&mut this.sends_after_images) {
                    this.send(window, cx);
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    pub(crate) fn is_reading_images(&self) -> bool {
        self.image_batches > 0
    }

    pub(crate) fn remove_image(&mut self, index: usize, cx: &mut Context<Self>) {
        self.images.remove(index);
        self.image_problem = None;
        cx.notify();
    }

    /// Why an image was not added.
    pub fn image_problem(&self) -> Option<&SharedString> {
        self.image_problem.as_ref()
    }

    pub(crate) fn detach_context(&mut self) {
        self.detached = self.context.as_ref().map(|context| context.dates);
    }

    pub(crate) fn attach_context(&mut self) {
        self.detached = None;
    }

    fn follow_context(&mut self, context: Option<ChatContext>) {
        let dates = context.as_ref().map(|context| context.dates);
        if self.detached.is_some() && self.detached != dates {
            self.detached = None;
        }
        self.context = context;
    }

    pub(crate) fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let question = self.input.read(cx).text().trim().to_string();
        if question.is_empty() || self.is_answering() {
            return;
        }
        if self.is_reading_images() {
            self.sends_after_images = true;
            return;
        }
        self.input
            .update(cx, |input, cx| input.set_text("", window, cx));
        self.typed_len = 0;
        self.ask_with_links(question, cx);
    }

    /// Asks with everything that the user put beside the field, which is empty after that.
    pub(crate) fn ask_with_links(&mut self, text: String, cx: &mut Context<Self>) {
        if self.is_answering() || self.is_reading_images() {
            return;
        }
        let question = Question {
            text: text.into(),
            mentions: std::mem::take(&mut self.mentions),
            images: std::mem::take(&mut self.images),
        };
        self.image_problem = None;
        self.ask(question, cx);
    }

    fn ask(&mut self, question: Question, cx: &mut Context<Self>) {
        let mut context = self
            .attached_context()
            .map(|context| context.workspace.clone())
            .unwrap_or_default();
        context.user_timezone = Some(self.backend.display_timezone().name().to_string());
        context.work_schedule = Some(Preferences::global(cx).work_schedule);
        context.current_time = Some(Utc::now());
        if let Some(mention) = question.mentions.first() {
            context.active_thread_id = Some(mention.thread_id);
            context.active_account_id = Some(mention.account_id);
        }
        let session = self.session.clone();
        let asked = ChatQuestion {
            text: with_links(&question.text, &question.mentions),
            images: question.images.iter().map(|it| it.image.clone()).collect(),
        };
        let stream = self.backend.ask_ai(session, asked, context);
        let mut exchange = Exchange::new(question);
        match stream {
            Ok(mut stream) => {
                self.running = Some(cx.spawn(async move |this, cx| {
                    while let Some(event) = stream.recv().await {
                        if this.update(cx, |this, cx| this.follow(event, cx)).is_err() {
                            return;
                        }
                    }
                    let outcome = stream.finish().await;
                    this.update(cx, |this, cx| this.finish(outcome, cx)).ok();
                }));
            }
            Err(err) => exchange.ending = Ending::Failed(ai::problem(&err, cx)),
        }
        self.exchanges.push(exchange);
        self.text.scroll.scroll_to_bottom();
        cx.notify();
    }

    fn follow(&mut self, event: ChatTurnEvent, cx: &mut Context<Self>) {
        let Some(exchange) = self.exchanges.last_mut() else {
            return;
        };
        match event {
            ChatTurnEvent::AssistantTextDelta(text) => exchange.write(&text),
            ChatTurnEvent::ToolCallStarted {
                call_id,
                tool_name,
                arguments,
            } => {
                let subject = arguments.get("query").and_then(|query| query.as_str());
                exchange.steps.push(ToolStep {
                    call_id,
                    tool: PigeonToolId::from_name(&tool_name),
                    name: tool_name,
                    subject: subject
                        .map(str::trim)
                        .filter(|subject| !subject.is_empty())
                        .map(str::to_string),
                    state: StepState::Running,
                });
            }
            ChatTurnEvent::ToolCallFinished {
                call_id, summary, ..
            } => {
                let is_failure =
                    summary.starts_with("error:") || summary.starts_with("invalid arguments:");
                self.finish_step(&call_id, is_failure);
            }
            ChatTurnEvent::ActionProposed(action) => self.propose(action, cx),
            ChatTurnEvent::Completed(outcome) => {
                if exchange.answer.is_empty() {
                    exchange.write(&outcome.assistant_text);
                }
            }
        }
        self.text.scroll.scroll_to_bottom();
        cx.notify();
    }

    fn finish_step(&mut self, call_id: &str, is_failure: bool) {
        let steps = self.exchanges.last_mut().map(|it| it.steps.iter_mut());
        let mut steps = steps.into_iter().flatten();
        if let Some(step) = steps.rfind(|step| step.call_id == call_id) {
            step.state = match is_failure {
                true => StepState::Failed,
                false => StepState::Done,
            };
        }
    }

    fn propose(&mut self, action: PendingChatAction, cx: &mut Context<Self>) {
        let proposal = Proposal::of(action.clone(), self.backend.as_ref(), cx);
        if let Some(exchange) = self.exchanges.last_mut() {
            exchange.cards.push(ActionCard {
                action,
                proposal,
                state: CardState::Open,
                scroll: ScrollHandle::new(),
            });
        }
    }

    fn finish(
        &mut self,
        outcome: Result<(AiChatSession, ChatTurnOutcome), AiError>,
        cx: &mut Context<Self>,
    ) {
        let ending = match outcome {
            Ok((session, outcome)) => {
                self.session = session;
                match outcome.hit_max_tool_rounds {
                    true => Ending::OutOfSteps,
                    false => Ending::Answered,
                }
            }
            Err(err) => Ending::Failed(ai::problem(&err, cx)),
        };
        let is_done = !matches!(ending, Ending::Failed(_));
        self.end_with(ending, cx);
        if is_done {
            self.save(cx);
        }
    }

    fn end_with(&mut self, ending: Ending, cx: &mut Context<Self>) {
        self.running = None;
        if let Some(exchange) = self.exchanges.last_mut() {
            exchange
                .steps
                .retain(|step| step.state != StepState::Running);
            exchange.ending = ending;
        }
        cx.notify();
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if self.is_answering() {
            self.end_with(Ending::Stopped, cx);
        }
    }

    /// Asks the last question again after it was stopped or failed.
    pub(crate) fn try_again(&mut self, cx: &mut Context<Self>) {
        if self.is_answering() {
            return;
        }
        if let Some(exchange) = self.exchanges.pop() {
            self.text.clear();
            self.ask(exchange.question, cx);
        }
    }

    pub(crate) fn start_over(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.forget(cx);
        self.focus_input(window, cx);
    }

    /// Stops the answer, empties the chat and deletes its stored copy.
    fn forget(&mut self, cx: &mut Context<Self>) {
        self.running = None;
        self.session = AiChatSession::new();
        self.exchanges.clear();
        self.text.clear();
        self.clicked_link = None;
        self.mentions.clear();
        self.picker = None;
        self.images.clear();
        self.image_problem = None;
        self.reading_images = None;
        self.image_batches = 0;
        self.sends_after_images = false;
        self.detached = None;
        if let Some(stored) = self.stored.take()
            && let Err(err) = stored.delete()
        {
            tracing::warn!(error = %err, "the saved AI chat was not deleted");
        }
        cx.notify();
    }

    /// Copies what is selected in the chat. The field copies its own text while nothing is.
    pub(crate) fn copy_selection(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = self.text.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            cx.stop_propagation();
        }
    }

    /// Selects the whole chat when the user clicked its text last.
    pub(crate) fn select_all(&mut self, cx: &mut Context<Self>) {
        if self.text.focused().is_some() {
            self.text.select_all(TextSource::Chat);
            cx.stop_propagation();
            cx.notify();
        }
    }

    pub(crate) fn copy_answer(&self, exchange: usize, cx: &mut Context<Self>) {
        if let Some(exchange) = self.exchanges.get(exchange) {
            cx.write_to_clipboard(ClipboardItem::new_string(exchange.answer.clone()));
        }
    }

    pub(crate) fn toggle_steps(&mut self, exchange: usize, cx: &mut Context<Self>) {
        if let Some(exchange) = self.exchanges.get_mut(exchange) {
            exchange.shows_steps = !exchange.shows_steps;
            cx.notify();
        }
    }

    fn close_card(&mut self, (exchange, card): CardPlace, cx: &mut Context<Self>) {
        let exchange = self.exchanges.get_mut(exchange);
        if let Some(card) = exchange.and_then(|exchange| exchange.cards.get_mut(card)) {
            card.state = CardState::Done;
            self.save(cx);
            cx.notify();
        }
    }

    pub(crate) fn open_message(&self, draft: &ComposerDraftPayload, cx: &mut Context<Self>) {
        let draft = Box::new(draft.clone());
        cx.emit(ChatEvent::Compose(ComposeRequest::Restore(draft)));
    }
}

impl MessageBodyHost for AiChat {
    fn toggle_quote(&mut self, key: QuoteKey, cx: &mut Context<Self>) {
        if !self.open_quotes.remove(&key) {
            self.open_quotes.insert(key);
        }
        self.text.clear();
        cx.notify();
    }

    fn opens(href: &str) -> bool {
        is_openable_link(href) || ThreadLink::parse(href).is_some()
    }

    fn has_marked_text(&self) -> bool {
        self.text.has_marked_text()
    }

    fn open_link(&mut self, href: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(link) = ThreadLink::parse(href) {
            cx.emit(ChatEvent::OpenThread(link));
        } else if let Some(target) = parse_mailto_url(href) {
            cx.emit(ChatEvent::Compose(ComposeRequest::Mailto(target)));
        } else {
            self.ask_about_link(href, window, cx);
        }
    }
}

impl SelectsText for AiChat {
    fn text(&self) -> &ReaderText {
        &self.text
    }

    fn text_mut(&mut self) -> &mut ReaderText {
        &mut self.text
    }

    /// The keyboard stays in the field, so that the next question can be typed at once.
    fn on_text_pressed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.prevent_default();
        self.focus_input(window, cx);
    }
}

impl Focusable for AiChat {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl PigeonWorkspace {
    pub(crate) fn toggle_ai_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.rail.shows(RailContent::AiChat) {
            self.show_in_rail(None, window, cx);
            self.focus_primary(window, cx);
            return;
        }
        if !ai::offers(AiCapability::SidebarChat, cx) {
            return;
        }
        let chat = match &self.ai_chat {
            Some(chat) => chat.clone(),
            None => {
                let backend = self.backend.clone();
                let chat = cx.new(|cx| AiChat::new(backend, window, cx));
                let events = cx.subscribe_in(&chat, window, Self::on_chat_event);
                self.subscriptions.push(events);
                self.ai_chat = Some(chat.clone());
                chat
            }
        };
        self.show_in_rail(Some(RailContent::AiChat), window, cx);
        chat.focus_handle(cx).focus(window, cx);
    }

    /// What the chat can tell the assistant about the main window.
    fn chat_context(&self) -> Option<ChatContext> {
        match self.mode {
            WorkspaceMode::Mail => None,
            WorkspaceMode::Calendar => {
                let dates = self.calendar.dates();
                let (first, last) = (*dates.first()?, *dates.last()?);
                let label = if first == last {
                    first.format("%a, %b %-d").to_string()
                } else {
                    format!("{} – {}", first.format("%b %-d"), last.format("%b %-d"))
                };
                let tz = self.calendar.tz;
                let midnight = |date: NaiveDate| -> DateTime<Utc> { instant_at(date, 0, tz) };
                Some(ChatContext {
                    dates: (first, last),
                    label: label.into(),
                    workspace: AiWorkspaceContext {
                        calendar_range_start: Some(midnight(first)),
                        calendar_range_end: last.succ_opt().map(midnight),
                        ..AiWorkspaceContext::default()
                    },
                })
            }
        }
    }

    pub(crate) fn update_chat_context(&self, chat: &Entity<AiChat>, cx: &mut Context<Self>) {
        let context = self.chat_context();
        let open_thread = self.mail.selected_summary().map(Mention::of);
        let known = chat.read(cx);
        if known.context != context || known.open_thread != open_thread {
            chat.update(cx, |chat, _| {
                chat.follow_context(context);
                chat.open_thread = open_thread;
            });
        }
    }

    fn on_chat_event(
        &mut self,
        chat: &Entity<AiChat>,
        event: &ChatEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_applied = match event.clone() {
            ChatEvent::Left => {
                self.focus_primary(window, cx);
                None
            }
            ChatEvent::Compose(request) => {
                self.open_composer(request, cx);
                None
            }
            ChatEvent::OpenThread(link) => {
                self.open_linked_thread(link, window, cx);
                None
            }
            ChatEvent::EditEvent(event) => {
                let target = EventEditorTarget::Prefilled(event);
                open_event_editor(self.backend.clone(), target, cx);
                None
            }
            ChatEvent::OpenSettings => {
                show_settings(self.backend.clone(), SettingsTab::Ai, cx);
                None
            }
            ChatEvent::CreateEvent(place, event) => {
                self.create_proposed_event(&event, cx).then_some(place)
            }
            ChatEvent::Triage(place, threads, change) => self
                .apply_proposed_triage(&threads, change, window, cx)
                .then_some(place),
        };
        if let Some(place) = is_applied {
            chat.update(cx, |chat, cx| {
                chat.close_card(place, cx);
                chat.focus_input(window, cx);
            });
        }
    }

    /// Opens a conversation that an answer links to, in the list that is shown when it has it.
    fn open_linked_thread(
        &mut self,
        link: ThreadLink,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self.backend.thread_summary(link.thread_id) else {
            self.push_toast(
                "This conversation is no longer in Pigeon",
                ToastTone::Default,
                false,
                cx,
            );
            return;
        };
        self.set_mode(WorkspaceMode::Mail, window, cx);
        self.clear_multi_selection(cx);
        match self.mail.threads.iter().any(|it| it.id == thread.id) {
            true => self.select_thread(thread.id, window, cx),
            false => self.open_where_filed(&thread, window, cx),
        }
        let linked = link.message_id.filter(|id| self.message(*id).is_some());
        if let Some(message_id) = linked {
            self.show_message(message_id, window, cx);
            self.scroll_to_selected(cx);
        }
        cx.notify();
    }

    fn create_proposed_event(&mut self, event: &EventPrefill, cx: &mut Context<Self>) -> bool {
        let calendars = self.backend.calendars();
        let default = Preferences::global(cx).default_calendar;
        let Some(calendar) = event.calendar(&calendars, default) else {
            self.push_toast(
                "To add events, connect a calendar you can edit",
                ToastTone::Default,
                false,
                cx,
            );
            return false;
        };
        let request = event.save_request(calendar, self.backend.display_timezone());
        let change = CalendarChange::Save {
            event: None,
            request: Box::new(request),
            label: "Event created".into(),
            reminder: None,
        };
        match change.apply(SeriesScope::AllEvents, self.backend.as_ref()) {
            Ok(applied) => {
                note_applied_change(applied, cx);
                true
            }
            Err(err) => {
                self.push_toast(calendar_error_message(err), ToastTone::Error, false, cx);
                false
            }
        }
    }

    /// Runs the same commands as the list and the reader, so Undo takes them back. The
    /// conversations are looked up again, because they can have changed since the proposal.
    fn apply_proposed_triage(
        &mut self,
        threads: &[ThreadId],
        change: TriageChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let threads: Vec<ThreadSummary> = threads
            .iter()
            .filter_map(|id| self.backend.thread_summary(*id))
            .filter(|thread| change.changes(thread))
            .collect();
        if threads.is_empty() {
            self.push_toast(
                "There is nothing left to change",
                ToastTone::Default,
                false,
                cx,
            );
            return true;
        }
        let undo_steps = self.undo_stack.len();
        match change {
            TriageChange::Done => self.triage(Triage::Done, threads, window, cx),
            TriageChange::Star(_) => self.triage(Triage::Star, threads, window, cx),
            TriageChange::Pin(_) => self.triage(Triage::Pin, threads, window, cx),
            TriageChange::Snooze(until) => {
                let ids: Vec<ThreadId> = threads.iter().map(|thread| thread.id).collect();
                self.snooze_until(&ids, until, window, cx);
            }
            TriageChange::Move {
                account_id,
                folder_id,
                ..
            } => {
                let destination = Destination::Folder(account_id, folder_id);
                self.file_threads(threads, destination, window, cx);
            }
        }
        self.undo_stack.len() > undo_steps
    }
}

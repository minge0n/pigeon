use std::sync::Arc;

use gpui::{
    App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, Render, ScrollHandle,
    SharedString, Subscription, Task, Window, prelude::*,
};
use noon::IconName;
use pigeon_core::model::{AccountId, InboxFilterMode, ThreadId, ThreadSummary};

use crate::account_identity::visible_text;
use crate::actions::{SelectNextItem, SelectPrevItem};
use crate::bridge::{MailUiBackend, MailboxScope, ThreadListQuery};
use crate::palette::{PickerRow, picker_empty, picker_list, picker_surface};
use crate::text_input::{TextInput, TextInputEvent};
use crate::thread_link::ThreadLink;

const MAX_CHOICES: usize = 30;
const LINKS_HEADING: &str = "\n\nLinked conversations:\n";

/// A conversation that the user linked to a question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mention {
    pub(crate) thread_id: ThreadId,
    pub(crate) account_id: AccountId,
    pub(crate) subject: SharedString,
}

impl Mention {
    pub(crate) fn of(thread: &ThreadSummary) -> Self {
        let subject = visible_text(&thread.subject);
        Self {
            thread_id: thread.id,
            account_id: thread.account_id,
            subject: match subject.trim() {
                "" => "(no subject)".into(),
                subject => subject.to_string().into(),
            },
        }
    }
}

/// The question as the assistant gets it. It only names the addresses of the linked mail. The
/// assistant would take a subject for words of the user, and anyone can write one.
pub(crate) fn with_links(question: &str, mentions: &[Mention]) -> String {
    if mentions.is_empty() {
        return question.to_string();
    }
    let links = mentions.iter();
    let links: Vec<String> = links.map(|it| ThreadLink::address(it.thread_id)).collect();
    format!("{question}{LINKS_HEADING}{}", links.join("\n"))
}

/// Takes the links that [`with_links`] added off a question again.
pub(crate) fn without_links(question: &str) -> (&str, Vec<ThreadId>) {
    let Some((text, links)) = question.rsplit_once(LINKS_HEADING) else {
        return (question, Vec::new());
    };
    let threads = links
        .lines()
        .map(|link| Some(ThreadLink::parse(link)?.thread_id));
    match threads.collect::<Option<Vec<ThreadId>>>() {
        Some(threads) => (text, threads),
        None => (question, Vec::new()),
    }
}

pub(crate) enum MentionPickerEvent {
    Dismissed,
    Picked(Mention),
}

/// Finds a conversation of any account. It starts with the open one and the newest ones.
pub(crate) struct MentionPicker {
    backend: Arc<dyn MailUiBackend>,
    input: Entity<TextInput>,
    open_thread: Option<Mention>,
    choices: Vec<Mention>,
    highlighted: usize,
    scroll: ScrollHandle,
    /// While it runs, the choices are those of the text before.
    search: Option<Task<()>>,
    /// Return was pressed while the search still ran.
    picks_first: bool,
    _typing: Subscription,
}

impl EventEmitter<MentionPickerEvent> for MentionPicker {}

impl MentionPicker {
    pub(crate) fn new(
        backend: Arc<dyn MailUiBackend>,
        open_thread: Option<Mention>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input =
            cx.new(|cx| TextInput::new("Find a conversation", window, cx).with_borderless(true));
        let typing = cx.subscribe_in(&input, window, Self::on_input_event);
        let mut picker = Self {
            backend,
            input,
            choices: open_thread.clone().into_iter().collect(),
            open_thread,
            highlighted: 0,
            scroll: ScrollHandle::new(),
            search: None,
            picks_first: false,
            _typing: typing,
        };
        picker.find(String::new(), cx);
        picker
    }

    fn find(&mut self, text: String, cx: &mut Context<Self>) {
        let first = self.open_thread.clone().filter(|_| text.trim().is_empty());
        let query = ThreadListQuery {
            scope: MailboxScope::UnifiedInbox,
            inbox_filter: InboxFilterMode::ActiveAndDoneInline,
            search_chips: Vec::new(),
            free_text: text,
        };
        let backend = self.backend.clone();
        let found = cx.background_executor().spawn(async move {
            let threads = backend.list_threads_page(&query, None).items;
            let found = threads.iter().map(Mention::of);
            let rest =
                found.filter(|it| Some(it.thread_id) != first.as_ref().map(|it| it.thread_id));
            let choices: Vec<Mention> = first.clone().into_iter().chain(rest).collect();
            choices.into_iter().take(MAX_CHOICES).collect()
        });
        self.picks_first = false;
        self.search = Some(cx.spawn(async move |this, cx| {
            let choices = found.await;
            this.update(cx, |this, cx| {
                this.search = None;
                this.choices = choices;
                this.highlighted = 0;
                this.scroll.scroll_to_item(0);
                if std::mem::take(&mut this.picks_first) {
                    this.pick(0, cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn on_input_event(
        &mut self,
        _: &Entity<TextInput>,
        event: &TextInputEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed(text) => self.find(text.to_string(), cx),
            TextInputEvent::Submitted(_) if self.search.is_some() => self.picks_first = true,
            TextInputEvent::Submitted(_) => self.pick(self.highlighted, cx),
            TextInputEvent::Cancelled => cx.emit(MentionPickerEvent::Dismissed),
            TextInputEvent::TabPressed
            | TextInputEvent::BackTabPressed
            | TextInputEvent::BackspaceOnEmpty => {}
        }
    }

    fn pick(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(mention) = self.choices.get(index) {
            cx.emit(MentionPickerEvent::Picked(mention.clone()));
        }
    }

    fn move_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(last) = self.choices.len().checked_sub(1) else {
            return;
        };
        self.highlighted = self.highlighted.saturating_add_signed(delta).min(last);
        self.scroll.scroll_to_item(self.highlighted);
        cx.notify();
    }
}

impl Focusable for MentionPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Render for MentionPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<_> = self
            .choices
            .iter()
            .enumerate()
            .map(|(index, mention)| {
                PickerRow {
                    id: SharedString::from(format!("ai-chat-mention-{}", mention.thread_id)),
                    icon: IconName::Mail,
                    label: mention.subject.clone(),
                    shortcut: None,
                    is_highlighted: index == self.highlighted,
                }
                .render(cx)
                .on_mouse_move(cx.listener(move |this, _, _, cx| {
                    if this.highlighted != index {
                        this.highlighted = index;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.pick(index, cx)))
            })
            .collect();
        let list = if rows.is_empty() {
            picker_empty("No conversation found", cx)
        } else {
            picker_list("ai-chat-mention-choices", &self.scroll, rows)
        };
        picker_surface(IconName::Search, &self.input, list, cx)
            .on_action(cx.listener(|this, _: &SelectPrevItem, _, cx| this.move_highlight(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNextItem, _, cx| this.move_highlight(1, cx)))
    }
}

use gpui::{
    AnyElement, App, ClickEvent, Context, Focusable, ObjectFit, Render, Role, ScrollHandle,
    SharedString, Window, div, img, prelude::*, px, relative,
};
use noon::{
    Button, ButtonSize, Dot, FontWeight, Icon, IconButton, IconName, MotionDuration, MotionExt,
    NoonAppExt, ProjectHue, Radius, SETTLE_RISE_PX, Spinner, TypeScale,
};
use pigeon_core::email_ast::ImageSource;
use pigeon_core::markdown_mime::ComposeMode;
use pigeon_core::model::{EmailAddress, ThreadSummary};

use crate::account_identity::{mailbox_text, visible_text};
use crate::actions::{CTX_AI_CHAT, InputCopy, InputSelectAll, NextControl, PrevControl};
use crate::ai_chat::{
    AiChat, CardPlace, CardState, ChatContext, ChatEvent, Ending, Exchange, StepState,
};
use crate::ai_chat_images::ChatImage;
use crate::ai_chat_mentions::Mention;
use crate::ai_proposals::{Proposal, ProposedCalendar, TriageChange};
use crate::bridge::ComposerDraftPayload;
use crate::chrome::{scroll_with_key, toolbar, toolbar_button, toolbar_group};
use crate::event_prefill::EventPrefill;
use crate::reader_body::{BodyImage, BodyRenderer};
use crate::reader_selection::{
    Lead, SelectionArea, TextSource, render_selection_layer, selectable_text,
};
use crate::thread_link::ThreadLink;
use crate::thread_list_triage::conversations;
use crate::workspace::PigeonWorkspace;

const PANEL_PADDING: f32 = 14.0;
const CARD_LABEL_WIDTH: f32 = 60.0;
const BODY_PREVIEW_LINES: usize = 8;
const CHIP_HEIGHT: f32 = 26.0;
/// A longer list scrolls inside its card.
const CARD_CONVERSATIONS: usize = 5;
const CONVERSATION_HEIGHT: f32 = 38.0;
/// Cuts the last row in half, which shows that there are more.
const CONVERSATION_LIST_HEIGHT: f32 = CONVERSATION_HEIGHT * 5.5;

const MAIL_SUGGESTIONS: [&str; 3] = [
    "What do I need to do here?",
    "Draft a reply to this",
    "Find an hour to meet this week",
];
const CALENDAR_SUGGESTIONS: [&str; 3] = [
    "What needs preparing on these days?",
    "Find two free hours to focus",
    "Which mail is about these meetings?",
];
const GENERAL_SUGGESTIONS: [&str; 3] = [
    "What came in today that needs an answer?",
    "What is on my calendar tomorrow?",
    "Find the latest invoice",
];

/// Names come from the model, and it from the mail it read. Only the address tells who gets this.
fn people_line(label: &'static str, people: &[EmailAddress], cx: &App) -> gpui::Div {
    let people: Vec<String> = people.iter().map(mailbox_text).collect();
    let people = people.join(", ");
    let selector = format!("{label}: {people}");
    card_line(label, people, cx).debug_selector(move || selector)
}

/// One line of a card: what it is, and the value in full.
fn card_line(label: &'static str, value: impl IntoElement, cx: &App) -> gpui::Div {
    div()
        .flex()
        .items_start()
        .gap(px(8.0))
        .min_w_0()
        .child(
            div()
                .w(px(CARD_LABEL_WIDTH))
                .flex_shrink_0()
                .text_color(cx.noon().colors.text_3)
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(value))
}

/// A small box for something that goes with a question.
fn chip(cx: &App) -> gpui::Div {
    let colors = cx.noon().colors;
    div()
        .h(px(CHIP_HEIGHT))
        .max_w_full()
        .min_w_0()
        .px(px(8.0))
        .flex()
        .items_center()
        .gap(px(6.0))
        .rounded(px(Radius::SM))
        .bg(colors.surface_2)
        .text_size(px(TypeScale::XS))
        .text_color(colors.text_2)
}

fn mention_label(mention: &Mention) -> gpui::Div {
    div()
        .min_w_0()
        .truncate()
        .child(format!("@ {}", mention.subject))
}

fn preview(image: &ChatImage, cx: &App) -> gpui::Div {
    let frame = div()
        .flex_shrink_0()
        .size(px(CHIP_HEIGHT - 6.0))
        .flex()
        .items_center()
        .justify_center();
    match image.preview() {
        Some(preview) => frame.child(
            img(preview.clone())
                .size_full()
                .object_fit(ObjectFit::Cover)
                .rounded(px(Radius::XS)),
        ),
        None => frame.child(
            Icon::new(IconName::Image)
                .size(12.0)
                .color(cx.noon().colors.text_3),
        ),
    }
}

impl PigeonWorkspace {
    pub(crate) fn render_ai_chat(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(chat) = self.ai_chat.clone() else {
            return div().into_any_element();
        };
        self.update_chat_context(&chat, cx);
        let colors = cx.noon().colors;
        let started = chat.clone();
        let new_chat = toolbar_button("ai-chat-new", IconName::Plus)
            .tooltip("New chat")
            .tab_stop(true)
            .disabled(chat.read(cx).exchanges.is_empty())
            .on_click(move |_, window, cx| {
                started.update(cx, |chat, cx| chat.start_over(window, cx))
            });
        div()
            .key_context(CTX_AI_CHAT)
            .on_action(cx.listener(|_, _: &NextControl, window, cx| window.focus_next(cx)))
            .on_action(cx.listener(|_, _: &PrevControl, window, cx| window.focus_prev(cx)))
            .size_full()
            .flex()
            .flex_col()
            .child(
                toolbar("ai-chat-toolbar", colors)
                    .pl(px(16.0))
                    .pr(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(TypeScale::BASE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("AI Chat"),
                    )
                    .child(
                        toolbar_group()
                            .child(
                                div()
                                    .debug_selector(|| "ai-chat-new".to_string())
                                    .child(new_chat),
                            )
                            .child(self.render_rail_toggles(cx)),
                    ),
            )
            .child(div().flex_1().min_h_0().child(chat))
            .into_any_element()
    }
}

impl AiChat {
    fn render_welcome(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let focus_ring = cx.noon().shadows.focus_ring;
        let suggestions = if !self.mentions.is_empty() {
            MAIL_SUGGESTIONS
        } else if self.attached_context().is_some() {
            CALENDAR_SUGGESTIONS
        } else {
            GENERAL_SUGGESTIONS
        };
        let suggestions = suggestions.into_iter().enumerate().map(|(index, text)| {
            let focus_ring = focus_ring.clone();
            div()
                .id(("ai-chat-suggestion", index))
                .debug_selector(move || format!("ai-chat-suggestion-{index}"))
                .role(Role::Button)
                .aria_label(text)
                .px(px(12.0))
                .py(px(8.0))
                .rounded(px(Radius::MD))
                .border_1()
                .border_color(colors.border)
                .bg(colors.card_bg)
                .text_color(colors.text_1)
                .cursor_pointer()
                .tab_index(0)
                .focus_visible(move |style| style.shadow(focus_ring))
                .hover(|style| style.bg(colors.surface_2))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.ask_with_links(text.to_string(), cx);
                    this.focus_input(window, cx);
                }))
                .child(text)
        });
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(div().pb(px(4.0)).text_color(colors.text_2).child(
                "AI Chat reads your mail and calendars to answer. You confirm every change.",
            ))
            .children(suggestions)
            .into_any_element()
    }

    /// What the assistant looked at, folded into one line. What it proposes is not a part of this,
    /// so nothing that waits for the user can be hidden.
    fn render_steps(
        &self,
        index: usize,
        exchange: &Exchange,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if exchange.steps.is_empty() {
            return None;
        }
        let colors = cx.noon().colors;
        let steps = exchange
            .shows_steps
            .then(|| self.render_step_list(exchange, cx));
        Some(
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(4.0))
                .min_w_0()
                .text_size(px(TypeScale::XS))
                .text_color(colors.text_3)
                .child(self.render_steps_header(index, exchange, cx))
                .children(steps)
                .into_any_element(),
        )
    }

    fn render_steps_header(
        &self,
        index: usize,
        exchange: &Exchange,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let focus_ring = cx.noon().shadows.focus_ring;
        let label = SharedString::from(exchange.steps_label());
        let selector = format!("ai-chat-tools-{index} {label}");
        let is_open = exchange.shows_steps;
        let mut steps = exchange.steps.iter();
        let is_running = steps.any(|step| step.state == StepState::Running);
        let chevron = div().size(px(12.0)).flex_shrink_0().spring_to(
            SharedString::from(format!("ai-chat-tools-chevron-{}", exchange.id)),
            if is_open { 90.0 } else { 0.0 },
            move |el, degrees| {
                el.child(
                    Icon::new(IconName::ChevronRight)
                        .size(12.0)
                        .color(colors.text_3)
                        .rotate(degrees),
                )
            },
        );
        div()
            .id(("ai-chat-tools", index))
            .debug_selector(move || selector)
            .role(Role::Button)
            .aria_label(label.clone())
            .aria_expanded(is_open)
            .h(px(22.0))
            .ml(px(-4.0))
            .pl(px(4.0))
            .pr(px(8.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .rounded(px(Radius::XS))
            .cursor_pointer()
            .tab_index(0)
            .focus_visible(move |style| style.shadow(focus_ring))
            .hover(|style| style.bg(colors.surface_2).text_color(colors.text_1))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.toggle_steps(index, cx)))
            .child(chevron)
            .child(label)
            .children(is_running.then(|| Spinner::new().size(12.0)))
            .into_any_element()
    }

    fn render_step_list(&self, exchange: &Exchange, cx: &App) -> AnyElement {
        let colors = cx.noon().colors;
        let steps = exchange.steps.iter().enumerate().map(|(index, step)| {
            let mark = match step.state {
                StepState::Running => Spinner::new().size(12.0).into_any_element(),
                StepState::Done => Icon::new(IconName::Check)
                    .size(12.0)
                    .color(colors.text_3)
                    .into_any_element(),
                StepState::Failed => Icon::new(IconName::Alert)
                    .size(12.0)
                    .color(colors.warn.text)
                    .into_any_element(),
            };
            div()
                .debug_selector(move || format!("ai-chat-step-{index}"))
                .flex()
                .items_start()
                .gap(px(6.0))
                .min_w_0()
                .child(div().flex_shrink_0().pt(px(3.0)).child(mark))
                .child(div().flex_1().min_w_0().child(step.label()))
        });
        div()
            .id(SharedString::from(format!("ai-chat-steps-{}", exchange.id)))
            .role(Role::Status)
            .pl(px(16.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .min_w_0()
            .children(steps)
            .into_any_element()
    }

    fn render_answer(
        &self,
        index: usize,
        exchange: &Exchange,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if exchange.blocks.is_empty() {
            return None;
        }
        let colors = cx.noon().colors;
        // An answer never makes Pigeon fetch an image, because its address could carry mail out.
        let image_for = |_: &ImageSource| BodyImage::Blocked;
        let mut renderer = BodyRenderer::new(exchange.id, colors, &self.open_quotes, &image_for)
            .selectable(
                TextSource::Chat,
                self.text.texts.clone(),
                self.text.selected_in(TextSource::Chat),
            );
        let blocks = renderer.blocks(&exchange.blocks, cx);
        let copy = (exchange.ending != Ending::Running).then(|| {
            let button = IconButton::new(("ai-chat-copy", index), IconName::Copy)
                .size(24.0)
                .icon_size(13.0)
                .tooltip("Copy answer")
                .tab_stop(true)
                .on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| this.copy_answer(index, cx)),
                );
            div().flex().ml(px(-5.0)).child(button)
        });
        Some(
            div()
                .debug_selector(move || format!("ai-chat-answer-{index}"))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .min_w_0()
                .line_height(relative(1.55))
                .children(blocks)
                .children(copy)
                .into_any_element(),
        )
    }

    fn render_ending(
        &self,
        index: usize,
        exchange: &Exchange,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let colors = cx.noon().colors;
        let is_latest = index + 1 == self.exchanges.len();
        let retry = is_latest.then(|| {
            div().debug_selector(|| "ai-chat-retry".to_string()).child(
                Button::outline("ai-chat-retry", "Try Again")
                    .size(ButtonSize::Xs)
                    .tab_stop(true)
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.try_again(cx);
                        this.focus_input(window, cx);
                    })),
            )
        });
        let note = |text: SharedString| div().text_color(colors.text_3).child(text);
        let content = match &exchange.ending {
            Ending::Running
                if exchange
                    .steps
                    .iter()
                    .any(|it| it.state == StepState::Running) =>
            {
                return None;
            }
            Ending::Running => div()
                .id("ai-chat-thinking")
                .role(Role::Status)
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(px(TypeScale::XS))
                .text_color(colors.text_3)
                .child(Spinner::new().size(12.0))
                .child("Thinking…")
                .into_any_element(),
            Ending::Answered if exchange.is_empty() => div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(8.0))
                .child(note("No answer came back.".into()))
                .children(retry)
                .into_any_element(),
            Ending::Answered => return None,
            Ending::OutOfSteps => {
                note("AI stopped before it was done. Ask it to go on.".into()).into_any_element()
            }
            Ending::Stopped => div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(note("Stopped".into()))
                .children(retry)
                .into_any_element(),
            Ending::Failed(problem) => {
                let settings = problem.is_setup.then(|| {
                    div()
                        .debug_selector(|| "ai-chat-settings".to_string())
                        .child(
                            Button::outline("ai-chat-settings", "AI Settings…")
                                .size(ButtonSize::Xs)
                                .tab_stop(true)
                                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                    cx.emit(ChatEvent::OpenSettings)
                                })),
                        )
                });
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id(("ai-chat-problem", index))
                            .debug_selector(|| "ai-chat-problem".to_string())
                            .role(Role::Alert)
                            .text_color(colors.danger.text)
                            .child(problem.message.clone()),
                    )
                    .child(div().flex().gap(px(6.0)).children(retry).children(settings))
                    .into_any_element()
            }
        };
        Some(content)
    }

    fn card_button(
        &self,
        (exchange, card): CardPlace,
        name: &'static str,
        button: fn(SharedString, SharedString) -> Button,
        label: impl Into<SharedString>,
        event: ChatEvent,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = label.into();
        let id = SharedString::from(format!("{name}-{exchange}-{card}"));
        let selector = id.clone();
        div()
            .debug_selector(move || selector.to_string())
            .child(
                button(id, label)
                    .size(ButtonSize::Xs)
                    .tab_stop(true)
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| cx.emit(event.clone()))),
            )
            .into_any_element()
    }

    fn render_message_card(
        &self,
        place: CardPlace,
        draft: &ComposerDraftPayload,
        text: &str,
        cx: &mut Context<Self>,
    ) -> (IconName, &'static str, AnyElement, AnyElement) {
        let colors = cx.noon().colors;
        let (icon, title) = match draft.mode {
            ComposeMode::New => (IconName::SquarePen, "New message"),
            ComposeMode::Reply => (IconName::Reply, "Reply"),
            ComposeMode::ReplyAll => (IconName::ReplyAll, "Reply to all"),
            ComposeMode::Forward => (IconName::Forward, "Forward"),
        };
        let to = match draft.to.is_empty() {
            true => card_line("To", "Nobody yet", cx),
            false => people_line("To", &draft.to, cx),
        };
        let content = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .min_w_0()
            .child(to)
            .when(!draft.cc.is_empty(), |el| {
                el.child(people_line("Cc", &draft.cc, cx))
            })
            .child(card_line("Subject", visible_text(&draft.subject), cx))
            .child(
                div()
                    .pt(px(6.0))
                    .mt(px(4.0))
                    .border_t_1()
                    .border_color(colors.border)
                    .line_clamp(BODY_PREVIEW_LINES)
                    .text_ellipsis()
                    .child(text.to_string()),
            );
        let compose =
            {
                let draft = draft.clone();
                div()
                    .debug_selector(move || format!("ai-card-compose-{}-{}", place.0, place.1))
                    .child(
                        Button::primary(
                            SharedString::from(format!("ai-card-compose-{}-{}", place.0, place.1)),
                            "Open in Composer",
                        )
                        .size(ButtonSize::Xs)
                        .tab_stop(true)
                        .on_click(cx.listener(
                            move |this, _: &ClickEvent, _, cx| this.open_message(&draft, cx),
                        )),
                    )
            };
        (
            icon,
            title,
            content.into_any_element(),
            compose.into_any_element(),
        )
    }

    fn render_event_card(
        &self,
        place: CardPlace,
        event: &EventPrefill,
        when: &str,
        calendar: Option<&ProposedCalendar>,
        cx: &mut Context<Self>,
    ) -> (AnyElement, AnyElement) {
        let colors = cx.noon().colors;
        let calendar = calendar.map(|calendar| {
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(Dot::project(ProjectHue::from_hex(calendar.color_hex)).size(8.0))
                .child(div().min_w_0().truncate().child(calendar.name.clone()))
        });
        let content = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .min_w_0()
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .child(event.title.clone()),
            )
            .child(card_line("When", when.to_string(), cx))
            .children(calendar.map(|calendar| card_line("Calendar", calendar, cx)))
            .children(
                event
                    .location
                    .clone()
                    .map(|location| card_line("Where", location, cx)),
            )
            .when(!event.guests.is_empty(), |el| {
                el.child(people_line("Guests", &event.guests, cx)).child(
                    div()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .child("Creating this event invites the guests."),
                )
            })
            .when(!event.notes.trim().is_empty(), |el| {
                el.child(card_line("Notes", event.notes.trim().to_string(), cx))
            });
        let boxed = Box::new(event.clone());
        let edit = self.card_button(
            place,
            "ai-card-edit-event",
            Button::outline,
            "Edit in Calendar",
            ChatEvent::EditEvent(boxed.clone()),
            cx,
        );
        let create = self.card_button(
            place,
            "ai-card-create-event",
            Button::primary,
            "Create Event",
            ChatEvent::CreateEvent(place, boxed),
            cx,
        );
        let actions = div()
            .flex()
            .flex_wrap()
            .gap(px(6.0))
            .child(create)
            .child(edit);
        (content.into_any_element(), actions.into_any_element())
    }

    /// One conversation that a card changes: who takes part, and what it is about.
    fn render_affected_thread(
        &self,
        place: CardPlace,
        index: usize,
        thread: &ThreadSummary,
        cx: &App,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let people: Vec<String> = thread
            .participants_preview
            .iter()
            .map(mailbox_text)
            .collect();
        let people: SharedString = match people.is_empty() {
            true => "Unknown sender".into(),
            false => people.join(", ").into(),
        };
        let subject: SharedString = match visible_text(&thread.subject) {
            subject if subject.is_empty() => "(no subject)".into(),
            subject => subject.into(),
        };
        let name = SharedString::from(format!("{people}: {subject}"));
        let id = format!("ai-card-thread-{}-{}-{index}", place.0, place.1);
        let selector = format!("{id} {name}");
        div()
            .id(SharedString::from(id))
            .debug_selector(move || selector)
            .role(Role::ListItem)
            .aria_label(name.clone())
            .tooltip(move |_, cx| noon::tooltip_view(name.clone(), None, cx))
            .h(px(CONVERSATION_HEIGHT))
            .flex_shrink_0()
            .min_w_0()
            .flex()
            .flex_col()
            .justify_center()
            .child(div().min_w_0().truncate().child(people))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_2)
                    .child(subject),
            )
            .into_any_element()
    }

    /// Every conversation that the card changes. A long list scrolls by itself, with the pointer
    /// or with the keyboard, so that the button stays near.
    fn render_affected_threads(
        &self,
        place: CardPlace,
        threads: &[ThreadSummary],
        scroll: &ScrollHandle,
        cx: &App,
    ) -> AnyElement {
        let rows = threads
            .iter()
            .enumerate()
            .map(|(index, thread)| self.render_affected_thread(place, index, thread, cx));
        let id = SharedString::from(format!("ai-card-threads-{}-{}", place.0, place.1));
        let selector = id.clone();
        let list = div()
            .id(id)
            .debug_selector(move || selector.to_string())
            .role(Role::List)
            .aria_label(conversations(threads.len()))
            .min_w_0()
            .flex()
            .flex_col()
            .children(rows);
        if threads.len() <= CARD_CONVERSATIONS {
            return list.into_any_element();
        }
        let colors = cx.noon().colors;
        let focus_ring = cx.noon().shadows.focus_ring;
        let (by_key, by_wheel) = (scroll.clone(), scroll.clone());
        list.max_h(px(CONVERSATION_LIST_HEIGHT))
            .px(px(8.0))
            .rounded(px(Radius::MD))
            .bg(colors.surface_2)
            .overflow_y_scroll()
            .track_scroll(scroll)
            .tab_index(0)
            .focus_visible(move |style| style.shadow(focus_ring))
            .on_key_down(move |event, window, cx| {
                if scroll_with_key(&by_key, event, CONVERSATION_HEIGHT) {
                    cx.stop_propagation();
                    window.refresh();
                }
            })
            .on_scroll(move |_, _, cx| {
                // The chat behind it scrolls only once this list is at its end.
                let is_within = px(0.0) >= by_wheel.offset().y
                    && by_wheel.offset().y >= -by_wheel.max_offset().y;
                if is_within {
                    cx.stop_propagation();
                }
            })
            .into_any_element()
    }

    fn render_triage_card(
        &self,
        place: CardPlace,
        threads: &[ThreadSummary],
        change: &TriageChange,
        scroll: &ScrollHandle,
        cx: &mut Context<Self>,
    ) -> (AnyElement, AnyElement) {
        let content = self.render_affected_threads(place, threads, scroll, cx);
        let label: SharedString = match threads.len() {
            0 | 1 => "Apply".into(),
            count => format!("Apply to {}", conversations(count)).into(),
        };
        let ids = threads.iter().map(|thread| thread.id).collect();
        let event = ChatEvent::Triage(place, ids, change.clone());
        let apply = self.card_button(place, "ai-card-apply", Button::primary, label, event, cx);
        (content, apply)
    }

    fn render_card(
        &self,
        place: CardPlace,
        exchange: &Exchange,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let card = &exchange.cards[place.1];
        let (icon, title, content, actions, done): (_, SharedString, _, _, _) = match &card.proposal
        {
            Proposal::Message { draft, text } => {
                let (icon, title, content, actions) =
                    self.render_message_card(place, draft, text, cx);
                (icon, title.into(), content, Some(actions), "")
            }
            Proposal::Event {
                event,
                when,
                calendar,
            } => {
                let (content, actions) =
                    self.render_event_card(place, event, when, calendar.as_ref(), cx);
                let icon = IconName::CalendarClock;
                (
                    icon,
                    "New event".into(),
                    content,
                    Some(actions),
                    "Event created",
                )
            }
            Proposal::Triage {
                title,
                threads,
                change,
            } => {
                let (content, actions) =
                    self.render_triage_card(place, threads, change, &card.scroll, cx);
                let icon = match change {
                    TriageChange::Done => IconName::Check,
                    TriageChange::Snooze(_) => IconName::Clock,
                    TriageChange::Star(_) => IconName::Star,
                    TriageChange::Pin(_) => IconName::Pin,
                    TriageChange::Move { .. } => IconName::Folder,
                };
                (
                    icon,
                    title.clone().into(),
                    content,
                    Some(actions),
                    "Applied",
                )
            }
            Proposal::Unusable(reason) => {
                let reason = div().child(reason.clone()).into_any_element();
                (IconName::Info, "Not possible".into(), reason, None, "")
            }
        };
        let footer = match card.state {
            CardState::Open => actions,
            CardState::Done => Some(
                div()
                    .id(SharedString::from(format!(
                        "ai-card-done-{}-{}",
                        place.0, place.1
                    )))
                    .debug_selector(move || format!("ai-card-done-{}-{}", place.0, place.1))
                    .role(Role::Status)
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_2)
                    .child(Icon::new(IconName::Check).size(12.0).color(colors.ok.text))
                    .child(done)
                    .into_any_element(),
            ),
        };
        div()
            .id(SharedString::from(format!(
                "ai-card-{}-{}",
                place.0, place.1
            )))
            .debug_selector(move || format!("ai-card-{}-{}", place.0, place.1))
            .role(Role::Group)
            .aria_label(title.clone())
            .flex()
            .flex_col()
            .gap(px(10.0))
            .min_w_0()
            .p(px(12.0))
            .rounded(px(Radius::LG))
            .border_1()
            .border_color(colors.border)
            .bg(colors.card_bg)
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(6.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(
                        div()
                            .flex_shrink_0()
                            .pt(px(2.0))
                            .child(Icon::new(icon).size(14.0).color(colors.text_2)),
                    )
                    .child(div().flex_1().min_w_0().child(title)),
            )
            .child(content)
            .children(footer.map(|footer| div().flex().child(footer)))
            .rise_in(
                SharedString::from(format!("ai-card-{}-{}", exchange.id, place.1)),
                SETTLE_RISE_PX,
                MotionDuration::SETTLE,
            )
            .into_any_element()
    }

    fn render_exchange(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let exchange = &self.exchanges[index];
        let cards: Vec<AnyElement> = (0..exchange.cards.len())
            .map(|card| self.render_card((index, card), exchange, cx))
            .collect();
        let (_, question) = selectable_text(
            &self.text.texts,
            TextSource::Chat,
            self.text.selected_in(TextSource::Chat).as_ref(),
            exchange.question.text.clone(),
            Lead::paragraph(),
            colors.selection,
        );
        let question = div()
            .debug_selector(move || format!("ai-chat-question-text-{index}"))
            .min_w_0()
            .cursor_text()
            .child(question);
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .min_w_0()
            .child(
                div()
                    .debug_selector(move || format!("ai-chat-question-{index}"))
                    .min_w_0()
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(Radius::LG))
                    .bg(colors.surface_2)
                    .child(question)
                    .children(self.render_question_extras(index, exchange, cx)),
            )
            .children(self.render_steps(index, exchange, cx))
            .children(self.render_answer(index, exchange, cx))
            .children(cards)
            .children(self.render_ending(index, exchange, cx))
            .into_any_element()
    }

    /// Says what the assistant knows is open, or offers to tell it.
    fn render_context(&self, context: &ChatContext, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let row = div().flex().min_w_0();
        if self.attached_context().is_none() {
            return row
                .child(
                    div()
                        .debug_selector(|| "ai-chat-attach".to_string())
                        .ml(px(-8.0))
                        .child(
                            Button::ghost("ai-chat-attach", "Use Open Calendar")
                                .size(ButtonSize::Xs)
                                .leading_icon(IconName::Plus)
                                .tab_stop(true)
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.attach_context();
                                    this.focus_input(window, cx);
                                })),
                        ),
                )
                .into_any_element();
        }
        let label = context.label.clone();
        let detach = IconButton::new("ai-chat-detach", IconName::X)
            .size(20.0)
            .icon_size(12.0)
            .tooltip("Ask without this")
            .tab_stop(true)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.detach_context();
                this.focus_input(window, cx);
            }));
        row.child(
            div()
                .id("ai-chat-context")
                .debug_selector(|| "ai-chat-context".to_string())
                .tooltip(move |_, cx| noon::tooltip_view(label.clone(), None, cx))
                .min_w_0()
                .max_w_full()
                .h(px(24.0))
                .pl(px(8.0))
                .pr(px(2.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .rounded(px(Radius::SM))
                .bg(colors.surface_2)
                .text_size(px(TypeScale::XS))
                .text_color(colors.text_2)
                .child(
                    Icon::new(IconName::Calendar)
                        .size(12.0)
                        .color(colors.text_3),
                )
                .child(div().min_w_0().truncate().child(context.label.clone()))
                .child(
                    div()
                        .debug_selector(|| "ai-chat-detach".to_string())
                        .flex_shrink_0()
                        .child(detach),
                ),
        )
        .into_any_element()
    }

    /// What the user put into a question that was asked.
    fn render_question_extras(
        &self,
        index: usize,
        exchange: &Exchange,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let question = &exchange.question;
        if question.mentions.is_empty() && question.images.is_empty() {
            return None;
        }
        let colors = cx.noon().colors;
        let focus_ring = cx.noon().shadows.focus_ring;
        let mentions = question
            .mentions
            .iter()
            .enumerate()
            .map(|(place, mention)| {
                let link = ThreadLink {
                    thread_id: mention.thread_id,
                    message_id: None,
                };
                let selector = format!(
                    "ai-chat-question-mention-{index}-{place} {}",
                    mention.subject
                );
                let focus_ring = focus_ring.clone();
                chip(cx)
                    .id(SharedString::from(format!(
                        "question-mention-{index}-{place}"
                    )))
                    .debug_selector(move || selector)
                    .role(Role::Link)
                    .aria_label(mention.subject.clone())
                    .tab_index(0)
                    .focus_visible(move |style| style.shadow(focus_ring))
                    .bg(colors.card_bg)
                    .cursor_pointer()
                    .hover(|style| style.text_color(colors.text_1))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        cx.emit(ChatEvent::OpenThread(link))
                    }))
                    .child(mention_label(mention))
                    .into_any_element()
            });
        let images = question.images.iter().enumerate().map(|(place, image)| {
            let selector = format!("ai-chat-question-image-{index}-{place} {}", image.label());
            chip(cx)
                .debug_selector(move || selector)
                .bg(colors.card_bg)
                .child(preview(image, cx))
                .child(div().min_w_0().truncate().child(image.label()))
                .into_any_element()
        });
        Some(
            div()
                .pt(px(6.0))
                .flex()
                .flex_wrap()
                .gap(px(6.0))
                .min_w_0()
                .children(mentions)
                .children(images)
                .into_any_element(),
        )
    }

    /// What goes with the next question, each with a button that takes it out again.
    fn render_draft_chips(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let is_reading = self.is_reading_images();
        if self.mentions.is_empty() && self.images.is_empty() && !is_reading {
            return None;
        }
        let remove = |id: String,
                      label: &'static str,
                      run: fn(&mut Self, usize, &mut Context<Self>),
                      index: usize,
                      cx: &mut Context<Self>| {
            let selector = id.clone();
            div()
                .debug_selector(move || selector)
                .flex_shrink_0()
                .child(
                    IconButton::new(SharedString::from(id), IconName::X)
                        .size(20.0)
                        .icon_size(12.0)
                        .tooltip(label)
                        .tab_stop(true)
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            run(this, index, cx);
                            this.focus_input(window, cx);
                        })),
                )
        };
        let mut chips: Vec<AnyElement> = Vec::new();
        for (index, mention) in self.mentions.iter().enumerate() {
            let selector = format!("ai-chat-mentioned-{index} {}", mention.subject);
            let id = format!("ai-chat-unmention-{index}");
            chips.push(
                chip(cx)
                    .debug_selector(move || selector)
                    .pr(px(2.0))
                    .child(mention_label(mention))
                    .child(remove(id, "Remove this link", Self::unmention, index, cx))
                    .into_any_element(),
            );
        }
        for (index, image) in self.images.iter().enumerate() {
            let selector = format!("ai-chat-image-{index} {}", image.label());
            let id = format!("ai-chat-remove-image-{index}");
            chips.push(
                chip(cx)
                    .debug_selector(move || selector)
                    .pr(px(2.0))
                    .child(preview(image, cx))
                    .child(div().min_w_0().truncate().child(image.label()))
                    .child(remove(
                        id,
                        "Remove this image",
                        Self::remove_image,
                        index,
                        cx,
                    ))
                    .into_any_element(),
            );
        }
        if is_reading {
            chips.push(
                chip(cx)
                    .id("ai-chat-reading-image")
                    .debug_selector(|| "ai-chat-reading-image".to_string())
                    .role(Role::Status)
                    .child(Spinner::new().size(12.0))
                    .child("Adding image…")
                    .into_any_element(),
            );
        }
        Some(
            div()
                .flex()
                .flex_wrap()
                .gap(px(6.0))
                .min_w_0()
                .children(chips)
                .into_any_element(),
        )
    }

    fn render_picker(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let picker = self.picker.as_ref()?;
        Some(
            div()
                .debug_selector(|| "ai-chat-mentions".to_string())
                .absolute()
                .bottom_full()
                .left(px(PANEL_PADDING))
                .right(px(PANEL_PADDING))
                .occlude()
                .on_mouse_down_out(cx.listener(|this, _, window, cx| this.close_picker(window, cx)))
                .child(picker.view.clone())
                .into_any_element(),
        )
    }

    fn render_field_tools(&self, cx: &mut Context<Self>) -> AnyElement {
        let tool = |id: &'static str, icon: IconName, label: &'static str| {
            IconButton::new(id, icon)
                .size(24.0)
                .icon_size(14.0)
                .tooltip(label)
                .tab_stop(true)
        };
        let place = |id: &'static str| div().debug_selector(move || id.to_string());
        let mention = tool("ai-chat-mention", IconName::Link, "Link a conversation (@)").on_click(
            cx.listener(|this, _: &ClickEvent, window, cx| this.open_picker(None, window, cx)),
        );
        let image = tool("ai-chat-attach-image", IconName::Image, "Attach images").on_click(
            cx.listener(|this, _: &ClickEvent, window, cx| {
                this.focus_input(window, cx);
                this.prompt_for_images(window, cx);
            }),
        );
        div()
            .flex()
            .gap(px(2.0))
            .child(place("ai-chat-mention").child(mention))
            .child(place("ai-chat-attach-image").child(image))
            .into_any_element()
    }

    fn render_question_field(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let tokens = cx.noon();
        let colors = tokens.colors;
        let ring = tokens.shadows.ring;
        let is_focused = self.input.focus_handle(cx).is_focused(window);
        let is_blank = self.input.read(cx).text().trim().is_empty();
        let button = if self.is_answering() {
            div().debug_selector(|| "ai-chat-stop".to_string()).child(
                Button::outline("ai-chat-stop", "Stop")
                    .size(ButtonSize::Xs)
                    .leading_icon(IconName::Stop)
                    .tab_stop(true)
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.stop(cx);
                        this.focus_input(window, cx);
                    })),
            )
        } else {
            div().debug_selector(|| "ai-chat-send".to_string()).child(
                Button::primary("ai-chat-send", "Send")
                    .size(ButtonSize::Xs)
                    .kbd("↵")
                    .disabled(is_blank)
                    .tab_stop(true)
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.send(window, cx);
                        this.focus_input(window, cx);
                    })),
            )
        };
        let problem = self.image_problem().map(|problem| {
            div()
                .id("ai-chat-image-problem")
                .debug_selector(|| "ai-chat-image-problem".to_string())
                .role(Role::Alert)
                .text_size(px(TypeScale::XS))
                .text_color(colors.danger.text)
                .child(problem.clone())
        });
        div()
            .relative()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .px(px(PANEL_PADDING))
            .py(px(12.0))
            .border_t_1()
            .border_color(colors.border)
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| {
                if this.text.clear() {
                    cx.notify();
                }
            }))
            .children(
                self.context
                    .as_ref()
                    .map(|context| self.render_context(context, cx)),
            )
            .children(self.render_draft_chips(cx))
            .children(problem)
            .child(
                div()
                    .debug_selector(|| "ai-chat-input".to_string())
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .pl(px(12.0))
                    .pr(px(6.0))
                    .pt(px(8.0))
                    .pb(px(6.0))
                    .rounded(px(Radius::LG))
                    .border_1()
                    .border_color(if is_focused {
                        colors.ring_color
                    } else {
                        colors.input
                    })
                    .bg(colors.field)
                    .when(is_focused, |el| el.shadow(ring))
                    .child(self.input.clone())
                    .child(
                        div()
                            .ml(px(-6.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(self.render_field_tools(cx))
                            .child(button),
                    ),
            )
            .children(self.render_picker(cx))
            .into_any_element()
    }
}

impl Render for AiChat {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        self.text.texts.clear();
        let exchanges: Vec<AnyElement> = (0..self.exchanges.len())
            .map(|index| self.render_exchange(index, cx))
            .collect();
        let welcome = exchanges.is_empty().then(|| self.render_welcome(cx));
        let area = SelectionArea {
            scroll: self.text.scroll.clone(),
            holds: |_| true,
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .text_size(px(TypeScale::SM))
            .text_color(colors.text_1)
            .capture_action(cx.listener(|this, _: &InputCopy, _, cx| this.copy_selection(cx)))
            .capture_action(cx.listener(|this, _: &InputSelectAll, _, cx| this.select_all(cx)))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(render_selection_layer(area, cx))
                    .child(
                        div()
                            .id("ai-chat-transcript")
                            .role(Role::Log)
                            .aria_label("Conversation with AI")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.text.scroll)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(24.0))
                                    .p(px(PANEL_PADDING))
                                    .children(welcome)
                                    .children(exchanges),
                            ),
                    ),
            )
            .children(self.render_clicked_link(cx))
            .child(self.render_question_field(window, cx))
    }
}

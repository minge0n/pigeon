use chrono::{Duration, Utc};
use gpui::{
    AnyElement, App, ClickEvent, Context, Div, Role, SharedString, Stateful, Task, Window, div,
    point, prelude::*, px, relative,
};
use noon::{
    Button, ButtonSize, FontWeight, Icon, IconButton, IconName, MotionDuration, MotionExt,
    NoonAppExt, Radius, SETTLE_RISE_PX, Skeleton, ToastTone, TypeScale, tooltip_view,
};
use pigeon_ai::tasks::{CitedBullet, ExtractedCalendarDraft, ThreadCatchUpBrief};
use pigeon_ai::{AiCapability, AiError, AiOutputLanguage};
use pigeon_core::ical::Tz;
use pigeon_core::model::MessageId;

use crate::actions::{OpenThread, QuickLookAttachment};
use crate::ai::{self, AiProblem};
use crate::bridge::{MessageDetail, ThreadDetail};
use crate::calendar::{default_event_minutes, today_in};
use crate::calendar_editor::EventEditorTarget;
use crate::calendar_layout::instant_at;
use crate::event_editor_window::{next_slot, open_event_editor};
use crate::event_prefill::{EventPrefill, EventTime};
use crate::reader::{format_message_time, newest_message_id, sender_name};
use crate::reader_selection::{Lead, TextSource, selectable_text};
use crate::settings::SettingsTab;
use crate::windows::show_settings;
use crate::workspace::PigeonWorkspace;

const DISMISS_BUTTON_SIZE: f32 = 24.0;
const SOURCE_HEIGHT: f32 = 20.0;

/// The summary of the open conversation. Dropping it stops the request.
#[derive(Debug)]
pub(crate) struct ConversationSummary {
    state: SummaryState,
    /// The choice in Settings that it was written with.
    language: AiOutputLanguage,
    _request: Task<()>,
}

#[derive(Debug)]
enum SummaryState {
    Reading,
    Ready(ThreadCatchUpBrief),
    Failed(AiProblem),
}

/// A message that AI looks for an event in. Dropping it stops the request.
#[derive(Debug)]
pub(crate) struct EventExtraction {
    _request: Task<()>,
}

pub(crate) type Command = fn(&mut PigeonWorkspace, &mut Window, &mut Context<PigeonWorkspace>);

/// Holds a button among the mail and lets it answer to Return and Space, which mean something else
/// in the rest of the window.
fn mail_button_place(
    id: &'static str,
    run: Command,
    cx: &mut Context<PigeonWorkspace>,
) -> Stateful<Div> {
    div()
        .id(SharedString::from(format!("{id}-place")))
        .debug_selector(move || id.to_string())
        .flex_shrink_0()
        .on_action(cx.listener(move |this, _: &OpenThread, window, cx| run(this, window, cx)))
        .on_action(
            cx.listener(move |this, _: &QuickLookAttachment, window, cx| run(this, window, cx)),
        )
}

pub(crate) fn mail_button(
    id: &'static str,
    button: Button,
    run: Command,
    cx: &mut Context<PigeonWorkspace>,
) -> Stateful<Div> {
    mail_button_place(id, run, cx).child(
        button
            .size(ButtonSize::Xs)
            .tab_stop(true)
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| run(this, window, cx))),
    )
}

fn sources<'a>(
    bullet: &'a CitedBullet,
    detail: &'a ThreadDetail,
) -> impl Iterator<Item = &'a MessageDetail> {
    bullet.message_ids.iter().filter_map(|id| {
        let id: MessageId = id.parse().ok()?;
        detail.messages.iter().find(|it| it.message.id == id)
    })
}

impl PigeonWorkspace {
    pub(crate) fn summarize_conversation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(detail) = self.mail.detail.as_ref() else {
            return;
        };
        if self.is_reading_for_summary() {
            return;
        }
        let request = self.backend.summarize_thread(detail.summary.id);
        let request = cx.spawn_in(window, async move |this, cx| {
            let answer = request.await;
            this.update(cx, |this, cx| {
                if let Some(summary) = &mut this.reader.summary {
                    summary.state = match answer {
                        Ok(brief) => SummaryState::Ready(brief),
                        Err(err) => SummaryState::Failed(ai::problem(&err, cx)),
                    };
                    cx.notify();
                }
            })
            .ok();
        });
        self.forget_summary();
        self.reader.summary = Some(ConversationSummary {
            state: SummaryState::Reading,
            language: ai::settings(cx).output_language,
            _request: request,
        });
        self.reader.text.scroll.set_offset(point(px(0.0), px(0.0)));
        self.reader.page_header.set_offset(point(px(0.0), px(0.0)));
        cx.notify();
    }

    /// Drops a summary that the settings no longer allow, or that is in another language than new
    /// ones are.
    pub(crate) fn drop_outdated_summary(&mut self, cx: &Context<Self>) {
        let language = ai::settings(cx).output_language;
        let is_current = |summary: &ConversationSummary| summary.language == language;
        if !ai::offers(AiCapability::ThreadSummary, cx)
            || !self.reader.summary.as_ref().is_some_and(is_current)
        {
            self.forget_summary();
        }
    }

    fn forget_summary(&mut self) {
        self.reader.summary = None;
        self.reader.text.clear_source(TextSource::Summary);
    }

    /// The next piece of the summary, which can be selected together with the ones before it.
    fn summary_text(&self, text: &str, lead: Lead, cx: &App) -> Div {
        let reader = &self.reader.text;
        let selected = reader.selected_in(TextSource::Summary);
        let (index, text) = selectable_text(
            &reader.texts,
            TextSource::Summary,
            selected.as_ref(),
            text.to_string().into(),
            lead,
            cx.noon().colors.selection,
        );
        div()
            .debug_selector(move || format!("summary-text-{index}"))
            .min_w_0()
            .cursor_text()
            .child(text)
    }

    fn is_reading_for_summary(&self) -> bool {
        let summary = self.reader.summary.as_ref();
        summary.is_some_and(|summary| matches!(summary.state, SummaryState::Reading))
    }

    fn cancel_extraction(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.reader.extraction = None;
        cx.notify();
    }

    fn dismiss_summary(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.forget_summary();
        self.ensure_valid_focus(window, cx);
        cx.notify();
    }

    /// Looks for an event in the message that the other message commands act on.
    pub(crate) fn extract_event(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let newest = self.mail.detail.as_ref().and_then(newest_message_id);
        if let Some(message_id) = self.reader.focused_message.or(newest) {
            self.extract_event_from(message_id, window, cx);
        }
    }

    pub(crate) fn extract_event_from(
        &mut self,
        message_id: MessageId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let request = self.backend.extract_event(message_id);
        let request = cx.spawn_in(window, async move |this, cx| {
            let answer = request.await;
            this.update(cx, |this, cx| this.open_extracted_event(answer, cx))
                .ok();
        });
        self.reader.extraction = Some(EventExtraction { _request: request });
        cx.notify();
    }

    fn open_extracted_event(
        &mut self,
        answer: Result<ExtractedCalendarDraft, AiError>,
        cx: &mut Context<Self>,
    ) {
        self.reader.extraction = None;
        cx.notify();
        let draft = match answer {
            Ok(draft) if draft.found => draft,
            Ok(_) => {
                self.push_toast(
                    "AI found no event in this message",
                    ToastTone::Default,
                    false,
                    cx,
                );
                return;
            }
            Err(err) => {
                let problem = ai::problem(&err, cx);
                self.push_toast(problem.message, ToastTone::Error, false, cx);
                return;
            }
        };
        let tz = self.backend.display_timezone();
        let (today, (start, _)) = (today_in(tz), next_slot(tz, cx));
        let start = instant_at(today, start, tz);
        let fallback = EventTime {
            start,
            end: start + Duration::minutes(default_event_minutes(cx)),
            is_all_day: false,
        };
        let accounts = self.accounts.iter();
        let own: Vec<String> = accounts.map(|it| it.primary_email.clone()).collect();
        let event = EventPrefill::from_message(draft, &own, fallback, tz);
        let target = EventEditorTarget::Prefilled(Box::new(event));
        open_event_editor(self.backend.clone(), target, cx);
    }

    /// What AI can do with the open conversation, next to its names.
    pub(crate) fn render_ai_reader_actions(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let summarize = ai::offers(AiCapability::ThreadSummary, cx).then(|| {
            let button = Button::outline("summarize-conversation", "Summarize")
                .leading_icon(IconName::FileText);
            let run = Self::summarize_conversation;
            mail_button("summarize-conversation", button, run, cx)
                .tooltip(|_, cx| tooltip_view("Summarize with AI", None, cx))
                .into_any_element()
        });
        let extract = ai::offers(AiCapability::EventExtraction, cx).then(|| {
            // The button stays one that works, or the keyboard would lose its place on it.
            let (label, icon, run): (_, _, Command) = match self.reader.extraction {
                Some(_) => ("Cancel Extraction", IconName::X, Self::cancel_extraction),
                None => (
                    "Extract Event",
                    IconName::CalendarClock,
                    Self::extract_event,
                ),
            };
            let button = Button::outline("extract-event", label).leading_icon(icon);
            mail_button("extract-event", button, run, cx)
                .tooltip(|_, cx| tooltip_view("Find an event in this message with AI", None, cx))
                .into_any_element()
        });
        [summarize, extract].into_iter().flatten().collect()
    }

    pub(crate) fn render_conversation_summary(
        &self,
        detail: &ThreadDetail,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let summary = self.reader.summary.as_ref()?;
        let colors = cx.noon().colors;
        let content = match &summary.state {
            SummaryState::Reading => self.render_summary_progress(detail, cx),
            SummaryState::Ready(brief) => self.render_brief(brief, detail, cx),
            SummaryState::Failed(problem) => self.render_summary_problem(problem, cx),
        };
        let dismiss = IconButton::new("dismiss-summary", IconName::X)
            .size(DISMISS_BUTTON_SIZE)
            .icon_size(14.0)
            .tooltip("Close summary")
            .tab_stop(true)
            .on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.dismiss_summary(window, cx)),
            );
        Some(
            div()
                .id("conversation-summary")
                .debug_selector(|| "conversation-summary".to_string())
                .role(Role::Region)
                .aria_label("Summary")
                .flex()
                .flex_col()
                .gap(px(10.0))
                .min_w_0()
                .px(px(16.0))
                .pt(px(10.0))
                .pb(px(14.0))
                .rounded(px(Radius::LG))
                .border_1()
                .border_color(colors.border)
                .bg(colors.card_bg)
                .text_size(px(TypeScale::SM))
                .line_height(relative(1.5))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .mr(px(-8.0))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child("Summary"))
                        .child(
                            mail_button_place("dismiss-summary", Self::dismiss_summary, cx)
                                .child(dismiss),
                        ),
                )
                .child(content)
                .rise_in(
                    "conversation-summary",
                    SETTLE_RISE_PX,
                    MotionDuration::SETTLE,
                )
                .into_any_element(),
        )
    }

    fn render_summary_progress(&self, detail: &ThreadDetail, cx: &App) -> AnyElement {
        let count = self.shown_messages(detail, cx).len();
        let label = match count {
            1 => "Reading the message…".to_string(),
            count => format!("Reading {count} messages…"),
        };
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(TypeScale::XS))
                    .text_color(cx.noon().colors.text_3)
                    .child(label),
            )
            .child(Skeleton::new().h(12.0))
            .child(Skeleton::new().h(12.0))
            .child(Skeleton::new().h(12.0).w(220.0))
            .into_any_element()
    }

    fn render_summary_problem(&self, problem: &AiProblem, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let retry = mail_button(
            "retry-summary",
            Button::outline("retry-summary", "Try Again"),
            Self::summarize_conversation,
            cx,
        );
        let settings = problem.is_setup.then(|| {
            mail_button(
                "summary-settings",
                Button::outline("summary-settings", "AI Settings…"),
                |this, _, cx| show_settings(this.backend.clone(), SettingsTab::Ai, cx),
                cx,
            )
        });
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .id("summary-problem")
                    .debug_selector(|| "summary-problem".to_string())
                    .role(Role::Alert)
                    .flex()
                    .gap(px(8.0))
                    .text_color(colors.danger.text)
                    .child(
                        div().flex_shrink_0().pt(px(3.0)).child(
                            Icon::new(IconName::AlertCircle)
                                .size(14.0)
                                .color(colors.danger.text),
                        ),
                    )
                    .child(div().flex_1().min_w_0().child(problem.message.clone())),
            )
            .child(div().flex().gap(px(6.0)).child(retry).children(settings))
            .into_any_element()
    }

    fn render_brief(
        &self,
        brief: &ThreadCatchUpBrief,
        detail: &ThreadDetail,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tz = self.backend.display_timezone();
        let overview = match brief.summary.trim() {
            "" if [&brief.decisions, &brief.open_questions, &brief.action_items]
                .iter()
                .all(|bullets| bullets.is_empty()) =>
            {
                "There is nothing to sum up here."
            }
            overview => overview,
        };
        let overview =
            (!overview.is_empty()).then(|| self.summary_text(overview, Lead::paragraph(), cx));
        let mut source_count = 0;
        let sections = [
            ("Decisions", &brief.decisions),
            ("Open questions", &brief.open_questions),
            ("Action items", &brief.action_items),
        ];
        let sections: Vec<AnyElement> = sections
            .into_iter()
            .filter(|(_, bullets)| !bullets.is_empty())
            .map(|(title, bullets)| {
                let title = self.summary_text(title, Lead::paragraph(), cx);
                let bullets: Vec<AnyElement> = bullets
                    .iter()
                    .map(|bullet| self.render_bullet(bullet, detail, &mut source_count, tz, cx))
                    .collect();
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(TypeScale::XS))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(cx.noon().colors.text_3)
                            .child(title),
                    )
                    .children(bullets)
                    .into_any_element()
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .min_w_0()
            .children(overview)
            .children(sections)
            .into_any_element()
    }

    fn render_bullet(
        &self,
        bullet: &CitedBullet,
        detail: &ThreadDetail,
        source_count: &mut usize,
        tz: Tz,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let lead = Lead {
            separator: "\n",
            marker: "• ".to_string(),
        };
        let text = self.summary_text(&bullet.text, lead, cx);
        let sources: Vec<AnyElement> = sources(bullet, detail)
            .map(|message| {
                let index = *source_count;
                *source_count += 1;
                self.render_source(index, message, tz, cx)
            })
            .collect();
        div()
            .flex()
            .items_start()
            .gap(px(8.0))
            .min_w_0()
            .child(
                div()
                    .flex_shrink_0()
                    .mt(px(8.0))
                    .size(px(4.0))
                    .rounded(px(Radius::FULL))
                    .bg(colors.text_3),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(px(6.0))
                    .gap_y(px(2.0))
                    .child(text)
                    .children(sources),
            )
            .into_any_element()
    }

    /// The writer of a message that a point comes from. It leads to the message.
    fn render_source(
        &self,
        index: usize,
        message: &MessageDetail,
        tz: Tz,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let focus_ring = cx.noon().shadows.focus_ring;
        let message_id = message.message.id;
        let sender = sender_name(message);
        let time = format_message_time(message.message.sent_at, Utc::now(), tz);
        let hint = SharedString::from(format!("Show the message from {sender}, {time}"));
        div()
            .on_action(cx.listener(move |this, _: &OpenThread, window, cx| {
                this.jump_to_message(message_id, window, cx)
            }))
            .on_action(
                cx.listener(move |this, _: &QuickLookAttachment, window, cx| {
                    this.jump_to_message(message_id, window, cx)
                }),
            )
            .child(
                div()
                    .id(("summary-source", index))
                    .debug_selector(move || format!("summary-source-{index}"))
                    .role(Role::Link)
                    .aria_label(hint.clone())
                    .tooltip(move |_, cx| tooltip_view(hint.clone(), None, cx))
                    .tab_index(0)
                    .focus_visible(move |style| style.shadow(focus_ring))
                    .h(px(SOURCE_HEIGHT))
                    .max_w(px(160.0))
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .rounded(px(Radius::XS))
                    .bg(colors.surface_2)
                    .text_size(px(TypeScale::XS2))
                    .text_color(colors.text_2)
                    .cursor_pointer()
                    .hover(|style| style.bg(colors.surface_3).text_color(colors.text_1))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.jump_to_message(message_id, window, cx)
                    }))
                    .child(div().min_w_0().truncate().child(sender)),
            )
            .into_any_element()
    }
}

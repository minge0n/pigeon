use std::rc::Rc;

use chrono::{Datelike, NaiveDate};
use gpui::{AnyElement, ClickEvent, Context, SharedString, div, prelude::*, px, relative};
use noon::{
    Badge, BadgeTone, Button, ButtonSize, FontWeight, Icon, IconName, NoonAppExt, Radius,
    ToastTone, TypeScale, tabular_nums,
};
use pigeon_core::model::{RecurrenceScope, RsvpStatus};

use crate::account_identity::person_label;
use crate::bridge::{BackendError, CalendarRsvpAction, CorrelatedInviteVm, InviteRsvpAction};
use crate::calendar_layout::{format_event_span, format_time_range};
use crate::external_urls::open_external_web_url;
use crate::rsvp::{RsvpControl, answer_sentence, rsvp_badge};
use crate::sync_problem::known_problem;
use crate::workspace::PigeonWorkspace;

/// An answer that could not be queued. It stays on the card until the next try.
#[derive(Debug, Clone)]
pub(crate) struct FailedReply {
    ical_uid: String,
    response: RsvpStatus,
    reason: SharedString,
}

pub fn rsvp_confirmation(response: RsvpStatus) -> &'static str {
    match response {
        RsvpStatus::Accepted => "Invitation accepted",
        RsvpStatus::Tentative => "Replied “Maybe”",
        RsvpStatus::Declined => "Invitation declined",
        RsvpStatus::NeedsAction => "Reply cleared",
    }
}

fn reply_problem(reason: &str) -> String {
    match known_problem(reason) {
        Some(problem) => format!("Your reply wasn't sent. {problem}."),
        None => "Your reply wasn't sent.".to_string(),
    }
}

fn detail_row(icon: IconName, text: impl Into<SharedString>, color: gpui::Hsla) -> gpui::Div {
    div()
        .flex()
        .items_start()
        .gap(px(8.0))
        .min_w_0()
        .text_color(color)
        .child(
            div()
                .flex_shrink_0()
                .h(px(18.0))
                .flex()
                .items_center()
                .child(Icon::new(icon).size(14.0).color(color)),
        )
        .child(div().flex_1().min_w_0().child(text.into()))
}

impl PigeonWorkspace {
    /// Answers on the calendar when the event is there, and by mail when it is not.
    fn answer_invite(
        &self,
        invite: &CorrelatedInviteVm,
        response: RsvpStatus,
    ) -> Result<RsvpStatus, BackendError> {
        if let (Some(event_id), Some(calendar_id)) = (invite.event_id, invite.calendar_id) {
            return self.backend.respond_calendar_rsvp(CalendarRsvpAction {
                account_id: invite.account_id,
                calendar_id,
                event_id,
                ical_uid: invite.ical_uid.clone(),
                sequence: invite
                    .calendar_sequence
                    .map_or(invite.invite_sequence, |sequence| {
                        sequence.max(invite.invite_sequence)
                    }),
                scope: RecurrenceScope::EntireSeries,
                response,
                source_message_id: invite.source_message_id,
            });
        }
        let message_id = invite.source_message_id.ok_or_else(|| {
            BackendError::NotFound("This invitation is no longer available".to_string())
        })?;
        self.backend.respond_to_invite(InviteRsvpAction {
            account_id: invite.account_id,
            message_id,
            ical_uid: invite.ical_uid.clone(),
            response,
        })
    }

    fn respond_to_invite(
        &mut self,
        invite: &CorrelatedInviteVm,
        response: RsvpStatus,
        cx: &mut Context<Self>,
    ) {
        match self.answer_invite(invite, response) {
            Ok(status) => {
                self.reader.failed_reply = None;
                self.push_toast(rsvp_confirmation(status), ToastTone::Success, false, cx);
            }
            Err(err) => {
                self.reader.failed_reply = Some(FailedReply {
                    ical_uid: invite.ical_uid.clone(),
                    response,
                    reason: err.message().to_string().into(),
                });
            }
        }
        self.reload_snapshot(cx);
        cx.notify();
    }

    fn render_failed_reply(
        &self,
        invite: &CorrelatedInviteVm,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let failed = self
            .reader
            .failed_reply
            .as_ref()
            .filter(|failed| failed.ical_uid == invite.ical_uid)?;
        let colors = cx.noon().colors;
        let (retried, response) = (invite.clone(), failed.response);
        Some(
            div()
                .debug_selector(|| "invite-reply-failed".to_string())
                .flex()
                .items_center()
                .gap(px(8.0))
                .text_size(px(TypeScale::SM))
                .text_color(colors.danger.text)
                .child(
                    Icon::new(IconName::AlertCircle)
                        .size(14.0)
                        .color(colors.danger.text),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(reply_problem(&failed.reason)),
                )
                .child(
                    div()
                        .debug_selector(|| "invite-reply-retry".to_string())
                        .child(
                            Button::outline("invite-reply-retry", "Try Again")
                                .size(ButtonSize::Xs)
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.respond_to_invite(&retried, response, cx)
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    /// The day of an invitation, as the leaf of a tear-off calendar.
    fn render_date_leaf(&self, date: NaiveDate, cx: &Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        div()
            .flex_shrink_0()
            .w(px(52.0))
            .flex()
            .flex_col()
            .items_center()
            .overflow_hidden()
            .rounded(px(Radius::MD))
            .border_1()
            .border_color(colors.border_strong)
            .child(
                div()
                    .w_full()
                    .flex()
                    .justify_center()
                    .py(px(2.0))
                    .rounded_t(px(Radius::MD - 1.0))
                    .bg(colors.surface_2)
                    .text_size(px(TypeScale::XS2))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(colors.text_2)
                    .child(date.format("%b").to_string()),
            )
            .child(
                div()
                    .text_size(px(TypeScale::XL2))
                    .line_height(px(26.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .font_features(tabular_nums())
                    .child(date.day().to_string()),
            )
            .child(
                div()
                    .pb(px(4.0))
                    .text_size(px(TypeScale::XS2))
                    .line_height(px(13.0))
                    .text_color(colors.text_2)
                    .child(date.format("%a").to_string()),
            )
    }

    pub(crate) fn render_invite_card(
        &self,
        invite: &CorrelatedInviteVm,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let tz = self.backend.display_timezone();
        let status = invite.self_rsvp.unwrap_or(RsvpStatus::NeedsAction);
        let is_cancelled = invite.is_cancelled;

        let (workspace, answered) = (cx.entity(), invite.clone());
        let control = RsvpControl {
            ids: ["invite-accept", "invite-tentative", "invite-decline"],
            status,
            is_disabled: is_cancelled,
            on_answer: Rc::new(move |response, _, cx| {
                workspace.update(cx, |this, cx| {
                    this.respond_to_invite(&answered, response, cx)
                })
            }),
        };

        let is_waiting = invite.is_reply_waiting && !is_cancelled;
        let choices = control.render(&colors).when(is_waiting, |el| {
            el.child(
                div()
                    .debug_selector(|| "invite-reply-waiting".to_string())
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .child("Sending your reply…"),
            )
        });
        let failed_reply = self.render_failed_reply(invite, cx);

        let mut when = format_event_span(invite.start_utc, invite.end_utc, false, tz);
        if let Some(recurrence) = &invite.rrule_summary {
            when.push_str(&format!(" · {recurrence}"));
        }
        let organizer = invite
            .organizer
            .as_ref()
            .map(|organizer| format!("Invitation from {}", person_label(organizer)))
            .unwrap_or_else(|| "Invitation".to_string());
        let guests = invite.attendees.len();
        let meta = if guests > 1 {
            format!("{organizer} · {guests} guests")
        } else {
            organizer
        };

        let mut details = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .min_w_0()
            .text_size(px(TypeScale::SM))
            .line_height(px(18.0))
            .child(detail_row(IconName::Clock, when, colors.text_2).font_features(tabular_nums()));
        if invite.updated_on_calendar && !is_cancelled {
            let was_moved = invite.invite_snapshot_start != invite.start_utc
                || invite.invite_snapshot_end != invite.end_utc;
            let notice = if was_moved {
                format!(
                    "Moved from {}",
                    format_event_span(
                        invite.invite_snapshot_start,
                        invite.invite_snapshot_end,
                        false,
                        tz,
                    )
                )
            } else {
                "Updated on your calendar since this email".to_string()
            };
            details = details.child(
                detail_row(IconName::Info, notice, colors.info.text).font_features(tabular_nums()),
            );
        }
        if let Some(location) = &invite.location {
            details = details.child(detail_row(
                IconName::Building,
                location.clone(),
                colors.text_2,
            ));
        }
        if let Some(url) = invite.conference_url.clone() {
            let target = url.clone();
            details = details.child(
                div()
                    .id("invite-conference")
                    .cursor_pointer()
                    .on_click(move |_, _, cx| open_external_web_url(&target, cx))
                    .child(detail_row(IconName::Link, url, colors.info.text)),
            );
        }
        for conflict in invite.conflicts.iter().filter(|_| !is_cancelled) {
            details = details.child(
                detail_row(
                    IconName::Alert,
                    format!(
                        "Conflicts with {} · {}",
                        conflict.summary,
                        format_time_range(conflict.start_utc, conflict.end_utc, tz)
                    ),
                    colors.warn.text,
                )
                .font_features(tabular_nums()),
            );
        }

        div()
            .id("invite-card")
            .debug_selector(|| "invite-card".to_string())
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .p(px(16.0))
            .rounded(px(Radius::LG))
            .border_1()
            .border_color(colors.border)
            .bg(colors.card_bg)
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(14.0))
                    .min_w_0()
                    .child(
                        self.render_date_leaf(invite.start_utc.with_timezone(&tz).date_naive(), cx),
                    )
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
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(8.0))
                                    .text_size(px(TypeScale::MD))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .line_height(relative(1.35))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .when(is_cancelled, |el| {
                                                el.line_through().text_color(colors.text_3)
                                            })
                                            .child(invite.summary.clone()),
                                    )
                                    .when(is_cancelled, |el| {
                                        el.child(
                                            div()
                                                .debug_selector(|| "invite-cancelled".to_string())
                                                .child(
                                                    Badge::new("Cancelled").tone(BadgeTone::Danger),
                                                ),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(TypeScale::XS))
                                    .text_color(colors.text_2)
                                    .child(meta),
                            )
                            .child(details.pt(px(4.0))),
                    ),
            )
            .child(
                div()
                    .debug_selector(|| "invite-rsvp".to_string())
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .pt(px(12.0))
                    .border_t_1()
                    .border_color(colors.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .text_size(px(TypeScale::SM))
                            .font_weight(FontWeight::MEDIUM)
                            .child(rsvp_badge())
                            .child(if is_cancelled {
                                "This event was cancelled"
                            } else {
                                answer_sentence(status)
                            }),
                    )
                    .child(choices),
            )
            .children(failed_reply)
            .into_any_element()
    }
}

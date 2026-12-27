use std::collections::HashSet;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gpui::{AnyElement, ClickEvent, Context, SharedString, Task, div, prelude::*, px};
use noon::{
    Button, ButtonSize, FontWeight, Icon, IconName, MotionDuration, MotionExt, NoonAppExt, Radius,
    SETTLE_RISE_PX, ToastTone, TypeScale, tabular_nums,
};
use pigeon_core::model::AccountId;

use crate::bridge::MailUiBackend;
use crate::sync_problem::plain_problem;
use crate::workspace::PigeonWorkspace;

const CHECK_INTERVAL: Duration = Duration::from_secs(2);
pub(crate) const OUTBOX_STRIP_HEIGHT: f32 = 52.0;

/// An account whose changes wait for its server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PausedOutbox {
    pub account_id: AccountId,
    pub email: String,
    pub reason: String,
    pub retry_at: Option<DateTime<Utc>>,
}

/// Shows and hides a pause only once two checks in a row agree. Each new attempt ends the pause
/// for a moment, and a single failed attempt is over before anyone could read about it.
#[derive(Debug, Default)]
pub(crate) struct OutboxWatch {
    shown: Vec<PausedOutbox>,
    paused_before: HashSet<AccountId>,
}

impl OutboxWatch {
    pub(crate) fn shown(&self) -> &[PausedOutbox] {
        &self.shown
    }

    /// Returns whether there is something new to show.
    fn observe(&mut self, paused: Vec<PausedOutbox>) -> bool {
        let paused_now: HashSet<AccountId> = paused.iter().map(|it| it.account_id).collect();
        let is_lasting = |id: &AccountId| self.paused_before.contains(id);
        let is_shown = |id: &AccountId| self.shown.iter().any(|it| it.account_id == *id);
        let mut shown: Vec<PausedOutbox> = paused
            .iter()
            .filter(|it| is_lasting(&it.account_id) || is_shown(&it.account_id))
            .cloned()
            .collect();
        let retried = self
            .shown
            .iter()
            .filter(|it| is_lasting(&it.account_id) && !paused_now.contains(&it.account_id));
        shown.extend(retried.cloned());
        shown.sort_by(|a, b| a.email.cmp(&b.email));

        self.paused_before = paused_now;
        let has_changed = shown != self.shown;
        self.shown = shown;
        has_changed
    }
}

fn read_pauses(backend: &dyn MailUiBackend) -> Vec<PausedOutbox> {
    backend
        .accounts()
        .into_iter()
        .filter_map(|account| {
            let pause = backend.outbox_pause(account.id)?;
            Some(PausedOutbox {
                account_id: account.id,
                email: account.primary_email,
                reason: pause.reason,
                retry_at: pause.retry_at,
            })
        })
        .collect()
}

impl PigeonWorkspace {
    /// The accounts that the window calls paused.
    pub fn paused_outboxes(&self) -> &[PausedOutbox] {
        self.outbox.shown()
    }

    pub(crate) fn watch_outbox(&self, cx: &mut Context<Self>) -> Task<()> {
        let backend = self.backend.clone();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CHECK_INTERVAL).await;
                let backend = backend.clone();
                let paused = cx
                    .background_executor()
                    .spawn(async move { read_pauses(backend.as_ref()) })
                    .await;
                let observed = this.update(cx, |this, cx| {
                    if this.outbox.observe(paused) {
                        cx.notify();
                    }
                });
                if observed.is_err() {
                    break;
                }
            }
        })
    }

    pub(crate) fn render_outbox_strip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let paused = self.outbox.shown();
        let first = paused.first()?;
        let colors = cx.noon().colors;
        let tz = self.calendar.tz;
        let who = match paused.len() {
            1 => first.email.clone(),
            2 => format!("{} and 1 other account", first.email),
            count => format!("{} and {} other accounts", first.email, count - 1),
        };
        let next_try = first.retry_at.map(|at| {
            let clock = at.with_timezone(&tz).format("%H:%M");
            format!("Trying again at {clock}")
        });
        let details = [Some(who), Some(plain_problem(&first.reason)), next_try]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        let retried: Vec<AccountId> = paused.iter().map(|it| it.account_id).collect();
        let strip = div()
            .h(px(OUTBOX_STRIP_HEIGHT - 12.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .pl(px(12.0))
            .pr(px(6.0))
            .rounded(px(Radius::MD))
            .bg(colors.warn.soft)
            .text_size(px(TypeScale::SM))
            .child(
                Icon::new(IconName::Hourglass)
                    .size(14.0)
                    .color(colors.warn.text),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .font_weight(FontWeight::MEDIUM)
                    .child("Outbox paused"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(colors.text_2)
                    .font_features(tabular_nums())
                    .child(SharedString::from(details)),
            )
            .child(
                Button::ghost("outbox-retry", "Try Now")
                    .size(ButtonSize::Xs)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.retry_outbox(&retried, cx)
                    })),
            );
        Some(
            div()
                .debug_selector(|| "outbox-paused".to_string())
                .flex_shrink_0()
                .px(px(12.0))
                .pb(px(12.0))
                .child(strip)
                .rise_in("outbox-paused", SETTLE_RISE_PX, MotionDuration::SETTLE)
                .into_any_element(),
        )
    }

    fn retry_outbox(&mut self, account_ids: &[AccountId], cx: &mut Context<Self>) {
        for account_id in account_ids {
            if let Err(err) = self.backend.trigger_sync(Some(*account_id)) {
                self.push_toast(err.to_string(), ToastTone::Error, false, cx);
            }
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paused(email: &str, account_id: AccountId) -> PausedOutbox {
        PausedOutbox {
            account_id,
            email: email.to_string(),
            reason: "offline".to_string(),
            retry_at: None,
        }
    }

    #[test]
    fn a_pause_shows_and_ends_only_when_two_checks_agree() {
        let id = AccountId::new_v7();
        let pause = || vec![paused("min@acme.dev", id)];
        let mut watch = OutboxWatch::default();

        assert!(!watch.observe(pause()), "one failed attempt is not a pause");
        assert!(!watch.observe(Vec::new()));
        assert!(!watch.observe(pause()));
        assert!(watch.observe(pause()));
        assert_eq!(watch.shown().len(), 1);

        assert!(!watch.observe(Vec::new()), "a new attempt keeps the notice");
        assert!(!watch.observe(pause()));
        assert_eq!(watch.shown().len(), 1);

        watch.observe(Vec::new());
        assert!(watch.observe(Vec::new()));
        assert!(watch.shown().is_empty());
    }
}

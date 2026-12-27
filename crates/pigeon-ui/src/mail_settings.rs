use chrono::Utc;
use gpui::{
    AnyElement, App, Context, Entity, SharedString, Subscription, Window, div, prelude::*, px,
};
use noon::{NoonAppExt, SettingRow, TypeScale, tabular_nums};
use pigeon_core::model::{AccountId, AccountSettings};

use crate::account_identity::mailbox_text;
use crate::bridge::MailUiBackend;
use crate::preferences::{
    AfterFiling, MarkAsRead, Preferences, RECENT_BODY_COUNTS, UNDO_SEND_DELAYS_SECS,
};
use crate::select::{Select, SelectEvent, SelectOption};
use crate::settings::{SettingsWindow, choice_control, setting_switch};
use crate::snooze::{SnoozePreset, compute_snooze_wake_time};

const SENDER_FIELD_WIDTH: f32 = 300.0;

/// The drop-down for the account that new mail comes from.
pub(crate) struct SenderField {
    picker: Entity<Select>,
    choices: Vec<AccountId>,
    _picked: Subscription,
}

impl SenderField {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        let picker = cx.new(|cx| {
            Select::new("default-sender", "Default From account", Vec::new(), 0, cx)
                .width(SENDER_FIELD_WIDTH)
        });
        let picked = cx.subscribe_in(&picker, window, |settings, _, event, _, cx| {
            let SelectEvent::Picked(index) = *event;
            let chosen = settings.sender.choices.get(index).copied();
            Preferences::update(cx, |preferences| preferences.default_sender = chosen);
        });
        Self {
            picker,
            choices: Vec::new(),
            _picked: picked,
        }
    }

    pub(crate) fn picker(&self) -> &Entity<Select> {
        &self.picker
    }
}

/// Gives every account the number of messages to download ahead that the user chose.
pub(crate) fn apply_recent_body_count(backend: &dyn MailUiBackend, cx: &App) {
    let recent_full_body_count = Preferences::global(cx).recent_full_body_count;
    for account in backend.accounts() {
        if account.settings.recent_full_body_count == recent_full_body_count {
            continue;
        }
        let settings = AccountSettings {
            recent_full_body_count,
            ..account.settings
        };
        if let Err(err) = backend.save_account_settings(account.id, settings) {
            tracing::warn!(
                account_id = %account.id,
                error = %err,
                "could not change how many messages are downloaded ahead"
            );
        }
    }
}

impl SettingsWindow {
    pub(crate) fn refresh_sender_field(&mut self, cx: &mut Context<Self>) {
        let accounts = self.backend.mail_accounts();
        let chosen = Preferences::global(cx).default_sender;
        let selected = accounts
            .iter()
            .position(|account| Some(account.id) == chosen)
            .unwrap_or(0);
        let options = accounts
            .iter()
            .map(|account| SelectOption::new(mailbox_text(&account.outbound_email_address())))
            .collect();
        self.sender.choices = accounts.iter().map(|account| account.id).collect();
        self.sender
            .picker
            .update(cx, |picker, cx| picker.set_options(options, selected, cx));
    }

    pub fn default_sender_picker(&self) -> &Entity<Select> {
        self.sender.picker()
    }

    fn render_reading(&self, preferences: &Preferences, cx: &mut Context<Self>) -> gpui::Div {
        let backend = self.backend.clone();
        let bodies = noon::SegmentedControl::new("setting-recent-bodies")
            .size(noon::SegmentedSize::Sm)
            .tab_stop(true)
            .segments(RECENT_BODY_COUNTS.map(|count| {
                let backend = backend.clone();
                let label = count.to_string();
                noon::Segment::new(SharedString::from(format!("recent-bodies-{count}")), label)
                    .active(preferences.recent_full_body_count == count)
                    .on_click(move |_, _, cx| {
                        Preferences::update(cx, |preferences| {
                            preferences.recent_full_body_count = count
                        });
                        apply_recent_body_count(backend.as_ref(), cx);
                    })
            }));
        self.render_card(
            vec![
                SettingRow::new("Messages downloaded ahead")
                    .description(
                        "The newest messages of each account are ready to read offline. Older ones \
                         list fast and download when you open them. Attachments download only when \
                         you ask for them.",
                    )
                    .control(bodies)
                    .into_any_element(),
                SettingRow::new("Mark conversations as read")
                    .control(choice_control(
                        "mark-read",
                        [
                            (MarkAsRead::WhenOpened, "When opened"),
                            (MarkAsRead::AfterTwoSeconds, "After 2 seconds"),
                            (MarkAsRead::Manually, "Manually only"),
                        ],
                        preferences.mark_as_read,
                        |preferences, choice| preferences.mark_as_read = choice,
                    ))
                    .hairline_top(true)
                    .into_any_element(),
                SettingRow::new("After archiving or deleting")
                    .control(choice_control(
                        "after-filing",
                        [
                            (AfterFiling::NextConversation, "Open next"),
                            (AfterFiling::PreviousConversation, "Open previous"),
                            (AfterFiling::ReturnToList, "Return to list"),
                        ],
                        preferences.after_filing,
                        |preferences, choice| preferences.after_filing = choice,
                    ))
                    .hairline_top(true)
                    .into_any_element(),
            ],
            cx,
        )
    }

    fn render_sending(&self, preferences: &Preferences, cx: &mut Context<Self>) -> gpui::Div {
        let undo_send = choice_control(
            "undo-send",
            UNDO_SEND_DELAYS_SECS.map(|seconds| {
                let label = match seconds {
                    0 => "Off".to_string(),
                    seconds => format!("{seconds}s"),
                };
                (seconds, label)
            }),
            preferences.undo_send_delay_secs,
            |preferences, seconds| preferences.undo_send_delay_secs = seconds,
        );
        let mut rows = vec![
            SettingRow::new("Undo Send")
                .description("How long you can take back a sent message.")
                .control(undo_send)
                .into_any_element(),
        ];
        if self.sender.choices.len() > 1 {
            rows.push(
                SettingRow::new("Default From account")
                    .description("New messages come from this account.")
                    .control(self.sender.picker.clone())
                    .hairline_top(true)
                    .into_any_element(),
            );
            rows.push(
                SettingRow::new("Reply from the address that received the message")
                    .description("When this is off, replies come from the default account.")
                    .control(setting_switch(
                        "setting-reply-from-receiver",
                        preferences.reply_from_receiving_account,
                        |preferences, is_on| preferences.reply_from_receiving_account = is_on,
                    ))
                    .hairline_top(true)
                    .into_any_element(),
            );
        }
        self.render_card(rows, cx)
    }

    /// When mail comes back, if it is snoozed now.
    fn render_snooze_presets(&self, cx: &mut Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        let (tz, now) = (self.backend.display_timezone(), Utc::now());
        let rows = SnoozePreset::ALL
            .into_iter()
            .enumerate()
            .map(|(index, preset)| {
                let wake = compute_snooze_wake_time(preset, now, tz).with_timezone(&tz);
                div()
                    .min_h(px(40.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .when(index > 0, |el| el.border_t_1().border_color(colors.border))
                    .text_size(px(TypeScale::SM))
                    .child(preset.label())
                    .child(
                        div()
                            .text_size(px(TypeScale::XS))
                            .text_color(colors.text_2)
                            .font_features(tabular_nums())
                            .child(wake.format("%a, %b %-d · %H:%M").to_string()),
                    )
                    .into_any_element()
            })
            .collect();
        self.render_card(rows, cx)
    }

    pub(crate) fn render_mail(&self, cx: &mut Context<Self>) -> AnyElement {
        let preferences = Preferences::get(cx);
        let reading = self.render_reading(&preferences, cx);
        let sending = self.render_sending(&preferences, cx);
        let snooze = self.render_snooze_presets(cx);
        div()
            .flex()
            .flex_col()
            .gap(px(24.0))
            .child(self.render_section("Reading", reading, cx))
            .child(self.render_section("Composing", sending, cx))
            .child(self.render_section("Snoozed mail returns", snooze, cx))
            .into_any_element()
    }
}

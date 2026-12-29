use gpui::{
    AnyElement, App, Context, Entity, SharedString, Subscription, Window, div, prelude::*, px,
};
use noon::{SettingRow, Switch};
use pigeon_core::model::{AccountId, AccountSettings};

use crate::account_identity::mailbox_text;
use crate::bridge::MailUiBackend;
use crate::platform_text::host;
use crate::preferences::{
    AfterFiling, MarkAsRead, MessageView, Preferences, RECENT_BODY_COUNTS, UNDO_SEND_DELAYS_SECS,
};
use crate::select::{Select, SelectEvent, SelectOption};
use crate::settings::{SettingsWindow, choice_control, setting_switch};
use crate::webview::supports_embedded_webview;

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
            Select::new(
                "default-sender",
                "Send new messages from",
                Vec::new(),
                0,
                cx,
            )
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

fn render_simplified_view_row(preferences: &Preferences) -> AnyElement {
    let row = SettingRow::new("Simplified view");
    if !supports_embedded_webview() {
        let always_on = Switch::new("setting-simplified-text")
            .checked(true)
            .disabled(true);
        let always_on = div()
            .debug_selector(|| "setting-simplified-text".to_string())
            .child(always_on);
        return row
            .description(concat!("Messages always open in this view on ", host!(os)))
            .control(always_on)
            .into_any_element();
    }
    row.control(setting_switch(
        "setting-simplified-text",
        preferences.message_view == MessageView::Clean,
        |preferences, is_on| {
            preferences.message_view = if is_on {
                MessageView::Clean
            } else {
                MessageView::OriginalHtml
            }
        },
    ))
    .into_any_element()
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
                render_simplified_view_row(preferences),
                SettingRow::new("Mark as read")
                    .control(choice_control(
                        "mark-read",
                        [
                            (MarkAsRead::WhenOpened, "When opened"),
                            (MarkAsRead::AfterTwoSeconds, "After 2 seconds"),
                            (MarkAsRead::Manually, "Manually"),
                        ],
                        preferences.mark_as_read,
                        |preferences, choice| preferences.mark_as_read = choice,
                    ))
                    .hairline_top(true)
                    .into_any_element(),
                SettingRow::new("After filing a conversation")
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
                SettingRow::new("Messages kept offline per account")
                    .control(bodies)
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
            SettingRow::new("Undo send")
                .control(undo_send)
                .into_any_element(),
        ];
        if self.sender.choices.len() > 1 {
            rows.push(
                SettingRow::new("Send new messages from")
                    .control(self.sender.picker.clone())
                    .hairline_top(true)
                    .into_any_element(),
            );
            rows.push(
                SettingRow::new("Reply from the address the message was sent to")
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

    pub(crate) fn render_mail(&self, cx: &mut Context<Self>) -> AnyElement {
        let preferences = Preferences::get(cx);
        let reading = self.render_reading(&preferences, cx);
        let sending = self.render_sending(&preferences, cx);
        div()
            .flex()
            .flex_col()
            .gap(px(24.0))
            .child(self.render_section("Reading", reading, cx))
            .child(self.render_section("Composing", sending, cx))
            .into_any_element()
    }
}

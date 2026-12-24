use std::collections::HashMap;
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, Context, FocusHandle, Focusable, Render, SharedString,
    Subscription, Task, Window, div, prelude::*, px,
};
use noon::{
    FontTokens, FontWeight, Kbd, MotionDuration, MotionExt, NoonAppExt, Radius, SETTLE_RISE_PX,
    Segment, SegmentedControl, SegmentedSize, SettingRow, Switch, ThemePreference, TypeScale,
};
use pim_core::model::{Account, AccountId, Collection, InboxFilterMode, SyncState};

use crate::account_settings::{
    AccountForm, AccountQuestion, AccountSignIn, SYNC_AGE_REFRESH_INTERVAL, SignatureEditor,
};
use crate::actions::{
    AddAccount, CTX_SETTINGS, CloseWindow, Dismiss, NextControl, NextSettingsTab, OpenSettings,
    PrevControl, PrevSettingsTab, SyncNow, ToggleTheme,
};
use crate::bridge::{AccountSyncDetails, MailUiBackend};
use crate::chrome::{toolbar, toolbar_group};
use crate::env_file::PigeonEnv;
use crate::lifecycle::follow_activation;
use crate::preferences::{
    DEFAULT_REMINDER_CHOICES_MINS, PreferenceStore, Preferences, UNDO_SEND_DELAYS_SECS,
};
use crate::theme::toggle_appearance;
use crate::thread_list::{ThreadListDensity, inbox_filter_label};
use crate::updater_ui::render_software_update_section;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    General,
    Accounts,
    Shortcuts,
}

impl SettingsTab {
    const ALL: [Self; 3] = [Self::General, Self::Accounts, Self::Shortcuts];

    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Accounts => "Accounts",
            Self::Shortcuts => "Shortcuts",
        }
    }
}

type ShortcutGroup = (
    &'static str,
    &'static [(&'static str, &'static [&'static str])],
);

const SHORTCUT_COLUMNS: [&[ShortcutGroup]; 2] = [
    &[
        (
            "Navigation",
            &[
                ("Mail", &["⌘1"]),
                ("Calendar", &["⌘2"]),
                ("Command Palette", &["⌘K"]),
                ("Find in Mail", &["⌘F", "/"]),
                ("Show or hide sidebar", &["⌘\\"]),
                ("Show or hide My Day", &["⇧⌘D"]),
                ("Compact or ultra-dense list", &["⇧⌘L"]),
                ("Light or dark appearance", &["⇧⌘T"]),
                ("Sync all accounts", &["⌘R"]),
                ("Settings", &["⌘,"]),
            ],
        ),
        (
            "Calendar",
            &[
                ("New event", &["⇧⌘N"]),
                ("Today", &["T"]),
                ("Previous or next", &["[", "]"]),
                ("Day to month view", &["1", "2", "3", "4"]),
                ("Drag in 5-minute steps", &["⌥ drag"]),
                ("Cancel a drag", &["esc"]),
            ],
        ),
        (
            "Writing",
            &[
                ("Bold", &["⌘B"]),
                ("Italic", &["⌘I"]),
                ("Link", &["⇧⌘K"]),
                ("Write or Preview", &["⇧⌘P"]),
                ("Undo or redo typing", &["⌘Z", "⇧⌘Z"]),
            ],
        ),
    ],
    &[
        (
            "Mail Triage",
            &[
                ("Next or previous thread", &["J", "K"]),
                ("Select several threads", &["⇧J", "⇧K"]),
                ("Mark done or reopen", &["E"]),
                ("Snooze", &["H"]),
                ("Active, Done, Inline, All", &["D"]),
                ("Pin", &["P"]),
                ("Star", &["S"]),
                ("Mute", &["M"]),
                ("Read or unread", &["U"]),
                ("Move to Folder", &["V"]),
                ("Spam or Not Spam", &["!"]),
                ("Move to Trash", &["#", "⌘⌫"]),
                ("Delete forever", &["⌥⌘⌫"]),
                ("Quick Look attachment", &["space"]),
                ("Show or hide quoted text", &["X"]),
                ("Copy selected text", &["⌘C"]),
                ("Original HTML", &["⇧⌘O"]),
                ("Undo mail or calendar action", &["⌘Z"]),
            ],
        ),
        (
            "Compose",
            &[
                ("New message", &["⌘N", "C"]),
                ("Reply", &["R"]),
                ("Reply all", &["A"]),
                ("Forward", &["F"]),
                ("Send", &["⌘↵"]),
                ("Attach files", &["⇧⌘U"]),
                ("Save draft and close", &["esc"]),
            ],
        ),
    ],
];

pub(crate) const SETTINGS_GUTTER: f32 = 36.0;

pub struct SettingsWindow {
    pub(crate) backend: Arc<dyn MailUiBackend>,
    tab: SettingsTab,
    pub(crate) root_focus: FocusHandle,
    pub(crate) form: Option<AccountForm>,
    pub(crate) accounts: Vec<Account>,
    pub(crate) sync_states: HashMap<AccountId, SyncState>,
    pub(crate) sync_details: HashMap<AccountId, AccountSyncDetails>,
    pub(crate) collections: Vec<Collection>,
    pub(crate) sign_ins: HashMap<AccountId, AccountSignIn>,
    pub(crate) signatures: HashMap<AccountId, SignatureEditor>,
    pub(crate) confirming: Option<(AccountId, AccountQuestion)>,
    pub(crate) error: Option<SharedString>,
    _preferences: Subscription,
    _tasks: [Task<()>; 2],
}

impl SettingsWindow {
    pub fn new(
        backend: Arc<dyn MailUiBackend>,
        tab: SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let dirty = backend.subscribe_dirty();
        follow_activation(window, cx);
        let watch_changes = cx.spawn_in(window, async move |this, cx| {
            while dirty.recv().await.is_ok() {
                while dirty.try_recv().is_ok() {}
                let reloaded = this.update_in(cx, |this, window, cx| this.reload(window, cx));
                if reloaded.is_err() {
                    break;
                }
            }
        });
        let watch_clock = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(SYNC_AGE_REFRESH_INTERVAL)
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        let mut settings = Self {
            backend,
            tab,
            root_focus: cx.focus_handle(),
            form: None,
            accounts: Vec::new(),
            sync_states: HashMap::new(),
            sync_details: HashMap::new(),
            collections: Vec::new(),
            sign_ins: HashMap::new(),
            signatures: HashMap::new(),
            confirming: None,
            error: None,
            _preferences: cx.observe_global::<PreferenceStore>(|_, cx| cx.notify()),
            _tasks: [watch_changes, watch_clock],
        };
        settings.reload(window, cx);
        settings.focus_tab(window, cx);
        settings
    }

    pub fn tab(&self) -> SettingsTab {
        self.tab
    }

    pub fn accounts(&self) -> &[Account] {
        &self.accounts
    }

    pub fn select_tab(&mut self, tab: SettingsTab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
        self.form = None;
        self.confirming = None;
        self.focus_tab(window, cx);
        cx.notify();
    }

    fn focus_tab(&self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.form {
            Some(form) => form.setup.focus_handle(cx).focus(window, cx),
            None => self.root_focus.focus(window, cx),
        }
    }

    fn step_tab(&mut self, step: usize, window: &mut Window, cx: &mut Context<Self>) {
        let tabs = SettingsTab::ALL;
        let current = tabs.iter().position(|tab| *tab == self.tab).unwrap_or(0);
        self.select_tab(tabs[(current + step) % tabs.len()], window, cx);
    }

    pub(crate) fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.accounts = self.backend.accounts();
        self.sync_states = self.backend.sync_states();
        self.collections = self.backend.collections(None);
        self.refresh_account_cards(window, cx);
        cx.notify();
    }

    fn render_section(
        &self,
        title: &'static str,
        content: impl IntoElement,
        cx: &App,
    ) -> gpui::Div {
        let colors = cx.noon().colors;
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(TypeScale::XS))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(colors.text_3)
                    .child(title),
            )
            .child(content.into_any_element())
    }

    fn render_card(&self, rows: Vec<AnyElement>, cx: &App) -> gpui::Div {
        div()
            .px(px(16.0))
            .rounded(px(Radius::LG))
            .border_1()
            .border_color(cx.noon().colors.border)
            .children(rows)
    }

    fn render_general(&self, cx: &mut Context<Self>) -> AnyElement {
        let preferences = Preferences::get(cx);
        let appearance = SegmentedControl::new("setting-appearance")
            .size(SegmentedSize::Sm)
            .tab_stop(true)
            .segments(
                [
                    ("System", ThemePreference::System),
                    ("Light", ThemePreference::Light),
                    ("Dark", ThemePreference::Dark),
                ]
                .map(|(label, choice)| {
                    Segment::new(SharedString::from(format!("appearance-{label}")), label)
                        .active(preferences.appearance == choice)
                        .on_click(move |_, _, cx| {
                            Preferences::update(cx, |preferences| preferences.appearance = choice)
                        })
                }),
            );
        let density = SegmentedControl::new("setting-density")
            .size(SegmentedSize::Sm)
            .tab_stop(true)
            .segments(
                [
                    ("Compact", ThreadListDensity::Compact),
                    ("Ultra-Dense", ThreadListDensity::UltraDense),
                ]
                .map(|(label, choice)| {
                    Segment::new(SharedString::from(format!("density-{label}")), label)
                        .active(preferences.density == choice)
                        .on_click(move |_, _, cx| {
                            Preferences::update(cx, |preferences| preferences.density = choice)
                        })
                }),
            );
        let filter = SegmentedControl::new("setting-filter")
            .size(SegmentedSize::Sm)
            .tab_stop(true)
            .segments(
                [
                    InboxFilterMode::ActiveOnly,
                    InboxFilterMode::DoneOnly,
                    InboxFilterMode::ActiveAndDoneInline,
                    InboxFilterMode::All,
                ]
                .map(|choice| {
                    let label = inbox_filter_label(choice);
                    Segment::new(SharedString::from(format!("filter-{label}")), label)
                        .active(preferences.inbox_filter == choice)
                        .on_click(move |_, _, cx| {
                            Preferences::update(cx, |preferences| preferences.inbox_filter = choice)
                        })
                }),
            );

        let display = self.render_card(
            vec![
                SettingRow::new("Appearance")
                    .control(appearance)
                    .into_any_element(),
                SettingRow::new("Thread list")
                    .control(density)
                    .hairline_top(true)
                    .into_any_element(),
                SettingRow::new("Inbox opens on")
                    .control(filter)
                    .hairline_top(true)
                    .into_any_element(),
            ],
            cx,
        );
        let notifications = self.render_card(notification_rows(&preferences), cx);
        let undo_send = SegmentedControl::new("setting-undo-send")
            .size(SegmentedSize::Sm)
            .tab_stop(true)
            .segments(UNDO_SEND_DELAYS_SECS.map(|seconds| {
                let label = match seconds {
                    0 => "Off".to_string(),
                    seconds => format!("{seconds}s"),
                };
                Segment::new(SharedString::from(format!("undo-send-{seconds}")), label)
                    .active(preferences.undo_send_delay_secs == seconds)
                    .on_click(move |_, _, cx| {
                        Preferences::update(cx, |preferences| {
                            preferences.undo_send_delay_secs = seconds
                        })
                    })
            }));
        let sending = self.render_card(
            vec![
                SettingRow::new("Undo Send")
                    .description("How long you can take back a sent message.")
                    .control(undo_send)
                    .into_any_element(),
            ],
            cx,
        );
        div()
            .flex()
            .flex_col()
            .gap(px(24.0))
            .children(render_software_update_section(cx))
            .child(self.render_section("Display", display, cx))
            .child(self.render_section("Notifications", notifications, cx))
            .child(self.render_section("Sending", sending, cx))
            .child(self.render_section("Storage", self.render_storage(cx), cx))
            .into_any_element()
    }

    fn render_storage(&self, cx: &App) -> gpui::Div {
        let colors = cx.noon().colors;
        let env = cx.try_global::<PigeonEnv>();
        let (folder, passwords) = match env {
            Some(env) => (
                env.display_path(&env.data_dir()),
                if env.keeps_secrets_in_memory() {
                    "In memory until you quit"
                } else {
                    "macOS Keychain"
                },
            ),
            None => ("Demo data. Nothing is saved".to_string(), "Not used"),
        };
        let row = |label: &'static str, value: String, is_path: bool, is_first: bool| {
            div()
                .min_h(px(44.0))
                .py(px(10.0))
                .flex()
                .items_center()
                .gap(px(16.0))
                .when(!is_first, |el| el.border_t_1().border_color(colors.border))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(TypeScale::SM))
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .justify_end()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .when(is_path, |el| el.font_family(FontTokens::MONO_FAMILY))
                        .child(div().min_w_0().truncate().child(value)),
                )
                .into_any_element()
        };
        self.render_card(
            vec![
                row("Mail and calendar data", folder, env.is_some(), true),
                row("Passwords", passwords.to_string(), false, false),
            ],
            cx,
        )
    }

    fn render_shortcuts(&self, cx: &App) -> AnyElement {
        let colors = cx.noon().colors;
        let columns = SHORTCUT_COLUMNS.map(|groups| {
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(20.0))
                .children(groups.iter().map(|(title, shortcuts)| {
                    let rows = shortcuts.iter().map(|(label, keys)| {
                        div()
                            .min_h(px(28.0))
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .text_size(px(TypeScale::SM))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(colors.text_2)
                                    .child(*label),
                            )
                            .children(keys.iter().map(|key| Kbd::new(*key)))
                    });
                    self.render_section(title, div().flex().flex_col().children(rows), cx)
                }))
        });
        div()
            .flex()
            .items_start()
            .gap(px(36.0))
            .children(columns)
            .into_any_element()
    }
}

fn reminder_label(minutes: Option<u16>) -> String {
    match minutes {
        None => "None".to_string(),
        Some(0) => "At time of event".to_string(),
        Some(60) => "1h".to_string(),
        Some(minutes) => format!("{minutes}m"),
    }
}

fn setting_switch(id: &'static str, is_on: bool, set: fn(&mut Preferences, bool)) -> gpui::Div {
    div().debug_selector(move || id.to_string()).child(
        Switch::new(id)
            .checked(is_on)
            .tab_stop(true)
            .on_click(move |_, _, cx| {
                Preferences::update(cx, |preferences| set(preferences, !is_on))
            }),
    )
}

fn notification_rows(preferences: &Preferences) -> Vec<AnyElement> {
    let has_reminders = preferences.enable_calendar_notifications;
    let default_reminder = SegmentedControl::new("setting-default-reminder")
        .size(SegmentedSize::Sm)
        .tab_stop(true)
        .segments(DEFAULT_REMINDER_CHOICES_MINS.map(|minutes| {
            let label = reminder_label(minutes);
            Segment::new(SharedString::from(format!("reminder-{label}")), label)
                .active(preferences.default_reminder_mins == minutes)
                .disabled(!has_reminders)
                .on_click(move |_, _, cx| {
                    Preferences::update(cx, |preferences| {
                        preferences.default_reminder_mins = minutes
                    })
                })
        }));
    let is_quiet = !has_reminders && !preferences.enable_mail_notifications;
    let sound = Switch::new("setting-notification-sound")
        .checked(preferences.play_notification_sound)
        .disabled(is_quiet)
        .tab_stop(true)
        .on_click(|_, _, cx| {
            Preferences::update(cx, |preferences| {
                preferences.play_notification_sound = !preferences.play_notification_sound
            })
        });
    vec![
        SettingRow::new("Mail Notifications")
            .description("New mail, and snoozed mail when it returns.")
            .control(setting_switch(
                "setting-mail-notifications",
                preferences.enable_mail_notifications,
                |preferences, is_on| preferences.enable_mail_notifications = is_on,
            ))
            .into_any_element(),
        SettingRow::new("Calendar Reminders")
            .description("Includes alarms that are part of an event.")
            .control(setting_switch(
                "setting-calendar-reminders",
                has_reminders,
                |preferences, is_on| preferences.enable_calendar_notifications = is_on,
            ))
            .hairline_top(true)
            .into_any_element(),
        SettingRow::new("Default Reminder")
            .description("For events without an alarm.")
            .control(default_reminder)
            .hairline_top(true)
            .into_any_element(),
        SettingRow::new("Notification Sound")
            .control(sound)
            .hairline_top(true)
            .into_any_element(),
        SettingRow::new("Unread count on the Dock icon")
            .control(setting_switch(
                "setting-dock-badge",
                preferences.show_dock_badge,
                |preferences, is_on| preferences.show_dock_badge = is_on,
            ))
            .hairline_top(true)
            .into_any_element(),
    ]
}

impl Focusable for SettingsWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.root_focus.clone()
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        if !self.root_focus.contains_focused(window, cx) {
            // A field that appears in this frame counts as focused only once the frame is drawn.
            cx.defer_in(window, |this, window, cx| {
                if !this.root_focus.contains_focused(window, cx) {
                    this.focus_tab(window, cx);
                }
            });
        }
        let current = self.tab;
        let tabs =
            SettingsTab::ALL.map(|tab| {
                Segment::new(
                    SharedString::from(format!("tab-{}", tab.label())),
                    tab.label(),
                )
                .active(tab == current)
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.select_tab(tab, window, cx)
                }))
            });
        let content = match current {
            SettingsTab::General => self.render_general(cx),
            SettingsTab::Accounts => self.render_accounts(window, cx),
            SettingsTab::Shortcuts => self.render_shortcuts(cx),
        };

        div()
            .id("settings-root")
            .key_context(CTX_SETTINGS)
            .track_focus(&self.root_focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.bg)
            .text_color(colors.text_1)
            .text_size(px(TypeScale::SM))
            .on_action(cx.listener(|_, _: &Dismiss, window, _| window.remove_window()))
            .on_action(cx.listener(|_, _: &CloseWindow, window, _| window.remove_window()))
            .on_action(|_: &ToggleTheme, _, cx| toggle_appearance(cx))
            .on_action(cx.listener(|this, _: &SyncNow, window, cx| this.sync(None, window, cx)))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.select_tab(SettingsTab::General, window, cx)
            }))
            .on_action(cx.listener(|this, _: &AddAccount, window, cx| {
                this.select_tab(SettingsTab::Accounts, window, cx);
                this.start_adding_account(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &NextSettingsTab, window, cx| this.step_tab(1, window, cx)),
            )
            .on_action(cx.listener(|_, _: &NextControl, window, cx| window.focus_next(cx)))
            .on_action(cx.listener(|_, _: &PrevControl, window, cx| window.focus_prev(cx)))
            .on_action(cx.listener(|this, _: &PrevSettingsTab, window, cx| {
                this.step_tab(SettingsTab::ALL.len() - 1, window, cx)
            }))
            .child(
                toolbar("settings-toolbar", colors).justify_center().child(
                    toolbar_group().child(
                        SegmentedControl::new("settings-tabs")
                            .size(SegmentedSize::Sm)
                            .segments(tabs),
                    ),
                ),
            )
            .child(match &self.form {
                Some(form) => div()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_account_form(form, cx))
                    .into_any_element(),
                None => div()
                    .id(SharedString::from(format!(
                        "settings-body-{}",
                        current.label()
                    )))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(SETTINGS_GUTTER))
                    .py(px(24.0))
                    .child(div().child(content).rise_in(
                        SharedString::from(format!("settings-{}", current.label())),
                        SETTLE_RISE_PX,
                        MotionDuration::SETTLE,
                    ))
                    .into_any_element(),
            })
    }
}

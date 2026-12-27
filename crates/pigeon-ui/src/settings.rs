use std::collections::HashMap;
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, Context, FocusHandle, Focusable, Render, SharedString,
    Subscription, Task, Window, div, prelude::*, px,
};
use noon::{
    DarkStyle, FontTokens, FontWeight, Kbd, MotionDuration, MotionExt, NoonAppExt, Radius,
    SETTLE_RISE_PX, Segment, SegmentedControl, SegmentedSize, SettingRow, Switch, ThemePreference,
    TypeScale,
};
use pigeon_core::model::{Account, AccountId, Collection, InboxFilterMode, SyncState};

use crate::account_identity::IdentityForm;
use crate::account_settings::{
    AccountForm, AccountQuestion, AccountSignIn, SYNC_AGE_REFRESH_INTERVAL,
};
use crate::actions::{
    AddAccount, CTX_SETTINGS, CloseWindow, Dismiss, NextControl, NextSettingsTab, OpenSettings,
    PrevControl, PrevSettingsTab, SyncNow, ToggleTheme,
};
use crate::bridge::{AccountSyncDetails, MailUiBackend};
use crate::calendar_settings::CalendarField;
use crate::chrome::{toolbar, toolbar_group};
use crate::developer_settings::DeveloperPanel;
use crate::env_file::PigeonEnv;
use crate::lifecycle::follow_activation;
use crate::mail_settings::SenderField;
use crate::preferences::{NotificationClick, NotificationStyle, PreferenceStore, Preferences};
use crate::privacy_settings::TrustedSenders;
use crate::signature_settings::SignatureManager;
use crate::signatures;
use crate::theme::toggle_appearance;
use crate::thread_list::{ThreadListDensity, inbox_filter_label};
use crate::updater_ui::render_software_update_section;
use crate::work_schedule_settings::WorkHourFields;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    General,
    Mail,
    Calendar,
    Privacy,
    Accounts,
    Signatures,
    Shortcuts,
    /// Only for alpha testers.
    Developer,
}

impl SettingsTab {
    const ALL: [Self; 8] = [
        Self::General,
        Self::Mail,
        Self::Calendar,
        Self::Privacy,
        Self::Accounts,
        Self::Signatures,
        Self::Shortcuts,
        Self::Developer,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Mail => "Mail",
            Self::Calendar => "Calendar",
            Self::Privacy => "Privacy & Security",
            Self::Accounts => "Accounts",
            Self::Signatures => "Signatures",
            Self::Shortcuts => "Shortcuts",
            Self::Developer => "Developer",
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
                ("Open in new window", &["⌘O"]),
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
                ("Edit selected event", &["↵"]),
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
    pub(crate) identities: HashMap<AccountId, IdentityForm>,
    pub(crate) signatures: SignatureManager,
    pub(crate) work_hours: WorkHourFields,
    pub(crate) sender: SenderField,
    pub(crate) new_event_calendar: CalendarField,
    pub(crate) trusted_senders: TrustedSenders,
    pub(crate) developer: DeveloperPanel,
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
        signatures::prepare(backend.as_ref(), cx);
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
            identities: HashMap::new(),
            signatures: SignatureManager::default(),
            work_hours: WorkHourFields::new(window, cx),
            sender: SenderField::new(window, cx),
            new_event_calendar: CalendarField::new(window, cx),
            trusted_senders: TrustedSenders::new(window, cx),
            developer: DeveloperPanel::new(cx),
            confirming: None,
            error: None,
            _preferences: cx.observe_global_in::<PreferenceStore>(window, |this, window, cx| {
                this.work_hours.refresh(cx);
                this.refresh_sender_field(cx);
                this.refresh_calendar_field(cx);
                this.leave_hidden_tab(window, cx);
                cx.notify();
            }),
            _tasks: [watch_changes, watch_clock],
        };
        settings.reload(window, cx);
        settings.refresh_diagnostics(window, cx);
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
        if tab == SettingsTab::Developer {
            self.refresh_diagnostics(window, cx);
        }
        self.focus_tab(window, cx);
        cx.notify();
    }

    /// The tabs of this build, in order.
    pub fn tabs(&self, cx: &App) -> Vec<SettingsTab> {
        let shows_developer = self.shows_developer_tab(cx);
        SettingsTab::ALL
            .into_iter()
            .filter(|tab| *tab != SettingsTab::Developer || shows_developer)
            .collect()
    }

    fn focus_tab(&self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.form {
            Some(form) => form.setup.focus_handle(cx).focus(window, cx),
            None => self.root_focus.focus(window, cx),
        }
    }

    fn step_tab(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let tabs = self.tabs(cx);
        let current = tabs.iter().position(|tab| *tab == self.tab).unwrap_or(0);
        let next = (current as isize + step).rem_euclid(tabs.len() as isize) as usize;
        self.select_tab(tabs[next], window, cx);
    }

    pub(crate) fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.accounts = self.backend.accounts();
        self.sync_states = self.backend.sync_states();
        self.collections = self.backend.collections(None);
        self.refresh_account_cards();
        self.refresh_identities(window, cx);
        self.refresh_signatures(window, cx);
        self.refresh_sender_field(cx);
        self.refresh_calendar_field(cx);
        self.refresh_trusted_senders();
        if self.tab == SettingsTab::Developer {
            self.refresh_diagnostics(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn render_section(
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

    pub(crate) fn render_card(&self, rows: Vec<AnyElement>, cx: &App) -> gpui::Div {
        div()
            .px(px(16.0))
            .rounded(px(Radius::LG))
            .border_1()
            .border_color(cx.noon().colors.border)
            .children(rows)
    }

    fn render_general(&self, cx: &mut Context<Self>) -> AnyElement {
        let preferences = Preferences::get(cx);
        let appearance = choice_control(
            "appearance",
            [
                (ThemePreference::System, "System"),
                (ThemePreference::Light, "Light"),
                (ThemePreference::Dark, "Dark"),
                (ThemePreference::TrueBlack, "True Black"),
            ],
            preferences.appearance,
            Preferences::choose_appearance,
        );
        let density = choice_control(
            "density",
            [
                (ThreadListDensity::Compact, "Compact"),
                (ThreadListDensity::UltraDense, "Ultra-Dense"),
            ],
            preferences.density,
            |preferences, density| preferences.density = density,
        );
        let filter = choice_control(
            "filter",
            [
                InboxFilterMode::ActiveOnly,
                InboxFilterMode::DoneOnly,
                InboxFilterMode::ActiveAndDoneInline,
                InboxFilterMode::All,
            ]
            .map(|filter| (filter, inbox_filter_label(filter))),
            preferences.inbox_filter,
            |preferences, filter| preferences.inbox_filter = filter,
        );
        let dark_style = (preferences.appearance == ThemePreference::System).then(|| {
            div()
                .debug_selector(|| "dark-style-row".to_string())
                .child(
                    SettingRow::new("Dark style")
                        .description("Used while macOS is dark.")
                        .control(choice_control(
                            "dark-style",
                            [
                                (DarkStyle::Dark, "Dark"),
                                (DarkStyle::TrueBlack, "True Black"),
                            ],
                            preferences.dark_style,
                            |preferences, style| preferences.dark_style = style,
                        ))
                        .hairline_top(true),
                )
                .into_any_element()
        });

        let mut display = vec![
            SettingRow::new("Appearance")
                .control(appearance)
                .into_any_element(),
        ];
        display.extend(dark_style);
        display.extend([
            SettingRow::new("Thread list")
                .control(density)
                .hairline_top(true)
                .into_any_element(),
            SettingRow::new("Inbox opens on")
                .control(filter)
                .hairline_top(true)
                .into_any_element(),
        ]);
        let display = self.render_card(display, cx);
        let notifications = self.render_card(notification_rows(&preferences), cx);
        div()
            .flex()
            .flex_col()
            .gap(px(24.0))
            .children(render_software_update_section(cx))
            .child(self.render_section("Display", display, cx))
            .child(self.render_section("Notifications", notifications, cx))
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

/// One choice out of a few, which is saved as soon as it is made.
pub(crate) fn choice_control<T, L, const N: usize>(
    id: &'static str,
    choices: [(T, L); N],
    current: T,
    set: fn(&mut Preferences, T),
) -> SegmentedControl
where
    T: Copy + PartialEq + 'static,
    L: Into<SharedString>,
{
    SegmentedControl::new(id)
        .size(SegmentedSize::Sm)
        .tab_stop(true)
        .segments(choices.map(|(choice, label)| {
            let label: SharedString = label.into();
            Segment::new(SharedString::from(format!("{id}-{label}")), label)
                .active(current == choice)
                .on_click(move |_, _, cx| {
                    Preferences::update(cx, |preferences| set(preferences, choice))
                })
        }))
}

pub(crate) fn setting_switch(
    id: &'static str,
    is_on: bool,
    set: fn(&mut Preferences, bool),
) -> gpui::Div {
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
        SettingRow::new("Notification style")
            .description("macOS shows its own banners in the top right corner.")
            .control(choice_control(
                "notification-style",
                [
                    (NotificationStyle::Toast, "Bottom-right toast"),
                    (NotificationStyle::NotificationCenter, "Notification Center"),
                    (NotificationStyle::Both, "Both"),
                ],
                preferences.notification_style,
                |preferences, style| preferences.notification_style = style,
            ))
            .hairline_top(true)
            .into_any_element(),
        SettingRow::new("Click a notification to")
            .control(choice_control(
                "notification-click",
                [
                    (NotificationClick::ViewerWindow, "Open in new window"),
                    (NotificationClick::MainWindow, "Open in main window"),
                ],
                preferences.notification_click,
                |preferences, click| preferences.notification_click = click,
            ))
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
        let tabs: Vec<Segment> = self
            .tabs(cx)
            .into_iter()
            .map(|tab| {
                Segment::new(
                    SharedString::from(format!("tab-{}", tab.label())),
                    tab.label(),
                )
                .active(tab == current)
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.select_tab(tab, window, cx)
                }))
            })
            .collect();
        let content = match current {
            SettingsTab::General => self.render_general(cx),
            SettingsTab::Mail => self.render_mail(cx),
            SettingsTab::Calendar => self.render_calendar(cx),
            SettingsTab::Privacy => self.render_privacy(cx),
            SettingsTab::Accounts => self.render_accounts(cx),
            SettingsTab::Signatures => self.render_signatures(window, cx),
            SettingsTab::Shortcuts => self.render_shortcuts(cx),
            SettingsTab::Developer => self.render_developer(cx),
        };
        let reset_question = self.render_reset_question(cx);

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
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                if !this.cancel_reset(window, cx) {
                    window.remove_window();
                }
            }))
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
            .on_action(
                cx.listener(|this, _: &PrevSettingsTab, window, cx| this.step_tab(-1, window, cx)),
            )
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
            .children(reset_question)
    }
}

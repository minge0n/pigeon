use std::collections::HashMap;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, Div, Entity, FocusHandle, Focusable, Render, SharedString,
    Subscription, Task, Window, div, prelude::*, px,
};
use noon::{
    Button, ButtonSize, DarkStyle, FontWeight, Kbd, NoonAppExt, Radius, Segment, SegmentedControl,
    SegmentedSize, SettingRow, Switch, ThemePreference, TypeScale,
};
use pigeon_ai::AiCapability;
use pigeon_core::model::{Account, AccountId, Collection, InboxFilterMode, SyncState};

use crate::account_card::AccountMenu;
use crate::account_identity::IdentityForm;
use crate::account_settings::{
    AccountForm, AccountQuestion, AccountSignIn, SYNC_AGE_REFRESH_INTERVAL,
};
use crate::actions::{
    AddAccount, CTX_SETTINGS, CloseWindow, Dismiss, NextControl, NextSettingsTab, OpenSettings,
    PrevControl, PrevSettingsTab, ShowSettingsTab, SyncNow, ToggleTheme,
};
use crate::advanced_settings::{AdvancedSettings, AdvancedSettingsEvent, action_bar};
use crate::ai::{self, AiFeatures};
use crate::ai_settings::AiPanel;
use crate::bridge::{AccountSyncDetails, MailUiBackend};
use crate::calendar_settings::CalendarField;
use crate::developer_settings::DeveloperPanel;
use crate::env_file::PigeonEnv;
use crate::lifecycle::follow_activation;
use crate::mail_settings::SenderField;
use crate::platform_text::{HAS_BADGE_AND_SOUND, HAS_SYSTEM_NOTIFICATIONS, host};
use crate::preferences::{NotificationClick, NotificationStyle, PreferenceStore, Preferences};
use crate::privacy_settings::TrustedSenders;
use crate::signature_settings::SignatureManager;
use crate::signatures;
use crate::theme::toggle_appearance;
use crate::thread_list::{ThreadListDensity, inbox_filter_label};
use crate::updater_ui::render_software_update_section;
use crate::visit::close_window;
use crate::webview::supports_embedded_webview;
use crate::window_frame::window_frame;
use crate::windows::reveal_in_finder;
use crate::work_schedule_settings::WorkHourFields;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    General,
    Accounts,
    Mail,
    Calendar,
    Notifications,
    Signatures,
    Privacy,
    Shortcuts,
    /// Only for alpha testers.
    Developer,
    Ai,
    /// Only for a mailbox with settings files, so the demo has none.
    Advanced,
}

impl SettingsTab {
    /// From top to bottom. The place of a tab is also its number on the keyboard, so a new one goes
    /// last.
    const ALL: [Self; 11] = [
        Self::General,
        Self::Accounts,
        Self::Mail,
        Self::Calendar,
        Self::Notifications,
        Self::Signatures,
        Self::Privacy,
        Self::Shortcuts,
        Self::Developer,
        Self::Ai,
        Self::Advanced,
    ];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Mail => "Mail",
            Self::Calendar => "Calendar",
            Self::Notifications => "Notifications",
            Self::Privacy => "Privacy",
            Self::Accounts => "Accounts",
            Self::Signatures => "Signatures",
            Self::Ai => "AI",
            Self::Shortcuts => "Shortcuts",
            Self::Developer => "Developer",
            Self::Advanced => "Advanced",
        }
    }
}

type ShortcutGroup = (
    &'static str,
    &'static [(&'static str, &'static [&'static str])],
);

/// Listed only while the user has what they are for.
const AI_SHORTCUTS: [(&str, AiCapability); 2] = [
    ("Show or hide AI Chat", AiCapability::SidebarChat),
    ("Writing help", AiCapability::ComposeAssist),
];

/// Listed only where mail has two views.
const MESSAGE_VIEW_SHORTCUT: &str = "Original or simplified view";

const SHORTCUT_COLUMNS: [&[ShortcutGroup]; 2] = [
    &[
        (
            "Navigation",
            &[
                ("Mail", &["⌘1"]),
                ("Calendar", &["⌘2"]),
                ("Command palette", &["⌘K"]),
                ("Find in mail", &["⌘F", "/"]),
                ("Show or hide sidebar", &["⌘\\"]),
                ("Show or hide My Day", &["⇧⌘D"]),
                ("Show or hide AI Chat", &["⌘J"]),
                ("Comfortable or compact list", &["⇧⌘L"]),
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
                ("Previous or next period", &["[", "]"]),
                ("Day, Work Week, Week, Month", &["1", "2", "3", "4"]),
                ("Edit selected event", &["↵"]),
                ("Drag in 5-minute steps", &["⌥ drag"]),
                ("Cancel a drag", &["esc"]),
            ],
        ),
        (
            "Formatting",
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
            "Mail",
            &[
                ("Next or previous conversation", &["J", "K"]),
                ("Expand or collapse conversation", &["→", "←"]),
                ("Select several conversations", &["⇧J", "⇧K"]),
                ("Mark done or reopen", &["E"]),
                ("Snooze", &["H"]),
                ("Next inbox filter", &["D"]),
                ("Pin", &["P"]),
                ("Star", &["S"]),
                ("Mute", &["M"]),
                ("Read or unread", &["U"]),
                ("Move to folder", &["V"]),
                ("Spam or not spam", &["!"]),
                ("Move to Trash", &["#", "⌘⌫"]),
                ("Delete forever", &["⌥⌘⌫"]),
                (concat!(host!(preview_file), " attachment"), &["space"]),
                ("Show or hide quoted text", &["X"]),
                ("Copy selected text", &["⌘C"]),
                (MESSAGE_VIEW_SHORTCUT, &["⇧⌘O"]),
                ("Undo mail or calendar action", &["⌘Z"]),
            ],
        ),
        (
            "Messages",
            &[
                ("New message", &["⌘N", "C"]),
                ("Reply", &["R"]),
                ("Reply all", &["A"]),
                ("Forward", &["F"]),
                ("Send", &["⌘↵"]),
                ("Attach files", &["⇧⌘U"]),
                ("Writing help", &["⌘J"]),
                ("Save draft and close", &["esc"]),
            ],
        ),
    ],
];

pub(crate) const SETTINGS_GUTTER: f32 = 46.0;
const COLUMN_MAX_WIDTH: f32 = 620.0;

struct AdvancedTab {
    editor: Entity<AdvancedSettings>,
    _events: [Subscription; 2],
}

impl AdvancedTab {
    fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Option<Self> {
        let env = cx.try_global::<PigeonEnv>()?.clone();
        let editor = cx.new(|cx| AdvancedSettings::new(env, window, cx));
        let events = [
            cx.observe(&editor, |_, _, cx| cx.notify()),
            cx.subscribe_in(&editor, window, |this, _, event, window, cx| match event {
                AdvancedSettingsEvent::Submitted => this.save_advanced(window, cx),
            }),
        ];
        Some(Self {
            editor,
            _events: events,
        })
    }
}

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
    pub(crate) ai: AiPanel,
    pub(crate) developer: DeveloperPanel,
    advanced: Option<AdvancedTab>,
    pub(crate) confirming: Option<(AccountId, AccountQuestion)>,
    pub(crate) account_menu: Option<AccountMenu>,
    pub(crate) error: Option<SharedString>,
    _preferences: Subscription,
    _ai_features: Subscription,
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
        ai::prepare(backend.as_ref(), cx);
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
            tab: SettingsTab::General,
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
            ai: AiPanel::new(window, cx),
            developer: DeveloperPanel::new(cx),
            advanced: AdvancedTab::new(window, cx),
            confirming: None,
            account_menu: None,
            error: None,
            _preferences: cx.observe_global_in::<PreferenceStore>(window, |this, window, cx| {
                this.work_hours.refresh(cx);
                this.refresh_sender_field(cx);
                this.refresh_calendar_field(cx);
                this.leave_hidden_tab(window, cx);
                cx.notify();
            }),
            _ai_features: cx.observe_global_in::<AiFeatures>(window, Self::refresh_ai_tab),
            _tasks: [watch_changes, watch_clock],
        };
        settings.reload(window, cx);
        settings.refresh_diagnostics(window, cx);
        settings.select_tab(tab, window, cx);
        settings
    }

    pub fn tab(&self) -> SettingsTab {
        self.tab
    }

    pub fn accounts(&self) -> &[Account] {
        &self.accounts
    }

    pub fn select_tab(&mut self, tab: SettingsTab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = match tab {
            SettingsTab::Advanced if self.advanced.is_none() => SettingsTab::General,
            tab => tab,
        };
        self.form = None;
        self.cancel_question();
        self.account_menu = None;
        if tab == SettingsTab::Developer {
            self.refresh_diagnostics(window, cx);
        }
        self.refresh_ai_tab(window, cx);
        self.focus_tab(window, cx);
        cx.notify();
    }

    /// Takes back whatever a tab asks before it removes something. Returns whether one did.
    fn cancel_question(&mut self) -> bool {
        let was_asking = [
            self.confirming.take().is_some(),
            self.developer.question.take().is_some(),
            std::mem::take(&mut self.trusted_senders.is_clearing),
            self.ai.stop_clearing_history(),
            self.signatures.stop_deleting(),
        ];
        was_asking.contains(&true)
    }

    /// The tabs of this build, in order.
    pub fn tabs(&self, cx: &App) -> Vec<SettingsTab> {
        let shows_developer = self.shows_developer_tab(cx);
        SettingsTab::ALL
            .into_iter()
            .filter(|tab| match tab {
                SettingsTab::Developer => shows_developer,
                SettingsTab::Advanced => self.advanced.is_some(),
                _ => true,
            })
            .collect()
    }

    pub fn advanced(&self) -> Option<&Entity<AdvancedSettings>> {
        self.advanced.as_ref().map(|tab| &tab.editor)
    }

    fn save_advanced(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.advanced().cloned() else {
            return;
        };
        if let Some(env) = editor.update(cx, |editor, cx| editor.save(window, cx)) {
            self.backend.use_oauth_clients_of(&env);
        }
    }

    fn discard_advanced(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.root_focus.focus(window, cx);
        if let Some(editor) = self.advanced().cloned() {
            editor.update(cx, |editor, cx| editor.reload(window, cx));
        }
    }

    fn render_advanced_actions(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let editor = self.advanced()?.read(cx);
        let has_edits = editor.has_edits(cx);
        let problem = editor.problem();
        let is_problem = problem.is_some();
        let status = problem.unwrap_or_else(|| editor.status(cx));
        let discard = has_edits.then(|| {
            self.panel_button(
                "advanced-discard",
                Button::outline("advanced-discard", "Discard Changes"),
                Self::discard_advanced,
                cx,
            )
        });
        let save = self.panel_button(
            "advanced-save",
            Button::primary("advanced-save", "Save Changes").disabled(!has_edits),
            Self::save_advanced,
            cx,
        );
        let buttons = discard.into_iter().chain([save]);
        let bar = action_bar(
            status,
            is_problem,
            buttons.map(IntoElement::into_any_element),
            cx,
        );
        Some(bar.px(px(SETTINGS_GUTTER)).into_any_element())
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
    ) -> Div {
        section(title, content, cx)
    }

    pub(crate) fn render_card(&self, rows: Vec<AnyElement>, cx: &App) -> Div {
        card(rows, cx)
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
                (ThreadListDensity::Compact, "Comfortable"),
                (ThreadListDensity::UltraDense, "Compact"),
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
            SettingRow::new("List density")
                .control(density)
                .hairline_top(true)
                .into_any_element(),
            SettingRow::new("Default inbox filter")
                .control(filter)
                .hairline_top(true)
                .into_any_element(),
        ]);
        let display = self.render_card(display, cx);
        div()
            .flex()
            .flex_col()
            .gap(px(24.0))
            .children(render_software_update_section(cx))
            .child(self.render_section("Display", display, cx))
            .children(
                self.render_storage(cx)
                    .map(|storage| self.render_section("Storage", storage, cx)),
            )
            .into_any_element()
    }

    fn render_notifications(&self, cx: &mut Context<Self>) -> AnyElement {
        let preferences = Preferences::get(cx);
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
        let mut sources = vec![
            SettingRow::new("Mail notifications")
                .control(setting_switch(
                    "setting-mail-notifications",
                    preferences.enable_mail_notifications,
                    |preferences, is_on| preferences.enable_mail_notifications = is_on,
                ))
                .into_any_element(),
            SettingRow::new("Calendar reminders")
                .control(setting_switch(
                    "setting-calendar-reminders",
                    has_reminders,
                    |preferences, is_on| preferences.enable_calendar_notifications = is_on,
                ))
                .hairline_top(true)
                .into_any_element(),
        ];
        if HAS_BADGE_AND_SOUND {
            sources.push(
                SettingRow::new("Show unread count in Dock")
                    .control(setting_switch(
                        "setting-dock-badge",
                        preferences.show_dock_badge,
                        |preferences, is_on| preferences.show_dock_badge = is_on,
                    ))
                    .hairline_top(true)
                    .into_any_element(),
            );
        }
        let sources = self.render_card(sources, cx);
        let mut delivery = Vec::new();
        if HAS_SYSTEM_NOTIFICATIONS {
            delivery.push(
                SettingRow::new("Show notifications in")
                    .control(choice_control(
                        "notification-style",
                        [
                            (NotificationStyle::Toast, "Pigeon"),
                            (
                                NotificationStyle::NotificationCenter,
                                host!(notification_center),
                            ),
                            (NotificationStyle::Both, "Both"),
                        ],
                        preferences.notification_style,
                        |preferences, style| preferences.notification_style = style,
                    ))
                    .into_any_element(),
            );
        }
        delivery.push(
            SettingRow::new("Notifications open in")
                .control(choice_control(
                    "notification-click",
                    [
                        (NotificationClick::ViewerWindow, "New window"),
                        (NotificationClick::MainWindow, "Main window"),
                    ],
                    preferences.notification_click,
                    |preferences, click| preferences.notification_click = click,
                ))
                .hairline_top(HAS_SYSTEM_NOTIFICATIONS)
                .into_any_element(),
        );
        if HAS_BADGE_AND_SOUND {
            delivery.push(
                SettingRow::new("Play sound")
                    .control(sound)
                    .hairline_top(true)
                    .into_any_element(),
            );
        }
        let delivery = self.render_card(delivery, cx);
        div()
            .flex()
            .flex_col()
            .gap(px(24.0))
            .child(self.render_section("Alerts", sources, cx))
            .child(self.render_section("Delivery", delivery, cx))
            .into_any_element()
    }

    fn render_storage(&self, cx: &App) -> Option<gpui::Div> {
        let folder = cx.try_global::<PigeonEnv>()?.data_dir();
        let reveal = div()
            .debug_selector(|| "show-data-folder".to_string())
            .child(
                Button::outline("show-data-folder", host!(reveal_file))
                    .size(ButtonSize::Xs)
                    .tab_stop(true)
                    .on_click(move |_, _, cx| reveal_in_finder(&folder, cx)),
            );
        let row = SettingRow::new("Data folder").control(reveal);
        Some(self.render_card(vec![row.into_any_element()], cx))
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
                    let shortcuts = shortcuts.iter().filter(|(label, _)| {
                        if *label == MESSAGE_VIEW_SHORTCUT {
                            return supports_embedded_webview();
                        }
                        let mut ai_shortcuts = AI_SHORTCUTS.iter();
                        let needs = ai_shortcuts.find(|(it, _)| it == label);
                        needs.is_none_or(|(_, capability)| ai::offers(*capability, cx))
                    });
                    let rows = shortcuts.map(|(label, keys)| {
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

/// A titled part of a page of settings.
pub(crate) fn section(title: &'static str, content: impl IntoElement, cx: &App) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .text_size(px(TypeScale::XS))
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.noon().colors.text_3)
                .child(title),
        )
        .child(content)
}

/// The frame around the rows of a section.
pub(crate) fn card(rows: Vec<AnyElement>, cx: &App) -> Div {
    div()
        .px(px(16.0))
        .rounded(px(Radius::LG))
        .border_1()
        .border_color(cx.noon().colors.border)
        .children(rows)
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
        let content = match current {
            SettingsTab::General => self.render_general(cx),
            SettingsTab::Mail => self.render_mail(cx),
            SettingsTab::Calendar => self.render_calendar(cx),
            SettingsTab::Notifications => self.render_notifications(cx),
            SettingsTab::Privacy => self.render_privacy(cx),
            SettingsTab::Accounts => self.render_accounts(cx),
            SettingsTab::Signatures => self.render_signatures(window, cx),
            SettingsTab::Ai => self.render_ai(cx),
            SettingsTab::Shortcuts => self.render_shortcuts(cx),
            SettingsTab::Developer => self.render_developer(cx),
            SettingsTab::Advanced => div().children(self.advanced().cloned()).into_any_element(),
        };
        let actions = (current == SettingsTab::Advanced)
            .then(|| self.render_advanced_actions(cx))
            .flatten();
        let developer_question = self.render_developer_question(cx);

        let root = div()
            .id("settings-root")
            .key_context(CTX_SETTINGS)
            .track_focus(&self.root_focus)
            .relative()
            .size_full()
            .flex()
            .bg(colors.bg)
            .text_color(colors.text_1)
            .text_size(px(TypeScale::SM))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                if this.cancel_question() {
                    this.root_focus.focus(window, cx);
                    cx.notify();
                } else {
                    close_window(window, cx);
                }
            }))
            .on_action(cx.listener(|_, _: &CloseWindow, window, cx| close_window(window, cx)))
            .on_action(|_: &ToggleTheme, _, cx| toggle_appearance(cx))
            .on_action(cx.listener(|this, _: &SyncNow, window, cx| this.sync(None, window, cx)))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.select_tab(SettingsTab::General, window, cx)
            }))
            .on_action(cx.listener(|this, _: &AddAccount, window, cx| {
                this.select_tab(SettingsTab::Accounts, window, cx);
                this.start_adding_account(window, cx);
            }))
            .on_action(cx.listener(|this, chosen: &ShowSettingsTab, window, cx| {
                if let Some(tab) = this.tabs(cx).get(chosen.0) {
                    this.select_tab(*tab, window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &NextSettingsTab, window, cx| this.step_tab(1, window, cx)),
            )
            .on_action(cx.listener(|_, _: &NextControl, window, cx| window.focus_next(cx)))
            .on_action(cx.listener(|_, _: &PrevControl, window, cx| window.focus_prev(cx)))
            .on_action(
                cx.listener(|this, _: &PrevSettingsTab, window, cx| this.step_tab(-1, window, cx)),
            )
            .child(self.render_sidebar(cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(self.render_pane_title(cx))
                    .child(match self.setup() {
                        Some(setup) => self.render_account_form(setup, cx),
                        None => div()
                            .id(SharedString::from(format!(
                                "settings-body-{}",
                                current.label()
                            )))
                            .debug_selector(|| "settings-body".to_string())
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .px(px(SETTINGS_GUTTER))
                            .py(px(20.0))
                            .child(div().w_full().max_w(px(COLUMN_MAX_WIDTH)).child(content))
                            .into_any_element(),
                    })
                    .children(actions),
            )
            .children(self.render_account_menu_scrim(cx))
            .children(developer_question);
        window_frame(root, window, cx)
    }
}

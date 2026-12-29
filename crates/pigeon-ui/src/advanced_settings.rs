use gpui::{
    AnyElement, App, ClickEvent, Context, Div, Entity, EventEmitter, FocusHandle, Focusable,
    Render, SharedString, Subscription, Window, div, prelude::*, px,
};
use noon::{
    Badge, BadgeTone, Button, ButtonSize, HelpText, NoonAppExt, SettingRow, Switch, TypeScale,
};

use crate::env_file::{
    EnvValueSource, ManagedEnvEntry, ManagedEnvError, ManagedEnvKey, ManagedEnvValueKind,
    PigeonEnv, is_switched_on,
};
use crate::settings::{card, section};
use crate::text_input::{TextInput, TextInputEvent};
use crate::windows::reveal_in_finder;

const FIELD_WIDTH: f32 = 260.0;

/// From top to bottom, which is also the order of the Tab key.
const TEXT_KEYS: [ManagedEnvKey; 11] = [
    ManagedEnvKey::DataDir,
    ManagedEnvKey::GoogleClientId,
    ManagedEnvKey::GoogleClientSecret,
    ManagedEnvKey::GoogleCalendarClientId,
    ManagedEnvKey::GoogleCalendarClientSecret,
    ManagedEnvKey::MicrosoftClientId,
    ManagedEnvKey::MicrosoftClientSecret,
    ManagedEnvKey::TimeZone,
    ManagedEnvKey::RustLog,
    ManagedEnvKey::UpdateFeedUrl,
    ManagedEnvKey::AlphaUpdateFeedUrl,
];

struct OAuthClientKeys {
    ids: &'static [ManagedEnvKey],
    secrets: &'static [ManagedEnvKey],
}

const GOOGLE_CLIENT: OAuthClientKeys = OAuthClientKeys {
    ids: &[
        ManagedEnvKey::GoogleClientId,
        ManagedEnvKey::GoogleCalendarClientId,
    ],
    secrets: &[
        ManagedEnvKey::GoogleClientSecret,
        ManagedEnvKey::GoogleCalendarClientSecret,
    ],
};

const MICROSOFT_CLIENT: OAuthClientKeys = OAuthClientKeys {
    ids: &[ManagedEnvKey::MicrosoftClientId],
    secrets: &[ManagedEnvKey::MicrosoftClientSecret],
};

type Edit = (ManagedEnvKey, Option<String>);

struct EditProblem {
    /// `None` when no single value is to blame.
    key: Option<ManagedEnvKey>,
    fix: SharedString,
}

pub enum AdvancedSettingsEvent {
    /// Return was pressed in a field.
    Submitted,
}

/// Edits the `.env` files that Pigeon manages. It needs neither the mailbox nor the Keychain, so it
/// also works after a launch that failed.
pub struct AdvancedSettings {
    /// What this launch started with.
    launched: PigeonEnv,
    /// What the next launch would start with.
    saved: PigeonEnv,
    entries: Vec<ManagedEnvEntry>,
    fields: Vec<(ManagedEnvKey, Entity<TextInput>)>,
    keeps_secrets_in_memory: bool,
    problem: Option<EditProblem>,
    has_saved: bool,
    focus: FocusHandle,
    _typing: Vec<Subscription>,
}

impl EventEmitter<AdvancedSettingsEvent> for AdvancedSettings {}

impl AdvancedSettings {
    pub fn new(launched: PigeonEnv, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let fields = TEXT_KEYS.map(|key| {
            let placeholder = match key {
                ManagedEnvKey::DataDir => launched.display_path(&launched.default_data_dir()),
                key => key.placeholder().to_string(),
            };
            let field = cx.new(|cx| match key.is_secret() {
                true => TextInput::new_masked(placeholder, window, cx),
                false => TextInput::new(placeholder, window, cx),
            });
            (key, field)
        });
        let typing = fields
            .iter()
            .map(|(_, field)| cx.subscribe_in(field, window, Self::on_typing))
            .collect();
        let mut settings = Self {
            saved: launched.clone(),
            launched,
            entries: Vec::new(),
            fields: fields.to_vec(),
            keeps_secrets_in_memory: false,
            problem: None,
            has_saved: false,
            focus: cx.focus_handle(),
            _typing: typing,
        };
        settings.reload(window, cx);
        settings
    }

    /// Reads the files again and drops what was typed.
    pub fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.has_saved = false;
        self.problem = None;
        let saved = match self.launched.reloaded() {
            Ok(saved) => saved,
            Err(err) => {
                self.problem = Some(EditProblem {
                    key: None,
                    fix: format!("Couldn't read the settings file: {err}").into(),
                });
                self.launched.clone()
            }
        };
        self.show(saved, window, cx);
    }

    /// Remembers what the latest launch was tried with.
    pub fn set_launched(&mut self, env: PigeonEnv, cx: &mut Context<Self>) {
        self.launched = env;
        cx.notify();
    }

    fn show(&mut self, saved: PigeonEnv, window: &mut Window, cx: &mut Context<Self>) {
        self.entries = saved.managed_entries();
        self.saved = saved;
        self.keeps_secrets_in_memory = self.saved_switch();
        for (key, field) in &self.fields {
            let text = self.saved_text(*key).unwrap_or_default();
            if field.read(cx).text() != text {
                field.update(cx, |field, cx| field.set_text(text, window, cx));
            }
        }
        cx.notify();
    }

    pub fn field(&self, key: ManagedEnvKey) -> Option<&Entity<TextInput>> {
        let mut fields = self.fields.iter();
        fields.find(|(it, _)| *it == key).map(|(_, field)| field)
    }

    fn draft(&self, key: ManagedEnvKey, cx: &App) -> String {
        self.field(key)
            .map(|field| field.read(cx).text().trim().to_string())
            .unwrap_or_default()
    }

    fn saved_text(&self, key: ManagedEnvKey) -> Option<&str> {
        let entry = self.entries.iter().find(|entry| entry.key == key)?;
        entry.managed_file_value.as_deref()
    }

    fn saved_switch(&self) -> bool {
        self.saved_text(ManagedEnvKey::MemoryVault)
            .is_some_and(is_switched_on)
    }

    fn edits(&self, cx: &App) -> Vec<Edit> {
        let typed = self.fields.iter().filter_map(|(key, _)| {
            let text = self.draft(*key, cx);
            let text = match key {
                ManagedEnvKey::DataDir => self.saved.expand_home(&text),
                _ => text,
            };
            let is_changed = text != self.saved_text(*key).unwrap_or_default().trim();
            is_changed.then(|| (*key, (!text.is_empty()).then_some(text)))
        });
        let switched = (self.keeps_secrets_in_memory != self.saved_switch()).then(|| {
            let value = self.keeps_secrets_in_memory.then(|| "1".to_string());
            (ManagedEnvKey::MemoryVault, value)
        });
        typed.chain(switched).collect()
    }

    pub fn has_edits(&self, cx: &App) -> bool {
        !self.edits(cx).is_empty()
    }

    /// Saves what was changed and returns what the next launch starts with. `None` means that
    /// something has to be fixed first, which the form then says.
    pub fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<PigeonEnv> {
        let edits = self.edits(cx);
        self.has_saved = false;
        self.problem = self.unused_secret(&edits, cx);
        if self.problem.is_some() {
            cx.notify();
            return None;
        }
        let saved = match edits.is_empty() {
            true => self
                .saved
                .reloaded()
                .map_err(|err| format!("Couldn't read the settings file: {err}"))
                .map_err(|fix| EditProblem {
                    key: None,
                    fix: fix.into(),
                }),
            false => self
                .saved
                .save_managed_updates(&edits)
                .map_err(|err| self.explain(&err)),
        };
        match saved {
            Ok(saved) => {
                self.has_saved = !edits.is_empty();
                self.show(saved.clone(), window, cx);
                Some(saved)
            }
            Err(problem) => {
                self.problem = Some(problem);
                cx.notify();
                None
            }
        }
    }

    fn explain(&self, err: &ManagedEnvError) -> EditProblem {
        let (key, fix) = match err {
            ManagedEnvError::InvalidControlChars { key } => {
                (Some(*key), "Remove the line break".to_string())
            }
            ManagedEnvError::InvalidValue { key, reason } => {
                let fix = match key.kind() {
                    ManagedEnvValueKind::HttpsUrl => {
                        "Enter an address that starts with https://".to_string()
                    }
                    ManagedEnvValueKind::Timezone => {
                        "Enter a time zone like Asia/Seoul or UTC".to_string()
                    }
                    ManagedEnvValueKind::Path => {
                        "Enter a full path that starts with / or ~/".to_string()
                    }
                    _ => reason.clone(),
                };
                (Some(*key), fix)
            }
            ManagedEnvError::Io { path, source } => {
                let path = self.saved.display_path(path);
                (None, format!("Couldn't save {path}: {source}"))
            }
        };
        EditProblem {
            key,
            fix: fix.into(),
        }
    }

    /// A secret without its client ID would be ignored without a word.
    fn unused_secret(&self, edits: &[Edit], cx: &App) -> Option<EditProblem> {
        let is_set = |key: &ManagedEnvKey| {
            !self.draft(*key, cx).is_empty()
                || self.saved.source_of(*key).is_externally_overridden()
        };
        let is_edited = |key: &ManagedEnvKey| edits.iter().any(|(edited, _)| edited == key);
        let mut clients = [GOOGLE_CLIENT, MICROSOFT_CLIENT].into_iter();
        let client = clients.find(|client| {
            client.ids.iter().chain(client.secrets).any(is_edited)
                && client.secrets.iter().any(is_set)
                && !client.ids.iter().any(is_set)
        })?;
        Some(EditProblem {
            key: client.ids.first().copied(),
            fix: "Enter the client ID that this secret belongs to".into(),
        })
    }

    pub fn problem(&self) -> Option<SharedString> {
        let problem = self.problem.as_ref()?;
        Some(match problem.key {
            Some(key) => format!("{}: {}", key.label(), problem.fix).into(),
            None => problem.fix.clone(),
        })
    }

    /// The saved values that this launch started without.
    pub fn waiting_for_restart(&self) -> Vec<&'static str> {
        ManagedEnvKey::ALL
            .into_iter()
            .filter(|key| key.requires_restart())
            .filter(|key| self.launched.effective_value(*key) != self.saved.effective_value(*key))
            .map(ManagedEnvKey::label)
            .collect()
    }

    /// What the bar below the form says while Pigeon runs.
    pub fn status(&self, cx: &App) -> SharedString {
        let waiting = self.waiting_for_restart();
        if self.has_edits(cx) {
            "Unsaved changes".into()
        } else if !waiting.is_empty() {
            format!("Saved. Restart Pigeon to use: {}", waiting.join(", ")).into()
        } else if self.has_saved {
            "Saved".into()
        } else {
            let file = self.saved.data_dir_env_path();
            format!("Kept in {}", self.saved.display_path(&file)).into()
        }
    }

    fn on_typing(
        &mut self,
        _: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed(_) => self.on_edit(cx),
            TextInputEvent::Submitted(_) => cx.emit(AdvancedSettingsEvent::Submitted),
            TextInputEvent::TabPressed => window.focus_next(cx),
            TextInputEvent::BackTabPressed => window.focus_prev(cx),
            TextInputEvent::Cancelled => self.focus.focus(window, cx),
            TextInputEvent::BackspaceOnEmpty => {}
        }
    }

    fn on_edit(&mut self, cx: &mut Context<Self>) {
        // Fields also change when they show what was just saved or read.
        if self.has_edits(cx) {
            self.problem = None;
            self.has_saved = false;
        }
        cx.notify();
    }

    fn reset_field(&mut self, key: ManagedEnvKey, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(field) = self.field(key).cloned() {
            field.focus_handle(cx).focus(window, cx);
            field.update(cx, |field, cx| field.clear(window, cx));
        }
    }

    fn render_reset(&self, key: ManagedEnvKey, cx: &mut Context<Self>) -> Option<Div> {
        let id = SharedString::from(format!("{}-reset", key.env_name()));
        let selector = id.clone();
        (!self.draft(key, cx).is_empty()).then(|| {
            div().debug_selector(move || selector.to_string()).child(
                Button::ghost(id, "Reset")
                    .size(ButtonSize::Xs)
                    .tab_stop(true)
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.reset_field(key, window, cx)
                    })),
            )
        })
    }

    fn render_override_badge(&self, key: ManagedEnvKey) -> Option<Div> {
        let label = match self.saved.source_of(key) {
            EnvValueSource::ProcessEnv => "Overridden by shell environment",
            EnvValueSource::WorkingDirDotEnv => "Overridden by working-directory .env",
            EnvValueSource::ManagedEnvFile
            | EnvValueSource::CompiledDefault
            | EnvValueSource::Unset => return None,
        };
        Some(
            div()
                .debug_selector(move || format!("{}-overridden", key.env_name()))
                .child(Badge::new(label).tone(BadgeTone::Info)),
        )
    }

    /// Says which value is in use instead of the one in the form. A secret is never spelled out.
    fn override_note(&self, key: ManagedEnvKey) -> Option<String> {
        let place = match self.saved.source_of(key) {
            EnvValueSource::ProcessEnv => "The shell",
            EnvValueSource::WorkingDirDotEnv => "The .env in the working directory",
            _ => return None,
        };
        let mut names =
            std::iter::once(key.env_name()).chain(key.legacy_env_names().iter().copied());
        let name = names.find(|name| self.saved.get(name).is_some())?;
        let value = match key.is_secret() {
            true => String::new(),
            false => format!(" to {}", self.saved.get(name)?),
        };
        Some(format!(
            "{place} sets {name}{value}. Pigeon uses that until you unset it."
        ))
    }

    fn render_row(&self, key: ManagedEnvKey, row: SettingRow, badge: Option<Div>) -> AnyElement {
        let problem = self.problem.as_ref().filter(|it| it.key == Some(key));
        let note = problem
            .map(|problem| {
                div()
                    .debug_selector(|| "advanced-field-problem".to_string())
                    .child(HelpText::new(problem.fix.clone()).danger(true))
            })
            .or_else(|| {
                let note = self.override_note(key)?;
                Some(div().child(HelpText::new(note)))
            });
        let row = row.description(key.description());
        let row = match self.render_override_badge(key).or(badge) {
            Some(badge) => row.badge(badge),
            None => row,
        };
        div()
            .child(row)
            .children(note.map(|note| note.pb(px(12.0))))
            .into_any_element()
    }

    fn render_field(
        &self,
        key: ManagedEnvKey,
        badge: Option<Div>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let control = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .children(self.render_reset(key, cx))
            .child(
                div()
                    .debug_selector(move || key.env_name().to_string())
                    .w(px(FIELD_WIDTH))
                    .child(self.field(key)?.clone()),
            );
        let is_first = matches!(key, ManagedEnvKey::GoogleClientId | ManagedEnvKey::TimeZone);
        let row = SettingRow::new(key.label())
            .control(control)
            .hairline_top(!is_first);
        Some(self.render_row(key, row, badge))
    }

    /// Tells which client signs in while the user has entered none. Which one that is stays a
    /// secret of the build.
    fn render_client_badge(&self, client: &OAuthClientKeys, cx: &App) -> Option<Div> {
        let is_custom = client.ids.iter().any(|key| {
            !self.draft(*key, cx).is_empty()
                || self.saved.source_of(*key).is_externally_overridden()
        });
        if is_custom {
            return None;
        }
        let is_built_in = client
            .ids
            .iter()
            .any(|key| key.compiled_default().is_some());
        let (selector, label) = match is_built_in {
            true => ("built-in-client", "Using built-in client"),
            false => ("no-client", "Not configured"),
        };
        let id = client.ids.first()?.env_name();
        Some(
            div()
                .debug_selector(move || format!("{id}-{selector}"))
                .child(Badge::new(label)),
        )
    }

    fn render_storage(&self, cx: &mut Context<Self>) -> Div {
        let folder = self.launched.data_dir();
        let current = SettingRow::new("Data folder")
            .description(self.launched.display_path(&folder))
            .control(
                div()
                    .debug_selector(|| "advanced-show-data-folder".to_string())
                    .child(
                        Button::outline("advanced-show-data-folder", "Show Data Folder")
                            .size(ButtonSize::Xs)
                            .tab_stop(true)
                            .on_click(move |_, _, cx| reveal_in_finder(&folder, cx)),
                    ),
            );
        let is_on = self.keeps_secrets_in_memory;
        let key = ManagedEnvKey::MemoryVault;
        let vault = SettingRow::new(key.label()).hairline_top(true).control(
            div()
                .debug_selector(move || key.env_name().to_string())
                .child(
                    Switch::new(key.env_name())
                        .checked(is_on)
                        .tab_stop(true)
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.keeps_secrets_in_memory = !is_on;
                            this.on_edit(cx);
                        })),
                ),
        );
        let mut rows = vec![current.into_any_element()];
        rows.extend(self.render_field(ManagedEnvKey::DataDir, None, cx));
        rows.push(self.render_row(key, vault, None));
        card(rows, cx)
    }

    fn render_oauth_clients(&self, cx: &mut Context<Self>) -> Div {
        let google = self.render_client_badge(&GOOGLE_CLIENT, cx);
        let microsoft = self.render_client_badge(&MICROSOFT_CLIENT, cx);
        let legacy = [
            ManagedEnvKey::GoogleCalendarClientId,
            ManagedEnvKey::GoogleCalendarClientSecret,
        ];
        let uses_legacy = legacy.iter().any(|key| {
            self.saved_text(*key).is_some() || self.saved.source_of(*key).is_externally_overridden()
        });

        let mut rows = Vec::new();
        rows.extend(self.render_field(ManagedEnvKey::GoogleClientId, google, cx));
        rows.extend(self.render_field(ManagedEnvKey::GoogleClientSecret, None, cx));
        if uses_legacy {
            rows.extend(
                legacy
                    .map(|key| self.render_field(key, None, cx))
                    .into_iter()
                    .flatten(),
            );
        }
        rows.extend(self.render_field(ManagedEnvKey::MicrosoftClientId, microsoft, cx));
        rows.extend(self.render_field(ManagedEnvKey::MicrosoftClientSecret, None, cx));
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(card(rows, cx))
            .child(HelpText::new(
                "Only for people who registered their own app with Google or Microsoft. The next \
                 sign-in uses a new client.",
            ))
    }

    fn render_diagnostics(&self, cx: &mut Context<Self>) -> Div {
        let rows = [
            ManagedEnvKey::TimeZone,
            ManagedEnvKey::RustLog,
            ManagedEnvKey::UpdateFeedUrl,
            ManagedEnvKey::AlphaUpdateFeedUrl,
        ]
        .map(|key| self.render_field(key, None, cx));
        card(rows.into_iter().flatten().collect(), cx)
    }
}

impl Focusable for AdvancedSettings {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for AdvancedSettings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let storage = self.render_storage(cx);
        let clients = self.render_oauth_clients(cx);
        let diagnostics = self.render_diagnostics(cx);
        div()
            .track_focus(&self.focus)
            .flex()
            .flex_col()
            .gap(px(24.0))
            .child(section("Storage & startup", storage, cx))
            .child(section("Custom OAuth clients", clients, cx))
            .child(section("Diagnostics & updates", diagnostics, cx))
    }
}

/// The bar below the form, which stays in place while the form scrolls.
pub(crate) fn action_bar(
    status: impl Into<SharedString>,
    is_problem: bool,
    buttons: impl IntoIterator<Item = AnyElement>,
    cx: &App,
) -> Div {
    let colors = cx.noon().colors;
    div()
        .debug_selector(|| "advanced-actions".to_string())
        .flex_shrink_0()
        .py(px(12.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .border_t_1()
        .border_color(colors.border)
        .child(
            div()
                .id("advanced-status")
                .role(match is_problem {
                    true => gpui::Role::Alert,
                    false => gpui::Role::Status,
                })
                .flex_1()
                .min_w_0()
                .text_size(px(TypeScale::SM))
                .text_color(match is_problem {
                    true => colors.danger.text,
                    false => colors.text_2,
                })
                .child(status.into()),
        )
        .children(buttons)
}

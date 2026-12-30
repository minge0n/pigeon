//! Settings, Advanced, on `.env` files of its own.

mod support;

use std::sync::Arc;

use gpui::{ClipboardItem, Entity, Focusable, TestAppContext, VisualTestContext, px, size};
use noon::ThemePreference;
use pigeon_ui::{
    AdvancedSettings, InMemoryDemoBackend, MailUiBackend, ManagedEnvKey, PigeonEnv, SettingsTab,
    SettingsWindow, SqliteMailUiBackend, update_managed_dotenv_file,
};
use support::{Mailbox, click, open_settings, prefer, shows};
use tempfile::TempDir;

struct Tab {
    env: PigeonEnv,
    backend: Arc<SqliteMailUiBackend>,
    settings: Entity<SettingsWindow>,
    editor: Entity<AdvancedSettings>,
    cx: VisualTestContext,
    _home: TempDir,
    _mailbox: Mailbox,
}

impl Tab {
    /// `shell` is what the process was started with, and `file` what the settings file says.
    fn open(
        shell: &[(&str, &str)],
        file: &[(ManagedEnvKey, &str)],
        cx: &mut TestAppContext,
    ) -> Self {
        let home = TempDir::new().expect("tempdir");
        let home_path = home.path().to_str().expect("a path");
        let env = PigeonEnv::from_pairs(shell.iter().copied().chain([("HOME", home_path)]));
        if !file.is_empty() {
            let values: Vec<_> = file
                .iter()
                .map(|(key, value)| (*key, Some(value.to_string())))
                .collect();
            update_managed_dotenv_file(&env.data_dir_env_path(), &values).expect("write");
        }
        let env = env.reloaded().expect("read");
        cx.update(|cx| {
            pigeon_ui::register_ui(cx).expect("register UI");
            cx.set_global(env.clone());
        });
        let mailbox = Mailbox::open();
        let backend = mailbox.backend(cx);
        let (settings, cx) = open_settings(backend.clone(), SettingsTab::Advanced, cx);
        let editor = settings.read_with(&cx, |it, _| it.advanced().expect("the tab").clone());
        Self {
            env,
            backend,
            settings,
            editor,
            cx,
            _home: home,
            _mailbox: mailbox,
        }
    }

    fn text(&self, key: ManagedEnvKey) -> String {
        self.editor.read_with(&self.cx, |editor, cx| {
            editor
                .field(key)
                .expect("a field")
                .read(cx)
                .text()
                .to_string()
        })
    }

    fn enter(&mut self, key: ManagedEnvKey, text: &str) {
        click(&mut self.cx, key.env_name());
        self.cx.simulate_keystrokes("secondary-a backspace");
        self.cx.simulate_input(text);
    }

    fn save(&mut self) {
        click(&mut self.cx, "advanced-save");
    }

    fn problem(&self) -> Option<String> {
        self.editor
            .read_with(&self.cx, |editor, _| editor.problem().map(Into::into))
    }

    fn status(&self) -> String {
        self.editor
            .read_with(&self.cx, |editor, cx| editor.status(cx).to_string())
    }

    fn file(&self) -> String {
        std::fs::read_to_string(self.env.data_dir_env_path()).unwrap_or_default()
    }
}

/// Every key that a test can type into.
fn text_keys() -> impl Iterator<Item = ManagedEnvKey> {
    let keys = ManagedEnvKey::ALL.into_iter();
    keys.filter(|key| *key != ManagedEnvKey::MemoryVault)
}

#[gpui::test]
fn a_build_never_shows_its_own_oauth_clients(cx: &mut TestAppContext) {
    let mut tab = Tab::open(&[], &[], cx);
    for key in text_keys() {
        assert_eq!(tab.text(key), "", "{key:?}");
        if let Some(built_in) = key.compiled_default() {
            assert!(!key.placeholder().contains(built_in));
        }
    }
    for id in [
        ManagedEnvKey::GoogleClientId,
        ManagedEnvKey::MicrosoftClientId,
    ] {
        let is_built_in = id.compiled_default().is_some();
        let name = id.env_name();
        assert_eq!(
            shows(&mut tab.cx, &format!("{name}-built-in-client")),
            is_built_in
        );
        assert_eq!(
            shows(&mut tab.cx, &format!("{name}-no-client")),
            !is_built_in
        );
        assert!(!shows(&mut tab.cx, &format!("{name}-reset")));
    }
}

/// The file of someone who set both names shows each value once.
#[gpui::test]
fn a_google_client_has_one_row_for_each_value(cx: &mut TestAppContext) {
    let mut tab = Tab::open(
        &[],
        &[
            (ManagedEnvKey::GoogleClientId, "new-id"),
            (ManagedEnvKey::GoogleClientSecret, "new-secret"),
        ],
        cx,
    );
    let file = tab.file()
        + "PIGEON_GOOGLE_CALENDAR_CLIENT_ID=old-id\n\
           PIGEON_GOOGLE_CALENDAR_CLIENT_SECRET=old-secret\n";
    std::fs::write(tab.env.data_dir_env_path(), file).expect("write");
    let editor = tab.editor.clone();
    tab.cx.update(|window, cx| {
        editor.update(cx, |editor, cx| editor.reload(window, cx));
    });
    assert_eq!(tab.text(ManagedEnvKey::GoogleClientId), "new-id");
    assert_eq!(tab.text(ManagedEnvKey::GoogleClientSecret), "new-secret");
    let labels = ManagedEnvKey::ALL.map(ManagedEnvKey::label);
    let about_google = labels.iter().filter(|label| label.contains("Google"));
    assert_eq!(about_google.count(), 2);

    tab.enter(ManagedEnvKey::RustLog, "debug");
    tab.save();
    assert!(tab.file().contains("new-id") && tab.file().contains("new-secret"));
    assert!(!tab.file().contains("CALENDAR"), "{}", tab.file());
}

#[gpui::test]
fn a_saved_secret_cannot_be_copied(cx: &mut TestAppContext) {
    let mut tab = Tab::open(
        &[],
        &[
            (ManagedEnvKey::GoogleClientId, "google-id"),
            (ManagedEnvKey::GoogleClientSecret, "google-secret"),
            (ManagedEnvKey::MicrosoftClientSecret, "microsoft-secret"),
        ],
        cx,
    );
    tab.cx
        .write_to_clipboard(ClipboardItem::new_string("untouched".to_string()));
    for key in text_keys().filter(|key| key.is_secret()) {
        assert!(!tab.text(key).is_empty(), "{key:?}");
        click(&mut tab.cx, key.env_name());
        tab.cx
            .simulate_keystrokes("secondary-a secondary-c secondary-x");
        let copied = tab.cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("untouched"), "{key:?}");
    }
}

#[gpui::test]
fn the_shell_wins_over_the_file_and_the_tab_says_so(cx: &mut TestAppContext) {
    let mut tab = Tab::open(
        &[
            ("TZ", "UTC"),
            ("PIGEON_MICROSOFT_CLIENT_SECRET", "from-shell"),
        ],
        &[(ManagedEnvKey::TimeZone, "Asia/Seoul")],
        cx,
    );
    assert_eq!(tab.text(ManagedEnvKey::TimeZone), "Asia/Seoul");
    assert_eq!(tab.text(ManagedEnvKey::MicrosoftClientSecret), "");
    for key in ManagedEnvKey::ALL {
        let is_from_shell = matches!(
            key,
            ManagedEnvKey::TimeZone | ManagedEnvKey::MicrosoftClientSecret
        );
        let badge = format!("{}-overridden", key.env_name());
        assert_eq!(shows(&mut tab.cx, &badge), is_from_shell, "{key:?}");
    }
    let badge = tab.cx.debug_bounds("TZ-overridden").expect("the badge");
    let field = tab.cx.debug_bounds("TZ").expect("the field");
    assert!(badge.right() <= field.left(), "they do not overlap");

    tab.enter(ManagedEnvKey::TimeZone, "Europe/Paris");
    tab.save();
    assert!(tab.file().contains("Europe/Paris"));
    assert_eq!(tab.status(), "Saved", "a restart would change nothing");
}

#[gpui::test]
fn a_client_of_the_user_is_saved_privately_and_used_at_once(cx: &mut TestAppContext) {
    let mut tab = Tab::open(&[], &[], cx);
    let built_in = ManagedEnvKey::MicrosoftClientId
        .compiled_default()
        .is_some();
    assert_eq!(tab.backend.microsoft_sign_in_configured(), built_in);

    tab.enter(ManagedEnvKey::MicrosoftClientId, "my-client");
    tab.enter(ManagedEnvKey::MicrosoftClientSecret, "my-secret");
    assert_eq!(tab.file(), "", "nothing is saved while typing");
    tab.save();
    assert!(tab.file().contains("my-client") && tab.file().contains("my-secret"));
    let file = std::fs::metadata(tab.env.data_dir_env_path());
    let permissions = file.expect("the file").permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(permissions.mode() & 0o777, 0o600);
    }
    #[cfg(not(unix))]
    assert!(!permissions.readonly());
    assert!(tab.backend.microsoft_sign_in_configured());
    assert_eq!(tab.status(), "Saved");

    click(&mut tab.cx, "PIGEON_MICROSOFT_CLIENT_ID-reset");
    tab.save();
    assert!(tab.problem().is_some(), "the secret would be left alone");
    click(&mut tab.cx, "PIGEON_MICROSOFT_CLIENT_SECRET-reset");
    tab.cx.simulate_keystrokes("enter");
    assert_eq!(tab.problem(), None);
    assert_eq!(tab.file(), "");
    assert_eq!(tab.backend.microsoft_sign_in_configured(), built_in);
}

#[gpui::test]
fn what_cannot_work_is_explained_and_not_saved(cx: &mut TestAppContext) {
    for (key, wrong, right) in [
        (ManagedEnvKey::TimeZone, "Mars/Base", "Asia/Seoul"),
        (
            ManagedEnvKey::UpdateFeedUrl,
            "http://example.com",
            "https://example.com/feed.json",
        ),
        (ManagedEnvKey::DataDir, "Mail", "~/Mail"),
    ] {
        let mut tab = Tab::open(&[], &[], cx);
        tab.enter(key, wrong);
        tab.save();
        let problem = tab.problem().expect("a problem");
        assert!(problem.starts_with(key.label()), "{problem}");
        assert!(shows(&mut tab.cx, "advanced-field-problem"));
        assert_eq!(tab.file(), "");
        assert_eq!(tab.text(key), wrong, "it can be corrected");

        tab.enter(key, right);
        assert_eq!(tab.problem(), None);
        tab.save();
        assert!(tab.file().contains(key.env_name()));
        assert!(tab.status().contains("Restart Pigeon"), "{}", tab.status());
        tab.cx.update(|window, _| window.remove_window());
    }
}

#[gpui::test]
fn changes_can_be_discarded_and_survive_another_tab(cx: &mut TestAppContext) {
    let mut tab = Tab::open(&[], &[(ManagedEnvKey::RustLog, "info")], cx);
    click(&mut tab.cx, "PIGEON_MEMORY_VAULT");
    tab.enter(ManagedEnvKey::RustLog, "debug");
    click(&mut tab.cx, "tab-General");
    assert!(!shows(&mut tab.cx, "advanced-actions"));
    click(&mut tab.cx, "tab-Advanced");
    assert_eq!(tab.text(ManagedEnvKey::RustLog), "debug");
    click(&mut tab.cx, "advanced-discard");
    assert_eq!(tab.text(ManagedEnvKey::RustLog), "info");
    assert!(
        !tab.editor
            .read_with(&tab.cx, |editor, cx| editor.has_edits(cx))
    );

    click(&mut tab.cx, "PIGEON_MEMORY_VAULT");
    tab.save();
    assert!(tab.env.reloaded().expect("read").keeps_secrets_in_memory());
}

/// The bar with the Save button stays, however small the window or the theme.
#[gpui::test]
fn the_form_fits_and_its_actions_stay_in_view(cx: &mut TestAppContext) {
    let mut tab = Tab::open(&[("PIGEON_DATA_DIR", "/tmp/a/long/way/to/mail")], &[], cx);
    for appearance in [
        ThemePreference::Light,
        ThemePreference::Dark,
        ThemePreference::TrueBlack,
    ] {
        prefer(&mut tab.cx, |it| it.appearance = appearance);
        tab.cx.simulate_resize(size(px(920.0), px(680.0)));
        assert!(shows(&mut tab.cx, "PIGEON_DATA_DIR"));
        let body = tab.cx.debug_bounds("settings-body").expect("the form");
        let actions = tab.cx.debug_bounds("advanced-actions").expect("the bar");
        assert_eq!(actions.top(), body.bottom());
        assert_eq!(actions.bottom(), px(680.0));
        for key in text_keys() {
            if let Some(field) = tab.cx.debug_bounds(key.env_name()) {
                assert!(field.right() < body.right(), "{key:?}");
            }
        }
    }
    let settings = tab.settings.clone();
    tab.cx
        .update(|window, cx| settings.focus_handle(cx).focus(window, cx));
    tab.cx.simulate_keystrokes("secondary-1");
    assert_eq!(
        tab.settings.read_with(&tab.cx, |it, _| it.tab()),
        SettingsTab::General
    );
}

#[gpui::test]
fn the_demo_has_no_settings_file_to_edit(cx: &mut TestAppContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let (settings, mut cx) = open_settings(backend, SettingsTab::Advanced, cx);
    assert!(!shows(&mut cx, "tab-Advanced"));
    assert_eq!(
        settings.read_with(&cx, |it, _| it.tab()),
        SettingsTab::General
    );
}

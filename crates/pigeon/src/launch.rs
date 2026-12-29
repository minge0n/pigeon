use std::rc::Rc;
use std::sync::Arc;

use chrono::Utc;
use gpui::{App, Global, prelude::*};
use noon::ThemePreference;
use pigeon_connector::coordinator::CoordinatorConfig;
use pigeon_store::schema::DATABASE_FILE_NAME;
use pigeon_store::{
    CredentialVault, MemoryCredentialVault, PimStore, StoreConfig, StoreError,
    open_native_credential_vault,
};
use pigeon_ui::alert_window::{show_keychain_failure, show_store_failure};
use pigeon_ui::lifecycle::{PowerChange, guard_quit, on_power_change, track_power_focus};
use pigeon_ui::notifications::NotificationManager;
use pigeon_ui::sqlite_backend::{GoogleServices, MicrosoftServices};
use pigeon_ui::updater_ui::start_updater;
use pigeon_ui::webview::WindowWebViewRegistry;
use pigeon_ui::windows::open_recovery_window;
use pigeon_ui::{
    LaunchOptions, MailUiBackend, PigeonEnv, Preferences, SqliteMailUiBackend, StartupFailure,
    ThreadListDensity, TokioRuntime, activate_app, open_launch_window,
};

use crate::macos_events::{SleepWakeObserver, SystemPowerEvent, is_low_power_mode};

/// Nothing is ever saved under this name. Reading it tells whether the Keychain answers at all.
const KEYCHAIN_PROBE_KEY: &str = "keychain-probe";

/// Opens the system credential vault. It fails when credentials cannot be accessed right now.
pub fn open_system_vault() -> Result<Arc<dyn CredentialVault>, StoreError> {
    let vault = open_native_credential_vault()?;
    vault.get_password(KEYCHAIN_PROBE_KEY)?;
    Ok(vault)
}

/// The mailbox of the user, before any account talks to its servers.
struct LiveMailbox {
    backend: SqliteMailUiBackend,
    coordinator_config: CoordinatorConfig,
}

impl LiveMailbox {
    fn open(
        env: &PigeonEnv,
        vault: Arc<dyn CredentialVault>,
        tokio_handle: tokio::runtime::Handle,
    ) -> Result<Self, StoreError> {
        let data_dir = env.data_dir();
        let config = StoreConfig::new(data_dir.join(DATABASE_FILE_NAME), data_dir.join("blobs"));
        let store = PimStore::open(config, vault)?;

        if let Err(err) = store.recover_outbox_on_startup(Utc::now()) {
            tracing::warn!(error = %err, "startup outbox recovery returned error");
        }

        let primary_cal_tz = store
            .list_calendars(None)
            .ok()
            .and_then(|cals| cals.into_iter().find(|c| c.is_primary))
            .map(|c| c.timezone_iana);
        let coordinator_config = CoordinatorConfig {
            display_tz: env.display_timezone(primary_cal_tz.as_deref()),
            ..CoordinatorConfig::default()
        };
        let mut backend = SqliteMailUiBackend::new(store, tokio_handle)
            .with_google_services(GoogleServices::from_env(env))
            .with_microsoft_services(MicrosoftServices::from_env(env));
        if let Some(tz) = env.configured_timezone() {
            backend = backend.with_display_timezone(tz);
        }

        let hook_backend = backend.clone();
        let hook_config = coordinator_config.clone();
        let backend = backend.with_imap_caldav_hook(Arc::new(move |account, _req| {
            let handle =
                hook_backend.spawn_saved_imap_caldav_coordinator(account, hook_config.clone())?;
            hook_backend.tokio_handle().spawn(async move {
                let _ = handle.sync_now().await;
            });
            Ok(())
        }));
        Ok(Self {
            backend,
            coordinator_config,
        })
    }

    /// Connects every account. Its first changes, such as snoozed mail that comes back, need
    /// someone who listens by then.
    fn start_accounts(&self) {
        for account in self.backend.accounts() {
            let started = self
                .backend
                .spawn_saved_imap_caldav_coordinator(&account, self.coordinator_config.clone());
            match started {
                Ok(handle) => {
                    self.backend.tokio_handle().spawn(async move {
                        let _ = handle.sync_now().await;
                    });
                }
                Err(err) => {
                    tracing::warn!(account_id = %account.id, error = %err, "could not start an account");
                    self.backend.require_sign_in(account.id, err.message());
                }
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PreferenceFlags {
    pub appearance: Option<ThemePreference>,
    pub ultra_dense: bool,
}

impl PreferenceFlags {
    pub fn apply(&self, cx: &mut App) {
        Preferences::override_for_session(cx, |preferences| {
            if let Some(appearance) = self.appearance {
                preferences.appearance = appearance;
            }
            if self.ultra_dense {
                preferences.density = ThreadListDensity::UltraDense;
            }
        });
    }
}

/// Makes `env` the environment of this run, with the preferences in its data folder.
pub fn use_env(env: &PigeonEnv, flags: &PreferenceFlags, cx: &mut App) {
    Preferences::load_from(env.data_dir(), cx);
    cx.set_global(env.clone());
    flags.apply(cx);
}

struct AppSleepWakeObserver(#[allow(dead_code)] SleepWakeObserver);
impl Global for AppSleepWakeObserver {}

fn forward_power_events(cx: &mut App) {
    let sleep_observer = SleepWakeObserver::start(16);
    let events = sleep_observer.receiver();
    cx.set_global(AppSleepWakeObserver(sleep_observer));
    cx.spawn(async move |cx| {
        while let Ok(event) = events.recv().await {
            let change = match event {
                SystemPowerEvent::WillSleep => PowerChange::WillSleep,
                SystemPowerEvent::DidWake => PowerChange::DidWake,
                SystemPowerEvent::PowerModeChanged => {
                    PowerChange::LowPowerMode(is_low_power_mode())
                }
            };
            cx.update(|cx| on_power_change(change, cx));
        }
    })
    .detach();
}

/// Everything a launch was asked to do, for as long as an alert or the recovery window holds it up.
#[derive(Clone)]
pub struct Launch {
    pub env: PigeonEnv,
    pub options: LaunchOptions,
    pub preference_flags: PreferenceFlags,
    pub system_vault: fn() -> Result<Arc<dyn CredentialVault>, StoreError>,
}

impl Launch {
    /// Opens the mailbox, or says why it cannot be opened.
    pub fn start(&self, cx: &mut App) {
        match self.open_mailbox(cx) {
            Ok(mailbox) => self.run(&mailbox, cx),
            Err(failure) => self.report(failure, cx),
        }
    }

    fn open_mailbox(&self, cx: &App) -> Result<LiveMailbox, StartupFailure> {
        let vault = match self.env.keeps_secrets_in_memory() {
            true => Ok(Arc::new(MemoryCredentialVault::new()) as Arc<dyn CredentialVault>),
            false => (self.system_vault)(),
        };
        let vault = vault.map_err(|err| StartupFailure::CredentialVault(Rc::new(err)))?;
        self.open_mailbox_with(vault, cx)
    }

    fn open_mailbox_with(
        &self,
        vault: Arc<dyn CredentialVault>,
        cx: &App,
    ) -> Result<LiveMailbox, StartupFailure> {
        LiveMailbox::open(&self.env, vault, cx.global::<TokioRuntime>().handle())
            .map_err(|err| StartupFailure::MailStore(Rc::new(err)))
    }

    fn run(&self, mailbox: &LiveMailbox, cx: &mut App) {
        let backend: Arc<dyn MailUiBackend> = Arc::new(mailbox.backend.clone());
        start_updater(&self.env, backend.clone(), cx);
        self.open_app(backend, cx);
        mailbox.start_accounts();
    }

    fn report(&self, failure: StartupFailure, cx: &mut App) {
        tracing::error!(reason = %failure.detail(), "{}", failure.title());
        if self.options.force_settings_on_startup_failure {
            self.open_recovery(failure, cx);
            return;
        }
        let launch = self.clone();
        let shown = failure.clone();
        let open_settings = move |cx: &mut App| launch.open_recovery(shown.clone(), cx);
        match &failure {
            StartupFailure::CredentialVault(err) => {
                let launch = self.clone();
                let go_on = move |cx: &mut App| match launch
                    .open_mailbox_with(Arc::new(MemoryCredentialVault::new()), cx)
                {
                    Ok(mailbox) => launch.run(&mailbox, cx),
                    Err(failure) => launch.report(failure, cx),
                };
                show_keychain_failure(err, go_on, open_settings, cx).detach_and_log_err(cx);
            }
            StartupFailure::MailStore(err) => {
                show_store_failure(err, self.env.data_dir(), open_settings, cx)
                    .detach_and_log_err(cx);
            }
        }
    }

    fn open_recovery(&self, failure: StartupFailure, cx: &mut App) {
        let launch = self.clone();
        let retry = Rc::new(move |env: PigeonEnv, cx: &mut App| {
            let launch = Self {
                env,
                ..launch.clone()
            };
            let mailbox = launch.open_mailbox(cx)?;
            use_env(&launch.env, &launch.preference_flags, cx);
            launch.run(&mailbox, cx);
            Ok(())
        });
        open_recovery_window(self.env.clone(), failure, retry, cx).detach_and_log_err(cx);
    }

    pub fn open_app(&self, backend: Arc<dyn MailUiBackend>, cx: &mut App) {
        if let Some(proxy) = backend.image_proxy() {
            WindowWebViewRegistry::configure_image_proxy(proxy, cx);
        }
        track_power_focus(backend.clone(), is_low_power_mode(), cx);
        forward_power_events(cx);
        guard_quit(backend.clone(), Rc::new(|cx| cx.quit()), cx);
        NotificationManager::start(backend.clone(), cx);

        activate_app(cx);
        open_launch_window(backend, self.options.clone(), cx).detach_and_log_err(cx);
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use gpui::{Modifiers, TestAppContext, VisualTestContext, WindowHandle, px, size};
    use pigeon_core::model::{
        Account, AccountId, AccountSettings, CalendarCapabilities, ProviderCapabilities,
        ProviderKind, SyncCursor,
    };
    use pigeon_ui::alert_window::AlertWindow;
    use pigeon_ui::{
        BackgroundQa, ManagedEnvKey, PigeonWorkspace, RecoveryWindow, SettingsTab, SettingsWindow,
        register_ui,
    };
    use tempfile::TempDir;

    use super::*;

    fn locked_keychain() -> Result<Arc<dyn CredentialVault>, StoreError> {
        Err(StoreError::Keychain("the login keychain is locked".into()))
    }

    fn open_keychain() -> Result<Arc<dyn CredentialVault>, StoreError> {
        Ok(Arc::new(MemoryCredentialVault::new()))
    }

    fn fill_mailbox(folder: &Path) {
        let config = StoreConfig::new(folder.join(DATABASE_FILE_NAME), folder.join("blobs"));
        let vault = open_keychain().expect("a vault");
        let store = PimStore::open(config, vault).expect("a new mailbox");
        store
            .upsert_account(&Account {
                id: AccountId::new_v7(),
                provider: ProviderKind::ImapSmtpCalDav,
                primary_email: "me@example.com".to_string(),
                display_name: String::new(),
                accent_color_hex: 0x3b82f6,
                mail_sync_cursor: SyncCursor::None,
                mail_capabilities: ProviderCapabilities::imap_smtp_default(),
                cal_capabilities: CalendarCapabilities::caldav_default(),
                settings: AccountSettings::default(),
                created_at: Utc::now(),
            })
            .expect("add an account");
    }

    fn damage_mailbox(folder: &Path) {
        std::fs::create_dir_all(folder).expect("mkdir");
        let junk = b"not a database".repeat(512);
        std::fs::write(folder.join(DATABASE_FILE_NAME), junk).expect("damage the mailbox");
    }

    /// A Mac with a home folder of its own.
    struct TestMac {
        home: TempDir,
        env: PigeonEnv,
    }

    impl TestMac {
        fn new(cx: &mut TestAppContext) -> Self {
            let home = TempDir::new().expect("tempdir");
            let env = PigeonEnv::from_pairs([("HOME", home.path().to_str().expect("a path"))]);
            cx.executor().allow_parking();
            cx.update(|cx| {
                register_ui(cx).expect("register UI");
                cx.set_global(BackgroundQa);
            });
            Self { home, env }
        }

        fn folder(&self, name: &str) -> PathBuf {
            self.home.path().join(name)
        }

        fn launch(
            &self,
            system_vault: fn() -> Result<Arc<dyn CredentialVault>, StoreError>,
            settings: Option<SettingsTab>,
            cx: &mut TestAppContext,
        ) {
            let launch = Launch {
                env: self.env.clone(),
                options: LaunchOptions {
                    open_settings: settings,
                    force_settings_on_startup_failure: settings.is_some(),
                    ..LaunchOptions::default()
                },
                preference_flags: PreferenceFlags::default(),
                system_vault,
            };
            cx.update(|cx| {
                use_env(&launch.env, &launch.preference_flags, cx);
                launch.start(cx);
            });
        }
    }

    fn window<T: 'static>(cx: &mut TestAppContext) -> Option<WindowHandle<T>> {
        cx.run_until_parked();
        let windows = cx.update(|cx| cx.windows());
        windows.into_iter().find_map(|window| window.downcast())
    }

    fn click<T: 'static>(control: &'static str, cx: &mut TestAppContext) {
        let window = window::<T>(cx).expect("the window is open");
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.simulate_resize(size(px(720.0), px(1600.0)));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let control = cx.debug_bounds(control).expect(control);
        cx.simulate_click(control.center(), Modifiers::none());
        cx.run_until_parked();
    }

    fn type_folder(folder: &Path, cx: &mut TestAppContext) {
        let window = window::<RecoveryWindow>(cx).expect("the recovery window");
        window
            .update(cx, |recovery, window, cx| {
                let editor = recovery.editor().read(cx);
                let field = editor
                    .field(ManagedEnvKey::DataDir)
                    .expect("a field")
                    .clone();
                let folder = folder.to_string_lossy().into_owned();
                field.update(cx, |field, cx| field.set_text(folder, window, cx));
            })
            .expect("type");
    }

    fn failure(cx: &mut TestAppContext) -> StartupFailure {
        let window = window::<RecoveryWindow>(cx).expect("the recovery window");
        window
            .read_with(cx, |recovery, _| recovery.failure().clone())
            .expect("read")
    }

    #[gpui::test]
    fn a_locked_keychain_is_worked_around_from_settings(cx: &mut TestAppContext) {
        let mac = TestMac::new(cx);
        fill_mailbox(&mac.env.data_dir());
        mac.launch(locked_keychain, Some(SettingsTab::Advanced), cx);
        assert!(window::<AlertWindow>(cx).is_none(), "no dead end");
        assert!(matches!(failure(cx), StartupFailure::CredentialVault(_)));

        click::<RecoveryWindow>("recovery-retry", cx);
        assert!(window::<PigeonWorkspace>(cx).is_none(), "still locked");
        assert!(window::<RecoveryWindow>(cx).is_some());

        click::<RecoveryWindow>("PIGEON_MEMORY_VAULT", cx);
        click::<RecoveryWindow>("recovery-retry", cx);
        assert!(window::<PigeonWorkspace>(cx).is_some());
        assert!(window::<RecoveryWindow>(cx).is_none());
        let settings = window::<SettingsWindow>(cx).expect("the tab that was asked for");
        let tab = settings.read_with(cx, |settings, _| settings.tab());
        assert_eq!(tab.expect("read"), SettingsTab::Advanced);
        let next = mac.env.reloaded().expect("read the files");
        assert!(next.keeps_secrets_in_memory(), "the next launch works too");
    }

    #[gpui::test]
    fn a_damaged_mailbox_leads_from_its_alert_to_another_folder(cx: &mut TestAppContext) {
        let mac = TestMac::new(cx);
        damage_mailbox(&mac.env.data_dir());
        let (damaged_too, healthy) = (mac.folder("damaged"), mac.folder("healthy"));
        damage_mailbox(&damaged_too);
        fill_mailbox(&healthy);
        mac.launch(open_keychain, None, cx);
        click::<AlertWindow>("alert-button-1", cx);
        assert!(window::<AlertWindow>(cx).is_none());
        assert!(matches!(failure(cx), StartupFailure::MailStore(_)));

        type_folder(&damaged_too, cx);
        click::<RecoveryWindow>("recovery-retry", cx);
        assert!(matches!(failure(cx), StartupFailure::MailStore(_)));
        assert!(window::<PigeonWorkspace>(cx).is_none());

        type_folder(&healthy, cx);
        click::<RecoveryWindow>("recovery-retry", cx);
        assert!(window::<PigeonWorkspace>(cx).is_some());
        assert!(window::<RecoveryWindow>(cx).is_none());
        assert!(
            window::<SettingsWindow>(cx).is_none(),
            "nobody asked for it"
        );
        let used = cx.update(|cx| cx.global::<PigeonEnv>().data_dir());
        assert_eq!(used, healthy, "preferences and files follow the mailbox");
    }

    #[gpui::test]
    fn a_locked_keychain_leads_from_its_alert_to_the_same_settings(cx: &mut TestAppContext) {
        let mac = TestMac::new(cx);
        fill_mailbox(&mac.env.data_dir());
        mac.launch(locked_keychain, None, cx);
        click::<AlertWindow>("alert-button-1", cx);
        click::<RecoveryWindow>("PIGEON_MEMORY_VAULT", cx);
        click::<RecoveryWindow>("recovery-retry", cx);
        assert!(window::<PigeonWorkspace>(cx).is_some());
        assert!(window::<RecoveryWindow>(cx).is_none());
    }
}

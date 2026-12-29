#![deny(unsafe_code)]

#[cfg(target_os = "macos")]
mod desktop;
pub mod macos_events;
mod notifications;
mod quicklook;

use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use gpui::{App, Global, prelude::*};
use gpui_platform::application;
use noon::ThemePreference;
use pigeon_connector::coordinator::CoordinatorConfig;
use pigeon_core::app_identity::ACTIVE_BUNDLE_ID;
use pigeon_core::model::SyncState;
use pigeon_store::schema::{DATABASE_FILE_NAME, SCHEMA_VERSION};
use pigeon_store::{
    CredentialVault, MemoryCredentialVault, PimStore, StoreConfig, StoreError,
    open_native_credential_vault,
};
use pigeon_ui::actions::ShowAbout;
use pigeon_ui::alert_window::{show_keychain_failure, show_store_failure};
use pigeon_ui::env_file::{DOTENV_FILE_NAME, EnvValueSource};
use pigeon_ui::external_urls::receive_external_urls;
use pigeon_ui::lifecycle::{PowerChange, guard_quit, on_power_change, track_power_focus};
use pigeon_ui::notifications::{NotificationHost, NotificationManager};
use pigeon_ui::sqlite_backend::{GoogleServices, MicrosoftServices};
use pigeon_ui::updater_ui::{running_version, start_updater};
use pigeon_ui::webview::WindowWebViewRegistry;
use pigeon_ui::{
    BackgroundQa, ConnectionVerifier, InMemoryDemoBackend, LaunchOptions, MailUiBackend, PigeonEnv,
    PigeonWorkspace, Preferences, QuickLookHost, ScreenshotQa, SettingsTab, SqliteMailUiBackend,
    ThreadListDensity, TokioRuntime, WorkspaceMode, activate_app, open_launch_window, register_ui,
    simulate_sign_in,
};
use tracing_subscriber::EnvFilter;

#[cfg(target_os = "macos")]
use crate::desktop::{MacOsDesktop, reopen_requests};
use crate::macos_events::{
    SleepWakeObserver, SystemPowerEvent, is_low_power_mode, show_about_panel,
    system_prefers_reduced_motion,
};
use crate::notifications::MacOsNotificationSink;
use crate::quicklook::MacOsQuickLookPresenter;

#[cfg(target_os = "macos")]
use pigeon_ui::{DesktopHost, reopen_main_window};

const COMPILED_VERSION: &str = match option_env!("PIGEON_BUILD_VERSION") {
    Some(version) if !version.is_empty() => version,
    _ => env!("CARGO_PKG_VERSION"),
};

const fn push_bytes(buf: &mut [u8; 128], mut idx: usize, src: &[u8]) -> usize {
    let mut i = 0;
    while i < src.len() && idx < buf.len() {
        buf[idx] = src[i];
        idx += 1;
        i += 1;
    }
    idx
}

const fn push_u32_decimal(buf: &mut [u8; 128], idx: usize, mut value: u32) -> usize {
    let mut digits = [0u8; 10];
    let mut len = 0;
    if value == 0 {
        digits[0] = b'0';
        len = 1;
    } else {
        while value > 0 {
            digits[len] = b'0' + (value % 10) as u8;
            value /= 10;
            len += 1;
        }
    }
    let mut out_idx = idx;
    while len > 0 && out_idx < buf.len() {
        len -= 1;
        buf[out_idx] = digits[len];
        out_idx += 1;
    }
    out_idx
}

const fn build_embedded_release_metadata() -> [u8; 128] {
    let mut buf = [0u8; 128];
    let mut idx = 0;
    idx = push_bytes(&mut buf, idx, b"PIGEON_RELEASE_META_V1\0version=");
    idx = push_bytes(&mut buf, idx, COMPILED_VERSION.as_bytes());
    idx = push_bytes(&mut buf, idx, b"\0max_schema_version=");
    idx = push_u32_decimal(&mut buf, idx, SCHEMA_VERSION as u32);
    let _ = push_bytes(&mut buf, idx, b"\0");
    buf
}

#[used]
static EMBEDDED_RELEASE_METADATA: [u8; 128] = build_embedded_release_metadata();

fn init_tracing(env: &PigeonEnv) {
    let filter = env
        .get("RUST_LOG")
        .and_then(|directives| EnvFilter::try_new(directives).ok())
        .unwrap_or_else(|| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

/// Finder-launched apps never see shell exports, so `./.env` and managed `.env` files fill in
/// any key the process environment lacks.
fn load_pigeon_env() -> PigeonEnv {
    let mut env = PigeonEnv::from_process();
    let working_dir_env = Path::new(DOTENV_FILE_NAME);
    if let Err(err) = env.merge_file_with_source(working_dir_env, EnvValueSource::WorkingDirDotEnv)
    {
        eprintln!(
            "pigeon: could not read {}: {err}",
            working_dir_env.display()
        );
    }
    if let Err(err) = env.migrate_data_dir() {
        eprintln!(
            "pigeon: keeping data in {}: {err}",
            env.data_dir().display()
        );
    }
    if let Err(err) = env.merge_managed_files() {
        eprintln!(
            "pigeon: could not read managed {}: {err}",
            env.data_dir_env_path().display()
        );
    }
    let config_dir_env = env.config_dir_env_path();
    if config_dir_env != env.data_dir_env_path()
        && config_dir_env != env.default_data_dir_env_path()
        && let Err(err) = env.merge_file(&config_dir_env)
    {
        eprintln!("pigeon: could not read {}: {err}", config_dir_env.display());
    }
    env
}

fn current_bundle_identifier() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        objc2_foundation::NSBundle::mainBundle()
            .bundleIdentifier()
            .map(|id| id.to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Nothing is ever saved under this name. Reading it tells whether the Keychain answers at all.
const KEYCHAIN_PROBE_KEY: &str = "keychain-probe";

fn open_credential_vault(env: &PigeonEnv) -> Result<Arc<dyn CredentialVault>, StoreError> {
    if env.keeps_secrets_in_memory() {
        return Ok(Arc::new(MemoryCredentialVault::new()));
    }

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

const DEMO_SIGN_IN_TIME: Duration = Duration::from_millis(1800);

fn open_demo_backend(
    needs_sign_in: bool,
    tokio_handle: tokio::runtime::Handle,
) -> Arc<dyn MailUiBackend> {
    let verifier: ConnectionVerifier = Arc::new(move |req| {
        let wait = tokio_handle.spawn(tokio::time::sleep(DEMO_SIGN_IN_TIME));
        Box::pin(async move {
            let _ = wait.await;
            simulate_sign_in(&req)
        })
    });
    let backend = InMemoryDemoBackend::seeded().with_connection_verifier(verifier);
    if needs_sign_in && let Some(account) = backend.accounts().first() {
        backend.set_sync_state(
            account.id,
            SyncState::AuthRequired {
                reason: "Invalid credentials (Failure)".to_string(),
            },
        );
    }
    Arc::new(backend)
}

struct AppSleepWakeObserver(#[allow(dead_code)] SleepWakeObserver);
impl Global for AppSleepWakeObserver {}

#[derive(Debug, Default)]
struct PreferenceFlags {
    appearance: Option<ThemePreference>,
    ultra_dense: bool,
}

fn parse_flags(args: &[String]) -> (LaunchOptions, PreferenceFlags) {
    let mut options = LaunchOptions::default();
    let mut preferences = PreferenceFlags::default();
    let mut args = args.iter().skip(1);
    while let Some(arg) = args.next() {
        let (flag, inline_value) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (arg.as_str(), None),
        };
        match flag {
            "--light" => preferences.appearance = Some(ThemePreference::Light),
            "--dark" => preferences.appearance = Some(ThemePreference::Dark),
            "--true-black" => preferences.appearance = Some(ThemePreference::TrueBlack),
            "--ultra-dense" => preferences.ultra_dense = true,
            "--onboarding" => options.force_onboarding = true,
            "--open-composer" => options.open_composer = true,
            "--open-palette" => options.open_palette = true,
            "--settings" | "--open-settings" => {
                options.force_settings_on_startup_failure = true;
                match inline_value.map(str::to_ascii_lowercase).as_deref() {
                    Some("advanced") => {
                        options.open_settings = Some(SettingsTab::General);
                        options.open_settings_advanced = true;
                    }
                    Some("accounts") => {
                        options.open_settings = Some(SettingsTab::Accounts);
                        options.open_settings_advanced = false;
                    }
                    Some("mail") => {
                        options.open_settings = Some(SettingsTab::Mail);
                        options.open_settings_advanced = false;
                    }
                    Some("calendar") => {
                        options.open_settings = Some(SettingsTab::Calendar);
                        options.open_settings_advanced = false;
                    }
                    Some("notifications") => {
                        options.open_settings = Some(SettingsTab::Notifications);
                        options.open_settings_advanced = false;
                    }
                    Some("signatures") => {
                        options.open_settings = Some(SettingsTab::Signatures);
                        options.open_settings_advanced = false;
                    }
                    Some("privacy") => {
                        options.open_settings = Some(SettingsTab::Privacy);
                        options.open_settings_advanced = false;
                    }
                    Some("shortcuts") => {
                        options.open_settings = Some(SettingsTab::Shortcuts);
                        options.open_settings_advanced = false;
                    }
                    Some("developer") => {
                        options.open_settings = Some(SettingsTab::Developer);
                        options.open_settings_advanced = false;
                    }
                    Some("ai") => {
                        options.open_settings = Some(SettingsTab::Ai);
                        options.open_settings_advanced = false;
                    }
                    _ => {
                        options.open_settings = Some(SettingsTab::General);
                        options.open_settings_advanced = false;
                    }
                }
            }
            "--open-account-modal" => options.open_settings = Some(SettingsTab::Accounts),
            "--open-my-day" => options.open_my_day = true,
            "--select-invite" => options.select_invite = true,
            "--html-view" => options.open_html_view = true,
            "--show-toast" => options.show_toast = true,
            "--initial-view" => {
                let value = inline_value.or_else(|| args.next().map(String::as_str));
                match value.map(str::to_ascii_lowercase).as_deref() {
                    Some("calendar") => options.initial_mode = WorkspaceMode::Calendar,
                    Some("mail") => options.initial_mode = WorkspaceMode::Mail,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    (options, preferences)
}

fn apply_preferences(env: &PigeonEnv, flags: &PreferenceFlags, is_demo: bool, cx: &mut App) {
    if is_demo {
        if let Some(data_dir) = env.chosen_data_dir() {
            Preferences::load_from(data_dir, cx);
        }
    } else {
        Preferences::load_from(env.data_dir(), cx);
        cx.set_global(env.clone());
    }
    Preferences::override_for_session(cx, |preferences| {
        if let Some(appearance) = flags.appearance {
            preferences.appearance = appearance;
        }
        if flags.ultra_dense {
            preferences.density = ThreadListDensity::UltraDense;
        }
    });
}

fn follow_system_reduced_motion(cx: &mut App) {
    cx.set_reduce_motion(system_prefers_reduced_motion());
    cx.observe_new(|_: &mut PigeonWorkspace, window, cx| {
        if let Some(window) = window {
            cx.observe_window_activation(window, |_, _, cx| {
                cx.set_reduce_motion(system_prefers_reduced_motion());
            })
            .detach();
        }
    })
    .detach();
}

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

/// Lets a click on a notification leave the main window alone.
#[cfg(target_os = "macos")]
fn follow_desktop(cx: &mut App) {
    let Some(main_thread) = objc2::MainThreadMarker::new() else {
        return;
    };
    DesktopHost::configure(Rc::new(MacOsDesktop::watch(main_thread)), cx);
    let requests = reopen_requests(main_thread);
    cx.spawn(async move |cx| {
        while requests.recv().await.is_ok() {
            cx.update(reopen_main_window);
        }
    })
    .detach();
}

/// Everything a launch was asked to do, for as long as an alert may hold it up.
#[derive(Clone)]
struct Launch {
    env: PigeonEnv,
    options: LaunchOptions,
}

impl Launch {
    /// Opens the mailbox, or says why it cannot be opened.
    fn start(&self, cx: &mut App) {
        match open_credential_vault(&self.env) {
            Ok(vault) => self.open_mailbox(vault, cx),
            Err(err) => {
                tracing::error!(error = %err, "system credential vault unavailable");
                let launch = self.clone();
                let go_on = move |cx: &mut App| {
                    launch.open_mailbox(Arc::new(MemoryCredentialVault::new()), cx)
                };
                show_keychain_failure(&err, go_on, cx).detach_and_log_err(cx);
            }
        }
    }

    fn open_mailbox(&self, vault: Arc<dyn CredentialVault>, cx: &mut App) {
        let tokio_handle = cx.global::<TokioRuntime>().handle();
        match LiveMailbox::open(&self.env, vault, tokio_handle) {
            Ok(mailbox) => {
                let backend: Arc<dyn MailUiBackend> = Arc::new(mailbox.backend.clone());
                start_updater(&self.env, backend.clone(), cx);
                self.open_app(backend, cx);
                mailbox.start_accounts();
            }
            Err(err) => {
                tracing::error!(error = %err, "failed opening persistent SQLite mail store");
                show_store_failure(&err, self.env.data_dir(), cx).detach_and_log_err(cx);
            }
        }
    }

    fn open_app(&self, backend: Arc<dyn MailUiBackend>, cx: &mut App) {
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

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args
        .iter()
        .any(|arg| arg == "--version" || arg == "--verify-bundle")
    {
        let version = match running_version(&PigeonEnv::from_process()) {
            Ok(version) => version,
            Err(err) => {
                eprintln!("pigeon: {err}");
                std::process::exit(1);
            }
        };
        let bundle_id = current_bundle_identifier();
        let _ = std::hint::black_box(&EMBEDDED_RELEASE_METADATA);
        println!("Pigeon {version}");
        println!("bundle_id = {bundle_id:?}");
        println!("data_identity = {ACTIVE_BUNDLE_ID:?}");
        println!("max_schema_version = {SCHEMA_VERSION}");
        return;
    }

    let env = load_pigeon_env();
    init_tracing(&env);
    let is_demo = args.iter().any(|arg| arg == "--demo");
    let demo_needs_sign_in = args.iter().any(|arg| arg == "--demo-sign-in-required");
    let runs_background_qa =
        env.runs_background_qa() || args.iter().any(|arg| arg == "--qa-background");
    let takes_qa_screenshots = env.takes_qa_screenshots();
    let (launch_options, preference_flags) = parse_flags(&args);

    let app = application().with_assets(noon::NoonAssetSource);
    let (opened_urls, external_urls) = async_channel::unbounded();
    app.on_open_urls(move |urls| {
        let _ = opened_urls.try_send(urls);
    });
    app.run(move |cx: &mut App| {
        if let Err(err) = register_ui(cx) {
            tracing::error!(error = %err, "failed to initialize Pigeon UI runtime");
            cx.quit();
            return;
        }
        if runs_background_qa {
            cx.set_global(BackgroundQa);
        }
        if takes_qa_screenshots {
            cx.set_global(ScreenshotQa);
        }
        cx.on_action(|_: &ShowAbout, _| show_about_panel());
        apply_preferences(&env, &preference_flags, is_demo, cx);
        follow_system_reduced_motion(cx);
        QuickLookHost::configure(Arc::new(MacOsQuickLookPresenter::new()), cx);

        let notifications = if is_demo {
            MacOsNotificationSink::badge_only()
        } else {
            MacOsNotificationSink::new()
        };
        NotificationHost::configure(Arc::new(notifications), cx);
        #[cfg(target_os = "macos")]
        if !runs_background_qa {
            follow_desktop(cx);
        }

        let launch = Launch {
            env,
            options: launch_options,
        };
        if is_demo {
            let tokio_handle = cx.global::<TokioRuntime>().handle();
            launch.open_app(open_demo_backend(demo_needs_sign_in, tokio_handle), cx);
        } else {
            launch.start(cx);
        }
        receive_external_urls(external_urls, cx);
    });
}

#[cfg(test)]
mod tests {
    use pigeon_ui::SettingsTab;

    use super::*;

    #[test]
    fn embedded_release_metadata_encodes_version_and_schema() {
        let expected = format!(
            "PIGEON_RELEASE_META_V1\0version={COMPILED_VERSION}\0max_schema_version={SCHEMA_VERSION}\0"
        );
        assert!(EMBEDDED_RELEASE_METADATA.starts_with(expected.as_bytes()));
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parse_flags_supports_settings_aliases_advanced_and_startup_failure_recovery_flag() {
        let (default_opts, _) = parse_flags(&args(&["pigeon"]));
        assert_eq!(default_opts.open_settings, None);
        assert!(!default_opts.open_settings_advanced);
        assert!(!default_opts.force_settings_on_startup_failure);

        let (bare, _) = parse_flags(&args(&["pigeon", "--settings"]));
        assert_eq!(bare.open_settings, Some(SettingsTab::General));
        assert!(!bare.open_settings_advanced);
        assert!(bare.force_settings_on_startup_failure);

        let (advanced, _) = parse_flags(&args(&["pigeon", "--settings=advanced"]));
        assert_eq!(advanced.open_settings, Some(SettingsTab::General));
        assert!(advanced.open_settings_advanced);
        assert!(advanced.force_settings_on_startup_failure);

        let (open_advanced, _) = parse_flags(&args(&["pigeon", "--open-settings=ADVANCED"]));
        assert_eq!(open_advanced.open_settings, Some(SettingsTab::General));
        assert!(open_advanced.open_settings_advanced);
        assert!(open_advanced.force_settings_on_startup_failure);

        let (accounts, _) = parse_flags(&args(&["pigeon", "--settings=accounts"]));
        assert_eq!(accounts.open_settings, Some(SettingsTab::Accounts));
        assert!(!accounts.open_settings_advanced);
        assert!(accounts.force_settings_on_startup_failure);

        let (ai, _) = parse_flags(&args(&["pigeon", "--open-settings=ai"]));
        assert_eq!(ai.open_settings, Some(SettingsTab::Ai));
        assert!(!ai.open_settings_advanced);
        assert!(ai.force_settings_on_startup_failure);
    }
}

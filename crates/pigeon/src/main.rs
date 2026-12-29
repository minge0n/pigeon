#![deny(unsafe_code)]
// Windows opens a console for every other program.
#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

#[cfg(target_os = "macos")]
mod desktop;
mod launch;
pub mod macos_events;
mod notifications;
mod quicklook;

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::App;
use gpui_platform::application;
use noon::ThemePreference;
use pigeon_core::app_identity::ACTIVE_BUNDLE_ID;
use pigeon_core::model::SyncState;
use pigeon_store::schema::SCHEMA_VERSION;
use pigeon_ui::actions::ShowAbout;
use pigeon_ui::env_file::{DOTENV_FILE_NAME, EnvValueSource};
use pigeon_ui::external_urls::receive_external_urls;
use pigeon_ui::notifications::NotificationHost;
use pigeon_ui::updater_ui::running_version;
use pigeon_ui::{
    BackgroundQa, ConnectionVerifier, InMemoryDemoBackend, LaunchOptions, MailUiBackend, PigeonEnv,
    PigeonWorkspace, Preferences, QuickLookHost, ScreenshotQa, SettingsTab, TokioRuntime,
    WorkspaceMode, register_ui, simulate_sign_in,
};
use tracing_subscriber::EnvFilter;

#[cfg(target_os = "macos")]
use crate::desktop::{MacOsDesktop, reopen_requests};
use crate::launch::{
    DataDirLock, DataDirLockOutcome, Launch, PreferenceFlags, enqueue_activate_ipc,
    enqueue_mailto_ipc, open_system_vault, use_env,
};
use crate::macos_events::{show_about_panel, system_prefers_reduced_motion};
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

fn build_tracing_filter(rust_log: Option<&str>) -> EnvFilter {
    let mut filter = rust_log
        .and_then(|directives| EnvFilter::try_new(directives).ok())
        .unwrap_or_else(|| EnvFilter::new("info"));
    // Never let RUST_LOG=trace dump raw IMAP/SMTP/HTTP wire bytes containing passwords or tokens.
    for clamped in [
        "imap_next=warn",
        "imap_codec=warn",
        "lettre=warn",
        "hyper=info",
        "hyper_util=info",
        "h2=info",
        "reqwest=info",
    ] {
        if let Ok(directive) = clamped.parse() {
            filter = filter.add_directive(directive);
        }
    }
    filter
}

fn init_tracing(env: &PigeonEnv) {
    let filter = build_tracing_filter(env.get("RUST_LOG"));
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

fn settings_tab_named(name: &str) -> Option<SettingsTab> {
    Some(match name.to_ascii_lowercase().as_str() {
        "general" => SettingsTab::General,
        "accounts" => SettingsTab::Accounts,
        "mail" => SettingsTab::Mail,
        "calendar" => SettingsTab::Calendar,
        "notifications" => SettingsTab::Notifications,
        "signatures" => SettingsTab::Signatures,
        "privacy" => SettingsTab::Privacy,
        "shortcuts" => SettingsTab::Shortcuts,
        "developer" => SettingsTab::Developer,
        "ai" => SettingsTab::Ai,
        "advanced" => SettingsTab::Advanced,
        _ => return None,
    })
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
                let tab = inline_value.and_then(settings_tab_named);
                options.open_settings = Some(tab.unwrap_or_default());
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
    let cli_mailto_urls: Vec<String> = args
        .iter()
        .skip(1)
        .filter(|arg| {
            arg.get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("mailto:"))
        })
        .cloned()
        .collect();

    let preacquired_lock = if is_demo {
        None
    } else {
        let data_dir = env.data_dir();
        match DataDirLock::try_acquire(&data_dir) {
            Ok(DataDirLockOutcome::Acquired(lock)) => Some(lock),
            Ok(DataDirLockOutcome::AlreadyHeld) => {
                if !cli_mailto_urls.is_empty() {
                    if let Err(err) = enqueue_mailto_ipc(&data_dir, &cli_mailto_urls) {
                        eprintln!(
                            "pigeon: failed forwarding mailto URL to running instance: {err}"
                        );
                        std::process::exit(1);
                    }
                    return;
                }
                let _ = enqueue_activate_ipc(&data_dir);
                eprintln!(
                    "Pigeon is already running for {}. Activated the existing instance.",
                    data_dir.display()
                );
                return;
            }
            Err(err) => {
                tracing::warn!(
                    data_dir = %data_dir.display(),
                    error = %err,
                    "failed pre-acquiring data directory lock before UI launch"
                );
                None
            }
        }
    };

    let app = application().with_assets(noon::NoonAssetSource);
    let (opened_urls, external_urls) = async_channel::unbounded();
    if !cli_mailto_urls.is_empty() {
        let _ = opened_urls.try_send(cli_mailto_urls);
    }
    let callback_urls = opened_urls.clone();
    app.on_open_urls(move |urls| {
        let _ = callback_urls.try_send(urls);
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
        if is_demo {
            if let Some(data_dir) = env.chosen_data_dir() {
                Preferences::load_from(data_dir, cx);
            }
            preference_flags.apply(cx);
        } else {
            use_env(&env, &preference_flags, cx);
        }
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
            preference_flags,
            system_vault: open_system_vault,
            preacquired_lock: Rc::new(RefCell::new(preacquired_lock)),
            opened_urls: Some(opened_urls.clone()),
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

    #[test]
    fn a_settings_flag_opens_its_tab_and_asks_for_recovery() {
        for (flag, tab) in [
            (None, None),
            (Some("--settings"), Some(SettingsTab::General)),
            (Some("--settings=advanced"), Some(SettingsTab::Advanced)),
            (
                Some("--open-settings=ADVANCED"),
                Some(SettingsTab::Advanced),
            ),
            (Some("--settings=accounts"), Some(SettingsTab::Accounts)),
            (Some("--open-settings=ai"), Some(SettingsTab::Ai)),
            (Some("--settings=unknown"), Some(SettingsTab::General)),
        ] {
            let args = std::iter::once("pigeon").chain(flag);
            let args: Vec<String> = args.map(str::to_string).collect();
            let (options, _) = parse_flags(&args);
            assert_eq!(options.open_settings, tab, "{flag:?}");
            assert_eq!(options.force_settings_on_startup_failure, flag.is_some());
        }
    }
}

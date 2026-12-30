use std::cell::RefCell;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use gpui::{App, Global, prelude::*};
use noon::ThemePreference;
use pigeon_connector::coordinator::{CoordinatorConfig, sync_all_accounts};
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
    BackgroundQa, LaunchOptions, MailUiBackend, PigeonEnv, Preferences, SqliteMailUiBackend,
    StartupFailure, ThreadListDensity, TokioRuntime, activate_app, open_launch_window,
};

use crate::macos_events::{SleepWakeObserver, SystemPowerEvent, is_low_power_mode};

/// Nothing is ever saved under this name. Reading it tells whether the Keychain answers at all.
const KEYCHAIN_PROBE_KEY: &str = "keychain-probe";
const DATA_DIR_LOCK_FILE_NAME: &str = "pigeon.lock";
const IPC_MAILTO_DIR_NAME: &str = "ipc-mailto";
const IPC_POLL_INTERVAL: Duration = Duration::from_millis(500);
static IPC_SEQ: AtomicU64 = AtomicU64::new(0);

pub struct DataDirLock {
    data_dir: PathBuf,
    _file: File,
}

pub enum DataDirLockOutcome {
    Acquired(DataDirLock),
    AlreadyHeld,
}

impl DataDirLock {
    pub fn try_acquire(data_dir: &Path) -> std::io::Result<DataDirLockOutcome> {
        ensure_private_dir(data_dir)?;
        let lock_path = data_dir.join(DATA_DIR_LOCK_FILE_NAME);
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true);

        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0);
        }

        let file = match options.open(&lock_path) {
            Ok(file) => file,
            #[cfg(windows)]
            Err(err)
                if err.raw_os_error() == Some(32)
                    || err.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                return Ok(DataDirLockOutcome::AlreadyHeld);
            }
            Err(err) => return Err(err),
        };

        match file.try_lock() {
            Ok(()) => Ok(DataDirLockOutcome::Acquired(Self {
                data_dir: data_dir.to_path_buf(),
                _file: file,
            })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(DataDirLockOutcome::AlreadyHeld),
            Err(std::fs::TryLockError::Error(err)) => Err(err),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_ipc_message(data_dir: &Path, suffix: &str, body: &[u8]) -> std::io::Result<()> {
    let dir = data_dir.join(IPC_MAILTO_DIR_NAME);
    ensure_private_dir(&dir)?;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = IPC_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(".tmp-{nanos}-{pid}-{seq}"));
    let final_path = dir.join(format!("{nanos:032}-{pid}-{seq}.{suffix}"));

    let write_res = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path)?;
        file.write_all(body)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

pub fn enqueue_mailto_ipc(data_dir: &Path, urls: &[String]) -> std::io::Result<()> {
    let payload = urls
        .iter()
        .map(|u| u.trim())
        .filter(|u| !u.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if payload.is_empty() {
        return Ok(());
    }
    write_ipc_message(data_dir, "mailto", payload.as_bytes())
}

pub fn enqueue_activate_ipc(data_dir: &Path) -> std::io::Result<()> {
    write_ipc_message(data_dir, "activate", b"activate\n")
}

pub fn drain_ipc_mailto_dir(data_dir: &Path) -> (Vec<String>, bool) {
    let dir = data_dir.join(IPC_MAILTO_DIR_NAME);
    let Ok(read_dir) = fs::read_dir(&dir) else {
        return (Vec::new(), false);
    };
    let mut entries: Vec<PathBuf> = read_dir
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| !name.starts_with('.'))
        })
        .collect();
    entries.sort();

    let mut urls = Vec::new();
    let mut activate = false;
    for path in entries {
        let ext = path.extension().and_then(|e| e.to_str());
        match ext {
            Some("mailto") => {
                if let Ok(content) = fs::read_to_string(&path) {
                    for line in content.lines() {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            urls.push(trimmed.to_string());
                        }
                    }
                }
                let _ = fs::remove_file(&path);
            }
            Some("activate") => {
                activate = true;
                let _ = fs::remove_file(&path);
            }
            _ => {}
        }
    }
    (urls, activate)
}

struct ActiveDataDirLock(#[allow(dead_code)] DataDirLock);
impl Global for ActiveDataDirLock {}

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
    lock: DataDirLock,
}

impl LiveMailbox {
    fn open(
        env: &PigeonEnv,
        vault: Arc<dyn CredentialVault>,
        tokio_handle: tokio::runtime::Handle,
        preacquired_lock: Option<DataDirLock>,
    ) -> Result<Self, StoreError> {
        let data_dir = env.data_dir();
        let lock = match preacquired_lock {
            Some(lock) if lock.data_dir() == data_dir.as_path() => lock,
            _ => match DataDirLock::try_acquire(&data_dir)? {
                DataDirLockOutcome::Acquired(lock) => lock,
                DataDirLockOutcome::AlreadyHeld => {
                    return Err(StoreError::Io(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        format!(
                            "Another Pigeon instance is already using {}.",
                            data_dir.display()
                        ),
                    )));
                }
            },
        };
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
            lock,
        })
    }

    /// Connects every account. Its first changes, such as snoozed mail that comes back, need
    /// someone who listens by then.
    #[allow(dead_code)]
    fn start_accounts(&self) {
        start_saved_accounts(&self.backend, &self.coordinator_config);
    }
}

fn start_saved_accounts(backend: &SqliteMailUiBackend, coordinator_config: &CoordinatorConfig) {
    let mut handles = Vec::new();
    for account in backend.accounts() {
        let started =
            backend.spawn_saved_imap_caldav_coordinator(&account, coordinator_config.clone());
        match started {
            Ok(handle) => handles.push(handle),
            Err(err) => {
                tracing::warn!(account_id = %account.id, error = %err, "could not start an account");
                backend.require_sign_in(account.id, err.message());
            }
        }
    }
    if !handles.is_empty() {
        backend.tokio_handle().spawn(async move {
            sync_all_accounts(&handles).await;
        });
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
    pub preacquired_lock: Rc<RefCell<Option<DataDirLock>>>,
    pub opened_urls: Option<async_channel::Sender<Vec<String>>>,
}

impl Launch {
    /// Opens the mailbox, or says why it cannot be opened.
    pub fn start(&self, cx: &mut App) {
        match self.open_mailbox(cx) {
            Ok(mailbox) => self.run(mailbox, cx),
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
        let existing_lock = self.preacquired_lock.borrow_mut().take();
        match LiveMailbox::open(
            &self.env,
            vault,
            cx.global::<TokioRuntime>().handle(),
            existing_lock,
        ) {
            Ok(mailbox) => Ok(mailbox),
            Err(err) => Err(StartupFailure::MailStore(Rc::new(err))),
        }
    }

    fn run(&self, mailbox: LiveMailbox, cx: &mut App) {
        let LiveMailbox {
            backend,
            coordinator_config,
            lock,
        } = mailbox;
        let data_dir = lock.data_dir().to_path_buf();
        cx.set_global(ActiveDataDirLock(lock));
        if let Some(url_tx) = self.opened_urls.clone() {
            spawn_ipc_mailto_watcher(data_dir, url_tx, cx);
        }
        let ui_backend: Arc<dyn MailUiBackend> = Arc::new(backend.clone());
        start_updater(&self.env, ui_backend.clone(), cx);
        self.open_app(ui_backend, cx);
        start_saved_accounts(&backend, &coordinator_config);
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
                    Ok(mailbox) => launch.run(mailbox, cx),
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
            launch.run(mailbox, cx);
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

fn spawn_ipc_mailto_watcher(
    data_dir: PathBuf,
    opened_urls: async_channel::Sender<Vec<String>>,
    cx: &mut App,
) {
    cx.spawn(async move |cx| {
        loop {
            let dir = data_dir.clone();
            let (urls, should_activate) = cx
                .background_executor()
                .spawn(async move { drain_ipc_mailto_dir(&dir) })
                .await;
            if !urls.is_empty() {
                let _ = opened_urls.try_send(urls);
            }
            if should_activate {
                cx.update(|cx| {
                    if !cx.has_global::<BackgroundQa>() {
                        activate_app(cx);
                    }
                });
            }
            cx.background_executor().timer(IPC_POLL_INTERVAL).await;
        }
    })
    .detach();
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
                preacquired_lock: Rc::new(RefCell::new(None)),
                opened_urls: None,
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

    #[test]
    fn exclusive_data_dir_lock_blocks_second_instance_and_ipc_forwards_mailto() {
        let dir = TempDir::new().expect("tempdir");
        let DataDirLockOutcome::Acquired(first) =
            DataDirLock::try_acquire(dir.path()).expect("first acquire")
        else {
            panic!("first acquire must succeed");
        };
        assert!(
            matches!(
                DataDirLock::try_acquire(dir.path()).expect("second acquire"),
                DataDirLockOutcome::AlreadyHeld
            ),
            "second acquire on same data_dir must report AlreadyHeld"
        );

        enqueue_mailto_ipc(dir.path(), &["mailto:alice@example.com?subject=Hi".into()])
            .expect("enqueue mailto");
        enqueue_activate_ipc(dir.path()).expect("enqueue activate");
        let (urls, should_activate) = drain_ipc_mailto_dir(dir.path());
        assert_eq!(urls, vec!["mailto:alice@example.com?subject=Hi"]);
        assert!(should_activate);
        let (urls_after, activate_after) = drain_ipc_mailto_dir(dir.path());
        assert!(urls_after.is_empty());
        assert!(!activate_after);

        drop(first);
        assert!(
            matches!(
                DataDirLock::try_acquire(dir.path()).expect("reacquire after drop"),
                DataDirLockOutcome::Acquired(_)
            ),
            "lock must be released once dropped"
        );
    }
}

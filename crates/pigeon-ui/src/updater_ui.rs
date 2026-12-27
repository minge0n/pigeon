use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, Global, SharedString, Subscription, Task, Window,
};
use gpui::{div, prelude::*, px};
use noon::utils::disclosure::DisclosureState;
use noon::{
    Badge, BadgeTone, Button, ButtonSize, FontWeight, Icon, IconButton, IconName, MotionDuration,
    MotionExt, NoonAppExt, ProgressBar, ProgressSize, Radius, Segment, SegmentedControl,
    SegmentedSize, SettingRow, Switch, TypeScale,
};
use pigeon_core::app_identity::TRUSTED_BUNDLE_IDS;
use pigeon_store::schema::{DATABASE_FILE_NAME, SCHEMA_VERSION, schema_version_on_disk};
use pigeon_updater::{
    AppBundle, AvailableUpdate, DownloadProgress, IncompatibleMailbox, InstallBlocker,
    MacOsVersion, RELEASES_PAGE_URL, StagedUpdate, UpdateChannel, UpdateCheck, UpdateError,
    Updater, UpdaterConfig, relaunch_installed_app, resolve_current_version,
};
use regex::Regex;
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::actions::CheckForUpdates;
use crate::bridge::{BridgeError, MailUiBackend, TokioBridge};
use crate::env_file::PigeonEnv;
use crate::lifecycle::request_quit;
use crate::preferences::{PreferenceStore, Preferences};
use crate::settings::SettingsTab;
use crate::windows::show_settings;

pub const UPDATE_FEED_URL_KEY: &str = "PIGEON_UPDATE_FEED_URL";
pub const ALPHA_UPDATE_FEED_URL_KEY: &str = "PIGEON_ALPHA_UPDATE_FEED_URL";
pub const CURRENT_VERSION_KEY: &str = "PIGEON_CURRENT_VERSION";
pub const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(15);
pub const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const UPDATE_SETTINGS_FILE_NAME: &str = "updates.json";

/// Starts the updated app. It must wait until this process has quit.
pub type RelaunchHook = Arc<dyn Fn(&AppBundle) -> Result<(), UpdateError>>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct UpdateSettings {
    auto_check_updates: bool,
    last_checked_at: Option<DateTime<Utc>>,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            auto_check_updates: true,
            last_checked_at: None,
        }
    }
}

#[derive(Debug)]
pub enum UpdateStatus {
    Idle,
    Checking,
    UpToDate,
    NeedsNewerMacOs {
        version: Version,
        minimum: MacOsVersion,
    },
    IncompatibleMailbox(IncompatibleMailbox),
    Available(AvailableUpdate),
    Downloading {
        update: AvailableUpdate,
        progress: DownloadProgress,
    },
    Ready {
        update: AvailableUpdate,
        staged: StagedUpdate,
    },
    Installing(AvailableUpdate),
    Failed {
        message: SharedString,
        /// The update to try again. A failed check has none.
        update: Option<AvailableUpdate>,
    },
}

impl UpdateStatus {
    fn update(&self) -> Option<&AvailableUpdate> {
        match self {
            Self::Available(update)
            | Self::Downloading { update, .. }
            | Self::Ready { update, .. }
            | Self::Installing(update) => Some(update),
            Self::Failed { update, .. } => update.as_ref(),
            Self::Idle
            | Self::Checking
            | Self::UpToDate
            | Self::NeedsNewerMacOs { .. }
            | Self::IncompatibleMailbox(_) => None,
        }
    }

    /// A check must not throw away a download, a verified update, or an install.
    fn allows_check(&self) -> bool {
        !matches!(
            self,
            Self::Checking | Self::Downloading { .. } | Self::Ready { .. } | Self::Installing(_)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckOrigin {
    User,
    Schedule,
}

struct ActiveUpdater(Entity<UpdaterController>);

impl Global for ActiveUpdater {}

/// Owns the update of the running app: when to check, what was found, and how far it got.
pub struct UpdaterController {
    updater: Result<Arc<Updater>, UpdateError>,
    relaunch: RelaunchHook,
    settings: UpdateSettings,
    settings_file: PathBuf,
    status: UpdateStatus,
    /// The channel that `status` is about. `None` before the first check.
    channel: Option<UpdateChannel>,
    release_notes: DisclosureState,
    is_banner_hidden: bool,
    /// Set when the user already agreed to restart.
    installs_when_ready: bool,
    operation: Option<Task<()>>,
    _schedule: Option<Task<()>>,
    _preferences: Option<Subscription>,
}

fn running_bundle() -> Result<AppBundle, InstallBlocker> {
    let executable = std::env::current_exe().map_err(|_| InstallBlocker::NotBundled)?;
    AppBundle::containing(&executable)
}

pub fn running_version(env: &PigeonEnv) -> Result<Version, UpdateError> {
    resolve_current_version(env.get(CURRENT_VERSION_KEY), running_bundle().ok().as_ref())
}

fn updater_for_running_app(env: &PigeonEnv) -> Result<Updater, UpdateError> {
    let bundle = running_bundle()?;
    let database = env.data_dir().join(DATABASE_FILE_NAME);
    let mailbox_schema_version = schema_version_on_disk(&database).unwrap_or_else(|err| {
        tracing::warn!(error = %err, "assuming that the mailbox has the schema of this build");
        SCHEMA_VERSION
    });
    let mut config = UpdaterConfig::from_bundle(
        &bundle,
        env.get(CURRENT_VERSION_KEY),
        mailbox_schema_version,
        TRUSTED_BUNDLE_IDS,
    )?;
    if let Some(feed_url) = env.get(UPDATE_FEED_URL_KEY) {
        config.stable_feed_url = feed_url.to_string();
    }
    if let Some(feed_url) = env.get(ALPHA_UPDATE_FEED_URL_KEY) {
        config.alpha_feed_url = feed_url.to_string();
    }
    Updater::new(config, bundle)
}

/// Turns on updates for the running app. Demo mode does not call this, so there the update views
/// render nothing and `Check for Updates…` is unavailable.
pub fn start_updater(env: &PigeonEnv, backend: Arc<dyn MailUiBackend>, cx: &mut App) {
    let updater = updater_for_running_app(env);
    if let Err(err) = &updater {
        tracing::info!(reason = %err, "this copy of Pigeon does not update itself");
    }
    UpdaterController::new(updater, env.data_dir(), Arc::new(relaunch_installed_app))
        .register(backend, cx);
}

fn read_settings(file: &Path) -> io::Result<UpdateSettings> {
    match std::fs::read(file) {
        Ok(json) => serde_json::from_slice(&json).map_err(io::Error::other),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(UpdateSettings::default()),
        Err(err) => Err(err),
    }
}

fn write_settings(file: &Path, settings: &UpdateSettings) -> io::Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let draft = file.with_extension("json.tmp");
    std::fs::write(&draft, serde_json::to_vec_pretty(settings)?)?;
    std::fs::rename(&draft, file)
}

impl UpdaterController {
    pub fn new(
        updater: Result<Updater, UpdateError>,
        data_dir: PathBuf,
        relaunch: RelaunchHook,
    ) -> Self {
        let settings_file = data_dir.join(UPDATE_SETTINGS_FILE_NAME);
        let settings = read_settings(&settings_file).unwrap_or_else(|err| {
            tracing::warn!(error = %err, "ignoring unreadable update settings");
            UpdateSettings::default()
        });
        Self {
            updater: updater.map(Arc::new),
            relaunch,
            settings,
            settings_file,
            status: UpdateStatus::Idle,
            channel: None,
            release_notes: DisclosureState::default(),
            is_banner_hidden: false,
            installs_when_ready: false,
            operation: None,
            _schedule: None,
            _preferences: None,
        }
    }

    /// Makes this the app's updater, handles [`CheckForUpdates`], and starts the regular checks.
    pub fn register(self, backend: Arc<dyn MailUiBackend>, cx: &mut App) -> Entity<Self> {
        let controller = cx.new(|cx| {
            let mut controller = self;
            if let Ok(updater) = &controller.updater {
                let updater = updater.clone();
                cx.background_executor()
                    .spawn(async move {
                        if let Err(err) = updater.remove_leftovers() {
                            tracing::warn!(error = %err, "could not clean up an earlier update");
                        }
                    })
                    .detach();
                controller._schedule = Some(Self::check_regularly(cx));
                controller.channel = Some(controller.chosen_channel(cx));
                controller._preferences =
                    Some(cx.observe_global::<PreferenceStore>(Self::on_preferences_change));
            }
            controller
        });
        cx.set_global(ActiveUpdater(controller.clone()));

        let handler = controller.clone();
        cx.on_action(move |_: &CheckForUpdates, cx| {
            show_settings(backend.clone(), SettingsTab::General, cx);
            handler.update(cx, |controller, cx| controller.check_now(cx));
        });
        controller
    }

    pub fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<ActiveUpdater>()
            .map(|active| active.0.clone())
    }

    fn check_regularly(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut wait = STARTUP_CHECK_DELAY;
            loop {
                cx.background_executor().timer(wait).await;
                let checked = this.update(cx, |this, cx| {
                    if this.settings.auto_check_updates {
                        this.check(CheckOrigin::Schedule, cx);
                    }
                });
                if checked.is_err() {
                    return;
                }
                wait = CHECK_INTERVAL;
            }
        })
    }

    /// The channel the user chose, or the one this build came from.
    pub fn chosen_channel(&self, cx: &App) -> UpdateChannel {
        match &self.updater {
            Ok(updater) => chosen_channel(updater.current_version(), cx),
            Err(_) => UpdateChannel::Stable,
        }
    }

    pub fn choose_channel(channel: UpdateChannel, cx: &mut App) {
        Preferences::update(cx, |preferences| preferences.update_channel = Some(channel));
    }

    /// A new channel makes what the old one offered worthless, except an install that has begun.
    fn on_preferences_change(&mut self, cx: &mut Context<Self>) {
        let chosen = self.chosen_channel(cx);
        if self.channel == Some(chosen) || matches!(self.status, UpdateStatus::Installing(_)) {
            return;
        }
        self.channel = Some(chosen);
        self.operation = None;
        self.set_status(UpdateStatus::Idle, cx);
        self.check_now(cx);
    }

    pub fn status(&self) -> &UpdateStatus {
        &self.status
    }

    /// The version of the running app. A copy without an updater names the version it was compiled
    /// as.
    fn current_version(&self) -> String {
        match &self.updater {
            Ok(updater) => updater.current_version().to_string(),
            Err(_) => env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    pub fn is_prerelease(&self) -> bool {
        Version::parse(&self.current_version()).is_ok_and(|version| !version.pre.is_empty())
    }

    pub fn auto_check_updates(&self) -> bool {
        self.settings.auto_check_updates
    }

    pub fn last_checked_at(&self) -> Option<DateTime<Utc>> {
        self.settings.last_checked_at
    }

    pub fn set_auto_check_updates(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.auto_check_updates = enabled;
        self.save_settings();
        cx.notify();
    }

    fn save_settings(&self) {
        if let Err(err) = write_settings(&self.settings_file, &self.settings) {
            tracing::warn!(error = %err, "could not save update settings");
        }
    }

    pub fn hide_banner(&mut self, cx: &mut Context<Self>) {
        self.is_banner_hidden = true;
        cx.notify();
    }

    fn set_status(&mut self, status: UpdateStatus, cx: &mut Context<Self>) {
        self.status = status;
        cx.notify();
    }

    pub fn check_now(&mut self, cx: &mut Context<Self>) {
        self.check(CheckOrigin::User, cx);
    }

    fn check(&mut self, origin: CheckOrigin, cx: &mut Context<Self>) {
        let Ok(updater) = &self.updater else {
            return;
        };
        if !self.status.allows_check() {
            return;
        }
        let updater = updater.clone();
        let channel = chosen_channel(updater.current_version(), cx);
        self.channel = Some(channel);
        let check = TokioBridge::spawn(cx, async move { updater.check(channel).await });
        self.operation = Some(cx.spawn(async move |this, cx| {
            let result = flatten_bridge(check.await);
            this.update(cx, |this, cx| this.finish_check(origin, result, cx))
                .ok();
        }));
        if origin == CheckOrigin::User {
            self.set_status(UpdateStatus::Checking, cx);
        }
    }

    fn finish_check(
        &mut self,
        origin: CheckOrigin,
        result: Result<UpdateCheck, UpdateError>,
        cx: &mut Context<Self>,
    ) {
        let found = match result {
            Ok(found) => found,
            Err(err) => {
                tracing::warn!(error = %err, ?origin, "update check failed");
                if origin == CheckOrigin::User {
                    let message = failure_message(&err).into();
                    let status = UpdateStatus::Failed {
                        message,
                        update: None,
                    };
                    self.set_status(status, cx);
                }
                return;
            }
        };
        self.settings.last_checked_at = Some(Utc::now());
        self.save_settings();
        let status = match found {
            UpdateCheck::UpToDate => UpdateStatus::UpToDate,
            UpdateCheck::NeedsNewerMacOs { version, minimum } => {
                UpdateStatus::NeedsNewerMacOs { version, minimum }
            }
            UpdateCheck::IncompatibleMailbox(reason) => UpdateStatus::IncompatibleMailbox(reason),
            UpdateCheck::Available(update) => {
                let is_known = self
                    .status
                    .update()
                    .is_some_and(|known| known.version == update.version);
                if !is_known {
                    self.is_banner_hidden = false;
                }
                UpdateStatus::Available(update)
            }
        };
        self.set_status(status, cx);
    }

    /// Downloads, verifies, and installs the Stable release in one go, then restarts into it.
    pub fn switch_to_stable(&mut self, cx: &mut Context<Self>) {
        self.download_and_stage(cx);
        self.installs_when_ready = matches!(self.status, UpdateStatus::Downloading { .. });
    }

    /// Downloads and verifies the update on offer. The running app does not change yet.
    pub fn download_and_stage(&mut self, cx: &mut Context<Self>) {
        self.installs_when_ready = false;
        let update = match &self.status {
            UpdateStatus::Available(update)
            | UpdateStatus::Failed {
                update: Some(update),
                ..
            } => update.clone(),
            _ => return,
        };
        let Ok(updater) = &self.updater else {
            return;
        };

        let start = DownloadProgress {
            downloaded_bytes: 0,
            total_bytes: update.size_bytes(),
        };
        let (progress_tx, mut progress_rx) = tokio::sync::watch::channel(start);
        let updater = updater.clone();
        let wanted = update.clone();
        let stage = TokioBridge::spawn(cx, async move {
            updater
                .download_and_stage(&wanted, |progress| {
                    progress_tx.send_replace(progress);
                })
                .await
        });
        self.operation = Some(cx.spawn(async move |this, cx| {
            while progress_rx.changed().await.is_ok() {
                let progress = *progress_rx.borrow_and_update();
                let shown = this.update(cx, |this, cx| this.show_progress(progress, cx));
                if shown.is_err() {
                    return;
                }
            }
            let staged = flatten_bridge(stage.await);
            this.update(cx, |this, cx| this.finish_staging(staged, cx))
                .ok();
        }));
        self.set_status(
            UpdateStatus::Downloading {
                update,
                progress: start,
            },
            cx,
        );
    }

    fn show_progress(&mut self, latest: DownloadProgress, cx: &mut Context<Self>) {
        let UpdateStatus::Downloading { progress, .. } = &mut self.status else {
            return;
        };
        let is_visible_step = percent(*progress) != percent(latest)
            || progress.is_downloaded() != latest.is_downloaded();
        *progress = latest;
        if is_visible_step {
            cx.notify();
        }
    }

    fn finish_staging(
        &mut self,
        staged: Result<StagedUpdate, UpdateError>,
        cx: &mut Context<Self>,
    ) {
        let Some(update) = self.status.update().cloned() else {
            return;
        };
        match staged {
            Ok(staged) => {
                self.is_banner_hidden = false;
                self.set_status(UpdateStatus::Ready { update, staged }, cx);
                if std::mem::take(&mut self.installs_when_ready) {
                    self.apply_and_restart(cx);
                }
            }
            Err(UpdateError::ArchiveWithdrawn) => {
                tracing::info!(version = %update.version, "a newer release replaced the archive");
                self.set_status(UpdateStatus::Idle, cx);
                self.check_now(cx);
            }
            Err(err) => self.fail_update(update, &err, cx),
        }
    }

    fn fail_update(&mut self, update: AvailableUpdate, err: &UpdateError, cx: &mut Context<Self>) {
        tracing::error!(error = %err, version = %update.version, "update failed");
        self.is_banner_hidden = false;
        self.set_status(
            UpdateStatus::Failed {
                message: failure_message(err).into(),
                update: Some(update),
            },
            cx,
        );
    }

    /// Stops the download, deletes what it wrote, and offers the update again.
    pub fn cancel_download(&mut self, cx: &mut Context<Self>) {
        if let UpdateStatus::Downloading { update, .. } = &self.status {
            let update = update.clone();
            self.operation = None;
            self.set_status(UpdateStatus::Available(update), cx);
        }
    }

    /// Puts the verified app in place, then quits so that the new version can open.
    pub fn apply_and_restart(&mut self, cx: &mut Context<Self>) {
        let UpdateStatus::Ready { update, .. } = &self.status else {
            return;
        };
        let update = update.clone();
        let installing = UpdateStatus::Installing(update.clone());
        let UpdateStatus::Ready { staged, .. } = std::mem::replace(&mut self.status, installing)
        else {
            return;
        };
        cx.notify();

        let install = cx
            .background_executor()
            .spawn(async move { staged.install() });
        self.operation = Some(cx.spawn(async move |this, cx| {
            let installed = install.await;
            this.update(cx, |this, cx| match installed {
                Ok(app) => this.restart_into(&app, &update, cx),
                Err(err) => this.fail_update(update, &err, cx),
            })
            .ok();
        }));
    }

    fn restart_into(&mut self, app: &AppBundle, update: &AvailableUpdate, cx: &mut Context<Self>) {
        let Err(err) = (self.relaunch)(app) else {
            cx.defer(request_quit);
            return;
        };
        tracing::error!(error = %err, "installed the update but could not relaunch");
        let version = &update.version;
        let message = format!("Pigeon {version} is installed. Quit Pigeon, then open it again.");
        let status = UpdateStatus::Failed {
            message: message.into(),
            update: None,
        };
        self.set_status(status, cx);
    }

    fn install_blocker(&self) -> Option<InstallBlocker> {
        match &self.updater {
            Ok(updater) => updater.install_blocker(),
            Err(UpdateError::Blocked(blocker)) => Some(*blocker),
            Err(_) => None,
        }
    }

    fn summary(&self) -> String {
        if let Err(err) = &self.updater {
            return match err {
                UpdateError::Blocked(_) => {
                    "This copy runs outside Pigeon.app and cannot update itself."
                }
                _ => "This build is not set up to update itself.",
            }
            .to_string();
        }
        match &self.status {
            UpdateStatus::Idle | UpdateStatus::Failed { .. } => {
                last_checked_label(self.settings.last_checked_at)
            }
            UpdateStatus::Checking => "Checking for updates…".to_string(),
            UpdateStatus::UpToDate => format!(
                "Pigeon is up to date. {}",
                last_checked_label(self.settings.last_checked_at)
            ),
            UpdateStatus::NeedsNewerMacOs { version, minimum } => {
                format!("Pigeon {version} needs macOS {minimum} or later.")
            }
            UpdateStatus::IncompatibleMailbox(IncompatibleMailbox { version, .. }) => format!(
                "Pigeon {version} is older than your mailbox and cannot open it. Pigeon keeps this \
                 build until a newer release is out."
            ),
            UpdateStatus::Available(update)
                if update.is_channel_switch && self.install_blocker().is_none() =>
            {
                format!(
                    "Stable is at {} ({}). Your mail and settings stay.",
                    update.version,
                    megabytes(update.size_bytes())
                )
            }
            UpdateStatus::Available(update) => match self.install_blocker() {
                Some(_) => format!(
                    "Pigeon {} is available. To update, move Pigeon to the Applications folder \
                     and open it again, or download the new version.",
                    update.version
                ),
                None => format!(
                    "Pigeon {} is available ({}).",
                    update.version,
                    megabytes(update.size_bytes())
                ),
            },
            UpdateStatus::Downloading { update, progress } if progress.is_downloaded() => {
                format!("Verifying Pigeon {}…", update.version)
            }
            UpdateStatus::Downloading { update, .. } => {
                format!("Downloading Pigeon {}…", update.version)
            }
            UpdateStatus::Ready { update, .. } => {
                format!("Pigeon {} is ready. Restart to finish.", update.version)
            }
            UpdateStatus::Installing(update) => {
                format!("Installing Pigeon {}…", update.version)
            }
        }
    }
}

fn chosen_channel(running: &Version, cx: &App) -> UpdateChannel {
    Preferences::global(cx)
        .update_channel
        .unwrap_or_else(|| UpdateChannel::default_for(running))
}

fn flatten_bridge<T>(
    result: Result<Result<T, UpdateError>, BridgeError>,
) -> Result<T, UpdateError> {
    result.unwrap_or_else(|err| Err(UpdateError::Transport(err.to_string())))
}

fn failure_message(err: &UpdateError) -> &'static str {
    match err {
        UpdateError::Transport(_) => {
            "Pigeon could not reach the update server. Check your connection, then try again."
        }
        UpdateError::HttpStatus(_)
        | UpdateError::ArchiveWithdrawn
        | UpdateError::InvalidManifest(_)
        | UpdateError::RedirectBlocked(_) => {
            "The update server did not answer correctly. Try again later."
        }
        UpdateError::NoArtifact(_) => "The new version has no download for this Mac yet.",
        UpdateError::SignatureMismatch
        | UpdateError::InsecureUrl(_)
        | UpdateError::SizeMismatch { .. }
        | UpdateError::ChecksumMismatch
        | UpdateError::InvalidBundle(_)
        | UpdateError::CodeSignature(_)
        | UpdateError::UntrustedIdentity(_) => {
            "The update failed its security checks and was not installed."
        }
        UpdateError::IncompatibleMailbox(_) => {
            "The update is older than your mailbox and cannot open it."
        }
        UpdateError::Blocked(_) => "Move Pigeon to the Applications folder, then try again.",
        UpdateError::RollbackFailed { .. } => {
            "The update stopped halfway. Download Pigeon again before you quit."
        }
        UpdateError::NotConfigured(_) | UpdateError::InvalidKey(_) | UpdateError::Io { .. } => {
            "Pigeon could not install the update. Try again, or download the new version."
        }
    }
}

fn last_checked_label(last_checked_at: Option<DateTime<Utc>>) -> String {
    match last_checked_at {
        Some(at) => {
            let at = at.with_timezone(&Local);
            format!("Last checked {}.", at.format("%b %-d at %H:%M"))
        }
        None => "Not checked yet.".to_string(),
    }
}

fn percent(progress: DownloadProgress) -> u32 {
    (progress.fraction() * 100.0) as u32
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

fn on_controller(
    controller: &Entity<UpdaterController>,
    act: impl Fn(&mut UpdaterController, &mut Context<UpdaterController>) + 'static,
) -> ClickHandler {
    let controller = controller.clone();
    Box::new(move |_, _, cx| controller.update(cx, |controller, cx| act(controller, cx)))
}

fn open_releases_page() -> ClickHandler {
    Box::new(|_, _, cx| cx.open_url(RELEASES_PAGE_URL))
}

struct NextStep {
    label: SharedString,
    short_label: &'static str,
    is_enabled: bool,
    on_click: ClickHandler,
}

/// The one thing the user can do next, for the card and the banner alike.
fn next_step(controller: &Entity<UpdaterController>, cx: &App) -> NextStep {
    let step = |label: &'static str, short_label, on_click| NextStep {
        label: label.into(),
        short_label,
        is_enabled: true,
        on_click,
    };
    let state = controller.read(cx);
    let needs_manual_download = state.updater.is_err()
        || (matches!(state.status, UpdateStatus::Available(_))
            && state.install_blocker().is_some());
    if needs_manual_download {
        return step("Download", "Download", open_releases_page());
    }
    match &state.status {
        UpdateStatus::Available(update) if update.is_channel_switch => NextStep {
            label: format!("Switch to Stable {}", update.version).into(),
            ..step(
                "",
                "Switch",
                on_controller(controller, UpdaterController::switch_to_stable),
            )
        },
        UpdateStatus::Available(_) => step(
            "Install Update",
            "Install",
            on_controller(controller, UpdaterController::download_and_stage),
        ),
        UpdateStatus::Failed {
            update: Some(_), ..
        } => step(
            "Try Again",
            "Retry",
            on_controller(controller, UpdaterController::download_and_stage),
        ),
        UpdateStatus::Downloading { .. } => step(
            "Cancel",
            "Cancel",
            on_controller(controller, UpdaterController::cancel_download),
        ),
        UpdateStatus::Ready { .. } | UpdateStatus::Installing(_) => NextStep {
            is_enabled: matches!(state.status, UpdateStatus::Ready { .. }),
            ..step(
                "Restart to Update",
                "Restart",
                on_controller(controller, UpdaterController::apply_and_restart),
            )
        },
        UpdateStatus::Idle
        | UpdateStatus::Checking
        | UpdateStatus::UpToDate
        | UpdateStatus::NeedsNewerMacOs { .. }
        | UpdateStatus::IncompatibleMailbox(_)
        | UpdateStatus::Failed { update: None, .. } => NextStep {
            is_enabled: !matches!(state.status, UpdateStatus::Checking),
            ..step(
                "Check for Updates",
                "Check",
                on_controller(controller, UpdaterController::check_now),
            )
        },
    }
}

/// The "Software Update" section of Settings → General. `None` in demo mode.
pub fn render_software_update_section(cx: &App) -> Option<AnyElement> {
    let controller = UpdaterController::global(cx)?;
    let section = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .text_size(px(TypeScale::XS))
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.noon().colors.text_3)
                .child("Software update"),
        )
        .child(render_settings_update_card(&controller, cx));
    Some(section.into_any_element())
}

pub fn render_settings_update_card(controller: &Entity<UpdaterController>, cx: &App) -> AnyElement {
    let colors = cx.noon().colors;
    let state = controller.read(cx);
    let NextStep {
        label,
        is_enabled,
        on_click,
        ..
    } = next_step(controller, cx);
    let is_primary = matches!(
        state.status,
        UpdateStatus::Available(_) | UpdateStatus::Ready { .. } | UpdateStatus::Installing(_)
    );
    let button = if is_primary {
        Button::primary("update-next-step", label)
    } else {
        Button::outline("update-next-step", label)
    };
    let is_busy = matches!(
        state.status,
        UpdateStatus::Checking | UpdateStatus::Installing(_)
    );

    div()
        .debug_selector(|| "software-update-card".to_string())
        .px(px(16.0))
        .rounded(px(Radius::LG))
        .border_1()
        .border_color(colors.border)
        .child(
            SettingRow::new(format!("Pigeon v{}", state.current_version()))
                .when(state.is_prerelease(), |row| {
                    row.badge(
                        div()
                            .debug_selector(|| "update-alpha-badge".to_string())
                            .child(Badge::new("Alpha").tone(BadgeTone::Secondary)),
                    )
                })
                .description(state.summary())
                .control(
                    div()
                        .debug_selector(|| "update-next-step".to_string())
                        .child(
                            button
                                .size(ButtonSize::Xs)
                                .loading(is_busy)
                                .disabled(!is_enabled)
                                .on_click(on_click),
                        ),
                ),
        )
        .children(match &state.status {
            UpdateStatus::Failed { message, .. } => Some(
                div()
                    .pb(px(12.0))
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.danger.text)
                    .child(message.clone()),
            ),
            UpdateStatus::Downloading { progress, .. } => Some(
                div()
                    .pb(px(12.0))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(ProgressBar::new(progress.fraction()).size(ProgressSize::Sm))
                    .child(
                        div()
                            .text_size(px(TypeScale::XS))
                            .text_color(colors.text_3)
                            .child(format!(
                                "{}% · {} of {}",
                                percent(*progress),
                                megabytes(progress.downloaded_bytes),
                                megabytes(progress.total_bytes)
                            )),
                    ),
            ),
            _ => None,
        })
        .children(
            state
                .status
                .update()
                .map(|update| (update, plain_release_notes(&update.notes)))
                .filter(|(_, notes)| !notes.is_empty())
                .map(|(update, notes)| render_release_notes(controller, update, notes, cx)),
        )
        .when(state.updater.is_ok(), |card| {
            let is_automatic = state.settings.auto_check_updates;
            card.child(render_channel_row(state, cx)).child(
                SettingRow::new("Check automatically")
                    .hairline_top(true)
                    .control(
                        div()
                            .debug_selector(|| "update-auto-check".to_string())
                            .child(
                                Switch::new("update-auto-check")
                                    .checked(is_automatic)
                                    .tab_stop(true)
                                    .on_click(on_controller(controller, move |controller, cx| {
                                        controller.set_auto_check_updates(!is_automatic, cx)
                                    })),
                            ),
                    ),
            )
        })
        .into_any_element()
}

fn render_channel_row(state: &UpdaterController, cx: &App) -> SettingRow {
    let chosen = state.chosen_channel(cx);
    let is_installing = matches!(state.status, UpdateStatus::Installing(_));
    let segment = |label: &'static str, channel: UpdateChannel| {
        Segment::new(SharedString::from(format!("update-channel-{label}")), label)
            .active(chosen == channel)
            .disabled(is_installing)
            .on_click(move |_, _, cx| UpdaterController::choose_channel(channel, cx))
    };
    let channels = SegmentedControl::new("update-channel")
        .size(SegmentedSize::Sm)
        .tab_stop(true)
        .segment(segment("Stable", UpdateChannel::Stable))
        .segment(segment("Alpha", UpdateChannel::Alpha));
    SettingRow::new("Update channel")
        .description(match chosen {
            UpdateChannel::Stable => "Tested releases.",
            UpdateChannel::Alpha => "A build of every change. Expect bugs.",
        })
        .hairline_top(true)
        .control(
            div()
                .debug_selector(|| "update-channel".to_string())
                .child(channels),
        )
}

/// What GitHub shows of the notes of a release and the app leaves out, in this order.
const NOTES_MARKUP: [(&str, &str); 8] = [
    (r"(?s)<!--.*?(?:-->|\z)", ""),
    // The links to commits behind each change, such as "([`1a2b3c4`](https://…))".
    (r"[ \t]*\((?:\[[^\]\n]*\]\([^)\s]*\)[, ]*)+\)", ""),
    (r"(?m)^\d+ commits? (?:since|in) .*$", ""),
    (r"(?m)^Built from commit .*$", ""),
    (r"(?m)^\**Full Changelog.*$", ""),
    (r"\[([^\]\n]*)\]\([^)\s]*\)", "$1"),
    (r"<?https?://[^\s>]+>?", ""),
    // The part of the code that a change is about, such as "**imap**:".
    (
        r"(?m)^([-*+•]\s+)\*\*[a-z0-9][a-z0-9._/-]*(?:\*\*:|:\*\*)\s*",
        "$1",
    ),
];
/// Sections about work on Pigeon that changes nothing for the people who use it.
const INTERNAL_NOTES: [&str; 3] = ["Refactoring", "Documentation", "Tests, Build & CI"];

/// The notes of a release as plain lines. Older releases carry the Markdown of their GitHub page.
fn plain_release_notes(notes: &str) -> String {
    static MARKUP: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
        let rules = NOTES_MARKUP.into_iter();
        rules
            .filter_map(|(pattern, kept)| Some((Regex::new(pattern).ok()?, kept)))
            .collect()
    });
    let text = MARKUP
        .iter()
        .fold(notes.replace("\r\n", "\n"), |text, (markup, kept)| {
            markup.replace_all(&text, *kept).into_owned()
        });

    let mut lines: Vec<String> = Vec::new();
    let mut is_internal = false;
    for line in text.lines() {
        let line = line.trim().replace("**", "").replace('`', "");
        let line = line.replace("&lt;", "<");
        if let Some(heading) = line.strip_prefix('#') {
            let heading = heading.trim_start_matches('#').trim();
            is_internal = INTERNAL_NOTES.contains(&heading);
            if !is_internal && !lines.is_empty() {
                lines.push(String::new());
            }
            if !is_internal {
                lines.push(heading.to_string());
            }
            continue;
        }
        let item = ["- ", "* ", "+ ", "• "]
            .into_iter()
            .find_map(|mark| line.strip_prefix(mark));
        let words = item.unwrap_or(&line).trim();
        if is_internal || words.is_empty() {
            continue;
        }
        let bullet = if item.is_some() { "• " } else { "" };
        lines.push(format!("{bullet}{}", capitalized(words)));
    }
    lines.join("\n")
}

fn capitalized(text: &str) -> String {
    let mut letters = text.chars();
    letters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(letters).collect()
    })
}

fn render_release_notes(
    controller: &Entity<UpdaterController>,
    update: &AvailableUpdate,
    notes: String,
    cx: &App,
) -> gpui::Div {
    let colors = cx.noon().colors;
    let is_open = controller.read(cx).release_notes.is_open();
    div()
        .py(px(10.0))
        .border_t_1()
        .border_color(colors.border)
        .child(
            div()
                .id("update-release-notes")
                .debug_selector(|| "update-release-notes".to_string())
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_pointer()
                .text_size(px(TypeScale::SM))
                .text_color(colors.text_2)
                .hover(|style| style.text_color(colors.text_1))
                .on_click(on_controller(controller, |controller, cx| {
                    controller.release_notes.toggle();
                    cx.notify();
                }))
                .child(div().size(px(14.0)).spring_to(
                    "update-release-notes-chevron",
                    if is_open { 90.0 } else { 0.0 },
                    move |el, degrees| {
                        el.child(
                            Icon::new(IconName::ChevronRight)
                                .size(14.0)
                                .color(colors.text_3)
                                .rotate(degrees),
                        )
                    },
                ))
                .child(format!("What's new in {}", update.version)),
        )
        .when(is_open, |el| {
            el.child(
                div()
                    .id("update-release-notes-body")
                    .debug_selector(|| "update-release-notes-body".to_string())
                    .mt(px(8.0))
                    .pl(px(20.0))
                    .max_h(px(180.0))
                    .overflow_y_scroll()
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.text_2)
                    .child(notes),
            )
        })
}

/// A one-line notice that fits the workspace sidebar. `None` while there is no update to act on.
pub fn render_update_banner(cx: &App) -> Option<AnyElement> {
    let controller = UpdaterController::global(cx)?;
    let state = controller.read(cx);
    let update = state.status.update().filter(|_| !state.is_banner_hidden)?;
    let message = match &state.status {
        UpdateStatus::Downloading { progress, .. } if progress.is_downloaded() => {
            "Verifying…".to_string()
        }
        UpdateStatus::Downloading { progress, .. } => {
            format!("Updating… {}%", percent(*progress))
        }
        UpdateStatus::Installing(_) => "Installing…".to_string(),
        UpdateStatus::Failed { .. } => "Update failed".to_string(),
        _ if update.is_channel_switch => format!("Stable {}", update.version),
        _ => format!("Pigeon {}", update.version),
    };
    let next_step = next_step(&controller, cx);
    let colors = cx.noon().colors;
    let banner = div()
        .debug_selector(|| "update-banner".to_string())
        .h(px(36.0))
        .max_w_full()
        .flex()
        .items_center()
        .gap(px(8.0))
        .pl(px(12.0))
        .pr(px(4.0))
        .rounded(px(Radius::FULL))
        .border_1()
        .border_color(colors.border)
        .bg(colors.surface)
        .text_color(colors.text_1)
        .child(
            Icon::new(IconName::Download)
                .size(14.0)
                .color(colors.text_2),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(TypeScale::XS))
                .child(message),
        )
        .child(
            div()
                .debug_selector(|| "update-banner-next-step".to_string())
                .child(
                    Button::ghost("update-banner-next-step", next_step.short_label)
                        .size(ButtonSize::Xs)
                        .disabled(!next_step.is_enabled)
                        .on_click(next_step.on_click),
                ),
        )
        .child(
            div()
                .debug_selector(|| "update-banner-hide".to_string())
                .child(
                    IconButton::new("update-banner-hide", IconName::X)
                        .size(24.0)
                        .icon_size(14.0)
                        .tooltip("Dismiss")
                        .on_click(on_controller(&controller, UpdaterController::hide_banner)),
                ),
        )
        .fade_in("update-banner", MotionDuration::SETTLE);
    Some(banner.into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_of_an_older_release_lose_their_markdown() {
        let markdown = "\
14 commits since `v0.0.1` (`v0.0.1` -> `0.0.2`, [compare](https://github.com/o/r/compare/a...b)).

### Features

- **sidebar**: place New Mail above the switcher ([`632a474`](https://github.com/o/r/commit/632a474a))
- **Quick Look**: open `.heic` files ([`1`](https://github.com/o/r/1), [`2`](https://github.com/o/r/2))

### Bug Fixes

- **imap/idle:** keep a \\* flag, see [the guide](https://example.com/guide)
* a change without a scope

### Tests, Build & CI

- **spec**: record evidence ([`79f28bc`](https://github.com/o/r/commit/79f28bc8))

**Full Changelog**: https://github.com/o/r/compare/a...b

<!-- pigeon-release-version: 0.0.2 -->
<!-- pigeon-release-sha: 0f29b7118730a73635f9e2f6df381f992ff91029 -->
";
        assert_eq!(
            plain_release_notes(markdown),
            "\
Features
• Place New Mail above the switcher
• Quick Look: open .heic files

Bug Fixes
• Keep a \\* flag, see the guide
• A change without a scope"
        );
    }

    #[test]
    fn plain_notes_stay_as_they_are() {
        let plain = "• Search finds mail in every folder\n• Fix a crash when a draft is sent";
        assert_eq!(plain_release_notes(plain), plain);
        assert_eq!(plain_release_notes("<!-- pigeon-release-sha: 1 -->\n"), "");
    }
}

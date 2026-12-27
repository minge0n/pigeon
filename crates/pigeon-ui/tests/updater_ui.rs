#[path = "../../pigeon-updater/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    Context, Entity, IntoElement, Modifiers, ParentElement, Render, Styled, TestAppContext,
    VisualTestContext, Window, div, point, px,
};
use pigeon_ui::actions::CheckForUpdates;
use pigeon_ui::updater_ui::{
    CHECK_INTERVAL, STARTUP_CHECK_DELAY, UpdateStatus, UpdaterController,
    render_software_update_section, render_update_banner,
};
use pigeon_ui::{InMemoryDemoBackend, Preferences, SettingsTab, SettingsWindow, TokioRuntime};
use pigeon_updater::{InstallBlocker, RELEASES_PAGE_URL, UpdateChannel, UpdateError, Updater};
use support::{Fixture, release_archive};
use tempfile::TempDir;
use wiremock::ResponseTemplate;

struct UpdateViews;

impl Render for UpdateViews {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .children(render_software_update_section(cx))
            .children(render_update_banner(cx))
    }
}

struct App<'a> {
    controller: Entity<UpdaterController>,
    relaunched: Arc<Mutex<Vec<PathBuf>>>,
    cx: &'a mut VisualTestContext,
}

fn block_on<T>(cx: &mut TestAppContext, future: impl Future<Output = T>) -> T {
    let runtime = cx.update(|cx| cx.global::<TokioRuntime>().handle());
    runtime.block_on(future)
}

fn start_fixture(cx: &mut TestAppContext) -> Fixture {
    cx.executor().allow_parking();
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    block_on(cx, Fixture::new())
}

fn launch<'a>(
    updater: Result<Updater, UpdateError>,
    data_dir: &TempDir,
    cx: &'a mut TestAppContext,
) -> App<'a> {
    let relaunched = Arc::new(Mutex::new(Vec::new()));
    let record = relaunched.clone();
    let controller = UpdaterController::new(
        updater,
        data_dir.path().to_path_buf(),
        Arc::new(move |app| {
            record.lock().expect("lock").push(app.path().to_path_buf());
            Ok(())
        }),
    );
    let controller =
        cx.update(|cx| controller.register(Arc::new(InMemoryDemoBackend::seeded()), cx));
    let (_, cx) = cx.add_window_view(|_, _| UpdateViews);
    App {
        controller,
        relaunched,
        cx,
    }
}

impl App<'_> {
    /// The updater works on Tokio threads, which the test clock does not drive.
    #[track_caller]
    fn wait_for(&mut self, state: &str, matches: impl Fn(&UpdateStatus) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            self.cx.run_until_parked();
            let status = self.controller.read_with(self.cx, |controller, _| {
                format!("{:?}", controller.status())
            });
            if self
                .controller
                .read_with(self.cx, |controller, _| matches(controller.status()))
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "waited for {state}, got {status}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[track_caller]
    fn click(&mut self, selector: &'static str) {
        self.cx.run_until_parked();
        let bounds = self.cx.debug_bounds(selector).expect(selector);
        self.cx.simulate_click(bounds.center(), Modifiers::none());
        self.cx.run_until_parked();
    }

    fn shows(&mut self, selector: &'static str) -> bool {
        self.cx.run_until_parked();
        self.cx.debug_bounds(selector).is_some()
    }

    fn advance_clock(&mut self, duration: Duration) {
        self.cx.executor().advance_clock(duration);
        self.cx.run_until_parked();
    }

    fn check_from_menu(&mut self) {
        self.cx.dispatch_action(CheckForUpdates);
        self.cx.run_until_parked();
    }
}

fn is_available(status: &UpdateStatus) -> bool {
    matches!(status, UpdateStatus::Available(_))
}

fn requests(cx: &mut TestAppContext, fixture: &Fixture, path: &str) -> usize {
    block_on(cx, fixture.server.received_requests())
        .expect("recorded requests")
        .iter()
        .filter(|request| request.url.path() == path)
        .count()
}

fn feed_requests(cx: &mut TestAppContext, fixture: &Fixture) -> usize {
    requests(cx, fixture, "/latest.json")
}

#[gpui::test]
fn an_update_goes_from_the_startup_check_to_a_restart(cx: &mut TestAppContext) {
    let fixture = start_fixture(cx);
    block_on(cx, fixture.publish("1.1.0", &release_archive("1.1.0")));
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);

    app.advance_clock(STARTUP_CHECK_DELAY - Duration::from_secs(1));
    assert!(!app.shows("update-banner"));
    app.advance_clock(Duration::from_secs(1));
    app.wait_for("an update", is_available);
    assert!(app.shows("update-banner"));

    assert!(!app.shows("update-release-notes-body"));
    app.click("update-release-notes");
    assert!(app.shows("update-release-notes-body"));

    app.click("update-next-step");
    app.wait_for("a verified download", |status| {
        matches!(status, UpdateStatus::Ready { .. })
    });
    assert_eq!(fixture.installed_version(), "1.0.0");
    assert!(app.relaunched.lock().expect("lock").is_empty());

    app.click("update-banner-next-step");
    app.wait_for("the install", |status| {
        matches!(status, UpdateStatus::Installing(_))
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.relaunched.lock().expect("lock").is_empty() {
        assert!(Instant::now() < deadline, "the new app never opened");
        app.cx.run_until_parked();
    }
    assert_eq!(fixture.installed_version(), "1.1.0");
    assert_eq!(
        *app.relaunched.lock().expect("lock"),
        [fixture.bundle().path()]
    );
}

#[gpui::test]
fn the_automatic_check_switch_is_saved_and_obeyed(cx: &mut TestAppContext) {
    let fixture = start_fixture(cx);
    block_on(
        cx,
        fixture.serve_manifest(&fixture.manifest("1.0.0", b"same version")),
    );
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);
    app.click("update-auto-check");
    app.advance_clock(STARTUP_CHECK_DELAY);
    app.advance_clock(CHECK_INTERVAL);
    assert_eq!(feed_requests(app.cx, &fixture), 0);

    app.click("update-auto-check");
    app.advance_clock(CHECK_INTERVAL);
    app.wait_for("the regular check", |status| {
        matches!(status, UpdateStatus::UpToDate)
    });
    assert_eq!(feed_requests(app.cx, &fixture), 1);
    let checked_at = app
        .controller
        .read_with(app.cx, |controller, _| controller.last_checked_at());
    assert!(checked_at.is_some());
    app.click("update-auto-check");

    let next_launch = UpdaterController::new(
        Ok(fixture.updater()),
        data_dir.path().to_path_buf(),
        Arc::new(|_| Ok(())),
    );
    assert!(!next_launch.auto_check_updates());
    assert_eq!(next_launch.last_checked_at(), checked_at);
}

#[gpui::test]
fn only_a_check_the_user_asked_for_reports_a_failure(cx: &mut TestAppContext) {
    let fixture = start_fixture(cx);
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);

    app.advance_clock(STARTUP_CHECK_DELAY);
    let deadline = Instant::now() + Duration::from_secs(20);
    while feed_requests(app.cx, &fixture) == 0 {
        assert!(Instant::now() < deadline, "the startup check never ran");
        app.cx.run_until_parked();
    }
    for _ in 0..30 {
        app.wait_for("silence", |status| matches!(status, UpdateStatus::Idle));
        std::thread::sleep(Duration::from_millis(10));
    }

    app.click("update-next-step");
    app.wait_for("a visible failure", |status| {
        matches!(status, UpdateStatus::Failed { update: None, .. })
    });
    assert!(!app.shows("update-banner"), "there is no update to act on");
}

#[gpui::test]
fn cancelling_a_download_offers_the_update_again(cx: &mut TestAppContext) {
    let fixture = start_fixture(cx);
    let archive = release_archive("1.1.0");
    block_on(cx, async {
        fixture
            .serve_manifest(&fixture.manifest("1.1.0", &archive))
            .await;
        let slow = ResponseTemplate::new(200)
            .set_body_bytes(archive)
            .set_delay(Duration::from_secs(60));
        fixture.serve("/Pigeon.zip", slow).await;
    });
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);
    app.click("update-next-step");
    app.wait_for("an update", is_available);

    app.click("update-next-step");
    app.wait_for("a download", |status| {
        matches!(status, UpdateStatus::Downloading { .. })
    });
    app.click("update-next-step");
    app.wait_for("the offer", is_available);

    let deadline = Instant::now() + Duration::from_secs(20);
    while fixture.application_folder_entries() != ["Pigeon.app"] {
        assert!(
            Instant::now() < deadline,
            "the staging folder is still there"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[gpui::test]
fn a_rejected_download_changes_nothing_and_can_be_tried_again(cx: &mut TestAppContext) {
    let fixture = start_fixture(cx);
    let archive = release_archive("1.1.0");
    let mut tampered = archive.clone();
    tampered[archive.len() / 2] ^= 1;
    block_on(cx, async {
        fixture
            .serve_manifest(&fixture.manifest("1.1.0", &archive))
            .await;
        fixture.serve_archive(&tampered).await;
    });
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);
    app.click("update-next-step");
    app.wait_for("an update", is_available);
    app.click("update-banner-hide");
    assert!(!app.shows("update-banner"));

    app.click("update-next-step");
    app.wait_for("the rejection", |status| {
        matches!(
            status,
            UpdateStatus::Failed {
                update: Some(_),
                ..
            }
        )
    });
    fixture.assert_untouched();
    assert!(app.shows("update-banner"), "a failed update is not hidden");

    block_on(app.cx, async {
        fixture.server.reset().await;
        fixture.serve_archive(&archive).await;
    });
    app.click("update-next-step");
    app.wait_for("a verified download", |status| {
        matches!(status, UpdateStatus::Ready { .. })
    });
}

#[gpui::test]
fn an_archive_that_was_replaced_since_the_check_leads_to_a_new_check(cx: &mut TestAppContext) {
    let fixture = start_fixture(cx);
    block_on(
        cx,
        fixture.serve_manifest(&fixture.manifest("1.1.0", b"pruned")),
    );
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);
    app.click("update-next-step");
    app.wait_for("an update", is_available);
    block_on(app.cx, async {
        fixture.server.reset().await;
        fixture
            .serve_manifest(&fixture.manifest("1.2.0", b"replacement"))
            .await;
    });

    app.click("update-next-step");
    app.wait_for(
        "the replacement",
        |status| matches!(status, UpdateStatus::Available(update) if update.version.minor == 2),
    );
}

#[gpui::test]
fn an_alpha_build_is_not_moved_to_a_lower_stable_release_by_itself(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    let fixture = block_on(cx, Fixture::with_installed("1.0.1-alpha.150"));
    block_on(cx, async {
        fixture
            .serve_manifest(&fixture.manifest("1.0.0", b"stable"))
            .await;
        fixture
            .serve_alpha_manifest(&fixture.manifest("1.0.1-alpha.150", b"alpha"))
            .await;
    });
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);
    app.click("update-next-step");
    app.wait_for("the check", |status| {
        !matches!(status, UpdateStatus::Idle | UpdateStatus::Checking)
    });
    app.controller.read_with(app.cx, |controller, _| {
        assert!(
            matches!(controller.status(), UpdateStatus::UpToDate),
            "{:?}",
            controller.status()
        );
    });
}

fn start_alpha_fixture(cx: &mut TestAppContext) -> Fixture {
    cx.executor().allow_parking();
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    let fixture = block_on(cx, Fixture::with_installed("1.0.1-alpha.150"));
    let current = fixture.manifest("1.0.1-alpha.150", b"alpha");
    block_on(cx, fixture.serve_alpha_manifest(&current));
    fixture
}

fn choose(channel: UpdateChannel, cx: &mut VisualTestContext) {
    cx.update(|_, cx| UpdaterController::choose_channel(channel, cx));
    cx.run_until_parked();
}

fn offers(version: &'static str) -> impl Fn(&UpdateStatus) -> bool {
    move |status| matches!(status, UpdateStatus::Available(update) if update.version.to_string() == version)
}

#[gpui::test]
fn a_build_follows_its_own_channel_until_the_user_chooses(cx: &mut TestAppContext) {
    let stable = start_fixture(cx);
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(stable.updater()), &data_dir, cx);
    let chosen = |app: &mut App<'_>| {
        app.controller
            .read_with(app.cx, |controller, cx| controller.chosen_channel(cx))
    };
    assert_eq!(chosen(&mut app), UpdateChannel::Stable);
    assert!(!app.shows("update-alpha-badge"));
    assert!(app.shows("update-channel"));

    let alpha = block_on(app.cx, Fixture::with_installed("1.0.1-alpha.150"));
    let mut app = launch(Ok(alpha.updater()), &data_dir, cx);
    assert_eq!(chosen(&mut app), UpdateChannel::Alpha);
    assert!(app.shows("update-alpha-badge"));
    let saved = app.cx.update(|_, cx| Preferences::get(cx).update_channel);
    assert_eq!(saved, None, "a default is not a choice");
}

#[gpui::test]
fn choosing_a_channel_checks_it_once_and_drops_the_other_offer(cx: &mut TestAppContext) {
    let fixture = start_fixture(cx);
    block_on(cx, async {
        fixture
            .serve_manifest(&fixture.manifest("1.0.0", b"stable"))
            .await;
        fixture
            .serve_alpha_manifest(&fixture.manifest("1.0.1-alpha.7", b"alpha"))
            .await;
    });
    let data_dir = TempDir::new().expect("data folder");
    cx.update(|cx| Preferences::load_from(data_dir.path().to_path_buf(), cx));
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);

    let switcher = app.cx.debug_bounds("update-channel").expect("the switcher");
    let alpha = point(switcher.right() - px(12.0), switcher.center().y);
    app.cx.simulate_click(alpha, Modifiers::none());
    app.wait_for("the alpha", offers("1.0.1-alpha.7"));
    assert_eq!(requests(app.cx, &fixture, "/alpha/latest.json"), 1);
    let stable_requests = feed_requests(app.cx, &fixture);

    app.cx.update(|_, cx| {
        Preferences::load_from(data_dir.path().to_path_buf(), cx);
        assert_eq!(
            Preferences::get(cx).update_channel,
            Some(UpdateChannel::Alpha),
            "a restart keeps the choice"
        );
    });
    choose(UpdateChannel::Stable, app.cx);
    app.controller.read_with(app.cx, |controller, _| {
        assert!(!is_available(controller.status()));
    });
    app.wait_for("the stable feed", |status| {
        matches!(status, UpdateStatus::UpToDate)
    });
    choose(UpdateChannel::Stable, app.cx);
    assert_eq!(feed_requests(app.cx, &fixture), stable_requests + 1);
    assert_eq!(requests(app.cx, &fixture, "/alpha/latest.json"), 1);
}

#[gpui::test]
fn one_click_moves_an_alpha_build_to_stable(cx: &mut TestAppContext) {
    let fixture = start_alpha_fixture(cx);
    block_on(cx, fixture.publish("1.0.0", &release_archive("1.0.0")));
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);
    choose(UpdateChannel::Stable, app.cx);
    app.wait_for("Stable", offers("1.0.0"));

    app.click("update-next-step");
    app.wait_for("the install", |status| {
        matches!(status, UpdateStatus::Installing(_))
    });
    choose(UpdateChannel::Alpha, app.cx);
    app.controller.read_with(app.cx, |controller, _| {
        assert!(
            matches!(controller.status(), UpdateStatus::Installing(_)),
            "an install that has begun goes on"
        );
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.relaunched.lock().expect("lock").is_empty() {
        assert!(Instant::now() < deadline, "the new app never opened");
        app.cx.run_until_parked();
    }
    assert_eq!(fixture.installed_version(), "1.0.0");
}

#[gpui::test]
fn a_stable_release_that_cannot_open_the_mailbox_is_not_offered(cx: &mut TestAppContext) {
    let fixture = start_alpha_fixture(cx);
    block_on(cx, fixture.publish("1.0.0", &release_archive("1.0.0")));
    let mut config = fixture.config();
    config.mailbox_schema_version += 1;
    let updater = Updater::new(config, fixture.bundle()).expect("updater");
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(updater), &data_dir, cx);
    choose(UpdateChannel::Stable, app.cx);
    app.wait_for("the refusal", |status| {
        matches!(status, UpdateStatus::IncompatibleMailbox(refused)
            if refused.version.to_string() == "1.0.0")
    });
    app.click("update-next-step");
    app.wait_for("the same answer", |status| {
        matches!(status, UpdateStatus::IncompatibleMailbox(_))
    });
    assert_eq!(requests(app.cx, &fixture, "/Pigeon.zip"), 0);
    fixture.assert_untouched();
}

#[gpui::test]
fn the_menu_command_opens_settings_and_checks(cx: &mut TestAppContext) {
    let fixture = start_fixture(cx);
    block_on(cx, fixture.publish("1.1.0", &release_archive("1.1.0")));
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);
    app.check_from_menu();
    app.wait_for("an update", is_available);

    let tab = app.cx.update(|_, cx| {
        let settings = cx
            .windows()
            .into_iter()
            .find_map(|window| window.downcast::<SettingsWindow>())?;
        settings.read_with(cx, |settings, _| settings.tab()).ok()
    });
    assert_eq!(tab, Some(SettingsTab::General));
}

#[gpui::test]
fn a_copy_that_cannot_replace_itself_offers_the_download_page(cx: &mut TestAppContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    let data_dir = TempDir::new().expect("data folder");
    let unbundled = Err(InstallBlocker::NotBundled.into());
    let mut app = launch(unbundled, &data_dir, cx);
    assert!(!app.shows("update-auto-check"));
    assert!(!app.shows("update-channel"));
    app.check_from_menu();
    app.click("update-next-step");
    assert_eq!(app.cx.opened_url().as_deref(), Some(RELEASES_PAGE_URL));
}

#[gpui::test]
fn demo_mode_shows_no_update_views(cx: &mut TestAppContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    let (_, cx) = cx.add_window_view(|_, _| UpdateViews);
    cx.run_until_parked();
    assert!(cx.debug_bounds("software-update-card").is_none());
    assert!(cx.debug_bounds("update-banner").is_none());
}

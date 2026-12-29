//! The views of an update. Its releases are app bundles signed with `codesign`.
#![cfg(target_os = "macos")]

#[path = "../../pigeon-updater/tests/support/mod.rs"]
mod support;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    Bounds, Context, Entity, IntoElement, KeyUpEvent, Keystroke, Modifiers, ParentElement, Pixels,
    Render, ScrollDelta, ScrollEvent, Styled, TestAppContext, VisualTestContext, Window,
    WindowHandle, div, point, px, size,
};
use pigeon_ui::actions::CheckForUpdates;
use pigeon_ui::updater_ui::{
    CHECK_INTERVAL, RelaunchHook, STARTUP_CHECK_DELAY, UpdateStatus, UpdaterController,
    render_software_update_section, render_update_banner,
};
use pigeon_ui::{InMemoryDemoBackend, Preferences, SettingsWindow, TokioRuntime, UpdateWindow};
use pigeon_updater::{
    AppBundle, InstallBlocker, RELEASES_PAGE_URL, UpdateChannel, UpdateError, Updater,
};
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
    let relaunch = Arc::new(move |app: &AppBundle| {
        record.lock().expect("lock").push(app.path().to_path_buf());
        Ok(())
    });
    App {
        relaunched,
        ..launch_with(relaunch, updater, data_dir, cx)
    }
}

fn launch_with<'a>(
    relaunch: RelaunchHook,
    updater: Result<Updater, UpdateError>,
    data_dir: &TempDir,
    cx: &'a mut TestAppContext,
) -> App<'a> {
    let controller = UpdaterController::new(updater, data_dir.path().to_path_buf(), relaunch);
    let controller =
        cx.update(|cx| controller.register(Arc::new(InMemoryDemoBackend::seeded()), cx));
    let (_, cx) = cx.add_window_view(|_, _| UpdateViews);
    App {
        controller,
        relaunched: Arc::default(),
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

    fn update_windows(&mut self) -> Vec<WindowHandle<UpdateWindow>> {
        self.cx.run_until_parked();
        let windows = self.cx.update(|_, cx| cx.windows()).into_iter();
        windows.filter_map(|window| window.downcast()).collect()
    }

    /// The one update window.
    #[track_caller]
    fn update_window(&mut self) -> VisualTestContext {
        let windows = self.update_windows();
        assert_eq!(windows.len(), 1, "exactly one update window is open");
        VisualTestContext::from_window(windows[0].into(), self.cx)
    }

    #[track_caller]
    fn click_in_update_window(&mut self, selector: &'static str) {
        let mut window = self.update_window();
        let bounds = window.debug_bounds(selector).expect(selector);
        window.simulate_click(bounds.center(), Modifiers::none());
        window.run_until_parked();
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

fn press_return(window: &mut VisualTestContext) {
    let keystroke = Keystroke::parse("enter").expect("a key");
    window.simulate_keystrokes("enter");
    window.simulate_event(KeyUpEvent { keystroke });
    window.run_until_parked();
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

    app.click_in_update_window("update-window-next-step");
    app.wait_for("a verified download", |status| {
        matches!(status, UpdateStatus::Ready { .. })
    });
    assert_eq!(fixture.installed_version(), "1.0.0");
    assert!(app.relaunched.lock().expect("lock").is_empty());

    app.click_in_update_window("update-window-next-step");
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

/// Version 1.1.0 with long notes and an archive that arrives after `delay`.
async fn publish_slowly(fixture: &Fixture, delay: Duration) {
    let archive = release_archive("1.1.0");
    let mut manifest = fixture.manifest("1.1.0", &archive);
    manifest["notes"] = long_release_notes().into();
    fixture.serve_manifest(&manifest).await;
    let slow = ResponseTemplate::new(200)
        .set_body_bytes(archive)
        .set_delay(delay);
    fixture.serve("/Pigeon.zip", slow).await;
}

#[gpui::test]
fn cancelling_a_download_offers_the_update_again(cx: &mut TestAppContext) {
    let fixture = start_fixture(cx);
    block_on(cx, publish_slowly(&fixture, Duration::from_secs(60)));
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);
    app.click("update-next-step");
    app.wait_for("an update", is_available);

    app.click_in_update_window("update-window-next-step");
    app.wait_for("a download", |status| {
        matches!(status, UpdateStatus::Downloading { .. })
    });
    app.click_in_update_window("update-window-secondary");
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

    app.click_in_update_window("update-window-next-step");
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
    app.click_in_update_window("update-window-next-step");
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

    app.click_in_update_window("update-window-next-step");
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
    app.click_in_update_window("update-window-next-step");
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
fn an_update_window_opens_by_itself_once_per_version_and_again_on_demand(cx: &mut TestAppContext) {
    let fixture = start_fixture(cx);
    let first = fixture.manifest("1.1.0", b"first");
    block_on(cx, fixture.serve_manifest(&first));
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);
    app.advance_clock(STARTUP_CHECK_DELAY);
    app.wait_for("an update", is_available);
    app.click_in_update_window("update-window-secondary");
    assert!(app.update_windows().is_empty());
    app.advance_clock(CHECK_INTERVAL);
    let deadline = Instant::now() + Duration::from_secs(20);
    while feed_requests(app.cx, &fixture) < 2 {
        assert!(Instant::now() < deadline, "the regular check never ran");
        app.cx.run_until_parked();
    }
    for _ in 0..30 {
        assert!(app.update_windows().is_empty(), "Later means later");
        std::thread::sleep(Duration::from_millis(10));
    }

    for opener in ["update-next-step", "update-banner-view"] {
        app.click(opener);
        app.click(opener);
        let mut window = app.update_window();
        window.simulate_keystrokes("escape");
        assert!(app.update_windows().is_empty(), "{opener}");
    }
    app.check_from_menu();
    app.wait_for("the same update", is_available);
    app.update_window().simulate_keystrokes("secondary-w");
    assert!(app.update_windows().is_empty());

    block_on(app.cx, async {
        fixture.server.reset().await;
        let second = fixture.manifest("1.2.0", b"second");
        fixture.serve_manifest(&second).await;
    });
    app.advance_clock(CHECK_INTERVAL);
    app.wait_for("the next version", offers("1.2.0"));
    app.update_window();
}

const NOTE_COUNT: usize = 50;
const LONG_NOTE: usize = 3;

fn long_release_notes() -> String {
    let note = |index: usize| match index {
        LONG_NOTE => format!(
            "• {}",
            "This change needs many words to explain itself. ".repeat(8)
        ),
        _ => format!("• Change number {index} makes mail better"),
    };
    (0..NOTE_COUNT).map(note).collect::<Vec<_>>().join("\n")
}

#[gpui::test]
fn long_release_notes_wrap_and_scroll_between_a_fixed_header_and_footer(cx: &mut TestAppContext) {
    let fixture = start_fixture(cx);
    let archive = release_archive("1.1.0");
    let mut manifest = fixture.manifest("1.1.0", &archive);
    manifest["notes"] = long_release_notes().into();
    block_on(cx, async {
        fixture.serve_manifest(&manifest).await;
        fixture.serve_archive(&archive).await;
    });
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);
    app.check_from_menu();
    app.wait_for("an update", is_available);

    let mut window = app.update_window();
    let smallest = size(px(460.0), px(360.0));
    window.simulate_resize(smallest);
    window.run_until_parked();
    let mut bounds = |selector| {
        window.update(|window, _| window.refresh());
        window.run_until_parked();
        window.debug_bounds(selector).expect(selector)
    };
    let pane = bounds("update-window-notes");
    let assert_frame_is_visible = |bounds: &mut dyn FnMut(&'static str) -> Bounds<Pixels>| {
        let header = bounds("update-window-header");
        assert!(header.top() >= px(0.0) && header.bottom() <= pane.top());
        for button in ["update-window-secondary", "update-window-next-step"] {
            let button = bounds(button);
            assert!(button.top() >= pane.bottom() && button.bottom() <= smallest.height);
            assert!(button.left() >= px(0.0) && button.right() <= smallest.width);
        }
    };
    assert_frame_is_visible(&mut bounds);
    assert!(pane.size.height > px(80.0), "the notes keep room to read");

    let short = bounds("release-note-0");
    let long = bounds("release-note-3");
    assert!(long.size.height >= short.size.height * 3.0, "{long:?}");
    assert!(long.left() >= pane.left() && long.right() <= pane.right());
    assert!(bounds("release-note-49").top() > pane.bottom());

    let mut window = app.update_window();
    window.simulate_event(ScrollEvent {
        position: pane.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-100_000.0))),
        ..ScrollEvent::default()
    });
    window.run_until_parked();
    let last = window.debug_bounds("release-note-49").expect("last note");
    assert!(last.top() >= pane.top() && last.bottom() <= pane.bottom());

    app.click_in_update_window("update-window-next-step");
    app.wait_for("a verified download", |status| {
        matches!(status, UpdateStatus::Ready { .. })
    });
    let mut window = app.update_window();
    let mut bounds = |selector| window.debug_bounds(selector).expect(selector);
    assert_eq!(
        bounds("release-note-49"),
        last,
        "the notes stay where they are"
    );
    assert_frame_is_visible(&mut bounds);
}

#[gpui::test]
fn the_keyboard_reads_the_notes_and_presses_the_right_button(cx: &mut TestAppContext) {
    let fixture = start_fixture(cx);
    let archive = release_archive("1.1.0");
    let mut manifest = fixture.manifest("1.1.0", &archive);
    manifest["notes"] = long_release_notes().into();
    block_on(cx, async {
        fixture.serve_manifest(&manifest).await;
        fixture.serve_archive(&archive).await;
    });
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);
    app.check_from_menu();
    app.wait_for("an update", is_available);

    let mut window = app.update_window();
    let pane = window.debug_bounds("update-window-notes").expect("notes");
    window.simulate_keystrokes("end");
    let last = window.debug_bounds("release-note-49").expect("last note");
    assert!(last.bottom() <= pane.bottom());
    window.simulate_keystrokes("home");
    let first = window.debug_bounds("release-note-0").expect("first note");
    assert!(first.top() >= pane.top());

    window.simulate_keystrokes("tab");
    press_return(&mut window);
    assert!(app.update_windows().is_empty(), "Tab moved to Later");
    app.wait_for("the untouched offer", is_available);

    app.click("update-next-step");
    press_return(&mut app.update_window());
    app.wait_for("a verified download", |status| {
        matches!(status, UpdateStatus::Ready { .. })
    });
}

#[track_caller]
fn assert_keys_scroll_the_notes(app: &mut App<'_>) {
    let mut window = app.update_window();
    let pane = window.debug_bounds("update-window-notes").expect("notes");
    let mut bounds_after = |key, note| {
        window.simulate_keystrokes(key);
        window.debug_bounds(note).expect(note)
    };
    assert!(bounds_after("end", "release-note-49").bottom() <= pane.bottom());
    assert!(bounds_after("home", "release-note-0").top() >= pane.top());
}

#[gpui::test]
fn the_keyboard_keeps_working_after_a_button_goes_away(cx: &mut TestAppContext) {
    let is_downloading = |status: &UpdateStatus| matches!(status, UpdateStatus::Downloading { .. });
    let fixture = start_fixture(cx);
    block_on(cx, publish_slowly(&fixture, Duration::from_secs(60)));
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);
    app.check_from_menu();
    app.wait_for("an update", is_available);

    let click_install = |app: &mut App<'_>| app.click_in_update_window("update-window-next-step");
    let tab_to_install = |app: &mut App<'_>| {
        let mut window = app.update_window();
        window.simulate_keystrokes("tab tab");
        press_return(&mut window);
    };
    let installs: [&dyn Fn(&mut App<'_>); 2] = [&click_install, &tab_to_install];
    for (install, close) in installs.into_iter().zip(["escape", "secondary-w"]) {
        install(&mut app);
        app.wait_for("a download", is_downloading);
        assert_keys_scroll_the_notes(&mut app);
        let mut window = app.update_window();
        window.simulate_keystrokes("tab");
        press_return(&mut window);
        app.wait_for("Tab to reach Cancel", is_available);

        app.click_in_update_window("update-window-next-step");
        app.wait_for("a download", is_downloading);
        app.click_in_update_window("update-window-secondary");
        app.wait_for("the offer", is_available);
        assert_keys_scroll_the_notes(&mut app);
        let mut window = app.update_window();
        window.simulate_keystrokes("tab");
        press_return(&mut window);
        app.wait_for("Tab to reach Install Update", is_downloading);

        app.update_window().simulate_keystrokes(close);
        assert!(app.update_windows().is_empty(), "{close}");
        app.controller
            .update(app.cx, UpdaterController::cancel_download);
        app.click("update-next-step");
    }
}

#[gpui::test]
fn only_the_relaunch_button_relaunches(cx: &mut TestAppContext) {
    let is_ready = |status: &UpdateStatus| matches!(status, UpdateStatus::Ready { .. });
    let fixture = start_fixture(cx);
    block_on(cx, publish_slowly(&fixture, Duration::from_millis(500)));
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);
    app.check_from_menu();
    app.wait_for("an update", is_available);
    app.click_in_update_window("update-window-next-step");
    let mut window = app.update_window();
    window.simulate_keystrokes("tab");
    let cancel = window.debug_bounds("update-window-secondary");
    let cancel = cancel.expect("Cancel").center();
    app.controller.read_with(app.cx, |controller, _| {
        assert!(matches!(
            controller.status(),
            UpdateStatus::Downloading { .. }
        ));
    });
    app.wait_for("a verified download", is_ready);

    press_return(&mut app.update_window());
    app.wait_for("no relaunch after a late Return", is_ready);
    app.click("update-banner-view");
    app.wait_for("no relaunch from the sidebar", is_ready);
    app.update_window()
        .simulate_click(cancel, Modifiers::none());
    app.wait_for("no relaunch after a late click", is_ready);
    assert_eq!(fixture.installed_version(), "1.0.0");
}

#[gpui::test]
fn an_installed_update_that_cannot_relaunch_is_not_a_failure(cx: &mut TestAppContext) {
    let is_installed = |status: &UpdateStatus| matches!(status, UpdateStatus::Installed(_));
    let fixture = start_fixture(cx);
    block_on(cx, fixture.publish("1.1.0", &release_archive("1.1.0")));
    let data_dir = TempDir::new().expect("data folder");
    let relaunch = Arc::new(|_: &AppBundle| Err(InstallBlocker::NotBundled.into()));
    let mut app = launch_with(relaunch, Ok(fixture.updater()), &data_dir, cx);
    app.check_from_menu();
    app.wait_for("an update", is_available);
    app.click_in_update_window("update-window-next-step");
    app.wait_for("a verified download", |status| {
        matches!(status, UpdateStatus::Ready { .. })
    });
    app.click_in_update_window("update-window-next-step");
    app.wait_for("the install", is_installed);
    assert_eq!(fixture.installed_version(), "1.1.0");

    let mut window = app.update_window();
    assert!(
        window.debug_bounds("update-window-next-step").is_none(),
        "there is nothing to try again"
    );
    app.check_from_menu();
    choose(UpdateChannel::Alpha, app.cx);
    app.wait_for("the same answer", is_installed);
    app.update_window().simulate_keystrokes("enter");
    assert!(app.update_windows().is_empty(), "Return presses Close");
}

#[gpui::test]
fn a_manual_check_says_that_pigeon_is_up_to_date(cx: &mut TestAppContext) {
    let fixture = start_fixture(cx);
    let same = fixture.manifest("1.0.0", b"same version");
    block_on(cx, fixture.serve_manifest(&same));
    let data_dir = TempDir::new().expect("data folder");
    let mut app = launch(Ok(fixture.updater()), &data_dir, cx);
    app.check_from_menu();
    let mut window = app.update_window();
    assert!(window.debug_bounds("update-window-next-step").is_none());
    app.wait_for("the answer", |status| {
        matches!(status, UpdateStatus::UpToDate)
    });
    let opened_settings = app.cx.update(|_, cx| {
        let mut windows = cx.windows().into_iter();
        windows.any(|window| window.downcast::<SettingsWindow>().is_some())
    });
    assert!(!opened_settings, "the answer is in the update window");
    app.click_in_update_window("update-window-secondary");
    assert!(app.update_windows().is_empty());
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
    app.click_in_update_window("update-window-next-step");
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

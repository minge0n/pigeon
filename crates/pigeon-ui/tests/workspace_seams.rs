#[path = "../../pigeon-updater/tests/support/mod.rs"]
mod support;
#[path = "support/windows.rs"]
mod windows;

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, WindowHandle};
use pigeon_core::model::{AccountId, InboxFilterMode, ThreadId, ThreadSummary};
use pigeon_ui::actions::CheckForUpdates;
use pigeon_ui::composer::{Composer, blocks_to_plain_text};
use pigeon_ui::updater_ui::{UpdateStatus, UpdaterController};
use pigeon_ui::{
    InMemoryDemoBackend, LaunchOptions, MailUiBackend, PigeonWorkspace, Preferences, SettingsTab,
    SettingsWindow, ThreadListQuery, TokioRuntime, WorkspaceMode,
};
use support::{Fixture, release_archive};
use tempfile::TempDir;

struct App<'a> {
    backend: Arc<InMemoryDemoBackend>,
    workspace: Entity<PigeonWorkspace>,
    cx: &'a mut VisualTestContext,
}

fn register(cx: &mut TestAppContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register Pigeon UI"));
}

fn open_workspace(cx: &mut TestAppContext) -> App<'_> {
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let ui_backend = backend.clone();
    let (workspace, cx) = cx.add_window_view(|window, cx| {
        PigeonWorkspace::new(ui_backend, LaunchOptions::default(), window, cx)
    });
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    App {
        backend,
        workspace,
        cx,
    }
}

impl App<'_> {
    /// The composer that is open, or else the main window.
    fn front(&mut self) -> VisualTestContext {
        windows::front(self.cx)
    }

    /// Each key goes to the window that is in front by then.
    fn keys(&mut self, keystrokes: &str) {
        for keystroke in keystrokes.split(' ') {
            self.front().simulate_keystrokes(keystroke);
        }
    }

    fn click(&mut self, selector: &'static str) {
        let mut front = self.front();
        let bounds = front.debug_bounds(selector).expect(selector);
        front.simulate_click(bounds.center(), Modifiers::none());
    }

    fn mode(&mut self) -> WorkspaceMode {
        self.workspace.read_with(self.cx, |ws, _| ws.mode())
    }

    fn toasts(&mut self) -> Vec<String> {
        self.workspace.read_with(self.cx, |ws, _| {
            let messages = ws.toast_messages();
            messages.iter().map(ToString::to_string).collect()
        })
    }

    fn composer(&mut self) -> Entity<Composer> {
        windows::composer(self.cx).expect("composer open")
    }

    fn body(&mut self) -> String {
        self.composer()
            .read_with(self.cx, |composer, cx| composer.body_text(cx))
    }

    fn sender(&mut self) -> AccountId {
        self.composer()
            .read_with(self.cx, |composer, _| composer.account_id())
    }

    fn send_from_next_account(&mut self) {
        self.click("composer-from");
        self.keys("down enter");
    }

    fn sign(&mut self, account: usize, signature: &str) {
        let account_id = self.backend.accounts()[account].id;
        let signature = signature.to_string();
        self.cx.update(|_, cx| {
            Preferences::update(cx, |preferences| {
                let signatures = &mut preferences.account_signatures;
                signatures.insert(account_id, signature.clone());
            })
        });
    }

    fn thread(&self, id: ThreadId) -> ThreadSummary {
        let everything = ThreadListQuery {
            inbox_filter: InboxFilterMode::ActiveAndDoneInline,
            ..ThreadListQuery::default()
        };
        let mut threads = self.backend.list_threads(&everything).into_iter();
        threads.find(|thread| thread.id == id).expect("thread")
    }

    fn has_event(&self, summary: &str) -> bool {
        let day = chrono::Duration::days(1);
        self.backend
            .list_calendar_occurrences(Utc::now() - day, Utc::now() + day * 2, true)
            .iter()
            .any(|event| event.summary == summary)
    }
}

fn settings_window(cx: &mut VisualTestContext) -> WindowHandle<SettingsWindow> {
    cx.update(|_, cx| {
        let mut windows = cx.windows().into_iter();
        windows.find_map(|window| window.downcast::<SettingsWindow>())
    })
    .expect("Settings is open")
}

#[gpui::test]
fn checking_from_the_palette_shows_the_update_in_settings_and_the_sidebar(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    register(cx);
    let runtime = cx.update(|cx| cx.global::<TokioRuntime>().handle());
    let fixture = runtime.block_on(Fixture::new());
    runtime.block_on(fixture.publish("1.1.0", &release_archive("1.1.0")));
    let data_dir = TempDir::new().expect("data folder");
    let updater = UpdaterController::new(
        Ok(fixture.updater()),
        data_dir.path().to_path_buf(),
        Arc::new(|_| Ok(())),
    );
    let updater = cx.update(|cx| updater.register(Arc::new(InMemoryDemoBackend::seeded()), cx));
    let mut app = open_workspace(cx);
    assert!(app.cx.debug_bounds("update-banner").is_none());

    app.keys("cmd-k");
    app.front().simulate_input("check for upd");
    app.keys("enter");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !updater.read_with(app.cx, |updater, _| {
        matches!(updater.status(), UpdateStatus::Available(_))
    }) {
        assert!(Instant::now() < deadline, "the check never finished");
        std::thread::sleep(Duration::from_millis(10));
        app.cx.run_until_parked();
    }

    let banner = app.cx.debug_bounds("update-banner").expect("banner");
    let footer = app.cx.debug_bounds("sidebar-footer").expect("footer");
    assert!(banner.bottom() <= footer.top() && banner.left() >= footer.left());
    assert!(banner.right() <= footer.right());

    let settings = settings_window(app.cx);
    let tab = settings.read_with(app.cx, |settings, _| settings.tab());
    assert_eq!(tab.ok(), Some(SettingsTab::General));
    let mut settings = VisualTestContext::from_window(settings.into(), app.cx);
    let window_height = settings.update(|window, _| window.viewport_size().height);
    let result = settings.debug_bounds("update-next-step").expect("button");
    assert!(
        result.bottom() <= window_height,
        "the result needs no scrolling"
    );
}

#[gpui::test]
fn demo_mode_says_that_it_does_not_update(cx: &mut TestAppContext) {
    register(cx);
    let mut app = open_workspace(cx);
    app.cx.dispatch_action(CheckForUpdates);
    assert_eq!(app.toasts(), ["Updates are off in demo mode"]);
}

#[gpui::test]
fn the_from_switcher_swaps_the_signature_until_the_user_changes_it(cx: &mut TestAppContext) {
    register(cx);
    let mut app = open_workspace(cx);
    app.sign(0, "Best,\nMin at Acme");
    app.sign(1, "민건");

    app.keys("cmd-n tab tab");
    app.front().simulate_input("Hello");
    let work = app.sender();
    assert_eq!(app.body(), "Hello\n\nBest,\nMin at Acme");
    app.send_from_next_account();
    assert_ne!(app.sender(), work);
    assert_eq!(app.body(), "Hello\n\n민건");
    app.front().simulate_input("!");
    assert_eq!(app.body(), "Hello!\n\n민건", "the caret stays in the text");

    app.sign(0, "Min, from the train");
    app.send_from_next_account();
    assert_eq!(app.sender(), work);
    assert_eq!(app.body(), "Hello!\n\nMin, from the train");

    app.keys("cmd-down");
    app.front().simulate_input(" (late)");
    app.send_from_next_account();
    app.send_from_next_account();
    app.send_from_next_account();
    assert_eq!(app.body(), "Hello!\n\nMin, from the train (late)");
}

#[gpui::test]
fn a_reopened_draft_still_swaps_its_signature(cx: &mut TestAppContext) {
    register(cx);
    let mut app = open_workspace(cx);
    app.sign(0, "Acme");
    app.sign(1, "Home");
    app.keys("cmd-n tab");
    app.front().simulate_input("Only a subject");
    app.keys("escape");
    app.click("folder-Drafts");
    let is_newest = app.workspace.read_with(app.cx, |ws, _| {
        ws.threads()[0].subject == "Only a subject"
            && ws.selected_thread_id() == Some(ws.threads()[0].id)
    });
    assert!(is_newest, "the saved draft is selected");

    app.keys("enter");
    assert_eq!(app.body(), "\n\nAcme");
    app.send_from_next_account();
    assert_eq!(app.body(), "\n\nHome");
}

#[gpui::test]
fn the_preview_follows_the_from_switcher(cx: &mut TestAppContext) {
    register(cx);
    let mut app = open_workspace(cx);
    app.sign(1, "Home");
    app.keys("cmd-n tab tab");
    app.front().simulate_input("Hello");
    app.keys("cmd-shift-p");
    app.send_from_next_account();

    let text = app.composer().read_with(app.cx, |composer, _| {
        blocks_to_plain_text(&composer.preview().expect("a preview").blocks)
    });
    assert_eq!(text, "Hello\n\nHome");
}

#[gpui::test]
fn undo_takes_back_mail_and_calendar_changes_in_reverse_order(cx: &mut TestAppContext) {
    register(cx);
    let mut app = open_workspace(cx);
    let selected = |app: &mut App| {
        app.workspace
            .read_with(app.cx, |ws, _| ws.selected_thread_id())
            .expect("a selected thread")
    };
    let archived = selected(&mut app);
    app.keys("e cmd-2 cmd-shift-n");
    app.front().simulate_input("Offsite");
    app.keys("enter cmd-1");
    let starred = selected(&mut app);
    let was_starred = app.thread(starred).is_starred;
    app.keys("s");
    let state = |app: &App| {
        (
            app.thread(archived).is_done_archived,
            app.has_event("Offsite"),
            app.thread(starred).is_starred != was_starred,
        )
    };
    assert_eq!(state(&app), (true, true, true));

    app.keys("cmd-z");
    assert_eq!(state(&app), (true, true, false));
    app.keys("cmd-z");
    assert_eq!(state(&app), (true, false, false), "from the Mail view");
    app.keys("cmd-2 cmd-z");
    assert_eq!(state(&app), (false, false, false), "from the Calendar view");
}

#[gpui::test]
fn undoing_a_sent_reply_opens_the_reply_again_wherever_the_main_window_is(cx: &mut TestAppContext) {
    register(cx);
    let mut app = open_workspace(cx);
    app.keys("r");
    app.front().simulate_input("On my way");
    app.keys("cmd-enter cmd-2");
    assert_eq!(app.mode(), WorkspaceMode::Calendar);
    app.keys("cmd-z");
    assert_eq!(app.mode(), WorkspaceMode::Calendar);
    assert!(app.body().starts_with("On my way"));
    assert!(app.front().debug_bounds("composer").is_some());
}

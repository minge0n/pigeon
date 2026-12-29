//! What reaches Pigeon from outside its windows: links, power changes, Quit, and a mailbox that
//! does not open.

#[path = "../../pigeon-connector/tests/support/mod.rs"]
mod servers;
mod support;

use std::cell::Cell;
use std::net::TcpListener;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use gpui::{Global, Modifiers, TestAppContext, VisualTestContext, WindowHandle, px};
use pigeon_connector::coordinator::{CoordinatorConfig, PowerFocusState};
use pigeon_connector::imap_smtp::ImapSmtpConfig;
use pigeon_core::markdown_mime::ComposeMode;
use pigeon_core::model::{AccountId, EmailAddress};
use pigeon_store::schema::DATABASE_FILE_NAME;
use pigeon_store::{MemoryCredentialVault, PimStore, StoreConfig, StoreError};
use pigeon_ui::alert_window::{AlertWindow, show_keychain_failure, show_store_failure};
use pigeon_ui::external_urls::{open_external_urls, receive_external_urls};
use pigeon_ui::lifecycle::{
    PowerChange, guard_quit, on_power_change, request_quit, track_power_focus,
};
use pigeon_ui::{
    ComposerDraftPayload, InMemoryDemoBackend, LaunchOptions, MailUiBackend, MailboxScope,
    OnboardingWindow, PigeonWorkspace, SettingsTab, SettingsWindow, SqliteMailUiBackend,
    ThreadListQuery, open_launch_window, show_settings,
};
use servers::imap_server::MailServer;
use servers::{auth, imap_config, quiet_config};
use support::names::{CONTINUE_WITHOUT_VAULT, VAULT};
use support::{Mailbox, eventually, wait_until};
use tempfile::TempDir;

const LINK: &str = "mailto:a@example.com,b@example.com?cc=c@example.com&subject=Hi%20there\
                    &body=Line1%0ALine2";

fn register(cx: &mut TestAppContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
}

fn launch(backend: Arc<dyn MailUiBackend>, cx: &mut TestAppContext) {
    cx.update(|cx| open_launch_window(backend, LaunchOptions::default(), cx).detach());
    cx.run_until_parked();
}

fn window<T: 'static>(cx: &mut TestAppContext) -> Option<WindowHandle<T>> {
    cx.run_until_parked();
    cx.update(|cx| {
        cx.windows()
            .into_iter()
            .find_map(|window| window.downcast::<T>())
    })
}

fn main_window(cx: &mut TestAppContext) -> WindowHandle<PigeonWorkspace> {
    window(cx).expect("the main window is open")
}

fn close<T: 'static>(window: WindowHandle<T>, cx: &mut TestAppContext) {
    window
        .update(cx, |_, window, _| window.remove_window())
        .expect("the window is open");
    cx.run_until_parked();
}

fn open_links(links: &[&str], cx: &mut TestAppContext) {
    let links: Vec<String> = links.iter().map(ToString::to_string).collect();
    cx.update(|cx| open_external_urls(&links, cx));
    cx.run_until_parked();
}

/// The recipients and the text of the newest message.
fn written(cx: &mut TestAppContext) -> Option<(Vec<String>, String)> {
    let composer = support::composer(cx)?;
    Some(composer.read_with(cx, |composer, cx| {
        let recipients = composer.recipients(cx).into_iter().map(|it| it.email);
        (recipients.collect(), composer.body_text(cx))
    }))
}

fn assert_link_is_open(cx: &mut TestAppContext) {
    let (recipients, body) = written(cx).expect("the link opens a message");
    assert_eq!(recipients, ["a@example.com", "b@example.com"]);
    assert!(body.starts_with("Line1\nLine2"), "{body:?}");
}

#[gpui::test]
fn a_link_that_starts_pigeon_waits_for_the_main_window(cx: &mut TestAppContext) {
    let (opened, urls) = async_channel::unbounded();
    opened.try_send(vec![LINK.to_string()]).expect("queue");
    register(cx);
    cx.update(|cx| receive_external_urls(urls, cx));
    cx.run_until_parked();
    assert!(window::<PigeonWorkspace>(cx).is_none(), "no mailbox yet");

    let backend = Arc::new(InMemoryDemoBackend::seeded());
    launch(backend.clone(), cx);
    assert_link_is_open(cx);

    assert!(
        window::<PigeonWorkspace>(cx).is_some(),
        "next to the main window"
    );
    let mut message = support::front(cx);
    message.simulate_input("P.S. ");
    message.simulate_keystrokes("escape");
    let drafts = backend.list_threads(&ThreadListQuery {
        scope: MailboxScope::UnifiedDrafts,
        ..ThreadListQuery::default()
    });
    let draft = drafts
        .iter()
        .find(|draft| draft.subject == "Hi there")
        .and_then(|draft| backend.load_thread_detail(draft.id))
        .expect("leaving the message saves it");
    assert_eq!(draft.messages[0].message.cc[0].email, "c@example.com");
}

#[gpui::test]
fn a_link_waits_until_the_first_account_is_connected(cx: &mut TestAppContext) {
    register(cx);
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    for account in backend.accounts() {
        backend.remove_account(account.id).expect("remove");
    }
    launch(backend.clone(), cx);
    let onboarding = window::<OnboardingWindow>(cx).expect("onboarding opens");
    open_links(&[LINK], cx);
    assert!(window::<PigeonWorkspace>(cx).is_none());

    let mut onboarding = VisualTestContext::from_window(onboarding.into(), cx);
    onboarding.simulate_input("min@fastmail.com");
    onboarding.simulate_keystrokes("enter");
    onboarding.simulate_input("app-password");
    onboarding.simulate_keystrokes("enter");
    assert_link_is_open(cx);
}

#[gpui::test]
fn a_link_opens_a_message_in_the_running_app(cx: &mut TestAppContext) {
    register(cx);
    launch(Arc::new(InMemoryDemoBackend::seeded()), cx);
    let calendar = main_window(cx);
    VisualTestContext::from_window(calendar.into(), cx).simulate_keystrokes("secondary-2");

    open_links(&["https://example.com", "mailto:", "pigeon://open", ""], cx);
    assert_eq!(written(cx), None);
    open_links(&[LINK], cx);
    assert_link_is_open(cx);

    support::front(cx).simulate_keystrokes("escape");
    assert_eq!(written(cx), None);
    close(main_window(cx), cx);
    open_links(&[LINK], cx);
    assert_link_is_open(cx);
}

#[gpui::test]
fn several_links_open_a_message_each(cx: &mut TestAppContext) {
    register(cx);
    launch(Arc::new(InMemoryDemoBackend::seeded()), cx);
    open_links(
        &["mailto:first@example.com", "mailto:second@example.com"],
        cx,
    );
    let mut addressed = Vec::new();
    while let Some((recipients, _)) = written(cx) {
        addressed.extend(recipients);
        support::front(cx).simulate_keystrokes("escape");
    }
    addressed.sort();
    assert_eq!(addressed, ["first@example.com", "second@example.com"]);
}

#[gpui::test]
fn accounts_sync_as_eagerly_as_the_app_and_the_mac_allow(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let backend = mailbox.backend(cx);
    cx.update(|cx| track_power_focus(backend.clone(), false, cx));
    launch(backend.clone(), cx);
    let main = main_window(cx);
    let set_active = |is_active: bool, cx: &mut TestAppContext| {
        let mut window = VisualTestContext::from_window(main.into(), cx);
        if is_active {
            window.update(|window, _| window.activate_window());
        } else {
            window.deactivate_window();
        }
        cx.run_until_parked();
    };
    let change = |change: PowerChange, cx: &mut TestAppContext| {
        cx.update(|cx| on_power_change(change, cx));
        cx.run_until_parked();
    };

    set_active(true, cx);
    assert_eq!(backend.power_focus(), PowerFocusState::Focused);
    set_active(false, cx);
    assert_eq!(backend.power_focus(), PowerFocusState::BackgroundAc);
    change(PowerChange::LowPowerMode(true), cx);
    assert_eq!(backend.power_focus(), PowerFocusState::BatteryLowPower);
    set_active(true, cx);
    assert_eq!(
        backend.power_focus(),
        PowerFocusState::Focused,
        "the user looks at it"
    );

    change(PowerChange::WillSleep, cx);
    assert_eq!(backend.power_focus(), PowerFocusState::BatteryLowPower);
    change(PowerChange::DidWake, cx);
    assert_eq!(backend.power_focus(), PowerFocusState::Focused);
    set_active(false, cx);
    change(PowerChange::LowPowerMode(false), cx);
    assert_eq!(backend.power_focus(), PowerFocusState::BackgroundAc);

    close(main, cx);
    launch(backend.clone(), cx);
    cx.update(|cx| show_settings(backend.clone(), SettingsTab::General, cx));
    let settings = window::<SettingsWindow>(cx).expect("Settings opens");
    settings
        .update(cx, |_, window, _| window.activate_window())
        .expect("Settings is open");
    cx.run_until_parked();
    assert_eq!(
        backend.power_focus(),
        PowerFocusState::Focused,
        "Settings is Pigeon too"
    );
}

/// The app with one account, and its servers, in a runtime that ends the way a process does.
struct ServedApp {
    server: MailServer,
    runtime: tokio::runtime::Runtime,
    backend: Arc<SqliteMailUiBackend>,
    account_id: AccountId,
    dir: TempDir,
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime")
}

fn connect(
    store: PimStore,
    account_id: AccountId,
    imap: ImapSmtpConfig,
    config: CoordinatorConfig,
    runtime: &tokio::runtime::Runtime,
) -> Arc<SqliteMailUiBackend> {
    let backend = SqliteMailUiBackend::new(store, runtime.handle().clone());
    backend
        .spawn_imap_caldav_coordinator(account_id, imap, auth(), None, config)
        .expect("start the account");
    Arc::new(backend)
}

/// How often the app was allowed to end.
struct Exits(Rc<Cell<usize>>);

impl Global for Exits {}

fn exits(cx: &mut TestAppContext) -> usize {
    cx.run_until_parked();
    cx.update(|cx| cx.global::<Exits>().0.get())
}

impl ServedApp {
    fn start(
        configure: impl FnOnce(&mut ImapSmtpConfig),
        config: CoordinatorConfig,
        cx: &mut TestAppContext,
    ) -> Self {
        register(cx);
        cx.executor().allow_parking();
        let runtime = runtime();
        let server = runtime.block_on(MailServer::start());
        let (dir, store, account_id) = servers::open_store();
        let mut imap = imap_config(&server);
        configure(&mut imap);
        let backend = connect(store, account_id, imap, config, &runtime);

        let count = Rc::new(Cell::new(0));
        let counted = count.clone();
        cx.update(|cx| {
            cx.set_global(Exits(count));
            let exit = Rc::new(move |_: &mut gpui::App| counted.set(counted.get() + 1));
            guard_quit(backend.clone(), exit, cx);
        });
        Self {
            server,
            runtime,
            backend,
            account_id,
            dir,
        }
    }

    fn send(&self, hold_secs: u16) {
        let draft = ComposerDraftPayload {
            account_id: self.account_id,
            draft_message_id: None,
            thread_id: None,
            mode: ComposeMode::New,
            to: vec![EmailAddress::new(None::<String>, "ann@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Last words".to_string(),
            in_reply_to: None,
            references: Vec::new(),
            markdown_body: "Bye".to_string(),
            html_body: None,
            signature_html: None,
            quoted_context: None,
            attachments: Vec::new(),
        };
        self.backend
            .enqueue_send(draft, Some(hold_secs))
            .expect("send");
    }

    /// Ends the process and opens Pigeon again, with servers that answer.
    fn reopen(self) -> Self {
        let Self {
            server,
            runtime: old_runtime,
            backend,
            account_id,
            dir,
        } = self;
        let runtime = runtime();
        server.stop();
        runtime.block_on(server.restart());
        drop(backend);
        old_runtime.shutdown_timeout(Duration::from_secs(5));

        let store = servers::open_store_in(&dir);
        store
            .recover_outbox_on_startup(Utc::now())
            .expect("recover the outbox");
        let imap = imap_config(&server);
        let backend = connect(store, account_id, imap, quiet_config(), &runtime);
        backend.trigger_sync(None).expect("sync");
        Self {
            server,
            runtime,
            backend,
            account_id,
            dir,
        }
    }
}

#[gpui::test]
fn leaving_pigeon_changes_how_often_its_accounts_ask_the_server(cx: &mut TestAppContext) {
    let often = Duration::from_millis(20);
    let config = CoordinatorConfig {
        background_ac_poll_interval: often,
        background_ac_status_interval: often,
        ..quiet_config()
    };
    let app = ServedApp::start(|_| {}, config, cx);
    cx.update(|cx| track_power_focus(app.backend.clone(), false, cx));
    launch(app.backend.clone(), cx);
    let mut main = VisualTestContext::from_window(main_window(cx).into(), cx);
    main.update(|window, _| window.activate_window());
    app.backend.trigger_sync(None).expect("sync");
    let mut asked = 0;
    wait_until(&mut main, "silence while Pigeon is in front", || {
        let before = std::mem::replace(&mut asked, app.server.log().len());
        std::thread::sleep(often * 10);
        asked > 0 && asked == before
    });

    main.deactivate_window();
    wait_until(&mut main, "frequent questions", || {
        app.server.log().len() > asked + 20
    });
}

fn ask_to_quit(cx: &mut TestAppContext) {
    cx.update(request_quit);
    cx.run_until_parked();
}

fn alert(cx: &mut TestAppContext) -> Option<(String, Vec<String>)> {
    let alert = window::<AlertWindow>(cx)?;
    alert
        .read_with(cx, |alert, _| {
            let buttons = alert.button_labels();
            let buttons = buttons.iter().map(ToString::to_string).collect();
            (alert.title().to_string(), buttons)
        })
        .ok()
}

fn assert_buttons_fit(cx: &mut TestAppContext) {
    let alert = window::<AlertWindow>(cx).expect("an alert is open");
    let mut alert = VisualTestContext::from_window(alert.into(), cx);
    let size = alert.update(|window, _| window.viewport_size());
    let width = size.width;
    let first = alert.debug_bounds("alert-button-0").expect("a button");
    let last = alert.debug_bounds("alert-button-2").expect("a button");
    assert!(
        first.left() >= px(24.0) && last.right() <= width - px(24.0),
        "{first:?} {last:?} {width:?}"
    );
    assert!(last.bottom() <= size.height - px(20.0), "{last:?} {size:?}");
}

fn press_in_alert(keystroke: &str, cx: &mut TestAppContext) {
    let alert = window::<AlertWindow>(cx).expect("an alert is open");
    VisualTestContext::from_window(alert.into(), cx).simulate_keystrokes(keystroke);
    cx.run_until_parked();
}

#[gpui::test]
fn quit_is_immediate_when_nothing_waits(cx: &mut TestAppContext) {
    let _app = ServedApp::start(|_| {}, quiet_config(), cx);
    ask_to_quit(cx);
    assert_eq!(exits(cx), 1);
    assert_eq!(alert(cx), None);
}

#[gpui::test]
fn quit_sends_held_mail_first_and_says_nothing_when_that_is_quick(cx: &mut TestAppContext) {
    let app = ServedApp::start(|_| {}, quiet_config(), cx);
    app.send(30);
    assert!(app.server.sent().is_empty(), "undo is still possible");
    ask_to_quit(cx);
    let ended = eventually(cx, "the app to end", |cx| {
        Some(exits(cx)).filter(|it| *it > 0)
    });
    assert_eq!(ended, 1);
    assert_eq!(app.server.sent().len(), 1);
    assert_eq!(alert(cx), None);
}

/// The main window is gone by the time Pigeon asks, so staying has to open it again.
#[gpui::test]
fn staying_open_brings_the_main_window_back_on_linux(cx: &mut TestAppContext) {
    cx.set_platform_info(gpui::PlatformInfo {
        os: gpui::OperatingSystem::Linux,
        target: gpui::PlatformTarget::Native,
    });
    // Takes the connection and never says a word.
    let silent = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = silent.local_addr().expect("address").port();
    let app = ServedApp::start(|imap| imap.smtp_port = port, quiet_config(), cx);
    app.send(0);
    launch(app.backend.clone(), cx);
    let main = main_window(cx);
    VisualTestContext::from_window(main.into(), cx).simulate_keystrokes("ctrl-w");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    let (title, _) = alert(cx).expect("the mail is still on its way");
    assert_eq!(title, "Sending your mail…");

    press_in_alert("escape", cx);
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(alert(cx), None);
    assert!(window::<PigeonWorkspace>(cx).is_some());
    assert_eq!(exits(cx), 0);
}

#[gpui::test]
fn quit_waits_for_a_slow_send_until_the_user_decides(cx: &mut TestAppContext) {
    // Takes the connection and never says a word.
    let silent = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = silent.local_addr().expect("address").port();
    let app = ServedApp::start(|imap| imap.smtp_port = port, quiet_config(), cx);
    app.send(0);

    ask_to_quit(cx);
    assert_eq!(
        alert(cx),
        None,
        "most sends end before anyone could read this"
    );
    cx.executor().advance_clock(Duration::from_secs(1));
    let (title, buttons) = alert(cx).expect("a slow send is explained");
    assert_eq!(title, "Sending your mail…");
    assert_eq!(buttons, ["Keep Pigeon Open", "Quit Now"]);
    ask_to_quit(cx);
    assert_eq!(
        cx.update(|cx| cx.windows().len()),
        1,
        "one notice is enough"
    );
    assert_eq!(exits(cx), 0);

    press_in_alert("escape", cx);
    assert_eq!((alert(cx), exits(cx)), (None, 0), "Pigeon stays open");

    ask_to_quit(cx);
    cx.executor().advance_clock(Duration::from_secs(1));
    press_in_alert("enter", cx);
    assert_eq!(exits(cx), 1);

    let app = app.reopen();
    wait_until(cx, "the interrupted message", || {
        app.server.sent().len() == 1
    });
    drop(silent);
}

#[gpui::test]
fn quit_asks_when_mail_cannot_leave_and_loses_nothing(cx: &mut TestAppContext) {
    let app = ServedApp::start(|_| {}, quiet_config(), cx);
    app.server.stop();
    app.send(30);
    ask_to_quit(cx);
    let (title, buttons) = eventually(cx, "a question", |cx| {
        alert(cx).filter(|(title, _)| title.contains("not sent"))
    });
    assert_eq!(title, "1 message is not sent yet");
    assert_eq!(buttons, ["Keep Pigeon Open", "Quit Anyway"]);
    assert_eq!(exits(cx), 0);

    let alert = window::<AlertWindow>(cx).expect("the question");
    let mut alert = VisualTestContext::from_window(alert.into(), cx);
    let leave = alert.debug_bounds("alert-button-1").expect("Quit Anyway");
    alert.simulate_click(leave.center(), Modifiers::none());
    assert_eq!(exits(cx), 1);

    let app = app.reopen();
    wait_until(cx, "the message that was left behind", || {
        app.server.sent().len() == 1
    });
}

fn open_store_at(dir: &Path) -> Result<PimStore, StoreError> {
    let config = StoreConfig::new(dir.join(DATABASE_FILE_NAME), dir.join("blobs"));
    PimStore::open(config, Arc::new(MemoryCredentialVault::new()))
}

#[gpui::test]
fn a_mailbox_that_does_not_open_is_explained_and_left_alone(cx: &mut TestAppContext) {
    register(cx);
    let newer = TempDir::new().expect("tempdir");
    drop(open_store_at(newer.path()).expect("a new mailbox"));
    let database = newer.path().join(DATABASE_FILE_NAME);
    let mut bytes = std::fs::read(&database).expect("read the database");
    // SQLite keeps `user_version` here.
    bytes[60..64].copy_from_slice(&9_999_u32.to_be_bytes());
    std::fs::write(&database, &bytes).expect("a newer version upgraded it");

    let damaged = TempDir::new().expect("tempdir");
    std::fs::write(
        damaged.path().join(DATABASE_FILE_NAME),
        b"not a database".repeat(512),
    )
    .expect("damage the database");

    for (dir, title, buttons) in [
        (
            &newer,
            "This mailbox needs a newer version of Pigeon",
            ["Quit", "Open Advanced Settings…", "Get the Latest Version"],
        ),
        (
            &damaged,
            "Pigeon couldn't open your mailbox",
            ["Show Data Folder", "Open Advanced Settings…", "Quit"],
        ),
    ] {
        let database = dir.path().join(DATABASE_FILE_NAME);
        let before = std::fs::read(&database).expect("read");
        let Err(err) = open_store_at(dir.path()) else {
            panic!("{title}: the mailbox opened");
        };
        let data_dir = dir.path().to_path_buf();
        cx.update(|cx| show_store_failure(&err, data_dir, |_| {}, cx).detach());
        assert_eq!(
            alert(cx),
            Some((title.to_string(), buttons.map(str::to_string).to_vec()))
        );
        assert_buttons_fit(cx);
        assert_eq!(std::fs::read(&database).expect("read"), before);
        close(window::<AlertWindow>(cx).expect("open"), cx);
    }

    let Err(err) = open_store_at(newer.path()) else {
        panic!("the mailbox opened");
    };
    cx.update(|cx| show_store_failure(&err, newer.path().to_path_buf(), |_| {}, cx).detach());
    press_in_alert("enter", cx);
    let page = cx.opened_url().expect("the download page opens");
    assert!(page.contains("/releases"), "{page}");
}

#[gpui::test]
fn passwords_stay_in_memory_only_after_the_user_agrees(cx: &mut TestAppContext) {
    register(cx);
    let agreed = Rc::new(Cell::new(false));
    let show = |cx: &mut TestAppContext| {
        let agreed = agreed.clone();
        let err = StoreError::Keychain("the login keychain is locked. ".repeat(12));
        cx.update(|cx| show_keychain_failure(&err, move |_| agreed.set(true), |_| {}, cx).detach());
        cx.run_until_parked();
    };
    show(cx);
    let (title, buttons) = alert(cx).expect("an alert");
    assert_eq!(title, format!("Pigeon can't use the {VAULT}"));
    assert_eq!(
        buttons,
        ["Quit", "Open Advanced Settings…", CONTINUE_WITHOUT_VAULT]
    );
    assert_buttons_fit(cx);
    press_in_alert("escape", cx);
    assert!(!agreed.get(), "Escape quits");

    press_in_alert("enter", cx);
    assert!(agreed.get());
    assert_eq!(alert(cx), None);
}

#[path = "../../pigeon-connector/tests/support/mod.rs"]
mod servers;
mod support;

use std::sync::Arc;

use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, px};
use pigeon_core::model::{AccountId, SyncProgress, SyncState};
use pigeon_ui::{InMemoryDemoBackend, MailUiBackend, SqliteMailUiBackend, TokioRuntime};
use servers::imap_server::MailServer;
use servers::{auth, imap_config, mail, quiet_config};
use support::{eventually, open_workspace};

const BAR: &str = "sync-progress-bar";
const FOOTER: &str = "sidebar-footer";

fn bounds(selector: &'static str, cx: &mut VisualTestContext) -> Bounds<Pixels> {
    cx.debug_bounds(selector).expect(selector)
}

#[gpui::test]
fn the_footer_counts_messages_and_folders_without_moving(cx: &mut TestAppContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let accounts: Vec<AccountId> = backend.accounts().iter().map(|it| it.id).collect();
    let (_, cx) = open_workspace(backend.clone(), cx);
    let footer = bounds(FOOTER, cx);
    let resting = bounds("Up to date", cx);
    let show = |state: SyncState, label: &'static str, cx: &mut VisualTestContext| {
        backend.set_sync_state(accounts[0], state);
        cx.run_until_parked();
        assert_eq!(bounds(FOOTER, cx), footer, "{label}");
        let line = bounds(label, cx);
        assert_eq!(line.top(), resting.top(), "{label}");
        assert_eq!(line.size.height, resting.size.height, "{label}");
        assert!(
            line.right() <= footer.right() - px(60.0),
            "{label}: {line:?}"
        );
    };
    let progress = |synced_messages, total_messages, folders_done| {
        SyncState::syncing(Some(SyncProgress {
            folder: Some("INBOX".to_string()),
            synced_messages,
            total_messages,
            folders_done,
            folders_total: 6,
        }))
    };

    show(SyncState::syncing(None), "Syncing…", cx);
    assert!(
        cx.debug_bounds(BAR).is_none(),
        "there is nothing to measure"
    );
    show(progress(0, None, 2), "Syncing Inbox (2/6)", cx);
    assert!(cx.debug_bounds(BAR).is_some());
    show(
        progress(420, Some(2140), 2),
        "Syncing Inbox · 420 / 2,140",
        cx,
    );
    let bar = bounds(BAR, cx);
    assert!(bar.top() >= resting.bottom() && bar.bottom() < footer.bottom());

    backend.set_sync_state(accounts[1], progress(80, Some(360), 1));
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("Syncing Inbox · 500 / 2,500").is_some(),
        "accounts that sync together are added up"
    );
    backend.set_sync_state(accounts[1], SyncState::Idle);

    show(SyncState::Idle, "Up to date", cx);
    assert!(cx.debug_bounds(BAR).is_none());
}

#[gpui::test]
fn a_first_sync_shows_its_progress_until_it_is_done(cx: &mut TestAppContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    cx.executor().allow_parking();
    let runtime = cx.update(|cx| cx.global::<TokioRuntime>().handle());
    let server = runtime.block_on(MailServer::start());
    for index in 0..400 {
        let id = format!("mail-{index}");
        server.deliver("INBOX", mail(&id, &id));
    }
    let (_dir, store, account_id) = servers::open_store();
    let backend = Arc::new(SqliteMailUiBackend::new(store, runtime));
    backend
        .spawn_imap_caldav_coordinator(
            account_id,
            imap_config(&server),
            auth(),
            None,
            quiet_config(),
        )
        .expect("start the account");
    let (_, cx) = open_workspace(backend.clone(), cx);

    backend.trigger_sync(None).expect("sync");
    let shown = |selector: &'static str, cx: &mut VisualTestContext| {
        eventually(cx, selector, |cx| {
            let window = cx.windows()[0];
            VisualTestContext::from_window(window, cx).debug_bounds(selector)
        })
    };
    shown(BAR, cx);
    shown("Up to date", cx);
    assert!(cx.debug_bounds(BAR).is_none());
    assert_eq!(server.count("INBOX"), 400);
}

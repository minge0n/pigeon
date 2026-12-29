mod support;

use std::sync::Arc;
use std::time::Duration;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, WindowHandle, px, size};
use pigeon_core::model::{InboxFilterMode, ThreadId};
use pigeon_ui::{
    InMemoryDemoBackend, MailUiBackend, PigeonWorkspace, Preferences, SettingsTab, SettingsWindow,
    show_settings,
};
use support::open_workspace;

const FILTERS: [(&str, InboxFilterMode); 4] = [
    ("filter-active", InboxFilterMode::ActiveOnly),
    ("filter-done", InboxFilterMode::DoneOnly),
    ("filter-inline", InboxFilterMode::ActiveAndDoneInline),
    ("filter-all", InboxFilterMode::All),
];

fn open(cx: &mut TestAppContext) -> (Entity<PigeonWorkspace>, &mut VisualTestContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    open_workspace(Arc::new(InMemoryDemoBackend::seeded()), cx)
}

fn click(selector: &'static str, cx: &mut VisualTestContext) {
    let bounds = cx.debug_bounds(selector).expect(selector);
    cx.simulate_click(bounds.center(), Modifiers::none());
    cx.run_until_parked();
}

fn listed(workspace: &Entity<PigeonWorkspace>, cx: &mut VisualTestContext) -> Vec<ThreadId> {
    workspace.read_with(cx, |ws, _| ws.threads().iter().map(|it| it.id).collect())
}

fn filter(workspace: &Entity<PigeonWorkspace>, cx: &mut VisualTestContext) -> InboxFilterMode {
    workspace.read_with(cx, |ws, _| ws.inbox_filter())
}

fn done_badge(thread_id: ThreadId) -> &'static str {
    Box::leak(format!("done-badge-{thread_id}").into_boxed_str())
}

#[gpui::test]
fn clicks_and_the_d_key_go_through_four_filters(cx: &mut TestAppContext) {
    let (workspace, cx) = open(cx);
    for (selector, mode) in FILTERS.into_iter().rev() {
        click(selector, cx);
        assert_eq!(filter(&workspace, cx), mode, "{selector}");
    }
    for (_, mode) in FILTERS.into_iter().cycle().skip(1).take(4) {
        cx.simulate_keystrokes("d");
        assert_eq!(filter(&workspace, cx), mode);
    }
}

#[gpui::test]
fn all_lists_more_than_the_inbox_and_its_archive(cx: &mut TestAppContext) {
    let (workspace, cx) = open(cx);
    click("filter-inline", cx);
    let inline = listed(&workspace, cx);
    click("filter-all", cx);
    let all = listed(&workspace, cx);
    assert!(inline.iter().all(|id| all.contains(id)));
    assert!(
        all.len() > inline.len(),
        "{} of {}",
        inline.len(),
        all.len()
    );
}

#[gpui::test]
fn done_mail_stays_in_all_with_a_badge_and_leaves_active(cx: &mut TestAppContext) {
    let (workspace, cx) = open(cx);
    let (kept, removed) = {
        let active = listed(&workspace, cx);
        (active[0], active[1])
    };
    click("filter-all", cx);
    workspace.update_in(cx, |ws, window, cx| ws.focus_primary(window, cx));
    let before = listed(&workspace, cx);
    assert_eq!(cx.debug_bounds(done_badge(kept)), None);
    let selected = workspace.read_with(cx, |ws, _| ws.selected_thread_id());
    assert_eq!(selected, Some(kept));

    cx.simulate_keystrokes("e");
    cx.run_until_parked();
    assert_eq!(listed(&workspace, cx), before, "nothing moves");
    assert!(cx.debug_bounds(done_badge(kept)).is_some());
    cx.simulate_keystrokes("e");
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds(done_badge(kept)), None, "reopened");

    click("filter-active", cx);
    cx.simulate_keystrokes("j e");
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    let active = listed(&workspace, cx);
    assert!(active.contains(&kept) && !active.contains(&removed));
}

#[gpui::test]
fn four_filters_fit_next_to_the_list_buttons(cx: &mut TestAppContext) {
    let (_, cx) = open(cx);
    for (keys, width, has_title) in [
        (&[][..], 1440.0, true),
        (&["secondary-shift-l"], 1440.0, true),
        (&["secondary-shift-l", "secondary-shift-d"], 1040.0, false),
    ] {
        for key in keys {
            cx.simulate_keystrokes(key);
        }
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.simulate_resize(size(px(width), px(700.0)));
        cx.run_until_parked();
        let pane = cx.debug_bounds("thread-list-pane").expect("the list");
        let last = cx.debug_bounds("filter-all").expect("the last filter");
        assert!(
            last.right() <= pane.right() - px(66.0),
            "{width}: {last:?} in {pane:?}"
        );
        assert_eq!(
            cx.debug_bounds("list-title").is_some(),
            has_title,
            "{width}"
        );
    }
}

#[gpui::test]
fn settings_choose_what_the_inbox_opens_on(cx: &mut TestAppContext) {
    let (workspace, cx) = open(cx);
    let backend: Arc<dyn MailUiBackend> = Arc::new(InMemoryDemoBackend::seeded());
    cx.update(|_, cx| show_settings(backend, SettingsTab::General, cx));
    cx.run_until_parked();
    let settings: WindowHandle<SettingsWindow> = cx
        .update(|_, cx| {
            let mut windows = cx.windows().into_iter();
            windows.find_map(|window| window.downcast())
        })
        .expect("Settings opens");
    let mut settings = VisualTestContext::from_window(settings.into(), cx);
    let all = settings
        .debug_bounds("filter-All Mail")
        .expect("the fourth choice");
    settings.simulate_click(all.center(), Modifiers::none());
    settings.run_until_parked();

    let saved = cx.update(|_, cx| Preferences::get(cx).inbox_filter);
    assert_eq!(saved, InboxFilterMode::All);
    assert_eq!(filter(&workspace, cx), InboxFilterMode::All);
}

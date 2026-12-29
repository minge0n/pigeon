mod support;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Entity, EntityInputHandler, KeybindingKeystroke, MenuItem, Modifiers, OwnedMenuItem,
    TestAppContext, VisualTestContext, point, px,
};
use pigeon_core::model::InboxFilterMode;
use pigeon_ui::{
    ComposerWindow, EventEditorWindow, InMemoryDemoBackend, LaunchOptions, MailUiBackend,
    MenuState, PigeonWorkspace, ThreadListDensity, WorkspaceMode, app_menus,
};

fn open_workspace(
    cx: &mut TestAppContext,
    backend: impl FnOnce(&mut TestAppContext) -> Arc<dyn MailUiBackend>,
) -> (Entity<PigeonWorkspace>, &mut VisualTestContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register Pigeon UI"));
    let backend = backend(cx);
    let (workspace, cx) = cx.add_window_view(|window, cx| {
        PigeonWorkspace::new(backend, LaunchOptions::default(), window, cx)
    });
    cx.run_until_parked();
    (workspace, cx)
}

fn advance_and_redraw(cx: &mut VisualTestContext, duration: Duration) {
    cx.executor().advance_clock(duration);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

fn demo_backend(_: &mut TestAppContext) -> Arc<dyn MailUiBackend> {
    Arc::new(InMemoryDemoBackend::seeded())
}

fn selected(workspace: &Entity<PigeonWorkspace>, cx: &mut VisualTestContext) -> Option<String> {
    workspace.read_with(cx, |ws, _| ws.selected_thread_id().map(|id| id.to_string()))
}

#[gpui::test]
async fn single_key_triage_moves_marks_done_and_undoes(cx: &mut TestAppContext) {
    let (workspace, cx) = open_workspace(cx, demo_backend);
    let first = selected(&workspace, cx).expect("demo inbox selects its first thread");

    cx.simulate_keystrokes("j");
    let second = selected(&workspace, cx).expect("j selects the next thread");
    assert_ne!(first, second);
    cx.simulate_keystrokes("k");
    assert_eq!(selected(&workspace, cx).as_deref(), Some(first.as_str()));

    let starred_before = workspace.read_with(cx, |ws, _| ws.threads()[0].is_starred);
    cx.simulate_keystrokes("s");
    let starred_after = workspace.read_with(cx, |ws, _| ws.threads()[0].is_starred);
    assert_ne!(starred_before, starred_after, "s toggles the star");

    let first_id = workspace.read_with(cx, |ws, _| ws.threads()[0].id);
    cx.simulate_keystrokes("e");
    workspace.read_with(cx, |ws, _| {
        assert!(
            ws.threads().iter().all(|thread| thread.id != first_id),
            "a done conversation leaves the Active list at once"
        );
        assert_ne!(
            ws.selected_thread_id(),
            Some(first_id),
            "selection advances"
        );
    });
    cx.simulate_keystrokes("secondary-z");
    assert!(
        workspace.read_with(cx, |ws, _| ws.threads().iter().any(|t| t.id == first_id)),
        "secondary-z reopens the thread"
    );

    cx.simulate_keystrokes("d");
    assert_eq!(
        workspace.read_with(cx, |ws, _| ws.inbox_filter()),
        InboxFilterMode::DoneOnly
    );
}

#[gpui::test]
async fn ultra_dense_toggle_keeps_navigation_working(cx: &mut TestAppContext) {
    let (workspace, cx) = open_workspace(cx, demo_backend);
    cx.simulate_keystrokes("secondary-shift-l");
    assert_eq!(
        workspace.read_with(cx, |ws, _| ws.density()),
        ThreadListDensity::UltraDense
    );
    let before = selected(&workspace, cx);
    cx.simulate_keystrokes("down");
    assert_ne!(selected(&workspace, cx), before);
    cx.simulate_keystrokes("secondary-shift-l");
    assert_eq!(
        workspace.read_with(cx, |ws, _| ws.density()),
        ThreadListDensity::Compact
    );
}

#[gpui::test]
async fn calendar_mode_owns_focus_and_ignores_mail_keys(cx: &mut TestAppContext) {
    let (workspace, cx) = open_workspace(cx, demo_backend);
    let before = selected(&workspace, cx);
    cx.simulate_keystrokes("secondary-2");
    assert_eq!(
        workspace.read_with(cx, |ws, _| ws.mode()),
        WorkspaceMode::Calendar
    );

    cx.simulate_keystrokes("j e");
    assert_eq!(
        selected(&workspace, cx),
        before,
        "mail triage keys are inert in Calendar"
    );

    cx.simulate_keystrokes("secondary-k");
    assert!(workspace.read_with(cx, |ws, _| ws.is_palette_open()));
    cx.simulate_keystrokes("escape");
    cx.simulate_keystrokes("secondary-1 j");
    assert_ne!(
        selected(&workspace, cx),
        before,
        "focus returns from the palette to a mounted handle so keys keep working"
    );
}

#[gpui::test]
async fn palette_choseong_query_runs_the_command_and_restores_focus(cx: &mut TestAppContext) {
    let (workspace, cx) = open_workspace(cx, demo_backend);
    cx.simulate_keystrokes("secondary-k");
    cx.simulate_input("ㅋㄹㄷ");
    let highlighted = workspace.read_with(cx, |ws, cx| {
        ws.palette()
            .expect("palette open")
            .read(cx)
            .highlighted_label()
    });
    assert_eq!(highlighted, Some("Go to Calendar"));

    cx.simulate_keystrokes("enter");
    workspace.read_with(cx, |ws, _| {
        assert!(!ws.is_palette_open());
        assert_eq!(ws.mode(), WorkspaceMode::Calendar);
    });

    cx.simulate_keystrokes("secondary-1");
    let before = selected(&workspace, cx);
    cx.simulate_keystrokes("j");
    assert_ne!(selected(&workspace, cx), before);
}

#[gpui::test]
async fn typing_in_search_never_fires_shortcuts(cx: &mut TestAppContext) {
    let (workspace, cx) = open_workspace(cx, demo_backend);
    let before = selected(&workspace, cx);
    cx.simulate_keystrokes("/");
    assert!(workspace.read_with(cx, |ws, _| ws.is_search_open()));

    cx.simulate_input("ejdk");
    workspace.read_with(cx, |ws, cx| {
        assert_eq!(ws.search_input().read(cx).text(), "ejdk");
        assert_eq!(ws.inbox_filter(), InboxFilterMode::ActiveOnly);
        assert!(ws.threads().iter().all(|thread| !thread.is_done_archived));
    });

    cx.simulate_keystrokes("escape");
    assert!(workspace.read_with(cx, |ws, _| !ws.is_search_open()));
    assert_eq!(selected(&workspace, cx), before);
    cx.simulate_keystrokes("j");
    assert_ne!(selected(&workspace, cx), before);
}

#[gpui::test]
async fn reduced_motion_renders_panel_end_state_immediately(cx: &mut TestAppContext) {
    let (_workspace, cx) = open_workspace(cx, demo_backend);
    let open_width = cx
        .debug_bounds("sidebar-panel")
        .expect("sidebar panel rendered")
        .size
        .width;
    assert!(open_width > px(200.0));

    cx.simulate_keystrokes("secondary-\\");
    advance_and_redraw(cx, Duration::from_millis(80));
    let mid = cx
        .debug_bounds("sidebar-panel")
        .expect("panel still mounted")
        .size
        .width;
    assert!(
        mid > px(0.0) && mid < open_width,
        "the sidebar is mid-transition after 80ms, got {mid:?}"
    );
    advance_and_redraw(cx, Duration::from_millis(400));
    let closed = cx
        .debug_bounds("sidebar-panel")
        .expect("panel still mounted")
        .size
        .width;
    assert_eq!(closed, px(0.0));

    cx.update(|_, cx| cx.set_reduce_motion(true));
    cx.simulate_keystrokes("secondary-\\");
    cx.run_until_parked();
    let reopened = cx
        .debug_bounds("sidebar-panel")
        .expect("panel mounted")
        .size
        .width;
    assert_eq!(
        reopened, open_width,
        "reduced motion jumps straight to the end state"
    );
}

#[gpui::test]
async fn collapsed_sidebar_moves_its_controls_past_the_window_buttons(cx: &mut TestAppContext) {
    let (workspace, cx) = open_workspace(cx, demo_backend);
    cx.update(|_, cx| cx.set_reduce_motion(true));
    for toolbar in ["sidebar-toolbar", "list-toolbar", "reader-toolbar"] {
        let bounds = cx.debug_bounds(toolbar).expect("toolbar rendered");
        assert_eq!(bounds.top(), px(0.0), "{toolbar}");
        assert_eq!(bounds.size.height, px(44.0), "{toolbar}");
    }
    assert!(cx.debug_bounds("collapsed-toolbar-controls").is_none());

    cx.simulate_keystrokes("secondary-\\");
    let controls = cx
        .debug_bounds("collapsed-toolbar-controls")
        .expect("controls move to the content toolbar");
    let window_buttons = if cfg!(target_os = "macos") {
        84.0
    } else {
        12.0
    };
    assert!(
        controls.left() >= px(window_buttons),
        "clear of the window buttons"
    );
    assert!(controls.bottom() <= px(44.0));
    let list = cx.debug_bounds("thread-list-pane").expect("list rendered");
    assert_eq!(list.left(), px(0.0));
    assert!(
        controls.right() <= list.right(),
        "controls fit above the list"
    );

    let toggle = controls.origin + point(px(14.0), controls.size.height / 2.0);
    cx.simulate_click(toggle, Modifiers::none());
    assert!(
        workspace.read_with(cx, |ws, _| ws.is_sidebar_open()),
        "a press on a toolbar button clicks it and does not drag the window"
    );
    cx.simulate_keystrokes("secondary-\\");

    cx.simulate_keystrokes("secondary-2");
    assert_eq!(
        workspace.read_with(cx, |ws, _| ws.mode()),
        WorkspaceMode::Calendar
    );
    let toolbar = cx
        .debug_bounds("calendar-toolbar")
        .expect("calendar toolbar rendered");
    assert_eq!((toolbar.left(), toolbar.top()), (px(0.0), px(0.0)));

    cx.simulate_keystrokes("secondary-1 secondary-shift-d");
    let my_day = cx.debug_bounds("my-day-toolbar").expect("My Day rendered");
    assert_eq!(my_day.size.height, px(44.0));
    let before = selected(&workspace, cx);
    cx.simulate_keystrokes("j");
    assert_ne!(selected(&workspace, cx), before);
}

#[gpui::test]
async fn the_sidebar_leads_with_what_the_mode_creates(cx: &mut TestAppContext) {
    let (_, cx) = open_workspace(cx, demo_backend);
    for keys in ["secondary-1", "secondary-2"] {
        cx.simulate_keystrokes(keys);
        advance_and_redraw(cx, Duration::from_millis(400));
        let toolbar = cx.debug_bounds("sidebar-toolbar").expect("the toolbar");
        let create = cx.debug_bounds("create").expect("the button");
        let switcher = cx.debug_bounds("mode-switcher").expect("the switcher");
        assert!(create.top() > toolbar.bottom(), "{keys}");
        assert!(create.bottom() <= switcher.top(), "{keys}");
        assert_eq!(
            (create.left(), create.right(), create.size.height),
            (switcher.left(), switcher.right(), switcher.size.height),
            "{keys}: the two line up"
        );
    }

    support::click(cx, "create");
    assert_eq!(support::windows_of::<EventEditorWindow>(cx).len(), 1);
    assert_eq!(support::windows_of::<ComposerWindow>(cx).len(), 0);
    cx.simulate_keystrokes("secondary-1");
    support::click(cx, "create");
    assert_eq!(support::windows_of::<ComposerWindow>(cx).len(), 1);
}

#[gpui::test]
async fn message_menu_shortcuts_cannot_reach_a_thread_while_writing(cx: &mut TestAppContext) {
    let (workspace, cx) = open_workspace(cx, demo_backend);
    let thread_count =
        |cx: &mut VisualTestContext| workspace.read_with(cx, |ws, _| ws.threads().len());
    let before = thread_count(cx);

    cx.simulate_keystrokes("r");
    let mut reply = support::front(cx);
    reply.simulate_input("half a thought");
    reply.simulate_keystrokes("secondary-backspace");
    let composer = support::composer(cx).expect("reply open");
    let body = composer.read_with(cx, |composer, cx| composer.body_text(cx));
    let left = if cfg!(target_os = "macos") {
        ""
    } else {
        "half a "
    };
    assert_eq!(body, left, "the line on macOS, and a word elsewhere");
    let is_available =
        reply.update(|window, cx| window.is_action_available(&pigeon_ui::actions::MoveToTrash, cx));
    assert!(
        !is_available,
        "the menu dims Move to Trash while a reply has focus"
    );
    assert_eq!(thread_count(cx), before);

    reply.simulate_keystrokes("escape");
    cx.simulate_keystrokes("secondary-backspace");
    assert_eq!(thread_count(cx), before - 1);
    cx.simulate_keystrokes("secondary-z secondary-k");
    cx.simulate_input("mark done");
    cx.simulate_keystrokes("enter");
    advance_and_redraw(cx, Duration::from_millis(700));
    assert_eq!(
        thread_count(cx),
        before - 1,
        "the palette still runs message commands"
    );
}

#[gpui::test]
async fn folder_keys_stay_text_while_someone_types(cx: &mut TestAppContext) {
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let ui_backend = backend.clone();
    let (workspace, cx) = open_workspace(cx, |_| ui_backend);
    let spam_before = backend.folder_counts().spam;
    let is_untouched = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |ws, _| ws.folder_picker().is_none())
            && backend.folder_counts().spam == spam_before
    };

    cx.simulate_keystrokes("/ v !");
    workspace.read_with(cx, |ws, cx| {
        assert_eq!(ws.search_input().read(cx).text(), "v!");
    });
    assert!(is_untouched(cx));
    let search = workspace.read_with(cx, |ws, _| ws.search_input().clone());
    search.update_in(cx, |input, window, cx| {
        input.replace_and_mark_text_in_range(None, "하", Some(1..1), window, cx);
    });
    cx.simulate_keystrokes("v !");
    assert!(is_untouched(cx), "a syllable is still being composed");
    cx.simulate_keystrokes("escape escape");

    cx.simulate_keystrokes("secondary-n");
    let mut message = support::front(cx);
    message.simulate_keystrokes("tab tab v !");
    let composer = support::composer(cx).expect("a new message");
    let body = composer.read_with(cx, |composer, cx| composer.body_text(cx));
    assert!(body.starts_with("v!"), "{body:?}");
    assert!(is_untouched(cx));
    message.simulate_keystrokes("escape");

    cx.simulate_keystrokes("v");
    assert!(workspace.read_with(cx, |ws, _| ws.folder_picker().is_some()));
    cx.simulate_keystrokes("escape !");
    assert_eq!(backend.folder_counts().spam, spam_before + 1);
}

#[cfg(target_os = "macos")]
#[gpui::test]
async fn original_html_answers_to_its_command_key_only(cx: &mut TestAppContext) {
    let (workspace, cx) = open_workspace(cx, demo_backend);
    cx.simulate_keystrokes("v");
    assert!(cx.debug_bounds("sandboxed-webview-slot").is_some());
    assert!(workspace.read_with(cx, |ws, _| ws.folder_picker().is_some()));
    cx.simulate_keystrokes("escape secondary-shift-o");
    assert!(cx.debug_bounds("sandboxed-webview-slot").is_none());
    cx.simulate_keystrokes("secondary-shift-o");
    assert!(cx.debug_bounds("sandboxed-webview-slot").is_some());
}

fn menu_names(cx: &mut VisualTestContext) -> Vec<String> {
    cx.update(|_, cx| cx.get_menus())
        .expect("a menu bar")
        .into_iter()
        .flat_map(|menu| menu.items)
        .filter_map(|item| match item {
            OwnedMenuItem::Action { name, .. } => Some(name),
            _ => None,
        })
        .collect()
}

#[gpui::test]
async fn the_menu_bar_names_what_each_command_will_do(cx: &mut TestAppContext) {
    let (_workspace, cx) = open_workspace(cx, demo_backend);
    cx.update(|window, _| window.activate_window());
    cx.simulate_keystrokes("j");
    let has = |name: &str, cx: &mut VisualTestContext| menu_names(cx).iter().any(|it| it == name);
    for (keys, before, after) in [
        ("s", "Star", "Unstar"),
        ("secondary-\\", "Hide Sidebar", "Show Sidebar"),
    ] {
        let (first, second) = if has(before, cx) {
            (before, after)
        } else {
            (after, before)
        };
        assert!(has(first, cx) && !has(second, cx), "{first} before {keys}");
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
        assert!(has(second, cx) && !has(first, cx), "{second} after {keys}");
    }
}

#[gpui::test]
fn every_menu_shortcut_is_a_unique_command_key(cx: &mut TestAppContext) {
    cx.update(|cx| {
        pigeon_ui::register_ui(cx).expect("register Pigeon UI");
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        let mut owners: HashMap<String, String> = HashMap::new();
        for menu in app_menus(MenuState::default()) {
            for item in menu.items {
                let MenuItem::Action { name, action, .. } = item else {
                    continue;
                };
                let Some(first) = keymap.bindings_for_action(action.as_ref()).next() else {
                    continue;
                };
                let stroke: &KeybindingKeystroke = &first.keystrokes()[0];
                assert!(
                    stroke.modifiers().secondary(cx),
                    "{name:?} would take the bare key {stroke:?} from the whole app"
                );
                let shortcut = format!("{:?} {}", stroke.modifiers(), stroke.key());
                if let Some(owner) = owners.insert(shortcut.clone(), name.to_string()) {
                    panic!("{owner:?} and {name:?} share {shortcut}");
                }
            }
        }
    });
}

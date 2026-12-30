//! Changing shortcuts in Settings, and what follows the change.

mod support;

use std::path::Path;
use std::sync::Arc;

use gpui::{
    Entity, MenuItem, OperatingSystem, PlatformInfo, PlatformTarget, TestAppContext,
    VisualTestContext, px,
};
use pigeon_ui::preferences::PREFERENCES_FILE_NAME;
use pigeon_ui::{
    InMemoryDemoBackend, MenuState, PigeonWorkspace, Preferences, SettingsTab, SettingsWindow,
    ThreadListDensity, WorkspaceMode, app_menus,
};
use support::{
    click, front, open_demo, open_settings, preferences, press, settle, shows, windows_of,
};
use tempfile::TempDir;

struct Pigeon {
    workspace: Entity<PigeonWorkspace>,
    main: VisualTestContext,
    settings: VisualTestContext,
}

/// The main window, with Settings open on its shortcuts.
fn open(cx: &mut TestAppContext) -> Pigeon {
    let backend = InMemoryDemoBackend::seeded();
    let (workspace, main) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    let main = main.clone();
    let (_, settings) = open_settings(Arc::new(backend), SettingsTab::Shortcuts, cx);
    settings.simulate_resize(gpui::size(px(900.0), px(4000.0)));
    main.run_until_parked();
    Pigeon {
        workspace,
        main,
        settings,
    }
}

fn record(settings: &mut VisualTestContext, id: &str, keys: &str) {
    click(settings, &format!("keycap-{id}"));
    assert!(shows(settings, "shortcut-recording"), "{id} listens");
    settings.simulate_keystrokes(keys);
}

fn saved(cx: &mut TestAppContext) -> Vec<(String, String)> {
    preferences(cx).custom_shortcuts.into_iter().collect()
}

fn pair(id: &str, keys: &str) -> (String, String) {
    (id.to_string(), keys.to_string())
}

fn is_palette_open(pigeon: &Pigeon) -> bool {
    pigeon
        .workspace
        .read_with(&pigeon.main, |it, _| it.is_palette_open())
}

#[gpui::test]
fn a_new_shortcut_works_at_once_in_place_of_the_old_one(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    assert!(!shows(&mut pigeon.settings, "shortcuts-reset-all"));

    record(&mut pigeon.settings, "palette", "secondary-shift-y");
    assert!(!shows(&mut pigeon.settings, "shortcut-recording"));
    assert_eq!(saved(cx), [pair("palette", "secondary-shift-y")]);
    assert!(shows(&mut pigeon.settings, "keys-palette-⇧⌘Y"));
    assert!(shows(&mut pigeon.settings, "shortcut-customized-palette"));

    pigeon.main.simulate_keystrokes("secondary-k");
    assert!(!is_palette_open(&pigeon), "the old key does nothing");
    pigeon.main.simulate_keystrokes("secondary-shift-y");
    assert!(is_palette_open(&pigeon));
}

#[gpui::test]
fn a_single_key_can_move_to_another_key(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    record(&mut pigeon.settings, "done.quick", "y");
    let count = |pigeon: &Pigeon| {
        pigeon
            .workspace
            .read_with(&pigeon.main, |it, _| it.threads().len())
    };
    let before = count(&pigeon);
    pigeon.main.simulate_keystrokes("e");
    assert_eq!(count(&pigeon), before);
    pigeon.main.simulate_keystrokes("y");
    assert_eq!(count(&pigeon), before - 1);
}

#[gpui::test]
fn the_palette_names_the_new_keys(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    pigeon.main.simulate_keystrokes("secondary-k");
    assert!(shows(&mut pigeon.main, "palette-keys-Snooze-H"));
    record(&mut pigeon.settings, "snooze.quick", "z");
    assert!(shows(&mut pigeon.main, "palette-keys-Snooze-Z"));
    assert!(!shows(&mut pigeon.main, "palette-keys-Snooze-H"));
}

fn hover(main: &mut VisualTestContext, button: &'static str) {
    settle(main);
    let button = main.debug_bounds(button).expect("the button").center();
    main.simulate_mouse_move(button, None, gpui::Modifiers::none());
    settle(main);
}

#[gpui::test]
fn the_tooltips_of_the_list_name_the_new_keys(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    cx.update(|cx| Preferences::update(cx, |it| it.thread_list_width = Some(460.0)));
    pigeon
        .main
        .simulate_resize(gpui::size(px(1500.0), px(900.0)));
    hover(&mut pigeon.main, "list-search");
    assert!(shows(&mut pigeon.main, "tooltip-Search-⌘F"));
    hover(&mut pigeon.main, "list-density");
    assert!(shows(&mut pigeon.main, "tooltip-Compact list-⇧⌘L"));

    record(&mut pigeon.settings, "search", "secondary-shift-y");
    record(&mut pigeon.settings, "density", "secondary-l");
    hover(&mut pigeon.main, "list-search");
    assert!(shows(&mut pigeon.main, "tooltip-Search-⇧⌘Y"));
    hover(&mut pigeon.main, "list-density");
    assert!(shows(&mut pigeon.main, "tooltip-Compact list-⌘L"));
}

/// Every binding is made again after a change, so the ones that nobody can change must come back.
#[gpui::test]
fn text_fields_and_menus_keep_their_keys_after_a_change(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    record(&mut pigeon.settings, "new-message", "secondary-shift-y");
    pigeon.main.simulate_keystrokes("/");
    let search = |pigeon: &Pigeon| {
        pigeon.workspace.read_with(&pigeon.main, |it, cx| {
            it.search_input().read(cx).text().to_string()
        })
    };
    pigeon.main.simulate_input("one two");
    pigeon.main.simulate_keystrokes("backspace left");
    pigeon.main.simulate_input("!");
    assert_eq!(search(&pigeon), "one t!w");
    pigeon
        .main
        .simulate_keystrokes("secondary-a secondary-c right secondary-v secondary-z");
    assert_eq!(search(&pigeon), "one t!w");
    pigeon.main.simulate_keystrokes("secondary-v");
    assert_eq!(search(&pigeon), "one t!wone t!w");

    pigeon
        .main
        .simulate_keystrokes("escape secondary-k down enter");
    assert!(!is_palette_open(&pigeon), "the arrows and Return still run");
    pigeon.main.simulate_keystrokes("secondary-shift-y");
    assert_eq!(windows_of::<pigeon_ui::ComposerWindow>(cx).len(), 1);
    let mut message = front(cx);
    message.simulate_keystrokes("escape");
    assert!(windows_of::<pigeon_ui::ComposerWindow>(cx).is_empty());
}

#[gpui::test]
fn a_key_in_use_moves_only_after_a_yes(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    record(&mut pigeon.settings, "reply.quick", "e");
    assert!(shows(
        &mut pigeon.settings,
        "shortcut-conflict-Mark done or reopen"
    ));
    assert_eq!(saved(cx), []);

    pigeon.settings.simulate_keystrokes("escape");
    assert!(!shows(&mut pigeon.settings, "shortcut-replace"));
    assert_eq!(saved(cx), []);

    record(&mut pigeon.settings, "reply.quick", "e");
    click(&mut pigeon.settings, "shortcut-replace");
    assert_eq!(
        saved(cx),
        [pair("done.quick", ""), pair("reply.quick", "e")]
    );
    assert!(shows(&mut pigeon.settings, "keys-reply.quick-E"));
    assert!(shows(&mut pigeon.settings, "keys-done.quick-none"));
    pigeon.main.simulate_keystrokes("e");
    assert_eq!(windows_of::<pigeon_ui::ComposerWindow>(cx).len(), 1);
}

#[gpui::test]
fn the_keyboard_can_answer_whether_to_replace(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    record(&mut pigeon.settings, "palette", "secondary-r");
    for key in ["tab", "tab", "enter"] {
        press(&mut pigeon.settings, key);
    }
    assert_eq!(
        saved(cx),
        [pair("palette", "secondary-r"), pair("sync", "")]
    );
}

/// A shortcut that got lost to another one takes its key back only after a question.
#[gpui::test]
fn a_reset_asks_before_it_takes_a_key_back(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    record(&mut pigeon.settings, "reply.quick", "e");
    click(&mut pigeon.settings, "shortcut-replace");

    click(&mut pigeon.settings, "shortcut-reset-done");
    assert!(shows(&mut pigeon.settings, "shortcut-conflict-Reply"));
    assert_eq!(saved(cx).len(), 2);
    click(&mut pigeon.settings, "shortcut-replace");
    assert_eq!(saved(cx), [pair("reply.quick", "")]);
    click(&mut pigeon.settings, "shortcut-reset-reply");
    assert_eq!(saved(cx), []);
}

#[gpui::test]
fn keys_only_conflict_where_both_work(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    // Formatting works in a message, and stars work in the main window.
    record(&mut pigeon.settings, "bold", "secondary-shift-s");
    assert_eq!(saved(cx), [pair("bold", "secondary-shift-s")]);
    // A new message starts from both.
    record(&mut pigeon.settings, "new-message", "secondary-i");
    assert!(shows(&mut pigeon.settings, "shortcut-conflict-Italic"));
}

#[gpui::test]
fn resets_bring_the_defaults_back(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    record(&mut pigeon.settings, "palette", "secondary-l");
    record(&mut pigeon.settings, "snooze.quick", "z");

    click(&mut pigeon.settings, "shortcut-reset-palette");
    assert_eq!(saved(cx), [pair("snooze.quick", "z")]);
    pigeon.main.simulate_keystrokes("secondary-l");
    assert!(!is_palette_open(&pigeon));
    pigeon.main.simulate_keystrokes("secondary-k");
    assert!(is_palette_open(&pigeon));

    click(&mut pigeon.settings, "shortcuts-reset-all");
    assert_eq!(saved(cx), []);
    assert!(shows(&mut pigeon.settings, "keys-snooze.quick-H"));
    assert!(!shows(&mut pigeon.settings, "shortcuts-reset-all"));
}

#[gpui::test]
fn recording_ends_without_a_change(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    record(&mut pigeon.settings, "palette", "escape");
    assert!(!shows(&mut pigeon.settings, "shortcut-recording"));
    assert_eq!(windows_of::<SettingsWindow>(cx).len(), 1);

    record(&mut pigeon.settings, "palette", "shift");
    assert!(
        shows(&mut pigeon.settings, "shortcut-recording"),
        "a modifier alone is not a shortcut yet"
    );
    click(&mut pigeon.settings, "tab-General");
    click(&mut pigeon.settings, "tab-Shortcuts");
    assert!(!shows(&mut pigeon.settings, "shortcut-recording"));
    assert_eq!(saved(cx), []);
    assert!(shows(&mut pigeon.settings, "keys-palette-⌘K"));
}

/// The key that was pressed to record must not also press the focused control.
#[gpui::test]
fn the_keyboard_alone_can_change_a_shortcut(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    click(&mut pigeon.settings, "keycap-attachment-preview.quick");
    press(&mut pigeon.settings, "space");
    assert!(
        !shows(&mut pigeon.settings, "shortcut-recording"),
        "its own key changes nothing and ends the recording"
    );
    press(&mut pigeon.settings, "enter");
    assert!(shows(&mut pigeon.settings, "shortcut-recording"));
    press(&mut pigeon.settings, "o");
    assert_eq!(saved(cx), [pair("attachment-preview.quick", "o")]);
}

#[gpui::test]
fn keys_that_would_break_typing_are_refused(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    for (id, keys) in [
        ("palette", "p"),
        ("palette", "shift-p"),
        ("bold", "enter"),
        ("palette", "secondary-c"),
        ("palette", "secondary-v"),
        ("reply", "secondary-x"),
        ("reply.quick", "secondary-a"),
        ("reply.quick", "secondary-z"),
        ("reply.quick", "down"),
        ("reply.quick", "secondary-w"),
        ("reply.quick", "secondary-q"),
    ] {
        record(&mut pigeon.settings, id, keys);
        assert!(
            shows(&mut pigeon.settings, "shortcut-refused"),
            "{keys} for {id}"
        );
        assert!(!shows(&mut pigeon.settings, "shortcut-replace"), "{keys}");
        pigeon.settings.simulate_keystrokes("escape");
    }
    assert_eq!(saved(cx), []);
    assert_eq!(windows_of::<SettingsWindow>(cx).len(), 1);
}

/// AppKit takes the key of a menu item from every text field, so a bare key must not become one.
#[gpui::test]
fn the_menu_bar_never_takes_a_bare_key(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    record(&mut pigeon.settings, "forward", "y");
    record(&mut pigeon.settings, "mute", "secondary-shift-e");
    click(&mut pigeon.settings, "shortcut-replace");
    assert!(shows(&mut pigeon.settings, "keys-done-none"));
    cx.update(|cx| {
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        for menu in app_menus(MenuState::default()) {
            for item in menu.items {
                let MenuItem::Action { name, action, .. } = item else {
                    continue;
                };
                let Some(first) = keymap.bindings_for_action(action.as_ref()).next() else {
                    continue;
                };
                let is_shown = first.keystrokes().len() == 1;
                assert!(
                    !is_shown || first.keystrokes()[0].modifiers().secondary(cx),
                    "{name}"
                );
            }
        }
    });
}

fn start_with(json: &str, dir: &Path, cx: &mut TestAppContext) {
    std::fs::write(dir.join(PREFERENCES_FILE_NAME), json).expect("write preferences");
    cx.update(|cx| {
        pigeon_ui::register_ui(cx).expect("register UI");
        Preferences::load_from(dir.to_path_buf(), cx);
    });
}

#[gpui::test]
fn custom_shortcuts_survive_a_restart(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    start_with("{}", dir.path(), cx);
    cx.update(|cx| {
        Preferences::update(cx, |it| {
            it.custom_shortcuts = [pair("palette", "secondary-l"), pair("done.quick", "y")].into();
        });
        Preferences::load_from(dir.path().to_path_buf(), cx);
    });
    assert_eq!(
        saved(cx),
        [pair("done.quick", "y"), pair("palette", "secondary-l")]
    );
    let file = std::fs::read_to_string(dir.path().join(PREFERENCES_FILE_NAME)).expect("read");
    assert!(file.contains("custom_shortcuts"));
    cx.update(|cx| Preferences::update(cx, |it| it.custom_shortcuts.clear()));
    let file = std::fs::read_to_string(dir.path().join(PREFERENCES_FILE_NAME)).expect("read");
    assert!(!file.contains("custom_shortcuts"));
}

#[gpui::test]
fn damaged_shortcuts_fall_back_to_the_defaults(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    let json = r#"{
        "density": "ultra_dense",
        "custom_shortcuts": {
            "palette": "secondary-nonsense-k",
            "sidebar": 7,
            "my-day": "d",
            "next.quick": "nonsense",
            "previous.quick": " ",
            "pin.quick": "shift",
            "new-message": "secondary-v",
            "reply.quick": "e",
            "snooze.quick": "z",
            "mute.quick": "z",
            "star.quick": "e->x",
            "from-the-future": "secondary-9"
        }
    }"#;
    start_with(json, dir.path(), cx);
    assert_eq!(preferences(cx).density, ThreadListDensity::UltraDense);

    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let (_, mut settings) = open_settings(backend, SettingsTab::Shortcuts, cx);
    settings.simulate_resize(gpui::size(px(900.0), px(4000.0)));
    for keys in [
        "palette-⌘K",
        "sidebar-⌘\\",
        "my-day-⇧⌘D",
        "new-message-⌘N",
        "next.quick-J",
        "previous.quick-K",
        "pin.quick-P",
        "reply.quick-R",
        "star.quick-S",
    ] {
        assert!(shows(&mut settings, &format!("keys-{keys}")), "{keys}");
    }
    let took_z = ["snooze.quick", "mute.quick"]
        .map(|id| shows(&mut settings, &format!("keys-{id}-Z")))
        .into_iter()
        .filter(|is_shown| *is_shown);
    assert_eq!(took_z.count(), 1, "one key has one owner");
}

#[gpui::test]
fn shortcuts_that_are_no_object_keep_the_other_preferences(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    start_with(
        r#"{"density": "ultra_dense", "custom_shortcuts": [1]}"#,
        dir.path(),
        cx,
    );
    assert_eq!(preferences(cx).density, ThreadListDensity::UltraDense);
    assert_eq!(saved(cx), []);
}

/// The file says the same on every system, and each system shows and uses its own keys.
#[gpui::test]
fn windows_records_ctrl_as_the_command_key(cx: &mut TestAppContext) {
    cx.set_platform_info(PlatformInfo {
        os: OperatingSystem::Windows,
        target: PlatformTarget::Native,
    });
    let mut pigeon = open(cx);
    record(&mut pigeon.settings, "palette", "ctrl-shift-y");
    assert_eq!(saved(cx), [pair("palette", "secondary-shift-y")]);
    assert!(shows(&mut pigeon.settings, "keys-palette-⇧⌘Y"));
    pigeon.main.simulate_keystrokes("ctrl-shift-y");
    assert!(is_palette_open(&pigeon));
}

/// AI Chat has ⌘J, and AI is off in this window.
#[gpui::test]
fn a_command_that_is_turned_off_is_never_named(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    assert!(!shows(&mut pigeon.settings, "keycap-ai-chat"));
    record(&mut pigeon.settings, "palette", "secondary-j");
    assert!(!shows(&mut pigeon.settings, "shortcut-replace"));
    assert_eq!(
        saved(cx),
        [pair("ai-chat", ""), pair("palette", "secondary-j")]
    );
    pigeon.main.simulate_keystrokes("secondary-j");
    assert!(is_palette_open(&pigeon));

    cx.update(|cx| {
        Preferences::update(cx, |it| {
            it.custom_shortcuts = [pair("ai-chat", "secondary-k"), pair("palette", "")].into();
        })
    });
    pigeon.settings.run_until_parked();
    click(&mut pigeon.settings, "shortcut-reset-palette");
    assert!(!shows(&mut pigeon.settings, "shortcut-replace"));
    assert!(shows(&mut pigeon.settings, "keys-palette-⌘K"));
    assert_eq!(saved(cx), [pair("ai-chat", "")]);
    assert!(
        !shows(&mut pigeon.settings, "shortcuts-reset-all"),
        "nothing on this page is customized"
    );
}

/// On the British layout of macOS, Option-3 types the # that moves mail to Trash.
#[gpui::test]
fn a_symbol_that_needs_option_is_the_key_of_that_symbol(cx: &mut TestAppContext) {
    let mut pigeon = open(cx);
    record(&mut pigeon.settings, "star.quick", "alt-3->#");
    assert!(shows(
        &mut pigeon.settings,
        "shortcut-conflict-Move to Trash"
    ));
    click(&mut pigeon.settings, "shortcut-replace");
    let count = |pigeon: &Pigeon| {
        pigeon
            .workspace
            .read_with(&pigeon.main, |it, _| it.threads().len())
    };
    let before = count(&pigeon);
    pigeon.main.simulate_keystrokes("alt-3->#");
    assert_eq!(count(&pigeon), before);

    // Elsewhere the same key types another symbol, and is free.
    record(&mut pigeon.settings, "palette", "alt-secondary-3->£");
    assert!(!shows(&mut pigeon.settings, "shortcut-replace"));
    assert!(shows(&mut pigeon.settings, "keys-palette-⌥⌘3"));
}

#[gpui::test]
fn alt_f4_still_closes_a_window(cx: &mut TestAppContext) {
    cx.set_platform_info(PlatformInfo {
        os: OperatingSystem::Windows,
        target: PlatformTarget::Native,
    });
    let mut pigeon = open(cx);
    record(&mut pigeon.settings, "palette", "alt-f4");
    assert!(shows(&mut pigeon.settings, "shortcut-refused"));
    assert_eq!(saved(cx), []);
}

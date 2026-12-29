//! The conversation list gets wider at a click or a drag, and stays that way.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Entity, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point, TestAppContext,
    VisualTestContext, point, px, size,
};
use pigeon_ui::{InMemoryDemoBackend, MailUiBackend, PigeonWorkspace, Preferences};
use support::{Letter, Mailbox, click, open_workspace, shows};
use tempfile::TempDir;

const COMPACT_WIDTH: Pixels = px(380.0);
const EXPANDED_WIDTH: Pixels = px(520.0);
/// Without the hairline next to the sidebar.
const READER_MIN_WIDTH: Pixels = px(359.0);

fn register(cx: &mut TestAppContext, data_dir: &Path) {
    cx.update(|cx| {
        pigeon_ui::register_ui(cx).expect("register UI");
        Preferences::load_from(data_dir.to_path_buf(), cx);
    });
}

/// Reads the saved preferences from disk again, like a launch does.
fn relaunch(cx: &mut TestAppContext, data_dir: &Path) -> Preferences {
    cx.update(|cx| {
        Preferences::load_from(data_dir.to_path_buf(), cx);
        Preferences::get(cx)
    })
}

fn open_window(
    width: f32,
    cx: &mut TestAppContext,
) -> (Entity<PigeonWorkspace>, &mut VisualTestContext) {
    let backend: Arc<dyn MailUiBackend> = Arc::new(InMemoryDemoBackend::seeded());
    let (workspace, cx) = open_workspace(backend, cx);
    cx.simulate_resize(size(px(width), px(900.0)));
    settle(cx);
    (workspace, cx)
}

/// Lets the width animation finish.
fn settle(cx: &mut VisualTestContext) {
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

fn width_of(cx: &mut VisualTestContext, pane: &'static str) -> Pixels {
    settle(cx);
    cx.debug_bounds(pane).expect(pane).size.width
}

fn list_width(cx: &mut VisualTestContext) -> Pixels {
    width_of(cx, "thread-list-pane")
}

fn divider(cx: &mut VisualTestContext) -> Point<Pixels> {
    settle(cx);
    let divider = cx.debug_bounds("thread-list-divider").expect("a divider");
    let list = cx.debug_bounds("thread-list-pane").expect("the list");
    assert!((divider.center().x - list.right()).abs() <= px(1.0));
    divider.center()
}

fn press(cx: &mut VisualTestContext) -> Point<Pixels> {
    let at = divider(cx);
    cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
    at
}

fn drag_by(cx: &mut VisualTestContext, distance: f32) {
    let from = press(cx);
    let to = from + point(px(distance), px(30.0));
    cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
}

#[gpui::test]
fn the_expand_button_widens_the_list_until_it_is_clicked_again(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    {
        let (_, cx) = open_window(1440.0, cx);
        assert_eq!(list_width(cx), COMPACT_WIDTH);
        let reader = width_of(cx, "reader-toolbar");
        click(cx, "list-expand");
        assert_eq!(list_width(cx), EXPANDED_WIDTH);
        assert_eq!(
            width_of(cx, "reader-toolbar"),
            reader - (EXPANDED_WIDTH - COMPACT_WIDTH)
        );
    }

    assert!(relaunch(cx, dir.path()).thread_list_expanded);
    let (_, window) = open_window(1440.0, cx);
    assert_eq!(list_width(window), EXPANDED_WIDTH, "after a restart");
    click(window, "list-expand");
    assert_eq!(list_width(window), COMPACT_WIDTH);
    assert!(!relaunch(window, dir.path()).thread_list_expanded);
}

#[gpui::test]
fn the_palette_expands_the_list_and_restores_the_width_the_user_chose(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let (_, cx) = open_window(1440.0, cx);
    drag_by(cx, -40.0);
    let chosen = list_width(cx);
    assert_eq!(chosen, COMPACT_WIDTH - px(40.0));

    for expected in [EXPANDED_WIDTH, chosen] {
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_input("expand conversation list");
        cx.simulate_keystrokes("enter");
        assert_eq!(list_width(cx), expected);
    }
}

#[gpui::test]
fn dragging_the_divider_resizes_the_list_and_saves_it_on_release(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let (_, cx) = open_window(1440.0, cx);
    let from = press(cx);
    for distance in [30.0, 75.0] {
        let to = from + point(px(distance), px(0.0));
        cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::none());
        assert_eq!(list_width(cx), COMPACT_WIDTH + px(distance), "it follows");
    }
    let saved =
        |cx: &mut VisualTestContext| cx.update(|_, cx| Preferences::get(cx).thread_list_width);
    assert_eq!(saved(cx), None, "nothing is written while it moves");
    let to = from + point(px(75.0), px(0.0));
    cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(from, None, Modifiers::none());
    assert_eq!(list_width(cx), px(455.0), "it lets go of the pointer");
    assert_eq!(saved(cx), Some(455.0));
    assert_eq!(relaunch(cx, dir.path()).thread_list_width, Some(455.0));
}

#[gpui::test]
fn the_list_and_the_reader_both_keep_the_room_they_need(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let (_, cx) = open_window(1040.0, cx);
    let reader_width = |cx: &mut VisualTestContext| width_of(cx, "reader-toolbar");

    click(cx, "list-expand");
    assert_eq!(reader_width(cx), READER_MIN_WIDTH, "a small window");
    drag_by(cx, 2000.0);
    assert_eq!(reader_width(cx), READER_MIN_WIDTH);

    drag_by(cx, -2000.0);
    let narrowest = list_width(cx);
    assert!(narrowest >= px(240.0) && narrowest < COMPACT_WIDTH);
    for control in ["filter-all", "list-search", "list-expand"] {
        assert!(shows(cx, control), "{control}");
    }
    let right_of = |cx: &mut VisualTestContext, name| cx.debug_bounds(name).expect(name).right();
    let list = right_of(cx, "thread-list-pane");
    let search = cx.debug_bounds("list-search").expect("search").left();
    assert!(right_of(cx, "filter-all") <= search, "nothing overlaps");
    assert!(right_of(cx, "list-expand") <= list);

    cx.simulate_resize(size(px(1920.0), px(900.0)));
    drag_by(cx, 2000.0);
    assert_eq!(list_width(cx), px(680.0), "it never takes over the window");
}

#[gpui::test]
fn a_drag_that_cannot_move_the_divider_keeps_the_width_for_wide_windows(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let (_, cx) = open_window(1440.0, cx);
    drag_by(cx, 60.0);
    let chosen = COMPACT_WIDTH + px(60.0);
    assert_eq!(list_width(cx), chosen);

    cx.simulate_resize(size(px(860.0), px(900.0)));
    let narrowest = px(300.0);
    assert_eq!(list_width(cx), narrowest, "a tight window");
    for distance in [-80.0, 80.0] {
        drag_by(cx, distance);
        assert_eq!(list_width(cx), narrowest, "{distance}");
    }
    assert_eq!(relaunch(cx, dir.path()).thread_list_width, Some(440.0));
    cx.simulate_resize(size(px(1440.0), px(900.0)));
    assert_eq!(list_width(cx), chosen);
}

#[gpui::test]
fn a_double_click_on_the_divider_restores_the_default_width(cx: &mut TestAppContext) {
    let dir = TempDir::new().expect("tempdir");
    register(cx, dir.path());
    let (_, cx) = open_window(1440.0, cx);
    drag_by(cx, 100.0);
    assert_eq!(list_width(cx), COMPACT_WIDTH + px(100.0));

    let position = divider(cx);
    for click_count in 1..=2 {
        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::none(),
            click_count,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::none(),
            click_count,
        });
    }
    assert_eq!(list_width(cx), COMPACT_WIDTH);
    let saved = relaunch(cx, dir.path());
    assert_eq!(
        (saved.thread_list_width, saved.thread_list_expanded),
        (None, false)
    );
}

#[gpui::test]
fn a_wider_list_shows_a_long_subject_in_full(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let thread_id = mailbox.deliver(Letter {
        subject: "Budget for the offices in Seoul and Busan next year",
        html: "<p>The numbers are in, and they look better than we thought in autumn.</p>",
        ..Letter::default()
    });
    let backend = mailbox.backend(cx);
    let (_, cx) = open_workspace(backend, cx);
    cx.simulate_resize(size(px(1440.0), px(900.0)));
    let subject: &'static str = Box::leak(format!("thread-subject-{thread_id}").into_boxed_str());
    let short = width_of(cx, subject);
    click(cx, "list-expand");
    let whole = width_of(cx, subject);
    assert!(whole > short, "{whole:?} after {short:?}");
    drag_by(cx, 160.0);
    assert_eq!(
        width_of(cx, subject),
        whole,
        "there was nothing left to show"
    );
}

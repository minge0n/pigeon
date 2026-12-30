//! My Day and AI Chat follow the divider at their left edge, and stay that way.

mod support;

use std::path::Path;
use std::time::Duration;

use gpui::{
    Bounds, Entity, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point,
    TestAppContext, VisualTestContext, point, px, size,
};
use pigeon_ui::webview::supports_embedded_webview;
use pigeon_ui::{PigeonWorkspace, Preferences};
use support::ai::{FakeAi, ai_on};
use support::{Letter, Mailbox, open_workspace, preferences, shows};
use tempfile::TempDir;

const MY_DAY: (&str, &str) = ("secondary-shift-d", "my-day-panel");
const AI_CHAT: (&str, &str) = ("secondary-j", "ai-chat-panel");
/// What the conversation list and the reader need next to each other.
const CONTENT_MIN_WIDTH: Pixels = px(659.0);

struct App {
    _mailbox: Mailbox,
    _data_dir: TempDir,
    _workspace: Entity<PigeonWorkspace>,
    cx: VisualTestContext,
}

fn load_preferences(data_dir: &Path, cx: &mut TestAppContext) -> Preferences {
    cx.update(|cx| {
        Preferences::load_from(data_dir.to_path_buf(), cx);
        Preferences::get(cx)
    })
}

impl App {
    /// The main window with a message in the design of its sender open.
    fn open(width: f32, cx: &mut TestAppContext) -> Self {
        let mailbox = Mailbox::open();
        mailbox.deliver(Letter::default());
        let backend = FakeAi::default().backend(&mailbox, ai_on(), cx);
        let data_dir = TempDir::new().expect("tempdir");
        load_preferences(data_dir.path(), cx);
        let (workspace, cx) = open_workspace(backend, cx);
        let mut app = Self {
            _mailbox: mailbox,
            _data_dir: data_dir,
            _workspace: workspace,
            cx: cx.clone(),
        };
        app.resize(width);
        app
    }

    fn resize(&mut self, width: f32) {
        self.cx.simulate_resize(size(px(width), px(900.0)));
        self.settle();
    }

    /// Lets the panels finish their transitions.
    fn settle(&mut self) {
        self.cx.executor().advance_clock(Duration::from_secs(1));
        self.cx.update(|window, _| window.refresh());
        self.cx.run_until_parked();
    }

    fn press_keys(&mut self, keys: &str) {
        self.cx.simulate_keystrokes(keys);
        self.settle();
    }

    fn bounds(&mut self, selector: &'static str) -> Bounds<Pixels> {
        self.settle();
        self.cx.debug_bounds(selector).expect(selector)
    }

    fn width(&mut self, panel: &'static str) -> Pixels {
        self.bounds(panel).size.width
    }

    fn divider(&mut self, panel: &'static str) -> Point<Pixels> {
        let divider = self.bounds("right-rail-divider").center();
        assert!((divider.x - self.bounds(panel).left()).abs() <= px(1.0));
        divider
    }

    fn drag_by(&mut self, panel: &'static str, distance: f32) {
        let none = Modifiers::none();
        let from = self.divider(panel);
        let to = from + point(px(distance), px(30.0));
        self.cx.simulate_mouse_down(from, MouseButton::Left, none);
        self.cx.simulate_mouse_move(to, MouseButton::Left, none);
        self.cx.simulate_mouse_up(to, MouseButton::Left, none);
    }

    fn saved_width(&mut self) -> Option<f32> {
        preferences(&mut self.cx).right_rail_width
    }

    /// Nothing of the panes lies on top of another one, and the page of the message is where its
    /// pane is.
    fn assert_side_by_side(&mut self, panel: &'static str) {
        let (list, rail) = (self.bounds("thread-list-pane"), self.bounds(panel));
        assert!(list.right() <= rail.left());
        if supports_embedded_webview() {
            let page = self.bounds("reader-page");
            assert!(page.left() >= list.right() && page.right() <= rail.left());
            assert!(rail.left() - page.right() <= px(1.0), "and no gap either");
        }
    }
}

#[gpui::test]
fn both_panels_follow_the_divider_and_share_the_width(cx: &mut TestAppContext) {
    for ((key, panel), default, (other_key, other)) in
        [(MY_DAY, px(300.0), AI_CHAT), (AI_CHAT, px(340.0), MY_DAY)]
    {
        let mut app = App::open(1600.0, cx);
        assert!(!shows(&mut app.cx, "right-rail-divider"), "nothing is open");
        app.press_keys(key);
        assert_eq!(app.width(panel), default, "{panel}");

        let from = app.divider(panel);
        let none = Modifiers::none();
        app.cx.simulate_mouse_down(from, MouseButton::Left, none);
        for distance in [40.0, 120.0] {
            let to = from - point(px(distance), px(0.0));
            app.cx.simulate_mouse_move(to, MouseButton::Left, none);
            assert_eq!(app.width(panel), default + px(distance), "it follows");
            app.assert_side_by_side(panel);
        }
        assert_eq!(app.saved_width(), None, "nothing is written while it moves");
        app.cx.simulate_mouse_up(from, MouseButton::Left, none);
        app.cx.simulate_mouse_move(from, None, none);
        let chosen = default + px(120.0);
        assert_eq!(app.width(panel), chosen, "it lets go of the pointer");

        app.press_keys(other_key);
        assert_eq!(app.width(other), chosen);
        app.assert_side_by_side(other);
        let data_dir = app._data_dir.path().to_path_buf();
        app.cx.update(|window, _| window.remove_window());
        let saved = load_preferences(&data_dir, cx).right_rail_width;
        assert_eq!(saved, Some(chosen / px(1.0)));
    }
}

#[gpui::test]
fn the_content_and_the_panel_keep_the_room_they_need(cx: &mut TestAppContext) {
    for (key, panel) in [MY_DAY, AI_CHAT] {
        let mut app = App::open(1300.0, cx);
        app.press_keys(key);
        app.drag_by(panel, -2000.0);
        let list = app.bounds("thread-list-pane").left();
        assert_eq!(
            app.bounds(panel).left() - list,
            CONTENT_MIN_WIDTH,
            "{panel}"
        );
        app.assert_side_by_side(panel);
        let chosen = app.width(panel);

        app.resize(1240.0);
        assert!(app.width(panel) < chosen, "a smaller window takes from it");
        app.assert_side_by_side(panel);
        app.resize(1300.0);
        assert_eq!(app.width(panel), chosen, "and gives it back");

        app.drag_by(panel, 2000.0);
        let narrowest = app.width(panel);
        assert_eq!(narrowest, px(280.0));
        let rail = app.bounds(panel);
        for control in ["toggle-ai-chat", "toggle-my-day"] {
            let control = app.bounds(control);
            assert!(control.left() > rail.left() && control.right() <= rail.right());
        }

        app.resize(2400.0);
        app.drag_by(panel, -2000.0);
        assert_eq!(
            app.width(panel),
            px(560.0),
            "it never takes over the window"
        );
        app.cx.update(|window, _| window.remove_window());
    }
}

#[gpui::test]
fn a_double_click_brings_the_default_width_back(cx: &mut TestAppContext) {
    let mut app = App::open(1600.0, cx);
    let (key, panel) = AI_CHAT;
    app.press_keys(key);
    app.drag_by(panel, -100.0);
    assert_eq!(app.width(panel), px(440.0));

    let position = app.divider(panel);
    for click_count in 1..=2 {
        let (button, modifiers) = (MouseButton::Left, Modifiers::none());
        app.cx.simulate_event(MouseDownEvent {
            button,
            position,
            modifiers,
            click_count,
            first_mouse: false,
        });
        app.cx.simulate_event(MouseUpEvent {
            button,
            position,
            modifiers,
            click_count,
        });
    }
    assert_eq!(app.width(panel), px(340.0));
    assert_eq!(app.saved_width(), None);
}

/// A window with room for the sidebar keeps it, however wide the panel once was.
#[gpui::test]
fn a_wide_panel_does_not_push_the_sidebar_out(cx: &mut TestAppContext) {
    let mut app = App::open(1600.0, cx);
    let (key, panel) = AI_CHAT;
    app.press_keys(key);
    app.drag_by(panel, -200.0);
    app.press_keys(key);
    app.resize(1240.0);
    app.press_keys(key);
    assert!(shows(&mut app.cx, "sidebar-panel"));
    assert!(app.bounds("sidebar-panel").size.width > px(200.0));
    app.assert_side_by_side(panel);
}

/// My Day is narrower by default than the narrowest width that a drag leaves.
#[gpui::test]
fn a_click_on_the_divider_changes_nothing(cx: &mut TestAppContext) {
    let (key, panel) = AI_CHAT;
    let mut app = App::open(1040.0, cx);
    app.press_keys(key);
    let width = app.width(panel);
    for distance in [0.0, 1.0] {
        app.drag_by(panel, distance);
        assert_eq!(app.saved_width(), None, "{distance}");
        assert_eq!(app.width(panel), width, "{distance}");
    }
    app.drag_by(panel, -20.0);
    assert!(app.saved_width().is_some());
}

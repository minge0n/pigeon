//! Rows that a triage command takes out of the list slide off while the list is already final.

use std::sync::Arc;
use std::time::Duration;

use gpui::{Bounds, Entity, Pixels, TestAppContext, VisualTestContext, px};
use pigeon_core::model::{InboxFilterMode, ThreadId};
use pigeon_ui::{
    InMemoryDemoBackend, LaunchOptions, PigeonWorkspace, THREAD_ROW_HEIGHT_COMPACT_PX,
};

const FRAME_120_HZ: Duration = Duration::from_micros(8_334);
const ROW: Pixels = px(THREAD_ROW_HEIGHT_COMPACT_PX);

struct App<'a> {
    workspace: Entity<PigeonWorkspace>,
    cx: &'a mut VisualTestContext,
}

fn open(cx: &mut TestAppContext) -> App<'_> {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register Pigeon UI"));
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let (workspace, cx) = cx.add_window_view(|window, cx| {
        PigeonWorkspace::new(backend, LaunchOptions::default(), window, cx)
    });
    cx.run_until_parked();
    App { workspace, cx }
}

impl App<'_> {
    fn listed(&mut self) -> Vec<ThreadId> {
        self.workspace.read_with(self.cx, |ws, _| {
            ws.threads().iter().map(|thread| thread.id).collect()
        })
    }

    fn selected(&mut self) -> Option<ThreadId> {
        self.workspace
            .read_with(self.cx, |ws, _| ws.selected_thread_id())
    }

    fn bounds(&mut self, kind: &str, id: ThreadId) -> Option<Bounds<Pixels>> {
        self.cx
            .debug_bounds(Box::leak(format!("{kind}-{id}").into_boxed_str()))
    }

    fn row_top(&mut self, id: ThreadId) -> Pixels {
        self.bounds("thread-row", id).expect("a listed row").top()
    }

    fn pass(&mut self, time: Duration) {
        self.cx.executor().advance_clock(time);
        self.cx.update(|window, _| window.refresh());
        self.cx.run_until_parked();
    }
}

#[gpui::test]
async fn a_done_row_slides_off_while_the_next_ones_close_its_gap(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let ids = app.listed();
    let tops: Vec<Pixels> = ids[..3].iter().map(|id| app.row_top(*id)).collect();

    app.cx.simulate_keystrokes("e");
    assert_eq!(app.listed(), ids[1..], "the list is final at once");
    assert_eq!(app.selected(), Some(ids[1]), "so is the selection");
    let leaving = app.bounds("leaving-row", ids[0]).expect("the row slides");
    assert_eq!((leaving.top(), leaving.size.height), (tops[0], ROW));
    assert_eq!(
        app.row_top(ids[1]),
        tops[1],
        "the rows start where they were"
    );

    let mut last = tops[1];
    for _ in 0..30 {
        app.pass(FRAME_120_HZ);
        let top = app.row_top(ids[1]);
        assert!(top <= last, "the gap only closes");
        assert_eq!(app.row_top(ids[2]) - top, ROW, "rows never overlap");
        if let Some(leaving) = app.bounds("leaving-row", ids[0]) {
            assert!(
                (leaving.bottom() - top).abs() < px(1.0),
                "the leaving row fills exactly the gap"
            );
        }
        last = top;
    }
    assert_eq!(last, tops[0], "the next row took the free place");
    assert!(app.bounds("leaving-row", ids[0]).is_none());
}

#[gpui::test]
async fn fast_repeated_done_never_waits_for_the_motion(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let ids = app.listed();
    let first_top = app.row_top(ids[0]);
    for step in 1..=3 {
        app.cx.simulate_keystrokes("e");
        assert_eq!(app.listed(), ids[step..]);
        assert_eq!(app.selected(), Some(ids[step]));
        app.pass(Duration::from_millis(30));
    }
    let tops: Vec<Pixels> = ids[..3]
        .iter()
        .map(|id| app.bounds("leaving-row", *id).expect("still sliding").top())
        .collect();
    assert!(tops.is_sorted(), "leaving rows keep their order: {tops:?}");
    app.pass(Duration::from_millis(200));
    assert_eq!(app.row_top(ids[3]), first_top);

    app.cx.simulate_keystrokes("e secondary-z");
    assert!(
        app.bounds("leaving-row", ids[3]).is_none(),
        "undo puts the row back without a second copy of it"
    );
    assert_eq!(app.listed(), ids[3..]);
}

#[gpui::test]
async fn a_row_above_an_open_gap_leaves_in_its_own_place(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let ids = app.listed();
    app.cx.simulate_keystrokes("j e k");
    assert_eq!(app.selected(), Some(ids[0]));
    app.cx.simulate_keystrokes("e");
    let upper = app.bounds("leaving-row", ids[0]).expect("slides");
    let lower = app.bounds("leaving-row", ids[1]).expect("slides");
    assert!(upper.top() < lower.top());
}

#[gpui::test]
async fn reopened_rows_leave_the_done_list_the_same_way(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let done = app.listed()[0];
    app.cx.simulate_keystrokes("e e");
    app.pass(Duration::from_millis(300));
    app.cx.simulate_keystrokes("d");
    app.pass(Duration::from_millis(300));
    let filter = app.workspace.read_with(app.cx, |ws, _| ws.inbox_filter());
    assert_eq!(filter, InboxFilterMode::DoneOnly);
    let listed = app.listed();
    assert!(listed.contains(&done) && listed.len() > 1);

    let current = app.selected().expect("a done conversation is selected");
    app.cx.simulate_keystrokes("e");
    assert!(!app.listed().contains(&current));
    assert!(app.bounds("leaving-row", current).is_some());
    assert!(app.selected().is_some_and(|next| next != current));
}

#[gpui::test]
async fn reduce_motion_puts_every_row_in_place_at_once(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.cx.update(|_, cx| cx.set_reduce_motion(true));
    let ids = app.listed();
    let first_top = app.row_top(ids[0]);
    app.cx.simulate_keystrokes("e");
    assert_eq!(app.listed(), ids[1..]);
    assert!(app.bounds("leaving-row", ids[0]).is_none());
    assert_eq!(app.row_top(ids[1]), first_top);
}

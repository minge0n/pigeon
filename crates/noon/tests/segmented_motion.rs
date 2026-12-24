use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    Bounds, Context, Entity, Modifiers, Pixels, Render, SharedString, TestAppContext,
    VisualTestContext, Window, div, point, prelude::*, px,
};
use noon::{
    Emphasis, HoverFade, NoonTheme, Segment, SegmentedControl, SegmentedSize, Tab, TabList,
};

const FRAME: Duration = Duration::from_nanos(8_333_333);

struct Controls {
    labels: [SharedString; 3],
    chosen: usize,
    chosen_tab: usize,
}

impl Render for Controls {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let segments = ["first", "second", "third"]
            .into_iter()
            .enumerate()
            .map(|(index, id)| {
                Segment::new(id, self.labels[index].clone())
                    .active(self.chosen == index)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.chosen = index;
                        cx.notify();
                    }))
            });
        let tab = |index: usize, id: &'static str| {
            Tab::new(id, id)
                .active(self.chosen_tab == index)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.chosen_tab = index;
                    cx.notify();
                }))
        };
        div()
            .flex()
            .flex_col()
            .items_start()
            .p(px(20.0))
            .gap(px(20.0))
            .child(
                SegmentedControl::new("control")
                    .size(SegmentedSize::Sm)
                    .segments(segments),
            )
            .child(
                TabList::new("tabs")
                    .tab(tab(0, "Mail"))
                    .tab(tab(1, "Shared calendars")),
            )
    }
}

fn open_controls(cx: &mut TestAppContext) -> (Entity<Controls>, &mut VisualTestContext) {
    cx.update(NoonTheme::init);
    let (view, cx) = cx.add_window_view(|_, _| Controls {
        labels: ["Active".into(), "Done".into(), "Everything".into()],
        chosen: 0,
        chosen_tab: 0,
    });
    cx.run_until_parked();
    (view, cx)
}

/// Draws the next display frame. Returns whether anything asked for it.
fn next_frame(cx: &mut VisualTestContext) -> bool {
    cx.executor().advance_clock(FRAME);
    let callbacks = cx.update(|window, cx| window.simulate_next_frame(cx));
    cx.run_until_parked();
    callbacks > 0
}

fn bounds(selector: &'static str, cx: &mut VisualTestContext) -> Bounds<Pixels> {
    cx.debug_bounds(selector).expect(selector)
}

fn click(selector: &'static str, cx: &mut VisualTestContext) {
    let target = bounds(selector, cx).center();
    cx.simulate_click(target, Modifiers::none());
    cx.run_until_parked();
}

fn slide(highlight: &'static str, cx: &mut VisualTestContext) -> Vec<Bounds<Pixels>> {
    let mut seen = vec![bounds(highlight, cx)];
    while next_frame(cx) {
        seen.push(bounds(highlight, cx));
        assert!(seen.len() < 240, "the slide never settles");
    }
    seen
}

#[gpui::test]
fn the_highlight_slides_and_stretches_to_the_chosen_segment(cx: &mut TestAppContext) {
    let (_, cx) = open_controls(cx);
    for (highlight, from, to) in [
        ("control-highlight", "first", "third"),
        ("tabs-highlight", "Mail", "Shared calendars"),
    ] {
        let (start, end) = (bounds(from, cx), bounds(to, cx));
        assert!(end.size.width > start.size.width);
        assert_eq!(bounds(highlight, cx), start, "it starts in place");

        click(to, cx);
        let seen = slide(highlight, cx);
        assert_eq!(seen.last(), Some(&end));
        let between = seen
            .iter()
            .filter(|at| at.left() > start.left() && at.left() < end.left())
            .filter(|at| at.size.width > start.size.width && at.size.width < end.size.width);
        assert!(between.count() > 8, "it moves on every frame: {seen:?}");
        assert!(
            seen.is_sorted_by(|a, b| a.left() <= b.left()),
            "it never swings back: {seen:?}"
        );
        assert!(
            FRAME * (seen.len() as u32) < Duration::from_millis(400),
            "{} frames",
            seen.len()
        );
    }
}

#[gpui::test]
fn the_highlight_follows_layout_changes_in_the_same_frame(cx: &mut TestAppContext) {
    let (view, cx) = open_controls(cx);
    click("second", cx);
    slide("control-highlight", cx);
    let before = bounds("second", cx);

    view.update(cx, |view, cx| {
        view.labels[0] = "Active conversations".into();
        view.labels[1] = "Done 1,204".into();
        cx.notify();
    });
    cx.run_until_parked();
    let moved = bounds("second", cx);
    assert!(moved.left() > before.left() && moved.size.width > before.size.width);
    assert_eq!(bounds("control-highlight", cx), moved);
}

#[gpui::test]
fn a_new_choice_during_a_slide_turns_it_around(cx: &mut TestAppContext) {
    let (_, cx) = open_controls(cx);
    click("third", cx);
    for _ in 0..4 {
        next_frame(cx);
    }
    let underway = bounds("control-highlight", cx);
    click("first", cx);
    let turned = bounds("control-highlight", cx);
    assert!(
        (turned.left() - underway.left()).abs() < px(1.0),
        "it goes on from where it was: {underway:?} then {turned:?}"
    );
    let first = bounds("first", cx);
    assert_eq!(slide("control-highlight", cx).last(), Some(&first));
}

#[gpui::test]
fn reduce_motion_moves_the_highlight_at_once(cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_reduce_motion(true));
    let (_, cx) = open_controls(cx);
    click("third", cx);
    let third = bounds("third", cx);
    assert_eq!(bounds("control-highlight", cx), third);
    assert!(!next_frame(cx), "nothing is left to animate");
}

struct Row {
    seen: Rc<RefCell<Vec<Emphasis>>>,
}

impl Render for Row {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let seen = self.seen.clone();
        let row = div()
            .id("row")
            .debug_selector(|| "row".to_string())
            .size(px(40.0));
        div()
            .size_full()
            .child(HoverFade::new("fade", row, false, move |row, emphasis| {
                seen.borrow_mut().push(emphasis);
                row
            }))
    }
}

#[gpui::test]
fn hovering_eases_in_and_out_unless_motion_is_reduced(cx: &mut TestAppContext) {
    let seen = Rc::new(RefCell::new(Vec::new()));
    let (_, cx) = cx.add_window_view(|_, _| Row { seen: seen.clone() });
    cx.run_until_parked();
    let inside = bounds("row", cx).center();
    let outside = point(px(300.0), px(300.0));
    let hover = |at, cx: &mut VisualTestContext| {
        seen.borrow_mut().clear();
        cx.simulate_mouse_move(at, None, Modifiers::none());
        cx.run_until_parked();
        while next_frame(cx) {}
        let phases = seen.borrow().iter().map(|it| it.hover).collect::<Vec<_>>();
        let partial = phases
            .iter()
            .filter(|it| (0.05..0.95).contains(*it))
            .count();
        (partial, phases.last().copied())
    };

    let (partial, end) = hover(inside, cx);
    assert!(partial > 4, "{partial}");
    assert_eq!(end, Some(1.0));
    let (partial, end) = hover(outside, cx);
    assert!(partial > 4, "{partial}");
    assert_eq!(end, Some(0.0));

    cx.update(|_, cx| cx.set_reduce_motion(true));
    assert_eq!(hover(inside, cx), (0, Some(1.0)));
}

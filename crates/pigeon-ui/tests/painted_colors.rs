//! Draws real windows offscreen with Metal, in every theme, and looks at the pixels. No window
//! opens on a display. AppKit text needs the main thread, so this target has no test harness.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{Datelike, Duration as Days, NaiveTime, Utc};
use gpui::{AppContext, HeadlessAppContext, Hsla, Keystroke, Rgba, px, size};
use noon::{NoonColors, ProjectHue, ThemePreference, composite_over};
use pigeon_core::model::{RecurrenceScope, RsvpStatus};
use pigeon_ui::thread_list::THREAD_LIST_WIDTH_COMPACT_PX;
use pigeon_ui::{
    CalendarEventUpsertRequest, CalendarRsvpAction, InMemoryDemoBackend, LaunchOptions,
    MailUiBackend, MessageView, PigeonWorkspace, Preferences, THREAD_ROW_HEIGHT_COMPACT_PX,
    WorkspaceMode,
};

type Color = [u8; 3];
const WIDTH: u32 = 1440;
const HEIGHT: u32 = 900;

struct Picture {
    rows: Vec<Vec<Color>>,
}

impl Picture {
    fn count(&self, color: Color) -> usize {
        let pixels = self.rows.iter().flatten();
        pixels.filter(|pixel| is_like(**pixel, color)).count()
    }

    /// The longest line of one color, as a share of the width of the window.
    fn longest_line(&self, color: Color) -> f32 {
        let mut longest = 0;
        for row in &self.rows {
            let mut length = 0;
            for pixel in row {
                length = if is_like(*pixel, color) {
                    length + 1
                } else {
                    0
                };
                longest = longest.max(length);
            }
        }
        longest as f32 / self.rows[0].len() as f32
    }

    /// The longest upright line of one color, in points of the window.
    fn tallest_line(&self, color: Color) -> f32 {
        let mut heights = vec![0; self.rows[0].len()];
        let mut tallest = 0;
        for row in &self.rows {
            for (height, pixel) in heights.iter_mut().zip(row) {
                *height = if is_like(*pixel, color) {
                    *height + 1
                } else {
                    0
                };
                tallest = tallest.max(*height);
            }
        }
        tallest as f32 / self.scale()
    }

    /// How many rows of the conversation list one color would fill.
    fn list_rows(&self, color: Color) -> f32 {
        let row = THREAD_LIST_WIDTH_COMPACT_PX * THREAD_ROW_HEIGHT_COMPACT_PX;
        self.count(color) as f32 / (row * self.scale() * self.scale())
    }

    fn scale(&self) -> f32 {
        self.rows.len() as f32 / HEIGHT as f32
    }

    /// Colors that cover at least a hundredth of the window.
    fn surfaces(&self) -> Vec<Color> {
        let mut counts: HashMap<Color, usize> = HashMap::new();
        for pixel in self.rows.iter().flatten() {
            *counts.entry(*pixel).or_default() += 1;
        }
        let total: usize = counts.values().sum();
        counts.retain(|_, count| *count * 100 >= total);
        counts.into_keys().collect()
    }
}

fn is_like(pixel: Color, color: Color) -> bool {
    pixel.iter().zip(color).all(|(a, b)| a.abs_diff(b) <= 1)
}

fn opaque(color: Hsla) -> Color {
    let Rgba { r, g, b, a } = color.into();
    assert_eq!(a, 1.0, "only opaque colors can be found in a picture");
    [r, g, b].map(|part| (part * 255.0).round() as u8)
}

fn draw(
    theme: ThemePreference,
    options: LaunchOptions,
    prepare: impl FnOnce(&InMemoryDemoBackend),
) -> Picture {
    draw_after(None, theme, options, prepare)
}

/// Draws the window as it is after a press of `key`.
fn draw_after(
    key: Option<&'static str>,
    theme: ThemePreference,
    options: LaunchOptions,
    prepare: impl FnOnce(&InMemoryDemoBackend),
) -> Picture {
    let mut cx = HeadlessAppContext::with_platform(
        gpui_platform::current_platform(true).text_system(),
        Arc::new(noon::NoonAssetSource),
        gpui_platform::current_headless_renderer,
    );
    cx.update(|cx| {
        pigeon_ui::register_ui(cx).expect("register Pigeon UI");
        Preferences::update(cx, |preferences| {
            preferences.choose_appearance(theme);
            // The web view of original HTML is a hole in an offscreen picture.
            preferences.message_view = MessageView::Clean;
        });
    });
    let backend = InMemoryDemoBackend::seeded();
    prepare(&backend);
    let backend: Arc<dyn MailUiBackend> = Arc::new(backend);
    let window = cx
        .open_window(size(px(WIDTH as f32), px(HEIGHT as f32)), |window, cx| {
            cx.new(|cx| PigeonWorkspace::new(backend, options, window, cx))
        })
        .expect("open an offscreen window");
    let key = key.map(|key| Keystroke::parse(key).expect("a key"));
    for frame in 0..6 {
        cx.advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            if let Some(key) = key.clone().filter(|_| frame == 0) {
                assert!(window.dispatch_keystroke(key, cx), "the key does something");
            }
        })
        .expect("draw");
    }
    let image = cx
        .capture_screenshot(window.into())
        .expect("capture the offscreen window");
    let rows = image
        .rows()
        .map(|row| row.map(|pixel| [pixel[0], pixel[1], pixel[2]]).collect());
    Picture {
        rows: rows.collect(),
    }
}

/// An event from Monday to Friday of this week. Returns the color of its calendar.
fn add_long_event(backend: &InMemoryDemoBackend) -> ProjectHue {
    let mut calendars = backend.calendars().into_iter();
    let calendar = calendars.find(|it| it.is_writable).expect("a calendar");
    let today = Utc::now()
        .with_timezone(&backend.display_timezone())
        .date_naive();
    let monday = today - Days::days(i64::from(today.weekday().num_days_from_monday()));
    let midnight = |day: chrono::NaiveDate| day.and_time(NaiveTime::MIN).and_utc();
    backend
        .upsert_calendar_event(CalendarEventUpsertRequest {
            account_id: calendar.account_id,
            calendar_id: calendar.id,
            existing: None,
            scope: RecurrenceScope::EntireSeries,
            summary: "Trip".to_string(),
            description: String::new(),
            location: None,
            conference_url: None,
            start_utc: midnight(monday),
            end_utc: midnight(monday + Days::days(5)),
            is_all_day: true,
            rrule: None,
            guests: Vec::new(),
        })
        .expect("add an event");
    ProjectHue::from_hex(calendar.color_hex)
}

fn a_bar_over_five_days_has_no_seams(theme: ThemePreference, colors: &NoonColors) {
    let mut hue = None;
    let options = LaunchOptions {
        initial_mode: WorkspaceMode::Calendar,
        ..LaunchOptions::default()
    };
    let picture = draw(theme, options, |backend| {
        hue = Some(add_long_event(backend))
    });
    let bar = opaque(colors.calendar.event(hue.expect("a calendar color")).bar);
    let length = picture.longest_line(bar);
    assert!(length > 0.5, "{theme:?}: the bar is cut at {length}");
}

fn each_answer_has_its_own_color(theme: ThemePreference, colors: &NoonColors) {
    let answers = [
        (RsvpStatus::Accepted, colors.ok.base),
        (RsvpStatus::Tentative, colors.tentative.base),
        (RsvpStatus::Declined, colors.danger.base),
    ];
    let drawn = |answer: Option<RsvpStatus>| {
        let options = LaunchOptions {
            select_invite: true,
            ..LaunchOptions::default()
        };
        draw(theme, options, |backend| {
            let (from, to) = (Utc::now() - Days::days(1), Utc::now() + Days::days(2));
            let events = backend.list_calendar_occurrences(from, to, false);
            let mut events = events.into_iter();
            let invite = events.find(|event| event.self_rsvp == Some(RsvpStatus::NeedsAction));
            let invite = invite.expect("the demo has an open invitation");
            if let Some(response) = answer {
                backend
                    .respond_calendar_rsvp(CalendarRsvpAction {
                        account_id: invite.account_id,
                        calendar_id: invite.calendar_id,
                        event_id: invite.event_id,
                        ical_uid: invite.ical_uid,
                        sequence: invite.sequence,
                        scope: RecurrenceScope::EntireSeries,
                        response,
                        source_message_id: None,
                    })
                    .expect("answer");
            }
        })
    };
    let open = drawn(None);
    for (_, color) in answers {
        let painted = open.count(opaque(color));
        assert!(
            painted < 40,
            "{theme:?}: {painted} colored pixels before an answer"
        );
    }
    for (answer, own) in answers {
        let picture = drawn(Some(answer));
        for (_, color) in answers {
            let painted = picture.count(opaque(color));
            if color == own {
                assert!(painted > 100, "{theme:?} {answer:?}: {painted} pixels");
            } else {
                assert!(painted < 40, "{theme:?} {answer:?}: {painted} pixels");
            }
        }
    }
}

/// Its fill covers one row of the list, and no other row has it.
fn the_open_conversation_stands_out(theme: ThemePreference, colors: &NoonColors) {
    let picture = draw(theme, LaunchOptions::default(), |_| {});
    let fill = opaque(composite_over(colors.row_open, colors.bg));
    let rows = picture.list_rows(fill);
    assert!(
        (0.7..1.3).contains(&rows),
        "{theme:?}: {rows} rows are filled"
    );
}

/// The demo opens on a conversation of two messages, of which the reader shows the newer one.
fn the_messages_of_a_conversation_hang_below_it(theme: ThemePreference, colors: &NoonColors) {
    let picture = |key| draw_after(key, theme, LaunchOptions::default(), |_| {});
    let (closed, open) = (picture(None), picture(Some("right")));
    for (name, fill) in [("open", colors.row_open), ("other", colors.tint)] {
        let fill = opaque(composite_over(fill, colors.bg));
        let rows = open.list_rows(fill) - closed.list_rows(fill);
        assert!(
            (0.7..1.1).contains(&rows),
            "{theme:?}: the {name} message fills {rows} rows"
        );
    }
    let rail = open.tallest_line(opaque(colors.text_4));
    let row = THREAD_ROW_HEIGHT_COMPACT_PX;
    assert!(
        (row..row * 1.5).contains(&rail),
        "{theme:?}: the rail is {rail} high, from the first message into the last"
    );
}

/// The sidebar and the canvas cover most of the window, and each theme has its own.
fn each_theme_paints_its_own_canvas() {
    for (theme, sidebar, canvas) in [
        (ThemePreference::Light, [0xff; 3], [0xff; 3]),
        (
            ThemePreference::Dark,
            [0x12, 0x12, 0x16],
            [0x17, 0x17, 0x1c],
        ),
        (ThemePreference::TrueBlack, [0x00; 3], [0x00; 3]),
    ] {
        let picture = draw(theme, LaunchOptions::default(), |_| {});
        let surfaces = picture.surfaces();
        for expected in [sidebar, canvas] {
            assert!(
                surfaces.contains(&expected),
                "{theme:?}: {surfaces:02x?} lack {expected:02x?}"
            );
        }
        let pixels = picture.rows.len() * picture.rows[0].len();
        let share = picture.count(canvas) as f32 / pixels as f32;
        assert!(share > 0.4, "{theme:?}: the canvas covers only {share}");
    }
}

fn main() {
    each_theme_paints_its_own_canvas();
    for (theme, colors) in [
        (ThemePreference::Light, NoonColors::light()),
        (ThemePreference::Dark, NoonColors::dark()),
        (ThemePreference::TrueBlack, NoonColors::true_black()),
    ] {
        a_bar_over_five_days_has_no_seams(theme, &colors);
        each_answer_has_its_own_color(theme, &colors);
        the_open_conversation_stands_out(theme, &colors);
        the_messages_of_a_conversation_hang_below_it(theme, &colors);
    }
    println!("painted colors verified in all three themes");
}

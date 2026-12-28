//! Draws attachment names offscreen with Metal and the fonts of macOS, in every theme, and
//! compares the pixels. AppKit text needs the main thread, so this target has no test harness.

mod support;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyWindowHandle, AppContext, Bounds, Context, FontWeight, HeadlessAppContext, IntoElement,
    ParentElement, Pixels, Render, Styled, TextRun, TextStyle, Window, WindowHandle, div, point,
    px, size,
};
use noon::{FileName, NoonAppExt, ThemePreference, TypeScale};
use pigeon_core::model::normalize_filename_nfc;
use pigeon_ui::{
    ComposerWindow, LaunchOptions, MailUiBackend, MessageView, PigeonWorkspace, Preferences,
    SqliteMailUiBackend, TokioRuntime,
};
use support::{Letter, Mailbox};
use unicode_normalization::UnicodeNormalization;

const READER_CHIP_HEIGHT: f32 = 34.0;
const COMPOSER_CHIP_HEIGHT: f32 = 24.0;
const NAME_MAX_WIDTH: f32 = 260.0;
const ROW_HEIGHT: f32 = 24.0;

/// A name that is too long for its chip, what stays of its end, and what must stay of its start.
const LONG_NAMES: [(&str, &str, &str); 7] = [
    (
        "1234567890123456789012345678901234567890121.pdf",
        "21.pdf",
        "12345678901234567890",
    ),
    (
        "2026년_하반기_정산보고서_최종본_검토완료_배포용_1.pdf",
        "1.pdf",
        "2026년_하반기",
    ),
    (
        "2026년도_사업계획서_최종수정본_대표이사_결재본_v3.pdf",
        "v3.pdf",
        "2026년도_사업",
    ),
    (
        "archive-backup-of-the-shared-drive-20261228.tar.gz",
        "28.tar.gz",
        "archive-backup",
    ),
    (
        "vendor-bundle-with-every-dependency.min.js",
        "cy.min.js",
        "vendor-bundle",
    ),
    (
        ".environment-of-the-staging-cluster-in-seoul.production",
        "ul.production",
        ".environment",
    ),
    (
        "README_for_the_people_who_join_the_project_later",
        "er",
        "README_for_the",
    ),
];
const SHORT_NAMES: [&str; 5] = [
    "note.pdf",
    "보고서.pdf",
    ".env",
    "Makefile",
    "backup.tar.gz",
];

type Pixel = [u8; 3];

struct Picture {
    rows: Vec<Vec<Pixel>>,
    scale: f32,
}

impl Picture {
    fn crop(&self, area: Bounds<Pixels>) -> Vec<Vec<Pixel>> {
        let device = |length: Pixels| (f32::from(length) * self.scale).round() as usize;
        self.rows[device(area.top())..device(area.bottom())]
            .iter()
            .map(|row| row[device(area.left())..device(area.right())].to_vec())
            .collect()
    }
}

/// How far to the right anything is drawn.
fn ink_width(crop: &[Vec<Pixel>], scale: f32) -> f32 {
    let background = crop[0][0];
    let ends = crop
        .iter()
        .filter_map(|row| row.iter().rposition(|pixel| *pixel != background));
    ends.max().map_or(0.0, |column| (column + 1) as f32 / scale)
}

fn app(theme: ThemePreference, view: MessageView) -> HeadlessAppContext {
    let mut cx = HeadlessAppContext::with_platform(
        gpui_platform::current_platform(true).text_system(),
        Arc::new(noon::NoonAssetSource),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(|cx| {
        pigeon_ui::register_ui(cx).expect("register Pigeon UI");
        Preferences::update(cx, |preferences| {
            preferences.choose_appearance(theme);
            preferences.message_view = view;
        });
    });
    cx
}

fn settle(cx: &mut HeadlessAppContext, window: AnyWindowHandle) {
    for _ in 0..6 {
        cx.advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        })
        .expect("draw");
    }
}

fn picture(cx: &mut HeadlessAppContext, window: AnyWindowHandle) -> Picture {
    let scale = cx
        .update_window(window, |_, window, _| window.scale_factor())
        .expect("scale");
    let image = cx.capture_screenshot(window).expect("capture the window");
    let rows = image
        .rows()
        .map(|row| row.map(|pixel| [pixel[0], pixel[1], pixel[2]]).collect());
    Picture {
        rows: rows.collect(),
        scale,
    }
}

/// The text of a kind of chip.
#[derive(Clone, Copy)]
struct ChipText {
    size: f32,
    weight: FontWeight,
}

const READER_TEXT: ChipText = ChipText {
    size: TypeScale::SM,
    weight: FontWeight::NORMAL,
};
const COMPOSER_TEXT: ChipText = ChipText {
    size: TypeScale::XS,
    weight: FontWeight::MEDIUM,
};

/// A name in boxes of some widths, above each way to shorten it.
struct Candidates {
    name: String,
    widths: Vec<f32>,
    labels: Vec<String>,
    text: ChipText,
}

impl Render for Candidates {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let line = || div().flex().h(px(ROW_HEIGHT)).whitespace_nowrap();
        let names = self.widths.iter().map(|width| {
            let name = FileName::new(self.name.clone());
            line().w(px(*width)).child(name)
        });
        div()
            .size_full()
            .bg(colors.bg)
            .text_color(colors.text_1)
            .text_size(px(self.text.size))
            .font_weight(self.text.weight)
            .children(names)
            .children(self.labels.iter().map(|label| line().child(label.clone())))
    }
}

/// What a person reads when `name`, decomposed like Finder does, is drawn in a box of each width.
fn read_name(
    cx: &mut HeadlessAppContext,
    (name, tail): (&str, &str),
    widths: &[f32],
    text: ChipText,
) -> Vec<String> {
    let starts = name.char_indices().map(|(index, _)| &name[..index]);
    let mut labels: Vec<String> = starts.map(|start| format!("{start}…{tail}")).collect();
    labels.push(name.to_string());
    let row_count = widths.len() + labels.len();
    let window_size = size(px(720.0), px(ROW_HEIGHT * row_count as f32));
    let view = Candidates {
        name: name.nfd().collect(),
        widths: widths.to_vec(),
        labels: labels.clone(),
        text,
    };
    let window = cx
        .open_window(window_size, |_, cx| cx.new(|_| view))
        .expect("open an offscreen window");
    let picture = picture(cx, window.into());
    let rows: Vec<_> = (0..row_count)
        .map(|index| {
            picture.crop(Bounds {
                origin: point(px(0.0), px(ROW_HEIGHT * index as f32)),
                size: size(window_size.width, px(ROW_HEIGHT)),
            })
        })
        .collect();
    let (drawn, candidates) = rows.split_at(widths.len());
    let read = drawn.iter().zip(widths).map(|(drawn, width)| {
        let ink = ink_width(drawn, picture.scale);
        assert!(ink > 0.0 && ink <= *width, "{name}: {ink} of {width}");
        let mut matches = candidates
            .iter()
            .zip(&labels)
            .filter(|(row, _)| *row == drawn);
        let (_, label) = matches
            .next()
            .unwrap_or_else(|| panic!("{name} in {width} px does not end in {tail}"));
        assert!(matches.next().is_none(), "{name} reads in one way");
        let leaves_room = ink < width - 32.0;
        assert!(label == name || !leaves_room, "{label}: {ink} of {width}");
        label.clone()
    });
    read.collect()
}

fn names_that_fit_are_whole(cx: &mut HeadlessAppContext) {
    for text in [READER_TEXT, COMPOSER_TEXT] {
        for name in SHORT_NAMES {
            assert_eq!(read_name(cx, (name, ""), &[NAME_MAX_WIDTH], text), [name]);
        }
    }
}

/// Returns the long names as they read in a chip.
fn long_names_lose_their_middle(
    cx: &mut HeadlessAppContext,
    text: ChipText,
    shown: fn(&str) -> String,
) -> Vec<String> {
    let digits = read_name(cx, ("12345678901.pdf", "01.pdf"), &[75.0], text);
    assert!(digits[0].starts_with("123") && digits[0].ends_with("…01.pdf"));
    let names = LONG_NAMES.iter().map(|(name, tail, start)| {
        let (name, start) = (shown(name), shown(start));
        let widths = [NAME_MAX_WIDTH, 110.0, 143.5, 200.0];
        let mut labels = read_name(cx, (&name, tail), &widths, text);
        assert!(labels.iter().all(|label| *label != name), "{labels:?}");
        assert!(labels[0].starts_with(&start), "{labels:?}");
        labels.swap_remove(0)
    });
    names.collect()
}

/// The chips in a window, in reading order. Each one must be inside of what its pane shows.
fn chips(
    cx: &mut HeadlessAppContext,
    window: AnyWindowHandle,
    height: f32,
    count: usize,
) -> Vec<Bounds<Pixels>> {
    let (quads, scale) = cx
        .update_window(window, |_, window, _| {
            (window.painted_quads(), window.scale_factor())
        })
        .expect("read the window");
    // GPUI paints a rounded border in strips, and each strip has the bounds of the whole chip.
    let mut chips: Vec<(Bounds<_>, Bounds<_>)> = Vec::new();
    for quad in quads {
        let (chip, visible) = (
            quad.bounds,
            quad.bounds.intersect(&quad.content_mask.bounds),
        );
        let is_chip = chip.size.height.0 == height * scale
            && chip.size.width.0 > 90.0 * scale
            && quad.corner_radii.top_left.0 > 0.0;
        match chips.last_mut() {
            Some((last, seen)) if *last == chip => *seen = seen.union(&visible),
            _ if is_chip => chips.push((chip, visible)),
            _ => {}
        }
    }
    let chips = chips.split_off(chips.len().saturating_sub(count));
    assert_eq!(chips.len(), count, "every attachment has a chip");
    let whole = chips.into_iter().map(|(chip, visible)| {
        assert_eq!(chip, visible, "a chip is cut off by its pane");
        chip.map(|length| px(length.0 / scale))
    });
    whole.collect()
}

fn text_width(
    cx: &mut HeadlessAppContext,
    window: AnyWindowHandle,
    label: &str,
    text: ChipText,
) -> Pixels {
    cx.update_window(window, |_, window, _| {
        let style = TextStyle {
            font_weight: text.weight,
            ..TextStyle::default()
        };
        let runs: [TextRun; 1] = [style.to_run(label.len())];
        let label = label.to_string().into();
        window
            .text_system()
            .shape_line(label, px(text.size), &runs, None)
            .width
    })
    .expect("measure")
}

/// The part of each chip up to the end of its name.
fn chip_names(
    cx: &mut HeadlessAppContext,
    window: AnyWindowHandle,
    (height, name_left, text): (f32, f32, ChipText),
    labels: &[String],
) -> Vec<Vec<Vec<Pixel>>> {
    settle(cx, window);
    let picture = picture(cx, window);
    let chips = chips(cx, window, height, labels.len());
    let names = chips.into_iter().zip(labels).map(|(chip, label)| {
        let mut name = chip;
        name.size.width = px(name_left) + text_width(cx, window, label, text).ceil();
        assert!(name.right() < chip.right());
        picture.crop(name)
    });
    names.collect()
}

fn mail_window(
    cx: &mut HeadlessAppContext,
    backend: Arc<dyn MailUiBackend>,
    width: f32,
) -> WindowHandle<PigeonWorkspace> {
    cx.open_window(size(px(width), px(1200.0)), |window, cx| {
        cx.new(|cx| PigeonWorkspace::new(backend, LaunchOptions::default(), window, cx))
    })
    .expect("open an offscreen window")
}

fn backend_of(mailbox: &Mailbox, cx: &mut HeadlessAppContext) -> Arc<dyn MailUiBackend> {
    let runtime = cx.update(|cx| cx.global::<TokioRuntime>().handle());
    Arc::new(SqliteMailUiBackend::new(mailbox.store.clone(), runtime))
}

/// The names in the reader, with every message of the conversation open.
fn reader_names(
    theme: ThemePreference,
    view: MessageView,
    width: f32,
    names: &[&str],
    labels: &[String],
) -> Vec<Vec<Vec<Pixel>>> {
    let mailbox = Mailbox::open();
    let thread_id = mailbox.deliver_conversation(vec![Letter::default(), Letter::default()]);
    mailbox.attach(thread_id, names);
    let mut cx = app(theme, view);
    let backend = backend_of(&mailbox, &mut cx);
    let window = mail_window(&mut cx, backend, width).into();
    settle(&mut cx, window);
    // The files came with the older message, which only shows when all messages are open.
    cx.update_window(window, |view, _, cx| {
        let workspace = view.downcast::<PigeonWorkspace>().expect("the main window");
        workspace.update(cx, |workspace, cx| workspace.toggle_conversation(cx));
    })
    .expect("expand the conversation");
    chip_names(
        &mut cx,
        window,
        (READER_CHIP_HEIGHT, 33.0, READER_TEXT),
        labels,
    )
}

fn composer_names(
    theme: ThemePreference,
    names: &[&str],
    labels: &[String],
) -> Vec<Vec<Vec<Pixel>>> {
    let files = tempfile::tempdir().expect("tempdir");
    let paths: Vec<PathBuf> = names
        .iter()
        // The way Finder often stores Hangul.
        .map(|name| files.path().join(name.nfd().collect::<String>()))
        .collect();
    for path in &paths {
        std::fs::write(path, b"hello").expect("write");
    }
    let mailbox = Mailbox::open();
    let mut cx = app(theme, MessageView::Clean);
    let backend = backend_of(&mailbox, &mut cx);
    let main = mail_window(&mut cx, backend, 1040.0);
    settle(&mut cx, main.into());
    cx.update_window(main.into(), |_, window, cx| {
        window.dispatch_action(Box::new(pigeon_ui::actions::ComposeNew), cx)
    })
    .expect("start a message");
    cx.run_until_parked();
    let mut windows = cx.update(|cx| cx.windows()).into_iter();
    let window = windows
        .find_map(|window| window.downcast::<ComposerWindow>())
        .expect("a composer window");
    cx.update_window(window.into(), |view, window, cx| {
        let view = view
            .downcast::<ComposerWindow>()
            .expect("the composer window");
        let composer = view.read(cx).composer().clone();
        composer.update(cx, |composer, cx| composer.attach_paths(paths, window, cx));
    })
    .expect("attach");
    chip_names(
        &mut cx,
        window.into(),
        (COMPOSER_CHIP_HEIGHT, 8.0, COMPOSER_TEXT),
        labels,
    )
}

/// Draws chips for the long names, and chips for files that are really named like the shortened
/// names. The names in both must look the same.
fn chips_show_the_shortened_names(
    theme: ThemePreference,
    reader_labels: &[String],
    composer_labels: &[String],
) {
    let names = LONG_NAMES.map(|(name, ..)| name);
    let short: Vec<&str> = reader_labels.iter().map(String::as_str).collect();
    for (view, width) in [
        (MessageView::Clean, 1440.0),
        (MessageView::OriginalHtml, 1040.0),
    ] {
        let drawn = reader_names(theme, view, width, &names, reader_labels);
        let expected = reader_names(theme, view, width, &short, reader_labels);
        for ((drawn, expected), label) in drawn.iter().zip(&expected).zip(reader_labels) {
            assert!(drawn == expected, "{theme:?} {view:?}: {label}");
        }
    }
    let short: Vec<&str> = composer_labels.iter().map(String::as_str).collect();
    let drawn = composer_names(theme, &names, composer_labels);
    let expected = composer_names(theme, &short, composer_labels);
    for ((drawn, expected), label) in drawn.iter().zip(&expected).zip(composer_labels) {
        assert!(drawn == expected, "{theme:?} composer: {label}");
    }
}

fn main() {
    let cx = &mut app(ThemePreference::Light, MessageView::Clean);
    names_that_fit_are_whole(cx);
    let reader_labels = long_names_lose_their_middle(cx, READER_TEXT, str::to_string);
    let composer_labels = long_names_lose_their_middle(cx, COMPOSER_TEXT, normalize_filename_nfc);
    for theme in [
        ThemePreference::Light,
        ThemePreference::Dark,
        ThemePreference::TrueBlack,
    ] {
        chips_show_the_shortened_names(theme, &reader_labels, &composer_labels);
    }
    println!("attachment names keep their extensions in all three themes: {reader_labels:?}");
}

use gpui::{App, BorrowAppContext, Rgba, Window, WindowAppearance};
use noon::{DarkStyle, NoonColors, NoonTheme, ThemePreference, ThemeScheme};

use crate::preferences::Preferences;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    Light,
    #[default]
    Dark,
    TrueBlack,
}

impl ThemeMode {
    pub fn from_scheme(scheme: ThemeScheme) -> Self {
        match scheme {
            ThemeScheme::Light => Self::Light,
            ThemeScheme::Dark => Self::Dark,
            ThemeScheme::TrueBlack => Self::TrueBlack,
        }
    }

    pub fn current(cx: &App) -> Self {
        Self::from_scheme(noon::NoonAppExt::noon_scheme(cx))
    }

    pub fn is_dark(self) -> bool {
        self.scheme().is_dark()
    }

    /// The other side of a light and dark switch. `dark_style` is the dark theme the user reads in.
    pub fn toggled(self, dark_style: DarkStyle) -> Self {
        if self.is_dark() {
            Self::Light
        } else {
            Self::from_scheme(dark_style.scheme())
        }
    }

    pub fn preference(self) -> ThemePreference {
        match self {
            Self::Light => ThemePreference::Light,
            Self::Dark => ThemePreference::Dark,
            Self::TrueBlack => ThemePreference::TrueBlack,
        }
    }

    fn scheme(self) -> ThemeScheme {
        match self {
            Self::Light => ThemeScheme::Light,
            Self::Dark => ThemeScheme::Dark,
            Self::TrueBlack => ThemeScheme::TrueBlack,
        }
    }

    pub fn colors(self) -> ThemeColors {
        let noon = NoonColors::for_scheme(self.scheme());
        ThemeColors {
            card_bg: noon.bg.into(),
            text_primary: noon.text_1.into(),
            text_note: noon.text_3.into(),
            link: noon.info.text.into(),
            border: noon.border.into(),
        }
    }
}

impl ThemeMode {
    /// `None` for a light page, which shows a message as it is.
    pub fn dark_palette(self) -> Option<DarkPalette> {
        let ThemeColors {
            card_bg: canvas,
            link,
            ..
        } = self.colors();
        let text = opaque(237, 238, 243);
        let muted = opaque(180, 183, 197);
        match self {
            Self::Light => None,
            Self::Dark => Some(DarkPalette {
                canvas,
                container: opaque(29, 29, 36),
                card: opaque(35, 35, 44),
                text,
                muted,
                link,
                hairline: opaque(43, 43, 54),
            }),
            Self::TrueBlack => Some(DarkPalette {
                canvas,
                container: opaque(13, 13, 17),
                card: opaque(21, 21, 28),
                text,
                muted,
                link,
                hairline: opaque(31, 31, 38),
            }),
        }
    }
}

fn opaque(red: u8, green: u8, blue: u8) -> Rgba {
    let [r, g, b] = [red, green, blue].map(|part| f32::from(part) / 255.0);
    Rgba { r, g, b, a: 1.0 }
}

/// What takes the place of white paper, gray boxes and black ink in a message that has only a light
/// design. The surfaces rise from `canvas` to `card`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DarkPalette {
    pub canvas: Rgba,
    pub container: Rgba,
    pub card: Rgba,
    pub text: Rgba,
    pub muted: Rgba,
    /// For links that the sender gave no color.
    pub link: Rgba,
    pub hairline: Rgba,
}

/// Resolved surface colors handed to the sandboxed HTML document, which cannot read GPUI tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeColors {
    pub card_bg: Rgba,
    pub text_primary: Rgba,
    pub text_note: Rgba,
    pub link: Rgba,
    pub border: Rgba,
}

/// Also themes the native window frame. An explicit choice hides the real system appearance from
/// AppKit, so the system one is only read after that choice is cleared.
pub fn apply_theme_preference(preference: ThemePreference, dark_style: DarkStyle, cx: &mut App) {
    NoonTheme::init(cx);
    cx.set_window_appearance(match preference {
        ThemePreference::System => None,
        ThemePreference::Light => Some(WindowAppearance::Light),
        ThemePreference::Dark | ThemePreference::TrueBlack => Some(WindowAppearance::Dark),
    });
    cx.update_global::<NoonTheme, _>(|theme, _| {
        theme.set_dark_style(dark_style);
        theme.set_preference(preference);
    });
    sync_system_appearance(cx.window_appearance(), cx);
    cx.refresh_windows();
}

fn sync_system_appearance(appearance: WindowAppearance, cx: &mut App) {
    if cx.global::<NoonTheme>().preference() != ThemePreference::System {
        return;
    }
    let changed =
        cx.update_global::<NoonTheme, _>(|theme, _| theme.sync_window_appearance(appearance));
    if changed {
        cx.refresh_windows();
    }
}

/// Keeps the theme on the macOS appearance while `window` is open.
pub fn follow_system_appearance(window: &Window, cx: &mut App) {
    sync_system_appearance(window.appearance(), cx);
    window
        .observe_window_appearance(|window, cx| sync_system_appearance(window.appearance(), cx))
        .detach();
}

/// Flips what is on screen now, so the first press always changes something.
pub fn toggle_appearance(cx: &mut App) {
    let dark_style = Preferences::global(cx).dark_style;
    let next = ThemeMode::current(cx).toggled(dark_style).preference();
    Preferences::update(cx, |preferences| preferences.choose_appearance(next));
}

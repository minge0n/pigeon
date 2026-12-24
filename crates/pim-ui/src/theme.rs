use gpui::{App, BorrowAppContext, Rgba, Window, WindowAppearance};
use noon::{NoonColors, NoonTheme, ThemePreference, ThemeScheme};

use crate::preferences::Preferences;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    Light,
    #[default]
    Dark,
}

impl ThemeMode {
    pub fn from_scheme(scheme: ThemeScheme) -> Self {
        match scheme {
            ThemeScheme::Light => Self::Light,
            ThemeScheme::Dark => Self::Dark,
        }
    }

    pub fn current(cx: &App) -> Self {
        Self::from_scheme(noon::NoonAppExt::noon_scheme(cx))
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::Light => Self::Dark,
            Self::Dark => Self::Light,
        }
    }

    pub fn preference(self) -> ThemePreference {
        match self {
            Self::Light => ThemePreference::Light,
            Self::Dark => ThemePreference::Dark,
        }
    }

    pub fn colors(self) -> ThemeColors {
        let noon = match self {
            Self::Light => NoonColors::light(),
            Self::Dark => NoonColors::dark(),
        };
        ThemeColors {
            card_bg: noon.bg.into(),
            text_primary: noon.text_1.into(),
            link: noon.info.text.into(),
            border: noon.border.into(),
        }
    }
}

/// Resolved surface colors handed to the sandboxed HTML document, which cannot read GPUI tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeColors {
    pub card_bg: Rgba,
    pub text_primary: Rgba,
    pub link: Rgba,
    pub border: Rgba,
}

/// Also themes the native window frame. An explicit choice hides the real system appearance from
/// AppKit, so the system one is only read after that choice is cleared.
pub fn apply_theme_preference(preference: ThemePreference, cx: &mut App) {
    NoonTheme::init(cx);
    cx.set_window_appearance(match preference {
        ThemePreference::System => None,
        ThemePreference::Light => Some(WindowAppearance::Light),
        ThemePreference::Dark => Some(WindowAppearance::Dark),
    });
    cx.update_global::<NoonTheme, _>(|theme, _| theme.set_preference(preference));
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
    let next = ThemeMode::current(cx).toggled().preference();
    Preferences::update(cx, |preferences| preferences.appearance = next);
}

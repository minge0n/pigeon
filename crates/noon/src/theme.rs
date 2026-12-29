use gpui::{App, BorrowAppContext, Global, Subscription, Window, WindowAppearance};
use serde::{Deserialize, Serialize};

use crate::fonts::NoonFonts;
pub use crate::tokens::ThemeScheme;
use crate::tokens::{NoonColors, NoonShadows};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
    TrueBlack,
}

impl ThemePreference {
    pub const fn cycle(self) -> Self {
        match self {
            Self::System => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::TrueBlack,
            Self::TrueBlack => Self::System,
        }
    }

    pub const fn resolve(self, system: ThemeScheme) -> ThemeScheme {
        match self {
            Self::System => system,
            Self::Light => ThemeScheme::Light,
            Self::Dark => ThemeScheme::Dark,
            Self::TrueBlack => ThemeScheme::TrueBlack,
        }
    }

    /// The dark theme this choice names, if it names one.
    pub const fn dark_style(self) -> Option<DarkStyle> {
        match self {
            Self::Dark => Some(DarkStyle::Dark),
            Self::TrueBlack => Some(DarkStyle::TrueBlack),
            Self::System | Self::Light => None,
        }
    }
}

/// The dark theme to use while macOS is dark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum DarkStyle {
    #[default]
    Dark,
    TrueBlack,
}

impl DarkStyle {
    pub const fn scheme(self) -> ThemeScheme {
        match self {
            Self::Dark => ThemeScheme::Dark,
            Self::TrueBlack => ThemeScheme::TrueBlack,
        }
    }

    pub const fn preference(self) -> ThemePreference {
        match self {
            Self::Dark => ThemePreference::Dark,
            Self::TrueBlack => ThemePreference::TrueBlack,
        }
    }
}

pub fn scheme_from_window_appearance(
    appearance: WindowAppearance,
    dark_style: DarkStyle,
) -> ThemeScheme {
    match appearance {
        WindowAppearance::Dark | WindowAppearance::VibrantDark => dark_style.scheme(),
        WindowAppearance::Light | WindowAppearance::VibrantLight => ThemeScheme::Light,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NoonTokens {
    pub scheme: ThemeScheme,
    pub colors: NoonColors,
    pub shadows: NoonShadows,
}

impl NoonTokens {
    pub fn for_scheme(scheme: ThemeScheme) -> Self {
        let colors = NoonColors::for_scheme(scheme);
        let shadows = NoonShadows::for_scheme(scheme, &colors);
        Self {
            scheme,
            colors,
            shadows,
        }
    }

    pub fn light() -> Self {
        Self::for_scheme(ThemeScheme::Light)
    }

    pub fn dark() -> Self {
        Self::for_scheme(ThemeScheme::Dark)
    }

    pub fn true_black() -> Self {
        Self::for_scheme(ThemeScheme::TrueBlack)
    }
}

#[derive(Debug, Clone)]
pub struct NoonTheme {
    preference: ThemePreference,
    dark_style: DarkStyle,
    system_appearance: WindowAppearance,
    tokens: NoonTokens,
}

impl Global for NoonTheme {}

impl Default for NoonTheme {
    fn default() -> Self {
        Self::with_preference(ThemePreference::System)
    }
}

impl NoonTheme {
    pub fn with_preference(preference: ThemePreference) -> Self {
        Self {
            preference,
            dark_style: DarkStyle::default(),
            system_appearance: WindowAppearance::Light,
            tokens: NoonTokens::for_scheme(preference.resolve(ThemeScheme::Light)),
        }
    }

    pub fn light() -> Self {
        Self::with_preference(ThemePreference::Light)
    }

    pub fn dark() -> Self {
        Self::with_preference(ThemePreference::Dark)
    }

    pub fn true_black() -> Self {
        Self::with_preference(ThemePreference::TrueBlack)
    }

    pub fn init(cx: &mut App) {
        NoonFonts::init(cx);
        if !cx.has_global::<Self>() {
            cx.set_global(Self::default());
        }
    }

    pub fn preference(&self) -> ThemePreference {
        self.preference
    }

    pub fn scheme(&self) -> ThemeScheme {
        self.tokens.scheme
    }

    pub fn tokens(&self) -> &NoonTokens {
        &self.tokens
    }

    pub fn colors(&self) -> &NoonColors {
        &self.tokens.colors
    }

    pub fn shadows(&self) -> &NoonShadows {
        &self.tokens.shadows
    }

    pub fn set_preference(&mut self, preference: ThemePreference) {
        self.preference = preference;
        self.recompute();
    }

    /// Picks the dark theme that [`ThemePreference::System`] turns to.
    pub fn set_dark_style(&mut self, dark_style: DarkStyle) {
        self.dark_style = dark_style;
        self.recompute();
    }

    pub fn dark_style(&self) -> DarkStyle {
        self.dark_style
    }

    pub fn sync_window_appearance(&mut self, appearance: WindowAppearance) -> bool {
        self.system_appearance = appearance;
        self.recompute()
    }

    pub fn observe_window_appearance(window: &mut Window, cx: &mut App) -> Subscription {
        Self::init(cx);
        let initial = window.appearance();
        cx.update_global::<Self, _>(|theme, _| {
            theme.sync_window_appearance(initial);
        });
        window.observe_window_appearance(|window, cx| {
            let appearance = window.appearance();
            let changed =
                cx.update_global::<Self, _>(|theme, _| theme.sync_window_appearance(appearance));
            if changed {
                window.refresh();
            }
        })
    }

    fn recompute(&mut self) -> bool {
        let system = scheme_from_window_appearance(self.system_appearance, self.dark_style);
        let resolved = self.preference.resolve(system);
        if self.tokens.scheme == resolved {
            return false;
        }
        self.tokens = NoonTokens::for_scheme(resolved);
        true
    }
}

pub trait NoonAppExt {
    fn noon(&self) -> NoonTokens;
    fn noon_fonts(&self) -> NoonFonts;
    fn noon_scheme(&self) -> ThemeScheme;
}

impl NoonAppExt for App {
    fn noon(&self) -> NoonTokens {
        self.try_global::<NoonTheme>()
            .map(|theme| theme.tokens().clone())
            .unwrap_or_else(NoonTokens::light)
    }

    fn noon_fonts(&self) -> NoonFonts {
        self.try_global().cloned().unwrap_or_default()
    }

    fn noon_scheme(&self) -> ThemeScheme {
        self.try_global::<NoonTheme>()
            .map(NoonTheme::scheme)
            .unwrap_or(ThemeScheme::Light)
    }
}

use gpui::{App, BorrowAppContext, Global, Subscription, Window, WindowAppearance};
use serde::{Deserialize, Serialize};

pub use crate::tokens::ThemeScheme;
use crate::tokens::{NoonColors, NoonShadows};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    pub const fn cycle(self) -> Self {
        match self {
            Self::System => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::System,
        }
    }

    pub const fn resolve(self, system: ThemeScheme) -> ThemeScheme {
        match self {
            Self::System => system,
            Self::Light => ThemeScheme::Light,
            Self::Dark => ThemeScheme::Dark,
        }
    }
}

pub fn scheme_from_window_appearance(appearance: WindowAppearance) -> ThemeScheme {
    match appearance {
        WindowAppearance::Dark | WindowAppearance::VibrantDark => ThemeScheme::Dark,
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
}

#[derive(Debug, Clone)]
pub struct NoonTheme {
    preference: ThemePreference,
    system_scheme: ThemeScheme,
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
        let system_scheme = ThemeScheme::Light;
        let resolved = preference.resolve(system_scheme);
        Self {
            preference,
            system_scheme,
            tokens: NoonTokens::for_scheme(resolved),
        }
    }

    pub fn light() -> Self {
        Self::with_preference(ThemePreference::Light)
    }

    pub fn dark() -> Self {
        Self::with_preference(ThemePreference::Dark)
    }

    pub fn init(cx: &mut App) {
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

    pub fn sync_window_appearance(&mut self, appearance: WindowAppearance) -> bool {
        let next_system = scheme_from_window_appearance(appearance);
        self.system_scheme = next_system;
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
        let resolved = self.preference.resolve(self.system_scheme);
        if self.tokens.scheme == resolved {
            return false;
        }
        self.tokens = NoonTokens::for_scheme(resolved);
        true
    }
}

pub trait NoonAppExt {
    fn noon(&self) -> NoonTokens;
    fn noon_scheme(&self) -> ThemeScheme;
}

impl NoonAppExt for App {
    fn noon(&self) -> NoonTokens {
        self.try_global::<NoonTheme>()
            .map(|theme| theme.tokens().clone())
            .unwrap_or_else(NoonTokens::light)
    }

    fn noon_scheme(&self) -> ThemeScheme {
        self.try_global::<NoonTheme>()
            .map(NoonTheme::scheme)
            .unwrap_or(ThemeScheme::Light)
    }
}

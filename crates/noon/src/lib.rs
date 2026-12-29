#![forbid(unsafe_code)]

pub mod assets;
pub mod components;
pub mod domain;
pub mod fonts;
pub mod icons;
pub mod theme;
pub mod tokens;
pub mod utils;

pub use assets::NoonAssetSource;
pub use components::*;
pub use domain::{house_rules, *};
pub use fonts::NoonFonts;
pub use icons::{ICON_MAX_SIZE_PX, ICON_STROKE_WIDTH, Icon, IconName, Logo, PigeonMark};
pub use theme::{DarkStyle, NoonAppExt, NoonTheme, NoonTokens, ThemePreference, ThemeScheme};
pub use tokens::{
    CalendarColors, ControlHeight, EventColors, FontTokens, FontWeight, Inset, Layout, Leading,
    NoonColors, NoonShadows, ProjectHue, ProjectHueColors, Radius, SemanticPalette, Spacing,
    TypeScale, composite_over, hex, mix_srgb, relative_luminance, srgb, srgb_contrast_ratio,
    tabular_nums,
};
pub use utils::motion::{
    CubicBezier, Emphasis, HoverFade, MotionDuration, MotionExt, OVERLAY_RISE_PX, SETTLE_RISE_PX,
    SETTLE_SPRING, TOAST_RISE_PX, prefers_reduced_motion,
};
pub use utils::shortcut_text::shortcut_text;

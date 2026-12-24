use std::sync::Arc;

use gpui::{BoxShadow, FontFeatures, Hsla, Rgba, point, px, rgb, rgba};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ThemeScheme {
    #[default]
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProjectHue {
    Slate,
    Red,
    Orange,
    Amber,
    Green,
    Teal,
    Blue,
    Indigo,
    Violet,
    Pink,
}

impl ProjectHue {
    pub const ALL: [Self; 10] = [
        Self::Slate,
        Self::Red,
        Self::Orange,
        Self::Amber,
        Self::Green,
        Self::Teal,
        Self::Blue,
        Self::Indigo,
        Self::Violet,
        Self::Pink,
    ];

    pub const fn index(self) -> usize {
        match self {
            Self::Slate => 0,
            Self::Red => 1,
            Self::Orange => 2,
            Self::Amber => 3,
            Self::Green => 4,
            Self::Teal => 5,
            Self::Blue => 6,
            Self::Indigo => 7,
            Self::Violet => 8,
            Self::Pink => 9,
        }
    }

    pub const fn from_index(index: usize) -> Self {
        Self::ALL[index % Self::ALL.len()]
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Slate => "slate",
            Self::Red => "red",
            Self::Orange => "orange",
            Self::Amber => "amber",
            Self::Green => "green",
            Self::Teal => "teal",
            Self::Blue => "blue",
            Self::Indigo => "indigo",
            Self::Violet => "violet",
            Self::Pink => "pink",
        }
    }

    pub fn from_hex(color: u32) -> Self {
        let target = hex(color).to_rgb();
        let light = NoonColors::light();
        let mut best = Self::Blue;
        let mut best_dist = f32::MAX;
        for hue in Self::ALL {
            let candidate = light.project(hue).dot.to_rgb();
            let dr = target.r - candidate.r;
            let dg = target.g - candidate.g;
            let db = target.b - candidate.b;
            let dist = dr * dr + dg * dg + db * db;
            if dist < best_dist {
                best_dist = dist;
                best = hue;
            }
        }
        best
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SemanticPalette {
    pub base: Hsla,
    pub text: Hsla,
    pub soft: Hsla,
    pub border: Hsla,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProjectHueColors {
    pub dot: Hsla,
    pub fg: Hsla,
    pub bg: Hsla,
    pub soft: Hsla,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NoonColors {
    pub bg: Hsla,
    pub bg_sidebar: Hsla,
    pub surface: Hsla,
    pub card_bg: Hsla,
    pub surface_2: Hsla,
    pub surface_3: Hsla,
    pub tint: Hsla,
    pub callout: Hsla,
    pub overlay: Hsla,
    pub segment_bg: Hsla,
    pub input_bg: Hsla,
    pub border: Hsla,
    pub border_strong: Hsla,
    pub input: Hsla,
    pub text_1: Hsla,
    pub text_2: Hsla,
    pub text_3: Hsla,
    pub text_4: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub accent_fg: Hsla,
    pub accent_soft: Hsla,
    pub accent_softer: Hsla,
    pub ring_color: Hsla,
    pub ring_halo: Hsla,
    pub selection: Hsla,
    pub info: SemanticPalette,
    pub danger: SemanticPalette,
    pub danger_solid: Hsla,
    pub danger_solid_hover: Hsla,
    pub danger_solid_fg: Hsla,
    pub warn: SemanticPalette,
    pub ok: SemanticPalette,
    pub projects: [ProjectHueColors; 10],
}

impl NoonColors {
    pub fn for_scheme(scheme: ThemeScheme) -> Self {
        match scheme {
            ThemeScheme::Light => Self::light(),
            ThemeScheme::Dark => Self::dark(),
        }
    }

    pub fn light() -> Self {
        let tint = srgb(0, 0, 0, 0.025);
        let info_soft = srgb(10, 108, 255, 0.08);
        let danger_soft = srgb(240, 35, 59, 0.07);
        let warn_soft = srgb(247, 99, 0, 0.08);
        let ok_soft = srgb(23, 169, 74, 0.08);

        Self {
            bg: hex(0xffffff),
            bg_sidebar: hex(0xffffff),
            surface: hex(0xffffff),
            card_bg: hex(0xffffff),
            surface_2: srgb(0, 0, 0, 0.045),
            surface_3: srgb(0, 0, 0, 0.075),
            tint,
            callout: tint,
            overlay: srgb(0, 0, 0, 0.36),
            segment_bg: hex(0xffffff),
            input_bg: rgba(0x00000000).into(),
            border: srgb(0, 0, 0, 0.08),
            border_strong: srgb(0, 0, 0, 0.14),
            input: srgb(0, 0, 0, 0.13),
            text_1: hex(0x0d0d0d),
            text_2: hex(0x4f4f4f),
            text_3: hex(0x767676),
            text_4: hex(0xc2c2c2),
            accent: hex(0x0d0d0d),
            accent_hover: hex(0x333333),
            accent_fg: hex(0xffffff),
            accent_soft: srgb(0, 0, 0, 0.05),
            accent_softer: srgb(0, 0, 0, 0.025),
            ring_color: srgb(0, 0, 0, 0.50),
            ring_halo: srgb(0, 0, 0, 0.08),
            selection: srgb(10, 108, 255, 0.18),
            info: SemanticPalette {
                base: hex(0x0a6cff),
                text: hex(0x0051d6),
                soft: info_soft,
                border: srgb(10, 108, 255, 0.24),
            },
            danger: SemanticPalette {
                base: hex(0xf0233b),
                text: hex(0xc8102e),
                soft: danger_soft,
                border: srgb(240, 35, 59, 0.24),
            },
            danger_solid: hex(0xe0162f),
            danger_solid_hover: mix_srgb(hex(0xe0162f), 0.88, hex(0x000000)),
            danger_solid_fg: hex(0xffffff),
            warn: SemanticPalette {
                base: hex(0xf76300),
                text: hex(0xb84200),
                soft: warn_soft,
                border: srgb(247, 99, 0, 0.24),
            },
            ok: SemanticPalette {
                base: hex(0x17a94a),
                text: hex(0x0b7a33),
                soft: ok_soft,
                border: srgb(23, 169, 74, 0.24),
            },
            projects: [
                ProjectHueColors {
                    dot: hex(0x6b6b78),
                    fg: hex(0x3b3b45),
                    bg: srgb(107, 107, 120, 0.12),
                    soft: tint,
                },
                ProjectHueColors {
                    dot: hex(0xf0233b),
                    fg: hex(0xc8102e),
                    bg: srgb(240, 35, 59, 0.12),
                    soft: danger_soft,
                },
                ProjectHueColors {
                    dot: hex(0xf76300),
                    fg: hex(0xb84200),
                    bg: srgb(247, 99, 0, 0.12),
                    soft: warn_soft,
                },
                ProjectHueColors {
                    dot: hex(0xd99400),
                    fg: hex(0x8f5c00),
                    bg: srgb(217, 148, 0, 0.16),
                    soft: srgb(217, 148, 0, 0.07),
                },
                ProjectHueColors {
                    dot: hex(0x17a94a),
                    fg: hex(0x0b7a33),
                    bg: srgb(23, 169, 74, 0.12),
                    soft: ok_soft,
                },
                ProjectHueColors {
                    dot: hex(0x00a4a0),
                    fg: hex(0x00716d),
                    bg: srgb(0, 164, 160, 0.12),
                    soft: srgb(0, 164, 160, 0.07),
                },
                ProjectHueColors {
                    dot: hex(0x0a6cff),
                    fg: hex(0x0051d6),
                    bg: srgb(10, 108, 255, 0.12),
                    soft: info_soft,
                },
                ProjectHueColors {
                    dot: hex(0x5747ff),
                    fg: hex(0x3f2fe0),
                    bg: srgb(87, 71, 255, 0.12),
                    soft: srgb(87, 71, 255, 0.07),
                },
                ProjectHueColors {
                    dot: hex(0x9b3df5),
                    fg: hex(0x7a1fd0),
                    bg: srgb(155, 61, 245, 0.12),
                    soft: srgb(155, 61, 245, 0.07),
                },
                ProjectHueColors {
                    dot: hex(0xf02d8c),
                    fg: hex(0xc4106a),
                    bg: srgb(240, 45, 140, 0.12),
                    soft: srgb(240, 45, 140, 0.07),
                },
            ],
        }
    }

    pub fn dark() -> Self {
        let tint = srgb(255, 255, 255, 0.04);
        let info_soft = srgb(10, 132, 255, 0.16);
        let danger_soft = srgb(255, 69, 58, 0.15);
        let warn_soft = srgb(255, 149, 0, 0.14);
        let ok_soft = srgb(48, 209, 88, 0.14);

        Self {
            bg: hex(0x000000),
            bg_sidebar: hex(0x000000),
            surface: hex(0x000000),
            card_bg: hex(0x000000),
            surface_2: srgb(255, 255, 255, 0.075),
            surface_3: srgb(255, 255, 255, 0.12),
            tint,
            callout: tint,
            overlay: srgb(0, 0, 0, 0.70),
            segment_bg: srgb(255, 255, 255, 0.14),
            input_bg: rgba(0x00000000).into(),
            border: srgb(255, 255, 255, 0.10),
            border_strong: srgb(255, 255, 255, 0.18),
            input: srgb(255, 255, 255, 0.16),
            text_1: hex(0xf3f3f3),
            text_2: hex(0xb4b4b4),
            text_3: hex(0x8c8c8c),
            text_4: hex(0x404040),
            accent: hex(0xf3f3f3),
            accent_hover: hex(0xd4d4d4),
            accent_fg: hex(0x000000),
            accent_soft: srgb(255, 255, 255, 0.08),
            accent_softer: srgb(255, 255, 255, 0.04),
            ring_color: srgb(255, 255, 255, 0.55),
            ring_halo: srgb(255, 255, 255, 0.12),
            selection: srgb(10, 132, 255, 0.38),
            info: SemanticPalette {
                base: hex(0x0a84ff),
                text: hex(0x7cbcff),
                soft: info_soft,
                border: srgb(10, 132, 255, 0.32),
            },
            danger: SemanticPalette {
                base: hex(0xff453a),
                text: hex(0xff8a82),
                soft: danger_soft,
                border: srgb(255, 69, 58, 0.32),
            },
            danger_solid: hex(0xe0162f),
            danger_solid_hover: mix_srgb(hex(0xe0162f), 0.88, hex(0x000000)),
            danger_solid_fg: hex(0xffffff),
            warn: SemanticPalette {
                base: hex(0xff9500),
                text: hex(0xffbb5c),
                soft: warn_soft,
                border: srgb(255, 149, 0, 0.32),
            },
            ok: SemanticPalette {
                base: hex(0x30d158),
                text: hex(0x7ae895),
                soft: ok_soft,
                border: srgb(48, 209, 88, 0.32),
            },
            projects: [
                ProjectHueColors {
                    dot: hex(0x9d9daa),
                    fg: hex(0xdadae2),
                    bg: srgb(157, 157, 170, 0.20),
                    soft: tint,
                },
                ProjectHueColors {
                    dot: hex(0xff453a),
                    fg: hex(0xff8a82),
                    bg: srgb(255, 69, 58, 0.20),
                    soft: danger_soft,
                },
                ProjectHueColors {
                    dot: hex(0xff9500),
                    fg: hex(0xffbb5c),
                    bg: srgb(255, 149, 0, 0.20),
                    soft: warn_soft,
                },
                ProjectHueColors {
                    dot: hex(0xffcc00),
                    fg: hex(0xffdc5c),
                    bg: srgb(255, 204, 0, 0.18),
                    soft: srgb(255, 204, 0, 0.13),
                },
                ProjectHueColors {
                    dot: hex(0x30d158),
                    fg: hex(0x7ae895),
                    bg: srgb(48, 209, 88, 0.20),
                    soft: ok_soft,
                },
                ProjectHueColors {
                    dot: hex(0x40d9d0),
                    fg: hex(0x86f0ea),
                    bg: srgb(64, 217, 208, 0.18),
                    soft: srgb(64, 217, 208, 0.13),
                },
                ProjectHueColors {
                    dot: hex(0x0a84ff),
                    fg: hex(0x7cbcff),
                    bg: srgb(10, 132, 255, 0.24),
                    soft: info_soft,
                },
                ProjectHueColors {
                    dot: hex(0x6e6bff),
                    fg: hex(0xb0aeff),
                    bg: srgb(110, 107, 255, 0.24),
                    soft: srgb(110, 107, 255, 0.13),
                },
                ProjectHueColors {
                    dot: hex(0xbf5af2),
                    fg: hex(0xdca6ff),
                    bg: srgb(191, 90, 242, 0.22),
                    soft: srgb(191, 90, 242, 0.13),
                },
                ProjectHueColors {
                    dot: hex(0xff4fa3),
                    fg: hex(0xffa3cf),
                    bg: srgb(255, 79, 163, 0.20),
                    soft: srgb(255, 79, 163, 0.13),
                },
            ],
        }
    }

    pub const fn project(&self, hue: ProjectHue) -> ProjectHueColors {
        self.projects[hue.index()]
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NoonShadows {
    pub resting: Vec<BoxShadow>,
    pub card: Vec<BoxShadow>,
    pub sm: Vec<BoxShadow>,
    pub segment: Vec<BoxShadow>,
    pub popover: Vec<BoxShadow>,
    pub lift: Vec<BoxShadow>,
    pub modal: Vec<BoxShadow>,
    pub ring: Vec<BoxShadow>,
    pub focus_ring: Vec<BoxShadow>,
}

impl NoonShadows {
    pub fn for_scheme(scheme: ThemeScheme, colors: &NoonColors) -> Self {
        let is_dark = scheme == ThemeScheme::Dark;
        let ring_1px = |color: Hsla| BoxShadow {
            color,
            offset: point(px(0.0), px(0.0)),
            blur_radius: px(0.0),
            spread_radius: px(1.0),
            inset: false,
        };
        let drop = |y: f32, blur: f32, spread: f32, alpha_light: f32, alpha_dark: f32| BoxShadow {
            color: srgb(0, 0, 0, if is_dark { alpha_dark } else { alpha_light }),
            offset: point(px(0.0), px(y)),
            blur_radius: px(blur),
            spread_radius: px(spread),
            inset: false,
        };

        let halo = BoxShadow {
            color: colors.ring_halo,
            offset: point(px(0.0), px(0.0)),
            blur_radius: px(0.0),
            spread_radius: px(3.0),
            inset: false,
        };

        Self {
            resting: Vec::new(),
            card: vec![ring_1px(colors.border)],
            sm: vec![ring_1px(colors.border), drop(1.0, 2.0, 0.0, 0.04, 0.60)],
            segment: vec![ring_1px(colors.border), drop(1.0, 2.0, 0.0, 0.06, 0.40)],
            popover: vec![
                ring_1px(colors.border_strong),
                drop(8.0, 24.0, -6.0, 0.14, 0.90),
                drop(2.0, 6.0, 0.0, 0.04, 0.60),
            ],
            lift: vec![
                ring_1px(colors.border_strong),
                drop(12.0, 28.0, -8.0, 0.18, 0.90),
            ],
            modal: vec![
                ring_1px(colors.border_strong),
                drop(24.0, 56.0, -12.0, 0.22, 0.95),
                drop(4.0, 12.0, 0.0, 0.05, 0.60),
            ],
            ring: vec![halo.clone()],
            focus_ring: vec![ring_1px(colors.ring_color), halo],
        }
    }
}

pub struct TypeScale;

impl TypeScale {
    pub const XS2: f32 = 11.0;
    pub const XS: f32 = 12.0;
    pub const SM: f32 = 13.0;
    pub const BASE: f32 = 14.0;
    pub const MD: f32 = 15.0;
    pub const LG: f32 = 16.0;
    pub const XL: f32 = 18.0;
    pub const XL2: f32 = 20.0;
    pub const XL3: f32 = 24.0;
    pub const DISPLAY: f32 = 28.0;

    pub const ALL: [f32; 10] = [
        Self::XS2,
        Self::XS,
        Self::SM,
        Self::BASE,
        Self::MD,
        Self::LG,
        Self::XL,
        Self::XL2,
        Self::XL3,
        Self::DISPLAY,
    ];
}

pub struct FontWeight;

impl FontWeight {
    pub const REGULAR: gpui::FontWeight = gpui::FontWeight::NORMAL;
    pub const MEDIUM: gpui::FontWeight = gpui::FontWeight::MEDIUM;
    pub const SEMIBOLD: gpui::FontWeight = gpui::FontWeight::SEMIBOLD;
}

pub struct Leading;

impl Leading {
    pub const HEADING: f32 = 1.25;
    pub const UI: f32 = 1.45;
    pub const PROSE: f32 = 1.6;
}

pub struct ControlHeight;

impl ControlHeight {
    pub const XS: f32 = 24.0;
    pub const SM: f32 = 30.0;
    pub const MD: f32 = 36.0;
    pub const LG: f32 = 40.0;
}

pub struct Radius;

impl Radius {
    pub const XS: f32 = 6.0;
    pub const SM: f32 = 8.0;
    pub const MD: f32 = 10.0;
    pub const LG: f32 = 16.0;
    pub const XL: f32 = 20.0;
    pub const FULL: f32 = 999.0;

    pub fn concentric(outer: f32, padding: f32) -> f32 {
        (outer - padding).max(0.0)
    }
}

pub struct Inset;

impl Inset {
    pub const SM_Y: f32 = 12.0;
    pub const SM_X: f32 = 16.0;
    pub const MD: f32 = 16.0;
    pub const LG: f32 = 20.0;
}

pub struct Spacing;

impl Spacing {
    pub const S2: f32 = 2.0;
    pub const S4: f32 = 4.0;
    pub const S6: f32 = 6.0;
    pub const S8: f32 = 8.0;
    pub const S10: f32 = 10.0;
    pub const S12: f32 = 12.0;
    pub const S14: f32 = 14.0;
    pub const S16: f32 = 16.0;
    pub const S20: f32 = 20.0;
    pub const S24: f32 = 24.0;
    pub const S28: f32 = 28.0;
    pub const S32: f32 = 32.0;
    pub const S40: f32 = 40.0;
    pub const S48: f32 = 48.0;
}

pub struct Layout;

impl Layout {
    pub const SIDEBAR_W: f32 = 260.0;
    pub const HEADER_H: f32 = 52.0;
    pub const PANEL_W: f32 = 460.0;
    pub const PAGE_MAX_W: f32 = 760.0;
    pub const PAGE_WIDE_MAX_W: f32 = 1200.0;
}

pub struct FontTokens;

impl FontTokens {
    pub const MONO_FAMILY: &'static str = "Menlo";
}

pub fn tabular_nums() -> FontFeatures {
    FontFeatures(Arc::new(vec![("tnum".to_string(), 1)]))
}

pub fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

pub fn srgb(r: u8, g: u8, b: u8, a: f32) -> Hsla {
    Rgba {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a: a.clamp(0.0, 1.0),
    }
    .into()
}

pub fn composite_over(fg: Hsla, bg: Hsla) -> Hsla {
    let f = fg.to_rgb();
    let b = bg.to_rgb();
    let out_a = f.a + b.a * (1.0 - f.a);
    if out_a <= f32::EPSILON {
        return rgba(0x00000000).into();
    }
    Rgba {
        r: (f.r * f.a + b.r * b.a * (1.0 - f.a)) / out_a,
        g: (f.g * f.a + b.g * b.a * (1.0 - f.a)) / out_a,
        b: (f.b * f.a + b.b * b.a * (1.0 - f.a)) / out_a,
        a: out_a,
    }
    .into()
}

pub fn mix_srgb(fg: Hsla, weight: f32, bg: Hsla) -> Hsla {
    let w = weight.clamp(0.0, 1.0);
    let f = fg.to_rgb();
    let b = bg.to_rgb();
    Rgba {
        r: f.r * w + b.r * (1.0 - w),
        g: f.g * w + b.g * (1.0 - w),
        b: f.b * w + b.b * (1.0 - w),
        a: f.a * w + b.a * (1.0 - w),
    }
    .into()
}

fn linearize_channel(channel: f32) -> f32 {
    let c = channel.clamp(0.0, 1.0);
    if c <= 0.03928 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

pub fn relative_luminance(color: Hsla) -> f32 {
    let rgb = color.to_rgb();
    0.2126 * linearize_channel(rgb.r)
        + 0.7152 * linearize_channel(rgb.g)
        + 0.0722 * linearize_channel(rgb.b)
}

pub fn srgb_contrast_ratio(a: Hsla, b: Hsla) -> f32 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

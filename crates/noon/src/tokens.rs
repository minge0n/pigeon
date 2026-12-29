use std::sync::Arc;

use gpui::{BoxShadow, FontFeatures, Hsla, Rgba, point, px, rgb, rgba};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ThemeScheme {
    #[default]
    Light,
    /// Cool obsidian. Bright text on pure black blooms, which tires the eyes over long reading.
    Dark,
    /// Pure black, for screens that turn black pixels off.
    TrueBlack,
}

impl ThemeScheme {
    pub const ALL: [Self; 3] = [Self::Light, Self::Dark, Self::TrueBlack];

    pub const fn is_dark(self) -> bool {
        match self {
            Self::Light => false,
            Self::Dark | Self::TrueBlack => true,
        }
    }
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

/// How the events of one calendar look. Every fill is opaque, so the grid never shows through
/// event text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EventColors {
    /// The calendar's own color, at full strength.
    pub spine: Hsla,
    pub fill: Hsla,
    pub fill_hover: Hsla,
    pub border: Hsla,
    /// The fill of events that take whole days.
    pub bar: Hsla,
    pub bar_hover: Hsla,
    pub bar_fg: Hsla,
    /// The calendar's color for a mark of a few pixels.
    pub dot: Hsla,
    /// The same on a surface filled with [`NoonColors::accent`].
    pub on_accent: Hsla,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CalendarColors {
    /// Days and hours inside the work schedule.
    pub work: Hsla,
    /// Days and hours outside it, recessed below [`Self::work`].
    pub off: Hsla,
    /// Lies over the column of the current day.
    pub today: Hsla,
    pub day_line: Hsla,
    pub hour_line: Hsla,
    pub half_hour_line: Hsla,
    pub now: Hsla,
    events: [EventColors; 10],
}

impl CalendarColors {
    pub const fn event(&self, hue: ProjectHue) -> EventColors {
        self.events[hue.index()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NoonColors {
    pub bg: Hsla,
    pub bg_sidebar: Hsla,
    pub surface: Hsla,
    pub card_bg: Hsla,
    pub surface_2: Hsla,
    pub surface_3: Hsla,
    /// The row of a list whose content is open next to it. Text of [`Self::text_2`] stays readable
    /// on it, and [`Self::text_3`] does not.
    pub row_open: Hsla,
    pub tint: Hsla,
    pub callout: Hsla,
    pub overlay: Hsla,
    pub segment_bg: Hsla,
    pub input_bg: Hsla,
    /// The inside of a text field or a pop-up button.
    pub field: Hsla,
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
    /// For a "maybe", between [`Self::ok`] and [`Self::danger`]. It is not a warning.
    pub tentative: SemanticPalette,
    pub projects: [ProjectHueColors; 10],
    pub calendar: CalendarColors,
}

const LIGHT_DOTS: [u32; 10] = [
    0x6b6b78, 0xf0233b, 0xf76300, 0xd99400, 0x17a94a, 0x00a4a0, 0x0a6cff, 0x5747ff, 0x9b3df5,
    0xf02d8c,
];
const LIGHT_INKS: [u32; 10] = [
    0x3b3b45, 0xc8102e, 0xb84200, 0x8f5c00, 0x0b7a33, 0x00716d, 0x0051d6, 0x3f2fe0, 0x7a1fd0,
    0xc4106a,
];
const DARK_DOTS: [u32; 10] = [
    0x9d9daa, 0xff453a, 0xff9500, 0xffcc00, 0x30d158, 0x40d9d0, 0x0a84ff, 0x6e6bff, 0xbf5af2,
    0xff4fa3,
];

fn light_events() -> [EventColors; 10] {
    let paper = hex(0xffffff);
    std::array::from_fn(|index| {
        let dot = hex(LIGHT_DOTS[index]);
        let ink = hex(LIGHT_INKS[index]);
        EventColors {
            spine: dot,
            fill: mix_srgb(dot, 0.16, paper),
            fill_hover: mix_srgb(dot, 0.24, paper),
            border: mix_srgb(dot, 0.36, paper),
            bar: ink,
            bar_hover: mix_srgb(ink, 0.88, hex(0x000000)),
            bar_fg: paper,
            dot: mix_srgb(dot, 0.55, ink),
            on_accent: hex(DARK_DOTS[index]),
        }
    })
}

/// Fills are mixed over `paper`, the color of a working hour. Bars are mixed into `shade`.
/// `[fill, hover]` is how strong the calendar's color gets under event text.
fn dark_events(
    paper: Hsla,
    [fill, hover]: [f32; 2],
    shade: Hsla,
    bar_fg: Hsla,
) -> [EventColors; 10] {
    std::array::from_fn(|index| {
        let dot = hex(DARK_DOTS[index]);
        EventColors {
            spine: dot,
            fill: mix_srgb(dot, fill, paper),
            fill_hover: mix_srgb(dot, hover, paper),
            border: mix_srgb(dot, 0.42, paper),
            bar: mix_srgb(dot, 0.50, shade),
            bar_hover: mix_srgb(dot, 0.44, shade),
            bar_fg,
            dot,
            on_accent: hex(LIGHT_INKS[index]),
        }
    })
}

fn dark_projects(
    tint: Hsla,
    info_soft: Hsla,
    danger_soft: Hsla,
    warn_soft: Hsla,
    ok_soft: Hsla,
) -> [ProjectHueColors; 10] {
    [
        ProjectHueColors {
            dot: hex(DARK_DOTS[0]),
            fg: hex(0xdadae2),
            bg: srgb(157, 157, 170, 0.20),
            soft: tint,
        },
        ProjectHueColors {
            dot: hex(DARK_DOTS[1]),
            fg: hex(0xff8a82),
            bg: srgb(255, 69, 58, 0.20),
            soft: danger_soft,
        },
        ProjectHueColors {
            dot: hex(DARK_DOTS[2]),
            fg: hex(0xffbb5c),
            bg: srgb(255, 149, 0, 0.20),
            soft: warn_soft,
        },
        ProjectHueColors {
            dot: hex(DARK_DOTS[3]),
            fg: hex(0xffdc5c),
            bg: srgb(255, 204, 0, 0.18),
            soft: srgb(255, 204, 0, 0.13),
        },
        ProjectHueColors {
            dot: hex(DARK_DOTS[4]),
            fg: hex(0x7ae895),
            bg: srgb(48, 209, 88, 0.20),
            soft: ok_soft,
        },
        ProjectHueColors {
            dot: hex(DARK_DOTS[5]),
            fg: hex(0x86f0ea),
            bg: srgb(64, 217, 208, 0.18),
            soft: srgb(64, 217, 208, 0.13),
        },
        ProjectHueColors {
            dot: hex(DARK_DOTS[6]),
            fg: hex(0x7cbcff),
            bg: srgb(10, 132, 255, 0.24),
            soft: info_soft,
        },
        ProjectHueColors {
            dot: hex(DARK_DOTS[7]),
            fg: hex(0xb0aeff),
            bg: srgb(110, 107, 255, 0.24),
            soft: srgb(110, 107, 255, 0.13),
        },
        ProjectHueColors {
            dot: hex(DARK_DOTS[8]),
            fg: hex(0xdca6ff),
            bg: srgb(191, 90, 242, 0.22),
            soft: srgb(191, 90, 242, 0.13),
        },
        ProjectHueColors {
            dot: hex(DARK_DOTS[9]),
            fg: hex(0xffa3cf),
            bg: srgb(255, 79, 163, 0.20),
            soft: srgb(255, 79, 163, 0.13),
        },
    ]
}

impl NoonColors {
    pub fn for_scheme(scheme: ThemeScheme) -> Self {
        match scheme {
            ThemeScheme::Light => Self::light(),
            ThemeScheme::Dark => Self::dark(),
            ThemeScheme::TrueBlack => Self::true_black(),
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
            row_open: srgb(0, 0, 0, 0.10),
            tint,
            callout: tint,
            overlay: srgb(0, 0, 0, 0.36),
            segment_bg: hex(0xffffff),
            input_bg: rgba(0x00000000).into(),
            field: hex(0xffffff),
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
            tentative: SemanticPalette {
                base: hex(0xd99400),
                text: hex(0x8f5c00),
                soft: srgb(217, 148, 0, 0.12),
                border: srgb(217, 148, 0, 0.36),
            },
            projects: [
                ProjectHueColors {
                    dot: hex(LIGHT_DOTS[0]),
                    fg: hex(LIGHT_INKS[0]),
                    bg: srgb(107, 107, 120, 0.12),
                    soft: tint,
                },
                ProjectHueColors {
                    dot: hex(LIGHT_DOTS[1]),
                    fg: hex(LIGHT_INKS[1]),
                    bg: srgb(240, 35, 59, 0.12),
                    soft: danger_soft,
                },
                ProjectHueColors {
                    dot: hex(LIGHT_DOTS[2]),
                    fg: hex(LIGHT_INKS[2]),
                    bg: srgb(247, 99, 0, 0.12),
                    soft: warn_soft,
                },
                ProjectHueColors {
                    dot: hex(LIGHT_DOTS[3]),
                    fg: hex(LIGHT_INKS[3]),
                    bg: srgb(217, 148, 0, 0.16),
                    soft: srgb(217, 148, 0, 0.07),
                },
                ProjectHueColors {
                    dot: hex(LIGHT_DOTS[4]),
                    fg: hex(LIGHT_INKS[4]),
                    bg: srgb(23, 169, 74, 0.12),
                    soft: ok_soft,
                },
                ProjectHueColors {
                    dot: hex(LIGHT_DOTS[5]),
                    fg: hex(LIGHT_INKS[5]),
                    bg: srgb(0, 164, 160, 0.12),
                    soft: srgb(0, 164, 160, 0.07),
                },
                ProjectHueColors {
                    dot: hex(LIGHT_DOTS[6]),
                    fg: hex(LIGHT_INKS[6]),
                    bg: srgb(10, 108, 255, 0.12),
                    soft: info_soft,
                },
                ProjectHueColors {
                    dot: hex(LIGHT_DOTS[7]),
                    fg: hex(LIGHT_INKS[7]),
                    bg: srgb(87, 71, 255, 0.12),
                    soft: srgb(87, 71, 255, 0.07),
                },
                ProjectHueColors {
                    dot: hex(LIGHT_DOTS[8]),
                    fg: hex(LIGHT_INKS[8]),
                    bg: srgb(155, 61, 245, 0.12),
                    soft: srgb(155, 61, 245, 0.07),
                },
                ProjectHueColors {
                    dot: hex(LIGHT_DOTS[9]),
                    fg: hex(LIGHT_INKS[9]),
                    bg: srgb(240, 45, 140, 0.12),
                    soft: srgb(240, 45, 140, 0.07),
                },
            ],
            calendar: CalendarColors {
                work: hex(0xffffff),
                off: hex(0xf5f5f5),
                today: srgb(10, 108, 255, 0.05),
                day_line: srgb(0, 0, 0, 0.12),
                hour_line: srgb(0, 0, 0, 0.10),
                half_hour_line: srgb(0, 0, 0, 0.045),
                now: hex(0xf0233b),
                events: light_events(),
            },
        }
    }

    pub fn dark() -> Self {
        let mist = |alpha: f32| srgb(190, 190, 245, alpha);
        let tint = mist(0.03);
        let info_soft = srgb(74, 158, 255, 0.16);
        let danger_soft = srgb(255, 92, 82, 0.15);
        let warn_soft = srgb(255, 160, 51, 0.14);
        let ok_soft = srgb(61, 208, 104, 0.14);

        Self {
            bg: hex(0x17171c),
            bg_sidebar: hex(0x121216),
            surface: hex(0x26262f),
            card_bg: hex(0x202027),
            surface_2: mist(0.12),
            surface_3: mist(0.15),
            row_open: mist(0.19),
            tint,
            callout: hex(0x1c1c22),
            overlay: srgb(8, 8, 12, 0.60),
            segment_bg: mist(0.18),
            input_bg: rgba(0x00000000).into(),
            field: hex(0x202027),
            border: mist(0.12),
            border_strong: mist(0.18),
            input: mist(0.20),
            text_1: hex(0xedeef3),
            text_2: hex(0xa2a5b3),
            text_3: hex(0x9498a7),
            text_4: hex(0x717584),
            accent: hex(0xedeef3),
            accent_hover: hex(0xcfd1db),
            accent_fg: hex(0x121216),
            accent_soft: mist(0.10),
            accent_softer: mist(0.05),
            ring_color: mist(0.62),
            ring_halo: mist(0.16),
            selection: srgb(74, 158, 255, 0.36),
            info: SemanticPalette {
                base: hex(0x4a9eff),
                text: hex(0x8cc4ff),
                soft: info_soft,
                border: srgb(74, 158, 255, 0.32),
            },
            danger: SemanticPalette {
                base: hex(0xff5c52),
                text: hex(0xff968f),
                soft: danger_soft,
                border: srgb(255, 92, 82, 0.32),
            },
            danger_solid: hex(0xe0162f),
            danger_solid_hover: mix_srgb(hex(0xe0162f), 0.88, hex(0x000000)),
            danger_solid_fg: hex(0xffffff),
            warn: SemanticPalette {
                base: hex(0xffa033),
                text: hex(0xffc274),
                soft: warn_soft,
                border: srgb(255, 160, 51, 0.32),
            },
            ok: SemanticPalette {
                base: hex(0x3dd068),
                text: hex(0x84e5a0),
                soft: ok_soft,
                border: srgb(61, 208, 104, 0.32),
            },
            tentative: SemanticPalette {
                base: hex(0xf5c518),
                text: hex(0xfbd968),
                soft: srgb(245, 197, 24, 0.14),
                border: srgb(245, 197, 24, 0.36),
            },
            projects: dark_projects(tint, info_soft, danger_soft, warn_soft, ok_soft),
            calendar: CalendarColors {
                work: hex(0x1c1c22),
                off: hex(0x121216),
                today: srgb(74, 158, 255, 0.11),
                day_line: mist(0.17),
                hour_line: mist(0.14),
                half_hour_line: mist(0.06),
                now: hex(0xff5c52),
                events: dark_events(hex(0x1c1c22), [0.13, 0.17], hex(0x08080c), hex(0xf4f5f9)),
            },
        }
    }

    pub fn true_black() -> Self {
        let tint = srgb(255, 255, 255, 0.04);
        let info_soft = srgb(10, 132, 255, 0.16);
        let danger_soft = srgb(255, 69, 58, 0.15);
        let warn_soft = srgb(255, 149, 0, 0.14);
        let ok_soft = srgb(48, 209, 88, 0.14);

        Self {
            bg: hex(0x000000),
            bg_sidebar: hex(0x000000),
            surface: hex(0x101010),
            card_bg: hex(0x080808),
            surface_2: srgb(255, 255, 255, 0.075),
            surface_3: srgb(255, 255, 255, 0.12),
            row_open: srgb(255, 255, 255, 0.16),
            tint,
            callout: tint,
            overlay: srgb(0, 0, 0, 0.70),
            segment_bg: srgb(255, 255, 255, 0.14),
            input_bg: rgba(0x00000000).into(),
            field: hex(0x080808),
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
            tentative: SemanticPalette {
                base: hex(0xffcc00),
                text: hex(0xffdc5c),
                soft: srgb(255, 204, 0, 0.14),
                border: srgb(255, 204, 0, 0.36),
            },
            projects: dark_projects(tint, info_soft, danger_soft, warn_soft, ok_soft),
            calendar: CalendarColors {
                work: hex(0x0d0d0d),
                off: hex(0x000000),
                today: srgb(10, 132, 255, 0.11),
                day_line: srgb(255, 255, 255, 0.15),
                hour_line: srgb(255, 255, 255, 0.13),
                half_hour_line: srgb(255, 255, 255, 0.055),
                now: hex(0xff453a),
                events: dark_events(hex(0x0d0d0d), [0.20, 0.26], hex(0x000000), hex(0xf3f3f3)),
            },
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
        let is_dark = scheme.is_dark();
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
    /// The families for text, best first. Empty where GPUI takes the font of the system itself.
    pub const UI_FAMILIES: &'static [&'static str] = if cfg!(target_os = "linux") {
        &[
            "Inter",
            "Cantarell",
            "Adwaita Sans",
            "Ubuntu Sans",
            "Ubuntu",
            "Noto Sans",
            "DejaVu Sans",
            "Liberation Sans",
        ]
    } else {
        &[]
    };
    /// The families for Hangul, Kana and Han. Without them Linux picks one by its weight, and bold
    /// Hangul gets serifs. Other systems choose well.
    pub const CJK_FAMILIES: &'static [&'static str] = if cfg!(target_os = "linux") {
        &[
            "Noto Sans CJK KR",
            "Noto Sans KR",
            "Noto Sans CJK JP",
            "Noto Sans CJK SC",
        ]
    } else {
        &[]
    };
    /// The families for code and addresses, best first.
    pub const MONO_FAMILIES: &'static [&'static str] = if cfg!(target_os = "macos") {
        &["Menlo"]
    } else if cfg!(target_os = "windows") {
        &["Cascadia Mono", "Consolas"]
    } else {
        &[
            "JetBrains Mono",
            "Noto Sans Mono",
            "DejaVu Sans Mono",
            "Liberation Mono",
        ]
    };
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

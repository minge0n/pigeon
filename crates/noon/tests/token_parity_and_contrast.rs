use gpui::WindowAppearance;
use noon::theme::{NoonTheme, ThemePreference, ThemeScheme};
use noon::tokens::{
    ControlHeight, FontWeight, Leading, NoonColors, ProjectHue, Radius, TypeScale, composite_over,
    mix_srgb, srgb_contrast_ratio, tabular_nums,
};

#[test]
fn pure_bases_and_monochrome_accent_match_noon_v0_6() {
    let light = NoonColors::light();
    let dark = NoonColors::dark();

    assert_eq!(light.bg, gpui::rgb(0xffffff).into());
    assert_eq!(light.surface, gpui::rgb(0xffffff).into());
    assert_eq!(light.accent, gpui::rgb(0x0d0d0d).into());
    assert_eq!(light.accent_fg, gpui::rgb(0xffffff).into());

    assert_eq!(dark.bg, gpui::rgb(0x000000).into());
    assert_eq!(dark.surface, gpui::rgb(0x000000).into());
    assert_eq!(dark.accent, gpui::rgb(0xf3f3f3).into());
    assert_eq!(dark.accent_fg, gpui::rgb(0x000000).into());
}

#[test]
fn wcag_aa_contrast_passes_for_text_semantic_and_project_hues() {
    for scheme in [ThemeScheme::Light, ThemeScheme::Dark] {
        let colors = NoonColors::for_scheme(scheme);

        for (name, fg) in [
            ("text_1", colors.text_1),
            ("text_2", colors.text_2),
            ("text_3", colors.text_3),
        ] {
            let ratio = srgb_contrast_ratio(fg, colors.bg);
            assert!(
                ratio >= 4.5,
                "{scheme:?} {name} contrast {ratio:.2} is below WCAG AA 4.5"
            );
        }

        let accent_ratio = srgb_contrast_ratio(colors.accent_fg, colors.accent);
        assert!(
            accent_ratio >= 15.0,
            "{scheme:?} accent contrast {accent_ratio:.2}"
        );

        let danger_solid_ratio = srgb_contrast_ratio(colors.danger_solid_fg, colors.danger_solid);
        assert!(
            danger_solid_ratio >= 4.8,
            "{scheme:?} danger_solid contrast {danger_solid_ratio:.2}"
        );

        for (name, sem) in [
            ("info", colors.info),
            ("danger", colors.danger),
            ("warn", colors.warn),
            ("ok", colors.ok),
        ] {
            let effective_bg = composite_over(sem.soft, colors.bg);
            let ratio = srgb_contrast_ratio(sem.text, effective_bg);
            assert!(
                ratio >= 4.5,
                "{scheme:?} semantic {name} contrast {ratio:.2} is below WCAG AA 4.5"
            );
        }

        for hue in ProjectHue::ALL {
            let pair = colors.project(hue);
            let effective_bg = composite_over(pair.bg, colors.bg);
            let ratio = srgb_contrast_ratio(pair.fg, effective_bg);
            assert!(
                ratio >= 4.5,
                "{scheme:?} project hue {hue:?} contrast {ratio:.2} is below WCAG AA 4.5"
            );
        }
    }
}

#[test]
fn scales_concentric_radii_and_tabular_nums_match_spec() {
    assert_eq!(
        TypeScale::ALL,
        [11.0, 12.0, 13.0, 14.0, 15.0, 16.0, 18.0, 20.0, 24.0, 28.0]
    );
    assert_eq!(FontWeight::REGULAR, gpui::FontWeight::NORMAL);
    assert_eq!(FontWeight::MEDIUM, gpui::FontWeight::MEDIUM);
    assert_eq!(FontWeight::SEMIBOLD, gpui::FontWeight::SEMIBOLD);
    assert_eq!(Leading::HEADING, 1.25);
    assert_eq!(Leading::UI, 1.45);
    assert_eq!(Leading::PROSE, 1.6);
    assert_eq!(ControlHeight::XS, 24.0);
    assert_eq!(ControlHeight::SM, 30.0);
    assert_eq!(ControlHeight::MD, 36.0);
    assert_eq!(ControlHeight::LG, 40.0);

    assert_eq!(Radius::LG - 6.0, Radius::MD);
    assert_eq!(Radius::concentric(Radius::LG, 6.0), Radius::MD);

    let features = tabular_nums();
    assert_eq!(features.tag_value_list(), &[("tnum".to_string(), 1)]);
}

#[test]
fn elevation_shadows_are_floating_only_and_include_dark_ring() {
    for scheme in [ThemeScheme::Light, ThemeScheme::Dark] {
        let theme = NoonTheme::with_preference(match scheme {
            ThemeScheme::Light => ThemePreference::Light,
            ThemeScheme::Dark => ThemePreference::Dark,
        });
        let tokens = theme.tokens();
        assert!(tokens.shadows.resting.is_empty());
        assert_eq!(tokens.shadows.card.len(), 1);
        assert!(tokens.shadows.popover.len() >= 2);
        assert!(tokens.shadows.modal.len() >= 2);
        assert_eq!(tokens.shadows.popover[0].color, tokens.colors.border_strong);
        assert_eq!(tokens.shadows.modal[0].color, tokens.colors.border_strong);
    }
}

#[test]
fn theme_preference_resolves_window_appearance_and_mix_srgb_interpolates() {
    let mut theme = NoonTheme::with_preference(ThemePreference::System);
    theme.sync_window_appearance(WindowAppearance::Dark);
    assert_eq!(theme.scheme(), ThemeScheme::Dark);
    theme.sync_window_appearance(WindowAppearance::VibrantLight);
    assert_eq!(theme.scheme(), ThemeScheme::Light);

    theme.set_preference(ThemePreference::Dark);
    theme.sync_window_appearance(WindowAppearance::Light);
    assert_eq!(theme.scheme(), ThemeScheme::Dark);

    let mid = mix_srgb(gpui::rgb(0xffffff).into(), 0.5, gpui::rgb(0x000000).into());
    let rgba = mid.to_rgb();
    assert!((rgba.r - 0.5).abs() < 0.02);
    assert!((rgba.g - 0.5).abs() < 0.02);
    assert!((rgba.b - 0.5).abs() < 0.02);
}

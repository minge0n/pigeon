use gpui::WindowAppearance;
use noon::theme::{DarkStyle, NoonTheme, ThemePreference, ThemeScheme};
use noon::tokens::{
    ControlHeight, FontWeight, Leading, NoonColors, ProjectHue, Radius, TypeScale, composite_over,
    mix_srgb, relative_luminance, srgb_contrast_ratio, tabular_nums,
};

#[test]
fn each_theme_has_its_own_canvas_and_a_monochrome_accent() {
    let hex = |value| gpui::rgb(value).into();
    let light = NoonColors::light();
    assert_eq!((light.bg, light.surface), (hex(0xffffff), hex(0xffffff)));
    assert_eq!(
        (light.accent, light.accent_fg),
        (hex(0x0d0d0d), hex(0xffffff))
    );

    let dark = NoonColors::dark();
    assert_eq!((dark.bg, dark.bg_sidebar), (hex(0x17171c), hex(0x121216)));
    assert_eq!((dark.text_1, dark.text_2), (hex(0xedeef3), hex(0xa2a5b3)));
    assert_eq!(dark.accent, dark.text_1);

    let true_black = NoonColors::true_black();
    assert_eq!(true_black.bg, hex(0x000000));
    assert_eq!(true_black.bg_sidebar, hex(0x000000));
    assert_eq!(true_black.accent, true_black.text_1);
}

#[test]
fn dark_surfaces_get_lighter_with_height_and_keep_text_readable() {
    for scheme in [ThemeScheme::Dark, ThemeScheme::TrueBlack] {
        let colors = NoonColors::for_scheme(scheme);
        let depth =
            [colors.bg_sidebar, colors.bg, colors.card_bg, colors.surface].map(relative_luminance);
        assert!(depth.is_sorted(), "{scheme:?}: {depth:?}");
        assert!(depth[1] < depth[2] && depth[2] < depth[3], "{depth:?}");

        let on = |color| composite_over(color, colors.bg);
        for (place, surface) in [
            ("the sidebar", colors.bg_sidebar),
            ("the canvas", colors.bg),
            ("a card", colors.card_bg),
            ("a callout", on(colors.callout)),
            ("a popover", colors.surface),
            ("a pointed-at row", on(colors.tint)),
            ("a selected row", on(colors.surface_2)),
            ("a pressed row", on(colors.surface_3)),
        ] {
            for (name, text) in [
                ("text_1", colors.text_1),
                ("text_2", colors.text_2),
                ("text_3", colors.text_3),
            ] {
                let ratio = srgb_contrast_ratio(text, surface);
                assert!(ratio >= 4.5, "{scheme:?} {name} on {place}: {ratio:.2}");
            }
        }
        let menu_row = composite_over(colors.surface_2, colors.surface);
        for text in [colors.text_1, colors.text_2] {
            let ratio = srgb_contrast_ratio(text, menu_row);
            assert!(ratio >= 4.5, "{scheme:?} on a menu row: {ratio:.2}");
        }
    }
    let dark = NoonColors::dark();
    let reading = srgb_contrast_ratio(dark.text_1, dark.bg);
    assert!((12.0..=16.0).contains(&reading), "{reading:.1}");
}

#[test]
fn wcag_aa_contrast_passes_for_text_semantic_and_project_hues() {
    for scheme in ThemeScheme::ALL {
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
            ("tentative", colors.tentative),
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
fn the_open_row_stands_out_in_every_theme_and_stays_readable() {
    for scheme in ThemeScheme::ALL {
        let colors = NoonColors::for_scheme(scheme);
        let row = composite_over(colors.row_open, colors.bg);
        for text in [colors.text_1, colors.text_2] {
            let ratio = srgb_contrast_ratio(text, row);
            assert!(ratio >= 4.5, "{scheme:?}: text is only {ratio:.2}");
        }
        let hovered = composite_over(colors.tint, colors.bg);
        let (open, hover) = (
            srgb_contrast_ratio(row, colors.bg),
            srgb_contrast_ratio(hovered, colors.bg),
        );
        assert!(open >= 1.2, "{scheme:?}: the row is only {open:.2}");
        assert!(open - 1.0 >= 3.0 * (hover - 1.0), "{scheme:?}: {hover:.2}");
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
    for preference in [
        ThemePreference::Light,
        ThemePreference::Dark,
        ThemePreference::TrueBlack,
    ] {
        let theme = NoonTheme::with_preference(preference);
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

    theme.sync_window_appearance(WindowAppearance::Dark);
    theme.set_dark_style(DarkStyle::TrueBlack);
    assert_eq!(theme.scheme(), ThemeScheme::TrueBlack);
    theme.sync_window_appearance(WindowAppearance::Light);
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

#[test]
fn event_text_and_dots_stay_legible_on_every_calendar_color() {
    for scheme in ThemeScheme::ALL {
        let colors = NoonColors::for_scheme(scheme);
        for hue in ProjectHue::ALL {
            let event = colors.calendar.event(hue);
            for (name, text, surface) in [
                ("title on a card", colors.text_1, event.fill),
                ("time on a card", colors.text_2, event.fill),
                ("title on a hovered card", colors.text_1, event.fill_hover),
                ("time on a hovered card", colors.text_2, event.fill_hover),
                ("title on a bar", event.bar_fg, event.bar),
                ("title on a hovered bar", event.bar_fg, event.bar_hover),
            ] {
                let ratio = srgb_contrast_ratio(text, surface);
                assert!(ratio >= 4.5, "{scheme:?} {hue:?} {name}: {ratio:.2}");
            }
            for (name, dot, surface) in [
                ("today", event.on_accent, colors.accent),
                ("a plain date", event.dot, colors.bg),
                (
                    "a date on screen",
                    event.dot,
                    composite_over(colors.surface_3, colors.bg),
                ),
            ] {
                let ratio = srgb_contrast_ratio(dot, surface);
                assert!(ratio >= 3.0, "{scheme:?} {hue:?} dot on {name}: {ratio:.2}");
            }
        }
        for (name, surface) in [
            ("a work day", colors.calendar.work),
            ("a day off", colors.calendar.off),
            (
                "today",
                composite_over(colors.calendar.today, colors.calendar.work),
            ),
        ] {
            let ratio = srgb_contrast_ratio(colors.text_2, surface);
            assert!(ratio >= 4.5, "{scheme:?} hour labels on {name}: {ratio:.2}");
        }
        assert_ne!(colors.calendar.work, colors.calendar.off);
    }
}

//! The four appearances in Settings, and the page behind Original HTML in each of them.

#[path = "support/windows.rs"]
mod windows;

use std::sync::Arc;

use gpui::TestAppContext;
use noon::{NoonAppExt, NoonTheme, ThemePreference, ThemeScheme};
use pigeon_core::email_ast::OriginalHtml;
use pigeon_core::model::MessageId;
use pigeon_ui::webview::{SandboxedMessageDocument, build_sandboxed_html_document};
use pigeon_ui::{InMemoryDemoBackend, SettingsTab, ThemeMode, WorkspaceMode};
use windows::{click, open_demo, open_settings, preferences, shows};

fn scheme(cx: &mut TestAppContext) -> ThemeScheme {
    cx.update(|cx| cx.noon_scheme())
}

#[gpui::test]
fn settings_offers_both_dark_themes_and_a_style_for_a_dark_mac(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (_, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    let (_, mut settings) = open_settings(Arc::new(backend), SettingsTab::General, cx);

    assert!(shows(&mut settings, "dark-style-row"), "System is chosen");
    for (choice, shown) in [
        ("appearance-Light", ThemeScheme::Light),
        ("appearance-Dark", ThemeScheme::Dark),
        ("appearance-True Black", ThemeScheme::TrueBlack),
    ] {
        click(&mut settings, choice);
        assert_eq!(scheme(cx), shown);
        assert!(!shows(&mut settings, "dark-style-row"));
    }

    settings.simulate_keystrokes("cmd-shift-t");
    assert_eq!(scheme(cx), ThemeScheme::Light);
    cx.simulate_keystrokes("cmd-shift-t");
    assert_eq!(
        scheme(cx),
        ThemeScheme::TrueBlack,
        "the switch goes back to the dark theme that was chosen"
    );

    click(&mut settings, "appearance-System");
    click(&mut settings, "dark-style-Dark");
    assert_eq!(preferences(cx).appearance, ThemePreference::System);
    let dark_mac = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let mut theme = cx.global::<NoonTheme>().clone();
            theme.sync_window_appearance(gpui::WindowAppearance::Dark);
            theme.scheme()
        })
    };
    assert_eq!(dark_mac(cx), ThemeScheme::Dark);
    click(&mut settings, "dark-style-True Black");
    assert_eq!(dark_mac(cx), ThemeScheme::TrueBlack);
}

#[test]
fn original_html_sits_on_the_background_of_the_active_dark_theme() {
    for (theme, background) in [
        (ThemeMode::Dark, "--gpui-bg: #17171c;"),
        (ThemeMode::TrueBlack, "--gpui-bg: #000000;"),
    ] {
        for (page, is_inverted) in [
            ("<p>Hi</p>", false),
            (r##"<p style="color:#222">Hi</p>"##, true),
        ] {
            let html = build_sandboxed_html_document(&SandboxedMessageDocument {
                message_id: MessageId::new_v7(),
                page: Arc::new(OriginalHtml::read(page)),
                cid_resources: Arc::default(),
                remote_images_allowed: false,
                strips_link_tracking: true,
                theme,
                is_dark_aware: false,
                chosen_page: Some(theme),
            });
            assert!(html.contains(background), "{theme:?}: {html}");
            assert_eq!(html.contains("color-scheme: dark"), !is_inverted);
        }
    }
}

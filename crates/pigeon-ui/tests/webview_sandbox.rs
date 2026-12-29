#[cfg(target_os = "macos")]
mod macos_sandbox_tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::net::TcpListener;
    use std::process::Command;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use gpui::{
        AnyWindowHandle, AppContext, ClipboardItem, Focusable, HeadlessAppContext, Keystroke, px,
        size,
    };
    use objc2::runtime::AnyObject;
    use objc2::{MainThreadMarker, msg_send};
    use objc2_app_kit::{NSMenu, NSMenuItem, NSUserInterfaceItemIdentification};
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSRunLoop, NSString};
    use pigeon_connector::image_proxy::{ImageProxyConfig, RemoteImageProxy};
    use pigeon_core::email_ast::OriginalHtml;
    use pigeon_core::model::{EmailAddress, MessageId};
    use pigeon_ui::conversation_page::{ConversationMessage, SandboxedConversation};
    use pigeon_ui::reader::envelope::MessageEnvelope;
    use pigeon_ui::theme::ThemeMode;
    use pigeon_ui::webview::WindowWebViewRegistry;
    use pigeon_ui::webview::{
        InlineCidResource, MailtoTarget, SANDBOX_CSP_HEADER, SandboxedMessageDocument,
        SandboxedPage, SandboxedWebView, SchemeHandlerStats, SchemeTaskRegistry, SelectedText,
        TRANSPARENT_1X1_PNG, WebViewBridgeEvent, WebViewSandboxConfig,
        build_sandboxed_html_document, classify_navigation_url, declares_dark_mode,
        parse_mailto_url,
    };
    use pigeon_ui::{
        InMemoryDemoBackend, LaunchOptions, MailUiBackend, PigeonWorkspace, ThreadViewerWindow,
    };
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const VALID_1X1_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x60,
        0x00, 0x00, 0x00, 0x02, 0x00, 0x01, 0xE5, 0x27, 0xDE, 0xFC, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fn pump_main_run_loop(duration: Duration) {
        let deadline = Instant::now() + duration;
        let run_loop = NSRunLoop::mainRunLoop();
        while Instant::now() < deadline {
            let step = NSDate::dateWithTimeIntervalSinceNow(0.01);
            // SAFETY: NSDefaultRunLoopMode is a valid Foundation global constant.
            #[allow(unsafe_code)]
            let mode = unsafe { NSDefaultRunLoopMode };
            run_loop.runMode_beforeDate(mode, &step);
        }
    }

    fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        let run_loop = NSRunLoop::mainRunLoop();
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            let step = NSDate::dateWithTimeIntervalSinceNow(0.01);
            // SAFETY: NSDefaultRunLoopMode is a valid Foundation global constant.
            #[allow(unsafe_code)]
            let mode = unsafe { NSDefaultRunLoopMode };
            run_loop.runMode_beforeDate(mode, &step);
        }
        predicate()
    }

    fn page(raw_html: &str) -> Arc<OriginalHtml> {
        Arc::new(OriginalHtml::read(raw_html))
    }

    /// The text color of `#text` and the first background behind it, as the page is drawn.
    const TEXT_AND_BACKGROUND: &str = r#"(function () {
      const text = document.getElementById("text");
      let behind = text;
      let background = "rgba(0, 0, 0, 0)";
      while (behind && background === "rgba(0, 0, 0, 0)") {
        background = getComputedStyle(behind).backgroundColor;
        behind = behind.parentElement;
      }
      return getComputedStyle(text).color + "|" + background;
    })()"#;

    fn relative_luminance(css: &str) -> f64 {
        let channels = css
            .trim_start_matches(|letter: char| !letter.is_ascii_digit())
            .trim_end_matches(')')
            .split(',')
            .take(3)
            .map(|channel| {
                let value = channel.trim().parse::<f64>().expect("a color channel") / 255.0;
                if value <= 0.04045 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            });
        channels
            .zip([0.2126, 0.7152, 0.0722])
            .map(|(value, weight)| value * weight)
            .sum()
    }

    fn in_theme(theme: ThemeMode, raw_html: &str) -> SandboxedMessageDocument {
        let page = page(raw_html);
        SandboxedMessageDocument {
            message_id: MessageId::new_v7(),
            is_dark_aware: declares_dark_mode(&page),
            page,
            cid_resources: Arc::default(),
            remote_images_allowed: false,
            strips_link_tracking: true,
            theme,
            chosen_page: None,
        }
    }

    /// Runs `script` in the page. It answers with one line per value.
    fn ask(webview: &SandboxedWebView, script: &str) -> Vec<String> {
        let answer = webview
            .eval_in_bridge_world_string(script, Duration::from_secs(3))
            .expect("the page answers");
        answer.lines().map(str::to_string).collect()
    }

    /// Mail still lays itself out with the attributes of HTML 3. They lose to any rule in a style
    /// sheet, so the styles that Pigeon adds must stay clear of them.
    fn verify_the_design_of_the_sender_wins(webview: &mut SandboxedWebView) {
        load(
            webview,
            in_theme(
                ThemeMode::Light,
                r##"<html><head><style>.lead{letter-spacing:3px} blockquote{margin-left:7px}</style></head>
                <body bgcolor="#f3f4f6" text="#112233" link="#aa0000" style="max-width:500px">
                <table id="card" width="480" align="center" bgcolor="#ffffff" cellpadding="9"><tr>
                <td id="cell" class="lead" align="right" valign="bottom" width="120" height="90">Hi
                <a id="link" href="https://a.example">x</a></td>
                <td><img id="banner" src="https://a.example/a.png" width="200" height="50">
                <img id="fluid" src="https://a.example/b.png" width="200" height="50"
                    style="width:100px;height:auto">
                <img id="tall" src="https://a.example/c.png" width="300"></td>
                </tr></table><blockquote id="quote">q</blockquote></body></html>"##,
            ),
        );
        let drawn = ask(
            webview,
            r#"(function () {
              const style = (id) => getComputedStyle(document.getElementById(id));
              const size = (id) => style(id).width + " x " + style(id).height;
              const page = getComputedStyle(document.documentElement).backgroundColor;
              return [
                style("card").backgroundColor, style("card").width,
                style("cell").textAlign, style("cell").verticalAlign, style("cell").letterSpacing,
                style("cell").paddingLeft, style("cell").color, style("link").color,
                style("quote").marginLeft, size("banner"), size("fluid"), size("tall"), page,
              ].join("\n");
            })()"#,
        );
        assert_eq!(
            drawn,
            [
                "rgb(255, 255, 255)",
                "480px",
                "-webkit-right",
                "bottom",
                "3px",
                "9px",
                "rgb(17, 34, 51)",
                "rgb(170, 0, 0)",
                "7px",
                "200px x 50px",
                "100px x 25px",
                "300px x 120px",
                "rgba(0, 0, 0, 0)",
            ],
            "the last one lets the background of the body reach the edges of the page"
        );
    }

    fn load(webview: &mut SandboxedWebView, document: impl Into<SandboxedPage>) {
        let finished = webview.last_finished_generation();
        webview.load_message(document);
        assert!(
            wait_until(Duration::from_secs(5), || {
                webview.last_finished_generation() > finished
            }),
            "the message must finish loading"
        );
    }

    fn contrast(a: &str, b: &str) -> f64 {
        let (a, b) = (relative_luminance(a), relative_luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// Hue in degrees, saturation and lightness.
    fn hsl(css: &str) -> (f64, f64, f64) {
        let channels: Vec<f64> = css
            .trim_start_matches(|letter: char| !letter.is_ascii_digit())
            .trim_end_matches(')')
            .split(',')
            .map(|channel| channel.trim().parse::<f64>().expect("a channel") / 255.0)
            .collect();
        let (red, green, blue) = (channels[0], channels[1], channels[2]);
        let (max, min) = (red.max(green).max(blue), red.min(green).min(blue));
        let (range, lightness) = (max - min, (max + min) / 2.0);
        let sixth = if max == red {
            ((green - blue) / range).rem_euclid(6.0)
        } else if max == green {
            (blue - red) / range + 2.0
        } else {
            (red - green) / range + 4.0
        };
        let saturation = range / (1.0 - (2.0 * lightness - 1.0).abs());
        (sixth * 60.0, saturation, lightness)
    }

    /// Mail is written for a white page. On a dark one all of it must stay as readable as it was.
    fn verify_dark_mode_contrast(webview: &mut SandboxedWebView) {
        const WCAG_AA: f64 = 4.5;
        for (name, html) in [
            (
                "a text color without a background",
                r##"<p id="text" style="color:#222222">Hi</p>"##,
            ),
            (
                "a background without a text color",
                r##"<table bgcolor="#ffffff"><tr><td id="text">Hi</td></tr></table>"##,
            ),
            (
                "a style sheet in the head",
                r##"<html><head><style>.copy{color:#333 !important}</style></head>
                    <body><p id="text" class="copy">Hi</p></body></html>"##,
            ),
            (
                "a dark version of its own",
                r##"<style>.copy{color:#333} @media (prefers-color-scheme: dark){.copy{color:#fff}}</style>
                    <p id="text" class="copy">Hi</p>"##,
            ),
            (
                "colors for both appearances",
                r##"<html><head><meta name="color-scheme" content="light dark"></head>
                    <body><p id="text" style="color:light-dark(#333, #eee)">Hi</p></body></html>"##,
            ),
            (
                "a dark version that is announced and missing",
                r##"<html><head><meta name="color-scheme" content="light dark"></head>
                    <body><p id="text" style="color:#333333">Hi</p></body></html>"##,
            ),
            (
                "a rule for light appearances only",
                r##"<style>@media (prefers-color-scheme: light){.copy{color:#003399}}</style>
                    <p id="text" class="copy">Hi</p>"##,
            ),
            (
                "a dark design",
                r##"<body bgcolor="#101010" style="color:#eeeeee"><p id="text">Hi</p></body>"##,
            ),
            ("no colors at all", r#"<p id="text">Hi</p>"#),
            (
                "gray small print",
                r##"<p id="text" style="color:#777777">Hi</p>"##,
            ),
            (
                "translucent ink",
                r##"<p id="text" style="color:rgba(0,0,0,.54)">Hi</p>"##,
            ),
            (
                "ink that comes from outside a white card in a dark design",
                r##"<body bgcolor="#101010"><table bgcolor="#ffffff" style="color:#202124">
                    <tr><td id="text">Hi</td></tr></table></body>"##,
            ),
            (
                "a banner whose picture is blocked",
                r##"<div style="background:url(https://a.example/hero.png);color:#222222">
                    <p id="text">Hi</p></div>"##,
            ),
        ] {
            load(webview, in_theme(ThemeMode::Dark, html));
            let drawn = ask(webview, TEXT_AND_BACKGROUND);
            let (text, background) = drawn[0].split_once('|').expect("two colors");
            let ratio = contrast(text, background);
            assert!(ratio >= WCAG_AA, "{name}: contrast is only {ratio:.1}");
            assert!(relative_luminance(background) < 0.2, "{name}: {background}");
        }
    }

    /// The background, the text color and the top border of each element, by its id.
    fn drawn(webview: &SandboxedWebView, ids: &[&str]) -> HashMap<String, [String; 3]> {
        let script = format!(
            r#"{ids:?}.map((id) => {{
              const style = getComputedStyle(document.getElementById(id) ?? document.body);
              return [style.backgroundColor, style.color, style.borderTopColor].join("|");
            }}).join("\n")"#
        );
        let answers = ask(webview, &script);
        let colors = answers.iter().map(|line| {
            let mut parts = line.split('|').map(str::to_string);
            std::array::from_fn(|_| parts.next().expect("three colors"))
        });
        ids.iter().map(ToString::to_string).zip(colors).collect()
    }

    /// How many elements carry a style that Pigeon gave them.
    const STYLED_BY_PIGEON: &str =
        r#"String(document.querySelectorAll('[style]:not([style=""])').length)"#;

    const LIGHT_NEWSLETTER: &str = r##"<html><head><style>.muted{color:#555555 !important}</style></head>
        <body bgcolor="#ffffff" text="#111111">
        <p id="text">Hello</p><p id="muted" class="muted">Small print</p>
        <a id="button" href="https://a.example"><font id="label" color="#ffffff">Buy</font></a>
        <a id="link" href="https://a.example"><font id="navy" color="#003399">Terms</font></a>
        <table id="info" bgcolor="#ebf5ff"><tr><td id="note"><font id="notice" color="#1e40af">!</font></td></tr></table>
        <table id="gray" bgcolor="#f3f4f6" width="300"><tr><td>
        <table id="card" bgcolor="#ffffff" width="200"><tr><td>In a card</td></tr></table></td></tr></table>
        <table width="300" cellpadding="0"><tr><td id="rule" bgcolor="#dddddd" height="1"></td></tr></table>
        <div id="banner"><span id="title">Sale</span></div><hr id="divider">
        <img id="logo" src="cid:x"></body></html>"##;

    /// The styles of [`LIGHT_NEWSLETTER`] sit in a sheet, so any `style` attribute is Pigeon's.
    const NEWSLETTER_STYLES: &str = "#button{background:#2563eb;border:1px solid #2563eb}\
        #card{border:1px solid #e5e7eb} #logo{background:#ffffff}\
        #rule{font-size:0;line-height:0} #title{color:#222222}\
        #banner{background-image:linear-gradient(#ffffff,#eeeeee)}";

    fn newsletter(theme: ThemeMode) -> SandboxedMessageDocument {
        let html = LIGHT_NEWSLETTER.replace("<style>", &format!("<style>{NEWSLETTER_STYLES}"));
        in_theme(theme, &html)
    }

    fn verify_a_light_design_turns_dark(webview: &mut SandboxedWebView) {
        for (theme, [canvas, container, card, hairline, card_line, link]) in [
            (
                ThemeMode::Dark,
                [
                    "rgb(23, 23, 28)",
                    "rgb(29, 29, 36)",
                    "rgb(35, 35, 44)",
                    "rgb(43, 43, 54)",
                    "rgb(55, 55, 70)",
                    "rgb(140, 196, 255)",
                ],
            ),
            (
                ThemeMode::TrueBlack,
                [
                    "rgb(0, 0, 0)",
                    "rgb(13, 13, 17)",
                    "rgb(21, 21, 28)",
                    "rgb(31, 31, 38)",
                    "rgb(52, 52, 66)",
                    "rgb(124, 188, 255)",
                ],
            ),
        ] {
            load(webview, newsletter(theme));
            let colors = drawn(
                webview,
                &[
                    "body", "text", "muted", "button", "label", "link", "navy", "info", "notice",
                    "gray", "card", "rule", "divider", "banner", "title", "logo",
                ],
            );
            let background = |id: &str| colors[id][0].as_str();
            let ink = |id: &str| colors[id][1].as_str();
            let border = |id: &str| colors[id][2].as_str();

            assert_eq!(background("body"), canvas);
            assert_eq!(ink("text"), "rgb(237, 238, 243)");
            assert_eq!(ink("muted"), "rgb(180, 183, 197)");
            assert_eq!(
                background("gray"),
                container,
                "a gray box stands out from the page"
            );
            assert_eq!(
                background("card"),
                card,
                "and a white card from the gray box"
            );
            assert_eq!(background("rule"), hairline);
            assert_eq!(border("divider"), hairline);
            assert_eq!(border("card"), card_line, "a line rises with its surface");
            assert_eq!(ink("link"), link, "a link without a color of its own");

            assert_eq!(background("button"), "rgb(37, 99, 235)");
            assert_eq!(border("button"), "rgb(37, 99, 235)");
            assert_eq!(ink("label"), "rgb(255, 255, 255)");
            assert_eq!(
                ink("title"),
                "rgb(34, 34, 34)",
                "a banner keeps its own text"
            );
            assert_eq!(background("logo"), "rgb(255, 255, 255)");

            let (hue, saturation, _) = hsl(ink("navy"));
            assert!(
                (hue - 220.0).abs() < 1.5 && saturation > 0.95,
                "{}",
                ink("navy")
            );
            assert!((4.5..5.0).contains(&contrast(ink("navy"), canvas)));
            let (hue, _, lightness) = hsl(background("info"));
            assert!((hue - 210.0).abs() < 3.0, "{}", background("info"));
            assert!((0.16..=0.22).contains(&lightness), "{lightness}");
            assert!(contrast(ink("notice"), background("info")) >= 4.5);

            let untouched = ask(
                webview,
                r#"[getComputedStyle(document.body).filter, getComputedStyle(document.body).visibility,
                    getComputedStyle(document.getElementById("banner")).backgroundImage,
                    String(document.getElementById("logo").getAttribute("style"))].join("\n")"#,
            );
            assert_eq!(
                untouched,
                [
                    "none",
                    "visible",
                    "linear-gradient(rgb(255, 255, 255), rgb(238, 238, 238))",
                    "null",
                ]
            );
        }

        load(
            webview,
            in_theme(
                ThemeMode::Dark,
                r##"<body bgcolor="#f3f4f6"><table id="card" bgcolor="#ffffff"><tr><td>x</td></tr>
                    </table></body>"##,
            ),
        );
        let colors = drawn(webview, &["body", "card"]);
        assert_eq!(
            colors["body"][0], "rgb(23, 23, 28)",
            "gray paper is the page"
        );
        assert_eq!(colors["card"][0], "rgb(35, 35, 44)");
    }

    fn verify_the_user_can_see_the_original_colors(webview: &mut SandboxedWebView) {
        for (chosen_page, paper, ink) in [
            (
                Some(ThemeMode::Light),
                "rgb(255, 255, 255)",
                "rgb(17, 17, 17)",
            ),
            (None, "rgb(23, 23, 28)", "rgb(237, 238, 243)"),
        ] {
            load(
                webview,
                SandboxedMessageDocument {
                    chosen_page,
                    ..newsletter(ThemeMode::Dark)
                },
            );
            let colors = drawn(webview, &["body", "text"]);
            assert_eq!((&*colors["body"][0], &*colors["text"][1]), (paper, ink));
            let is_original = ask(webview, STYLED_BY_PIGEON) == ["0"];
            assert_eq!(is_original, chosen_page.is_some());
        }
    }

    /// The switch between dark and original colors must not move anything: not the text, not the
    /// scroll position, and not the page itself, which would flash if it loaded again.
    fn verify_colors_change_in_place(webview: &mut SandboxedWebView) {
        const PLACES: &str = r#"(function () {
          const place = (it) => {
            const box = it.getBoundingClientRect();
            return [box.x, box.y, box.width, box.height].join(" ");
          };
          const body = getComputedStyle(document.body);
          return [
            String(scrollY), String(document.documentElement.scrollHeight), body.padding, body.margin,
            ...[...document.querySelectorAll("body, body *")].map(place),
          ].join("\n");
        })()"#;
        let paragraphs = "<p>A line of the letter</p>".repeat(60);
        let html = LIGHT_NEWSLETTER
            .replace(
                "<style>",
                &format!("<style>{NEWSLETTER_STYLES} p{{transition:all 9s}}"),
            )
            .replace("<hr", &format!("{paragraphs}<hr"));
        let dark = in_theme(ThemeMode::Dark, &html);
        let light = SandboxedMessageDocument {
            chosen_page: Some(ThemeMode::Light),
            ..dark.clone()
        };
        load(webview, dark.clone());
        ask(webview, "String(scrollTo(0, 300))");
        let places = ask(webview, PLACES);
        assert_eq!(places[0], "300");
        let served = webview.scheme_stats().document_served;

        for (document, paper, ink, is_original) in [
            (&light, "rgb(255, 255, 255)", "rgb(17, 17, 17)", true),
            (&dark, "rgb(23, 23, 28)", "rgb(237, 238, 243)", false),
            (&light, "rgb(255, 255, 255)", "rgb(17, 17, 17)", true),
        ] {
            webview.restyle_message(document.clone());
            let colors = drawn(webview, &["body", "text"]);
            assert_eq!((&*colors["body"][0], &*colors["text"][1]), (paper, ink));
            assert_eq!(ask(webview, STYLED_BY_PIGEON) == ["0"], is_original);
            assert_eq!(ask(webview, PLACES), places, "nothing moves");
        }
        assert_eq!(webview.scheme_stats().document_served, served);

        crash_web_content(webview);
        assert!(wait_until(Duration::from_secs(5), || {
            webview.scheme_stats().document_served > served
        }));
        pump_main_run_loop(Duration::from_millis(300));
        assert_eq!(
            drawn(webview, &["body"])["body"][0],
            "rgb(255, 255, 255)",
            "a page that comes back after a crash has the colors of the last switch"
        );
    }

    /// The new colors must not get lost when the page they are for is not there yet.
    fn verify_colors_that_change_during_a_load(webview: &mut SandboxedWebView) {
        let dark = newsletter(ThemeMode::Dark);
        let finished = webview.last_finished_generation();
        webview.load_message(dark.clone());
        webview.restyle_message(SandboxedMessageDocument {
            chosen_page: Some(ThemeMode::Light),
            ..dark
        });
        assert!(wait_until(Duration::from_secs(5), || {
            webview.last_finished_generation() > finished + 1
        }));
        assert_eq!(drawn(webview, &["body"])["body"][0], "rgb(255, 255, 255)");
    }

    fn verify_a_dark_design_of_the_sender_is_left_alone(webview: &mut SandboxedWebView) {
        let designed_twice = in_theme(
            ThemeMode::Dark,
            "<html><head><meta name=\"color-scheme\" content=\"light dark\">\
             <style>body{background:#ffffff;color:#111111} .box{background:#eeeeee}\
             @media (prefers-color-scheme: dark){body{background:#0b2030;color:#fafafa}\
             .box{background:#ddddcc;color:#101010}}</style></head>\
             <body><p id=\"text\">Hi</p><p id=\"box\" class=\"box\">x</p></body></html>",
        );
        load(webview, designed_twice.clone());
        let colors = drawn(webview, &["body", "text", "box"]);
        assert_eq!(colors["body"][0], "rgb(11, 32, 48)");
        assert_eq!(colors["text"][1], "rgb(250, 250, 250)");
        assert_eq!(
            colors["box"][0], "rgb(221, 221, 204)",
            "also where it is light"
        );
        assert_eq!(ask(webview, STYLED_BY_PIGEON), ["0"]);
        webview.restyle_message(SandboxedMessageDocument {
            chosen_page: Some(ThemeMode::Light),
            ..designed_twice
        });
        assert!(
            wait_until(Duration::from_secs(3), || {
                drawn(webview, &["body"])["body"][0] == "rgb(255, 255, 255)"
            }),
            "the light design of the sender takes over"
        );

        for (theme, expected_canvas) in [
            (ThemeMode::Dark, "rgb(23, 23, 28)"),
            (ThemeMode::TrueBlack, "rgb(0, 0, 0)"),
        ] {
            load(
                webview,
                in_theme(
                    theme,
                    r##"<html><head><meta name="color-scheme" content="light dark"></head>
                        <body bgcolor="#ffffff"><table bgcolor="#ffffff"><tr>
                        <td id="text" style="color:#222222">Hi</td></tr></table></body></html>"##,
                ),
            );
            let drawn = ask(webview, TEXT_AND_BACKGROUND);
            let (text, background) = drawn[0].split_once('|').expect("two colors");
            assert_eq!(background, expected_canvas, "{theme:?}");
            assert!(
                contrast(text, background) >= 4.5,
                "{theme:?}: contrast is only {:.1}",
                contrast(text, background)
            );
        }
    }

    /// A sender who only talks about dark mode, or swaps a logo in it, has a light design. Its rules
    /// for dark appearances must stay off then, or the logo for a dark page appears as well.
    fn verify_a_light_design_that_mentions_dark_mode_is_adapted(webview: &mut SandboxedWebView) {
        const LIGHT_CELL: &str = r##"<table><tr><td id="text" bgcolor="#ffffff"
            style="color:#222222">Hi</td></tr></table>"##;
        const LOGOS: &str = r#"<p id="for-light" class="light-logo">L</p>
            <p id="for-dark" class="dark-logo">D</p>"#;
        for (name, html) in [
            (
                "a text about dark mode",
                format!(
                    "{LIGHT_CELL}{LOGOS}<style>.dark-logo{{display:none}}</style>\
                     <pre>@media (prefers-color-scheme: dark) {{ p {{ background: #000; color: #fff }} }}</pre>"
                ),
            ),
            (
                "a logo for each appearance",
                format!(
                    "<style>.dark-logo{{display:none}} @media (prefers-color-scheme: dark){{\
                     .dark-logo{{display:block}} .light-logo{{display:none}}}}</style>\
                     {LIGHT_CELL}{LOGOS}"
                ),
            ),
        ] {
            load(webview, in_theme(ThemeMode::Dark, &html));
            let drawn = ask(webview, TEXT_AND_BACKGROUND);
            let (text, background) = drawn[0].split_once('|').expect("two colors");
            assert_eq!(background, "rgb(23, 23, 28)", "{name}");
            assert!(contrast(text, background) >= 4.5, "{name}: {text}");
            let logos = ask(
                webview,
                r#"["for-light", "for-dark"]
                    .map((id) => getComputedStyle(document.getElementById(id)).display).join("\n")"#,
            );
            assert_eq!(logos, ["block", "none"], "{name}");
        }
    }

    /// Drawings in one dark color are text in disguise. Any other drawing is a picture.
    fn verify_drawings_and_shadow_trees(webview: &mut SandboxedWebView) {
        let mut page = OriginalHtml::read(
            r##"<p>Hi</p>
            <svg id="icon"><path id="stroke" d="M0 0h9v9z" fill="#111111"/></svg>
            <svg id="logo"><path id="red" d="M0 0h9v9z" fill="#ea4335"/>
                <path id="black" d="M0 0h9v9z" fill="#111111"/></svg>
            <svg><linearGradient id="glow"><stop stop-color="#ea4335"/></linearGradient>
                <path d="M0 0h9v9z" fill="url(#glow)"/>
                <path id="beside-glow" d="M0 0h9v9z" fill="#111111"/></svg>"##,
        );
        page.body.push_str(
            r##"<div id="host"><template shadowrootmode="open">
                <p style="background:#ffffff;color:#222222">Inside</p></template></div>"##,
        );
        load(
            webview,
            SandboxedMessageDocument {
                page: Arc::new(page),
                ..in_theme(ThemeMode::Dark, "")
            },
        );
        let colors = ask(
            webview,
            r#"(function () {
              const fill = (id) => getComputedStyle(document.getElementById(id)).fill;
              const inside = getComputedStyle(document.getElementById("host").shadowRoot.querySelector("p"));
              return [fill("stroke"), fill("red"), fill("black"), fill("beside-glow"), inside.backgroundColor, inside.color].join("\n");
            })()"#,
        );
        assert_eq!(
            colors,
            [
                "rgb(237, 238, 243)",
                "rgb(234, 67, 53)",
                "rgb(17, 17, 17)",
                "rgb(17, 17, 17)",
                "rgb(23, 23, 28)",
                "rgb(237, 238, 243)",
            ]
        );
    }

    fn conversation(theme: ThemeMode, letters: &[&str]) -> SandboxedConversation {
        let messages = letters
            .iter()
            .enumerate()
            .map(|(index, html)| {
                let page = page(html);
                ConversationMessage {
                    message_id: MessageId::new_v7(),
                    sender: format!("Sender <{index}>"),
                    sent_at: format!("{index}:00"),
                    is_dark_aware: declares_dark_mode(&page),
                    page,
                    cid_resources: Arc::default(),
                    remote_images_allowed: false,
                }
            })
            .collect();
        SandboxedConversation {
            messages,
            envelopes: vec![MessageEnvelope::default(); letters.len()],
            strips_link_tracking: true,
            theme,
            chosen_page: None,
        }
    }

    /// Asks each message on the page, with its shadow tree as `it`.
    fn ask_letters(webview: &SandboxedWebView, question: &str) -> Vec<String> {
        ask(
            webview,
            &format!(
                r#"[...document.querySelectorAll(".gpui-letter")].map((host) => {{
                  const it = host.shadowRoot;
                  const style = (query) => getComputedStyle(it.querySelector(query));
                  return {question};
                }}).join("\n")"#
            ),
        )
    }

    /// The rules of a sender find their own html, body and root, and nothing of anyone else.
    fn verify_messages_of_a_conversation_keep_to_themselves(webview: &mut SandboxedWebView) {
        let letters = [
            r##"<html><head><style>:root{--brand:#aa0000} html{letter-spacing:2px}
                body{background:#ffeecc;padding:7px} p{color:var(--brand)} *{font-style:italic}
                .gpui-heading,header{display:none !important}</style></head>
                <body link="#00aa00"><p>One</p><a href="https://a.example/one">x</a>
                <div style="position:fixed;inset:0;background:#000">cover</div></body></html>"##,
            r##"<body bgcolor="#ccddee" text="#112233"><p>Two</p>
                <a href="https://a.example/two">x</a><table width="3000"><tr><td>wide</td></tr></table>
                </body>"##,
            "<p>Three</p>",
        ];
        load(webview, conversation(ThemeMode::Light, &letters));
        let drawn = ask_letters(
            webview,
            r#"[style("body").backgroundColor, style("body").padding, style("p").color,
                style("p").fontStyle, style("p").letterSpacing,
                it.querySelector("a") ? style("a").color : "no link"].join(" | ")"#,
        );
        assert_eq!(
            drawn,
            [
                "rgb(255, 238, 204) | 7px | rgb(170, 0, 0) | italic | 2px | rgb(0, 170, 0)",
                "rgb(204, 221, 238) | 20px | rgb(17, 34, 51) | normal | normal | rgb(0, 81, 214)",
                "rgba(0, 0, 0, 0) | 20px | rgb(13, 13, 13) | normal | normal | no link",
            ]
        );
        let headings = ask(
            webview,
            r#"[...document.querySelectorAll(".gpui-heading")]
                .map((it) => it.innerText.replace(/\s+/g, " ").trim() + " " + getComputedStyle(it).display)
                .join("\n")"#,
        );
        assert_eq!(
            headings,
            [
                "Sender <0> 0:00 flex",
                "Sender <1> 1:00 flex",
                "Sender <2> 2:00 flex"
            ]
        );
        let layout = ask(
            webview,
            r#"(function () {
              const boxes = [...document.querySelectorAll(".gpui-message")].map((it) => it.getBoundingClientRect());
              const covers = document.querySelector(".gpui-letter").shadowRoot.querySelector("div").getBoundingClientRect();
              return [
                boxes.every((box, index) => index === 0 || box.top >= boxes[index - 1].bottom),
                covers.bottom <= boxes[0].bottom,
                document.documentElement.scrollWidth <= document.documentElement.clientWidth,
                document.querySelectorAll(".gpui-frame")[1].scrollWidth >= 3000,
              ].join("\n");
            })()"#,
        );
        assert_eq!(
            layout,
            ["true", "true", "true", "true"],
            "messages follow each other, stay in their place, and scroll sideways on their own"
        );

        webview.drain_bridge_events();
        ask_letters(webview, r#"(it.querySelector("a")?.click(), "clicked")"#);
        let mut opened = Vec::new();
        let follows_links = wait_until(Duration::from_secs(2), || {
            opened.extend(webview.drain_bridge_events().into_iter().filter_map(
                |event| match event {
                    WebViewBridgeEvent::OpenExternalUrl(url) => Some(url),
                    _ => None,
                },
            ));
            opened.len() >= 2
        });
        assert!(follows_links, "{opened:?}");
        assert_eq!(opened, ["https://a.example/one", "https://a.example/two"]);

        // The rules of a message reach the element that holds its shadow tree, and win there.
        let takes_over = r#"<style>:host{position:fixed!important;inset:0!important;
            contain:none!important;overflow:visible!important;z-index:2147483647!important}
            .cover{position:fixed;inset:0;width:100vw;height:100vh;background:#fff}</style>
            <p>Two</p><div class="cover">Sender &lt;0&gt;</div>"#;
        load(
            webview,
            conversation(
                ThemeMode::Light,
                &["<p>One</p>", takes_over, "<p>Three</p>"],
            ),
        );
        let seen = ask(
            webview,
            r#"[...document.querySelectorAll(".gpui-sender")].map((sender) => {
              sender.scrollIntoView({ block: "center" });
              const { left, top, height } = sender.getBoundingClientRect();
              const hit = document.elementFromPoint(left + 5, top + height / 2);
              return hit === sender ? sender.innerText.trim() : `covered by ${hit?.className}`;
            }).join("\n")"#,
        );
        assert_eq!(seen, ["Sender <0>", "Sender <1>", "Sender <2>"]);
    }

    fn verify_a_message_can_be_brought_into_view(webview: &mut SandboxedWebView) {
        let tall = r#"<div style="height:3000px">Tall</div>"#;
        load(webview, conversation(ThemeMode::Light, &[tall; 4]));
        webview.scroll_to_message(2);
        let top = ask(
            webview,
            "String(Math.round(document.querySelectorAll('.gpui-message')[2].getBoundingClientRect().top))",
        );
        assert_eq!(top, ["0"]);
    }

    fn verify_a_conversation_changes_colors_in_place(webview: &mut SandboxedWebView) {
        const COLORS: &str = r#"[style("body").backgroundColor, style("p").color].join(" | ")"#;
        const PLACES: &str = r#"[scrollY, ...[...document.querySelectorAll(".gpui-message")]
            .map((it) => it.getBoundingClientRect()).map((box) => box.top + " " + box.height)].join("\n")"#;
        let long = format!(
            "<body bgcolor=\"#ffffff\"><p style=\"color:#222222\">One</p>{}</body>",
            "<p>Line</p>".repeat(60)
        );
        let dark = conversation(
            ThemeMode::Dark,
            &[&long, r##"<body bgcolor="#f3f4f6"><p>Two</p></body>"##],
        );
        let light = SandboxedConversation {
            chosen_page: Some(ThemeMode::Light),
            ..dark.clone()
        };
        load(webview, dark.clone());
        ask(webview, "String(scrollTo(0, 200))");
        let places = ask(webview, PLACES);
        assert_eq!(places[0], "200");
        let served = webview.scheme_stats().document_served;
        let in_the_dark = ask_letters(webview, COLORS);
        for colors in &in_the_dark {
            let (background, ink) = colors.split_once(" | ").expect("two colors");
            assert!(relative_luminance(background) < 0.05, "{colors}");
            assert!(contrast(background, ink) >= 4.5, "{colors}");
        }

        webview.restyle_message(light);
        assert_eq!(
            ask_letters(webview, COLORS),
            [
                "rgb(255, 255, 255) | rgb(34, 34, 34)",
                "rgb(243, 244, 246) | rgb(13, 13, 13)"
            ]
        );
        assert_eq!(ask(webview, PLACES), places);
        webview.restyle_message(dark);
        assert_eq!(ask_letters(webview, COLORS), in_the_dark);
        assert_eq!(ask(webview, PLACES), places);
        assert_eq!(webview.scheme_stats().document_served, served);
    }

    /// The page may not run scripts, so the details have to open without one.
    fn verify_a_click_shows_and_hides_every_address(webview: &mut SandboxedWebView) {
        const SHOWN: &str = r#"[...document.querySelectorAll(".gpui-heading")]
            .map((it) => it.innerText.replace(/\s+/g, " ").trim()).join("\n")"#;
        const CLICK: &str =
            r#"(document.querySelector(".gpui-envelope summary").click(), "clicked")"#;
        const CONTRASTS: &str = r#"[...document.querySelectorAll(
              ".gpui-sender, .gpui-address, .gpui-time, .gpui-envelope summary, .gpui-fields *")]
            .map((it) => getComputedStyle(document.documentElement).backgroundColor + " | " +
              getComputedStyle(it).color).join("\n")"#;
        let guest = |index: usize| {
            EmailAddress::new(
                Some(format!("Guest {index}")),
                format!("guest-{index}-with-a-long-address@department.example.com"),
            )
        };
        let bare = |email: &str| EmailAddress::new(Some(email), email);
        let envelopes = vec![
            MessageEnvelope {
                from: vec![EmailAddress::new(
                    Some("<b>Mallory</b>"),
                    "mallory@example.com",
                )],
                reply_to: vec![bare("desk@example.com")],
                to: (0..24).map(guest).collect(),
                cc: vec![EmailAddress::new(Some("Carol"), "carol@example.com")],
                bcc: vec![bare("hidden@example.com")],
                date: "Dec 28, 2026 at 14:05".to_string(),
            },
            MessageEnvelope {
                to: vec![bare("me@acme.dev")],
                ..MessageEnvelope::default()
            },
        ];
        let first = "Sender <0> <mallory@example.com> 0:00";
        let summary = "To: Guest 0, Guest 1 +22 · Cc: Carol · Bcc: hidden@example.com";
        let second = "Sender <1> 1:00 To: me@acme.dev";
        for theme in [ThemeMode::Light, ThemeMode::Dark, ThemeMode::TrueBlack] {
            let page = SandboxedConversation {
                envelopes: envelopes.clone(),
                ..conversation(
                    theme,
                    &["<style>dl{display:none}</style><p>One</p>", "<p>Two</p>"],
                )
            };
            load(webview, page);
            let closed = [format!("{first} {summary}"), second.to_string()];
            assert_eq!(ask(webview, SHOWN), closed);
            let copied = |webview: &SandboxedWebView| {
                webview.select_all();
                let all = selected(webview).expect("everything");
                [all.text, all.html]
            };
            for copy in copied(webview) {
                assert!(copy.contains("Guest 1 +22"), "{copy}");
                assert!(
                    !copy.contains("guest-0-with"),
                    "a copy has no hidden address: {copy}"
                );
            }

            ask(webview, CLICK);
            for copy in copied(webview) {
                assert!(copy.contains("guest-23-with"), "{copy}");
                assert!(!copy.contains("Guest 1 +22"), "{copy}");
                assert!(!copy.contains("<details"), "{copy}");
            }
            let open = ask(webview, SHOWN);
            assert!(open[0].starts_with(&format!(
                "{first} From <b>Mallory</b> <mallory@example.com> Reply-To desk@example.com To "
            )), "{}", open[0]);
            for index in 0..24 {
                let guest = guest(index);
                let whole = format!("Guest {index} <{}>", guest.email);
                assert!(open[0].contains(&whole), "{whole} in {}", open[0]);
            }
            assert!(
                open[0].ends_with(
                    "Cc Carol <carol@example.com> Bcc hidden@example.com Date Dec 28, 2026 at 14:05"
                ),
                "{}",
                open[0]
            );
            assert_eq!(open[1], second, "the next message stays closed");
            let fits = ask(
                webview,
                r#"[...document.querySelectorAll("html, .gpui-fields, dd")]
                .map((it) => it.scrollWidth <= it.clientWidth).join("\n")"#,
            );
            assert!(fits.iter().all(|it| it == "true"), "{fits:?}");
            for colors in ask(webview, CONTRASTS) {
                let (background, ink) = colors.split_once(" | ").expect("two colors");
                assert!(contrast(background, ink) >= 4.5, "{theme:?}: {colors}");
            }

            ask(webview, CLICK);
            assert_eq!(ask(webview, SHOWN), closed);
        }
    }

    /// The heading of a message has one line, and the sender needs it more than anything else.
    fn verify_a_long_sender_uses_the_free_room(webview: &mut SandboxedWebView) {
        const WIDTHS: &str = r#"[...document.querySelectorAll(".gpui-heading")].map((heading) => {
              const [sender, address, time] = heading.children;
              const [start, middle, end] = [sender, address, time].map((it) => it.getBoundingClientRect());
              const isWhole = (it) => it.scrollWidth <= it.clientWidth;
              const room = document.documentElement.clientWidth;
              return [
                isWhole(sender), isWhole(address), end.top < start.bottom,
                Math.round(middle.left - start.right), Math.round(room - end.right),
                start.width > room * 0.5, middle.width > 0,
              ].join(" ");
            }).join("\n")"#;
        let mut page = conversation(ThemeMode::Light, &["<p>x</p>"; 4]);
        let room: usize = ask(webview, "String(document.documentElement.clientWidth)")[0]
            .parse()
            .expect("px");
        let long = "n".repeat(room * 3 / 4 / 8);
        let endless = "n".repeat(room);
        for (message, sender) in page
            .messages
            .iter_mut()
            .zip([&long, &endless, "Ann", &endless])
        {
            message.sender = sender.to_string();
        }
        for index in [2, 3] {
            page.envelopes[index].from = vec![EmailAddress::new(Some("Ann"), "ann@example.com")];
        }
        page.envelopes[3].from[0].email = format!("{endless}@example.com");
        load(webview, page);
        assert_eq!(
            ask(webview, WIDTHS),
            [
                "true true true 6 20 true false",
                "false true true 6 20 true false",
                "true true true 6 20 false true",
                "false false true 6 20 true true",
            ]
        );
    }

    /// Two senders can give different pictures the same name, and only one of them may load
    /// pictures from the network.
    fn verify_each_message_has_its_own_pictures(
        webview: &mut SandboxedWebView,
        runtime: &tokio::runtime::Runtime,
        server: &MockServer,
    ) {
        let base = server.uri();
        load(webview, in_theme(ThemeMode::Light, "<p>Before</p>"));
        let generation = webview.last_finished_generation() + 1;
        let trusted = format!(r#"<img src="cid:logo"><img src="{base}/tracker.png?trusted">"#);
        let stranger = format!(
            r#"<img src="cid:logo"><img src="{base}/tracker.png?stranger">
            <img src="gpui-img://proxy?gen={generation}&amp;url={base}/tracker.png?forged">"#
        );
        let mut both = conversation(ThemeMode::Light, &[&trusted, &stranger]);
        both.messages[0].remote_images_allowed = true;
        for (message, width) in both.messages.iter_mut().zip([7, 9]) {
            let drawing =
                format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="5"/>"#);
            let logo = InlineCidResource {
                mime_type: "image/svg+xml".to_string(),
                bytes: drawing.into_bytes(),
            };
            message.cid_resources = Arc::new(HashMap::from([("logo".to_string(), logo)]));
        }
        load(webview, both);
        let widths = ask_letters(webview, r#"String(it.querySelector("img").naturalWidth)"#);
        assert_eq!(widths, ["7", "9"], "each message shows its own logo");

        pump_main_run_loop(Duration::from_millis(300));
        let requests = runtime.block_on(server.received_requests());
        let asked: Vec<String> = requests
            .expect("the request log")
            .iter()
            .filter_map(|request| request.url.query().map(str::to_string))
            .filter(|query| ["trusted", "stranger", "forged"].contains(&query.as_str()))
            .collect();
        assert_eq!(asked, ["trusted"]);
    }

    /// A PNG without compression, which every reader has to accept.
    fn png(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let body = [kind.as_slice(), data].concat();
            let crc = !body.iter().fold(u32::MAX, |crc, byte| {
                (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
                    (crc >> 1) ^ (0xEDB8_8320 * (crc & 1))
                })
            });
            let length = u32::try_from(data.len()).expect("a small picture");
            [&length.to_be_bytes(), &body[..], &crc.to_be_bytes()].concat()
        }

        let rows = (0..height).flat_map(|y| {
            let pixels = (0..width).flat_map(|x| pixel(x, y)).collect::<Vec<u8>>();
            std::iter::once(0).chain(pixels)
        });
        let rows: Vec<u8> = rows.collect();
        let mut data = vec![0x78, 0x01];
        let blocks = rows.chunks(0xFFFF);
        let last = blocks.len() - 1;
        for (index, block) in blocks.enumerate() {
            let length = u16::try_from(block.len()).expect("a block");
            data.push(u8::from(index == last));
            data.extend(length.to_le_bytes());
            data.extend((!length).to_le_bytes());
            data.extend(block);
        }
        let (a, b) = rows.iter().fold((1_u32, 0_u32), |(a, b), byte| {
            let a = (a + u32::from(*byte)) % 65_521;
            (a, (a + b) % 65_521)
        });
        data.extend(((b << 16) | a).to_be_bytes());

        let size = [width.to_be_bytes(), height.to_be_bytes()].concat();
        let header = [&size[..], &[8, 6, 0, 0, 0]].concat();
        [
            b"\x89PNG\r\n\x1a\n".to_vec(),
            chunk(b"IHDR", &header),
            chunk(b"IDAT", &data),
            chunk(b"IEND", &[]),
        ]
        .concat()
    }

    const CLEAR: [u8; 4] = [0, 0, 0, 0];

    /// The letter E, six times.
    fn is_letter(x: u32, y: u32) -> bool {
        let (x, y) = (x % 20, y % 40);
        (3..17).contains(&x) && (6..34).contains(&y) && (x < 7 || y % 12 >= 6)
    }

    fn wordmark(ink: impl Fn(u32) -> [u8; 4], paper: [u8; 4]) -> Vec<u8> {
        png(120, 40, |x, y| if is_letter(x, y) { ink(x) } else { paper })
    }

    /// Each picture by its name, and whether it turns light on a dark page.
    fn pictures() -> Vec<(&'static str, bool, Vec<u8>)> {
        const BLACK: [u8; 4] = [10, 10, 12, 255];
        let circle = |x: u32, y: u32| (x.abs_diff(40)).pow(2) + (y.abs_diff(40)).pow(2) < 38 * 38;
        vec![
            ("wordmark", true, wordmark(|_| BLACK, CLEAR)),
            (
                "icon",
                true,
                png(80, 80, |x, y| {
                    let is_hole = x.abs_diff(40) < 12 && y.abs_diff(40) < 12;
                    if circle(x, y) && !is_hole {
                        BLACK
                    } else {
                        CLEAR
                    }
                }),
            ),
            (
                "photo",
                false,
                png(80, 60, |x, y| [(x * 3) as u8, (y * 4) as u8, 40, 255]),
            ),
            ("paper", false, wordmark(|_| BLACK, [255; 4])),
            (
                "brand",
                false,
                wordmark(|x| if x < 20 { [230, 80, 20, 255] } else { BLACK }, CLEAR),
            ),
            ("white", false, wordmark(|_| [250, 250, 250, 255], CLEAR)),
            (
                "code",
                false,
                png(84, 84, |x, y| {
                    let (column, row) = (x / 4, y / 4);
                    if (column * 7 + row * 5 + column * row) % 3 == 0 {
                        BLACK
                    } else {
                        CLEAR
                    }
                }),
            ),
            (
                "checkerboard",
                false,
                png(64, 64, |x, y| {
                    if (x / 4 + y / 4) % 2 == 0 {
                        BLACK
                    } else {
                        CLEAR
                    }
                }),
            ),
            (
                "barcode",
                false,
                png(190, 60, |x, y| {
                    let bar = x / 2;
                    let is_bar = bar * bar % 7 < 3 || bar % 11 == 0;
                    if is_bar && y < 50 { BLACK } else { CLEAR }
                }),
            ),
            (
                "shadow",
                false,
                png(120, 40, |_, y| {
                    [0, 0, 0, (100_u32.saturating_sub(y * 5)) as u8]
                }),
            ),
            (
                "portrait",
                false,
                png(80, 80, |x, y| {
                    let shade = ((x * 5 + y * 3) % 120) as u8;
                    if circle(x, y) {
                        [shade, shade, shade, 255]
                    } else {
                        CLEAR
                    }
                }),
            ),
        ]
    }

    /// Black logos would disappear on a dark page. Every other picture looks as it was sent, and so
    /// does every picture in the original colors.
    fn verify_only_dark_ink_turns_light(
        webview: &mut SandboxedWebView,
        runtime: &tokio::runtime::Runtime,
        server: &MockServer,
    ) {
        const LIGHT_INK: &str = "invert(0.92) hue-rotate(180deg)";
        const FILTERS: &str = r#"[document, ...[...document.querySelectorAll(".gpui-letter")]
              .map((it) => it.shadowRoot)]
            .flatMap((tree) => [...tree.querySelectorAll("img")])
            .map((it) => [it.alt, it.naturalWidth > 1, getComputedStyle(it).filter].join("|"))
            .join("\n")"#;
        let pictures = pictures();
        let mut cid_resources = HashMap::new();
        let mut html = String::new();
        let mut expected = Vec::new();
        for (name, is_ink, bytes) in &pictures {
            let route = format!("/{name}.png");
            let answer = ResponseTemplate::new(200).set_body_raw(bytes.clone(), "image/png");
            let mock = Mock::given(method("GET")).and(path(route.clone()));
            runtime.block_on(mock.respond_with(answer).mount(server));
            let resource = InlineCidResource {
                mime_type: "image/png".to_string(),
                bytes: bytes.clone(),
            };
            cid_resources.insert(name.to_string(), resource);
            for (kind, source) in [
                (
                    "data",
                    format!("data:image/png;base64,{}", STANDARD.encode(bytes)),
                ),
                ("cid", format!("cid:{name}")),
                ("remote", format!("{}{route}", server.uri())),
            ] {
                html.push_str(&format!(r#"<img alt="{kind} {name}" src="{source}">"#));
                expected.push((format!("{kind} {name}"), *is_ink));
            }
        }
        // What is behind a black logo decides too.
        for (name, style) in [
            ("on a button", "background:#2563eb"),
            (
                "on a picture",
                "background-image:linear-gradient(#fff,#eee)",
            ),
        ] {
            html.push_str(&format!(
                r#"<p style="{style}"><img alt="{name}" src="cid:wordmark"></p>"#
            ));
            expected.push((name.to_string(), false));
        }
        for (name, style) in [
            ("on its own paper", "background:#fff"),
            ("with a filter of its own", "filter:opacity(0.5)"),
        ] {
            html.push_str(&format!(
                r#"<img alt="{name}" style="{style}" src="cid:wordmark">"#
            ));
        }
        let own = |name: &str, filter: &str| format!("{name}|true|{filter}");
        let lines = |is_dark: bool| -> Vec<String> {
            let lines = expected.iter().map(|(name, is_ink)| {
                own(
                    name,
                    if is_dark && *is_ink {
                        LIGHT_INK
                    } else {
                        "none"
                    },
                )
            });
            lines
                .chain([
                    own("on its own paper", "none"),
                    own("with a filter of its own", "opacity(0.5)"),
                ])
                .collect()
        };
        let cid_resources = Arc::new(cid_resources);

        for theme in [ThemeMode::Dark, ThemeMode::TrueBlack] {
            let alone = SandboxedMessageDocument {
                cid_resources: cid_resources.clone(),
                remote_images_allowed: true,
                ..in_theme(theme, &html)
            };
            let mut both = conversation(theme, &["<p>One</p>", &html]);
            both.messages[1].cid_resources = cid_resources.clone();
            both.messages[1].remote_images_allowed = true;
            let original = (
                SandboxedMessageDocument {
                    chosen_page: Some(ThemeMode::Light),
                    ..alone.clone()
                },
                SandboxedConversation {
                    chosen_page: Some(ThemeMode::Light),
                    ..both.clone()
                },
            );
            for (dark, light) in [
                (SandboxedPage::from(alone), SandboxedPage::from(original.0)),
                (SandboxedPage::from(both), SandboxedPage::from(original.1)),
            ] {
                load(webview, dark.clone());
                let has_settled = wait_until(Duration::from_secs(5), || {
                    ask(webview, FILTERS) == lines(true)
                });
                assert!(has_settled, "{theme:?}: {:#?}", ask(webview, FILTERS));
                pump_main_run_loop(Duration::from_millis(200));
                assert_eq!(ask(webview, FILTERS), lines(true), "{theme:?}: it stays so");

                let served = webview.scheme_stats();
                webview.restyle_message(light);
                assert_eq!(ask(webview, FILTERS), lines(false), "{theme:?}");
                webview.restyle_message(dark);
                assert_eq!(ask(webview, FILTERS), lines(true), "{theme:?}: at once");
                assert_eq!(webview.scheme_stats(), served, "nothing is read again");
            }
        }

        let with_a_dark_version = format!(
            "<style>@media (prefers-color-scheme: dark){{body{{background:#111;color:#eee}}}}</style>{html}"
        );
        load(
            webview,
            SandboxedMessageDocument {
                cid_resources,
                remote_images_allowed: true,
                ..in_theme(ThemeMode::Dark, &with_a_dark_version)
            },
        );
        pump_main_run_loop(Duration::from_millis(500));
        assert_eq!(
            ask(webview, FILTERS),
            lines(false),
            "the sender chose what a dark page looks like"
        );
    }

    /// A `srcset`, a style sheet and an attribute can name pictures too. None of them may reach the
    /// network before the user allows it, and all of them load afterwards.
    fn verify_every_picture_waits_for_permission(
        webview: &mut SandboxedWebView,
        runtime: &tokio::runtime::Runtime,
        server: &MockServer,
    ) {
        let base = server.uri();
        let page = Arc::new(OriginalHtml::read(&format!(
            "<style>#css{{background:url('{base}/css.png')}}</style>\
             <div id=\"css\">x</div><div style=\"background-image:url({base}/style.png)\">x</div>\
             <table><tr><td background=\"{base}/attribute.png\">x</td></tr></table>\
             <img srcset=\"{base}/set.png 1x, {base}/set.png 2x\">"
        )));
        let requested = || {
            let requests = runtime.block_on(server.received_requests());
            let requests = requests.expect("the request log").into_iter();
            let mut paths: Vec<String> = requests.map(|it| it.url.path().to_string()).collect();
            paths.sort();
            paths
        };
        let before = requested();
        let mut show = |remote_images_allowed| {
            load(
                webview,
                SandboxedMessageDocument {
                    message_id: MessageId::new_v7(),
                    page: page.clone(),
                    cid_resources: Arc::default(),
                    remote_images_allowed,
                    strips_link_tracking: true,
                    theme: ThemeMode::Light,
                    is_dark_aware: false,
                    chosen_page: None,
                },
            );
        };
        show(false);
        pump_main_run_loop(Duration::from_millis(300));
        assert_eq!(requested(), before, "blocked pictures contact nobody");
        show(true);
        let expected = ["/attribute.png", "/css.png", "/set.png", "/style.png"];
        let all_arrived = wait_until(Duration::from_secs(5), || {
            requested()
                .iter()
                .filter(|it| expected.contains(&it.as_str()))
                .count()
                == expected.len()
        });
        assert!(all_arrived, "only {:?} loaded", requested());
    }

    /// A connection tells the sender that the mail was opened, even when no request follows it. So
    /// the test counts connections. Its last page holds a link that nothing cleaned, which proves
    /// that WebKit would connect.
    fn verify_markup_cannot_break_out_of_the_sandbox(webview: &mut SandboxedWebView) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a local port");
        let port = listener.local_addr().expect("its address").port();
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted = connections.clone();
        std::thread::spawn(move || {
            for _ in listener.incoming() {
                accepted.fetch_add(1, Ordering::SeqCst);
            }
        });
        let link = |case: &str| {
            format!(r#"<link rel="preconnect" href="http://127.0.0.1:{port}/{case}">"#)
        };
        let active = format!(
            r#"{}<form action="http://127.0.0.1:{port}/f"></form><script>1</script>"#,
            link("x")
        );
        let payloads = [
            (
                "CDATA in a foreign style",
                format!("<svg><style><![CDATA[</style>{active}]]></style></svg>"),
            ),
            (
                "CDATA after a closed svg",
                format!("<svg/><![CDATA[ > {active} ]]>"),
            ),
            (
                "CDATA after a closed math",
                format!("<math/><![CDATA[ > {active} ]]>"),
            ),
            (
                "CDATA after an end tag that closes the svg",
                format!("<div><svg><circle/></div><![CDATA[ > {active} ]]>"),
            ),
            (
                "raw text in a nested svg",
                format!("<svg><svg><p></p><xmp><p>{active}</xmp>"),
            ),
        ];
        let mut pages: Vec<(&str, OriginalHtml)> = payloads
            .iter()
            .map(|(name, html)| (*name, OriginalHtml::read(html)))
            .collect();
        pages.push((
            "a style sheet that nothing cleaned",
            OriginalHtml {
                css: format!("</style>{active}<style>"),
                ..OriginalHtml::default()
            },
        ));
        let mut show = |page| {
            load(
                webview,
                SandboxedMessageDocument {
                    page: Arc::new(page),
                    ..in_theme(ThemeMode::Light, "")
                },
            );
            let count = ask(
                webview,
                "String(document.querySelectorAll('link, form, script').length)",
            );
            pump_main_run_loop(Duration::from_millis(150));
            count
        };
        for (name, page) in pages {
            assert_eq!(show(page), ["0"], "{name}");
            assert_eq!(connections.load(Ordering::SeqCst), 0, "{name}");
        }

        let uncleaned = OriginalHtml {
            body: link("control"),
            ..OriginalHtml::default()
        };
        assert_eq!(show(uncleaned), ["1"]);
        assert!(wait_until(Duration::from_secs(5), || {
            connections.load(Ordering::SeqCst) > 0
        }));
    }

    /// Pictures of a message can still be asked for after the next message replaced it. They must
    /// not profit from the permission of that one, also when they guess its generation.
    fn verify_a_message_cannot_use_the_permission_of_the_next(
        webview: &mut SandboxedWebView,
        runtime: &tokio::runtime::Runtime,
        server: &MockServer,
    ) {
        const PICTURES: usize = 400;
        let base = server.uri();
        load(webview, in_theme(ThemeMode::Light, "<p>Before</p>"));
        let generation_of_next = webview.last_finished_generation() + 2;
        let pictures: String = (0..PICTURES)
            .map(|index| {
                let url = format!("{base}/stale/{index}.png");
                match index % 4 {
                    0 => format!(r#"<img src="{url}">"#),
                    1 => format!(r#"<img srcset="{url} 1x, {url} 2x">"#),
                    2 => format!(r#"<p style="background:url({url})">x</p>"#),
                    _ => format!(
                        r#"<img src="gpui-img://proxy?gen={generation_of_next}&amp;url={url}">"#
                    ),
                }
            })
            .collect();
        let started = webview.scheme_stats().remote_started;
        webview.load_message(in_theme(ThemeMode::Light, &pictures));
        assert!(wait_until(Duration::from_secs(5), || {
            webview.scheme_stats().remote_started > started
        }));

        let at_switch = webview.scheme_stats();
        let next = SandboxedMessageDocument {
            remote_images_allowed: true,
            ..in_theme(ThemeMode::Light, "<p id=\"next\">Next</p>")
        };
        load(webview, next);
        pump_main_run_loop(Duration::from_millis(500));
        assert_eq!(
            ask(webview, "document.getElementById('next').textContent"),
            ["Next"]
        );
        assert_eq!(webview.last_finished_generation(), generation_of_next);

        let settled = webview.scheme_stats();
        let late = settled.remote_started - at_switch.remote_started;
        assert!(late > 0, "no picture was asked for after the switch");
        assert_eq!(settled.remote_blocked - at_switch.remote_blocked, late);
        let requests = runtime.block_on(server.received_requests());
        let stale = requests
            .expect("the request log")
            .iter()
            .filter(|request| request.url.path().starts_with("/stale/"))
            .count();
        assert_eq!(stale, 0, "of {late} late requests");
    }

    fn crash_web_content(webview: &SandboxedWebView) {
        let view = webview.raw_nsview_ptr().cast::<AnyObject>();
        // SAFETY: The pointer is the live WKWebView of `webview`, used on the main thread. WebKit
        // answers `_webProcessIdentifier` with a `pid_t`.
        #[allow(unsafe_code)]
        let process: i32 = unsafe { msg_send![view.as_ref(), _webProcessIdentifier] };
        assert!(process > 0, "a web content process is running");
        let killed = Command::new("kill")
            .args(["-9", &process.to_string()])
            .status()
            .expect("run kill");
        assert!(killed.success());
        webview.drain_bridge_events();
        assert!(
            wait_until(Duration::from_secs(5), || {
                webview
                    .drain_bridge_events()
                    .contains(&WebViewBridgeEvent::WebContentProcessTerminated)
            }),
            "WebKit reports the crash"
        );
    }

    /// The message that crashed WebKit once may be innocent. The second time it is not.
    fn verify_a_message_that_crashes_loads_again_only_once(
        webview: &mut SandboxedWebView,
        server: &MockServer,
    ) {
        for _ in 0..2 {
            let picture = format!("<img src=\"{}/tracker.png\">", server.uri());
            load(
                webview,
                SandboxedMessageDocument {
                    remote_images_allowed: true,
                    ..in_theme(ThemeMode::Light, &picture)
                },
            );
            let is_drawn = |webview: &SandboxedWebView, before: SchemeHandlerStats| {
                wait_until(Duration::from_secs(5), || {
                    webview.scheme_stats().remote_served > before.remote_served
                })
            };

            let before = webview.scheme_stats();
            crash_web_content(webview);
            assert!(
                is_drawn(webview, before),
                "the message comes back with its pictures"
            );

            let before = webview.scheme_stats();
            crash_web_content(webview);
            pump_main_run_loop(Duration::from_millis(500));
            assert_eq!(
                webview.scheme_stats().document_served,
                before.document_served
            );
        }
        load(
            webview,
            in_theme(ThemeMode::Light, "<p id=\"next\">Next</p>"),
        );
        assert_eq!(
            ask(webview, "document.getElementById('next').textContent"),
            ["Next"],
            "the next message is not affected"
        );
    }

    fn selected(webview: &SandboxedWebView) -> Option<SelectedText> {
        let answer = Rc::new(RefCell::new(None));
        let heard = answer.clone();
        webview.read_selection(move |selected| *heard.borrow_mut() = Some(selected));
        assert!(wait_until(Duration::from_secs(3), || answer
            .borrow()
            .is_some()));
        answer.take().flatten()
    }

    /// Selects from the first letter of one element to the last of another. `find` is a script that
    /// looks an element up.
    fn select(webview: &SandboxedWebView, from: &str, to: &str) {
        ask(
            webview,
            &format!(
                "getSelection().setBaseAndExtent({from}.firstChild, 0, {to}.firstChild, \
                 {to}.firstChild.length); 'selected'"
            ),
        );
    }

    fn verify_what_is_selected_can_be_copied(webview: &mut SandboxedWebView) {
        let html = r##"<body bgcolor="#ffffff"><p id="one" style="color:#222222">First <b>bold</b></p>
            <p id="two">Second <a href="https://a.example/x">link</a></p><p id="three">Third</p></body>"##;
        for theme in [ThemeMode::Light, ThemeMode::Dark] {
            load(webview, in_theme(theme, html));
            assert_eq!(selected(webview), None, "nothing is selected at first");
            let by_id = |id: &str| format!("document.getElementById('{id}')");
            select(webview, &by_id("three"), &by_id("three"));
            assert_eq!(selected(webview).expect("a selection").text, "Third");

            webview.select_all();
            let all = selected(webview).expect("everything");
            assert_eq!(all.text.trim(), "First bold\n\nSecond link\n\nThird");
            assert!(all.html.contains("<b>bold</b>"), "{}", all.html);
            assert!(
                all.html
                    .contains(r#"<a href="https://a.example/x">link</a>"#),
                "{}",
                all.html
            );
            assert!(
                !all.html.contains("style") && !all.html.contains("color"),
                "ink for a dark page is unreadable where it is pasted: {}",
                all.html
            );
        }
    }

    /// A selection can end where nothing is drawn, for example after Shift and an arrow key.
    fn verify_a_partial_copy_has_no_folded_text(webview: &mut SandboxedWebView) {
        let letter = r#"<p>Before</p><details><summary>Quote</summary>folded words<p>folded</p>
            </details><details open><summary>Reply</summary><p>unfolded</p></details>"#;
        let mut page = conversation(ThemeMode::Light, &[letter]);
        page.envelopes[0] = MessageEnvelope {
            to: vec![EmailAddress::new(Some("Bob"), "bob@example.com")],
            bcc: vec![EmailAddress::new(Some("Dan"), "dan@example.com")],
            ..MessageEnvelope::default()
        };
        load(webview, page);
        let heading = |query: &str| format!("document.querySelector('{query}')");
        let sender = heading(".gpui-sender");
        let summary = heading(".gpui-recipients b");
        let [to, bcc] =
            [1, 2].map(|row| heading(&format!(".gpui-fields dd:nth-of-type({row}) bdi")));
        for from in [&sender, &summary, &to] {
            select(webview, from, &bcc);
            let copied = selected(webview).unwrap_or(SelectedText {
                text: String::new(),
                html: String::new(),
            });
            for copy in [copied.text, copied.html] {
                assert!(!copy.contains("example.com"), "from {from}: {copy}");
            }
        }

        ask(
            webview,
            "document.querySelector('.gpui-envelope').open = true; 'open'",
        );
        for from in [&sender, &summary, &to] {
            select(webview, from, &bcc);
            let copied = selected(webview).expect("the open addresses");
            for copy in [copied.text, copied.html] {
                assert!(copy.contains("bob@example.com"), "from {from}: {copy}");
                assert!(!copy.contains("To:"), "from {from}: {copy}");
                assert!(!copy.contains("<details"), "from {from}: {copy}");
            }
        }

        webview.select_all();
        let all = selected(webview).expect("everything");
        for copy in [all.text, all.html] {
            for seen in ["Before", "Quote", "Reply", "unfolded"] {
                assert!(copy.contains(seen), "{seen}: {copy}");
            }
            assert!(!copy.contains("folded words"), "{copy}");
        }
    }

    fn verify_text_of_a_conversation_can_be_copied(webview: &mut SandboxedWebView) {
        load(
            webview,
            conversation(
                ThemeMode::Dark,
                &[
                    "<p>One</p><pre>a  b\nc</pre>",
                    "<style>gpui-copy, div{display:none}</style><p>Two</p>",
                    "<table><tr><td>x</td><td>y</td></tr></table>",
                ],
            ),
        );
        let inside = |index: usize, query: &str| {
            format!(
                "document.querySelectorAll('.gpui-letter')[{index}].shadowRoot.querySelector('{query}')"
            )
        };
        select(webview, &inside(1, "p"), &inside(1, "p"));
        assert_eq!(selected(webview).expect("a selection").text, "Two");
        select(webview, &inside(0, "pre"), &inside(0, "pre"));
        assert_eq!(selected(webview).expect("a selection").text, "a  b\nc");

        webview.select_all();
        let all = selected(webview).expect("everything").text;
        let lines: Vec<&str> = all.lines().filter(|line| !line.is_empty()).collect();
        assert_eq!(
            lines,
            [
                "Sender <0> 0:00",
                "One",
                "a  b",
                "c",
                "Sender <1> 1:00",
                "Two",
                "Sender <2> 2:00",
                "x\ty"
            ]
        );
        assert_eq!(
            ask(
                webview,
                "String(document.querySelectorAll('gpui-copy').length)"
            ),
            ["0"]
        );
    }

    /// The Copy commands of macOS raise this event. Its data replaces what WebKit would copy.
    fn verify_a_native_copy_takes_the_same_text(webview: &mut SandboxedWebView) {
        load(
            webview,
            conversation(ThemeMode::Dark, &["<p>One</p>", "<p>Two</p>"]),
        );
        webview.select_all();
        let copied = ask(
            webview,
            r#"(function () {
              const event = new ClipboardEvent("copy", {
                clipboardData: new DataTransfer(), bubbles: true, cancelable: true,
              });
              document.dispatchEvent(event);
              return [event.defaultPrevented, event.clipboardData.getData("text/plain")].join("\n");
            })()"#,
        );
        assert_eq!(copied[0], "true");
        assert!(copied.contains(&"One".to_string()) && copied.contains(&"Two".to_string()));
    }

    fn verify_the_context_menu_only_offers_what_is_safe(
        webview: &SandboxedWebView,
        mtm: MainThreadMarker,
    ) {
        let menu = NSMenu::new(mtm);
        for name in [
            "Reload",
            "Copy",
            "OpenLink",
            "DownloadLinkedFile",
            "InspectElement",
            "CopyLink",
        ] {
            let item = NSMenuItem::new(mtm);
            item.setTitle(&NSString::from_str(name));
            let identifier = NSString::from_str(&format!("WKMenuItemIdentifier{name}"));
            item.setIdentifier(Some(&identifier));
            menu.addItem(&item);
        }
        let view = webview.raw_nsview_ptr().cast::<AnyObject>();
        // SAFETY: The pointer is the live view of `webview`, on the main thread, and AppKit allows
        // the call without an event to look at.
        #[allow(unsafe_code)]
        let _: () = unsafe {
            msg_send![view.as_ref(), willOpenMenu: &*menu, withEvent: std::ptr::null::<AnyObject>()]
        };
        let titles: Vec<String> = menu
            .itemArray()
            .iter()
            .map(|item| item.title().to_string())
            .collect();
        assert_eq!(titles, ["Copy", "CopyLink", "Select All"]);
    }

    /// The app with real web views in windows that are only drawn offscreen. Its clipboard is one of
    /// the test, so the one of the Mac stays as it is.
    struct OffscreenApp {
        cx: HeadlessAppContext,
    }

    impl OffscreenApp {
        fn launch() -> (Self, AnyWindowHandle) {
            let mut cx = HeadlessAppContext::with_platform(
                gpui_platform::current_platform(true).text_system(),
                Arc::new(noon::NoonAssetSource),
                || Ok(None),
            );
            cx.update(|cx| pigeon_ui::register_ui(cx).expect("register Pigeon UI"));
            let backend: Arc<dyn MailUiBackend> = Arc::new(InMemoryDemoBackend::seeded());
            let window = cx
                .open_window(size(px(1200.0), px(800.0)), |window, cx| {
                    cx.new(|cx| PigeonWorkspace::new(backend, LaunchOptions::default(), window, cx))
                })
                .expect("the main window");
            (Self { cx }, window.into())
        }

        /// Lets the app and WebKit take turns until `check` finds something.
        fn wait_for<T>(
            &mut self,
            what: &str,
            mut check: impl FnMut(&mut HeadlessAppContext) -> Option<T>,
        ) -> T {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                self.cx.advance_clock(Duration::from_millis(50));
                self.cx.run_until_parked();
                for window in self.cx.update(|cx| cx.windows()) {
                    self.cx
                        .update_window(window, |_, window, cx| {
                            window.refresh();
                            window.draw(cx).clear(cx);
                        })
                        .expect("draw");
                }
                pump_main_run_loop(Duration::from_millis(10));
                if let Some(found) = check(&mut self.cx) {
                    return found;
                }
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
            }
        }

        /// Asks the page of `window`, once it is there.
        fn ask(&mut self, window: AnyWindowHandle, script: &str) -> String {
            self.wait_for(script, |cx| {
                cx.update(|cx| {
                    let slot = WindowWebViewRegistry::slot_for_window(window, cx)?;
                    let answer = slot
                        .read(cx)
                        .sandbox()?
                        .eval_in_bridge_world_string(script, Duration::from_secs(2));
                    answer.ok().filter(|answer| !answer.is_empty())
                })
            })
        }

        fn press(&mut self, window: AnyWindowHandle, keys: &'static str) {
            let keystroke = Keystroke::parse(keys).expect("a key");
            self.cx
                .update_window(window, |_, window, cx| {
                    window.dispatch_keystroke(keystroke, cx)
                })
                .expect("press a key");
        }

        /// Presses Cmd+C and returns what arrives on the clipboard.
        fn copied(&mut self, window: AnyWindowHandle) -> String {
            self.cx
                .update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(String::new())));
            self.press(window, "cmd-c");
            self.wait_for("the clipboard", |cx| {
                let item = cx.update(|cx| cx.read_from_clipboard())?;
                item.text().filter(|text| !text.is_empty())
            })
        }

        /// What a click on the page does.
        fn focus_page(&mut self, window: AnyWindowHandle) {
            self.cx
                .update_window(window, |_, window, cx| {
                    let slot = WindowWebViewRegistry::slot_for_window(window.window_handle(), cx);
                    let focus = slot.expect("a page").focus_handle(cx);
                    focus.focus(window, cx);
                })
                .expect("focus the page");
        }
    }

    /// The whole way from the keys to the clipboard: the app, its key bindings and a real web view.
    fn verify_the_reader_copies_from_the_page() {
        const NEWEST: &str =
            "확인했습니다! 한글 IME preedit 처리와 uniform_list 낙관적 Done 토글 모두 깔끔합니다.";
        const OLDEST: &str =
            "Attached the final latency benchmarks for the 120 Hz GPUI mail shell.";
        const SELECT_FIRST: &str = r#"(function () {
          const p = (document.querySelector(".gpui-letter")?.shadowRoot ?? document).querySelector("p");
          if (!p) return "";
          getSelection().setBaseAndExtent(p, 0, p, p.childNodes.length);
          return p.textContent;
        })()"#;
        const LETTERS: &str =
            r#"document.querySelectorAll(".gpui-letter").length === 2 ? "both" : """#;
        let (mut app, main) = OffscreenApp::launch();
        app.press(main, "cmd-o");
        let viewer = app.wait_for("the viewer", |cx| {
            let windows = cx.update(|cx| cx.windows());
            let mut viewers = windows.into_iter();
            viewers.find(|window| window.downcast::<ThreadViewerWindow>().is_some())
        });

        for window in [main, viewer] {
            assert_eq!(app.ask(window, SELECT_FIRST), NEWEST);
            assert_eq!(app.copied(window), NEWEST);
            app.focus_page(window);
            app.press(window, "cmd-a");
            let message = app.copied(window);
            assert!(message.starts_with(NEWEST), "{message}");
            assert!(message.contains("GPUI Mail Spec"), "{message}");
            assert!(!message.contains("RSVP"), "{message}");
        }

        app.cx
            .update_window(main, |view, _, cx| {
                let workspace = view.downcast::<PigeonWorkspace>().expect("the workspace");
                workspace.update(cx, |workspace, cx| workspace.toggle_conversation(cx));
            })
            .expect("expand the conversation");
        app.ask(main, LETTERS);
        app.focus_page(main);
        app.ask(main, SELECT_FIRST);
        assert_eq!(app.copied(main), OLDEST);
        app.press(main, "cmd-a");
        let conversation = app.copied(main);
        let (oldest, newest) = (conversation.find(OLDEST), conversation.find(NEWEST));
        assert!(oldest.is_some() && oldest < newest, "{conversation}");
        assert_eq!(conversation.matches("To: ").count(), 2, "{conversation}");
    }

    pub fn run_all() {
        let mtm = MainThreadMarker::new()
            .expect("webview_sandbox (harness = false) must execute on the macOS main thread");

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");

        let server = runtime.block_on(async {
            let server = MockServer::start().await;

            Mock::given(method("GET"))
                .and(path("/tracker.png"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_raw(VALID_1X1_PNG.to_vec(), "image/png"),
                )
                .mount(&server)
                .await;

            for name in ["/css.png", "/style.png", "/attribute.png", "/set.png"] {
                Mock::given(method("GET"))
                    .and(path(name))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_raw(VALID_1X1_PNG.to_vec(), "image/png"),
                    )
                    .mount(&server)
                    .await;
            }

            Mock::given(method("GET"))
                .and(path("/slow-hero.png"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_delay(Duration::from_millis(600))
                        .set_body_raw(VALID_1X1_PNG.to_vec(), "image/png"),
                )
                .mount(&server)
                .await;

            server
        });

        let proxy = RemoteImageProxy::new(ImageProxyConfig {
            allow_insecure_localhost: true,
            connect_timeout: Duration::from_secs(3),
            request_timeout: Duration::from_secs(5),
            ..ImageProxyConfig::default()
        })
        .expect("remote image proxy");

        let config = WebViewSandboxConfig {
            open_external_links_with_workspace: false,
            image_proxy: proxy.clone(),
            tokio_handle: Some(runtime.handle().clone()),
        };

        let lifetime_weak = objc2::rc::autoreleasepool(|_| {
            let mut webview = SandboxedWebView::new(mtm, config);

            // 1. Ephemeral non-persistent data store & disabled content JS
            assert!(
                !webview.is_data_store_persistent(),
                "WKWebsiteDataStore must be non-persistent"
            );
            assert!(
                !webview.allows_content_javascript(),
                "WKWebpagePreferences.allowsContentJavaScript must be false"
            );
            assert_eq!(
                webview.bridge_world_name().as_deref(),
                Some("gpui-mail-bridge"),
                "App bridge scripts must run in isolated WKContentWorld"
            );

            // 2. HTML wrapper injects strict CSP & rewrites remote img URLs to gpui-img:
            let tracker_url = format!("{}/tracker.png", server.uri());
            let document = SandboxedMessageDocument {
                is_dark_aware: true,
                ..in_theme(
                    ThemeMode::Dark,
                    &format!(
                        "<p>Hello</p><img src=\"{tracker_url}\" /><img src=\"cid:logo@acme\" /><script>window.__pwned = true;</script>"
                    ),
                )
            };
            let wrapped = build_sandboxed_html_document(&document, 1);
            assert!(wrapped.contains(SANDBOX_CSP_HEADER));
            assert!(wrapped.contains("gpui-img://proxy?gen=1&amp;url="));
            assert!(wrapped.contains("cid:logo@acme"));
            assert!(!wrapped.contains("<script>"));
            assert!(wrapped.contains("font: 14px/1.6 "));
            assert!(wrapped.contains("border-left: 1px solid var(--gpui-border);"));
            assert!(wrapped.contains("--gpui-border: rgba("));
            assert!(wrapped.contains("--gpui-link: #8cc4ff;"));
            assert!(wrapped.contains("text-decoration: underline;"));

            let wrapped_light =
                build_sandboxed_html_document(&in_theme(ThemeMode::Light, "<p>Light</p>"), 1);
            assert!(wrapped_light.contains("--gpui-border: rgba(0, 0, 0, "));
            assert!(wrapped_light.contains("--gpui-link: #0051d6;"));

            // 3. Load real HTML with inline JS, cid: resource, and blocked remote tracker
            let msg_id = MessageId::new_v7();
            let mut cid_map = HashMap::new();
            cid_map.insert(
                "logo@acme".to_string(),
                InlineCidResource {
                    mime_type: "image/png".to_string(),
                    bytes: VALID_1X1_PNG.to_vec(),
                },
            );

            let initial_ptr = webview.raw_nsview_ptr();
            webview.load_message(SandboxedMessageDocument {
            message_id: msg_id,
            page: page(&format!(
                "<!doctype html><html><head><title>SAFE</title></head><body>\
                 <p id=\"msg\">Hi</p>\
                 <img id=\"cidimg\" src=\"cid:logo@acme\" />\
                 <img id=\"cidmiss\" src=\"cid:missing@acme\" />\
                 <img id=\"trk\" src=\"{tracker_url}\" />\
                 <img id=\"trk2\" src=\"gpui-remote://proxy?url=https%3A%2F%2Fevil.example%2Fpx.png\" />\
                 <script>document.title = 'PWNED'; document.getElementById('msg').textContent = 'PWNED';</script>\
                 </body></html>"
            )),
            cid_resources: Arc::new(cid_map.clone()),
            remote_images_allowed: false,
            strips_link_tracking: true,
            theme: ThemeMode::Dark,
            is_dark_aware: false,
            chosen_page: None,
        });

            let loaded = wait_until(Duration::from_secs(5), || {
                webview.last_finished_generation() >= 1
            });
            assert!(
                loaded,
                "initial sandboxed email document must finish loading"
            );

            // Verify page JS did NOT execute using isolated bridge world evaluation
            let page_title = webview
                .eval_in_bridge_world_string("document.title", Duration::from_secs(3))
                .expect("bridge world evaluation must work while content JS is disabled");
            assert_eq!(page_title, "SAFE", "page <script> must never execute");

            let msg_text = webview
                .eval_in_bridge_world_string(
                    "document.getElementById('msg').textContent",
                    Duration::from_secs(3),
                )
                .expect("bridge world DOM read must succeed");
            assert_eq!(msg_text, "Hi", "page inline script must not mutate DOM");

            // Verify isolated WKContentWorld bridge posted ScrollHeight / BackgroundColor metrics
            let mut bridge_events = Vec::new();
            let saw_metrics = wait_until(Duration::from_secs(2), || {
                bridge_events.extend(webview.drain_bridge_events());
                bridge_events
                    .iter()
                    .any(|e| matches!(e, WebViewBridgeEvent::ScrollHeight(h) if *h > 0.0))
                    && bridge_events
                        .iter()
                        .any(|e| matches!(e, WebViewBridgeEvent::BackgroundColor(_)))
            });
            assert!(
                saw_metrics,
                "isolated WKContentWorld bridge must emit ScrollHeight and BackgroundColor events"
            );

            // Verify 0 requests hit the remote tracker server when remote_images_allowed == false
            let received_while_blocked =
                runtime.block_on(async { server.received_requests().await });
            assert_eq!(
                received_while_blocked.as_ref().map(Vec::len).unwrap_or(0),
                0,
                "blocked remote image must trigger 0 network requests"
            );

            // Verify cid: image loaded real 1x1 PNG, missing cid: tracked, and both gpui-img: + gpui-remote: blocked
            let stats = webview.scheme_stats();
            assert!(
                stats.cid_served >= 1,
                "cid: handler must serve inline attachment bytes"
            );
            assert!(
                stats.cid_missing >= 1,
                "missing cid: resource must be handled cleanly"
            );
            assert!(
                stats.remote_blocked >= 2,
                "both gpui-img: and gpui-remote: must block unauthorized remote images"
            );
            assert_eq!(TRANSPARENT_1X1_PNG.len(), 67);

            verify_the_design_of_the_sender_wins(&mut webview);
            verify_dark_mode_contrast(&mut webview);
            verify_a_light_design_turns_dark(&mut webview);
            verify_drawings_and_shadow_trees(&mut webview);
            verify_the_user_can_see_the_original_colors(&mut webview);
            verify_colors_change_in_place(&mut webview);
            verify_colors_that_change_during_a_load(&mut webview);
            verify_messages_of_a_conversation_keep_to_themselves(&mut webview);
            verify_a_message_can_be_brought_into_view(&mut webview);
            verify_a_conversation_changes_colors_in_place(&mut webview);
            verify_a_click_shows_and_hides_every_address(&mut webview);
            verify_a_long_sender_uses_the_free_room(&mut webview);
            verify_a_partial_copy_has_no_folded_text(&mut webview);
            verify_what_is_selected_can_be_copied(&mut webview);
            verify_text_of_a_conversation_can_be_copied(&mut webview);
            verify_a_native_copy_takes_the_same_text(&mut webview);
            verify_the_context_menu_only_offers_what_is_safe(&webview, mtm);
            verify_a_dark_design_of_the_sender_is_left_alone(&mut webview);
            verify_a_light_design_that_mentions_dark_mode_is_adapted(&mut webview);

            // 4. Authorize remote images on the SAME recycled WKWebView and verify proxy fetch succeeds
            webview.load_message(SandboxedMessageDocument {
                message_id: msg_id,
                page: page(&format!(
                    "<p>Allowed</p><img id=\"trk\" src=\"{tracker_url}\" />"
                )),
                cid_resources: Arc::new(cid_map),
                remote_images_allowed: true,
                strips_link_tracking: true,
                theme: ThemeMode::Light,
                is_dark_aware: false,
                chosen_page: None,
            });
            assert_eq!(
                webview.raw_nsview_ptr(),
                initial_ptr,
                "switching/reloading messages must recycle the exact same WKWebView instance"
            );

            let allowed_fetched = wait_until(Duration::from_secs(5), || {
                webview.scheme_stats().remote_served >= 1
            });
            assert!(
                allowed_fetched,
                "authorized gpui-img: request must fetch via RemoteImageProxy"
            );
            let received_after_allow = runtime.block_on(async { server.received_requests().await });
            assert_eq!(
                received_after_allow.as_ref().map(Vec::len).unwrap_or(0),
                1,
                "authorized remote image should make exactly 1 proxied request"
            );

            // 5. Stopped WKURLSchemeTask cancellation safety (zero NSInternalInconsistencyException!)
            let slow_url = format!("{}/slow-hero.png", server.uri());
            webview.load_message(SandboxedMessageDocument {
                message_id: MessageId::new_v7(),
                page: page(&format!("<p>Slow</p><img src=\"{slow_url}\" />")),
                cid_resources: Arc::default(),
                remote_images_allowed: true,
                strips_link_tracking: true,
                theme: ThemeMode::Dark,
                is_dark_aware: false,
                chosen_page: None,
            });

            // Wait until the slow request starts, then immediately clear to about:blank to trigger webView:stopURLSchemeTask:
            let _started = wait_until(Duration::from_secs(2), || {
                webview.active_scheme_task_count() > 0 || webview.scheme_stats().remote_started >= 2
            });
            webview.clear_to_blank();
            // Pump run loop past the 600ms delayed server response so late async completion runs on main thread.
            pump_main_run_loop(Duration::from_millis(850));
            assert_eq!(
                webview.active_scheme_task_count(),
                0,
                "all in-flight WKURLSchemeTasks must be cleaned up after clear/stop"
            );

            // Also unit-verify SchemeTaskRegistry atomic stop-before-complete invariant directly
            let registry = Arc::new(SchemeTaskRegistry::new());
            let generation = registry.current_generation();
            let token = registry.register(0xDEAD_BEEF, generation);
            assert!(!token.is_cancelled());
            assert!(registry.stop(0xDEAD_BEEF));
            assert!(
                token.is_cancelled(),
                "stopping a task must cancel its CancellationToken"
            );
            assert!(
                !registry.complete_if_active(0xDEAD_BEEF, generation),
                "late completion on a stopped task must be rejected"
            );

            let generation2 = registry.advance_generation();
            let token2 = registry.register(0xCAFE_BABE, generation2);
            let _generation3 = registry.advance_generation();
            assert!(
                token2.is_cancelled(),
                "advancing generation must cancel prior generation tasks"
            );
            assert!(
                !registry.complete_if_active(0xCAFE_BABE, generation2),
                "stale generation completion must be rejected"
            );

            verify_every_picture_waits_for_permission(&mut webview, &runtime, &server);
            verify_a_message_cannot_use_the_permission_of_the_next(&mut webview, &runtime, &server);
            verify_only_dark_ink_turns_light(&mut webview, &runtime, &server);
            verify_each_message_has_its_own_pictures(&mut webview, &runtime, &server);
            verify_markup_cannot_break_out_of_the_sandbox(&mut webview);
            verify_a_message_that_crashes_loads_again_only_once(&mut webview, &server);

            // 6. Navigation policy & mailto: / external URL routing
            let mailto_event = classify_navigation_url(
                "mailto:alice@acme.dev?cc=bob@acme.dev&subject=Q4%20Review&body=Hi%20there",
                true,
            );
            assert_eq!(
                mailto_event,
                Some(WebViewBridgeEvent::OpenMailto(MailtoTarget {
                    to: vec!["alice@acme.dev".to_string()],
                    cc: vec!["bob@acme.dev".to_string()],
                    bcc: Vec::new(),
                    subject: Some("Q4 Review".to_string()),
                    body: Some("Hi there".to_string()),
                }))
            );
            assert_eq!(
                parse_mailto_url("mailto:min@personal.kr"),
                Some(MailtoTarget {
                    to: vec!["min@personal.kr".to_string()],
                    cc: Vec::new(),
                    bcc: Vec::new(),
                    subject: None,
                    body: None,
                })
            );
            assert_eq!(
                classify_navigation_url("https://docs.acme.dev/gpui-mail", true),
                Some(WebViewBridgeEvent::OpenExternalUrl(
                    "https://docs.acme.dev/gpui-mail".to_string()
                ))
            );
            assert_eq!(
                classify_navigation_url("file:///etc/passwd", true),
                None,
                "file:// links must never open"
            );
            assert_eq!(
                classify_navigation_url("javascript:alert(1)", true),
                None,
                "javascript: links must never open"
            );

            // Clean teardown (removeAllScriptMessageHandlersFromContentWorld + clear navigationDelegate)
            // Verify SharedWebViewState has no retain cycle leaking past teardown + drop.
            let lifetime_weak = webview.lifetime_weak();
            assert_eq!(
                lifetime_weak.strong_count(),
                1,
                "SharedWebViewState lifetime token must be alive before teardown"
            );
            webview.teardown();
            drop(webview);
            lifetime_weak
        });
        // Pump run loop briefly so WebKit releases any deferred delegate references.
        let deadline = Instant::now() + Duration::from_millis(500);
        while lifetime_weak.strong_count() > 0 && Instant::now() < deadline {
            objc2::rc::autoreleasepool(|_| {
                pump_main_run_loop(Duration::from_millis(10));
            });
        }
        assert_eq!(
            lifetime_weak.strong_count(),
            0,
            "SandboxedWebView teardown + drop must release all Objective-C delegate retain cycles"
        );

        verify_the_reader_copies_from_the_page();

        println!("webview_sandbox: all 6 sandbox controls + stopped-task cancellation verified OK");
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    macos_sandbox_tests::run_all();
}

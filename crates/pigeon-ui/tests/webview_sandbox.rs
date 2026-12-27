#[cfg(target_os = "macos")]
mod macos_sandbox_tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use objc2::MainThreadMarker;
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSRunLoop};
    use pigeon_connector::image_proxy::{ImageProxyConfig, RemoteImageProxy};
    use pigeon_core::email_ast::OriginalHtml;
    use pigeon_core::model::MessageId;
    use pigeon_ui::theme::ThemeMode;
    use pigeon_ui::webview::{
        InlineCidResource, MailtoTarget, SANDBOX_CSP_HEADER, SandboxedMessageDocument,
        SandboxedWebView, SchemeTaskRegistry, TRANSPARENT_1X1_PNG, WebViewBridgeEvent,
        WebViewSandboxConfig, build_sandboxed_html_document, classify_navigation_url,
        declares_dark_mode, parse_mailto_url,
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

    fn show_in_dark_theme(
        webview: &mut SandboxedWebView,
        raw_html: &str,
        chosen_page: Option<ThemeMode>,
    ) {
        load(
            webview,
            SandboxedMessageDocument {
                chosen_page,
                ..in_theme(ThemeMode::Dark, raw_html)
            },
        );
    }

    fn in_theme(theme: ThemeMode, raw_html: &str) -> SandboxedMessageDocument {
        SandboxedMessageDocument {
            message_id: MessageId::new_v7(),
            page: page(raw_html),
            cid_resources: Arc::default(),
            remote_images_allowed: false,
            strips_link_tracking: true,
            theme,
            is_dark_aware: declares_dark_mode(raw_html),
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

    fn load(webview: &mut SandboxedWebView, document: SandboxedMessageDocument) {
        let finished = webview.last_finished_generation();
        webview.load_message(document);
        assert!(
            wait_until(Duration::from_secs(5), || {
                webview.last_finished_generation() > finished
            }),
            "the message must finish loading"
        );
    }

    fn drawn_colors(webview: &mut SandboxedWebView, raw_html: &str) -> (f64, f64) {
        show_in_dark_theme(webview, raw_html, None);
        let colors = webview
            .eval_in_bridge_world_string(TEXT_AND_BACKGROUND, Duration::from_secs(3))
            .expect("read the colors");
        let (text, background) = colors.split_once('|').expect("two colors");
        (relative_luminance(text), relative_luminance(background))
    }

    /// Mail is written for a white page. In dark mode it must stay as readable as it was meant.
    fn verify_dark_mode_contrast(webview: &mut SandboxedWebView) {
        const WCAG_AA: f64 = 4.5;
        let contrast = |(text, background): (f64, f64)| {
            (text.max(background) + 0.05) / (text.min(background) + 0.05)
        };
        for (name, html, is_dark_page) in [
            (
                "a text color without a background",
                r##"<p id="text" style="color:#222222">Hi</p>"##,
                false,
            ),
            (
                "a background without a text color",
                r##"<table bgcolor="#ffffff"><tr><td id="text">Hi</td></tr></table>"##,
                false,
            ),
            (
                "a style sheet in the head",
                r##"<html><head><style>.copy{color:#333}</style></head>
                    <body><p id="text" class="copy">Hi</p></body></html>"##,
                false,
            ),
            (
                "a dark version of its own",
                r##"<style>.copy{color:#333} @media (prefers-color-scheme: dark){.copy{color:#fff}}</style>
                    <p id="text" class="copy">Hi</p>"##,
                true,
            ),
            (
                "a dark version that only the head announces",
                r##"<html><head><meta name="color-scheme" content="light dark"></head>
                    <body><p id="text" style="color:light-dark(#333, #eee)">Hi</p></body></html>"##,
                true,
            ),
            (
                "a dark design",
                r##"<body bgcolor="#101010" style="color:#eeeeee"><p id="text">Hi</p></body>"##,
                true,
            ),
            ("no colors at all", r#"<p id="text">Hi</p>"#, true),
        ] {
            let drawn = drawn_colors(webview, html);
            assert!(
                contrast(drawn) >= WCAG_AA,
                "{name}: contrast is only {:.1}",
                contrast(drawn)
            );
            assert_eq!(drawn.1 < 0.5, is_dark_page, "{name}: wrong page color");
        }
    }

    /// Google writes invitations in dark gray for a white page. On a dark page that the user asks
    /// for, the whole design turns around, and the page has the color of the reader.
    fn verify_a_light_design_on_a_dark_page(webview: &mut SandboxedWebView) {
        let invitation = r##"<table style="border:1px solid #dadce0"><tr>
            <td id="text" style="color:#3c4043">When</td></tr></table><img id="logo" src="cid:x">"##;
        const DRAWN: &str = r#"(function () {
          const style = (element) => getComputedStyle(element);
          return [
            style(document.documentElement).backgroundColor,
            style(document.body).filter,
            style(document.getElementById("logo")).filter,
          ].join("|");
        })()"#;
        let mut drawn = |chosen_page| {
            show_in_dark_theme(webview, invitation, chosen_page);
            webview
                .eval_in_bridge_world_string(DRAWN, Duration::from_secs(3))
                .expect("read the page")
        };
        assert_eq!(drawn(None), "rgb(255, 255, 255)|none|none");

        let dark = drawn(Some(ThemeMode::Dark));
        let parts: Vec<&str> = dark.split('|').collect();
        assert_eq!(parts[0], "rgb(23, 23, 28)");
        assert!(parts[2].contains("invert(1)"), "pictures turn back: {dark}");
        let amount: f64 = parts[1]
            .strip_prefix("invert(")
            .and_then(|filter| filter.split(')').next())
            .and_then(|amount| amount.parse().ok())
            .expect("the page is inverted");
        let turned = |channel: f64| (channel * (1.0 - 2.0 * amount) + amount) * 255.0;
        let paper = turned(1.0).round();
        assert_eq!(paper, 23.0, "white paper has the color of the reader");
        let ink = turned(f64::from(0x40) / 255.0).round();
        let css = |gray: f64| relative_luminance(&format!("rgb({gray}, {gray}, {gray})"));
        let contrast = (css(ink) + 0.05) / (css(paper) + 0.05);
        assert!(contrast >= 4.5, "contrast is only {contrast:.1}");
    }

    /// A `srcset`, a style sheet and an attribute can name pictures too. None of them may reach the
    /// network before the user allows it, and all of them load afterwards.
    fn verify_every_picture_waits_for_permission(
        webview: &mut SandboxedWebView,
        runtime: &tokio::runtime::Runtime,
        server: &MockServer,
    ) {
        let base = server.uri();
        let mut page = OriginalHtml::read(&format!(
            "<style>#css{{background:url('{base}/css.png')}}</style>\
             <div id=\"css\">x</div><div style=\"background-image:url({base}/style.png)\">x</div>\
             <table><tr><td background=\"{base}/attribute.png\">x</td></tr></table>"
        ));
        page.body.push_str(&format!(
            "<img srcset=\"{base}/set.png 1x, {base}/set.png 2x\">"
        ));
        let page = Arc::new(page);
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
            let wrapped = build_sandboxed_html_document(&in_theme(
                ThemeMode::Dark,
                &format!(
                    "<p>Hello</p><img src=\"{tracker_url}\" /><img src=\"cid:logo@acme\" /><script>window.__pwned = true;</script>"
                ),
            ));
            assert!(wrapped.contains(SANDBOX_CSP_HEADER));
            assert!(wrapped.contains("gpui-img://proxy?url="));
            assert!(wrapped.contains("cid:logo@acme"));
            assert!(!wrapped.contains("<script>"));
            assert!(wrapped.contains("font: 14px/1.6 "));
            assert!(wrapped.contains("border-left: 1px solid var(--gpui-border);"));
            assert!(wrapped.contains("--gpui-border: rgba("));
            assert!(wrapped.contains("--gpui-link: #8cc4ff;"));
            assert!(wrapped.contains("text-decoration: underline;"));

            let wrapped_light =
                build_sandboxed_html_document(&in_theme(ThemeMode::Light, "<p>Light</p>"));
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
            verify_a_light_design_on_a_dark_page(&mut webview);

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

        println!("webview_sandbox: all 6 sandbox controls + stopped-task cancellation verified OK");
    }
}

fn main() {
    #[cfg(target_os = "macos")]
    macos_sandbox_tests::run_all();
}

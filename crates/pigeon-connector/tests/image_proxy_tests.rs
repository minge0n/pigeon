use std::time::Duration;

use pigeon_connector::image_proxy::{ImageProxyConfig, ImageProxyError, RemoteImageProxy};
use tempfile::tempdir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const VALID_1X1_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x60, 0x00, 0x00, 0x00,
    0x02, 0x00, 0x01, 0xE5, 0x27, 0xDE, 0xFC, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

fn loopback_config(cache_dir: Option<std::path::PathBuf>) -> ImageProxyConfig {
    ImageProxyConfig {
        allow_insecure_localhost: true,
        disk_cache_dir: cache_dir,
        connect_timeout: Duration::from_secs(3),
        request_timeout: Duration::from_secs(5),
        ..ImageProxyConfig::default()
    }
}

#[tokio::test]
async fn fetches_png_without_cookies_referer_or_client_fingerprint_and_caches_offline() {
    let server = MockServer::start().await;
    let dir = tempdir().expect("tempdir");

    struct PrivacyCheckResponder;
    impl Respond for PrivacyCheckResponder {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            assert!(
                !request.headers.contains_key("cookie"),
                "image proxy must never send Cookie header"
            );
            assert!(
                !request.headers.contains_key("referer"),
                "image proxy must never send Referer header"
            );
            let ua = request
                .headers
                .get("user-agent")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            assert_eq!(ua, "Mozilla/5.0", "must send generic User-Agent");
            assert!(
                !ua.to_ascii_lowercase().contains("gpui"),
                "User-Agent must not leak client identity"
            );

            ResponseTemplate::new(200)
                .insert_header("content-type", "image/png; charset=binary")
                .insert_header("set-cookie", "tracker=abc123; Path=/; HttpOnly")
                .set_body_bytes(VALID_1X1_PNG.to_vec())
        }
    }

    Mock::given(method("GET"))
        .and(path("/hero.png"))
        .respond_with(PrivacyCheckResponder)
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/second.png"))
        .respond_with(PrivacyCheckResponder)
        .expect(1)
        .mount(&server)
        .await;

    let proxy =
        RemoteImageProxy::new(loopback_config(Some(dir.path().to_path_buf()))).expect("proxy init");

    let hero_url = format!("{}/hero.png", server.uri());
    let first = proxy.fetch(&hero_url).await.expect("first fetch succeeds");
    assert_eq!(first.bytes, VALID_1X1_PNG);
    assert_eq!(first.content_type, "image/png");
    assert!(!first.from_cache);

    // Second fetch to a different endpoint must still carry zero cookies despite Set-Cookie above.
    let second_url = format!("{}/second.png", server.uri());
    let second = proxy
        .fetch(&second_url)
        .await
        .expect("second fetch succeeds");
    assert_eq!(second.bytes, VALID_1X1_PNG);

    // Repeat fetch of hero.png hits memory cache (server Mock expect(1) enforces zero extra requests).
    let mem_hit = proxy.fetch(&hero_url).await.expect("memory cache hit");
    assert!(mem_hit.from_cache);
    assert_eq!(mem_hit.bytes, VALID_1X1_PNG);
    assert_eq!(mem_hit.sha256_hex, first.sha256_hex);

    // Fresh proxy pointed at the same disk cache serves offline with zero network calls.
    let cold_proxy = RemoteImageProxy::new(loopback_config(Some(dir.path().to_path_buf())))
        .expect("cold proxy init");
    let disk_hit = cold_proxy.fetch(&hero_url).await.expect("disk cache hit");
    assert!(disk_hit.from_cache);
    assert_eq!(disk_hit.bytes, VALID_1X1_PNG);
    assert_eq!(disk_hit.content_type, "image/png");
}

#[tokio::test]
async fn rejects_non_image_content_type_and_html_masquerading_as_image() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/page.html"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "<html><body>not an image</body></html>",
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/spoofed.png"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("<!doctype html><script>alert(1)</script>", "image/png"),
        )
        .mount(&server)
        .await;

    let proxy = RemoteImageProxy::new(loopback_config(None)).expect("proxy init");

    let html_err = proxy
        .fetch(&format!("{}/page.html", server.uri()))
        .await
        .expect_err("text/html must be rejected");
    assert!(matches!(
        html_err,
        ImageProxyError::DisallowedContentType(_)
    ));

    let spoof_err = proxy
        .fetch(&format!("{}/spoofed.png", server.uri()))
        .await
        .expect_err("HTML masquerading as image/png must be rejected");
    assert!(matches!(spoof_err, ImageProxyError::InvalidMagicBytes(_)));
}

#[tokio::test]
async fn rejects_svg_with_scripts_or_event_handlers_and_allows_static_svg() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/xss-script.svg"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>",
            "image/svg+xml",
        ))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/xss-onload.svg"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" onload=\"fetch('https://evil.example')\"></svg>",
                "image/svg+xml",
            ),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/static-logo.svg"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"16\" height=\"16\"><circle cx=\"8\" cy=\"8\" r=\"6\" fill=\"#2563eb\"/></svg>",
                "image/svg+xml",
            ),
        )
        .mount(&server)
        .await;

    let proxy = RemoteImageProxy::new(loopback_config(None)).expect("proxy init");

    let script_err = proxy
        .fetch(&format!("{}/xss-script.svg", server.uri()))
        .await
        .expect_err("SVG with <script> must be rejected");
    assert!(matches!(script_err, ImageProxyError::UnsafeSvg(_)));

    let onload_err = proxy
        .fetch(&format!("{}/xss-onload.svg", server.uri()))
        .await
        .expect_err("SVG with onload= must be rejected");
    assert!(matches!(onload_err, ImageProxyError::UnsafeSvg(_)));

    let ok_svg = proxy
        .fetch(&format!("{}/static-logo.svg", server.uri()))
        .await
        .expect("clean static SVG should be allowed");
    assert_eq!(ok_svg.content_type, "image/svg+xml");
}

#[tokio::test]
async fn enforces_max_byte_size_cap_and_scheme_and_redirect_limits() {
    let server = MockServer::start().await;

    let mut oversized = VALID_1X1_PNG.to_vec();
    oversized.resize(2048, 0);

    Mock::given(method("GET"))
        .and(path("/huge.png"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(oversized),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/hop1"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/hop2", server.uri())),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/hop2"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/hop3", server.uri())),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/hop3"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(VALID_1X1_PNG.to_vec()),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/bad-redirect"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", "http://example.com/tracker.png"),
        )
        .mount(&server)
        .await;

    let mut cfg = loopback_config(None);
    cfg.max_bytes = 512;
    cfg.max_redirects = 1;
    let proxy = RemoteImageProxy::new(cfg).expect("proxy init");

    let size_err = proxy
        .fetch(&format!("{}/huge.png", server.uri()))
        .await
        .expect_err("oversized image must be rejected");
    assert!(matches!(size_err, ImageProxyError::TooLarge { .. }));

    let http_err = proxy
        .fetch("http://example.com/pixel.png")
        .await
        .expect_err("non-localhost http:// must be rejected");
    assert!(matches!(http_err, ImageProxyError::InsecureScheme(_)));

    let file_err = proxy
        .fetch("file:///etc/passwd")
        .await
        .expect_err("file:// must be rejected");
    assert!(matches!(file_err, ImageProxyError::InsecureScheme(_)));

    let single_hop_ok = proxy
        .fetch(&format!("{}/hop2", server.uri()))
        .await
        .expect("redirect within max_redirects should succeed");
    assert_eq!(single_hop_ok.bytes, VALID_1X1_PNG);

    let redirect_limit_err = proxy
        .fetch(&format!("{}/hop1", server.uri()))
        .await
        .expect_err("exceeding max_redirects must fail");
    assert!(matches!(
        redirect_limit_err,
        ImageProxyError::Transport(_) | ImageProxyError::RedirectBlocked(_)
    ));

    let bad_redirect_err = proxy
        .fetch(&format!("{}/bad-redirect", server.uri()))
        .await
        .expect_err("redirect to insecure non-localhost http:// must fail");
    assert!(matches!(
        bad_redirect_err,
        ImageProxyError::Transport(_) | ImageProxyError::RedirectBlocked(_)
    ));
}

use async_channel::Receiver;
use gpui::App;
use url::Url;

use crate::composer::ComposeRequest;
use crate::composer_window::open_composer_window;
use crate::webview::{MailtoTarget, parse_mailto_url};
use crate::windows::{activate_app, in_main_window, writing_backend};

/// Handles the URLs that macOS asks Pigeon to open, from launch to quit. Those that arrive before
/// there is a window wait in `urls`.
pub fn receive_external_urls(urls: Receiver<Vec<String>>, cx: &mut App) {
    cx.spawn(async move |cx| {
        while let Ok(urls) = urls.recv().await {
            cx.update(|cx| open_external_urls(&urls, cx));
        }
    })
    .detach();
}

/// Opens a composer for each `mailto:` link, and ignores anything else. Links wait while there is
/// no account to write from.
pub fn open_external_urls(urls: &[String], cx: &mut App) {
    let targets: Vec<MailtoTarget> = urls
        .iter()
        .filter_map(|url| {
            let target = parse_mailto_url(url);
            if target.is_none() {
                tracing::warn!("ignoring a link that Pigeon cannot open");
            }
            target
        })
        .collect();
    if targets.is_empty() {
        return;
    }
    if let Some(backend) = writing_backend(cx) {
        activate_app(cx);
        for target in targets {
            open_composer_window(backend.clone(), ComposeRequest::Mailto(target), cx);
        }
        return;
    }
    in_main_window(
        move |workspace, _, cx| {
            for target in targets {
                workspace.open_composer(ComposeRequest::Mailto(target), cx);
            }
        },
        cx,
    );
}

/// `text` as the address of a web page. `None` for files, network shares, scripts, and whatever
/// else the system would open.
pub(crate) fn web_url(text: &str) -> Option<Url> {
    let text = text.trim();
    let is_written_as_one = ["https://", "http://"].iter().any(|scheme| {
        text.get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    });
    let is_plain = !text.contains(|ch: char| ch.is_control() || ch == '\\');
    let url = Url::parse(text).ok()?;
    (is_written_as_one && is_plain && url.has_host()).then_some(url)
}

/// Opens a web page in the browser. Everything else stays closed, because the system would open
/// files, network shares, and other apps just as well.
#[expect(
    clippy::disallowed_methods,
    reason = "the one place that checks an address first"
)]
pub(crate) fn open_external_web_url(url: &str, cx: &App) {
    if web_url(url).is_some() {
        cx.open_url(url.trim());
    } else {
        tracing::warn!("a link that is not a web page was not opened");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_pages_leave_pigeon() {
        for link in [
            "https://acme.dev/a?b=c#d",
            " HTTP://acme.dev ",
            "https://xn--bcher-kva.example/\u{202E}",
            "http://127.0.0.1:8080/callback",
        ] {
            assert!(web_url(link).is_some(), "{link}");
        }
        for link in [
            "file:///etc/passwd",
            "//attacker/share",
            r"\\attacker\share\x.png",
            r"https:\\attacker\share",
            r"https://acme.dev\@attacker.example",
            "https:attacker.example",
            "java\nscript:alert(1)",
            "ht\ntps://acme.dev",
            "javascript:alert(1)",
            "data:text/html,x",
            "ms-msdt:/id",
            "mailto:ana@acme.dev",
            "acme.dev",
            "https://",
            "",
        ] {
            assert_eq!(web_url(link), None, "{link}");
        }
    }
}

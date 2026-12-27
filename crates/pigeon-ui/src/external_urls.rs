use async_channel::Receiver;
use gpui::App;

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

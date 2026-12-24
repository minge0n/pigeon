use async_channel::Receiver;
use gpui::{App, Context, Window};

use crate::composer::ComposeRequest;
use crate::webview::{MailtoTarget, parse_mailto_url};
use crate::windows::in_main_window;
use crate::workspace::PigeonWorkspace;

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

/// Writes a message for each `mailto:` link, and ignores anything else.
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
    in_main_window(
        move |workspace, window, cx| workspace.compose_external(targets, window, cx),
        cx,
    );
}

impl PigeonWorkspace {
    /// Opens the first message now, and each other one when the composer is free again.
    fn compose_external(
        &mut self,
        targets: Vec<MailtoTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_messages.extend(targets);
        self.compose_next_external(window, cx);
    }

    pub(crate) fn compose_next_external(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = self.pending_messages.pop_front() {
            self.open_composer(ComposeRequest::Mailto(target), window, cx);
        }
    }
}

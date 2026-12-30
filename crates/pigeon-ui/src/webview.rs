use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use gpui::{
    AnyWindowHandle, App, Entity, FocusHandle, Focusable, Global, IntoElement, NativeView,
    RenderOnce, Rgba, Window, div, prelude::*,
};
use pigeon_connector::image_proxy::{ImageProxyConfig, RemoteImageProxy};
use pigeon_core::email_ast::OriginalHtml;
use pigeon_core::model::MessageId;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::actions::{
    ComposeNew, CycleInboxFilter, FocusMailList, FocusSearch, MarkAsSpam, MoveToFolder,
    MoveToTrash, NextThread, PrevThread, QuitApp, ReplyThread, SelectNextThread, SelectPrevThread,
    SnoozeThread, SwitchToCalendar, SwitchToMail, SyncNow, ToggleCommandPalette, ToggleDone,
    ToggleMyDayDrawer, ToggleOriginalHtml, TogglePin, ToggleQuotes, ToggleRead, ToggleSidebar,
    ToggleStar, ToggleThreadListDensity, UndoLastAction,
};
use crate::conversation_page::{ConversationMessage, SandboxedConversation};
pub use crate::dark_rules::declares_dark_mode;
use crate::remote_sources::{PictureOrigin, through_image_proxy};
use crate::theme::ThemeMode;

pub const BRIDGE_CONTENT_WORLD_NAME: &str = "gpui-mail-bridge";
pub const BRIDGE_MESSAGE_HANDLER_NAME: &str = "gpuiMailBridge";

pub const SANDBOX_CSP_HEADER: &str = "default-src 'none'; img-src cid: gpui-img: gpui-remote: data:; style-src 'unsafe-inline'; font-src data:; script-src 'none'; connect-src 'none'; frame-src 'none'; object-src 'none'; media-src 'none'; form-action 'none'; base-uri 'none';";

pub const TRANSPARENT_1X1_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x60, 0x00, 0x00, 0x00,
    0x02, 0x00, 0x01, 0xE5, 0x27, 0xDE, 0xFC, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

/// Whether a window can hold a web view. GPUI only places native views into the windows of macOS, so
/// mail always opens in the reader of Pigeon elsewhere.
pub const fn supports_embedded_webview() -> bool {
    cfg!(target_os = "macos")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineCidResource {
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailtoTarget {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: Option<String>,
    pub body: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WebViewBridgeEvent {
    OpenExternalUrl(String),
    OpenMailto(MailtoTarget),
    Shortcut(String),
    ScrollHeight(f64),
    BackgroundColor(Rgba),
    WebContentProcessTerminated,
}

#[derive(Debug, Clone)]
pub struct SandboxedMessageDocument {
    pub message_id: MessageId,
    pub page: Arc<OriginalHtml>,
    pub cid_resources: Arc<HashMap<String, InlineCidResource>>,
    pub remote_images_allowed: bool,
    pub strips_link_tracking: bool,
    pub theme: ThemeMode,
    /// Whether the sender designed a dark version, which [`declares_dark_mode`] finds out.
    pub is_dark_aware: bool,
    /// The page the user picked for this message.
    pub chosen_page: Option<ThemeMode>,
}

/// What is selected on the page. The markup has no colors, which are those of the theme.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct SelectedText {
    pub text: String,
    pub html: String,
}

/// The page a message is drawn on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageCanvas {
    pub page: ThemeMode,
    /// Whether the message has only a light design, and gets dark colors from Pigeon.
    pub is_adapted: bool,
}

impl MessageCanvas {
    pub(crate) fn new(page: ThemeMode, is_dark_aware: bool) -> Self {
        Self {
            page,
            is_adapted: page.is_dark() && !is_dark_aware,
        }
    }

    /// The colors that the message is written for. The script that adapts a light design has to
    /// see it the way its sender did.
    fn design(self) -> ThemeMode {
        if self.is_adapted {
            ThemeMode::Light
        } else {
            self.page
        }
    }
}

impl SandboxedMessageDocument {
    /// Every message follows the theme, unless the user asked for another page. The colors of a
    /// sender who designed a dark version are never touched.
    pub fn canvas(&self) -> MessageCanvas {
        MessageCanvas::new(self.chosen_page.unwrap_or(self.theme), self.is_dark_aware)
    }
}

/// What the web view draws: one message that fills the page, or a conversation.
#[derive(Debug, Clone)]
pub enum SandboxedPage {
    Message(SandboxedMessageDocument),
    Conversation(SandboxedConversation),
}

impl From<SandboxedMessageDocument> for SandboxedPage {
    fn from(document: SandboxedMessageDocument) -> Self {
        Self::Message(document)
    }
}

impl From<SandboxedConversation> for SandboxedPage {
    fn from(conversation: SandboxedConversation) -> Self {
        Self::Conversation(conversation)
    }
}

impl SandboxedPage {
    fn canvas(&self) -> MessageCanvas {
        match self {
            Self::Message(document) => document.canvas(),
            Self::Conversation(conversation) => conversation.canvas(),
        }
    }

    fn messages(&self) -> Vec<ConversationMessage> {
        match self {
            Self::Message(document) => vec![ConversationMessage {
                message_id: document.message_id,
                sender: String::new(),
                sent_at: String::new(),
                page: document.page.clone(),
                cid_resources: document.cid_resources.clone(),
                remote_images_allowed: document.remote_images_allowed,
                is_dark_aware: document.is_dark_aware,
            }],
            Self::Conversation(conversation) => conversation.messages.clone(),
        }
    }

    fn strips_link_tracking(&self) -> bool {
        match self {
            Self::Message(document) => document.strips_link_tracking,
            Self::Conversation(conversation) => conversation.strips_link_tracking,
        }
    }
}

#[derive(Clone)]
pub struct WebViewSandboxConfig {
    pub open_external_links_with_workspace: bool,
    pub image_proxy: RemoteImageProxy,
    pub tokio_handle: Option<tokio::runtime::Handle>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SchemeHandlerStats {
    pub document_served: usize,
    pub cid_served: usize,
    pub cid_missing: usize,
    pub remote_started: usize,
    pub remote_blocked: usize,
    pub remote_served: usize,
    pub remote_failed: usize,
    pub tasks_stopped: usize,
}

#[derive(Debug)]
struct ActiveTaskEntry {
    generation: u64,
    cancel_token: CancellationToken,
}

#[derive(Debug, Default)]
struct SchemeTaskRegistryState {
    generation: u64,
    active: HashMap<usize, ActiveTaskEntry>,
}

#[derive(Debug, Default)]
pub struct SchemeTaskRegistry {
    state: Mutex<SchemeTaskRegistryState>,
}

impl SchemeTaskRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current_generation(&self) -> u64 {
        self.state.lock().map(|g| g.generation).unwrap_or(0)
    }

    pub fn advance_generation(&self) -> u64 {
        let Ok(mut guard) = self.state.lock() else {
            return 0;
        };
        guard.generation = guard.generation.saturating_add(1);
        for (_, entry) in guard.active.drain() {
            entry.cancel_token.cancel();
        }
        guard.generation
    }

    pub fn register(&self, task_id: usize, generation: u64) -> CancellationToken {
        let token = CancellationToken::new();
        if let Ok(mut guard) = self.state.lock()
            && let Some(prev) = guard.active.insert(
                task_id,
                ActiveTaskEntry {
                    generation,
                    cancel_token: token.clone(),
                },
            )
        {
            prev.cancel_token.cancel();
        }
        token
    }

    pub fn stop(&self, task_id: usize) -> bool {
        let Ok(mut guard) = self.state.lock() else {
            return false;
        };
        if let Some(entry) = guard.active.remove(&task_id) {
            entry.cancel_token.cancel();
            true
        } else {
            false
        }
    }

    pub fn complete_if_active(&self, task_id: usize, expected_generation: u64) -> bool {
        let Ok(mut guard) = self.state.lock() else {
            return false;
        };
        let matches = guard.active.get(&task_id).is_some_and(|entry| {
            entry.generation == expected_generation && !entry.cancel_token.is_cancelled()
        });
        if matches {
            guard.active.remove(&task_id);
            true
        } else {
            false
        }
    }

    pub fn active_count(&self) -> usize {
        self.state.lock().map(|g| g.active.len()).unwrap_or(0)
    }
}

/// What a message looks like where its sender chose nothing. `:where` has no specificity, so every
/// rule of the message wins. The attributes of old HTML lose even to that. A rule that would set
/// the same thing as one of them therefore leaves out the elements that have it.
const DEFAULT_STYLES: &str = r#"
::view-transition-old(root), ::view-transition-new(root) { animation-duration: 140ms; }
html[data-gpui-adapt] *, html[data-gpui-restyling] * { transition: none !important; }
html[data-gpui-adapt]:not([data-gpui-adapted]) body { visibility: hidden; }
:where(html) { color: var(--gpui-fg); font: 14px/1.6 -apple-system, BlinkMacSystemFont, "SF Pro Text", "Apple SD Gothic Neo", sans-serif; overflow-wrap: break-word; }
:where(body) { margin: 0; padding: 20px; min-height: 100vh; box-sizing: border-box; }
:where(a:any-link) { text-decoration: underline; text-underline-offset: 2px; }
:where(body:not([link]) a:any-link) { color: var(--gpui-link); }
:where(img) { max-width: 100%; }
:where(img[data-gpui-sized]) { height: auto; }
:where(html[data-gpui-images="blocked"] img:not([data-gpui-sized])) { max-height: 120px; }
:where(blockquote) { margin-left: 0; padding-left: 12px; border-left: 1px solid var(--gpui-border); }
"#;

/// Everything in a page that depends on the theme, apart from what `webview_dark.js` paints. It never
/// sets a size, so a page keeps its layout when the theme changes. The message is hidden until the
/// script is done with it, so it never flashes in light colors.
fn theme_styles(canvas: MessageCanvas) -> String {
    let design = canvas.design();
    let color_scheme = if design.is_dark() { "dark" } else { "light" };
    let colors = design.colors();
    let mut variables = vec![
        ("bg", canvas.page.colors().card_bg),
        ("fg", colors.text_primary),
        ("note", colors.text_note),
        ("link", colors.link),
        ("border", colors.border),
    ];
    let palette = canvas.page.dark_palette().filter(|_| canvas.is_adapted);
    if let Some(palette) = palette {
        variables.extend([
            ("container", palette.container),
            ("card", palette.card),
            ("text", palette.text),
            ("muted", palette.muted),
            ("dark-link", palette.link),
            ("hairline", palette.hairline),
        ]);
    }
    let variables: String = variables
        .into_iter()
        .map(|(name, color)| format!("--gpui-{name}: {}; ", rgba_to_css(color)))
        .collect();
    format!(":root {{ {variables}}} :where(:root) {{ color-scheme: {color_scheme}; }}")
}

/// `generation` tells one load of a message from the next. Its pictures ask for permission with it.
pub fn build_sandboxed_html_document(
    document: &SandboxedMessageDocument,
    generation: u64,
) -> String {
    let origin = PictureOrigin {
        generation,
        message_key: None,
    };
    page_html(
        document.canvas(),
        document.remote_images_allowed,
        &through_image_proxy(&document.page, origin),
    )
}

pub(crate) fn page_html(
    canvas: MessageCanvas,
    remote_images_allowed: bool,
    page: &OriginalHtml,
) -> String {
    let title = page
        .title
        .as_deref()
        .map_or_else(|| "Message".to_string(), escape_html_text);
    let theme = theme_styles(canvas);
    let adapt = if canvas.is_adapted {
        " data-gpui-adapt"
    } else {
        ""
    };
    let images = if remote_images_allowed {
        "allowed"
    } else {
        "blocked"
    };
    let OriginalHtml {
        css,
        html_attributes,
        body_attributes,
        body,
        ..
    } = page;
    let css = css.replace("</", "<\\/");

    format!(
        "<!doctype html>\
<html data-gpui-images=\"{images}\"{adapt}{html_attributes}>\
<head>\
<meta charset=\"utf-8\">\
<meta http-equiv=\"Content-Security-Policy\" content=\"{SANDBOX_CSP_HEADER}\">\
<title>{title}</title>\
<style id=\"gpui-theme\">{theme}</style>\
<style id=\"gpui-defaults\">{DEFAULT_STYLES}</style>\
<style id=\"gpui-canvas\">:where(html) {{ background: var(--gpui-bg); }}</style>\
<style>{css}</style>\
</head>\
<body{body_attributes}>{body}</body>\
</html>"
    )
}

/// Reads a `mailto:` link as RFC 6068 defines it, so a `+` is a plus sign. Fields that Pigeon does
/// not fill in, such as attachments, are ignored.
pub fn parse_mailto_url(raw: &str) -> Option<MailtoTarget> {
    const SCHEME: &str = "mailto:";
    let trimmed = raw.trim();
    let scheme = trimmed.get(..SCHEME.len())?;
    if !scheme.eq_ignore_ascii_case(SCHEME) {
        return None;
    }
    let rest = &trimmed[SCHEME.len()..];
    let (path_part, query_part) = rest.split_once('?').unwrap_or((rest, ""));

    let mut target = MailtoTarget {
        to: decoded_addresses(path_part),
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: None,
        body: None,
    };
    for field in query_part.split('&') {
        let (name, value) = field.split_once('=').unwrap_or((field, ""));
        match percent_decode(name).to_ascii_lowercase().as_str() {
            "to" => target.to.extend(decoded_addresses(value)),
            "cc" => target.cc.extend(decoded_addresses(value)),
            "bcc" => target.bcc.extend(decoded_addresses(value)),
            "subject" => {
                target.subject = Some(percent_decode(value).replace(char::is_control, " "));
            }
            "body" => {
                let text = percent_decode(value).replace("\r\n", "\n");
                target.body = Some(text.replace('\r', "\n"));
            }
            _ => {}
        }
    }

    let is_empty = target.to.is_empty()
        && target.cc.is_empty()
        && target.bcc.is_empty()
        && target.subject.is_none()
        && target.body.is_none();
    (!is_empty).then_some(target)
}

pub fn classify_navigation_url(raw: &str, is_link_activated: bool) -> Option<WebViewBridgeEvent> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !is_link_activated {
        return None;
    }
    if let Some(mailto) = parse_mailto_url(trimmed) {
        return Some(WebViewBridgeEvent::OpenMailto(mailto));
    }
    let parsed = Url::parse(trimmed).ok()?;
    match parsed.scheme() {
        "http" | "https" => Some(WebViewBridgeEvent::OpenExternalUrl(parsed.to_string())),
        _ => None,
    }
}

pub fn parse_css_rgb_color(text: &str) -> Option<Rgba> {
    let inner = text.split_once('(')?.1.strip_suffix(')')?;
    let mut parts = inner.split(',').map(|part| part.trim().parse::<f32>().ok());
    let r = parts.next()??.clamp(0.0, 255.0) / 255.0;
    let g = parts.next()??.clamp(0.0, 255.0) / 255.0;
    let b = parts.next()??.clamp(0.0, 255.0) / 255.0;
    Some(Rgba { r, g, b, a: 1.0 })
}

/// An encoded comma belongs to one address, unless what it separates is an address too. Some sites
/// encode the commas of a list as well.
fn decoded_addresses(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|entry| percent_decode(entry).replace(char::is_control, " "))
        .flat_map(|entry| {
            let is_list = entry.split(',').all(|part| part.contains('@'));
            let parts: Vec<String> = if is_list {
                entry.split(',').map(str::to_string).collect()
            } else {
                vec![entry]
            };
            parts
        })
        .map(|address| address.trim().to_string())
        .filter(|address| !address.is_empty())
        .collect()
}

pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn rgba_to_css(color: Rgba) -> String {
    let r = (color.r.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (color.g.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (color.b.clamp(0.0, 1.0) * 255.0).round() as u8;
    let a = color.a.clamp(0.0, 1.0);
    if a >= 0.999 {
        format!("#{r:02x}{g:02x}{b:02x}")
    } else {
        format!("rgba({r}, {g}, {b}, {a:.3})")
    }
}

pub(crate) fn escape_html_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos_webkit {
    use std::cell::RefCell;
    use std::collections::{HashMap, VecDeque};
    use std::ffi::c_void;
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, Weak};
    use std::time::{Duration, Instant};

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, ProtocolObject};
    use objc2::sel;
    use objc2::{
        AnyThread, DeclaredClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    };
    use objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
        NSEvent, NSMenu, NSMenuItem, NSPasteboard, NSPasteboardTypeHTML,
        NSUserInterfaceItemIdentification, NSWorkspace,
    };
    use objc2_foundation::{
        NSArray, NSData, NSDate, NSDefaultRunLoopMode, NSDictionary, NSError, NSHTTPURLResponse,
        NSNumber, NSObject, NSObjectProtocol, NSOperationQueue, NSPoint, NSRect, NSRunLoop, NSSize,
        NSString, NSURL, NSURLRequest, NSURLResponse, ns_string,
    };
    use objc2_web_kit::{
        WKContentWorld, WKNavigation, WKNavigationAction, WKNavigationActionPolicy,
        WKNavigationDelegate, WKNavigationType, WKScriptMessage, WKScriptMessageHandler,
        WKURLSchemeHandler, WKURLSchemeTask, WKUserContentController, WKUserScript,
        WKUserScriptInjectionTime, WKWebView, WKWebViewConfiguration, WKWebpagePreferences,
        WKWebsiteDataStore,
    };
    use pigeon_connector::image_proxy::{CachedImage, RemoteImageProxy};
    use pigeon_core::model::MessageId;
    use url::Url;
    use uuid::Uuid;

    use crate::link_tracking::without_tracking;

    use super::{
        BRIDGE_CONTENT_WORLD_NAME, BRIDGE_MESSAGE_HANDLER_NAME, InlineCidResource,
        SANDBOX_CSP_HEADER, SandboxedPage, SchemeHandlerStats, SchemeTaskRegistry, SelectedText,
        TRANSPARENT_1X1_PNG, ThemeMode, WebViewBridgeEvent, WebViewSandboxConfig,
        build_sandboxed_html_document, classify_navigation_url, parse_css_rgb_color, theme_styles,
    };

    const CONVERSATION_USER_SCRIPT: &str = include_str!("webview_conversation.js");
    const PICTURES_USER_SCRIPT: &str = include_str!("webview_pictures.js");
    const DARK_MODE_USER_SCRIPT: &str = include_str!("webview_dark.js");
    const SELECTION_USER_SCRIPT: &str = include_str!("webview_selection.js");

    const BRIDGE_USER_SCRIPT: &str = r#"(function () {
  const handler = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.gpuiMailBridge;
  if (!handler) return;

  // Proportions of its own, or none while it is blocked, must not change the room an image gets.
  const letters = [...document.querySelectorAll(".gpui-letter")].map((it) => it.shadowRoot);
  const trees = [document, ...letters.filter(Boolean)];
  for (const image of trees.flatMap((tree) => [...tree.querySelectorAll("img")])) {
    const width = Number(image.getAttribute("width"));
    const height = Number(image.getAttribute("height"));
    if (width > 0 && height > 0) {
      image.style.aspectRatio = width + " / " + height;
      image.dataset.gpuiSized = "";
    }
  }

  let lastHeight = 0;
  let lastBg = null;

  function reportMetrics() {
    const height = Math.max(
      document.documentElement ? document.documentElement.scrollHeight : 0,
      document.body ? document.body.scrollHeight : 0
    );
    if (height !== lastHeight) {
      lastHeight = height;
      handler.postMessage(JSON.stringify({ type: "height", value: height }));
    }
    const transparent = "rgba(0, 0, 0, 0)";
    let bg = document.body ? getComputedStyle(document.body).backgroundColor : transparent;
    if (bg === transparent && document.documentElement) {
      bg = getComputedStyle(document.documentElement).backgroundColor;
    }
    if (bg && bg !== transparent && bg !== lastBg) {
      lastBg = bg;
      handler.postMessage(JSON.stringify({ type: "bg", value: bg }));
    }
  }

  document.addEventListener("keydown", function (event) {
    if (event.metaKey || event.ctrlKey || event.altKey) return;
    const [target] = event.composedPath();
    if (target && (target.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName))) {
      return;
    }
    const forwarded = ["j", "k", "e", "h", "m", "r", "a", "f", "c", "v", "d", "s", "u", "p", "!", "\u0023", " ", "Escape"];
    if (forwarded.includes(event.key)) {
      event.preventDefault();
      handler.postMessage(JSON.stringify({ type: "key", value: event.key }));
    }
  }, true);

  document.addEventListener("click", function (event) {
    const [target] = event.composedPath();
    const anchor = target && target.closest ? target.closest("a[href]") : null;
    if (!anchor) return;
    const href = anchor.getAttribute("href");
    if (!href) return;
    if (/^(mailto:|https?:)/i.test(href)) {
      event.preventDefault();
      handler.postMessage(JSON.stringify({ type: "link", href: href }));
    }
  }, true);

  handler.postMessage(JSON.stringify({ type: "ready", url: location.href }));
  reportMetrics();
  window.addEventListener("load", reportMetrics);
  if (typeof ResizeObserver !== "undefined" && document.documentElement) {
    new ResizeObserver(reportMetrics).observe(document.documentElement);
  }
})();"#;

    const MAX_QUEUED_BRIDGE_EVENTS: usize = 256;
    static NEXT_WEBVIEW_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

    type SchemeTaskKey = (u64, u64, usize);
    type SchemeTaskMap = HashMap<SchemeTaskKey, Retained<ProtocolObject<dyn WKURLSchemeTask>>>;

    thread_local! {
        static MAIN_THREAD_SCHEME_TASKS: RefCell<SchemeTaskMap> = RefCell::new(HashMap::new());
    }

    /// The pictures that one message on the page may show. On a page with several messages each has
    /// a key, which its pictures ask with.
    struct MessagePictures {
        key: Option<String>,
        cid_resources: Arc<HashMap<String, InlineCidResource>>,
        remote_images_allowed: bool,
    }

    impl MessagePictures {
        fn of(page: &SandboxedPage) -> Vec<Self> {
            match page {
                SandboxedPage::Message(document) => vec![Self {
                    key: None,
                    cid_resources: document.cid_resources.clone(),
                    remote_images_allowed: document.remote_images_allowed,
                }],
                SandboxedPage::Conversation(conversation) => conversation
                    .messages
                    .iter()
                    .map(|message| Self {
                        key: Some(Uuid::now_v7().simple().to_string()),
                        cid_resources: message.cid_resources.clone(),
                        remote_images_allowed: message.remote_images_allowed,
                    })
                    .collect(),
            }
        }

        fn inline(&self, content_id: &str) -> Option<&InlineCidResource> {
            let content_id = match &self.key {
                Some(key) => content_id.strip_prefix(key.as_str())?.strip_prefix('.')?,
                None => content_id,
            };
            self.cid_resources.get(content_id)
        }
    }

    fn html_of(page: &SandboxedPage, generation: u64, pictures: &[MessagePictures]) -> String {
        match page {
            SandboxedPage::Message(document) => build_sandboxed_html_document(document, generation),
            SandboxedPage::Conversation(conversation) => {
                let keys: Vec<String> = pictures.iter().filter_map(|it| it.key.clone()).collect();
                conversation.html(generation, &keys)
            }
        }
    }

    struct ActiveDocumentState {
        message_id: Option<MessageId>,
        generation: u64,
        /// Whether the page is parsed and its scripts answer.
        is_ready: bool,
        has_reloaded_after_crash: bool,
        wrapped_html: String,
        pictures: Vec<MessagePictures>,
        strips_link_tracking: bool,
    }

    impl Default for ActiveDocumentState {
        fn default() -> Self {
            Self {
                message_id: None,
                generation: 0,
                is_ready: false,
                has_reloaded_after_crash: false,
                wrapped_html: "<!doctype html><html><body></body></html>".to_string(),
                pictures: Vec::new(),
                strips_link_tracking: true,
            }
        }
    }

    impl ActiveDocumentState {
        fn url(&self) -> Option<String> {
            let message_id = self.message_id?;
            Some(format!(
                "gpui-mail://message/{message_id}?gen={}",
                self.generation
            ))
        }
    }

    struct SharedWebViewState {
        instance_id: u64,
        lifetime_token: Arc<()>,
        registry: SchemeTaskRegistry,
        document: Mutex<ActiveDocumentState>,
        stats: Mutex<SchemeHandlerStats>,
        events: Mutex<VecDeque<WebViewBridgeEvent>>,
        bridge_tx: Mutex<Option<async_channel::Sender<WebViewBridgeEvent>>>,
        last_finished_generation: Mutex<u64>,
        open_external_links_with_workspace: bool,
        image_proxy: RemoteImageProxy,
        tokio_handle: Option<tokio::runtime::Handle>,
    }

    impl SharedWebViewState {
        /// Hands a clicked link to the browser, or to Pigeon when it is an address.
        fn follow_link(&self, href: &str, is_link_activated: bool) {
            let Some(mut event) = classify_navigation_url(href, is_link_activated) else {
                return;
            };
            if let WebViewBridgeEvent::OpenExternalUrl(url) = &mut event {
                let strips_tracking = self
                    .document
                    .lock()
                    .map(|document| document.strips_link_tracking)
                    .unwrap_or(true);
                if strips_tracking {
                    *url = without_tracking(url);
                }
                if self.open_external_links_with_workspace
                    && let Some(ns_url) = NSURL::URLWithString(&NSString::from_str(url))
                {
                    NSWorkspace::sharedWorkspace().openURL(&ns_url);
                }
            }
            self.push_event(event);
        }

        fn push_event(&self, event: WebViewBridgeEvent) {
            if let Ok(mut guard) = self.events.lock() {
                if guard.len() >= MAX_QUEUED_BRIDGE_EVENTS {
                    guard.pop_front();
                }
                guard.push_back(event.clone());
            }
            if let Ok(guard) = self.bridge_tx.lock()
                && let Some(tx) = guard.as_ref()
            {
                let _ = tx.try_send(event);
            }
        }
    }

    /// Lets `webview_pictures.js` look at the pixels of a picture. The scripts of Pigeon are the only
    /// ones that run on the page, so nobody else can.
    const READABLE_BY_THE_BRIDGE: (&str, &str) = ("Access-Control-Allow-Origin", "*");

    struct SchemeHandlerIvars {
        shared: Weak<SharedWebViewState>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing invariants; SchemeHandler does not implement Drop.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = SchemeHandlerIvars]
        struct GpuiMailSchemeHandler;

        unsafe impl NSObjectProtocol for GpuiMailSchemeHandler {}

        unsafe impl WKURLSchemeHandler for GpuiMailSchemeHandler {
            #[unsafe(method(webView:startURLSchemeTask:))]
            fn web_view_start_url_scheme_task(
                &self,
                _web_view: &WKWebView,
                url_scheme_task: &ProtocolObject<dyn WKURLSchemeTask>,
            ) {
                self.handle_start_task(url_scheme_task);
            }

            #[unsafe(method(webView:stopURLSchemeTask:))]
            fn web_view_stop_url_scheme_task(
                &self,
                _web_view: &WKWebView,
                url_scheme_task: &ProtocolObject<dyn WKURLSchemeTask>,
            ) {
                let Some(shared) = self.ivars().shared.upgrade() else {
                    return;
                };
                let task_ptr =
                    url_scheme_task as *const ProtocolObject<dyn WKURLSchemeTask> as usize;
                let instance_id = shared.instance_id;
                let stopped = shared.registry.stop(task_ptr);
                MAIN_THREAD_SCHEME_TASKS.with(|map| {
                    map.borrow_mut()
                        .retain(|&(inst, _, ptr), _| !(inst == instance_id && ptr == task_ptr));
                });
                if stopped && let Ok(mut stats) = shared.stats.lock() {
                    stats.tasks_stopped += 1;
                }
            }
        }
    );

    impl GpuiMailSchemeHandler {
        fn new(mtm: MainThreadMarker, shared: Weak<SharedWebViewState>) -> Retained<Self> {
            let this = mtm.alloc::<Self>().set_ivars(SchemeHandlerIvars { shared });
            // SAFETY: NSObject::init is the designated initializer for superclass NSObject.
            unsafe { msg_send![super(this), init] }
        }

        fn handle_start_task(&self, task: &ProtocolObject<dyn WKURLSchemeTask>) {
            let Some(shared) = self.ivars().shared.upgrade() else {
                deliver_error(task, 410, "webview torn down");
                return;
            };
            let task_ptr = task as *const ProtocolObject<dyn WKURLSchemeTask> as usize;
            let generation = shared.registry.current_generation();
            let cancel_token = shared.registry.register(task_ptr, generation);

            // SAFETY: WKURLSchemeTask::request is valid on the main thread during startURLSchemeTask.
            let request = unsafe { task.request() };
            let Some(ns_url) = request.URL() else {
                if shared.registry.complete_if_active(task_ptr, generation) {
                    deliver_error(task, 400, "missing request URL");
                }
                return;
            };
            let url_string = ns_url
                .absoluteString()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let scheme = ns_url
                .scheme()
                .map(|s| s.to_string().to_ascii_lowercase())
                .unwrap_or_default();
            // A sender can write any generation into the address of a picture, but not into that of
            // the page, so only the page proves which message is asking.
            let page_generation = request
                .mainDocumentURL()
                .and_then(|url| url.absoluteString())
                .and_then(|url| generation_of(&url.to_string()));
            let url_generation = generation_of(&url_string);

            match scheme.as_str() {
                "gpui-mail" => {
                    let html = shared
                        .document
                        .lock()
                        .ok()
                        .filter(|doc| url_generation == Some(doc.generation))
                        .map(|doc| doc.wrapped_html.clone());
                    let Some(html) = html else {
                        if shared.registry.complete_if_active(task_ptr, generation) {
                            deliver_error(task, 410, "another message was loaded");
                        }
                        return;
                    };
                    if let Ok(mut stats) = shared.stats.lock() {
                        stats.document_served += 1;
                    }
                    if shared.registry.complete_if_active(task_ptr, generation) {
                        deliver_http_response(
                            task,
                            &ns_url,
                            200,
                            &[
                                ("Content-Type", "text/html; charset=utf-8"),
                                ("Content-Security-Policy", SANDBOX_CSP_HEADER),
                                ("Cache-Control", "no-store"),
                                ("X-Content-Type-Options", "nosniff"),
                            ],
                            html.as_bytes(),
                        );
                    }
                }
                "cid" => {
                    let raw_cid = url_string
                        .strip_prefix("cid:")
                        .or_else(|| url_string.strip_prefix("CID:"))
                        .unwrap_or_default()
                        .trim()
                        .trim_matches(|c| c == '<' || c == '>')
                        .to_ascii_lowercase();
                    let found = shared
                        .document
                        .lock()
                        .ok()
                        .filter(|doc| page_generation == Some(doc.generation))
                        .and_then(|doc| {
                            let mut pictures = doc.pictures.iter();
                            pictures.find_map(|it| it.inline(&raw_cid).cloned())
                        });

                    if let Some(resource) = found {
                        if let Ok(mut stats) = shared.stats.lock() {
                            stats.cid_served += 1;
                        }
                        if shared.registry.complete_if_active(task_ptr, generation) {
                            deliver_http_response(
                                task,
                                &ns_url,
                                200,
                                &[
                                    ("Content-Type", resource.mime_type.as_str()),
                                    READABLE_BY_THE_BRIDGE,
                                ],
                                &resource.bytes,
                            );
                        }
                    } else {
                        if let Ok(mut stats) = shared.stats.lock() {
                            stats.cid_missing += 1;
                        }
                        if shared.registry.complete_if_active(task_ptr, generation) {
                            deliver_http_response(
                                task,
                                &ns_url,
                                404,
                                &[("Content-Type", "image/png")],
                                TRANSPARENT_1X1_PNG,
                            );
                        }
                    }
                }
                "gpui-img" | "gpui-remote" => {
                    if let Ok(mut stats) = shared.stats.lock() {
                        stats.remote_started += 1;
                    }
                    let key = query_value(&url_string, "key");
                    let allowed = shared
                        .document
                        .lock()
                        .map(|doc| {
                            let mut pictures = doc.pictures.iter();
                            pictures.any(|it| it.remote_images_allowed && it.key == key)
                                && page_generation == Some(doc.generation)
                                && url_generation == Some(doc.generation)
                        })
                        .unwrap_or(false);
                    if !allowed {
                        if let Ok(mut stats) = shared.stats.lock() {
                            stats.remote_blocked += 1;
                        }
                        if shared.registry.complete_if_active(task_ptr, generation) {
                            deliver_http_response(
                                task,
                                &ns_url,
                                200,
                                &[
                                    ("Content-Type", "image/png"),
                                    ("Cache-Control", "no-store"),
                                    ("X-Gpui-Image-Policy", "blocked"),
                                ],
                                TRANSPARENT_1X1_PNG,
                            );
                        }
                        return;
                    }

                    let Some(remote_url) = extract_proxy_target_url(&url_string) else {
                        if let Ok(mut stats) = shared.stats.lock() {
                            stats.remote_failed += 1;
                        }
                        if shared.registry.complete_if_active(task_ptr, generation) {
                            deliver_http_response(
                                task,
                                &ns_url,
                                400,
                                &[("Content-Type", "image/png")],
                                TRANSPARENT_1X1_PNG,
                            );
                        }
                        return;
                    };

                    if let Some(cached) = shared.image_proxy.get_cached(&remote_url) {
                        if let Ok(mut stats) = shared.stats.lock() {
                            stats.remote_served += 1;
                        }
                        if shared.registry.complete_if_active(task_ptr, generation) {
                            deliver_http_response(
                                task,
                                &ns_url,
                                200,
                                &[
                                    ("Content-Type", cached.content_type.as_str()),
                                    ("Cache-Control", "private, max-age=3600"),
                                    ("X-Gpui-Image-Policy", "allowed-cached"),
                                    READABLE_BY_THE_BRIDGE,
                                ],
                                &cached.bytes,
                            );
                        }
                        return;
                    }

                    let Some(tokio_handle) = shared.tokio_handle.clone() else {
                        if let Ok(mut stats) = shared.stats.lock() {
                            stats.remote_failed += 1;
                        }
                        if shared.registry.complete_if_active(task_ptr, generation) {
                            deliver_http_response(
                                task,
                                &ns_url,
                                503,
                                &[("Content-Type", "image/png")],
                                TRANSPARENT_1X1_PNG,
                            );
                        }
                        return;
                    };

                    let task_key = (shared.instance_id, generation, task_ptr);
                    let retained_task = Retained::from(task);
                    MAIN_THREAD_SCHEME_TASKS.with(|map| {
                        map.borrow_mut().insert(task_key, retained_task);
                    });

                    let proxy = shared.image_proxy.clone();
                    let shared_for_task = Arc::downgrade(&shared);
                    let request_url_str = url_string.clone();

                    tokio_handle.spawn(async move {
                        let fetch_result: Option<Result<CachedImage, String>> = tokio::select! {
                            _ = cancel_token.cancelled() => None,
                            res = proxy.fetch(&remote_url) => Some(res.map_err(|e| e.to_string())),
                        };

                        let Some(result) = fetch_result else {
                            let block = RcBlock::new(move || {
                                MAIN_THREAD_SCHEME_TASKS.with(|map| {
                                    map.borrow_mut().remove(&task_key);
                                });
                            });
                            // SAFETY: Block captures only Send values and executes on NSOperationQueue::mainQueue.
                            unsafe {
                                NSOperationQueue::mainQueue().addOperationWithBlock(&block);
                            }
                            return;
                        };

                        let block = RcBlock::new(move || {
                            let retained_task = MAIN_THREAD_SCHEME_TASKS
                                .with(|map| map.borrow_mut().remove(&task_key));
                            let Some(shared_for_task) = shared_for_task.upgrade() else {
                                return;
                            };
                            if !shared_for_task
                                .registry
                                .complete_if_active(task_ptr, generation)
                            {
                                return;
                            }
                            let Some(task_obj) = retained_task else {
                                return;
                            };
                            let ns_req_url =
                                NSURL::URLWithString(&NSString::from_str(&request_url_str))
                                    .or_else(|| {
                                        // SAFETY: task_obj is active and on the main thread.
                                        unsafe { task_obj.request().URL() }
                                    });
                            let Some(ns_req_url) = ns_req_url else {
                                deliver_error(&task_obj, 500, "invalid request URL");
                                return;
                            };

                            match &result {
                                Ok(image) => {
                                    if let Ok(mut stats) = shared_for_task.stats.lock() {
                                        stats.remote_served += 1;
                                    }
                                    deliver_http_response(
                                        &task_obj,
                                        &ns_req_url,
                                        200,
                                        &[
                                            ("Content-Type", image.content_type.as_str()),
                                            ("Cache-Control", "private, max-age=3600"),
                                            ("X-Gpui-Image-Policy", "allowed"),
                                            READABLE_BY_THE_BRIDGE,
                                        ],
                                        &image.bytes,
                                    );
                                }
                                Err(_) => {
                                    if let Ok(mut stats) = shared_for_task.stats.lock() {
                                        stats.remote_failed += 1;
                                    }
                                    deliver_http_response(
                                        &task_obj,
                                        &ns_req_url,
                                        502,
                                        &[("Content-Type", "image/png")],
                                        TRANSPARENT_1X1_PNG,
                                    );
                                }
                            }
                        });
                        // SAFETY: Block captures only Send values and executes on NSOperationQueue::mainQueue.
                        unsafe {
                            NSOperationQueue::mainQueue().addOperationWithBlock(&block);
                        }
                    });
                }
                _ => {
                    if shared.registry.complete_if_active(task_ptr, generation) {
                        deliver_error(task, 403, "unsupported scheme");
                    }
                }
            }
        }
    }

    struct ScriptBridgeIvars {
        shared: Weak<SharedWebViewState>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing invariants; ScriptBridge does not implement Drop.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = ScriptBridgeIvars]
        struct GpuiMailScriptBridge;

        unsafe impl NSObjectProtocol for GpuiMailScriptBridge {}

        unsafe impl WKScriptMessageHandler for GpuiMailScriptBridge {
            #[unsafe(method(userContentController:didReceiveScriptMessage:))]
            fn user_content_controller_did_receive_script_message(
                &self,
                _controller: &WKUserContentController,
                message: &WKScriptMessage,
            ) {
                // SAFETY: WKScriptMessage::body is valid during didReceiveScriptMessage on main thread.
                let body = unsafe { message.body() };
                let Some(ns_str) = body.downcast_ref::<NSString>() else {
                    return;
                };
                let text = ns_str.to_string();
                let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
                    return;
                };
                let kind = val.get("type").and_then(|v| v.as_str()).unwrap_or_default();
                let Some(shared) = self.ivars().shared.upgrade() else {
                    return;
                };
                match kind {
                    "ready" => {
                        let url = val.get("url").and_then(|v| v.as_str());
                        if let Ok(mut document) = shared.document.lock()
                            && url.and_then(generation_of) == Some(document.generation)
                        {
                            document.is_ready = true;
                        }
                    }
                    "height" => {
                        if let Some(h) = val.get("value").and_then(|v| v.as_f64()) {
                            shared.push_event(WebViewBridgeEvent::ScrollHeight(h));
                        }
                    }
                    "bg" => {
                        if let Some(css) = val.get("value").and_then(|v| v.as_str())
                            && let Some(rgba) = parse_css_rgb_color(css)
                        {
                            shared.push_event(WebViewBridgeEvent::BackgroundColor(rgba));
                        }
                    }
                    "key" => {
                        if let Some(key) = val.get("value").and_then(|v| v.as_str()) {
                            shared.push_event(WebViewBridgeEvent::Shortcut(key.to_string()));
                        }
                    }
                    "link" => {
                        if let Some(href) = val.get("href").and_then(|v| v.as_str()) {
                            shared.follow_link(href, true);
                        }
                    }
                    _ => {}
                }
            }
        }
    );

    impl GpuiMailScriptBridge {
        fn new(mtm: MainThreadMarker, shared: Weak<SharedWebViewState>) -> Retained<Self> {
            let this = mtm.alloc::<Self>().set_ivars(ScriptBridgeIvars { shared });
            // SAFETY: NSObject::init is the designated initializer for superclass NSObject.
            unsafe { msg_send![super(this), init] }
        }
    }

    struct NavigationDelegateIvars {
        shared: Weak<SharedWebViewState>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing invariants; NavigationDelegate does not implement Drop.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = NavigationDelegateIvars]
        struct GpuiMailNavigationDelegate;

        unsafe impl NSObjectProtocol for GpuiMailNavigationDelegate {}

        unsafe impl WKNavigationDelegate for GpuiMailNavigationDelegate {
            #[unsafe(method(webView:decidePolicyForNavigationAction:preferences:decisionHandler:))]
            fn decide_policy_for_navigation_action(
                &self,
                _web_view: &WKWebView,
                navigation_action: &WKNavigationAction,
                preferences: &WKWebpagePreferences,
                decision_handler: &block2::DynBlock<
                    dyn Fn(WKNavigationActionPolicy, NonNull<WKWebpagePreferences>),
                >,
            ) {
                // SAFETY: Enforcing allowsContentJavaScript = false on every navigation on main thread.
                unsafe {
                    preferences.setAllowsContentJavaScript(false);
                }

                // SAFETY: WKNavigationAction getters are valid during delegate callback on main thread.
                let (url_str, nav_type) = unsafe {
                    let req = navigation_action.request();
                    let url_str = req
                        .URL()
                        .and_then(|u| u.absoluteString())
                        .map(|s| s.to_string())
                        .unwrap_or_default();
                    (url_str, navigation_action.navigationType())
                };

                let is_allowed_internal =
                    url_str == "about:blank" || url_str.starts_with("gpui-mail://");
                if is_allowed_internal {
                    decision_handler
                        .call((WKNavigationActionPolicy::Allow, NonNull::from(preferences)));
                    return;
                }

                decision_handler
                    .call((WKNavigationActionPolicy::Cancel, NonNull::from(preferences)));

                let is_link_click = nav_type == WKNavigationType::LinkActivated;
                if let Some(shared) = self.ivars().shared.upgrade() {
                    shared.follow_link(&url_str, is_link_click);
                }
            }

            #[unsafe(method(webView:didFinishNavigation:))]
            fn web_view_did_finish_navigation(
                &self,
                _web_view: &WKWebView,
                _navigation: Option<&WKNavigation>,
            ) {
                let Some(shared) = self.ivars().shared.upgrade() else {
                    return;
                };
                let generation = shared.registry.current_generation();
                if let Ok(mut guard) = shared.last_finished_generation.lock() {
                    *guard = generation;
                }
            }

            #[unsafe(method(webViewWebContentProcessDidTerminate:))]
            fn web_view_web_content_process_did_terminate(&self, web_view: &WKWebView) {
                let Some(shared) = self.ivars().shared.upgrade() else {
                    return;
                };
                let next_gen = shared.registry.advance_generation();
                let instance_id = shared.instance_id;
                MAIN_THREAD_SCHEME_TASKS.with(|map| {
                    map.borrow_mut().retain(|&(inst, task_gen, _), _| {
                        !(inst == instance_id && task_gen < next_gen)
                    });
                });
                shared.push_event(WebViewBridgeEvent::WebContentProcessTerminated);
                // A message that crashes WebKit every time would otherwise do so forever.
                let reload_url = shared.document.lock().ok().and_then(|mut document| {
                    document.is_ready = false;
                    let is_first_crash =
                        !std::mem::replace(&mut document.has_reloaded_after_crash, true);
                    document.url().filter(|_| is_first_crash)
                });
                if let Some(url) = reload_url
                    && let Some(ns_url) = NSURL::URLWithString(&NSString::from_str(&url))
                {
                    let req = NSURLRequest::requestWithURL(&ns_url);
                    // SAFETY: Reloading active sandboxed message URL on main thread after XPC termination.
                    unsafe {
                        let _ = web_view.loadRequest(&req);
                    }
                }
            }
        }
    );

    impl GpuiMailNavigationDelegate {
        fn new(mtm: MainThreadMarker, shared: Weak<SharedWebViewState>) -> Retained<Self> {
            let this = mtm
                .alloc::<Self>()
                .set_ivars(NavigationDelegateIvars { shared });
            // SAFETY: NSObject::init is the designated initializer for superclass NSObject.
            unsafe { msg_send![super(this), init] }
        }
    }

    /// What a right-click on the page may offer. Everything else would leave the message, load it
    /// again, or fetch something.
    const KEPT_MENU_ITEMS: [&str; 7] = [
        "WKMenuItemIdentifierCopy",
        "WKMenuItemIdentifierCopyLink",
        "WKMenuItemIdentifierLookUp",
        "WKMenuItemIdentifierTranslate",
        "WKMenuItemIdentifierSearchWeb",
        "WKMenuItemIdentifierShareMenu",
        "WKMenuItemIdentifierSpeechMenu",
    ];

    define_class!(
        // SAFETY: The only override keeps the contract of NSView, and there is no Drop.
        #[unsafe(super(WKWebView))]
        #[thread_kind = MainThreadOnly]
        struct MessageWebView;

        impl MessageWebView {
            #[unsafe(method(willOpenMenu:withEvent:))]
            fn will_open_menu(&self, menu: &NSMenu, event: &NSEvent) {
                // SAFETY: Both arguments are the live ones that AppKit passed in.
                let _: () = unsafe { msg_send![super(self), willOpenMenu: menu, withEvent: event] };
                self.keep_safe_items(menu);
            }
        }
    );

    impl MessageWebView {
        fn new(
            mtm: MainThreadMarker,
            frame: NSRect,
            config: &WKWebViewConfiguration,
        ) -> Retained<Self> {
            let this = mtm.alloc::<Self>().set_ivars(());
            // SAFETY: This is the designated initializer of WKWebView, called on the main thread.
            unsafe { msg_send![super(this), initWithFrame: frame, configuration: config] }
        }

        fn keep_safe_items(&self, menu: &NSMenu) {
            for item in menu.itemArray() {
                let is_kept = item.identifier().is_some_and(|identifier| {
                    KEPT_MENU_ITEMS.contains(&identifier.to_string().as_str())
                });
                if !is_kept {
                    menu.removeItem(&item);
                }
            }
            // SAFETY: `selectAll:` takes the sender alone, and the menu closes before the view goes.
            let select_all = unsafe {
                let item = NSMenuItem::initWithTitle_action_keyEquivalent(
                    self.mtm().alloc(),
                    ns_string!("Select All"),
                    Some(sel!(selectAll:)),
                    ns_string!(""),
                );
                item.setTarget(Some(self));
                item
            };
            menu.addItem(&select_all);
        }
    }

    /// Puts `selected` on the clipboard of the app, and its markup next to it when that is the
    /// clipboard of the Mac.
    pub(super) fn copy_to_clipboard(selected: SelectedText, cx: &mut gpui::App) {
        let pasteboard = NSPasteboard::generalPasteboard();
        let before = pasteboard.changeCount();
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(selected.text));
        if pasteboard.changeCount() == before {
            return;
        }
        // SAFETY: The type name is an AppKit constant, and there is no owner to call back.
        unsafe {
            pasteboard.addTypes_owner(&NSArray::from_slice(&[NSPasteboardTypeHTML]), None);
            pasteboard.setString_forType(&NSString::from_str(&selected.html), NSPasteboardTypeHTML);
        }
    }

    pub struct SandboxedWebView {
        web_view: Retained<MessageWebView>,
        bridge_world: Retained<WKContentWorld>,
        _scheme_handler: Retained<GpuiMailSchemeHandler>,
        _script_bridge: Retained<GpuiMailScriptBridge>,
        _nav_delegate: Retained<GpuiMailNavigationDelegate>,
        shared: Arc<SharedWebViewState>,
        torn_down: bool,
    }

    impl SandboxedWebView {
        pub fn new(mtm: MainThreadMarker, config: WebViewSandboxConfig) -> Self {
            let instance_id = NEXT_WEBVIEW_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
            let shared = Arc::new(SharedWebViewState {
                instance_id,
                lifetime_token: Arc::new(()),
                registry: SchemeTaskRegistry::new(),
                document: Mutex::new(ActiveDocumentState::default()),
                stats: Mutex::new(SchemeHandlerStats::default()),
                events: Mutex::new(VecDeque::new()),
                bridge_tx: Mutex::new(None),
                last_finished_generation: Mutex::new(0),
                open_external_links_with_workspace: config.open_external_links_with_workspace,
                image_proxy: config.image_proxy,
                tokio_handle: config.tokio_handle,
            });

            let scheme_handler = GpuiMailSchemeHandler::new(mtm, Arc::downgrade(&shared));
            let script_bridge = GpuiMailScriptBridge::new(mtm, Arc::downgrade(&shared));
            let nav_delegate = GpuiMailNavigationDelegate::new(mtm, Arc::downgrade(&shared));

            // SAFETY: All WebKit configuration and WKWebView initialization happens on MainThreadMarker.
            let (web_view, bridge_world) = unsafe {
                let wk_config = WKWebViewConfiguration::new(mtm);

                let ephemeral_store = WKWebsiteDataStore::nonPersistentDataStore(mtm);
                wk_config.setWebsiteDataStore(&ephemeral_store);

                let webpage_prefs = WKWebpagePreferences::new(mtm);
                webpage_prefs.setAllowsContentJavaScript(false);
                wk_config.setDefaultWebpagePreferences(Some(&webpage_prefs));

                let bridge_world = WKContentWorld::worldWithName(
                    &NSString::from_str(BRIDGE_CONTENT_WORLD_NAME),
                    mtm,
                );
                let user_content = wk_config.userContentController();
                for source in [
                    CONVERSATION_USER_SCRIPT,
                    PICTURES_USER_SCRIPT,
                    DARK_MODE_USER_SCRIPT,
                    SELECTION_USER_SCRIPT,
                    BRIDGE_USER_SCRIPT,
                ] {
                    let script =
                        WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
                            mtm.alloc::<WKUserScript>(),
                            &NSString::from_str(source),
                            WKUserScriptInjectionTime::AtDocumentEnd,
                            true,
                            &bridge_world,
                        );
                    user_content.addUserScript(&script);
                }

                let bridge_proto: &ProtocolObject<dyn WKScriptMessageHandler> =
                    ProtocolObject::from_ref(&*script_bridge);
                user_content.addScriptMessageHandler_contentWorld_name(
                    bridge_proto,
                    &bridge_world,
                    &NSString::from_str(BRIDGE_MESSAGE_HANDLER_NAME),
                );

                let scheme_proto: &ProtocolObject<dyn WKURLSchemeHandler> =
                    ProtocolObject::from_ref(&*scheme_handler);
                for scheme in ["gpui-mail", "cid", "gpui-img", "gpui-remote"] {
                    wk_config.setURLSchemeHandler_forURLScheme(
                        Some(scheme_proto),
                        &NSString::from_str(scheme),
                    );
                }

                let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(640.0, 480.0));
                let web_view = MessageWebView::new(mtm, frame, &wk_config);

                let nav_proto: &ProtocolObject<dyn WKNavigationDelegate> =
                    ProtocolObject::from_ref(&*nav_delegate);
                web_view.setNavigationDelegate(Some(nav_proto));

                let no = NSNumber::new_bool(false);
                let _: () =
                    msg_send![&*web_view, setValue: &*no, forKey: ns_string!("drawsBackground")];

                (web_view, bridge_world)
            };

            Self {
                web_view,
                bridge_world,
                _scheme_handler: scheme_handler,
                _script_bridge: script_bridge,
                _nav_delegate: nav_delegate,
                shared,
                torn_down: false,
            }
        }

        pub fn set_bridge_sender(&self, tx: async_channel::Sender<WebViewBridgeEvent>) {
            if let Ok(mut guard) = self.shared.bridge_tx.lock() {
                *guard = Some(tx);
            }
        }

        pub fn raw_nsview_ptr(&self) -> NonNull<c_void> {
            NonNull::from(&*self.web_view).cast()
        }

        pub fn is_data_store_persistent(&self) -> bool {
            // SAFETY: WKWebView::configuration and WKWebsiteDataStore::isPersistent are read-only main-thread getters.
            unsafe {
                self.web_view
                    .configuration()
                    .websiteDataStore()
                    .isPersistent()
            }
        }

        pub fn allows_content_javascript(&self) -> bool {
            // SAFETY: defaultWebpagePreferences getter is read-only on main thread.
            unsafe {
                self.web_view
                    .configuration()
                    .defaultWebpagePreferences()
                    .allowsContentJavaScript()
            }
        }

        pub fn bridge_world_name(&self) -> Option<String> {
            // SAFETY: WKContentWorld::name is a read-only main-thread getter.
            unsafe { self.bridge_world.name().map(|n| n.to_string()) }
        }

        /// `prefers-color-scheme` rules of the message follow its own design, not the app.
        fn set_appearance(&self, design: ThemeMode) {
            // SAFETY: Both names are AppKit constants that live as long as the process.
            let name = unsafe {
                match design {
                    ThemeMode::Light => NSAppearanceNameAqua,
                    ThemeMode::Dark | ThemeMode::TrueBlack => NSAppearanceNameDarkAqua,
                }
            };
            self.web_view
                .setAppearance(NSAppearance::appearanceNamed(name).as_deref());
        }

        pub fn load_message(&mut self, page: impl Into<SandboxedPage>) {
            let page = page.into();
            let generation = self.shared.registry.advance_generation();
            self.set_appearance(page.canvas().design());
            let pictures = MessagePictures::of(&page);
            let document = ActiveDocumentState {
                message_id: page.messages().first().map(|message| message.message_id),
                generation,
                is_ready: false,
                has_reloaded_after_crash: false,
                wrapped_html: html_of(&page, generation, &pictures),
                pictures,
                strips_link_tracking: page.strips_link_tracking(),
            };
            let url = document.url();
            if let Ok(mut guard) = self.shared.document.lock() {
                *guard = document;
            }
            if let Some(url) = url
                && let Some(ns_url) = NSURL::URLWithString(&NSString::from_str(&url))
            {
                let req = NSURLRequest::requestWithURL(&ns_url);
                // SAFETY: Loading custom-scheme message URL on the main thread.
                unsafe {
                    let _ = self.web_view.loadRequest(&req);
                }
            }
        }

        /// Changes only the colors of the page, which stays where the reader left it. Returns false
        /// while the page is still loading.
        fn show_theme(&mut self, page: &SandboxedPage) -> bool {
            let Ok(mut active) = self.shared.document.lock() else {
                return false;
            };
            if !active.is_ready {
                return false;
            }
            // A page that WebKit loads again after a crash comes back in the new colors.
            active.wrapped_html = html_of(page, active.generation, &active.pictures);
            drop(active);

            let canvas = page.canvas();
            self.set_appearance(canvas.design());
            let styles = serde_json::Value::from(theme_styles(canvas));
            let script = format!("window.gpuiShowTheme({styles}, {});", canvas.is_adapted);
            self.run_in_bridge_world(&script, |_| {});
            true
        }

        /// Selects everything on the page.
        pub fn select_all(&self) {
            self.run_in_bridge_world("window.gpuiSelectAll?.();", |_| {});
        }

        /// Brings one message of a conversation to the top of the page, counted from the first.
        pub fn scroll_to_message(&self, index: usize) {
            let script =
                format!("document.querySelectorAll('.gpui-message')[{index}]?.scrollIntoView();");
            self.run_in_bridge_world(&script, |_| {});
        }

        /// Calls `then` with what is selected on the page, or `None`.
        pub fn read_selection(&self, then: impl Fn(Option<SelectedText>) + 'static) {
            self.run_in_bridge_world("window.gpuiSelection?.() ?? \"\"", move |answer| {
                then(answer.and_then(|json| serde_json::from_str(&json).ok()))
            });
        }

        fn run_in_bridge_world(&self, script: &str, then: impl Fn(Option<String>) + 'static) {
            let block = RcBlock::new(move |value: *mut AnyObject, _: *mut NSError| {
                // SAFETY: WebKit passes a live object, or null.
                let value = unsafe { value.as_ref() };
                then(
                    value
                        .and_then(|it| it.downcast_ref::<NSString>())
                        .map(ToString::to_string),
                );
            });
            // SAFETY: The script runs in the bridge world on the main thread, and WebKit copies the
            // script and the block.
            unsafe {
                self.web_view
                    .evaluateJavaScript_inFrame_inContentWorld_completionHandler(
                        &NSString::from_str(script),
                        None,
                        &self.bridge_world,
                        Some(&block),
                    );
            }
        }

        /// Shows `page`, which differs from what is drawn at most in its colors.
        pub fn restyle_message(&mut self, page: impl Into<SandboxedPage>) {
            let page = page.into();
            if !self.show_theme(&page) {
                self.load_message(page);
            }
        }

        pub fn clear_to_blank(&mut self) {
            let next_gen = self.shared.registry.advance_generation();
            let instance_id = self.shared.instance_id;
            MAIN_THREAD_SCHEME_TASKS.with(|map| {
                map.borrow_mut().retain(|&(inst, task_gen, _), _| {
                    !(inst == instance_id && task_gen < next_gen)
                });
            });
            if let Ok(mut guard) = self.shared.document.lock() {
                *guard = ActiveDocumentState::default();
            }
            if let Some(ns_url) = NSURL::URLWithString(ns_string!("about:blank")) {
                let req = NSURLRequest::requestWithURL(&ns_url);
                // SAFETY: Stopping loads and resetting recycled WKWebView to about:blank on main thread.
                unsafe {
                    self.web_view.stopLoading();
                    let _ = self.web_view.loadRequest(&req);
                }
            }
        }

        pub fn teardown(&mut self) {
            if self.torn_down {
                return;
            }
            self.torn_down = true;
            let next_gen = self.shared.registry.advance_generation();
            let instance_id = self.shared.instance_id;
            MAIN_THREAD_SCHEME_TASKS.with(|map| {
                map.borrow_mut().retain(|&(inst, task_gen, _), _| {
                    !(inst == instance_id && task_gen < next_gen)
                });
            });
            // SAFETY: Removing delegates, scripts, and script message handlers on main thread breaks retain cycles.
            unsafe {
                self.web_view.stopLoading();
                self.web_view.setNavigationDelegate(None);
                let controller = self.web_view.configuration().userContentController();
                controller.removeAllScriptMessageHandlersFromContentWorld(&self.bridge_world);
                controller.removeAllScriptMessageHandlers();
                controller.removeAllUserScripts();
            }
        }

        pub fn lifetime_weak(&self) -> std::sync::Weak<()> {
            Arc::downgrade(&self.shared.lifetime_token)
        }

        pub fn last_finished_generation(&self) -> u64 {
            self.shared
                .last_finished_generation
                .lock()
                .map(|g| *g)
                .unwrap_or(0)
        }

        pub fn active_scheme_task_count(&self) -> usize {
            self.shared.registry.active_count()
        }

        pub fn scheme_stats(&self) -> SchemeHandlerStats {
            self.shared.stats.lock().map(|s| *s).unwrap_or_default()
        }

        pub fn drain_bridge_events(&self) -> Vec<WebViewBridgeEvent> {
            self.shared
                .events
                .lock()
                .map(|mut events| events.drain(..).collect())
                .unwrap_or_default()
        }

        pub fn eval_in_bridge_world_string(
            &self,
            script: &str,
            timeout: Duration,
        ) -> Result<String, String> {
            let result_slot: Arc<Mutex<Option<Result<String, String>>>> =
                Arc::new(Mutex::new(None));
            let result_clone = Arc::clone(&result_slot);
            let block = RcBlock::new(move |val: *mut AnyObject, err: *mut NSError| {
                let outcome = if !err.is_null() {
                    // SAFETY: WebKit passes a valid NSError pointer when non-null.
                    let err_ref = unsafe { &*err };
                    Err(err_ref.localizedDescription().to_string())
                } else if val.is_null() {
                    Ok(String::new())
                } else {
                    // SAFETY: WebKit passes a valid ObjC object pointer when non-null.
                    let obj = unsafe { &*val };
                    if let Some(ns_str) = obj.downcast_ref::<NSString>() {
                        Ok(ns_str.to_string())
                    } else {
                        Ok(format!("{obj:?}"))
                    }
                };
                if let Ok(mut guard) = result_clone.lock() {
                    *guard = Some(outcome);
                }
            });

            // SAFETY: Evaluating script strictly in isolated WKContentWorld on main thread.
            unsafe {
                self.web_view
                    .evaluateJavaScript_inFrame_inContentWorld_completionHandler(
                        &NSString::from_str(script),
                        None,
                        &self.bridge_world,
                        Some(&block),
                    );
            }

            let deadline = Instant::now() + timeout;
            let run_loop = NSRunLoop::mainRunLoop();
            while Instant::now() < deadline {
                if let Ok(mut guard) = result_slot.lock()
                    && let Some(outcome) = guard.take()
                {
                    return outcome;
                }
                let step = NSDate::dateWithTimeIntervalSinceNow(0.01);
                // SAFETY: NSDefaultRunLoopMode is a valid Foundation global constant.
                let mode = unsafe { NSDefaultRunLoopMode };
                run_loop.runMode_beforeDate(mode, &step);
            }

            Err("timed out waiting for isolated WKContentWorld evaluation".to_string())
        }
    }

    impl Drop for SandboxedWebView {
        fn drop(&mut self) {
            self.teardown();
        }
    }

    fn query_value(scheme_url: &str, name: &str) -> Option<String> {
        let parsed = Url::parse(scheme_url).ok()?;
        let mut pairs = parsed.query_pairs();
        pairs.find_map(|(key, value)| (key == name).then(|| value.into_owned()))
    }

    fn generation_of(scheme_url: &str) -> Option<u64> {
        query_value(scheme_url, "gen")?.parse().ok()
    }

    fn extract_proxy_target_url(scheme_url: &str) -> Option<String> {
        query_value(scheme_url, "url").filter(|url| !url.is_empty())
    }

    fn deliver_http_response(
        task: &ProtocolObject<dyn WKURLSchemeTask>,
        url: &NSURL,
        status_code: isize,
        headers: &[(&str, &str)],
        body: &[u8],
    ) {
        let keys: Vec<Retained<NSString>> =
            headers.iter().map(|(k, _)| NSString::from_str(k)).collect();
        let vals: Vec<Retained<NSString>> =
            headers.iter().map(|(_, v)| NSString::from_str(v)).collect();
        let key_refs: Vec<&NSString> = keys.iter().map(Retained::as_ref).collect();
        let val_refs: Vec<&NSString> = vals.iter().map(Retained::as_ref).collect();
        let header_dict = NSDictionary::from_slices(&key_refs, &val_refs);

        let response = NSHTTPURLResponse::initWithURL_statusCode_HTTPVersion_headerFields(
            NSHTTPURLResponse::alloc(),
            url,
            status_code,
            Some(ns_string!("HTTP/1.1")),
            Some(&header_dict),
        );

        let data = NSData::with_bytes(body);
        // SAFETY: Caller verified task is still active via SchemeTaskRegistry::complete_if_active on main thread.
        unsafe {
            if let Some(http_resp) = response {
                task.didReceiveResponse(&http_resp);
            } else {
                let fallback =
                    NSURLResponse::initWithURL_MIMEType_expectedContentLength_textEncodingName(
                        NSURLResponse::alloc(),
                        url,
                        Some(ns_string!("application/octet-stream")),
                        body.len() as isize,
                        None,
                    );
                task.didReceiveResponse(&fallback);
            }
            task.didReceiveData(&data);
            task.didFinish();
        }
    }

    fn deliver_error(task: &ProtocolObject<dyn WKURLSchemeTask>, code: isize, domain_detail: &str) {
        // SAFETY: Caller verified task is still active via SchemeTaskRegistry::complete_if_active on main thread.
        unsafe {
            let err = NSError::errorWithDomain_code_userInfo(
                &NSString::from_str(domain_detail),
                code,
                None,
            );
            task.didFailWithError(&err);
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos_webkit::SandboxedWebView;

/// What the web view shows. Drawing the window again changes the page only when this changed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LoadedDocumentFingerprint {
    messages: Vec<ConversationMessage>,
    is_conversation: bool,
    strips_link_tracking: bool,
    canvas: MessageCanvas,
}

impl LoadedDocumentFingerprint {
    fn of(page: &SandboxedPage) -> Self {
        Self {
            messages: page.messages(),
            is_conversation: matches!(page, SandboxedPage::Conversation(_)),
            strips_link_tracking: page.strips_link_tracking(),
            canvas: page.canvas(),
        }
    }

    fn differs_only_in_colors(&self, other: &Self) -> bool {
        let recolored = Self {
            canvas: other.canvas,
            ..self.clone()
        };
        recolored == *other
    }
}

pub struct WebViewSlot {
    native_view: NativeView,
    #[cfg(target_os = "macos")]
    sandbox: Option<SandboxedWebView>,
    loaded: Option<LoadedDocumentFingerprint>,
    load_count: usize,
    clear_count: usize,
}

impl WebViewSlot {
    pub fn new(
        image_proxy: RemoteImageProxy,
        window: &mut Window,
        cx: &mut App,
    ) -> gpui::Result<Self> {
        let is_appkit_window = matches!(
            HasWindowHandle::window_handle(window).map(|h| h.as_raw()),
            Ok(RawWindowHandle::AppKit(_))
        );

        #[cfg(target_os = "macos")]
        let (native_view, sandbox) = {
            let tokio_handle = cx
                .try_global::<crate::bridge::TokioRuntime>()
                .map(crate::bridge::TokioRuntime::handle);
            // WebKit only works on the main thread, where every window of the app is.
            let sandbox = objc2::MainThreadMarker::new().map(|mtm| {
                SandboxedWebView::new(
                    mtm,
                    WebViewSandboxConfig {
                        open_external_links_with_workspace: true,
                        image_proxy,
                        tokio_handle,
                    },
                )
            });
            let view = match &sandbox {
                Some(sandbox) => sandbox.raw_nsview_ptr(),
                None if is_appkit_window => {
                    return Err(std::io::Error::other("a web view needs the main thread").into());
                }
                None => std::ptr::NonNull::dangling(),
            };
            // SAFETY: In an AppKit window `view` is a new, unattached `WKWebView`, which `sandbox`
            // keeps alive for longer than `native_view` in `WebViewSlot`. Any other window is one of
            // a test, whose `attach_native_view` is documented to ignore the pointer.
            #[allow(unsafe_code)]
            let native_view = unsafe { NativeView::new(view, window, cx)? };
            (native_view, sandbox)
        };

        #[cfg(not(target_os = "macos"))]
        let native_view = {
            let _ = (is_appkit_window, image_proxy);
            // SAFETY: Non-macOS targets only compile headless/stub windows whose `attach_native_view` ignores the pointer.
            #[allow(unsafe_code)]
            unsafe {
                NativeView::new(std::ptr::NonNull::dangling(), window, cx)?
            }
        };

        reserve_mail_shortcuts(&native_view);

        Ok(Self {
            native_view,
            #[cfg(target_os = "macos")]
            sandbox,
            loaded: None,
            load_count: 0,
            clear_count: 0,
        })
    }

    pub fn native_view(&self) -> &NativeView {
        &self.native_view
    }

    pub fn sync_document(&mut self, page: impl Into<SandboxedPage>, cx: &mut App) {
        let page = page.into();
        let fingerprint = LoadedDocumentFingerprint::of(&page);
        if self.loaded.as_ref() == Some(&fingerprint) {
            return;
        }
        let is_same_message = self
            .loaded
            .as_ref()
            .is_some_and(|loaded| loaded.differs_only_in_colors(&fingerprint));
        let page_color = page.canvas().page.colors().card_bg;
        self.native_view.set_background(page_color, cx);
        #[cfg(target_os = "macos")]
        if let Some(sandbox) = &mut self.sandbox {
            if is_same_message {
                sandbox.restyle_message(page);
            } else {
                sandbox.load_message(page);
            }
        }
        self.loaded = Some(fingerprint);
        if !is_same_message {
            self.load_count += 1;
        }
    }

    pub fn clear_to_blank(&mut self) {
        if self.loaded.is_none() {
            return;
        }
        #[cfg(target_os = "macos")]
        if let Some(sandbox) = &mut self.sandbox {
            sandbox.clear_to_blank();
        }
        self.loaded = None;
        self.clear_count += 1;
    }

    /// Brings one message of a conversation to the top of the page, counted from the first.
    pub(crate) fn scroll_to_message(&self, index: usize) {
        #[cfg(target_os = "macos")]
        if let Some(sandbox) = &self.sandbox {
            sandbox.scroll_to_message(index);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = index;
    }

    #[cfg(target_os = "macos")]
    pub fn sandbox(&self) -> Option<&SandboxedWebView> {
        self.sandbox.as_ref()
    }

    pub fn select_all(&self) {
        #[cfg(target_os = "macos")]
        if let Some(sandbox) = &self.sandbox {
            sandbox.select_all();
        }
    }

    /// Copies what is selected on the page, if anything is.
    pub fn copy_selection(&self, cx: &mut App) {
        #[cfg(target_os = "macos")]
        if let Some(sandbox) = &self.sandbox {
            let (sender, answer) = async_channel::bounded(1);
            sandbox.read_selection(move |selected| {
                sender.try_send(selected).ok();
            });
            cx.spawn(async move |cx| {
                if let Ok(Some(selected)) = answer.recv().await {
                    cx.update(|cx| macos_webkit::copy_to_clipboard(selected, cx));
                }
            })
            .detach();
        }
        #[cfg(not(target_os = "macos"))]
        let _ = cx;
    }

    pub fn is_blank(&self) -> bool {
        self.loaded.is_none()
    }

    /// The messages on the page, in the order they are drawn.
    pub fn loaded_messages(&self) -> &[ConversationMessage] {
        self.loaded
            .as_ref()
            .map_or(&[], |loaded| loaded.messages.as_slice())
    }

    /// The message that fills the page. `None` for a conversation.
    pub fn loaded_message_id(&self) -> Option<MessageId> {
        match self.loaded_messages() {
            [message] => Some(message.message_id),
            _ => None,
        }
    }

    pub fn loaded_remote_images_allowed(&self) -> Option<bool> {
        let messages = self.loaded_messages();
        let is_allowed = messages.iter().all(|it| it.remote_images_allowed);
        (!messages.is_empty()).then_some(is_allowed)
    }

    /// How often a page was loaded from scratch. New colors for the same message do not count.
    pub fn load_count(&self) -> usize {
        self.load_count
    }

    pub fn clear_count(&self) -> usize {
        self.clear_count
    }

    pub fn drain_bridge_events(&self) -> Vec<WebViewBridgeEvent> {
        #[cfg(target_os = "macos")]
        if let Some(sandbox) = &self.sandbox {
            return sandbox.drain_bridge_events();
        }
        Vec::new()
    }
}

impl Focusable for WebViewSlot {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.native_view.focus_handle(cx)
    }
}

fn reserve_mail_shortcuts(native_view: &NativeView) {
    native_view.reserve_action::<ToggleCommandPalette>();
    native_view.reserve_action::<SwitchToMail>();
    native_view.reserve_action::<SwitchToCalendar>();
    native_view.reserve_action::<ToggleSidebar>();
    native_view.reserve_action::<ToggleMyDayDrawer>();
    native_view.reserve_action::<ToggleThreadListDensity>();
    native_view.reserve_action::<QuitApp>();
    native_view.reserve_action::<NextThread>();
    native_view.reserve_action::<PrevThread>();
    native_view.reserve_action::<ToggleDone>();
    native_view.reserve_action::<CycleInboxFilter>();
    native_view.reserve_action::<ToggleStar>();
    native_view.reserve_action::<ToggleRead>();
    native_view.reserve_action::<TogglePin>();
    native_view.reserve_action::<MoveToTrash>();
    native_view.reserve_action::<MoveToFolder>();
    native_view.reserve_action::<MarkAsSpam>();
    native_view.reserve_action::<FocusMailList>();
    native_view.reserve_action::<ToggleOriginalHtml>();
    native_view.reserve_action::<ToggleQuotes>();
    native_view.reserve_action::<SelectNextThread>();
    native_view.reserve_action::<SelectPrevThread>();
    native_view.reserve_action::<SnoozeThread>();
    native_view.reserve_action::<ReplyThread>();
    native_view.reserve_action::<ComposeNew>();
    native_view.reserve_action::<UndoLastAction>();
    native_view.reserve_action::<SyncNow>();
    native_view.reserve_action::<FocusSearch>();
}

pub struct WindowWebViewRegistry {
    slots: HashMap<AnyWindowHandle, Entity<WebViewSlot>>,
    image_proxy: RemoteImageProxy,
    bridge_tx: async_channel::Sender<WebViewBridgeEvent>,
    bridge_rx: async_channel::Receiver<WebViewBridgeEvent>,
}

impl Global for WindowWebViewRegistry {}

impl WindowWebViewRegistry {
    pub fn ensure_init(cx: &mut App) {
        if cx.has_global::<Self>() {
            return;
        }
        if let Ok(image_proxy) = RemoteImageProxy::new(ImageProxyConfig::default()) {
            let (bridge_tx, bridge_rx) = async_channel::bounded(128);
            cx.set_global(Self {
                slots: HashMap::new(),
                image_proxy,
                bridge_tx,
                bridge_rx,
            });
            cx.on_window_closed(|cx, _| Self::prune_closed_windows(cx))
                .detach();
        }
    }

    pub fn configure_image_proxy(image_proxy: RemoteImageProxy, cx: &mut App) {
        Self::ensure_init(cx);
        if cx.has_global::<Self>() {
            cx.global_mut::<Self>().image_proxy = image_proxy;
        }
    }

    pub fn bridge_receiver(cx: &mut App) -> Option<async_channel::Receiver<WebViewBridgeEvent>> {
        Self::ensure_init(cx);
        cx.try_global::<Self>().map(|reg| reg.bridge_rx.clone())
    }

    pub fn emit_bridge_event(event: WebViewBridgeEvent, cx: &mut App) {
        Self::ensure_init(cx);
        if let Some(reg) = cx.try_global::<Self>() {
            let _ = reg.bridge_tx.try_send(event);
        }
    }

    fn prune_closed_windows(cx: &mut App) {
        if !cx.has_global::<Self>() {
            return;
        }
        let open: HashSet<AnyWindowHandle> = cx.windows().into_iter().collect();
        cx.global_mut::<Self>()
            .slots
            .retain(|handle, _| open.contains(handle));
    }

    pub fn get_or_create_for_window(
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<WebViewSlot>> {
        Self::ensure_init(cx);
        let handle = Window::window_handle(window);
        if let Some(existing) = cx
            .try_global::<Self>()
            .and_then(|reg| reg.slots.get(&handle).cloned())
        {
            return Some(existing);
        }

        let (image_proxy, bridge_tx) = cx
            .try_global::<Self>()
            .map(|reg| (reg.image_proxy.clone(), reg.bridge_tx.clone()))?;
        let slot = WebViewSlot::new(image_proxy, window, cx).ok()?;
        #[cfg(target_os = "macos")]
        if let Some(sandbox) = &slot.sandbox {
            sandbox.set_bridge_sender(bridge_tx);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = bridge_tx;
        let entity = cx.new(|_| slot);
        cx.global_mut::<Self>().slots.insert(handle, entity.clone());
        Some(entity)
    }

    pub fn slot_for_window(handle: AnyWindowHandle, cx: &App) -> Option<Entity<WebViewSlot>> {
        cx.try_global::<Self>()
            .and_then(|reg| reg.slots.get(&handle).cloned())
    }

    pub fn clear_for_window(handle: AnyWindowHandle, cx: &mut App) {
        let Some(slot) = Self::slot_for_window(handle, cx) else {
            return;
        };
        slot.update(cx, |slot, _| {
            slot.clear_to_blank();
        });
    }
}

#[derive(IntoElement)]
pub struct WebViewSlotElement {
    page: SandboxedPage,
}

impl WebViewSlotElement {
    pub fn new(page: impl Into<SandboxedPage>) -> Self {
        Self { page: page.into() }
    }
}

impl RenderOnce for WebViewSlotElement {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let bg = self.page.canvas().page.colors().card_bg;
        let Some(slot_entity) = WindowWebViewRegistry::get_or_create_for_window(window, cx) else {
            return div()
                .id("sandboxed-webview-unavailable")
                .flex_1()
                .w_full()
                .p_4()
                .bg(bg)
                .child("Sandboxed WebView is unavailable on this platform.");
        };

        let native_view = slot_entity.update(cx, |slot, cx| {
            slot.sync_document(self.page, cx);
            slot.native_view().clone()
        });

        div()
            .id("sandboxed-webview-slot")
            .debug_selector(|| "sandboxed-webview-slot".to_string())
            .flex_1()
            .w_full()
            .min_h_0()
            .bg(bg)
            .child(native_view)
    }
}

#[derive(IntoElement)]
pub struct WebViewClearElement;

impl RenderOnce for WebViewClearElement {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        WindowWebViewRegistry::clear_for_window(Window::window_handle(window), cx);
        div().size_0()
    }
}

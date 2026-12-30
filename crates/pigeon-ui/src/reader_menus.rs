use gpui::{Context, Pixels, Point, Window};
use noon::{IconName, ToastTone};
use pigeon_ai::AiCapability;
use pigeon_core::markdown_mime::ComposeMode;
use pigeon_core::model::{AttachmentMeta, EmailAddress, MessageId};

use crate::account_identity::{person_label, visible_name, visible_text};
use crate::actions::{
    ExportMessage, ForwardThread, OpenInNewWindow, ReplyAllThread, ToggleMute, ToggleOriginalHtml,
    TogglePin, ToggleQuotes, ToggleRead, ToggleStar,
};
use crate::ai;
use crate::bridge::MessageDetail;
use crate::composer::{ComposeRequest, blocks_to_plain_text};
use crate::link_tracking::open_message_link;
use crate::platform_text::host;
use crate::reader::{has_html_message, listed_attachments, newest_message_id};
use crate::reader_body::{MessageBodyHost, QuoteKey, outer_quote_keys};
use crate::reader_images::sender_of;
use crate::webview::{MailtoTarget, parse_mailto_url, supports_embedded_webview};
use crate::workspace::PigeonWorkspace;
use crate::workspace_menu::{MenuPlacement, MenuSpec};

fn formatted_address(address: &EmailAddress) -> String {
    let email = visible_text(&address.email);
    match visible_name(address.name.as_deref()) {
        Some(name) => format!("\"{}\" <{email}>", name.replace('"', "")),
        None => email,
    }
}

/// The menu item for the quoted text of a message.
struct QuotesCommand {
    label: &'static str,
    is_enabled: bool,
}

impl Default for QuotesCommand {
    fn default() -> Self {
        Self {
            label: "Show Quoted Text",
            is_enabled: false,
        }
    }
}

impl PigeonWorkspace {
    fn quotes_command(&self, message: &MessageDetail) -> QuotesCommand {
        let keys = outer_quote_keys(message.message.id, &message.ast.blocks);
        let open_quotes = &self.reader.open_quotes;
        let is_open = !self.reader.html_view && keys.iter().any(|key| open_quotes.contains(key));
        QuotesCommand {
            label: if is_open {
                "Hide Quoted Text"
            } else {
                "Show Quoted Text"
            },
            is_enabled: !keys.is_empty(),
        }
    }

    pub(crate) fn message(&self, message_id: MessageId) -> Option<&MessageDetail> {
        let detail = self.mail.detail.as_ref()?;
        let mut messages = detail.messages.iter();
        messages.find(|message| message.message.id == message_id)
    }

    fn compose_to(&mut self, address: &EmailAddress, cx: &mut Context<Self>) {
        let target = MailtoTarget {
            to: vec![formatted_address(address)],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: None,
            body: None,
        };
        self.open_composer(ComposeRequest::Mailto(target), cx);
    }

    fn address_entries(address: &EmailAddress) -> Vec<MenuSpec> {
        let email = address.email.clone();
        let recipient = address.clone();
        vec![
            MenuSpec::item("Copy Email Address", IconName::Copy, move |this, _, cx| {
                this.copy_text(email.clone(), "Copied email address", cx)
            }),
            MenuSpec::item(
                format!("New Message to {}", person_label(address)),
                IconName::SquarePen,
                move |this, _, cx| this.compose_to(&recipient, cx),
            ),
        ]
    }

    pub(crate) fn open_address_menu(
        &mut self,
        address: &EmailAddress,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut entries = Self::address_entries(address);
        let preference = self.backend.sender_preference(&address.email);
        if preference.allow_remote_images {
            let email = address.email.clone();
            entries.extend([
                MenuSpec::Separator,
                MenuSpec::item(
                    "Stop Loading Remote Images",
                    IconName::EyeOff,
                    move |this, _, cx| this.set_sender_images_allowed(&email, false, cx),
                ),
            ]);
        }
        self.open_menu(MenuPlacement::At(position), None, entries, window, cx);
    }

    pub(crate) fn open_message_menu(
        &mut self,
        message_id: MessageId,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(message) = self.message(message_id) else {
            return;
        };
        let respond = vec![
            MenuSpec::item("Reply", IconName::Reply, move |this, _, cx| {
                this.open_reply_to(Some(message_id), ComposeMode::Reply, cx)
            }),
            MenuSpec::item("Reply All", IconName::ReplyAll, move |this, _, cx| {
                this.open_reply_to(Some(message_id), ComposeMode::ReplyAll, cx)
            }),
            MenuSpec::item("Forward", IconName::Forward, move |this, _, cx| {
                this.open_reply_to(Some(message_id), ComposeMode::Forward, cx)
            }),
            MenuSpec::Separator,
        ];
        let edit = vec![
            MenuSpec::item("Edit Draft", IconName::SquarePen, move |this, _, cx| {
                this.resume_draft(Some(message_id), cx)
            }),
            MenuSpec::Separator,
        ];
        let mut entries = if message.message.is_draft {
            edit
        } else {
            respond
        };
        if ai::offers(AiCapability::EventExtraction, cx) {
            entries.extend([
                MenuSpec::item(
                    "Extract Event",
                    IconName::CalendarClock,
                    move |this, window, cx| this.extract_event_from(message_id, window, cx),
                ),
                MenuSpec::Separator,
            ]);
        }
        entries.extend(
            sender_of(message)
                .map(Self::address_entries)
                .into_iter()
                .flatten(),
        );
        let text = blocks_to_plain_text(&message.ast.blocks);
        let quotes = self.quotes_command(message);
        entries.extend([
            MenuSpec::item(
                "Copy Message Text",
                IconName::FileText,
                move |this, _, cx| this.copy_text(text.clone(), "Copied message text", cx),
            ),
            MenuSpec::Separator,
            MenuSpec::item(quotes.label, IconName::Quote, move |this, _, cx| {
                this.toggle_message_quotes(message_id, cx)
            })
            .disabled(!quotes.is_enabled),
            MenuSpec::item(
                "Export Message…",
                IconName::Download,
                move |this, window, cx| this.export_message(message_id, window, cx),
            ),
        ]);
        self.open_menu(MenuPlacement::At(position), None, entries, window, cx);
    }

    pub(crate) fn open_attachment_menu(
        &mut self,
        attachment: AttachmentMeta,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (attachment_id, message_id) = (attachment.id, attachment.message_id);
        let siblings: Vec<AttachmentMeta> = self
            .mail
            .detail
            .iter()
            .flat_map(|detail| listed_attachments(detail, &self.reader.images))
            .filter(|other| other.message_id == message_id)
            .cloned()
            .collect();
        let mut entries = vec![
            MenuSpec::item(
                host!(preview_file),
                IconName::Eye,
                move |this, window, cx| this.preview_attachment(attachment_id, window, cx),
            ),
            MenuSpec::item(
                "Save Attachment As…",
                IconName::Download,
                move |this, window, cx| this.save_attachment(&attachment, window, cx),
            ),
        ];
        if siblings.len() > 1 {
            entries.push(MenuSpec::item(
                "Save All Attachments…",
                IconName::Folder,
                move |this, window, cx| this.save_attachments(siblings.clone(), window, cx),
            ));
        }
        self.open_menu(MenuPlacement::At(position), None, entries, window, cx);
    }

    /// Every command for the open conversation, so the ones a narrow toolbar hides stay reachable.
    pub(crate) fn open_reader_overflow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(detail) = self.mail.detail.as_ref() else {
            return;
        };
        let summary = &detail.summary;
        let has_html = has_html_message(detail);
        let focused = self.reader.focused_message.or(newest_message_id(detail));
        let quotes = focused
            .and_then(|id| self.message(id))
            .map(|message| self.quotes_command(message))
            .unwrap_or_default();
        let label = |is_on: bool, on: &'static str, off: &'static str| if is_on { off } else { on };
        let thread_id = summary.id;
        let mut entries = vec![
            MenuSpec::item("Reply All", IconName::ReplyAll, |this, _, cx| {
                this.open_reply(ComposeMode::ReplyAll, cx)
            })
            .shortcut(ReplyAllThread),
            MenuSpec::item("Forward", IconName::Forward, |this, _, cx| {
                this.open_reply(ComposeMode::Forward, cx)
            })
            .shortcut(ForwardThread),
            MenuSpec::Separator,
            MenuSpec::item(
                label(summary.unread_count == 0, "Mark as Read", "Mark as Unread"),
                IconName::Mail,
                Self::toggle_read,
            )
            .shortcut(ToggleRead),
            MenuSpec::item(
                label(summary.is_pinned, "Pin", "Unpin"),
                IconName::Pin,
                Self::toggle_pin,
            )
            .shortcut(TogglePin),
            MenuSpec::item(
                label(summary.is_starred, "Star", "Unstar"),
                IconName::Star,
                Self::toggle_star,
            )
            .shortcut(ToggleStar),
            MenuSpec::item(
                label(summary.is_muted, "Mute", "Unmute"),
                IconName::VolumeOff,
                Self::toggle_mute,
            )
            .shortcut(ToggleMute),
            MenuSpec::Separator,
        ];
        if supports_embedded_webview() {
            let view = MenuSpec::item(
                label(self.reader.html_view, "Original View", "Simplified View"),
                IconName::FileText,
                Self::toggle_html_view,
            );
            entries.push(view.shortcut(ToggleOriginalHtml).disabled(!has_html));
        }
        entries.extend([
            MenuSpec::item(quotes.label, IconName::Quote, Self::toggle_latest_quotes)
                .shortcut(ToggleQuotes)
                .disabled(!quotes.is_enabled),
            MenuSpec::item(
                "Export Message…",
                IconName::Download,
                Self::export_focused_message,
            )
            .shortcut(ExportMessage),
            MenuSpec::Separator,
        ]);
        entries.extend(self.filing_entries(std::slice::from_ref(summary)));
        if self.viewed_thread.is_none() {
            let open = MenuSpec::item(
                "Open in New Window",
                IconName::External,
                move |this, _, cx| this.view_thread(thread_id, cx),
            );
            entries.splice(0..0, [open.shortcut(OpenInNewWindow), MenuSpec::Separator]);
        }
        self.open_menu(MenuPlacement::ReaderOverflow, None, entries, window, cx);
    }

    pub(crate) fn toggle_latest_quotes(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let newest = self.mail.detail.as_ref().and_then(newest_message_id);
        if let Some(message_id) = self.reader.focused_message.or(newest) {
            self.toggle_message_quotes(message_id, cx);
        }
    }

    fn toggle_message_quotes(&mut self, message_id: MessageId, cx: &mut Context<Self>) {
        let keys = self
            .message(message_id)
            .map(|message| outer_quote_keys(message_id, &message.ast.blocks))
            .unwrap_or_default();
        if keys.is_empty() {
            self.push_toast(
                "This message has no quoted text",
                ToastTone::Default,
                false,
                cx,
            );
            return;
        }
        self.reader.text.clear();
        let open_quotes = &mut self.reader.open_quotes;
        let is_open = keys.iter().any(|key| open_quotes.contains(key));
        for key in keys {
            if is_open {
                open_quotes.remove(&key);
            } else {
                open_quotes.insert(key);
            }
        }
        self.reader.html_view = false;
        let newest = self.mail.detail.as_ref().and_then(newest_message_id);
        self.reader.expand(message_id, newest);
        cx.notify();
    }
}

impl MessageBodyHost for PigeonWorkspace {
    fn toggle_quote(&mut self, key: QuoteKey, cx: &mut Context<Self>) {
        if !self.reader.open_quotes.remove(&key) {
            self.reader.open_quotes.insert(key);
        }
        self.reader.text.clear();
        cx.notify();
    }

    fn has_marked_text(&self) -> bool {
        self.reader.text.has_marked_text()
    }

    fn open_link(&mut self, href: &str, _: &mut Window, cx: &mut Context<Self>) {
        match parse_mailto_url(href) {
            Some(target) => self.open_composer(ComposeRequest::Mailto(target), cx),
            None => open_message_link(href, cx),
        }
    }

    fn show_link_menu(
        &mut self,
        href: &str,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mailto = parse_mailto_url(href).and_then(|target| target.to.into_iter().next());
        if let Some(email) = mailto {
            let address = EmailAddress::new(None::<String>, email);
            self.open_address_menu(&address, position, window, cx);
            return;
        }
        let (open, copy) = (href.to_string(), href.to_string());
        let entries = vec![
            MenuSpec::item("Open Link", IconName::External, move |_, _, cx| {
                open_message_link(&open, cx)
            }),
            MenuSpec::item("Copy Link URL", IconName::Copy, move |this, _, cx| {
                this.copy_text(copy.clone(), "Copied link", cx)
            }),
        ];
        self.open_menu(MenuPlacement::At(position), None, entries, window, cx);
    }
}

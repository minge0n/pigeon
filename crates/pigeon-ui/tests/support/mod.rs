//! A mailbox on disk that tests fill by hand, without a server.
#![allow(
    dead_code,
    reason = "each test target compiles this module and uses its own part"
)]

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{DateTime, Duration, Utc};
use gpui::{Entity, TestAppContext, VisualTestContext};
use pigeon_core::email_ast::{EmailBodyInput, build_email_ast};
use pigeon_core::ical::{Tz, expand_events_in_window, parse_icalendar};
use pigeon_core::mime::{OutgoingMessageDraft, build_rfc5322_message};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, AttachmentId, AttachmentMeta, BodyCacheState, Calendar,
    CalendarCapabilities, CalendarEvent, CalendarId, Collection, CollectionId, CollectionKind,
    EmailAddress, EventId, FolderPath, Message, MessageId, ProviderCapabilities, ProviderKind,
    SyncCursor, SystemRole, ThreadId,
};
use pigeon_store::{
    CalendarSyncBatch, IngestCalendarEvent, IngestMessage, MailSyncBatch, MemoryCredentialVault,
    PimStore, StoreConfig,
};
use pigeon_ui::notifications::{
    DesktopNotification, NotificationHost, NotificationManager, NotificationSink,
};
use pigeon_ui::{
    LaunchOptions, MailUiBackend, NotificationStyle, PigeonWorkspace, Preferences,
    SqliteMailUiBackend, TokioRuntime,
};
use tempfile::TempDir;

pub mod ai;
pub mod chat;
pub mod keys;
pub mod names;
pub mod origin;
mod windows;
#[allow(unused_imports, reason = "not every test target opens a second window")]
pub use windows::*;

pub struct Mailbox {
    pub store: PimStore,
    pub account_id: AccountId,
    pub inbox: CollectionId,
    pub dir: TempDir,
}

pub struct Letter<'a> {
    pub subject: &'a str,
    pub from: &'a str,
    pub from_address: &'a str,
    pub reply_to: Vec<EmailAddress>,
    pub to: Vec<EmailAddress>,
    pub cc: Vec<EmailAddress>,
    pub bcc: Vec<EmailAddress>,
    pub html: &'a str,
    /// A letter with this has no HTML.
    pub plain_text: Option<&'a str>,
    pub sent_at: DateTime<Utc>,
    pub is_unread: bool,
}

impl Default for Letter<'_> {
    fn default() -> Self {
        Self {
            subject: "Hello",
            from: "Alice",
            from_address: "sender@example.com",
            reply_to: Vec::new(),
            to: Vec::new(),
            cc: Vec::new(),
            bcc: Vec::new(),
            html: "<p>Hello</p>",
            plain_text: None,
            sent_at: Utc::now(),
            is_unread: false,
        }
    }
}

/// A file for [`Mailbox::attach_to`].
pub struct StoredFile<'a> {
    pub name: &'a str,
    /// `None` while only the server has them.
    pub bytes: Option<&'a [u8]>,
    /// A picture in the text of the message.
    pub is_inline: bool,
}

impl<'a> StoredFile<'a> {
    pub fn on_server(name: &'a str) -> Self {
        Self {
            name,
            bytes: None,
            is_inline: false,
        }
    }

    pub fn downloaded(name: &'a str, bytes: &'a [u8]) -> Self {
        Self {
            bytes: Some(bytes),
            ..Self::on_server(name)
        }
    }
}

pub fn add_account(store: &PimStore, email: &str) -> AccountId {
    let account_id = AccountId::new_v7();
    store
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: email.to_string(),
            display_name: String::new(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        })
        .expect("add account");
    account_id
}

pub fn add_folder(
    store: &PimStore,
    account_id: AccountId,
    path: &[&str],
    system_role: Option<SystemRole>,
) -> CollectionId {
    let id = CollectionId::new_v7();
    let (name, parents) = path.split_last().expect("a folder has a name");
    store
        .upsert_collection(&Collection {
            id,
            account_id,
            remote_id: path.join("/"),
            display_name: name.to_string(),
            kind: CollectionKind::ImapFolder,
            system_role,
            unread_threads: 0,
            total_threads: 0,
            imap_uid_validity: None,
            imap_uid_next: None,
            imap_highest_modseq: None,
            imap_min_synced_uid: None,
            path: FolderPath {
                parents: parents.iter().map(ToString::to_string).collect(),
                delimiter: Some('/'),
            },
        })
        .expect("add folder");
    id
}

impl Mailbox {
    pub fn open() -> Self {
        let dir = TempDir::new().expect("tempdir");
        let config = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));
        let store =
            PimStore::open(config, Arc::new(MemoryCredentialVault::new())).expect("open store");
        let account_id = add_account(&store, "me@acme.dev");
        let inbox = add_folder(&store, account_id, &["INBOX"], Some(SystemRole::Inbox));
        Self {
            store,
            account_id,
            inbox,
            dir,
        }
    }

    pub fn folder(&self, path: &[&str], role: Option<SystemRole>) -> CollectionId {
        add_folder(&self.store, self.account_id, path, role)
    }

    pub fn deliver(&self, letter: Letter<'_>) -> ThreadId {
        self.deliver_all(self.inbox, vec![letter]).remove(0)
    }

    pub fn deliver_to(&self, folder: CollectionId, letter: Letter<'_>) -> ThreadId {
        self.deliver_all(folder, vec![letter]).remove(0)
    }

    /// One conversation, in which each letter answers the one before it.
    pub fn deliver_conversation(&self, letters: Vec<Letter<'_>>) -> ThreadId {
        let mut messages: Vec<IngestMessage> = Vec::new();
        for letter in letters {
            let mut reply = self.ingested(self.inbox, letter);
            let parent = messages.last().map(|it| &it.message);
            let parent = parent.and_then(|message| message.rfc_message_id.clone());
            reply.message.references = parent.iter().cloned().collect();
            reply.message.in_reply_to = parent;
            messages.push(reply);
        }
        self.store_messages(messages)[0]
    }

    /// Adds a message to a conversation, as an answer to its newest one.
    pub fn answer(&self, thread_id: ThreadId, letter: Letter<'_>) -> MessageId {
        let stored = self.store.get_thread_detail(thread_id).expect("read");
        let parent = stored.expect("a thread").messages.pop().expect("a message");
        let mut reply = self.ingested(self.inbox, letter);
        reply.message.references = parent.rfc_message_id.iter().cloned().collect();
        reply.message.in_reply_to = parent.rfc_message_id;
        let message_id = reply.message.id;
        assert_eq!(self.store_messages(vec![reply]), [thread_id]);
        message_id
    }

    pub fn deliver_all(&self, folder: CollectionId, letters: Vec<Letter<'_>>) -> Vec<ThreadId> {
        let letters = letters.into_iter();
        self.store_messages(
            letters
                .map(|letter| self.ingested(folder, letter))
                .collect(),
        )
    }

    /// Adds files to the first message of a conversation. Their bytes stay on the server.
    pub fn attach(&self, thread_id: ThreadId, filenames: &[&str]) {
        let files = filenames.iter().map(|name| StoredFile::on_server(name));
        self.attach_to(thread_id, 0, files.collect());
    }

    /// Adds files to one message of a conversation, counted from the oldest.
    pub fn attach_to(&self, thread_id: ThreadId, message_index: usize, files: Vec<StoredFile<'_>>) {
        let stored = self.store.get_thread_detail(thread_id).expect("read");
        let message = stored
            .expect("a thread")
            .messages
            .swap_remove(message_index);
        let attachments = files.into_iter().enumerate().map(|(index, file)| {
            let blob = file.bytes.map(|bytes| {
                let blobs = self.store.blobs();
                let written = blobs.write_attachment(self.account_id, file.name, bytes);
                written.expect("write the file").relpath
            });
            AttachmentMeta {
                id: AttachmentId::new_v7(),
                message_id: message.id,
                thread_id,
                remote_part_id: (index + 2).to_string(),
                filename: file.name.to_string(),
                mime_type: match file.name.rsplit_once('.') {
                    Some((_, "png")) => "image/png",
                    Some((_, "svg")) => "image/svg+xml",
                    _ => "application/pdf",
                }
                .to_string(),
                byte_size: 2048,
                content_id: file.is_inline.then(|| format!("{index}@example.com")),
                is_inline: file.is_inline,
                is_calendar_invite: false,
                sha256_hex: None,
                local_cache_relpath: blob,
            }
        });
        let attachments = attachments.collect();
        self.store_messages(vec![IngestMessage {
            message,
            remote_thread_id: None,
            collection_ids: vec![(self.inbox, None)],
            attachments,
            invite_links: Vec::new(),
        }]);
    }

    fn store_messages(&self, messages: Vec<IngestMessage>) -> Vec<ThreadId> {
        let ids: Vec<MessageId> = messages.iter().map(|it| it.message.id).collect();
        self.store
            .apply_mail_sync_batch(
                self.account_id,
                MailSyncBatch {
                    upserted_messages: messages,
                    ..MailSyncBatch::default()
                },
            )
            .expect("deliver mail");
        self.announce_changes();
        let thread_of = |id| self.store.get_message_thread_id(id).expect("read");
        ids.into_iter()
            .map(|id| thread_of(id).expect("a thread"))
            .collect()
    }

    fn ingested(&self, folder: CollectionId, letter: Letter<'_>) -> IngestMessage {
        let message_id = MessageId::new_v7();
        let rfc_message_id = format!("<{message_id}@example.com>");
        let from = EmailAddress::new(Some(letter.from), letter.from_address);
        let html = letter.plain_text.is_none().then_some(letter.html);
        let ast = build_email_ast(&EmailBodyInput {
            html,
            plain_text: letter.plain_text,
            known_cids: &BTreeSet::new(),
            calendar_banner: None,
        });
        let raw = build_rfc5322_message(&OutgoingMessageDraft {
            message_id: Some(rfc_message_id.clone()),
            in_reply_to: None,
            references: Vec::new(),
            from: from.clone(),
            to: vec![EmailAddress::new(None::<String>, "me@acme.dev")],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: letter.subject.to_string(),
            date: Some(letter.sent_at),
            text_plain: ast.plain_search_text.clone(),
            text_html: html.map(str::to_string),
            inline_resources: Vec::new(),
            attachments: Vec::new(),
            calendar_part: None,
        })
        .expect("build message");
        let source = self
            .store
            .blobs()
            .write_raw_eml(self.account_id, &raw)
            .expect("write message");
        IngestMessage {
            message: Message {
                id: message_id,
                thread_id: ThreadId::new_v7(),
                account_id: self.account_id,
                remote_id: message_id.to_string(),
                rfc_message_id: Some(rfc_message_id),
                header_fingerprint: message_id.to_string(),
                orphaned_at: None,
                in_reply_to: None,
                references: Vec::new(),
                from: vec![from],
                to: letter.to,
                cc: letter.cc,
                bcc: letter.bcc,
                reply_to: letter.reply_to,
                subject: letter.subject.to_string(),
                novel_snippet: ast.novel_snippet.clone(),
                plain_search_text: ast.plain_search_text.clone(),
                sent_at: letter.sent_at,
                received_at: letter.sent_at,
                is_unread: letter.is_unread,
                is_starred: false,
                is_draft: false,
                is_optimistic_send: false,
                body_cache_state: BodyCacheState::BodyCached,
                sanitized_html_relpath: None,
                quoted_html_relpath: None,
                raw_eml_relpath: Some(source.relpath),
            },
            remote_thread_id: None,
            collection_ids: vec![(folder, None)],
            attachments: Vec::new(),
            invite_links: Vec::new(),
        }
    }

    /// The app's backend on this mailbox, on the runtime that [`pigeon_ui::register_ui`] starts.
    pub fn backend(&self, cx: &mut TestAppContext) -> Arc<SqliteMailUiBackend> {
        cx.executor().allow_parking();
        let runtime = cx.update(|cx| {
            if !cx.has_global::<TokioRuntime>() {
                pigeon_ui::register_ui(cx).expect("register UI");
            }
            cx.global::<TokioRuntime>().handle()
        });
        Arc::new(SqliteMailUiBackend::new(self.store.clone(), runtime))
    }
}

pub fn open_workspace(
    backend: Arc<dyn MailUiBackend>,
    cx: &mut TestAppContext,
) -> (Entity<PigeonWorkspace>, &mut VisualTestContext) {
    let (workspace, cx) = cx.add_window_view(|window, cx| {
        PigeonWorkspace::new(backend, LaunchOptions::default(), window, cx)
    });
    cx.run_until_parked();
    (workspace, cx)
}

pub fn ics_time(at: DateTime<Utc>) -> String {
    at.format("%Y%m%dT%H%M%SZ").to_string()
}

impl Mailbox {
    pub fn add_calendar(&self) -> CalendarId {
        let id = CalendarId::new_v7();
        let calendar = Calendar {
            id,
            account_id: self.account_id,
            remote_id_or_href: "/calendars/me/work/".to_string(),
            display_name: "Work".to_string(),
            color_hex: 0x3b82f6,
            timezone_iana: "UTC".to_string(),
            is_primary: true,
            is_writable: true,
            is_visible: true,
            sync_token_or_ctag: None,
        };
        self.apply_calendar(CalendarSyncBatch {
            calendars: vec![calendar],
            ..CalendarSyncBatch::default()
        });
        id
    }

    /// Stores the event of a calendar file the way a CalDAV sync does. `lines` are the properties
    /// and alarms of its one `VEVENT`.
    pub fn add_event(&self, calendar_id: CalendarId, uid: &str, lines: &[String]) -> EventId {
        let raw_ics = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Test//EN\r\nBEGIN:VEVENT\r\nUID:{uid}\r\n\
             DTSTAMP:20260101T000000Z\r\nSUMMARY:{uid}\r\n{}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
            lines.join("\r\n")
        );
        let parsed = parse_icalendar(&raw_ics)
            .expect("a valid calendar file")
            .events
            .remove(0);
        let file = self
            .store
            .blobs()
            .write_ics(self.account_id, &raw_ics)
            .expect("write calendar file");
        let event = CalendarEvent {
            id: EventId::new_v7(),
            calendar_id,
            account_id: self.account_id,
            remote_id_or_href: format!("/calendars/me/work/{uid}.ics"),
            remote_etag: Some("\"1\"".to_string()),
            ical_uid: uid.to_string(),
            recurrence_id_utc: None,
            sequence: parsed.sequence,
            summary: parsed.summary,
            description: parsed.description,
            location: parsed.location,
            conference_url: parsed.conference_url,
            start_utc: parsed.start_utc,
            end_utc: parsed.end_utc,
            timezone_iana: parsed.timezone_iana,
            is_all_day: parsed.is_all_day,
            all_day_start_date: parsed.all_day_start_date,
            all_day_end_date: parsed.all_day_end_date,
            rrule: parsed.rrule,
            rdates_utc: Vec::new(),
            exdates_utc: Vec::new(),
            status: parsed.status,
            organizer: parsed.organizer,
            organizer_dtstamp_utc: parsed.dtstamp_utc,
            self_rsvp: None,
            raw_ics_relpath: Some(file.relpath),
        };
        let now = Utc::now();
        let window = (now - Duration::days(35), now + Duration::days(35));
        let occurrences =
            expand_events_in_window(std::slice::from_ref(&event), window.0, window.1, Tz::UTC)
                .expect("expand the event");
        let id = event.id;
        self.apply_calendar(CalendarSyncBatch {
            upserted_events: vec![IngestCalendarEvent {
                event,
                attendees: Vec::new(),
                occurrences,
            }],
            ..CalendarSyncBatch::default()
        });
        id
    }

    fn apply_calendar(&self, batch: CalendarSyncBatch) {
        self.store
            .apply_calendar_sync_batch(self.account_id, batch)
            .expect("sync the calendar");
        self.announce_changes();
    }

    /// The writer thread tells the subscribers what changed before it answers a caller. A checkpoint
    /// waits for work that is still queued, so the app has heard of every earlier change by then.
    fn announce_changes(&self) {
        self.store.checkpoint_passive().expect("reach the writer");
    }
}

/// Stands in for Notification Center and the Dock.
#[derive(Default)]
pub struct DesktopRecorder {
    badge: Mutex<Option<String>>,
    delivered: Mutex<Vec<DesktopNotification>>,
    with_sound: Mutex<Vec<bool>>,
    retracted: Mutex<Vec<ThreadId>>,
}

impl DesktopRecorder {
    pub fn badge(&self) -> Option<String> {
        self.badge.lock().expect("badge").clone()
    }

    pub fn take_delivered(&self) -> Vec<DesktopNotification> {
        std::mem::take(&mut *self.delivered.lock().expect("delivered"))
    }

    /// The conversations whose notifications the app took back.
    pub fn retracted(&self) -> Vec<ThreadId> {
        self.retracted.lock().expect("retracted").clone()
    }

    pub fn take_titles(&self) -> Vec<String> {
        let delivered = self.take_delivered();
        delivered.iter().map(|it| it.title().to_string()).collect()
    }

    /// Waits until at least `count` notifications came, and takes all of them. The app hands over
    /// the badge and the notifications of one change together, so nothing of it is still on its way.
    pub fn wait_for(&self, count: usize, cx: &mut TestAppContext) -> Vec<DesktopNotification> {
        wait_until(cx, &format!("{count} notifications"), || {
            self.delivered.lock().expect("delivered").len() >= count
        });
        self.take_delivered()
    }

    /// The titles of [`Self::wait_for`], sorted.
    pub fn wait_for_titles(&self, count: usize, cx: &mut TestAppContext) -> Vec<String> {
        let delivered = self.wait_for(count, cx);
        let mut titles: Vec<String> = delivered.iter().map(|it| it.title().to_string()).collect();
        titles.sort();
        titles
    }

    pub fn wait_for_badge(&self, label: Option<&str>, cx: &mut TestAppContext) {
        wait_until(cx, &format!("the badge {label:?}"), || {
            self.badge().as_deref() == label
        });
    }

    /// Whether each notification so far came with a sound.
    pub fn take_sounds(&self) -> Vec<bool> {
        std::mem::take(&mut *self.with_sound.lock().expect("sound"))
    }
}

impl NotificationSink for DesktopRecorder {
    fn deliver(&self, notification: &DesktopNotification, plays_sound: bool) -> Result<(), String> {
        self.with_sound.lock().expect("sound").push(plays_sound);
        self.delivered
            .lock()
            .expect("delivered")
            .push(notification.clone());
        Ok(())
    }

    fn retract(&self, threads: &[ThreadId]) {
        self.retracted.lock().expect("retracted").extend(threads);
    }

    fn set_dock_badge(&self, label: Option<&str>) {
        *self.badge.lock().expect("badge") = label.map(str::to_string);
    }
}

/// Notifications go to Notification Center, which the recorder stands in for.
pub fn start_notifications(
    backend: Arc<dyn MailUiBackend>,
    cx: &mut TestAppContext,
) -> Arc<DesktopRecorder> {
    let desktop = Arc::new(DesktopRecorder::default());
    cx.update(|cx| {
        Preferences::update(cx, |preferences| {
            preferences.notification_style = NotificationStyle::NotificationCenter
        });
        NotificationHost::configure(desktop.clone(), cx);
        NotificationManager::start(backend, cx);
    });
    cx.run_until_parked();
    desktop
}

/// Lets other threads work until `check` returns something.
pub fn eventually<T>(
    cx: &mut TestAppContext,
    what: &str,
    mut check: impl FnMut(&mut TestAppContext) -> Option<T>,
) -> T {
    let deadline = Instant::now() + std::time::Duration::from_secs(20);
    loop {
        cx.run_until_parked();
        if let Some(value) = check(cx) {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

pub fn wait_until(cx: &mut TestAppContext, what: &str, mut check: impl FnMut() -> bool) {
    eventually(cx, what, |_| check().then_some(()));
}

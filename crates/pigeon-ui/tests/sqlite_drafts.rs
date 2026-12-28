use std::path::Path;
use std::sync::Arc;

use chrono::Utc;
use pigeon_core::markdown_mime::ComposeMode;
use pigeon_core::mime::{OutgoingAttachment, parse_mime_message};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, BodyCacheState, Calendar, CalendarCapabilities,
    CalendarId, Collection, CollectionId, CollectionKind, EmailAddress, InboxFilterMode, Message,
    MessageId, OutboxOp, ProviderCapabilities, ProviderKind, RecurrenceScope, SyncCursor,
    SystemRole, ThreadId,
};
use pigeon_store::{
    CalendarSyncBatch, IngestMessage, MailSyncBatch, MemoryCredentialVault, PimStore, StoreConfig,
};
use pigeon_ui::composer::draft_from_saved_message;
use pigeon_ui::{
    CalendarEventUpsertRequest, ComposerDraftPayload, MailUiBackend, MailboxScope,
    SqliteMailUiBackend, ThreadListQuery,
};
use tempfile::TempDir;

struct Mailbox {
    dir: TempDir,
    store: PimStore,
    backend: SqliteMailUiBackend,
    account_id: AccountId,
    inbox: CollectionId,
    archive: CollectionId,
    drafts: CollectionId,
    trash: CollectionId,
    _runtime: tokio::runtime::Runtime,
}

fn open_mailbox() -> Mailbox {
    let dir = TempDir::new().expect("tempdir");
    let config = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));
    let store = PimStore::open(config, Arc::new(MemoryCredentialVault::new())).expect("open store");
    let account_id = AccountId::new_v7();
    store
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: "me@acme.dev".to_string(),
            display_name: "Me".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        })
        .expect("upsert account");
    let collection = |name: &str, role: SystemRole| {
        let id = CollectionId::new_v7();
        store
            .upsert_collection(&Collection {
                id,
                account_id,
                remote_id: name.to_string(),
                display_name: name.to_string(),
                kind: CollectionKind::ImapFolder,
                system_role: Some(role),
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: Default::default(),
            })
            .expect("upsert collection");
        id
    };
    let inbox = collection("INBOX", SystemRole::Inbox);
    let archive = collection("Archive", SystemRole::Archive);
    let drafts = collection("Drafts", SystemRole::Drafts);
    let trash = collection("Trash", SystemRole::Trash);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let backend = SqliteMailUiBackend::new(store.clone(), runtime.handle().clone());
    Mailbox {
        dir,
        store,
        backend,
        account_id,
        inbox,
        archive,
        drafts,
        trash,
        _runtime: runtime,
    }
}

impl Mailbox {
    fn deliver_unread(&self, remote_id: &str, collection: CollectionId) {
        let now = Utc::now();
        let sender = EmailAddress::new(Some("Ann"), "ann@example.com");
        self.store
            .apply_mail_sync_batch(
                self.account_id,
                MailSyncBatch {
                    upserted_messages: vec![IngestMessage {
                        message: Message {
                            id: MessageId::new_v7(),
                            thread_id: ThreadId::new_v7(),
                            account_id: self.account_id,
                            remote_id: remote_id.to_string(),
                            rfc_message_id: Some(format!("<{remote_id}@example.com>")),
                            header_fingerprint: remote_id.to_string(),
                            orphaned_at: None,
                            in_reply_to: None,
                            references: Vec::new(),
                            from: vec![sender],
                            to: Vec::new(),
                            cc: Vec::new(),
                            bcc: Vec::new(),
                            reply_to: Vec::new(),
                            subject: remote_id.to_string(),
                            novel_snippet: String::new(),
                            plain_search_text: String::new(),
                            sent_at: now,
                            received_at: now,
                            is_unread: true,
                            is_starred: false,
                            is_draft: false,
                            is_optimistic_send: false,
                            body_cache_state: BodyCacheState::HeadersOnly,
                            sanitized_html_relpath: None,
                            quoted_html_relpath: None,
                            raw_eml_relpath: None,
                        },
                        remote_thread_id: None,
                        collection_ids: vec![(collection, None)],
                        attachments: Vec::new(),
                        invite_links: Vec::new(),
                    }],
                    ..MailSyncBatch::default()
                },
            )
            .expect("ingest message");
    }

    fn draft(&self, subject: &str, body: &str) -> ComposerDraftPayload {
        ComposerDraftPayload {
            account_id: self.account_id,
            draft_message_id: Some(MessageId::new_v7()),
            thread_id: None,
            mode: ComposeMode::New,
            to: vec![EmailAddress::new(Some("Ann"), "ann@example.com")],
            cc: Vec::new(),
            bcc: vec![EmailAddress::new(None::<String>, "hidden@example.com")],
            subject: subject.to_string(),
            in_reply_to: None,
            references: Vec::new(),
            markdown_body: body.to_string(),
            html_body: None,
            signature_html: None,
            quoted_context: None,
            attachments: vec![OutgoingAttachment {
                filename: "보고서.pdf".to_string(),
                mime_type: "application/pdf".to_string(),
                bytes: b"%PDF report".to_vec(),
            }],
        }
    }

    fn threads_in(&self, folder: CollectionId) -> Vec<ThreadId> {
        let query = ThreadListQuery {
            scope: MailboxScope::AccountCollection(self.account_id, folder),
            ..ThreadListQuery::default()
        };
        let threads = self.backend.list_threads(&query);
        threads.iter().map(|thread| thread.id).collect()
    }

    /// Lets the server accept every change that waits in the outbox, and returns them.
    fn send_changes(&self) -> Vec<OutboxOp> {
        let mut sent = Vec::new();
        while let Some(change) = self
            .store
            .claim_next_mail_mutation(self.account_id, Utc::now())
            .expect("claim a change")
        {
            self.store
                .complete_mail_mutation(change.id)
                .expect("complete a change");
            sent.push(change.op);
        }
        sent
    }

    fn unread(&self, inbox_filter: InboxFilterMode) -> usize {
        let query = ThreadListQuery {
            scope: MailboxScope::UnifiedInbox,
            inbox_filter,
            ..ThreadListQuery::default()
        };
        let threads = self.backend.list_threads(&query);
        threads.iter().filter(|t| t.unread_count > 0).count()
    }
}

fn count_files(directory: &Path, suffix: &str) -> usize {
    std::fs::read_dir(directory)
        .expect("read directory")
        .map(|entry| entry.expect("directory entry").path())
        .map(|path| {
            if path.is_dir() {
                count_files(&path, suffix)
            } else {
                usize::from(path.to_string_lossy().ends_with(suffix))
            }
        })
        .sum()
}

#[test]
fn autosaving_keeps_one_current_copy_that_reopens_complete() {
    let mailbox = open_mailbox();
    let backend = &mailbox.backend;
    let first = mailbox.draft("Qua", "Hel");
    let saved = backend.autosave_draft(first.clone()).expect("autosave");
    for body in ["Hello", "Hello **Ann**"] {
        backend
            .autosave_draft(ComposerDraftPayload {
                subject: "Quarterly report".to_string(),
                markdown_body: body.to_string(),
                ..first.clone()
            })
            .expect("autosave again");
    }

    let blobs = mailbox.dir.path().join("blobs");
    assert_eq!(count_files(&blobs, ".eml.zst"), 1, "old versions are gone");
    let drafts = backend.list_threads(&ThreadListQuery {
        scope: MailboxScope::UnifiedDrafts,
        ..ThreadListQuery::default()
    });
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].subject, "Quarterly report");
    assert!(drafts[0].has_attachments);

    let detail = backend
        .load_thread_detail(saved.thread_id)
        .expect("draft conversation");
    assert_eq!(detail.attachments[0].filename, "보고서.pdf");
    let staged = backend
        .stage_attachment_for_preview(detail.attachments[0].id)
        .expect("Quick Look works on a draft");
    let staged_bytes = std::fs::read(staged.local_path).expect("staged file");
    assert_eq!(staged_bytes, b"%PDF report");

    let reopened = draft_from_saved_message(&detail, backend)
        .expect("readable draft")
        .expect("a draft");
    assert_eq!(reopened.markdown_body, "Hello **Ann**");
    assert_eq!(reopened.bcc, first.bcc);
    assert_eq!(reopened.attachments, first.attachments);

    let raw = backend
        .load_raw_message(saved.draft_message_id)
        .expect("exportable source");
    let parsed = parse_mime_message(&raw).expect("valid RFC 5322");
    assert_eq!(parsed.subject, "Quarterly report");
}

#[test]
fn undo_takes_back_a_draft_trash_that_was_not_sent() {
    let mailbox = open_mailbox();
    let saved = mailbox
        .backend
        .save_draft(mailbox.draft("Plan", "Hello"))
        .expect("save");
    mailbox.send_changes();
    let receipt = mailbox
        .backend
        .trash_thread(saved.thread_id)
        .expect("trash");
    assert_eq!(mailbox.threads_in(mailbox.trash), [saved.thread_id]);
    assert!(mailbox.threads_in(mailbox.drafts).is_empty());

    mailbox.backend.undo_mutation(&receipt).expect("undo");
    assert_eq!(mailbox.threads_in(mailbox.drafts), [saved.thread_id]);
    assert!(mailbox.threads_in(mailbox.trash).is_empty());
    assert_eq!(mailbox.send_changes(), [], "the server hears of neither");
}

/// Gmail refuses to add its `DRAFT` label, so a move to Drafts can never undo this.
#[test]
fn undo_of_a_sent_draft_trash_asks_the_server_to_untrash_it() {
    let mailbox = open_mailbox();
    let saved = mailbox
        .backend
        .save_draft(mailbox.draft("Plan", "Hello"))
        .expect("save");
    mailbox.send_changes();
    let receipt = mailbox
        .backend
        .trash_thread(saved.thread_id)
        .expect("trash");
    mailbox.send_changes();

    mailbox.backend.undo_mutation(&receipt).expect("undo");
    assert_eq!(
        mailbox.send_changes(),
        [OutboxOp::UntrashThreads {
            thread_ids: vec![saved.thread_id],
            restore_to_inbox: false,
        }]
    );
    assert!(mailbox.threads_in(mailbox.trash).is_empty());
}

#[test]
fn a_reply_draft_leaves_the_conversation_preview_alone() {
    let mailbox = open_mailbox();
    mailbox.deliver_unread("question", mailbox.inbox);
    let inbox = ThreadListQuery::default();
    let before = mailbox.backend.list_threads(&inbox).remove(0);
    let reply = ComposerDraftPayload {
        thread_id: Some(before.id),
        mode: ComposeMode::Reply,
        ..mailbox.draft("Re: question", "half an answer")
    };
    let saved = mailbox.backend.autosave_draft(reply).expect("autosave");
    let during = mailbox.backend.list_threads(&inbox).remove(0);
    assert_eq!(during.message_count, 2);
    assert_eq!(during.subject, before.subject);
    assert_eq!(during.snippet, before.snippet);
    assert_eq!(during.last_message_at, before.last_message_at);

    mailbox
        .backend
        .delete_draft(mailbox.account_id, saved.draft_message_id)
        .expect("discard");
    let after = mailbox.backend.list_threads(&inbox).remove(0);
    assert_eq!(after.message_count, 1);
    assert!(during.has_attachments && !after.has_attachments);
    assert_eq!(after.snippet, before.snippet);
}

#[test]
fn a_sent_message_lists_its_attachments_before_the_server_has_it() {
    let mailbox = open_mailbox();
    let backend = &mailbox.backend;
    let receipt = backend
        .enqueue_send(mailbox.draft("Report", "Attached."), None)
        .expect("queue");
    let message_id = mailbox
        .store
        .message_id_for_rfc_id(&receipt.rfc_message_id)
        .expect("query")
        .expect("the message shows right away");
    let thread_id = mailbox
        .store
        .get_message_thread_id(message_id)
        .expect("query")
        .expect("thread");
    let detail = backend.load_thread_detail(thread_id).expect("conversation");
    assert_eq!(detail.attachments.len(), 1);
}

#[test]
fn mark_all_read_covers_the_folder_and_nothing_else() {
    let mailbox = open_mailbox();
    for index in 0..3 {
        mailbox.deliver_unread(&format!("inbox-{index}"), mailbox.inbox);
    }
    mailbox.deliver_unread("archived", mailbox.archive);
    assert_eq!(mailbox.unread(InboxFilterMode::ActiveOnly), 3);
    let archived = mailbox.unread(InboxFilterMode::DoneOnly);
    assert_eq!(archived, 1);

    let receipts = mailbox
        .backend
        .mark_scope_all_read(MailboxScope::UnifiedInbox)
        .expect("mark read");
    assert_eq!(receipts.len(), 3);
    assert_eq!(mailbox.unread(InboxFilterMode::ActiveOnly), 0);
    assert_eq!(mailbox.unread(InboxFilterMode::DoneOnly), archived);

    for receipt in &receipts {
        mailbox.backend.undo_mutation(receipt).expect("undo");
    }
    assert_eq!(mailbox.unread(InboxFilterMode::ActiveOnly), 3);
}

#[test]
fn outbound_mail_and_calendar_invites_use_send_as_name_and_never_leak_account_label() {
    let mailbox = open_mailbox();
    let backend = &mailbox.backend;
    let calendar = Calendar {
        id: CalendarId::new_v7(),
        account_id: mailbox.account_id,
        remote_id_or_href: "/calendars/work/".to_string(),
        display_name: "Work Calendar".to_string(),
        color_hex: 0x3b82f6,
        timezone_iana: "Asia/Seoul".to_string(),
        is_primary: true,
        is_writable: true,
        is_visible: true,
        sync_token_or_ctag: None,
    };
    mailbox
        .store
        .apply_calendar_sync_batch(
            mailbox.account_id,
            CalendarSyncBatch {
                calendars: vec![calendar.clone()],
                ..Default::default()
            },
        )
        .expect("seed calendar");

    let updated = backend
        .update_account_identity(
            mailbox.account_id,
            "Work".to_string(),
            Some("Mingeon Kim".to_string()),
        )
        .expect("update identity");
    assert_eq!(updated.display_name, "Work");
    assert_eq!(updated.outbound_sender_name(), Some("Mingeon Kim"));

    let sent = backend
        .enqueue_send(mailbox.draft("Named send", "Hello"), None)
        .expect("enqueue named send");
    let message_id = mailbox
        .store
        .message_id_for_rfc_id(&sent.rfc_message_id)
        .expect("message id")
        .expect("stored message");
    let raw = backend.load_raw_message(message_id).expect("load raw");
    let parsed = parse_mime_message(&raw).expect("parse raw");
    assert_eq!(parsed.from.len(), 1);
    assert_eq!(parsed.from[0].name.as_deref(), Some("Mingeon Kim"));
    assert_eq!(parsed.from[0].email, "me@acme.dev");
    let raw_text = String::from_utf8(raw).expect("utf8");
    let from_line = raw_text
        .lines()
        .find(|line| line.starts_with("From:"))
        .expect("From header");
    assert!(from_line.contains("Mingeon Kim"), "{from_line}");
    assert!(!from_line.contains("Work"), "{from_line}");

    let start = Utc::now() + chrono::Duration::days(1);
    backend
        .upsert_calendar_event(CalendarEventUpsertRequest {
            account_id: mailbox.account_id,
            calendar_id: calendar.id,
            existing: None,
            scope: RecurrenceScope::EntireSeries,
            summary: "Named invite".to_string(),
            description: String::new(),
            location: None,
            conference_url: None,
            start_utc: start,
            end_utc: start + chrono::Duration::hours(1),
            is_all_day: false,
            rrule: None,
            guests: vec![EmailAddress::new(Some("Ann"), "ann@example.com")],
        })
        .expect("create event");
    let occurrences = backend.list_calendar_occurrences(
        start - chrono::Duration::hours(1),
        start + chrono::Duration::hours(2),
        true,
    );
    assert_eq!(occurrences.len(), 1);
    let org_attendee = occurrences[0]
        .attendees
        .iter()
        .find(|att| att.is_organizer)
        .expect("organizer attendee");
    assert_eq!(org_attendee.display_name.as_deref(), Some("Mingeon Kim"));

    let cleared = backend
        .update_account_identity(mailbox.account_id, "Work".to_string(), Some(String::new()))
        .expect("clear send_as_name");
    assert_eq!(cleared.display_name, "Work");
    assert_eq!(cleared.outbound_sender_name(), None);

    let bare_sent = backend
        .enqueue_send(mailbox.draft("Bare send", "Hello"), None)
        .expect("enqueue bare send");
    let bare_message_id = mailbox
        .store
        .message_id_for_rfc_id(&bare_sent.rfc_message_id)
        .expect("message id")
        .expect("stored bare message");
    let bare_raw = backend
        .load_raw_message(bare_message_id)
        .expect("load bare raw");
    let bare_parsed = parse_mime_message(&bare_raw).expect("parse bare raw");
    assert_eq!(bare_parsed.from.len(), 1);
    assert_eq!(bare_parsed.from[0].name, None);
    assert_eq!(bare_parsed.from[0].email, "me@acme.dev");
    let bare_text = String::from_utf8(bare_raw).expect("utf8");
    let bare_from = bare_text
        .lines()
        .find(|line| line.starts_with("From:"))
        .expect("From header");
    assert!(!bare_from.contains("Work"), "{bare_from}");

    let start2 = start + chrono::Duration::days(1);
    backend
        .upsert_calendar_event(CalendarEventUpsertRequest {
            account_id: mailbox.account_id,
            calendar_id: calendar.id,
            existing: None,
            scope: RecurrenceScope::EntireSeries,
            summary: "Bare invite".to_string(),
            description: String::new(),
            location: None,
            conference_url: None,
            start_utc: start2,
            end_utc: start2 + chrono::Duration::hours(1),
            is_all_day: false,
            rrule: None,
            guests: vec![EmailAddress::new(Some("Ann"), "ann@example.com")],
        })
        .expect("create bare event");
    let bare_occurrences = backend.list_calendar_occurrences(
        start2 - chrono::Duration::hours(1),
        start2 + chrono::Duration::hours(2),
        true,
    );
    assert_eq!(bare_occurrences.len(), 1);
    let bare_org = bare_occurrences[0]
        .attendees
        .iter()
        .find(|att| att.is_organizer)
        .expect("organizer attendee");
    assert_eq!(bare_org.display_name, None);
}

#[test]
fn html_signature_message_persists_multipart_alternative_and_renders_in_reader() {
    let mailbox = open_mailbox();
    let backend = &mailbox.backend;
    let mut draft = mailbox.draft("With HTML sig", "Hello team,");
    draft.attachments.clear();
    draft.signature_html = Some(
        "<table><tr><td><strong>Mingeon Kim</strong><br><a href=\"https://example.com\">Acme</a></td></tr></table>"
            .to_string(),
    );

    let receipt = backend.enqueue_send(draft, None).expect("enqueue send");
    let message_id = mailbox
        .store
        .message_id_for_rfc_id(&receipt.rfc_message_id)
        .expect("query")
        .expect("sent message");
    let thread_id = mailbox
        .store
        .get_message_thread_id(message_id)
        .expect("query")
        .expect("thread");

    let raw = backend.load_raw_message(message_id).expect("raw eml");
    let parsed = parse_mime_message(&raw).expect("parse eml");
    assert!(
        parsed
            .text_plain
            .as_deref()
            .is_some_and(|p| p.contains("Hello team,")
                && p.contains("Mingeon Kim")
                && !p.contains("<table"))
    );
    assert!(
        parsed
            .text_html
            .as_deref()
            .is_some_and(|h| h.contains("pigeon-signature")
                && h.contains("<table")
                && h.contains("https://example.com"))
    );

    let detail = backend
        .load_thread_detail(thread_id)
        .expect("thread detail");
    let msg_detail = detail
        .messages
        .iter()
        .find(|m| m.message.id == message_id)
        .expect("message detail");
    assert!(
        msg_detail
            .ast
            .blocks
            .iter()
            .any(|block| matches!(block, pigeon_core::email_ast::EmailBlock::Signature { .. })),
        "sent HTML signature renders as a signature block in Reader"
    );
    let original_html = backend
        .load_original_html(message_id)
        .expect("original html available for sent message");
    assert!(original_html.contains("pigeon-signature"));
    assert!(original_html.contains("https://example.com"));
}

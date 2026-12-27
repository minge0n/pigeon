use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, AttachmentId, AttachmentMeta, BodyCacheState,
    CalendarCapabilities, Collection, CollectionId, CollectionKind, EmailAddress, Message,
    MessageId, ProviderCapabilities, ProviderKind, SystemRole, ThreadId,
};
use pigeon_store::{
    DraftSaveRequest, IngestMessage, MailSyncBatch, MemoryCredentialVault, PimStore, SearchOrder,
    StoreConfig, parse_search_query,
};
use rusqlite::Connection;
use tempfile::TempDir;

struct Mail<'a> {
    subject: &'a str,
    body: &'a str,
    folder: &'a str,
    sent_at: DateTime<Utc>,
    thread: Option<ThreadId>,
}

impl Default for Mail<'_> {
    fn default() -> Self {
        Self {
            subject: "",
            body: "",
            folder: "INBOX",
            sent_at: at(1_700_000_000),
            thread: None,
        }
    }
}

struct Mailbox {
    dir: TempDir,
    store: PimStore,
    account_id: AccountId,
}

const FOLDERS: [(&str, Option<SystemRole>); 7] = [
    ("INBOX", Some(SystemRole::Inbox)),
    ("Archive", Some(SystemRole::Archive)),
    ("Sent", Some(SystemRole::Sent)),
    ("Drafts", Some(SystemRole::Drafts)),
    ("Junk", Some(SystemRole::Spam)),
    ("Deleted", Some(SystemRole::Trash)),
    ("Work/영수증 2026", None),
];

fn at(seconds: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(seconds, 0).unwrap()
}

fn open_store(dir: &TempDir) -> PimStore {
    let config = StoreConfig::new(dir.path().join("pim.sqlite"), dir.path().join("blobs"));
    PimStore::open(config, Arc::new(MemoryCredentialVault::new())).expect("open store")
}

impl Mailbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = open_store(&dir);
        let account_id = AccountId::new_v7();
        store
            .upsert_account(&Account {
                id: account_id,
                provider: ProviderKind::ImapSmtpCalDav,
                primary_email: "me@example.com".to_string(),
                display_name: "Me".to_string(),
                accent_color_hex: 0x0078D4,
                mail_sync_cursor: Default::default(),
                mail_capabilities: ProviderCapabilities::imap_smtp_default(),
                cal_capabilities: CalendarCapabilities::caldav_default(),
                settings: AccountSettings::default(),
                created_at: at(1_700_000_000),
            })
            .expect("account");
        for (path, system_role) in FOLDERS {
            store
                .upsert_collection(&Collection {
                    id: CollectionId::new_v7(),
                    account_id,
                    remote_id: path.to_string(),
                    display_name: path.rsplit('/').next().unwrap_or(path).to_string(),
                    kind: CollectionKind::ImapFolder,
                    system_role,
                    unread_threads: 0,
                    total_threads: 0,
                    imap_uid_validity: None,
                    imap_uid_next: None,
                    imap_highest_modseq: None,
                    imap_min_synced_uid: None,
                    path: Default::default(),
                })
                .expect("folder");
        }
        Self {
            dir,
            store,
            account_id,
        }
    }

    fn ingest_message(&self, mail: &Mail<'_>) -> IngestMessage {
        let id = MessageId::new_v7();
        let folder = self
            .store
            .list_collections(self.account_id)
            .expect("folders")
            .into_iter()
            .find(|folder| folder.remote_id == mail.folder)
            .expect("known folder");
        IngestMessage {
            message: Message {
                id,
                thread_id: mail.thread.unwrap_or_else(ThreadId::new_v7),
                account_id: self.account_id,
                remote_id: id.to_string(),
                rfc_message_id: Some(format!("<{id}@example.com>")),
                header_fingerprint: id.to_string(),
                orphaned_at: None,
                in_reply_to: None,
                references: Vec::new(),
                from: vec![EmailAddress::new(Some("Bob"), "bob@example.com")],
                to: vec![EmailAddress::new(None::<&str>, "me@example.com")],
                cc: Vec::new(),
                bcc: Vec::new(),
                reply_to: Vec::new(),
                subject: mail.subject.to_string(),
                novel_snippet: String::new(),
                plain_search_text: mail.body.to_string(),
                sent_at: mail.sent_at,
                received_at: mail.sent_at,
                is_unread: false,
                is_starred: false,
                is_draft: false,
                is_optimistic_send: false,
                body_cache_state: BodyCacheState::BodyCached,
                sanitized_html_relpath: None,
                quoted_html_relpath: None,
                raw_eml_relpath: None,
            },
            remote_thread_id: None,
            collection_ids: vec![(folder.id, None)],
            attachments: Vec::new(),
            invite_links: Vec::new(),
        }
    }

    fn ingest(&self, message: IngestMessage) -> ThreadId {
        let batch = MailSyncBatch {
            upserted_messages: vec![message],
            ..Default::default()
        };
        self.store
            .apply_mail_sync_batch(self.account_id, batch)
            .expect("ingest")[0]
    }

    fn receive(&self, mail: Mail<'_>) -> ThreadId {
        self.ingest(self.ingest_message(&mail))
    }

    fn receive_body(&self, body: &str) -> ThreadId {
        self.receive(Mail {
            body,
            ..Mail::default()
        })
    }

    fn search(&self, input: &str) -> Vec<ThreadId> {
        self.search_by(input, SearchOrder::Newest)
    }

    fn search_by(&self, input: &str, order: SearchOrder) -> Vec<ThreadId> {
        let mut query = parse_search_query(input);
        query.order = order;
        self.store
            .search_threads(&query, 50)
            .unwrap_or_else(|err| panic!("search {input:?}: {err}"))
            .into_iter()
            .map(|thread| thread.id)
            .collect()
    }

    #[track_caller]
    fn assert_finds(&self, input: &str, expected: &[ThreadId]) {
        let mut found = self.search(input);
        let mut expected = expected.to_vec();
        found.sort();
        expected.sort();
        assert_eq!(found, expected, "search for {input:?}");
    }
}

#[test]
fn a_term_finds_words_that_start_with_it() {
    let mailbox = Mailbox::new();
    let plan = mailbox.receive_body("The new architecture is ready for the meeting");
    let review = mailbox.receive_body("Please review the running costs");

    for typed in ["archit", "archit*", "ARCHIT", "architecture"] {
        mailbox.assert_finds(typed, &[plan]);
    }
    // The stemmed index holds "meet" and "run", which these are not prefixes of.
    mailbox.assert_finds("meetin", &[plan]);
    mailbox.assert_finds("runni", &[review]);
    mailbox.assert_finds("reviewing", &[review]);
    mailbox.assert_finds("archit meet", &[plan]);
    mailbox.assert_finds("archit review", &[]);
    mailbox.assert_finds("chitecture", &[]);
}

#[test]
fn a_hangul_term_matches_inside_words_with_particles() {
    let mailbox = Mailbox::new();
    let minutes = mailbox.receive_body("주간회의록을 공유합니다");
    let quote = mailbox.receive_body("수정된 견적서를 첨부합니다. 프로젝트에서 사용");
    let budget = mailbox.receive_body("내년예산안 2026년3분기까지");
    let split = mailbox.receive_body("회의 록을 따로 적음");

    mailbox.assert_finds("회의록", &[minutes]);
    mailbox.assert_finds("견적서", &[quote]);
    mailbox.assert_finds("프로젝트", &[quote]);
    mailbox.assert_finds("예산", &[budget]);
    mailbox.assert_finds("3분기", &[budget]);
    mailbox.assert_finds("을", &[minutes, split]);
    mailbox.assert_finds("회의", &[minutes, split]);
    mailbox.assert_finds("견적서 프로젝트", &[quote]);
    mailbox.assert_finds("견적서 회의록", &[]);
    mailbox.assert_finds("회록", &[]);
}

#[test]
fn hangul_from_a_mac_file_name_matches_typed_hangul() {
    let mailbox = Mailbox::new();
    let mut message = mailbox.ingest_message(&Mail::default());
    let decomposed = "\u{1112}\u{116C}\u{110B}\u{1174}\u{1105}\u{1169}\u{11A8}-final.pdf";
    message.attachments.push(AttachmentMeta {
        id: AttachmentId::new_v7(),
        message_id: message.message.id,
        thread_id: message.message.thread_id,
        remote_part_id: "2".to_string(),
        filename: decomposed.to_string(),
        mime_type: "application/pdf".to_string(),
        byte_size: 1,
        content_id: None,
        is_inline: false,
        is_calendar_invite: false,
        sha256_hex: None,
        local_cache_relpath: None,
    });
    let thread = mailbox.ingest(message);

    mailbox.assert_finds("회의록", &[thread]);
    mailbox.assert_finds("회의록-fin", &[thread]);
    mailbox.assert_finds(decomposed, &[thread]);
    mailbox.assert_finds("회의록-draft", &[]);
}

#[test]
fn a_quoted_phrase_matches_whole_words_in_order() {
    let mailbox = Mailbox::new();
    let exact = mailbox.receive_body("the meeting notes, 회의록 공유");
    let inflected = mailbox.receive_body("the meeting noted; notes on the meeting, 회의록을 공유");

    mailbox.assert_finds("meeting notes", &[exact, inflected]);
    mailbox.assert_finds("\"meeting notes\"", &[exact]);
    mailbox.assert_finds("\"회의록\"", &[exact]);
    mailbox.assert_finds("\"meeting not\"", &[]);
    // The closing quote is not typed yet.
    mailbox.assert_finds("\"meeting not", &[exact, inflected]);
}

#[test]
fn punctuation_in_a_search_is_text_and_never_fts5_syntax() {
    let mailbox = Mailbox::new();
    let address = mailbox.receive_body("write to a-b@example.org");
    let language = mailbox.receive_body("ported from c++ to rust");
    let quote = mailbox.receive_body("the foo fighters");
    let alternatives = mailbox.receive_body("choose alpha");

    mailbox.assert_finds("a-b@example.org", &[address]);
    mailbox.assert_finds("a-b@exam", &[address]);
    mailbox.assert_finds("b-a@example.org", &[]);
    // A finished word is no prefix: "choose" does not match "c++".
    mailbox.assert_finds("c++", &[language]);
    mailbox.assert_finds("\"foo", &[quote]);
    mailbox.assert_finds("foo\"", &[quote]);
    mailbox.assert_finds("(foo", &[quote]);
    mailbox.assert_finds("foo\0", &[quote]);
    mailbox.assert_finds("alpha OR foo", &[]);
    mailbox.assert_finds("alpha\" OR \"foo", &[]);
    mailbox.assert_finds("alpha NOT foo", &[]);
    mailbox.assert_finds("NEAR(alpha foo)", &[]);
    mailbox.assert_finds("plain_search_text:alpha", &[]);
    mailbox.assert_finds("foo -", &[quote]);
    mailbox.assert_finds("alpha)", &[alternatives]);
    for nothing in ["\"", "*", "()", "^", "-", "\0", "subject:*", "{}:"] {
        mailbox.search(nothing);
    }
    mailbox.assert_finds("++", &[]);

    let pasted = "foo ".repeat(5_000);
    mailbox.assert_finds(&pasted, &[quote]);
}

#[test]
fn wildcards_of_like_are_plain_text_in_an_address() {
    let mailbox = Mailbox::new();
    let mut message = mailbox.ingest_message(&Mail::default());
    message.message.from = vec![EmailAddress::new(None::<&str>, "a_b@example.com")];
    let underscore = mailbox.ingest(message);
    let mut message = mailbox.ingest_message(&Mail::default());
    message.message.from = vec![EmailAddress::new(None::<&str>, "axb@example.com")];
    mailbox.ingest(message);

    mailbox.assert_finds("from:a_b@", &[underscore]);
    mailbox.assert_finds("from:%", &[]);
}

#[test]
fn subject_dates_and_folder_narrow_a_search_together() {
    let mailbox = Mailbox::new();
    let local_midnight = |day| {
        Local
            .with_ymd_and_hms(2026, 3, day, 0, 0, 0)
            .unwrap()
            .with_timezone(&Utc)
    };
    let report = |folder, subject, body, sent_at| {
        mailbox.receive(Mail {
            subject,
            body,
            folder,
            sent_at,
            ..Mail::default()
        })
    };
    let second = Duration::from_secs(1);
    let early = report(
        "INBOX",
        "분기보고서를 공유",
        "budget",
        local_midnight(10) - second,
    );
    let first = report("INBOX", "분기보고서를 공유", "budget", local_midnight(10));
    let last = report(
        "INBOX",
        "Weekly report",
        "보고서 budget",
        local_midnight(12) - second,
    );
    let late = report("Archive", "분기보고서를 공유", "budget", local_midnight(12));

    mailbox.assert_finds("subject:보고서", &[early, first, late]);
    mailbox.assert_finds("subject:week", &[last]);
    mailbox.assert_finds("subject:\"weekly report\"", &[last]);
    mailbox.assert_finds("subject:\"weekly rep\"", &[]);
    mailbox.assert_finds("subject:budget", &[]);
    mailbox.assert_finds("after:2026-03-10", &[first, last, late]);
    mailbox.assert_finds("before:2026-03-12", &[early, first, last]);
    mailbox.assert_finds("before:2026-03-12 before:2026-03-10", &[early]);
    mailbox.assert_finds(
        "budget subject:보고서 after:2026-03-10 before:2026-03-13 in:inbox",
        &[first],
    );
    mailbox.assert_finds("budget subject:보고서 in:archive", &[late]);
    mailbox.assert_finds("before:yesterday", &[]);
}

#[test]
fn in_lists_what_the_folder_shows() {
    let mailbox = Mailbox::new();
    let file = |folder| {
        mailbox.receive(Mail {
            folder,
            body: "invoice",
            ..Mail::default()
        })
    };
    let inbox = file("INBOX");
    let archive = file("Archive");
    let sent = file("Sent");
    let draft = file("Drafts");
    let spam = file("Junk");
    let trash = file("Deleted");
    let receipts = file("Work/영수증 2026");
    let snoozed = file("INBOX");
    mailbox
        .store
        .snooze_thread(
            mailbox.account_id,
            snoozed,
            Utc::now() + Duration::from_secs(3_600),
            Vec::new(),
            Utc::now(),
        )
        .expect("snooze");

    mailbox.assert_finds("in:inbox invoice", &[inbox]);
    mailbox.assert_finds("in:archive invoice", &[archive, receipts]);
    mailbox.assert_finds("in:done", &[archive, receipts]);
    mailbox.assert_finds("in:sent", &[sent]);
    mailbox.assert_finds("in:drafts", &[draft]);
    mailbox.assert_finds("in:spam", &[spam]);
    mailbox.assert_finds("in:trash", &[trash]);
    mailbox.assert_finds("in:snoozed", &[snoozed]);
    mailbox.assert_finds("in:\"영수증 2026\" invoice", &[receipts]);
    mailbox.assert_finds("in:\"work/영수증 2026\"", &[receipts]);
    mailbox.assert_finds("in:nowhere invoice", &[]);
    mailbox.assert_finds(
        "in:all invoice",
        &[inbox, archive, sent, draft, spam, trash, receipts, snoozed],
    );
}

#[test]
fn results_sort_by_date_or_relevance_with_the_thread_id_breaking_ties() {
    let mailbox = Mailbox::new();
    let filler = "unrelated words about lunch and the weather today ".repeat(20);
    let passing_mention = format!("{filler} budget");
    let send = |body: &str, seconds| {
        mailbox.receive(Mail {
            body,
            sent_at: at(seconds),
            ..Mail::default()
        })
    };
    let relevant = send("budget budget budget", 1_700_000_000);
    let mut tied = [
        send(&passing_mention, 1_700_000_100),
        send(&passing_mention, 1_700_000_100),
        send(&passing_mention, 1_700_000_100),
    ];
    let newest = send(&passing_mention, 1_700_000_200);
    tied.sort_by(|a, b| b.cmp(a));

    let by_date = [newest, tied[0], tied[1], tied[2], relevant];
    let by_relevance = [relevant, newest, tied[0], tied[1], tied[2]];
    assert_eq!(mailbox.search("budget"), by_date);
    assert_eq!(
        mailbox.search_by("budget", SearchOrder::Relevance),
        by_relevance
    );
    assert_eq!(
        mailbox.search_by("budget weather", SearchOrder::Relevance),
        by_relevance[1..],
        "every term must match"
    );
    assert_eq!(
        mailbox.search_by("in:inbox", SearchOrder::Relevance),
        by_date
    );
}

#[test]
fn a_thread_with_many_matching_messages_takes_one_place() {
    let mailbox = Mailbox::new();
    let older = mailbox.receive_body("budget");
    let thread = ThreadId::new_v7();
    for minute in 1..=12 {
        let mail = Mail {
            subject: "Long thread",
            body: "budget",
            sent_at: at(1_700_000_000 + minute * 60),
            thread: Some(thread),
            ..Mail::default()
        };
        let mut message = mailbox.ingest_message(&mail);
        message.remote_thread_id = Some("long".to_string());
        mailbox.ingest(message);
    }

    let query = parse_search_query("budget");
    let found = mailbox.store.search_threads(&query, 2).expect("search");
    let ids: Vec<ThreadId> = found.iter().map(|thread| thread.id).collect();
    assert_eq!(ids, [thread, older]);
}

#[test]
fn a_saved_draft_and_a_header_refresh_stay_searchable() {
    let mailbox = Mailbox::new();
    let draft = mailbox
        .store
        .save_draft(DraftSaveRequest {
            account_id: mailbox.account_id,
            draft_message_id: None,
            thread_id: None,
            remote_draft_id: None,
            from: EmailAddress::new(None::<&str>, "me@example.com"),
            to: vec![EmailAddress::new(Some("김민수"), "minsu@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "출장보고서를 보냅니다".to_string(),
            snippet: "architecture".to_string(),
            raw_eml_relpath: String::new(),
            now: at(1_700_000_000),
        })
        .expect("save draft");
    mailbox.assert_finds("보고서 archit 민수", &[draft.thread_id]);

    let message = mailbox.ingest_message(&Mail {
        body: "주간회의록을 공유",
        ..Mail::default()
    });
    let mut refreshed = message.clone();
    refreshed.message.plain_search_text = String::new();
    let thread = mailbox.ingest(message);
    mailbox.ingest(refreshed);
    mailbox.assert_finds("회의록", &[thread]);
}

#[test]
fn mail_stored_by_the_previous_version_becomes_searchable_after_the_upgrade() {
    let mut mailbox = Mailbox::new();
    let threads: Vec<ThreadId> = (0..40)
        .map(|_| mailbox.receive_body("주간회의록을 공유, new architecture"))
        .collect();
    mailbox.store.shutdown().expect("shut down");
    let conn = Connection::open(mailbox.dir.path().join("pim.sqlite")).expect("open file");
    conn.execute_batch(
        "DROP TABLE invite_states;
         DROP TABLE message_words_fts;
         DROP INDEX idx_threads_newest;
         DROP TRIGGER trg_messages_fts_del;
         CREATE TRIGGER trg_messages_fts_del AFTER DELETE ON messages BEGIN
             DELETE FROM messages_fts WHERE rowid = OLD.rowid;
         END;
         PRAGMA user_version = 3;",
    )
    .expect("restore the v3 schema");
    drop(conn);

    mailbox.store = open_store(&mailbox.dir);

    let deadline = Instant::now() + Duration::from_secs(30);
    while mailbox.search("회의록").len() < threads.len() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    mailbox.assert_finds("회의록", &threads);
    mailbox.assert_finds("archit", &threads);

    mailbox
        .store
        .delete_account(mailbox.account_id)
        .expect("delete account");
    let indexed: i64 = mailbox
        .store
        .read_pool()
        .with_conn(|conn| {
            let sql = "SELECT COUNT(*) FROM message_words_fts";
            Ok(conn.query_row(sql, [], |r| r.get(0))?)
        })
        .expect("count");
    assert_eq!(indexed, 0, "deleted mail leaves the index");
}

#[test]
fn operators_parse_and_anything_else_stays_text() {
    let query = parse_search_query(
        "SUBJECT:\"weekly report\" before:2026-3-5 after:2026-02-01 re:invoice meeting: \"in:sent\" has: archit*",
    );
    assert_eq!(query.subject, ["weekly report"]);
    assert_eq!(query.before, NaiveDate::from_ymd_opt(2026, 3, 5));
    assert_eq!(query.after, NaiveDate::from_ymd_opt(2026, 2, 1));
    assert!(query.folders.is_empty());
    assert_eq!(
        query.free_text_terms,
        ["re:invoice", "meeting:", "in:sent", "archit"]
    );
}

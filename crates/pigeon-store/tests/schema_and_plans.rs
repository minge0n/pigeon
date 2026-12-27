use std::collections::BTreeSet;

use pigeon_core::model::{ImapFolderCursor, SyncCursor};
use pigeon_store::schema::{
    CANONICAL_DDL, SCHEMA_VERSION, configure_reader_connection, configure_writer_connection,
    migrate, schema_version_on_disk,
};
use rusqlite::{Connection, OpenFlags};
use tempfile::tempdir;

/// The tables as v1 and v2 created them.
const SCHEMA_V2: &str = include_str!("fixtures/schema_v2.sql");

fn open_old_schema(version: i32) -> Connection {
    let conn = Connection::open_in_memory().expect("open db");
    configure_writer_connection(&conn).expect("configure writer pragmas");
    conn.execute_batch(SCHEMA_V2).expect("old schema");
    conn.pragma_update(None, "user_version", version)
        .expect("mark the version");
    conn
}

#[test]
fn upgrading_from_v2_keeps_known_uids_and_resyncs_from_the_lowest_one() {
    let mut conn = open_old_schema(2);
    let cursor = SyncCursor::Imap {
        folders: [(
            "INBOX".to_string(),
            ImapFolderCursor {
                uid_validity: 77,
                uid_next: 31,
                highest_modseq: Some(900),
                min_synced_uid: Some(30),
            },
        )]
        .into(),
    };
    conn.execute(
        "INSERT INTO accounts (id, provider, primary_email, display_name, accent_color_hex,
             mail_sync_cursor_json, mail_capabilities_json, cal_capabilities_json,
             settings_json, created_at_ms)
         VALUES ('acc', 'imap_smtp_caldav', 'me@x.co', 'Me', 1, ?1, '{}', '{}', '{}', 1000)",
        [serde_json::to_string(&cursor).expect("cursor json")],
    )
    .expect("insert account");
    conn.execute_batch(
        "INSERT INTO collections (id, account_id, remote_id, display_name, kind, system_role) VALUES
             ('inbox', 'acc', 'INBOX', 'Inbox', 'imap_folder', 'inbox'),
             ('archive', 'acc', 'Archive', 'Archive', 'imap_folder', 'archive'),
             ('drafts', 'acc', 'Drafts', 'Drafts', 'imap_folder', 'drafts');
         INSERT INTO threads (id, account_id, subject, normalized_subject, snippet,
             participants_json, last_message_at_ms)
         VALUES ('t', 'acc', 's', 's', '', '[]', 1);",
    )
    .expect("insert folders and a thread");
    for (id, remote_id, folder, uid) in [
        ("unread", "INBOX:12", "inbox", Some(12)),
        ("newest", "INBOX:30", "inbox", Some(30)),
        // v2 gave the last COPYUID of a move to every message of the thread.
        ("moved-1", "INBOX:4", "archive", Some(9)),
        ("moved-2", "INBOX:5", "archive", Some(9)),
        ("draft", "Drafts:3", "drafts", None),
    ] {
        conn.execute(
            "INSERT INTO messages (id, thread_id, account_id, remote_id, header_fingerprint,
                 from_addr_json, to_addrs_json, cc_addrs_json, subject, novel_snippet,
                 sent_at_ms, received_at_ms, is_unread)
             VALUES (?1, 't', 'acc', ?2, ?1, '[]', '[]', '[]', 's', '', 1, 1, ?1 = 'unread')",
            [id, remote_id],
        )
        .expect("insert message");
        conn.execute(
            "INSERT INTO message_collections (message_id, collection_id, imap_uid)
             VALUES (?1, ?2, ?3)",
            rusqlite::params![id, folder, uid],
        )
        .expect("insert membership");
    }

    assert_eq!(migrate(&mut conn).expect("migrate"), SCHEMA_VERSION);

    let copies: Vec<(String, i64, String, bool)> = conn
        .prepare(
            "SELECT collection_id, imap_uid, message_id, is_unread FROM message_copies
             ORDER BY collection_id, imap_uid",
        )
        .expect("prepare")
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    let copy = |folder: &str, uid, message: &str, is_unread| {
        (folder.to_string(), uid, message.to_string(), is_unread)
    };
    assert_eq!(
        copies,
        [
            copy("drafts", 3, "draft", false),
            copy("inbox", 12, "unread", true),
            copy("inbox", 30, "newest", false),
        ]
    );
    let cursor_json: String = conn
        .query_row("SELECT mail_sync_cursor_json FROM accounts", [], |r| {
            r.get(0)
        })
        .expect("cursor");
    let SyncCursor::Imap { folders } = serde_json::from_str(&cursor_json).expect("parse cursor")
    else {
        panic!("the cursor is kept");
    };
    assert_eq!(folders["INBOX"].min_synced_uid, Some(12));
    assert_eq!(folders["INBOX"].highest_modseq, None);
    let filed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM message_collections WHERE collection_id = 'archive'",
            [],
            |r| r.get(0),
        )
        .expect("count");
    assert_eq!(filed, 2, "messages stay in the folders they showed in");
}

#[test]
fn upgrading_to_v5_reads_where_each_invitation_stands_from_the_mail_here() {
    let mut conn = open_old_schema(2);
    conn.execute_batch(
        "INSERT INTO accounts (id, provider, primary_email, display_name, accent_color_hex,
             mail_sync_cursor_json, mail_capabilities_json, cal_capabilities_json,
             settings_json, created_at_ms)
         VALUES ('acc', 'imap_smtp_caldav', 'me@x.co', 'Me', 1, '{}', '{}', '{}', '{}', 1000);
         INSERT INTO threads (id, account_id, subject, normalized_subject, snippet,
             participants_json, last_message_at_ms)
         VALUES ('t', 'acc', 's', 's', '', '[]', 1);",
    )
    .expect("insert account and thread");
    for (id, method, uid, sequence) in [
        ("m1", "REQUEST", "moved", 0),
        ("m2", "REQUEST", "moved", 2),
        ("m3", "REQUEST", "off", 1),
        ("m4", "CANCEL", "off", 1),
        ("m5", "REPLY", "mine", 7),
    ] {
        conn.execute(
            "INSERT INTO messages (id, thread_id, account_id, remote_id, header_fingerprint,
                 from_addr_json, to_addrs_json, cc_addrs_json, subject, novel_snippet,
                 sent_at_ms, received_at_ms)
             VALUES (?1, 't', 'acc', ?1, ?1, '[]', '[]', '[]', 's', '', 1, 1)",
            [id],
        )
        .expect("insert message");
        conn.execute(
            "INSERT INTO invite_links (message_id, thread_id, account_id, itip_method, ical_uid,
                 sequence, snapshot_start_ms, snapshot_end_ms, snapshot_summary,
                 raw_invite_ics_relpath)
             VALUES (?1, 't', 'acc', ?2, ?3, ?4, 1, 2, 's', 'x.ics')",
            rusqlite::params![id, method, uid, sequence],
        )
        .expect("insert invitation");
    }

    assert_eq!(migrate(&mut conn).expect("migrate"), SCHEMA_VERSION);
    let states: Vec<(String, i64, bool)> = conn
        .prepare("SELECT ical_uid, sequence, is_cancelled FROM invite_states ORDER BY ical_uid")
        .expect("prepare")
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    assert_eq!(
        states,
        [
            ("moved".to_string(), 2, false),
            ("off".to_string(), 1, true)
        ]
    );
}

#[test]
fn upgrading_from_v1_removes_google_accounts_and_keeps_imap_accounts() {
    let mut conn = open_old_schema(1);
    for (id, provider) in [("acc-google", "google"), ("acc-imap", "imap_smtp_caldav")] {
        conn.execute(
            "INSERT INTO accounts (id, provider, primary_email, display_name, accent_color_hex,
                 mail_sync_cursor_json, mail_capabilities_json, cal_capabilities_json,
                 settings_json, created_at_ms)
             VALUES (?1, ?2, ?1, 'User', 1, '{}', '{}', '{}', '{}', 1000)",
            [id, provider],
        )
        .expect("insert account");
        conn.execute(
            "INSERT INTO collections (id, account_id, remote_id, display_name, kind)
             VALUES ('col-' || ?1, ?1, 'INBOX', 'Inbox', 'imap_folder')",
            [id],
        )
        .expect("insert collection");
    }

    assert_eq!(migrate(&mut conn).expect("migrate"), SCHEMA_VERSION);

    let remaining = |sql: &str| -> Vec<String> {
        conn.prepare(sql)
            .expect("prepare")
            .query_map([], |r| r.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    };
    assert_eq!(remaining("SELECT id FROM accounts"), ["acc-imap"]);
    assert_eq!(remaining("SELECT id FROM collections"), ["col-acc-imap"]);
}

#[test]
fn migrates_exact_21_tables_33_indexes_and_1_trigger() {
    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("pim.sqlite");

    let mut writer = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .expect("open writer");
    configure_writer_connection(&writer).expect("configure writer pragmas");

    let version = migrate(&mut writer).expect("initial migrate");
    assert_eq!(version, SCHEMA_VERSION);
    assert_eq!(
        migrate(&mut writer).expect("idempotent migrate"),
        SCHEMA_VERSION
    );

    let journal_mode: String = writer
        .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
        .expect("journal_mode");
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

    let foreign_keys: i64 = writer
        .query_row("PRAGMA foreign_keys;", [], |r| r.get(0))
        .expect("foreign_keys");
    assert_eq!(foreign_keys, 1);

    let wal_autocheckpoint: i64 = writer
        .query_row("PRAGMA wal_autocheckpoint;", [], |r| r.get(0))
        .expect("wal_autocheckpoint");
    assert_eq!(wal_autocheckpoint, 0);

    let tables: BTreeSet<String> = {
        let mut stmt = writer
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table'
                   AND name NOT LIKE 'sqlite_%'
                   AND name NOT LIKE 'messages_fts_%'
                   AND name NOT LIKE 'message_words_fts_%'",
            )
            .expect("query tables");
        stmt.query_map([], |r| r.get(0))
            .expect("map tables")
            .collect::<Result<_, _>>()
            .expect("collect tables")
    };

    let expected_tables: BTreeSet<String> = [
        "accounts",
        "collections",
        "threads",
        "messages",
        "message_collections",
        "message_copies",
        "thread_references",
        "attachments",
        "messages_fts",
        "message_words_fts",
        "outbox_mutations",
        "snooze_entries",
        "calendars",
        "calendar_events",
        "calendar_occurrences",
        "event_attendees",
        "invite_links",
        "invite_states",
        "calendar_outbox",
        "sender_preferences",
        "contacts_frecency",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(tables, expected_tables);
    assert_eq!(tables.len(), 21);

    let indexes: BTreeSet<String> = {
        let mut stmt = writer
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'index' AND sql IS NOT NULL",
            )
            .expect("query indexes");
        stmt.query_map([], |r| r.get(0))
            .expect("map indexes")
            .collect::<Result<_, _>>()
            .expect("collect indexes")
    };
    assert_eq!(
        indexes.len(),
        33,
        "expected 33 explicit indexes, got: {indexes:?}"
    );

    let triggers: Vec<String> = {
        let mut stmt = writer
            .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger'")
            .expect("query triggers");
        stmt.query_map([], |r| r.get(0))
            .expect("map triggers")
            .collect::<Result<_, _>>()
            .expect("collect triggers")
    };
    assert_eq!(triggers, vec!["trg_messages_fts_del".to_string()]);
    assert!(CANONICAL_DDL.contains("contentless_delete = 1"));

    let reader = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .expect("open reader");
    configure_reader_connection(&reader).expect("configure reader pragmas");
    let query_only: i64 = reader
        .query_row("PRAGMA query_only;", [], |r| r.get(0))
        .expect("query_only");
    assert_eq!(query_only, 1);
}

#[test]
fn rejects_unsupported_future_schema_version() {
    let mut conn = Connection::open_in_memory().expect("open in-memory");
    conn.execute_batch("PRAGMA user_version = 999;")
        .expect("set future version");
    let err = migrate(&mut conn).expect_err("must reject newer schema");
    assert!(err.to_string().contains("999"));
}

#[test]
fn the_schema_version_on_disk_includes_a_migration_that_is_still_in_the_wal() {
    let folder = tempdir().expect("folder");
    let database = folder.path().join("pim.sqlite3");
    let mut app = Connection::open(&database).expect("open database");
    configure_writer_connection(&app).expect("configure writer pragmas");
    migrate(&mut app).expect("migrate");
    assert_eq!(
        schema_version_on_disk(&database).expect("read"),
        SCHEMA_VERSION
    );

    app.pragma_update(None, "user_version", 999)
        .expect("migration by a newer build");
    assert_eq!(schema_version_on_disk(&database).expect("read"), 999);

    schema_version_on_disk(&folder.path().join("missing")).expect_err("no database");
}

#[test]
fn dual_partial_unique_indexes_prevent_duplicate_master_and_allow_distinct_exceptions() {
    let mut conn = Connection::open_in_memory().expect("open");
    configure_writer_connection(&conn).expect("pragmas");
    migrate(&mut conn).expect("migrate");

    conn.execute(
        "INSERT INTO accounts (id, provider, primary_email, display_name, accent_color_hex, mail_sync_cursor_json, mail_capabilities_json, cal_capabilities_json, settings_json, created_at_ms)
         VALUES ('acc-1', 'imap_smtp_caldav', 'u@example.com', 'User', 1, '{}', '{}', '{}', '{}', 1000)",
        [],
    )
    .expect("insert account");
    conn.execute(
        "INSERT INTO calendars (id, account_id, remote_id_or_href, display_name, color_hex, timezone_iana)
         VALUES ('cal-1', 'acc-1', 'primary', 'Primary', 1, 'Asia/Seoul')",
        [],
    )
    .expect("insert calendar");

    conn.execute(
        "INSERT INTO calendar_events (id, calendar_id, account_id, remote_id_or_href, ical_uid, recurrence_id_ms, summary, start_ms, end_ms, timezone_iana)
         VALUES ('ev-master-1', 'cal-1', 'acc-1', 'r-1', 'uid-series', NULL, 'Standup', 1000, 2000, 'Asia/Seoul')",
        [],
    )
    .expect("insert master");

    let dup_master = conn.execute(
        "INSERT INTO calendar_events (id, calendar_id, account_id, remote_id_or_href, ical_uid, recurrence_id_ms, summary, start_ms, end_ms, timezone_iana)
         VALUES ('ev-master-2', 'cal-1', 'acc-1', 'r-2', 'uid-series', NULL, 'Standup Dup', 1000, 2000, 'Asia/Seoul')",
        [],
    );
    assert!(
        dup_master.is_err(),
        "duplicate NULL recurrence_id_ms master must fail"
    );

    conn.execute(
        "INSERT INTO calendar_events (id, calendar_id, account_id, remote_id_or_href, ical_uid, recurrence_id_ms, summary, start_ms, end_ms, timezone_iana)
         VALUES ('ev-exc-1', 'cal-1', 'acc-1', 'r-3', 'uid-series', 86400000, 'Standup Moved', 86401000, 86402000, 'Asia/Seoul')",
        [],
    )
    .expect("insert exception");

    let dup_exc = conn.execute(
        "INSERT INTO calendar_events (id, calendar_id, account_id, remote_id_or_href, ical_uid, recurrence_id_ms, summary, start_ms, end_ms, timezone_iana)
         VALUES ('ev-exc-2', 'cal-1', 'acc-1', 'r-4', 'uid-series', 86400000, 'Standup Moved Dup', 86401000, 86402000, 'Asia/Seoul')",
        [],
    );
    assert!(
        dup_exc.is_err(),
        "duplicate non-NULL recurrence_id_ms exception must fail"
    );
}

#[test]
fn fts5_contentless_delete_handles_insert_rehydrate_hangul_and_cascade_delete() {
    let mut conn = Connection::open_in_memory().expect("open");
    configure_writer_connection(&conn).expect("pragmas");
    migrate(&mut conn).expect("migrate");

    conn.execute(
        "INSERT INTO accounts (id, provider, primary_email, display_name, accent_color_hex, mail_sync_cursor_json, mail_capabilities_json, cal_capabilities_json, settings_json, created_at_ms)
         VALUES ('acc-1', 'imap_smtp_caldav', 'u@example.com', 'User', 1, '{}', '{}', '{}', '{}', 1000)",
        [],
    )
    .expect("insert account");
    conn.execute(
        "INSERT INTO threads (id, account_id, subject, normalized_subject, snippet, participants_json, last_message_at_ms)
         VALUES ('thr-1', 'acc-1', '분기 회의 안건', '분기 회의 안건', '초안', '[]', 2000)",
        [],
    )
    .expect("insert thread");

    let rowid: i64 = conn
        .query_row(
            "INSERT INTO messages (id, thread_id, account_id, remote_id, header_fingerprint, from_addr_json, to_addrs_json, cc_addrs_json, subject, novel_snippet, plain_search_text, sent_at_ms, received_at_ms)
             VALUES ('msg-1', 'thr-1', 'acc-1', 'rem-1', 'fp-1', '[]', '[]', '[]', '분기 회의 안건', '초안', '초안 본문', 2000, 2000)
             ON CONFLICT(account_id, remote_id) DO UPDATE SET plain_search_text = excluded.plain_search_text
             RETURNING rowid",
            [],
            |r| r.get(0),
        )
        .expect("insert message returning rowid");

    conn.execute(
        "INSERT INTO messages_fts(rowid, subject, participants_flat, plain_search_text, attachment_names)
         VALUES (?1, '분기 회의 안건', '김민건', '초안 본문 Quarterly review', '계획서.pdf')",
        [rowid],
    )
    .expect("insert fts");

    let partial_update = conn.execute(
        "UPDATE messages_fts SET plain_search_text = 'updated' WHERE rowid = ?1",
        [rowid],
    );
    assert!(
        partial_update.is_err(),
        "SQLite contentless_delete=1 rejects partial UPDATE"
    );

    conn.execute("DELETE FROM messages_fts WHERE rowid = ?1", [rowid])
        .expect("delete before rehydrate");
    conn.execute(
        "INSERT INTO messages_fts(rowid, subject, participants_flat, plain_search_text, attachment_names)
         VALUES (?1, '분기 회의 안건', '김민건', '최종 확정 본문 Quarterly review', '계획서.pdf')",
        [rowid],
    )
    .expect("rehydrate fts");

    let hangul_hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH '확정'",
            [],
            |r| r.get(0),
        )
        .expect("hangul match");
    assert_eq!(hangul_hits, 1);

    let english_hits: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH 'reviewing'",
            [],
            |r| r.get(0),
        )
        .expect("porter english match");
    assert_eq!(english_hits, 1);

    conn.execute("DELETE FROM threads WHERE id = 'thr-1'", [])
        .expect("cascade delete thread");

    let after_cascade: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH '확정'",
            [],
            |r| r.get(0),
        )
        .expect("after cascade match");
    assert_eq!(after_cascade, 0);
}

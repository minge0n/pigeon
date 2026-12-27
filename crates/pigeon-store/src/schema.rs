use std::path::Path;

use pigeon_core::model::SyncCursor;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};

use crate::error::{StoreError, StoreResult};

pub const DATABASE_FILE_NAME: &str = "pim.sqlite3";
/// The newest database this build can open. The packaging scripts read it from this line.
pub const SCHEMA_VERSION: i32 = 5;

pub const CANONICAL_DDL: &str = r#"
-- 1. ACCOUNTS & MAIL COLLECTIONS
CREATE TABLE accounts (
    id                      TEXT PRIMARY KEY,
    provider                TEXT NOT NULL,
    primary_email           TEXT NOT NULL UNIQUE,
    display_name            TEXT NOT NULL,
    accent_color_hex        INTEGER NOT NULL,
    mail_sync_cursor_json   TEXT NOT NULL DEFAULT '{}',
    mail_capabilities_json  TEXT NOT NULL,
    cal_capabilities_json   TEXT NOT NULL,
    settings_json           TEXT NOT NULL,
    created_at_ms           INTEGER NOT NULL
) STRICT;

CREATE TABLE collections (
    id                      TEXT PRIMARY KEY,
    account_id              TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    remote_id               TEXT NOT NULL,
    display_name            TEXT NOT NULL,
    kind                    TEXT NOT NULL,
    system_role             TEXT,
    unread_threads          INTEGER NOT NULL DEFAULT 0,
    total_threads           INTEGER NOT NULL DEFAULT 0,
    imap_uid_validity       INTEGER,
    imap_uid_next           INTEGER,
    imap_highest_modseq     INTEGER,
    imap_min_synced_uid     INTEGER,
    path_json               TEXT NOT NULL DEFAULT '{"parents":[],"delimiter":null}',
    UNIQUE (account_id, remote_id)
) STRICT;

-- 2. THREADS (WITH 7 PARTIAL INDEXES FOR <0.5ms ACTIVE/DONE/INLINE) & MESSAGES
CREATE TABLE threads (
    id                      TEXT PRIMARY KEY,
    account_id              TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    remote_thread_id        TEXT,
    subject                 TEXT NOT NULL,
    normalized_subject      TEXT NOT NULL,
    snippet                 TEXT NOT NULL,
    participants_json       TEXT NOT NULL,
    message_count           INTEGER NOT NULL DEFAULT 0,
    unread_count            INTEGER NOT NULL DEFAULT 0,
    in_inbox                INTEGER NOT NULL DEFAULT 0,
    is_done_archived        INTEGER NOT NULL DEFAULT 0,
    in_trash_only           INTEGER NOT NULL DEFAULT 0,
    is_pinned               INTEGER NOT NULL DEFAULT 0,
    is_starred              INTEGER NOT NULL DEFAULT 0,
    is_muted                INTEGER NOT NULL DEFAULT 0,
    has_attachments         INTEGER NOT NULL DEFAULT 0,
    has_calendar_invite     INTEGER NOT NULL DEFAULT 0,
    invite_rsvp_status      TEXT,
    snoozed_until_ms        INTEGER,
    last_message_at_ms      INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_threads_active_inbox
    ON threads (is_pinned DESC, last_message_at_ms DESC, id DESC)
    WHERE in_inbox = 1 AND snoozed_until_ms IS NULL;

CREATE INDEX idx_threads_account_active_inbox
    ON threads (account_id, is_pinned DESC, last_message_at_ms DESC, id DESC)
    WHERE in_inbox = 1 AND snoozed_until_ms IS NULL;

CREATE INDEX idx_threads_done_archived
    ON threads (last_message_at_ms DESC, id DESC)
    WHERE is_done_archived = 1;

CREATE INDEX idx_threads_account_done_archived
    ON threads (account_id, last_message_at_ms DESC, id DESC)
    WHERE is_done_archived = 1;

CREATE INDEX idx_threads_active_or_done_inline
    ON threads (is_pinned DESC, last_message_at_ms DESC, id DESC)
    WHERE (in_inbox = 1 AND snoozed_until_ms IS NULL) OR is_done_archived = 1;

CREATE INDEX idx_threads_account_active_or_done_inline
    ON threads (account_id, is_pinned DESC, last_message_at_ms DESC, id DESC)
    WHERE (in_inbox = 1 AND snoozed_until_ms IS NULL) OR is_done_archived = 1;

CREATE INDEX idx_threads_snoozed
    ON threads (snoozed_until_ms ASC)
    WHERE snoozed_until_ms IS NOT NULL;

CREATE INDEX idx_threads_newest ON threads (last_message_at_ms DESC, id DESC);

CREATE TABLE messages (
    id                      TEXT PRIMARY KEY,
    thread_id               TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    account_id              TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    remote_id               TEXT NOT NULL,
    rfc_message_id          TEXT,
    header_fingerprint      TEXT NOT NULL,
    orphaned_at_ms          INTEGER,
    in_reply_to             TEXT,
    references_json         TEXT NOT NULL DEFAULT '[]',
    from_addr_json          TEXT NOT NULL,
    to_addrs_json           TEXT NOT NULL,
    cc_addrs_json           TEXT NOT NULL,
    bcc_addrs_json          TEXT NOT NULL DEFAULT '[]',
    reply_to_json           TEXT NOT NULL DEFAULT '[]',
    subject                 TEXT NOT NULL,
    novel_snippet           TEXT NOT NULL,
    plain_search_text       TEXT NOT NULL DEFAULT '',
    sent_at_ms              INTEGER NOT NULL,
    received_at_ms          INTEGER NOT NULL,
    is_unread               INTEGER NOT NULL DEFAULT 0,
    is_starred              INTEGER NOT NULL DEFAULT 0,
    is_draft                INTEGER NOT NULL DEFAULT 0,
    is_optimistic_send      INTEGER NOT NULL DEFAULT 0,
    body_cache_state        INTEGER NOT NULL DEFAULT 0,
    sanitized_html_relpath  TEXT,
    quoted_html_relpath     TEXT,
    raw_eml_relpath         TEXT,
    UNIQUE (account_id, remote_id)
) STRICT;

CREATE INDEX idx_messages_thread_chronological ON messages (thread_id, sent_at_ms ASC);
CREATE INDEX idx_messages_rfc_id ON messages (account_id, rfc_message_id) WHERE rfc_message_id IS NOT NULL;
CREATE INDEX idx_messages_orphaned ON messages (orphaned_at_ms) WHERE orphaned_at_ms IS NOT NULL;
CREATE INDEX idx_messages_fingerprint ON messages (account_id, header_fingerprint);

-- The folders a message shows in, with pending local moves already applied.
CREATE TABLE message_collections (
    message_id              TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    collection_id           TEXT NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    PRIMARY KEY (message_id, collection_id)
) STRICT;

CREATE INDEX idx_msg_collections_lookup ON message_collections (collection_id);

-- The copies the IMAP server holds, under the folder's current imap_uid_validity, with the flags
-- it last reported for each.
CREATE TABLE message_copies (
    collection_id           TEXT NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    imap_uid                INTEGER NOT NULL,
    message_id              TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    is_unread               INTEGER NOT NULL,
    is_starred              INTEGER NOT NULL,
    PRIMARY KEY (collection_id, imap_uid)
) STRICT;

CREATE INDEX idx_message_copies_message ON message_copies (message_id);

CREATE TABLE thread_references (
    account_id              TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    rfc_message_id          TEXT NOT NULL,
    thread_id               TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    PRIMARY KEY (account_id, rfc_message_id)
) STRICT;

CREATE INDEX idx_thread_references_thread ON thread_references (thread_id);

CREATE TABLE attachments (
    id                      TEXT PRIMARY KEY,
    message_id              TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    thread_id               TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    remote_part_id          TEXT NOT NULL,
    filename                TEXT NOT NULL,
    mime_type               TEXT NOT NULL,
    byte_size               INTEGER NOT NULL,
    content_id              TEXT,
    is_inline               INTEGER NOT NULL DEFAULT 0,
    is_calendar_invite      INTEGER NOT NULL DEFAULT 0,
    sha256_hex              TEXT,
    local_cache_relpath     TEXT
) STRICT;

CREATE INDEX idx_attachments_thread ON attachments (thread_id);
CREATE INDEX idx_attachments_message ON attachments (message_id);

CREATE VIRTUAL TABLE messages_fts USING fts5(
    subject,
    participants_flat,
    plain_search_text,
    attachment_names,
    content = '',
    contentless_delete = 1,
    tokenize = 'porter unicode61 remove_diacritics 2'
);

-- The same text without stemming, for prefix and exact matches, and the character pairs of Hangul,
-- Han and kana words, for matches inside a word.
CREATE VIRTUAL TABLE message_words_fts USING fts5(
    subject,
    participants_flat,
    plain_search_text,
    attachment_names,
    subject_pairs,
    other_pairs,
    content = '',
    contentless_delete = 1,
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER trg_messages_fts_del AFTER DELETE ON messages BEGIN
    DELETE FROM messages_fts WHERE rowid = OLD.rowid;
    DELETE FROM message_words_fts WHERE rowid = OLD.rowid;
END;

CREATE TABLE outbox_mutations (
    id                      TEXT PRIMARY KEY,
    account_id              TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    idempotency_key         TEXT NOT NULL UNIQUE,
    target_entity_kind      TEXT NOT NULL,
    target_entity_id        TEXT NOT NULL,
    mutation_seq            INTEGER NOT NULL,
    op_json                 TEXT NOT NULL,
    undo_snapshot_json      TEXT NOT NULL,
    status                  TEXT NOT NULL,
    not_before_ms           INTEGER,
    attempts                INTEGER NOT NULL DEFAULT 0,
    next_retry_at_ms        INTEGER,
    last_error              TEXT,
    created_at_ms           INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_outbox_account_seq ON outbox_mutations (account_id, mutation_seq ASC);
CREATE INDEX idx_outbox_target ON outbox_mutations (target_entity_kind, target_entity_id, mutation_seq ASC);

CREATE TABLE snooze_entries (
    thread_id               TEXT PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
    account_id              TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    snoozed_at_ms           INTEGER NOT NULL,
    wake_at_ms              INTEGER NOT NULL,
    restore_collections_json TEXT NOT NULL,
    synced_collection_id    TEXT,
    state                   TEXT NOT NULL
) STRICT;

CREATE INDEX idx_snooze_wake ON snooze_entries (wake_at_ms ASC);

-- 3. CALENDARS, EVENTS, MATERIALIZED OCCURRENCES & RSVP LINKS
CREATE TABLE calendars (
    id                      TEXT PRIMARY KEY,
    account_id              TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    remote_id_or_href       TEXT NOT NULL,
    display_name            TEXT NOT NULL,
    color_hex               INTEGER NOT NULL,
    timezone_iana           TEXT NOT NULL,
    is_primary              INTEGER NOT NULL DEFAULT 0,
    is_writable             INTEGER NOT NULL DEFAULT 1,
    is_visible              INTEGER NOT NULL DEFAULT 1,
    sync_token_or_ctag      TEXT,
    UNIQUE (account_id, remote_id_or_href)
) STRICT;

CREATE TABLE calendar_events (
    id                      TEXT PRIMARY KEY,
    calendar_id             TEXT NOT NULL REFERENCES calendars(id) ON DELETE CASCADE,
    account_id              TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    remote_id_or_href       TEXT NOT NULL,
    remote_etag             TEXT,
    ical_uid                TEXT NOT NULL,
    recurrence_id_ms        INTEGER,
    sequence                INTEGER NOT NULL DEFAULT 0,
    summary                 TEXT NOT NULL,
    description             TEXT NOT NULL DEFAULT '',
    location                TEXT,
    conference_url          TEXT,
    start_ms                INTEGER NOT NULL,
    end_ms                  INTEGER NOT NULL,
    timezone_iana           TEXT NOT NULL,
    is_all_day              INTEGER NOT NULL DEFAULT 0,
    all_day_start_date      TEXT,
    all_day_end_date        TEXT,
    rrule_text              TEXT,
    rdates_json             TEXT NOT NULL DEFAULT '[]',
    exdates_json            TEXT NOT NULL DEFAULT '[]',
    status                  TEXT NOT NULL DEFAULT 'confirmed',
    organizer_email         TEXT,
    organizer_name          TEXT,
    organizer_dtstamp_ms    INTEGER,
    self_rsvp_status        TEXT,
    raw_ics_relpath         TEXT
) STRICT;

CREATE UNIQUE INDEX idx_cal_events_master
    ON calendar_events (calendar_id, ical_uid)
    WHERE recurrence_id_ms IS NULL;

CREATE UNIQUE INDEX idx_cal_events_exception
    ON calendar_events (calendar_id, ical_uid, recurrence_id_ms)
    WHERE recurrence_id_ms IS NOT NULL;

CREATE INDEX idx_cal_events_calendar ON calendar_events (calendar_id);
CREATE INDEX idx_cal_events_uid ON calendar_events (account_id, ical_uid);

CREATE TABLE calendar_occurrences (
    event_id                TEXT NOT NULL REFERENCES calendar_events(id) ON DELETE CASCADE,
    calendar_id             TEXT NOT NULL REFERENCES calendars(id) ON DELETE CASCADE,
    account_id              TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    ical_uid                TEXT NOT NULL,
    occurrence_start_ms     INTEGER NOT NULL,
    occurrence_end_ms       INTEGER NOT NULL,
    is_all_day              INTEGER NOT NULL DEFAULT 0,
    self_rsvp_status        TEXT,
    PRIMARY KEY (event_id, occurrence_start_ms)
) STRICT;

CREATE INDEX idx_occurrences_time_window
    ON calendar_occurrences (occurrence_start_ms, occurrence_end_ms);

CREATE INDEX idx_occurrences_long_span
    ON calendar_occurrences (occurrence_start_ms, occurrence_end_ms)
    WHERE (occurrence_end_ms - occurrence_start_ms) > 86400000;

CREATE INDEX idx_occurrences_calendar ON calendar_occurrences (calendar_id);

CREATE TABLE event_attendees (
    event_id                TEXT NOT NULL REFERENCES calendar_events(id) ON DELETE CASCADE,
    email                   TEXT NOT NULL,
    display_name            TEXT,
    is_organizer            INTEGER NOT NULL DEFAULT 0,
    is_self                 INTEGER NOT NULL DEFAULT 0,
    partstat                TEXT NOT NULL,
    rsvp_requested          INTEGER NOT NULL DEFAULT 0,
    attendee_dtstamp_ms     INTEGER,
    comment                 TEXT,
    PRIMARY KEY (event_id, email)
) STRICT;

CREATE TABLE invite_links (
    message_id              TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    thread_id               TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    account_id              TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    itip_method             TEXT NOT NULL,
    ical_uid                TEXT NOT NULL,
    recurrence_id_ms        INTEGER,
    sequence                INTEGER NOT NULL DEFAULT 0,
    snapshot_start_ms       INTEGER NOT NULL,
    snapshot_end_ms         INTEGER NOT NULL,
    snapshot_summary        TEXT NOT NULL,
    organizer_email         TEXT,
    raw_invite_ics_relpath  TEXT NOT NULL,
    PRIMARY KEY (message_id, ical_uid)
) STRICT;

CREATE INDEX idx_invite_links_uid ON invite_links (account_id, ical_uid);
CREATE INDEX idx_invite_links_thread ON invite_links (thread_id);

-- What the organizer last said about an emailed invitation, and the answer that was mailed back.
-- An account without a calendar has only this. A missing recurrence_id_ms means the whole event.
CREATE TABLE invite_states (
    account_id              TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    ical_uid                TEXT NOT NULL,
    recurrence_id_ms        INTEGER,
    sequence                INTEGER NOT NULL,
    organizer_dtstamp_ms    INTEGER,
    is_cancelled            INTEGER NOT NULL DEFAULT 0,
    rsvp_status             TEXT NOT NULL,
    replied_at_ms           INTEGER
) STRICT;

CREATE UNIQUE INDEX idx_invite_states_key
    ON invite_states (account_id, ical_uid, IFNULL(recurrence_id_ms, -1));

CREATE TABLE calendar_outbox (
    id                      TEXT PRIMARY KEY,
    account_id              TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    idempotency_key         TEXT NOT NULL UNIQUE,
    target_entity_kind      TEXT NOT NULL,
    target_entity_id        TEXT NOT NULL,
    mutation_seq            INTEGER NOT NULL,
    op_json                 TEXT NOT NULL,
    undo_snapshot_json      TEXT NOT NULL,
    status                  TEXT NOT NULL,
    attempts                INTEGER NOT NULL DEFAULT 0,
    next_retry_at_ms        INTEGER,
    last_error              TEXT,
    created_at_ms           INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_cal_outbox_account_seq ON calendar_outbox (account_id, mutation_seq ASC);
CREATE INDEX idx_cal_outbox_target ON calendar_outbox (target_entity_kind, target_entity_id, mutation_seq ASC);

-- 4. SENDER TRUST PREFERENCES & CONTACT FRECENCY AUTOCOMPLETE
CREATE TABLE sender_preferences (
    sender_email_or_domain  TEXT PRIMARY KEY,
    prefer_original_html    INTEGER NOT NULL DEFAULT 0,
    allow_remote_images     INTEGER NOT NULL DEFAULT 0,
    updated_at_ms           INTEGER NOT NULL
) STRICT;

CREATE TABLE contacts_frecency (
    email                   TEXT PRIMARY KEY,
    display_name            TEXT NOT NULL DEFAULT '',
    sent_count              INTEGER NOT NULL DEFAULT 0,
    received_count          INTEGER NOT NULL DEFAULT 0,
    last_interaction_ms     INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_contacts_frecency_rank
    ON contacts_frecency (sent_count DESC, last_interaction_ms DESC);
"#;

pub fn configure_writer_connection(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA mmap_size = 268435456;
         PRAGMA busy_timeout = 5000;
         PRAGMA wal_autocheckpoint = 0;",
    )?;
    Ok(())
}

pub fn configure_reader_connection(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA mmap_size = 268435456;
         PRAGMA busy_timeout = 50;",
    )?;
    Ok(())
}

fn schema_version(conn: &Connection) -> StoreResult<i32> {
    Ok(conn.query_row("PRAGMA user_version;", [], |row| row.get(0))?)
}

pub fn schema_version_on_disk(database: &Path) -> StoreResult<i32> {
    let conn = Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    schema_version(&conn)
}

pub fn migrate(conn: &mut Connection) -> StoreResult<i32> {
    let current = schema_version(conn)?;
    if current > SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchemaVersion {
            found: current,
            supported: SCHEMA_VERSION,
        });
    }
    if current == SCHEMA_VERSION {
        return Ok(current);
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if current == 0 {
        tx.execute_batch(CANONICAL_DDL)?;
    }
    if current == 1 {
        tx.execute("DELETE FROM accounts WHERE provider = 'google'", [])?;
    }
    if matches!(current, 1 | 2) {
        split_message_copies(&tx)?;
    }
    if matches!(current, 1..=3) {
        add_word_index(&tx)?;
    }
    if matches!(current, 1..=4) {
        add_invite_states(&tx)?;
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(SCHEMA_VERSION)
}

/// v4 indexes words without stemming too. The table starts empty, because the app waits for this
/// migration before it shows a window; the writer thread then indexes the stored mail.
fn add_word_index(tx: &Transaction<'_>) -> StoreResult<()> {
    tx.execute_batch(
        "CREATE VIRTUAL TABLE message_words_fts USING fts5(
             subject,
             participants_flat,
             plain_search_text,
             attachment_names,
             subject_pairs,
             other_pairs,
             content = '',
             contentless_delete = 1,
             tokenize = 'unicode61 remove_diacritics 2'
         );
         CREATE INDEX idx_threads_newest ON threads (last_message_at_ms DESC, id DESC);
         DROP TRIGGER trg_messages_fts_del;
         CREATE TRIGGER trg_messages_fts_del AFTER DELETE ON messages BEGIN
             DELETE FROM messages_fts WHERE rowid = OLD.rowid;
             DELETE FROM message_words_fts WHERE rowid = OLD.rowid;
         END;",
    )?;
    Ok(())
}

/// v3 keeps every server copy of a message in `message_copies`. v2 held one UID for each folder a
/// message was in, and could give one UID to several messages; those bindings are dropped, and the
/// next sync finds the copies again by `Message-ID`.
fn split_message_copies(tx: &Transaction<'_>) -> StoreResult<()> {
    tx.execute_batch(
        r#"
        ALTER TABLE collections ADD COLUMN
            path_json TEXT NOT NULL DEFAULT '{"parents":[],"delimiter":null}';
        CREATE INDEX idx_messages_fingerprint ON messages (account_id, header_fingerprint);

        CREATE TABLE message_copies (
            collection_id           TEXT NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
            imap_uid                INTEGER NOT NULL,
            message_id              TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
            is_unread               INTEGER NOT NULL,
            is_starred              INTEGER NOT NULL,
            PRIMARY KEY (collection_id, imap_uid)
        ) STRICT;
        CREATE INDEX idx_message_copies_message ON message_copies (message_id);

        INSERT INTO message_copies (collection_id, imap_uid, message_id, is_unread, is_starred)
        SELECT mc.collection_id, mc.imap_uid, MIN(mc.message_id), MIN(m.is_unread), MIN(m.is_starred)
        FROM message_collections mc
        JOIN messages m ON m.id = mc.message_id
        WHERE mc.imap_uid IS NOT NULL
        GROUP BY mc.collection_id, mc.imap_uid
        HAVING COUNT(*) = 1;

        INSERT OR IGNORE INTO message_copies
            (collection_id, imap_uid, message_id, is_unread, is_starred)
        SELECT c.id, CAST(substr(m.remote_id, length(c.remote_id) + 2) AS INTEGER), m.id,
               m.is_unread, m.is_starred
        FROM message_collections mc
        JOIN messages m ON m.id = mc.message_id
        JOIN collections c ON c.id = mc.collection_id
        WHERE mc.imap_uid IS NULL
          AND substr(m.remote_id, 1, length(c.remote_id) + 1) = c.remote_id || ':'
          AND substr(m.remote_id, length(c.remote_id) + 2) GLOB '[1-9]*';

        UPDATE messages SET remote_id = 'imap:' || id
        WHERE id IN (
            SELECT message_id FROM message_copies
            UNION SELECT message_id FROM message_collections WHERE imap_uid IS NOT NULL
        );

        DROP INDEX idx_msg_collections_lookup;
        ALTER TABLE message_collections DROP COLUMN imap_uid;
        CREATE INDEX idx_msg_collections_lookup ON message_collections (collection_id);
        "#,
    )?;
    resume_from_known_copies(tx)
}

/// v5 follows invitations apart from the calendar. The newest message about each one that is
/// already here tells where it stands.
fn add_invite_states(tx: &Transaction<'_>) -> StoreResult<()> {
    tx.execute_batch(
        "CREATE TABLE invite_states (
            account_id              TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
            ical_uid                TEXT NOT NULL,
            recurrence_id_ms        INTEGER,
            sequence                INTEGER NOT NULL,
            organizer_dtstamp_ms    INTEGER,
            is_cancelled            INTEGER NOT NULL DEFAULT 0,
            rsvp_status             TEXT NOT NULL,
            replied_at_ms           INTEGER
        ) STRICT;
        CREATE UNIQUE INDEX idx_invite_states_key
            ON invite_states (account_id, ical_uid, IFNULL(recurrence_id_ms, -1));

        INSERT INTO invite_states
            (account_id, ical_uid, recurrence_id_ms, sequence, is_cancelled, rsvp_status)
        SELECT account_id, ical_uid, recurrence_id_ms, MAX(sequence),
               MAX(sequence * 2 + (itip_method = 'CANCEL')) % 2, 'needs_action'
        FROM invite_links
        WHERE itip_method IN ('REQUEST', 'CANCEL')
        GROUP BY account_id, ical_uid, recurrence_id_ms;",
    )?;
    Ok(())
}

/// v2 could move `min_synced_uid` up past mail it had not listed. Each folder now restarts from
/// the lowest UID it really holds, and compares its flags with the server once.
fn resume_from_known_copies(tx: &Transaction<'_>) -> StoreResult<()> {
    let accounts: Vec<(String, String)> = tx
        .prepare("SELECT id, mail_sync_cursor_json FROM accounts")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (account_id, cursor_json) in accounts {
        let Ok(SyncCursor::Imap { mut folders }) = serde_json::from_str(&cursor_json) else {
            continue;
        };
        for (remote_id, folder) in &mut folders {
            tx.execute(
                "UPDATE collections SET imap_uid_validity = ?3
                 WHERE account_id = ?1 AND remote_id = ?2",
                params![account_id, remote_id, i64::from(folder.uid_validity)],
            )?;
            let lowest: Option<i64> = tx
                .query_row(
                    "SELECT MIN(copy.imap_uid) FROM message_copies copy
                     JOIN collections c ON c.id = copy.collection_id
                     WHERE c.account_id = ?1 AND c.remote_id = ?2",
                    [&account_id, remote_id],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            folder.min_synced_uid = lowest.and_then(|uid| u32::try_from(uid).ok());
            folder.highest_modseq = None;
        }
        tx.execute(
            "UPDATE accounts SET mail_sync_cursor_json = ?2 WHERE id = ?1",
            params![
                account_id,
                serde_json::to_string(&SyncCursor::Imap { folders })?
            ],
        )?;
    }
    Ok(())
}

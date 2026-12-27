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

CREATE TABLE message_collections (
    message_id              TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    collection_id           TEXT NOT NULL REFERENCES collections(id) ON DELETE CASCADE,
    imap_uid                INTEGER,
    PRIMARY KEY (message_id, collection_id)
) STRICT;

CREATE INDEX idx_msg_collections_lookup ON message_collections (collection_id, imap_uid);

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

CREATE TRIGGER trg_messages_fts_del AFTER DELETE ON messages BEGIN
    DELETE FROM messages_fts WHERE rowid = OLD.rowid;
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

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use pigeon_core::model::{
    AccountId, AttachmentMeta, CollectionId, ContactFrecency, EmailAddress, InboxFilterMode,
    InviteLink, Message, MessageId, SenderPreference, SystemRole, ThreadId, ThreadSummary,
};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, ToSql, params};

use crate::codec::{
    THREAD_SELECT_COLUMNS, dt_to_ms, ms_to_dt, parse_json, row_to_attachment,
    row_to_contact_frecency, row_to_invite_link, row_to_message, row_to_sender_preference,
    row_to_snooze_entry, row_to_thread_summary,
};
use crate::error::StoreResult;
use crate::writer::PimStore;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadPageCursor {
    pub is_pinned: bool,
    pub last_message_at: DateTime<Utc>,
    pub snoozed_until: Option<DateTime<Utc>>,
    pub thread_id: ThreadId,
}

impl ThreadPageCursor {
    pub fn from_thread(thread: &ThreadSummary) -> Self {
        Self {
            is_pinned: thread.is_pinned,
            last_message_at: thread.last_message_at,
            snoozed_until: thread.snoozed_until,
            thread_id: thread.id,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ThreadListQuery {
    pub account_id: Option<AccountId>,
    pub filter_mode: InboxFilterMode,
    pub limit: usize,
    pub cursor: Option<ThreadPageCursor>,
}

/// The thread lists that are not the inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderScope {
    Snoozed,
    Trash,
    Role(SystemRole),
    Collection(CollectionId),
}

#[derive(Debug, Clone)]
pub struct ThreadListPage {
    pub items: Vec<ThreadSummary>,
    pub next_cursor: Option<ThreadPageCursor>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MailboxFolderCounts {
    pub active_inbox: usize,
    pub done_archived: usize,
    pub snoozed: usize,
    pub sent: usize,
    pub drafts: usize,
    pub spam: usize,
    pub trash: usize,
}

#[derive(Debug, Clone)]
pub struct ThreadDetail {
    pub thread: ThreadSummary,
    pub messages: Vec<Message>,
    pub attachments: Vec<AttachmentMeta>,
    pub invite_links: Vec<InviteLink>,
}

pub(crate) const MAIL_ENABLED_ACCOUNT_PREDICATE: &str = "EXISTS (
    SELECT 1 FROM accounts a
    WHERE a.id = threads.account_id
      AND COALESCE(json_extract(a.settings_json, '$.mail_enabled'), 1) != 0
)";

const NOT_IN_TRASH_OR_SPAM_PREDICATE: &str = "NOT EXISTS (
    SELECT 1 FROM message_collections tm
    JOIN collections tc ON tc.id = tm.collection_id
    WHERE tm.message_id = m.id AND tc.system_role IN ('trash', 'spam')
)";

fn build_thread_list_sql(query: &ThreadListQuery) -> (String, Vec<Value>) {
    let fetch_limit = i64::try_from(query.limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut params: Vec<Value> = Vec::with_capacity(6);
    let mut sql = format!("SELECT {THREAD_SELECT_COLUMNS} FROM threads WHERE ");

    if let Some(account_id) = query.account_id {
        params.push(Value::Text(account_id.to_string()));
        sql.push_str("account_id = ?1 AND ");
    }

    match query.filter_mode {
        InboxFilterMode::ActiveOnly => {
            sql.push_str("in_inbox = 1 AND snoozed_until_ms IS NULL AND ");
            sql.push_str(MAIL_ENABLED_ACCOUNT_PREDICATE);
            if let Some(cursor) = &query.cursor {
                let base = params.len() + 1;
                params.push(Value::Integer(i64::from(cursor.is_pinned)));
                params.push(Value::Integer(dt_to_ms(cursor.last_message_at)));
                params.push(Value::Text(cursor.thread_id.to_string()));
                sql.push_str(&format!(
                    " AND (is_pinned, last_message_at_ms, id) < (?{}, ?{}, ?{})",
                    base,
                    base + 1,
                    base + 2
                ));
            }
            let limit_idx = params.len() + 1;
            params.push(Value::Integer(fetch_limit));
            sql.push_str(&format!(
                " ORDER BY is_pinned DESC, last_message_at_ms DESC, id DESC LIMIT ?{limit_idx}"
            ));
        }
        InboxFilterMode::DoneOnly => {
            sql.push_str("is_done_archived = 1 AND ");
            sql.push_str(MAIL_ENABLED_ACCOUNT_PREDICATE);
            if let Some(cursor) = &query.cursor {
                let base = params.len() + 1;
                params.push(Value::Integer(dt_to_ms(cursor.last_message_at)));
                params.push(Value::Text(cursor.thread_id.to_string()));
                sql.push_str(&format!(
                    " AND (last_message_at_ms, id) < (?{}, ?{})",
                    base,
                    base + 1
                ));
            }
            let limit_idx = params.len() + 1;
            params.push(Value::Integer(fetch_limit));
            sql.push_str(&format!(
                " ORDER BY last_message_at_ms DESC, id DESC LIMIT ?{limit_idx}"
            ));
        }
        InboxFilterMode::ActiveAndDoneInline => {
            sql.push_str(
                "((in_inbox = 1 AND snoozed_until_ms IS NULL) OR is_done_archived = 1) AND ",
            );
            sql.push_str(MAIL_ENABLED_ACCOUNT_PREDICATE);
            if let Some(cursor) = &query.cursor {
                let base = params.len() + 1;
                params.push(Value::Integer(i64::from(cursor.is_pinned)));
                params.push(Value::Integer(dt_to_ms(cursor.last_message_at)));
                params.push(Value::Text(cursor.thread_id.to_string()));
                sql.push_str(&format!(
                    " AND (is_pinned, last_message_at_ms, id) < (?{}, ?{}, ?{})",
                    base,
                    base + 1,
                    base + 2
                ));
            }
            let limit_idx = params.len() + 1;
            params.push(Value::Integer(fetch_limit));
            sql.push_str(&format!(
                " ORDER BY is_pinned DESC, last_message_at_ms DESC, id DESC LIMIT ?{limit_idx}"
            ));
        }
        InboxFilterMode::All => {
            sql.push_str(
                "in_trash_only = 0 AND EXISTS (\
                    SELECT 1 FROM messages m \
                    WHERE m.thread_id = threads.id \
                      AND m.orphaned_at_ms IS NULL \
                      AND m.is_draft = 0 \
                      AND (\
                          NOT EXISTS (\
                              SELECT 1 FROM message_collections mc \
                              WHERE mc.message_id = m.id\
                          ) OR EXISTS (\
                              SELECT 1 FROM message_collections mc \
                              JOIN collections c ON c.id = mc.collection_id \
                              WHERE mc.message_id = m.id \
                                AND (c.system_role IS NULL OR c.system_role NOT IN ('trash', 'spam', 'drafts'))\
                          )\
                      )\
                ) AND ",
            );
            sql.push_str(MAIL_ENABLED_ACCOUNT_PREDICATE);
            if let Some(cursor) = &query.cursor {
                let base = params.len() + 1;
                params.push(Value::Integer(i64::from(cursor.is_pinned)));
                params.push(Value::Integer(dt_to_ms(cursor.last_message_at)));
                params.push(Value::Text(cursor.thread_id.to_string()));
                sql.push_str(&format!(
                    " AND (is_pinned, last_message_at_ms, id) < (?{}, ?{}, ?{})",
                    base,
                    base + 1,
                    base + 2
                ));
            }
            let limit_idx = params.len() + 1;
            params.push(Value::Integer(fetch_limit));
            sql.push_str(&format!(
                " ORDER BY is_pinned DESC, last_message_at_ms DESC, id DESC LIMIT ?{limit_idx}"
            ));
        }
    }

    (sql, params)
}

pub fn explain_thread_list_plan(
    conn: &Connection,
    query: &ThreadListQuery,
) -> StoreResult<Vec<String>> {
    let (sql, values) = build_thread_list_sql(query);
    let explain_sql = format!("EXPLAIN QUERY PLAN {sql}");
    let param_refs: Vec<&dyn ToSql> = values.iter().map(|v| v as &dyn ToSql).collect();
    let mut stmt = conn.prepare(&explain_sql)?;
    let lines = stmt
        .query_map(param_refs.as_slice(), |r| r.get::<_, String>(3))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(lines)
}

pub fn list_threads_on_conn(
    conn: &Connection,
    query: &ThreadListQuery,
) -> StoreResult<ThreadListPage> {
    let (sql, values) = build_thread_list_sql(query);
    fetch_thread_page(conn, &sql, &values, query.limit)
}

/// Runs a query for one row more than `limit`, which tells whether there is another page.
fn fetch_thread_page(
    conn: &Connection,
    sql: &str,
    values: &[Value],
    limit: usize,
) -> StoreResult<ThreadListPage> {
    let param_refs: Vec<&dyn ToSql> = values.iter().map(|v| v as &dyn ToSql).collect();
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt
        .query_map(param_refs.as_slice(), |r| Ok(row_to_thread_summary(r)))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut items = rows.into_iter().collect::<StoreResult<Vec<_>>>()?;

    let has_more = items.len() > limit;
    if has_more {
        items.truncate(limit);
    }
    let next_cursor = if has_more {
        items.last().map(ThreadPageCursor::from_thread)
    } else {
        None
    };

    Ok(ThreadListPage { items, next_cursor })
}

/// The condition on `threads` that keeps the threads a folder lists.
pub(crate) fn folder_condition(
    scope: FolderScope,
    bind: &mut impl FnMut(Value) -> String,
) -> String {
    match scope {
        FolderScope::Snoozed => "snoozed_until_ms IS NOT NULL".to_string(),
        FolderScope::Trash => "in_trash_only = 1".to_string(),
        FolderScope::Role(role) => {
            let role_name = bind(Value::Text(role.as_str().to_string()));
            if role == SystemRole::Drafts {
                format!(
                    "(id IN (
                         SELECT m.thread_id FROM collections c
                         JOIN message_collections member ON member.collection_id = c.id
                         JOIN messages m ON m.id = member.message_id
                         WHERE c.system_role = {role_name} AND m.orphaned_at_ms IS NULL
                           AND {NOT_IN_TRASH_OR_SPAM_PREDICATE}
                     ) OR id IN (
                         SELECT m.thread_id FROM messages m
                         WHERE m.is_draft = 1 AND m.orphaned_at_ms IS NULL
                           AND {NOT_IN_TRASH_OR_SPAM_PREDICATE}
                     ))"
                )
            } else {
                format!(
                    "id IN (
                         SELECT m.thread_id FROM collections c
                         JOIN message_collections member ON member.collection_id = c.id
                         JOIN messages m ON m.id = member.message_id
                         WHERE c.system_role = {role_name} AND m.orphaned_at_ms IS NULL
                     )"
                )
            }
        }
        FolderScope::Collection(collection_id) => {
            let collection_id = bind(Value::Text(collection_id.to_string()));
            format!(
                "(id IN (
                     SELECT m.thread_id FROM message_collections member
                     JOIN collections c ON c.id = member.collection_id
                     JOIN messages m ON m.id = member.message_id
                     WHERE member.collection_id = {collection_id} AND m.orphaned_at_ms IS NULL
                       AND (c.system_role IN ('trash', 'spam') OR {NOT_IN_TRASH_OR_SPAM_PREDICATE})
                 ) OR EXISTS (
                     SELECT 1 FROM collections c
                     JOIN messages m ON m.thread_id = threads.id AND m.account_id = c.account_id
                     WHERE c.id = {collection_id}
                       AND c.system_role = 'drafts'
                       AND m.is_draft = 1
                       AND m.orphaned_at_ms IS NULL
                       AND {NOT_IN_TRASH_OR_SPAM_PREDICATE}
                 ))"
            )
        }
    }
}

fn list_folder_threads_on_conn(
    conn: &Connection,
    scope: FolderScope,
    account_id: Option<AccountId>,
    limit: usize,
    cursor: Option<&ThreadPageCursor>,
) -> StoreResult<ThreadListPage> {
    let mut values: Vec<Value> = Vec::new();
    let mut bind = |value: Value| {
        values.push(value);
        format!("?{}", values.len())
    };
    let mut conditions = vec![
        folder_condition(scope, &mut bind),
        MAIL_ENABLED_ACCOUNT_PREDICATE.to_string(),
    ];
    if let Some(account_id) = account_id {
        let account_id = bind(Value::Text(account_id.to_string()));
        conditions.push(format!("account_id = {account_id}"));
    }

    let newest_first = "last_message_at_ms DESC, id DESC";
    let order = match scope {
        FolderScope::Snoozed => "snoozed_until_ms ASC, id ASC".to_string(),
        FolderScope::Trash => newest_first.to_string(),
        FolderScope::Role(_) | FolderScope::Collection(_) => {
            format!("is_pinned DESC, {newest_first}")
        }
    };
    if let Some(cursor) = cursor {
        let thread_id = bind(Value::Text(cursor.thread_id.to_string()));
        conditions.push(match scope {
            FolderScope::Snoozed => {
                let after = cursor.snoozed_until.map_or(i64::MIN, dt_to_ms);
                let after = bind(Value::Integer(after));
                format!("(snoozed_until_ms, id) > ({after}, {thread_id})")
            }
            FolderScope::Trash => {
                let before = bind(Value::Integer(dt_to_ms(cursor.last_message_at)));
                format!("(last_message_at_ms, id) < ({before}, {thread_id})")
            }
            FolderScope::Role(_) | FolderScope::Collection(_) => {
                let is_pinned = bind(Value::Integer(i64::from(cursor.is_pinned)));
                let before = bind(Value::Integer(dt_to_ms(cursor.last_message_at)));
                format!(
                    "(is_pinned, last_message_at_ms, id) < ({is_pinned}, {before}, {thread_id})"
                )
            }
        });
    }
    let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let fetch_limit = bind(Value::Integer(fetch_limit));
    let sql = format!(
        "SELECT {THREAD_SELECT_COLUMNS} FROM threads
         WHERE {} ORDER BY {order} LIMIT {fetch_limit}",
        conditions.join(" AND ")
    );
    fetch_thread_page(conn, &sql, &values, limit)
}

pub fn get_thread_detail_on_conn(
    conn: &Connection,
    thread_id: ThreadId,
) -> StoreResult<Option<ThreadDetail>> {
    let tid = thread_id.to_string();
    let thread_sql = format!("SELECT {THREAD_SELECT_COLUMNS} FROM threads WHERE id = ?1");
    let Some(thread) = conn
        .query_row(&thread_sql, [&tid], |r| Ok(row_to_thread_summary(r)))
        .optional()?
        .transpose()?
    else {
        return Ok(None);
    };

    let messages = {
        let mut stmt = conn.prepare(
            "SELECT id, thread_id, account_id, remote_id, rfc_message_id, header_fingerprint,
                    orphaned_at_ms, in_reply_to, references_json, from_addr_json, to_addrs_json,
                    cc_addrs_json, bcc_addrs_json, reply_to_json, subject, novel_snippet,
                    plain_search_text, sent_at_ms, received_at_ms, is_unread, is_starred,
                    is_draft, is_optimistic_send, body_cache_state, sanitized_html_relpath,
                    quoted_html_relpath, raw_eml_relpath
             FROM messages
             WHERE thread_id = ?1 AND orphaned_at_ms IS NULL
             ORDER BY sent_at_ms ASC",
        )?;
        let rows = stmt
            .query_map([&tid], |r| Ok(row_to_message(r)))?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().collect::<StoreResult<Vec<_>>>()?
    };

    let attachments = {
        let mut stmt = conn.prepare(
            "SELECT id, message_id, thread_id, remote_part_id, filename, mime_type,
                    byte_size, content_id, is_inline, is_calendar_invite, sha256_hex,
                    local_cache_relpath
             FROM attachments
             WHERE thread_id = ?1",
        )?;
        let rows = stmt
            .query_map([&tid], |r| Ok(row_to_attachment(r)))?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().collect::<StoreResult<Vec<_>>>()?
    };

    let invite_links = {
        let mut stmt = conn.prepare(
            "SELECT message_id, thread_id, account_id, itip_method, ical_uid,
                    recurrence_id_ms, sequence, snapshot_start_ms, snapshot_end_ms,
                    snapshot_summary, organizer_email, raw_invite_ics_relpath
             FROM invite_links
             WHERE thread_id = ?1
             ORDER BY sequence DESC, message_id DESC",
        )?;
        let rows = stmt
            .query_map([&tid], |r| Ok(row_to_invite_link(r)))?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().collect::<StoreResult<Vec<_>>>()?
    };

    Ok(Some(ThreadDetail {
        thread,
        messages,
        attachments,
        invite_links,
    }))
}

impl PimStore {
    pub fn list_threads(&self, query: &ThreadListQuery) -> StoreResult<ThreadListPage> {
        self.read_pool()
            .with_conn(|conn| list_threads_on_conn(conn, query))
    }

    pub fn list_folder_threads(
        &self,
        scope: FolderScope,
        account_id: Option<AccountId>,
        limit: usize,
        cursor: Option<&ThreadPageCursor>,
    ) -> StoreResult<ThreadListPage> {
        self.read_pool()
            .with_conn(|conn| list_folder_threads_on_conn(conn, scope, account_id, limit, cursor))
    }

    pub fn list_scheduled_snoozes(
        &self,
        account_id: Option<AccountId>,
    ) -> StoreResult<Vec<pigeon_core::model::SnoozeEntry>> {
        self.read_pool().with_conn(|conn| {
            if let Some(aid) = account_id {
                let mut stmt = conn.prepare(
                    "SELECT thread_id, account_id, snoozed_at_ms, wake_at_ms,
                            restore_collections_json, synced_collection_id, state
                     FROM snooze_entries
                     WHERE state = 'scheduled' AND account_id = ?1
                     ORDER BY wake_at_ms ASC",
                )?;
                let rows = stmt
                    .query_map([aid.to_string()], |r| Ok(row_to_snooze_entry(r)))?
                    .collect::<Result<Vec<_>, _>>()?;
                rows.into_iter().collect()
            } else {
                let mut stmt = conn.prepare(
                    "SELECT thread_id, account_id, snoozed_at_ms, wake_at_ms,
                            restore_collections_json, synced_collection_id, state
                     FROM snooze_entries
                     WHERE state = 'scheduled'
                     ORDER BY wake_at_ms ASC",
                )?;
                let rows = stmt
                    .query_map([], |r| Ok(row_to_snooze_entry(r)))?
                    .collect::<Result<Vec<_>, _>>()?;
                rows.into_iter().collect()
            }
        })
    }

    pub fn get_thread_detail(&self, thread_id: ThreadId) -> StoreResult<Option<ThreadDetail>> {
        self.read_pool().with_conn(|conn| {
            let snapshot = conn.unchecked_transaction()?;
            get_thread_detail_on_conn(&snapshot, thread_id)
        })
    }

    pub fn get_message(&self, message_id: MessageId) -> StoreResult<Option<Message>> {
        let mid = message_id.to_string();
        self.read_pool().with_conn(|conn| {
            conn.query_row(
                "SELECT id, thread_id, account_id, remote_id, rfc_message_id, header_fingerprint,
                        orphaned_at_ms, in_reply_to, references_json, from_addr_json, to_addrs_json,
                        cc_addrs_json, bcc_addrs_json, reply_to_json, subject, novel_snippet,
                        plain_search_text, sent_at_ms, received_at_ms, is_unread, is_starred,
                        is_draft, is_optimistic_send, body_cache_state, sanitized_html_relpath,
                        quoted_html_relpath, raw_eml_relpath
                 FROM messages
                 WHERE id = ?1 AND orphaned_at_ms IS NULL",
                [&mid],
                |r| Ok(row_to_message(r)),
            )
            .optional()?
            .transpose()
        })
    }

    pub fn list_recent_sent_messages(
        &self,
        account_id: AccountId,
        limit: usize,
    ) -> StoreResult<Vec<Message>> {
        let acc = account_id.to_string();
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        self.read_pool().with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT m.id, m.thread_id, m.account_id, m.remote_id, m.rfc_message_id,
                        m.header_fingerprint, m.orphaned_at_ms, m.in_reply_to, m.references_json,
                        m.from_addr_json, m.to_addrs_json, m.cc_addrs_json, m.bcc_addrs_json,
                        m.reply_to_json, m.subject, m.novel_snippet, m.plain_search_text,
                        m.sent_at_ms, m.received_at_ms, m.is_unread, m.is_starred, m.is_draft,
                        m.is_optimistic_send, m.body_cache_state, m.sanitized_html_relpath,
                        m.quoted_html_relpath, m.raw_eml_relpath
                 FROM messages m
                 JOIN message_collections mc ON mc.message_id = m.id
                 JOIN collections c ON c.id = mc.collection_id
                 WHERE m.account_id = ?1
                   AND m.orphaned_at_ms IS NULL
                   AND m.is_draft = 0
                   AND c.system_role = 'sent'
                 ORDER BY m.sent_at_ms DESC
                 LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![acc, limit_i64], |r| Ok(row_to_message(r)))?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().collect()
        })
    }

    pub fn get_sender_preference(
        &self,
        sender_email_or_domain: &str,
    ) -> StoreResult<Option<SenderPreference>> {
        let key = sender_email_or_domain.trim().to_ascii_lowercase();
        self.read_pool().with_conn(|conn| {
            conn.query_row(
                "SELECT sender_email_or_domain, prefer_original_html, allow_remote_images, updated_at_ms
                 FROM sender_preferences WHERE sender_email_or_domain = ?1",
                [key],
                |r| Ok(row_to_sender_preference(r)),
            )
            .optional()?
            .transpose()
        })
    }

    pub fn resolve_sender_preference(
        &self,
        sender_email: &str,
    ) -> StoreResult<Option<SenderPreference>> {
        let normalized = sender_email.trim().to_ascii_lowercase();
        if let Some(exact) = self.get_sender_preference(&normalized)? {
            return Ok(Some(exact));
        }
        if let Some((_, domain)) = normalized.split_once('@') {
            return self.get_sender_preference(domain);
        }
        Ok(None)
    }

    /// The senders and domains whose remote images always load, in alphabetical order.
    pub fn list_trusted_image_senders(&self) -> StoreResult<Vec<String>> {
        self.read_pool().with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT sender_email_or_domain FROM sender_preferences
                 WHERE allow_remote_images = 1 ORDER BY sender_email_or_domain",
            )?;
            let senders = statement.query_map([], |row| row.get(0))?;
            Ok(senders.collect::<Result<_, _>>()?)
        })
    }

    pub fn count_mailbox_folders(&self) -> StoreResult<MailboxFolderCounts> {
        self.read_pool().with_conn(|conn| {
            let active_inbox: i64 = conn.query_row(
                "SELECT COUNT(*) FROM threads
                 JOIN accounts a ON a.id = threads.account_id
                 WHERE in_inbox = 1 AND snoozed_until_ms IS NULL AND in_trash_only = 0
                   AND COALESCE(json_extract(a.settings_json, '$.mail_enabled'), 1) != 0",
                [],
                |r| r.get(0),
            )?;
            let done_archived: i64 = conn.query_row(
                "SELECT COUNT(*) FROM threads
                 JOIN accounts a ON a.id = threads.account_id
                 WHERE is_done_archived = 1 AND in_trash_only = 0
                   AND COALESCE(json_extract(a.settings_json, '$.mail_enabled'), 1) != 0",
                [],
                |r| r.get(0),
            )?;
            let snoozed: i64 = conn.query_row(
                "SELECT COUNT(*) FROM threads
                 JOIN accounts a ON a.id = threads.account_id
                 WHERE snoozed_until_ms IS NOT NULL AND in_trash_only = 0
                   AND COALESCE(json_extract(a.settings_json, '$.mail_enabled'), 1) != 0",
                [],
                |r| r.get(0),
            )?;
            let sent: i64 = conn.query_row(
                "SELECT COUNT(DISTINCT t.id)
                 FROM threads t
                 JOIN accounts a ON a.id = t.account_id
                 JOIN messages m ON m.thread_id = t.id AND m.orphaned_at_ms IS NULL
                 JOIN message_collections mc ON mc.message_id = m.id
                 JOIN collections c ON c.id = mc.collection_id
                 WHERE c.system_role = 'sent'
                   AND COALESCE(json_extract(a.settings_json, '$.mail_enabled'), 1) != 0",
                [],
                |r| r.get(0),
            )?;
            let drafts_sql = format!(
                "SELECT COUNT(DISTINCT t.id)
                 FROM threads t
                 JOIN accounts a ON a.id = t.account_id
                 JOIN messages m ON m.thread_id = t.id AND m.orphaned_at_ms IS NULL
                 WHERE COALESCE(json_extract(a.settings_json, '$.mail_enabled'), 1) != 0
                   AND (
                       m.is_draft = 1
                       OR EXISTS (
                           SELECT 1 FROM message_collections mc
                           JOIN collections c ON c.id = mc.collection_id
                           WHERE mc.message_id = m.id AND c.system_role = 'drafts'
                       )
                   )
                   AND {NOT_IN_TRASH_OR_SPAM_PREDICATE}"
            );
            let drafts: i64 = conn.query_row(&drafts_sql, [], |r| r.get(0))?;
            let spam: i64 = conn.query_row(
                "SELECT COUNT(DISTINCT m.thread_id)
                 FROM collections c
                 JOIN message_collections mc ON mc.collection_id = c.id
                 JOIN messages m ON m.id = mc.message_id AND m.orphaned_at_ms IS NULL
                 JOIN accounts a ON a.id = m.account_id
                 WHERE c.system_role = 'spam'
                   AND COALESCE(json_extract(a.settings_json, '$.mail_enabled'), 1) != 0",
                [],
                |r| r.get(0),
            )?;
            let trash: i64 = conn.query_row(
                "SELECT COUNT(*) FROM threads
                 JOIN accounts a ON a.id = threads.account_id
                 WHERE in_trash_only = 1
                   AND COALESCE(json_extract(a.settings_json, '$.mail_enabled'), 1) != 0",
                [],
                |r| r.get(0),
            )?;

            Ok(MailboxFolderCounts {
                active_inbox: usize::try_from(active_inbox).unwrap_or(0),
                done_archived: usize::try_from(done_archived).unwrap_or(0),
                snoozed: usize::try_from(snoozed).unwrap_or(0),
                sent: usize::try_from(sent).unwrap_or(0),
                drafts: usize::try_from(drafts).unwrap_or(0),
                spam: usize::try_from(spam).unwrap_or(0),
                trash: usize::try_from(trash).unwrap_or(0),
            })
        })
    }

    pub fn count_unread_inbox_threads(&self) -> StoreResult<usize> {
        self.read_pool().with_conn(|conn| {
            let unread: i64 = conn.query_row(
                "SELECT COUNT(*) FROM threads
                 JOIN accounts a ON a.id = threads.account_id
                 WHERE in_inbox = 1 AND snoozed_until_ms IS NULL AND in_trash_only = 0
                   AND unread_count > 0
                   AND COALESCE(json_extract(a.settings_json, '$.mail_enabled'), 1) != 0",
                [],
                |r| r.get(0),
            )?;
            Ok(usize::try_from(unread).unwrap_or(0))
        })
    }

    pub fn search_contacts_frecency(
        &self,
        prefix: &str,
        limit: usize,
    ) -> StoreResult<Vec<ContactFrecency>> {
        let needle = prefix.trim().to_ascii_lowercase();
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        self.read_pool().with_conn(|conn| {
            if needle.is_empty() {
                let mut stmt = conn.prepare(
                    "SELECT email, display_name, sent_count, received_count, last_interaction_ms
                     FROM contacts_frecency
                     ORDER BY sent_count DESC, last_interaction_ms DESC
                     LIMIT ?1",
                )?;
                let rows = stmt
                    .query_map([limit_i64], |r| Ok(row_to_contact_frecency(r)))?
                    .collect::<Result<Vec<_>, _>>()?;
                rows.into_iter().collect()
            } else {
                let like = format!("%{needle}%");
                let mut stmt = conn.prepare(
                    "SELECT email, display_name, sent_count, received_count, last_interaction_ms
                     FROM contacts_frecency
                     WHERE LOWER(email) LIKE ?1 OR LOWER(display_name) LIKE ?1
                     ORDER BY sent_count DESC, last_interaction_ms DESC
                     LIMIT ?2",
                )?;
                let rows = stmt
                    .query_map(params![like, limit_i64], |r| Ok(row_to_contact_frecency(r)))?
                    .collect::<Result<Vec<_>, _>>()?;
                rows.into_iter().collect()
            }
        })
    }

    pub fn search_known_contacts(
        &self,
        query: &str,
        limit: usize,
    ) -> StoreResult<Vec<ContactFrecency>> {
        let needle = query.trim().to_ascii_lowercase();
        let mut by_email: HashMap<String, ContactFrecency> = HashMap::new();
        let mut frecency_emails: HashSet<String> = HashSet::new();

        for contact in self.search_contacts_frecency(&needle, limit.saturating_mul(2))? {
            let key = contact.email.to_ascii_lowercase();
            frecency_emails.insert(key.clone());
            by_email.insert(key, contact);
        }

        self.read_pool().with_conn(|conn| {
            let mut acc_stmt =
                conn.prepare("SELECT primary_email, display_name, created_at_ms FROM accounts")?;
            let acc_rows = acc_stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            for (email, name, created_ms) in acc_rows {
                let norm = email.trim().to_ascii_lowercase();
                if norm.is_empty() {
                    continue;
                }
                if !needle.is_empty()
                    && !norm.contains(&needle)
                    && !name.to_ascii_lowercase().contains(&needle)
                {
                    continue;
                }
                by_email.entry(norm.clone()).or_insert(ContactFrecency {
                    email: norm,
                    display_name: name,
                    sent_count: 0,
                    received_count: 1,
                    last_interaction_at: ms_to_dt(created_ms)?,
                });
            }

            let mut msg_stmt = conn.prepare(
                "SELECT from_addr_json, to_addrs_json, cc_addrs_json, sent_at_ms
                 FROM messages
                 WHERE orphaned_at_ms IS NULL
                 ORDER BY sent_at_ms DESC
                 LIMIT 500",
            )?;
            let msg_rows = msg_stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;

            for (from_json, to_json, cc_json, sent_ms) in msg_rows {
                let sent_at = ms_to_dt(sent_ms)?;
                for raw_json in [from_json, to_json, cc_json] {
                    let Ok(addrs) = parse_json::<Vec<EmailAddress>>(&raw_json) else {
                        continue;
                    };
                    for addr in addrs {
                        let norm = addr.normalized_email();
                        if norm.is_empty() {
                            continue;
                        }
                        let name = addr.name.unwrap_or_default();
                        if !needle.is_empty()
                            && !norm.contains(&needle)
                            && !name.to_ascii_lowercase().contains(&needle)
                        {
                            continue;
                        }
                        by_email
                            .entry(norm.clone())
                            .and_modify(|entry| {
                                if !frecency_emails.contains(&norm) {
                                    entry.received_count = entry.received_count.saturating_add(1);
                                }
                                if entry.display_name.trim().is_empty() && !name.trim().is_empty() {
                                    entry.display_name = name.clone();
                                }
                                if sent_at > entry.last_interaction_at {
                                    entry.last_interaction_at = sent_at;
                                }
                            })
                            .or_insert(ContactFrecency {
                                email: norm,
                                display_name: name,
                                sent_count: 0,
                                received_count: 1,
                                last_interaction_at: sent_at,
                            });
                    }
                }
            }
            Ok(())
        })?;

        let mut results: Vec<ContactFrecency> = by_email.into_values().collect();
        results.sort_by(|a, b| {
            let a_total = a.sent_count.saturating_add(a.received_count);
            let b_total = b.sent_count.saturating_add(b.received_count);
            b_total
                .cmp(&a_total)
                .then_with(|| b.last_interaction_at.cmp(&a.last_interaction_at))
                .then_with(|| a.email.cmp(&b.email))
        });
        results.truncate(limit);
        Ok(results)
    }
}

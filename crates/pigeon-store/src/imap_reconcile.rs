use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Duration, Utc};
use pigeon_core::jwz::{
    JWZ_SUBJECT_FALLBACK_WINDOW_DAYS, JwzMessageInput, SubjectThreadCandidate,
    deterministic_thread_id, extract_normalized_references, is_subject_fallback_eligible,
    resolve_jwz_thread, thread_anchor_key,
};
use pigeon_core::model::{
    AccountId, BodyCacheState, CollectionId, EmailAddress, FolderMove, MessageId, OutboxOp,
    ThreadId, normalize_message_id, normalize_subject,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::codec::{dt_to_ms, parse_id, parse_json};
use crate::error::StoreResult;
use crate::folder_copies::{
    CopyFlags, add_membership_tx, bind_copy_tx, orphan_message_tx, remove_copy_tx,
    thread_of_message_tx, unbind_copy_tx,
};
use crate::outbox::UndoSnapshot;
use crate::writer::{IngestMessage, recompute_thread_aggregates_tx};

pub const SOFT_ORPHAN_RETENTION_DAYS: i64 = 7;

pub(crate) struct IdentifiedMessage {
    pub message_id: MessageId,
    pub thread_id: ThreadId,
    pub body_cache_state: BodyCacheState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JwzStoreResolution {
    pub thread_id: ThreadId,
    pub merged_thread_ids: Vec<ThreadId>,
    pub reference_ids_to_index: Vec<String>,
}

pub(crate) fn is_spam_only_collections_tx(
    tx: &Transaction<'_>,
    collection_ids: &[(CollectionId, Option<u32>)],
) -> StoreResult<bool> {
    if collection_ids.is_empty() {
        return Ok(false);
    }
    let mut saw_spam = false;
    for (cid, _) in collection_ids {
        let role: Option<String> = tx
            .query_row(
                "SELECT system_role FROM collections WHERE id = ?1",
                [cid.to_string()],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        match role.as_deref() {
            Some("spam") => saw_spam = true,
            Some("starred" | "trash") => {}
            _ => return Ok(false),
        }
    }
    Ok(saw_spam)
}

pub(crate) fn is_thread_spam_only_tx(
    tx: &Transaction<'_>,
    thread_id: ThreadId,
) -> StoreResult<bool> {
    let tid = thread_id.to_string();
    Ok(tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM messages m
             JOIN message_collections mc ON mc.message_id = m.id
             JOIN collections c ON c.id = mc.collection_id
             WHERE m.thread_id = ?1 AND m.orphaned_at_ms IS NULL
               AND c.system_role = 'spam'
         ) AND NOT EXISTS(
             SELECT 1 FROM messages m
             JOIN message_collections mc ON mc.message_id = m.id
             JOIN collections c ON c.id = mc.collection_id
             WHERE m.thread_id = ?1 AND m.orphaned_at_ms IS NULL
               AND (c.system_role IS NULL OR c.system_role NOT IN ('spam', 'starred', 'trash'))
         )",
        [&tid],
        |r| r.get::<_, bool>(0),
    )?)
}

fn thread_exists_tx(tx: &Transaction<'_>, thread_id: ThreadId) -> StoreResult<bool> {
    Ok(tx
        .query_row(
            "SELECT 1 FROM threads WHERE id = ?1",
            [thread_id.to_string()],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn thread_exists_for_account_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    thread_id: ThreadId,
) -> StoreResult<bool> {
    Ok(tx
        .query_row(
            "SELECT 1 FROM threads WHERE id = ?1 AND account_id = ?2",
            params![thread_id.to_string(), account_id.to_string()],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn non_empty_remote_thread_id(item: &IngestMessage) -> Option<&str> {
    item.remote_thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn insert_thread_row_tx(
    tx: &Transaction<'_>,
    thread_id: ThreadId,
    account_id: AccountId,
    remote_thread_id: Option<&str>,
    item: &IngestMessage,
) -> StoreResult<()> {
    let participants_json = serde_json::to_string(&item.message.from)?;
    tx.execute(
        "INSERT INTO threads (
            id, account_id, remote_thread_id, subject, normalized_subject, snippet,
            participants_json, message_count, unread_count, in_inbox, is_done_archived,
            in_trash_only, is_pinned, is_starred, is_muted, has_attachments,
            has_calendar_invite, invite_rsvp_status, snoozed_until_ms, last_message_at_ms
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6,
            ?7, 0, 0, 0, 0,
            0, 0, 0, 0, 0,
            0, NULL, NULL, ?8
         )",
        params![
            thread_id.to_string(),
            account_id.to_string(),
            remote_thread_id,
            item.message.subject,
            normalize_subject(&item.message.subject),
            item.message.novel_snippet,
            participants_json,
            dt_to_ms(item.message.sent_at),
        ],
    )?;
    Ok(())
}

fn update_thread_remote_id_tx(
    tx: &Transaction<'_>,
    thread_id: ThreadId,
    remote_thread_id: Option<&str>,
    incoming_sent_at_ms: i64,
) -> StoreResult<()> {
    let Some(rtid) = remote_thread_id else {
        return Ok(());
    };
    let tid_str = thread_id.to_string();
    let row: Option<(Option<String>, i64)> = tx
        .query_row(
            "SELECT remote_thread_id, last_message_at_ms FROM threads WHERE id = ?1",
            [&tid_str],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((current_rtid, last_message_at_ms)) = row else {
        return Ok(());
    };
    let is_missing = current_rtid
        .as_deref()
        .map(str::trim)
        .is_none_or(str::is_empty);
    if is_missing
        || (current_rtid.as_deref() != Some(rtid) && incoming_sent_at_ms >= last_message_at_ms)
    {
        tx.execute(
            "UPDATE threads SET remote_thread_id = ?2 WHERE id = ?1",
            params![&tid_str, rtid],
        )?;
    }
    Ok(())
}

fn index_thread_references_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    thread_id: ThreadId,
    ref_ids: &[String],
) -> StoreResult<()> {
    let aid_str = account_id.to_string();
    let tid_str = thread_id.to_string();
    for ref_id in ref_ids {
        tx.execute(
            "INSERT INTO thread_references (account_id, rfc_message_id, thread_id)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(account_id, rfc_message_id) DO UPDATE SET thread_id = excluded.thread_id",
            params![&aid_str, ref_id, &tid_str],
        )?;
    }
    Ok(())
}

pub(crate) fn resolve_unified_thread_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    known_thread_id: Option<ThreadId>,
    item: &IngestMessage,
) -> StoreResult<JwzStoreResolution> {
    let aid_str = account_id.to_string();
    let remote_tid = non_empty_remote_thread_id(item);
    let incoming_sent_ms = dt_to_ms(item.message.sent_at);
    let is_spam_only = is_spam_only_collections_tx(tx, &item.collection_ids)?;

    if is_spam_only {
        if let Some(ktid) = known_thread_id
            && thread_exists_for_account_tx(tx, account_id, ktid)?
        {
            update_thread_remote_id_tx(tx, ktid, remote_tid, incoming_sent_ms)?;
            return Ok(JwzStoreResolution {
                thread_id: ktid,
                merged_thread_ids: Vec::new(),
                reference_ids_to_index: Vec::new(),
            });
        }
        if let Some(rtid) = remote_tid {
            let existing_tids: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT id FROM threads WHERE account_id = ?1 AND remote_thread_id = ?2",
                )?;
                stmt.query_map(params![&aid_str, rtid], |r| r.get(0))?
                    .collect::<Result<Vec<_>, _>>()?
            };
            for tid_str in existing_tids {
                let tid: ThreadId = parse_id(tid_str)?;
                if is_thread_spam_only_tx(tx, tid)? {
                    return Ok(JwzStoreResolution {
                        thread_id: tid,
                        merged_thread_ids: Vec::new(),
                        reference_ids_to_index: Vec::new(),
                    });
                }
            }
        }
        let fresh_tid = if !thread_exists_tx(tx, item.message.thread_id)? {
            item.message.thread_id
        } else {
            ThreadId::new_v7()
        };
        insert_thread_row_tx(tx, fresh_tid, account_id, remote_tid, item)?;
        return Ok(JwzStoreResolution {
            thread_id: fresh_tid,
            merged_thread_ids: Vec::new(),
            reference_ids_to_index: Vec::new(),
        });
    }

    let input = JwzMessageInput {
        rfc_message_id: item.message.rfc_message_id.clone(),
        in_reply_to: item.message.in_reply_to.clone(),
        references: item.message.references.clone(),
        subject: item.message.subject.clone(),
        from: item.message.from.clone(),
        to: item.message.to.clone(),
        cc: item.message.cc.clone(),
        sent_at: item.message.sent_at,
    };

    let ref_ids = extract_normalized_references(
        input.rfc_message_id.as_deref(),
        input.in_reply_to.as_deref(),
        &input.references,
    );

    let mut candidates: BTreeSet<ThreadId> = BTreeSet::new();

    if let Some(ktid) = known_thread_id
        && thread_exists_for_account_tx(tx, account_id, ktid)?
        && !is_thread_spam_only_tx(tx, ktid)?
    {
        candidates.insert(ktid);
    }

    for ref_id in &ref_ids {
        if let Some(tid_str) = tx
            .query_row(
                "SELECT thread_id FROM thread_references WHERE account_id = ?1 AND rfc_message_id = ?2",
                params![&aid_str, ref_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            let tid: ThreadId = parse_id(tid_str)?;
            if thread_exists_for_account_tx(tx, account_id, tid)?
                && !is_thread_spam_only_tx(tx, tid)?
            {
                candidates.insert(tid);
            }
        }
    }

    if let Some(rtid) = remote_tid {
        let matching_tids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM threads WHERE account_id = ?1 AND remote_thread_id = ?2",
            )?;
            stmt.query_map(params![&aid_str, rtid], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        for tid_str in matching_tids {
            let tid: ThreadId = parse_id(tid_str)?;
            if !is_thread_spam_only_tx(tx, tid)? {
                candidates.insert(tid);
            }
        }
    }

    if candidates.is_empty()
        && thread_exists_for_account_tx(tx, account_id, item.message.thread_id)?
        && !is_thread_spam_only_tx(tx, item.message.thread_id)?
    {
        candidates.insert(item.message.thread_id);
    }

    if candidates.is_empty() {
        if remote_tid.is_none() && is_subject_fallback_eligible(&input) {
            let subject_candidates = load_subject_candidates_tx(tx, account_id, &input)?;
            if !subject_candidates.is_empty() {
                let anchor = thread_anchor_key(&input, &item.message.header_fingerprint);
                let resolution =
                    resolve_jwz_thread(&input, &BTreeMap::new(), &subject_candidates, || {
                        deterministic_thread_id(account_id, &anchor)
                    });
                if !resolution.is_new_thread {
                    index_thread_references_tx(
                        tx,
                        account_id,
                        resolution.canonical_thread_id,
                        &ref_ids,
                    )?;
                    return Ok(JwzStoreResolution {
                        thread_id: resolution.canonical_thread_id,
                        merged_thread_ids: Vec::new(),
                        reference_ids_to_index: ref_ids,
                    });
                }
            }
        }

        let new_tid = if remote_tid.is_none() {
            let anchor = thread_anchor_key(&input, &item.message.header_fingerprint);
            let det = deterministic_thread_id(account_id, &anchor);
            if !thread_exists_tx(tx, det)? {
                det
            } else {
                ThreadId::new_v7()
            }
        } else if !thread_exists_tx(tx, item.message.thread_id)? {
            item.message.thread_id
        } else {
            ThreadId::new_v7()
        };

        insert_thread_row_tx(tx, new_tid, account_id, remote_tid, item)?;
        index_thread_references_tx(tx, account_id, new_tid, &ref_ids)?;
        return Ok(JwzStoreResolution {
            thread_id: new_tid,
            merged_thread_ids: Vec::new(),
            reference_ids_to_index: ref_ids,
        });
    }

    if candidates.len() == 1 {
        let canonical = *candidates.iter().next().expect("single candidate");
        update_thread_remote_id_tx(tx, canonical, remote_tid, incoming_sent_ms)?;
        index_thread_references_tx(tx, account_id, canonical, &ref_ids)?;
        return Ok(JwzStoreResolution {
            thread_id: canonical,
            merged_thread_ids: Vec::new(),
            reference_ids_to_index: ref_ids,
        });
    }

    let all_matched: Vec<ThreadId> = candidates.into_iter().collect();
    let canonical = choose_canonical_thread_tx(tx, &all_matched)?;
    let secondaries: Vec<ThreadId> = all_matched
        .into_iter()
        .filter(|&tid| tid != canonical)
        .collect();
    merge_threads_tx(tx, account_id, canonical, &secondaries)?;
    update_thread_remote_id_tx(tx, canonical, remote_tid, incoming_sent_ms)?;
    index_thread_references_tx(tx, account_id, canonical, &ref_ids)?;

    Ok(JwzStoreResolution {
        thread_id: canonical,
        merged_thread_ids: secondaries,
        reference_ids_to_index: ref_ids,
    })
}

fn load_subject_candidates_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    input: &JwzMessageInput,
) -> StoreResult<Vec<SubjectThreadCandidate>> {
    let norm_subj = normalize_subject(&input.subject);
    let sent_ms = dt_to_ms(input.sent_at);
    let window_ms = Duration::days(JWZ_SUBJECT_FALLBACK_WINDOW_DAYS).num_milliseconds();
    let min_ms = sent_ms.saturating_sub(window_ms);
    let max_ms = sent_ms.saturating_add(window_ms);

    let thread_rows: Vec<(String, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT id, last_message_at_ms
             FROM threads
             WHERE account_id = ?1
               AND normalized_subject = ?2
               AND in_trash_only = 0
               AND last_message_at_ms BETWEEN ?3 AND ?4",
        )?;
        stmt.query_map(
            params![account_id.to_string(), &norm_subj, min_ms, max_ms],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )?
        .collect::<Result<Vec<_>, _>>()?
    };

    let mut candidates = Vec::with_capacity(thread_rows.len());
    for (tid_str, last_ms) in thread_rows {
        let tid: ThreadId = parse_id(tid_str.clone())?;
        if is_thread_spam_only_tx(tx, tid)? {
            continue;
        }
        let mut participants = BTreeSet::new();
        {
            let mut mstmt = tx.prepare(
                "SELECT from_addr_json, to_addrs_json, cc_addrs_json
                 FROM messages
                 WHERE thread_id = ?1 AND orphaned_at_ms IS NULL",
            )?;
            let mrows = mstmt.query_map([&tid_str], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for row in mrows {
                let (from_j, to_j, cc_j) = row?;
                for json in [from_j, to_j, cc_j] {
                    let addrs: Vec<EmailAddress> = parse_json(&json).unwrap_or_default();
                    for addr in addrs {
                        let norm = addr.normalized_email();
                        if !norm.is_empty() {
                            participants.insert(norm);
                        }
                    }
                }
            }
        }
        let Some(last_dt) = DateTime::from_timestamp_millis(last_ms) else {
            continue;
        };
        candidates.push(SubjectThreadCandidate {
            thread_id: tid,
            normalized_subject: norm_subj.clone(),
            participants,
            last_message_at: last_dt,
        });
    }

    Ok(candidates)
}

fn choose_canonical_thread_tx(
    tx: &Transaction<'_>,
    candidates: &[ThreadId],
) -> StoreResult<ThreadId> {
    let mut best: Option<(i64, ThreadId)> = None;
    for &tid in candidates {
        let min_sent: i64 = tx
            .query_row(
                "SELECT COALESCE(MIN(sent_at_ms), 9223372036854775807) FROM messages WHERE thread_id = ?1",
                [tid.to_string()],
                |r| r.get(0),
            )?;
        let key = (min_sent, tid);
        if best.is_none_or(|cur| key < cur) {
            best = Some(key);
        }
    }
    Ok(best.map(|(_, tid)| tid).unwrap_or_else(|| candidates[0]))
}

pub(crate) fn merge_threads_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    primary_tid: ThreadId,
    secondary_tids: &[ThreadId],
) -> StoreResult<()> {
    let primary_str = primary_tid.to_string();
    let (mut merged_pinned, mut merged_muted, primary_rtid, primary_last_ms): (
        i64,
        i64,
        Option<String>,
        i64,
    ) = tx
        .query_row(
            "SELECT is_pinned, is_muted, remote_thread_id, last_message_at_ms
             FROM threads WHERE id = ?1",
            [&primary_str],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
        .unwrap_or((0, 0, None, i64::MIN));
    let mut best_remote_tid: Option<(i64, String)> = primary_rtid
        .filter(|s| !s.trim().is_empty())
        .map(|rtid| (primary_last_ms, rtid));

    let mut primary_snooze_wake: Option<i64> = tx
        .query_row(
            "SELECT wake_at_ms FROM snooze_entries WHERE thread_id = ?1",
            [&primary_str],
            |r| r.get(0),
        )
        .optional()?;

    let sec_set: BTreeSet<ThreadId> = secondary_tids
        .iter()
        .copied()
        .filter(|&tid| tid != primary_tid)
        .collect();
    if sec_set.is_empty() {
        return Ok(());
    }

    for &sec_tid in &sec_set {
        let sec_str = sec_tid.to_string();
        if let Some((pin, mute, sec_rtid, sec_last_ms)) = tx
            .query_row(
                "SELECT is_pinned, is_muted, remote_thread_id, last_message_at_ms
                 FROM threads WHERE id = ?1",
                [&sec_str],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()?
        {
            merged_pinned = merged_pinned.max(pin);
            merged_muted = merged_muted.max(mute);
            if let Some(rtid) = sec_rtid.filter(|s| !s.trim().is_empty())
                && best_remote_tid
                    .as_ref()
                    .is_none_or(|(best_ms, _)| sec_last_ms > *best_ms)
            {
                best_remote_tid = Some((sec_last_ms, rtid));
            }
        }

        if let Some(sec_wake) = tx
            .query_row(
                "SELECT wake_at_ms FROM snooze_entries WHERE thread_id = ?1",
                [&sec_str],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        {
            match primary_snooze_wake {
                None => {
                    tx.execute(
                        "UPDATE snooze_entries SET thread_id = ?1 WHERE thread_id = ?2",
                        params![&primary_str, &sec_str],
                    )?;
                    primary_snooze_wake = Some(sec_wake);
                }
                Some(existing_wake) => {
                    if sec_wake < existing_wake {
                        tx.execute(
                            "UPDATE snooze_entries SET wake_at_ms = ?2 WHERE thread_id = ?1",
                            params![&primary_str, sec_wake],
                        )?;
                        primary_snooze_wake = Some(sec_wake);
                    }
                    tx.execute(
                        "DELETE FROM snooze_entries WHERE thread_id = ?1",
                        [&sec_str],
                    )?;
                }
            }
        }

        tx.execute(
            "UPDATE messages SET thread_id = ?1 WHERE thread_id = ?2",
            params![&primary_str, &sec_str],
        )?;
        tx.execute(
            "UPDATE attachments SET thread_id = ?1 WHERE thread_id = ?2",
            params![&primary_str, &sec_str],
        )?;
        tx.execute(
            "UPDATE invite_links SET thread_id = ?1 WHERE thread_id = ?2",
            params![&primary_str, &sec_str],
        )?;
        tx.execute(
            "UPDATE thread_references SET thread_id = ?1 WHERE thread_id = ?2",
            params![&primary_str, &sec_str],
        )?;

        reparent_outbox_mutations_tx(tx, account_id, primary_tid, sec_tid)?;

        tx.execute("DELETE FROM threads WHERE id = ?1", [&sec_str])?;
    }

    let merged_remote_tid = best_remote_tid.map(|(_, rtid)| rtid);
    tx.execute(
        "UPDATE threads SET is_pinned = ?2, is_muted = ?3, remote_thread_id = ?4 WHERE id = ?1",
        params![&primary_str, merged_pinned, merged_muted, merged_remote_tid],
    )?;

    recompute_thread_aggregates_tx(tx, primary_tid)?;
    Ok(())
}

struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            self.parent[rb] = ra;
        }
    }
}

struct AccountReconcilePlan {
    account_id: AccountId,
    components_to_merge: Vec<(usize, Vec<ThreadId>)>,
    idx_to_tid: Vec<String>,
    token_owner: HashMap<String, usize>,
    existing_refs: HashMap<String, String>,
    spam_refs_to_delete: Vec<String>,
    root_of_idx: Vec<usize>,
}

pub(crate) fn reconcile_split_threads_on_startup(conn: &mut Connection) -> StoreResult<()> {
    let account_ids: Vec<String> = {
        let mut stmt = conn.prepare("SELECT id FROM accounts")?;
        stmt.query_map([], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    if account_ids.is_empty() {
        return Ok(());
    }

    let mut plans: Vec<AccountReconcilePlan> = Vec::new();
    let mut needs_write = false;

    for aid_str in account_ids {
        let account_id: AccountId = parse_id(aid_str.clone())?;
        let mut idx_to_tid: Vec<String> = Vec::new();
        let mut idx_remote_tid: Vec<Option<String>> = Vec::new();
        let mut tid_to_idx: HashMap<String, usize> = HashMap::new();
        {
            let mut stmt =
                conn.prepare("SELECT id, remote_thread_id FROM threads WHERE account_id = ?1")?;
            let mut rows = stmt.query([&aid_str])?;
            while let Some(r) = rows.next()? {
                let tid: String = r.get(0)?;
                let rtid: Option<String> = r.get(1)?;
                let idx = idx_to_tid.len();
                tid_to_idx.insert(tid.clone(), idx);
                idx_to_tid.push(tid);
                idx_remote_tid.push(rtid);
            }
        }
        if idx_to_tid.is_empty() {
            continue;
        }

        let num_threads = idx_to_tid.len();
        let mut is_spam_only = vec![false; num_threads];
        {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT m.thread_id
                 FROM collections c_spam
                 JOIN message_collections mc_spam ON mc_spam.collection_id = c_spam.id
                 JOIN messages m ON m.id = mc_spam.message_id
                 WHERE c_spam.account_id = ?1
                   AND c_spam.system_role = 'spam'
                   AND m.orphaned_at_ms IS NULL
                   AND NOT EXISTS (
                       SELECT 1
                       FROM messages m2
                       JOIN message_collections mc2 ON mc2.message_id = m2.id
                       JOIN collections c2 ON c2.id = mc2.collection_id
                       WHERE m2.thread_id = m.thread_id
                         AND m2.orphaned_at_ms IS NULL
                         AND (c2.system_role IS NULL OR c2.system_role NOT IN ('spam', 'starred', 'trash'))
                   )",
            )?;
            let mut rows = stmt.query([&aid_str])?;
            while let Some(r) = rows.next()? {
                let tid: String = r.get(0)?;
                if let Some(&idx) = tid_to_idx.get(&tid) {
                    is_spam_only[idx] = true;
                }
            }
        }

        let mut uf = UnionFind::new(num_threads);
        let mut has_live_non_spam = vec![false; num_threads];
        let mut token_owner: HashMap<String, usize> = HashMap::with_capacity(num_threads);
        {
            let mut stmt = conn.prepare(
                "SELECT thread_id, rfc_message_id, in_reply_to, references_json
                 FROM messages
                 WHERE account_id = ?1 AND orphaned_at_ms IS NULL",
            )?;
            let mut rows = stmt.query([&aid_str])?;
            while let Some(r) = rows.next()? {
                let tid: String = r.get(0)?;
                let Some(&t_idx) = tid_to_idx.get(&tid) else {
                    continue;
                };
                if is_spam_only[t_idx] {
                    continue;
                }
                has_live_non_spam[t_idx] = true;
                let rfc_mid: Option<String> = r.get(1)?;
                let in_reply_to: Option<String> = r.get(2)?;
                let refs_json: String = r.get(3)?;
                let refs: Vec<String> = if refs_json.len() > 2 {
                    serde_json::from_str(&refs_json).unwrap_or_default()
                } else {
                    Vec::new()
                };
                if rfc_mid.is_none() && in_reply_to.is_none() && refs.is_empty() {
                    continue;
                }
                for token in
                    extract_normalized_references(rfc_mid.as_deref(), in_reply_to.as_deref(), &refs)
                {
                    match token_owner.get(&token).copied() {
                        Some(owner) => uf.union(owner, t_idx),
                        None => {
                            token_owner.insert(token, t_idx);
                        }
                    }
                }
            }
        }

        let mut rtid_owner: HashMap<&str, usize> = HashMap::new();
        for t_idx in 0..num_threads {
            if !has_live_non_spam[t_idx] || is_spam_only[t_idx] {
                continue;
            }
            if let Some(rtid) = idx_remote_tid[t_idx]
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                match rtid_owner.get(rtid).copied() {
                    Some(owner) => uf.union(owner, t_idx),
                    None => {
                        rtid_owner.insert(rtid, t_idx);
                    }
                }
            }
        }

        let mut root_of_idx = vec![0usize; num_threads];
        let mut by_root: HashMap<usize, Vec<usize>> = HashMap::new();
        for t_idx in 0..num_threads {
            let root = uf.find(t_idx);
            root_of_idx[t_idx] = root;
            if has_live_non_spam[t_idx] {
                by_root.entry(root).or_default().push(t_idx);
            }
        }

        let mut components_to_merge: Vec<(usize, Vec<ThreadId>)> = Vec::new();
        for (root, members) in by_root {
            if members.len() >= 2 {
                let tids = members
                    .into_iter()
                    .map(|idx| parse_id(idx_to_tid[idx].clone()))
                    .collect::<StoreResult<Vec<ThreadId>>>()?;
                components_to_merge.push((root, tids));
            }
        }

        let mut existing_refs: HashMap<String, String> = HashMap::with_capacity(token_owner.len());
        {
            let mut stmt = conn.prepare(
                "SELECT rfc_message_id, thread_id FROM thread_references WHERE account_id = ?1",
            )?;
            let mut rows = stmt.query([&aid_str])?;
            while let Some(r) = rows.next()? {
                existing_refs.insert(r.get(0)?, r.get(1)?);
            }
        }

        let spam_refs_to_delete: Vec<String> = existing_refs
            .iter()
            .filter(|(token, tid_str)| {
                !token_owner.contains_key(*token)
                    && tid_to_idx
                        .get(*tid_str)
                        .is_some_and(|&idx| is_spam_only[idx])
            })
            .map(|(token, _)| token.clone())
            .collect();

        let has_missing_or_stale_refs = !components_to_merge.is_empty()
            || token_owner.iter().any(|(token, &t_idx)| {
                existing_refs.get(token).map(String::as_str) != Some(idx_to_tid[t_idx].as_str())
            });

        if !components_to_merge.is_empty()
            || !spam_refs_to_delete.is_empty()
            || has_missing_or_stale_refs
        {
            needs_write = true;
            plans.push(AccountReconcilePlan {
                account_id,
                components_to_merge,
                idx_to_tid,
                token_owner,
                existing_refs,
                spam_refs_to_delete,
                root_of_idx,
            });
        }
    }

    if !needs_write {
        return Ok(());
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for plan in plans {
        let aid_str = plan.account_id.to_string();
        let mut canonical_by_root: HashMap<usize, String> = HashMap::new();
        for (root, tids) in plan.components_to_merge {
            let canonical = choose_canonical_thread_tx(&tx, &tids)?;
            let secondaries: Vec<ThreadId> =
                tids.into_iter().filter(|&tid| tid != canonical).collect();
            merge_threads_tx(&tx, plan.account_id, canonical, &secondaries)?;
            canonical_by_root.insert(root, canonical.to_string());
        }

        for token in plan.spam_refs_to_delete {
            tx.execute(
                "DELETE FROM thread_references WHERE account_id = ?1 AND rfc_message_id = ?2",
                params![&aid_str, token],
            )?;
        }

        for (token, t_idx) in plan.token_owner {
            let root = plan.root_of_idx[t_idx];
            let target_tid = canonical_by_root
                .get(&root)
                .map(String::as_str)
                .unwrap_or(plan.idx_to_tid[t_idx].as_str());
            if plan.existing_refs.get(&token).map(String::as_str) != Some(target_tid) {
                tx.execute(
                    "INSERT INTO thread_references (account_id, rfc_message_id, thread_id)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(account_id, rfc_message_id) DO UPDATE SET thread_id = excluded.thread_id",
                    params![&aid_str, token, target_tid],
                )?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

fn rewrite_op_thread_id(op: &mut OutboxOp, primary_tid: ThreadId, secondary_tid: ThreadId) -> bool {
    let rewrite = |ids: &mut Vec<ThreadId>| {
        let mut changed = false;
        for tid in ids.iter_mut() {
            if *tid == secondary_tid {
                *tid = primary_tid;
                changed = true;
            }
        }
        if changed {
            let mut seen = BTreeSet::new();
            ids.retain(|tid| seen.insert(*tid));
        }
        changed
    };
    match op {
        OutboxOp::SetThreadsDone { thread_ids, .. }
        | OutboxOp::MoveThreads { thread_ids, .. }
        | OutboxOp::TrashThreads { thread_ids }
        | OutboxOp::UntrashThreads { thread_ids, .. }
        | OutboxOp::SetThreadsSpam { thread_ids, .. }
        | OutboxOp::DeleteThreadsForever { thread_ids }
        | OutboxOp::EmptyCollection { thread_ids, .. } => rewrite(thread_ids),
        OutboxOp::SetReadState { .. }
        | OutboxOp::SetStarredState { .. }
        | OutboxOp::UpsertDraft { .. }
        | OutboxOp::DeleteDraft { .. }
        | OutboxOp::SendMessage { .. } => false,
    }
}

fn rewrite_undo_snapshot_thread_id(
    snapshot: &mut UndoSnapshot,
    primary_tid: ThreadId,
    secondary_tid: ThreadId,
) -> StoreResult<bool> {
    let primary_str = primary_tid.to_string();
    let sec_str = secondary_tid.to_string();
    match snapshot {
        UndoSnapshot::Thread(snap) => {
            if snap.thread_id == secondary_tid {
                snap.thread_id = primary_tid;
                return Ok(true);
            }
            Ok(false)
        }
        UndoSnapshot::DraftThread { thread_id } => {
            if *thread_id == secondary_tid {
                *thread_id = primary_tid;
                return Ok(true);
            }
            Ok(false)
        }
        UndoSnapshot::SendHold(send) => {
            let mut changed = false;
            if send.thread_id == secondary_tid {
                send.thread_id = primary_tid;
                changed = true;
            }
            if let Some(draft) = send.removed_draft.as_deref_mut() {
                if draft.thread_id == sec_str {
                    draft.thread_id = primary_str.clone();
                    changed = true;
                }
                for row in &mut draft.outbox_rows {
                    if row.target_entity_kind == "thread" && row.target_entity_id == sec_str {
                        row.target_entity_id = primary_str.clone();
                        changed = true;
                    }
                    if row.op_json.contains(&sec_str)
                        && let Ok(mut nested_op) = parse_json::<OutboxOp>(&row.op_json)
                        && rewrite_op_thread_id(&mut nested_op, primary_tid, secondary_tid)
                    {
                        row.op_json = serde_json::to_string(&nested_op)?;
                        changed = true;
                    }
                    if row.undo_snapshot_json.contains(&sec_str)
                        && let Ok(mut nested_snap) =
                            parse_json::<UndoSnapshot>(&row.undo_snapshot_json)
                        && rewrite_undo_snapshot_thread_id(
                            &mut nested_snap,
                            primary_tid,
                            secondary_tid,
                        )?
                    {
                        row.undo_snapshot_json = serde_json::to_string(&nested_snap)?;
                        changed = true;
                    }
                }
            }
            Ok(changed)
        }
        UndoSnapshot::CalendarRsvp(_)
        | UndoSnapshot::CalendarEvent(_)
        | UndoSnapshot::CalendarSeries(_)
        | UndoSnapshot::None => Ok(false),
    }
}

fn reparent_outbox_mutations_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    primary_tid: ThreadId,
    secondary_tid: ThreadId,
) -> StoreResult<()> {
    let primary_str = primary_tid.to_string();
    let sec_str = secondary_tid.to_string();

    tx.execute(
        "UPDATE outbox_mutations
         SET target_entity_id = ?1
         WHERE account_id = ?2 AND target_entity_kind = 'thread' AND target_entity_id = ?3",
        params![&primary_str, account_id.to_string(), &sec_str],
    )?;

    let pending_rows: Vec<(String, String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, op_json, undo_snapshot_json FROM outbox_mutations WHERE account_id = ?1",
        )?;
        stmt.query_map([account_id.to_string()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
    };

    for (mut_id, op_json, undo_json) in pending_rows {
        let mut new_op_json: Option<String> = None;
        if op_json.contains(&sec_str)
            && let Ok(mut op) = parse_json::<OutboxOp>(&op_json)
            && rewrite_op_thread_id(&mut op, primary_tid, secondary_tid)
        {
            new_op_json = Some(serde_json::to_string(&op)?);
        }

        let mut new_undo_json: Option<String> = None;
        if undo_json.contains(&sec_str)
            && let Ok(mut snapshot) = parse_json::<UndoSnapshot>(&undo_json)
            && rewrite_undo_snapshot_thread_id(&mut snapshot, primary_tid, secondary_tid)?
        {
            new_undo_json = Some(serde_json::to_string(&snapshot)?);
        }

        match (new_op_json, new_undo_json) {
            (Some(op_out), Some(undo_out)) => {
                tx.execute(
                    "UPDATE outbox_mutations SET op_json = ?2, undo_snapshot_json = ?3 WHERE id = ?1",
                    params![mut_id, op_out, undo_out],
                )?;
            }
            (Some(op_out), None) => {
                tx.execute(
                    "UPDATE outbox_mutations SET op_json = ?2 WHERE id = ?1",
                    params![mut_id, op_out],
                )?;
            }
            (None, Some(undo_out)) => {
                tx.execute(
                    "UPDATE outbox_mutations SET undo_snapshot_json = ?2 WHERE id = ?1",
                    params![mut_id, undo_out],
                )?;
            }
            (None, None) => {}
        }
    }

    Ok(())
}

pub(crate) fn find_message_by_identity(
    conn: &Connection,
    account_id: AccountId,
    rfc_message_id: Option<&str>,
    header_fingerprint: &str,
) -> StoreResult<Option<IdentifiedMessage>> {
    let account = account_id.to_string();
    let lookup = |column: &str, value: &str| -> StoreResult<Option<IdentifiedMessage>> {
        let row: Option<(String, String, i64)> = conn
            .query_row(
                &format!(
                    "SELECT id, thread_id, body_cache_state FROM messages
                     WHERE account_id = ?1 AND {column} = ?2
                     ORDER BY body_cache_state DESC, id LIMIT 1"
                ),
                [account.as_str(), value],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        row.map(|(message_id, thread_id, cache_state)| {
            Ok(IdentifiedMessage {
                message_id: parse_id(message_id)?,
                thread_id: parse_id(thread_id)?,
                body_cache_state: BodyCacheState::try_from(cache_state)?,
            })
        })
        .transpose()
    };

    if let Some(message_id) = rfc_message_id.and_then(normalize_message_id)
        && let Some(found) = lookup("rfc_message_id", &message_id)?
    {
        return Ok(Some(found));
    }
    if header_fingerprint.is_empty() {
        return Ok(None);
    }
    lookup("header_fingerprint", header_fingerprint)
}

fn collection_id_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    remote_id: &str,
) -> StoreResult<Option<CollectionId>> {
    tx.query_row(
        "SELECT id FROM collections WHERE account_id = ?1 AND remote_id = ?2",
        [&account_id.to_string(), remote_id],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .map(parse_id)
    .transpose()
}

/// Follows the messages of a server-side move to their new folder and UIDs. Returns the threads
/// they are in.
pub(crate) fn follow_folder_move_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    folder_move: &FolderMove,
    now: DateTime<Utc>,
) -> StoreResult<BTreeSet<ThreadId>> {
    let mut threads = BTreeSet::new();
    let source = collection_id_tx(tx, account_id, &folder_move.source_remote_id)?;
    let target = collection_id_tx(tx, account_id, &folder_move.target_remote_id)?;
    let (Some(source), Some(target)) = (source, target) else {
        return Ok(threads);
    };
    let (source, target) = (source.to_string(), target.to_string());
    if let Some(uid_validity) = folder_move.target_uid_validity {
        threads.extend(adopt_uid_validity_tx(tx, &target, uid_validity, now)?);
    }

    for uid in &folder_move.uids {
        let flags: Option<CopyFlags> = tx
            .query_row(
                "SELECT is_unread, is_starred FROM message_copies
                 WHERE collection_id = ?1 AND imap_uid = ?2",
                params![source, i64::from(uid.source)],
                |r| {
                    Ok(CopyFlags {
                        is_unread: r.get(0)?,
                        is_starred: r.get(1)?,
                    })
                },
            )
            .optional()?;
        let (Some(flags), Some(message_id)) = (flags, remove_copy_tx(tx, &source, uid.source)?)
        else {
            continue;
        };
        tx.execute(
            "DELETE FROM message_collections WHERE message_id = ?1 AND collection_id = ?2",
            [&message_id, &source],
        )?;
        match uid.target {
            Some(target_uid) => bind_copy_tx(tx, &message_id, &target, target_uid, flags)?,
            None => add_membership_tx(tx, &message_id, &target)?,
        }
        threads.extend(thread_of_message_tx(tx, &message_id)?);
    }
    Ok(threads)
}

/// Records the `UIDVALIDITY` of a folder. When it changed, the server numbered the folder again,
/// so its known copies mean nothing any more: their messages wait as orphans to be found again.
pub(crate) fn adopt_uid_validity_tx(
    tx: &Transaction<'_>,
    collection_id: &str,
    uid_validity: u32,
    now: DateTime<Utc>,
) -> StoreResult<BTreeSet<ThreadId>> {
    let known: Option<i64> = tx
        .query_row(
            "SELECT imap_uid_validity FROM collections WHERE id = ?1",
            [collection_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let mut threads = BTreeSet::new();
    if known == Some(i64::from(uid_validity)) {
        return Ok(threads);
    }
    let stale_uids: Vec<u32> = tx
        .prepare("SELECT imap_uid FROM message_copies WHERE collection_id = ?1")?
        .query_map([collection_id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for uid in stale_uids {
        threads.extend(unbind_copy_tx(tx, collection_id, uid, now)?);
    }
    tx.execute(
        "UPDATE collections SET imap_uid_validity = ?2 WHERE id = ?1",
        params![collection_id, i64::from(uid_validity)],
    )?;
    Ok(threads)
}

/// Removes the folders the server no longer has. Their messages wait as orphans, because a
/// renamed folder comes back with all of them.
pub(crate) fn remove_missing_collections_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    listed: &BTreeSet<String>,
    now: DateTime<Utc>,
) -> StoreResult<BTreeSet<ThreadId>> {
    let stored: Vec<(String, String)> = tx
        .prepare("SELECT id, remote_id FROM collections WHERE account_id = ?1")?
        .query_map([account_id.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut threads = BTreeSet::new();
    for (collection_id, remote_id) in stored {
        if listed.contains(&remote_id) {
            continue;
        }
        let members: Vec<(String, String)> = tx
            .prepare(
                "SELECT m.id, m.thread_id FROM message_collections mc
                 JOIN messages m ON m.id = mc.message_id
                 WHERE mc.collection_id = ?1",
            )?
            .query_map([&collection_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        tx.execute("DELETE FROM collections WHERE id = ?1", [&collection_id])?;
        for (message_id, thread_id) in members {
            let is_elsewhere: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM message_collections WHERE message_id = ?1)",
                [&message_id],
                |r| r.get(0),
            )?;
            if !is_elsewhere {
                orphan_message_tx(tx, &message_id, now)?;
            }
            threads.insert(parse_id(thread_id)?);
        }
    }
    Ok(threads)
}

/// Deletes messages the server has not had for a week, and returns the blobs they used.
/// A conversation with a change still in the outbox is left alone.
pub(crate) fn purge_expired_soft_orphans_tx(
    tx: &Transaction<'_>,
    now: DateTime<Utc>,
) -> StoreResult<Vec<DeletedMessage>> {
    let cutoff_ms = dt_to_ms(now - Duration::days(SOFT_ORPHAN_RETENTION_DAYS));
    let expired: Vec<String> = tx
        .prepare(
            "SELECT id FROM messages
             WHERE orphaned_at_ms IS NOT NULL AND orphaned_at_ms <= ?1
               AND NOT EXISTS (
                   SELECT 1 FROM outbox_mutations
                   WHERE status != 'failed_permanent' AND instr(op_json, messages.thread_id) > 0
               )",
        )?
        .query_map([cutoff_ms], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let deleted = expired
        .iter()
        .filter_map(|message_id| delete_message_tx(tx, message_id).transpose())
        .collect::<StoreResult<Vec<_>>>()?;
    let threads: BTreeSet<ThreadId> = deleted.iter().map(|message| message.thread_id).collect();
    for thread_id in threads {
        recompute_thread_aggregates_tx(tx, thread_id)?;
    }
    Ok(deleted)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeletedMessage {
    pub thread_id: ThreadId,
    pub raw_eml_relpath: Option<String>,
    pub rendered_relpath: Option<String>,
    pub attachment_relpaths: Vec<String>,
}

pub(crate) fn delete_message_tx(
    tx: &Transaction<'_>,
    message_id: &str,
) -> StoreResult<Option<DeletedMessage>> {
    let attachment_relpaths = tx
        .prepare_cached(
            "SELECT local_cache_relpath FROM attachments
             WHERE message_id = ?1 AND local_cache_relpath IS NOT NULL",
        )?
        .query_map([message_id], |r| r.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    let row: Option<(String, Option<String>, Option<String>)> = tx
        .query_row(
            "DELETE FROM messages WHERE id = ?1
             RETURNING thread_id, raw_eml_relpath, sanitized_html_relpath",
            [message_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    row.map(|(thread_id, raw_eml_relpath, rendered_relpath)| {
        Ok(DeletedMessage {
            thread_id: parse_id(thread_id)?,
            raw_eml_relpath,
            rendered_relpath,
            attachment_relpaths,
        })
    })
    .transpose()
}

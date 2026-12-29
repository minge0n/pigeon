use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use pigeon_core::model::{
    AccountId, BodyCacheState, CollectionId, EmailAddress, MessageId, MutationId, OutboxMutation,
    OutboxOp, RemoteMessageRef, SyncCursor, SystemRole, ThreadId, imap_copy_id,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::codec::{dt_to_ms, parse_id, parse_json, parse_opt_id};
use crate::error::StoreResult;
use crate::outbox::{ThreadUndoSnapshot, UndoSnapshot, apply_pending_thread_overlays_tx};
use crate::writer::{PimStore, recompute_thread_aggregates_tx};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyFlags {
    pub is_unread: bool,
    pub is_starred: bool,
}

/// Who a message is, whatever folder it is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageIdentity {
    pub rfc_message_id: Option<String>,
    pub header_fingerprint: String,
}

/// The copies in one folder that a mutation applies to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderCopies {
    pub collection_remote_id: String,
    pub copies: Vec<CopyRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyRef {
    pub uid: u32,
    pub rfc_message_id: Option<String>,
    pub is_draft: bool,
    pub is_sent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationTargetMessage {
    pub remote_id: String,
    pub is_draft: bool,
    pub is_sent: bool,
}

/// Marks the `remote_id` of a message that is only known by its copies.
const IMAP_KEY_PREFIX: &str = "imap:";
const LOCAL_KEY_PREFIXES: [&str; 3] = [IMAP_KEY_PREFIX, "local-draft-", "optimistic-send-"];

pub(crate) fn imap_message_key(message_id: MessageId) -> String {
    format!("{IMAP_KEY_PREFIX}{message_id}")
}

pub(crate) fn is_server_assigned(remote_id: &str) -> bool {
    !LOCAL_KEY_PREFIXES
        .iter()
        .any(|prefix| remote_id.starts_with(prefix))
}

pub(crate) fn bind_copy_tx(
    tx: &Transaction<'_>,
    message_id: &str,
    collection_id: &str,
    uid: u32,
    flags: CopyFlags,
) -> StoreResult<()> {
    let displaced: Option<String> = tx
        .query_row(
            "SELECT message_id FROM message_copies WHERE collection_id = ?1 AND imap_uid = ?2",
            params![collection_id, i64::from(uid)],
            |r| r.get(0),
        )
        .optional()?;
    if displaced.is_some_and(|previous| previous != message_id) {
        unbind_copy_tx(tx, collection_id, uid, Utc::now())?;
    }
    tx.execute(
        "INSERT OR REPLACE INTO message_copies
            (collection_id, imap_uid, message_id, is_unread, is_starred)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            collection_id,
            i64::from(uid),
            message_id,
            i64::from(flags.is_unread),
            i64::from(flags.is_starred),
        ],
    )?;
    add_membership_tx(tx, message_id, collection_id)?;
    tx.execute(
        "UPDATE messages SET orphaned_at_ms = NULL WHERE id = ?1",
        [message_id],
    )?;
    Ok(())
}

/// Binds a copy of a message that is already stored. The flags of a message with several copies
/// follow the copy that changes, so finding one more does not touch them.
pub(crate) fn locate_copy_tx(
    tx: &Transaction<'_>,
    message_id: &str,
    collection_id: &str,
    uid: u32,
    flags: CopyFlags,
) -> StoreResult<()> {
    let is_only_copy: bool = tx.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM message_copies WHERE message_id = ?1)",
        [message_id],
        |r| r.get(0),
    )?;
    if is_only_copy {
        tx.execute(
            "UPDATE messages SET is_unread = ?2, is_starred = ?3 WHERE id = ?1",
            params![
                message_id,
                i64::from(flags.is_unread),
                i64::from(flags.is_starred),
            ],
        )?;
    }
    bind_copy_tx(tx, message_id, collection_id, uid, flags)
}

pub(crate) fn add_membership_tx(
    tx: &Transaction<'_>,
    message_id: &str,
    collection_id: &str,
) -> StoreResult<()> {
    tx.execute(
        "INSERT OR IGNORE INTO message_collections (message_id, collection_id) VALUES (?1, ?2)",
        [message_id, collection_id],
    )?;
    Ok(())
}

/// Forgets a copy that left its folder. A message without any copy is kept as an orphan for a
/// while, because a move shows up as a copy that vanishes here and appears elsewhere.
pub(crate) fn unbind_copy_tx(
    tx: &Transaction<'_>,
    collection_id: &str,
    uid: u32,
    now: DateTime<Utc>,
) -> StoreResult<Option<ThreadId>> {
    let Some(message_id) = remove_copy_tx(tx, collection_id, uid)? else {
        return Ok(None);
    };
    tx.execute(
        "DELETE FROM message_collections
         WHERE message_id = ?1 AND collection_id = ?2
           AND NOT EXISTS (
               SELECT 1 FROM message_copies
               WHERE message_id = ?1 AND collection_id = ?2
           )",
        [&message_id, collection_id],
    )?;
    if !has_copies_tx(tx, &message_id)? {
        orphan_message_tx(tx, &message_id, now)?;
    }
    thread_of_message_tx(tx, &message_id)
}

/// Deletes the row of one copy and returns its message.
pub(crate) fn remove_copy_tx(
    tx: &Transaction<'_>,
    collection_id: &str,
    uid: u32,
) -> StoreResult<Option<String>> {
    Ok(tx
        .query_row(
            "DELETE FROM message_copies WHERE collection_id = ?1 AND imap_uid = ?2
             RETURNING message_id",
            params![collection_id, i64::from(uid)],
            |r| r.get(0),
        )
        .optional()?)
}

pub(crate) fn has_copies_tx(tx: &Transaction<'_>, message_id: &str) -> StoreResult<bool> {
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM message_copies WHERE message_id = ?1)",
        [message_id],
        |r| r.get(0),
    )?)
}

pub(crate) fn orphan_message_tx(
    tx: &Transaction<'_>,
    message_id: &str,
    now: DateTime<Utc>,
) -> StoreResult<()> {
    tx.execute(
        "DELETE FROM message_collections WHERE message_id = ?1",
        [message_id],
    )?;
    tx.execute(
        "UPDATE messages SET orphaned_at_ms = COALESCE(orphaned_at_ms, ?2) WHERE id = ?1",
        params![message_id, dt_to_ms(now)],
    )?;
    Ok(())
}

pub(crate) fn thread_of_message_tx(
    tx: &Transaction<'_>,
    message_id: &str,
) -> StoreResult<Option<ThreadId>> {
    tx.query_row(
        "SELECT thread_id FROM messages WHERE id = ?1",
        [message_id],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .map(parse_id)
    .transpose()
}

/// Brings a thread in line with the server's copies, then applies the changes still in the
/// outbox. Returns how many messages it has left.
pub(crate) fn refresh_thread_tx(tx: &Transaction<'_>, thread_id: ThreadId) -> StoreResult<usize> {
    let tid = thread_id.to_string();
    tx.execute(
        "UPDATE messages SET orphaned_at_ms = NULL
         WHERE thread_id = ?1 AND orphaned_at_ms IS NOT NULL
           AND EXISTS (SELECT 1 FROM message_copies WHERE message_id = messages.id)",
        [&tid],
    )?;
    tx.execute(
        "DELETE FROM message_collections
         WHERE message_id IN (SELECT id FROM messages WHERE thread_id = ?1)
           AND EXISTS (
               SELECT 1 FROM message_copies WHERE message_id = message_collections.message_id
           )
           AND NOT EXISTS (
               SELECT 1 FROM message_copies
               WHERE message_id = message_collections.message_id
                 AND collection_id = message_collections.collection_id
           )",
        [&tid],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO message_collections (message_id, collection_id)
         SELECT copy.message_id, copy.collection_id
         FROM message_copies copy
         JOIN messages m ON m.id = copy.message_id
         WHERE m.thread_id = ?1",
        [&tid],
    )?;
    let remaining = recompute_thread_aggregates_tx(tx, thread_id)?;
    if remaining > 0 {
        apply_pending_thread_overlays_tx(tx, thread_id)?;
    }
    Ok(remaining)
}

/// A message in a folder, with every copy it has there.
#[derive(Debug, Clone)]
pub(crate) struct FolderMember {
    pub message_id: String,
    pub remote_id: String,
    pub collection_id: CollectionId,
    collection_remote_id: String,
    pub role: Option<SystemRole>,
    uids: Vec<u32>,
    rfc_message_id: Option<String>,
    pub is_draft: bool,
    pub is_sent: bool,
}

/// Which side of a thread to look at. A mutation is sent for the copies the server holds; what
/// the user sees next is worked out from the folders shown now, pending changes included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemberSource {
    ServerCopies,
    ShownFolders,
}

fn is_sent_from_account(is_draft: bool, from_addr_json: &str, primary_email: &str) -> bool {
    if is_draft {
        return false;
    }
    let account_email = primary_email.trim().to_ascii_lowercase();
    if account_email.is_empty() {
        return false;
    }
    parse_json::<Vec<EmailAddress>>(from_addr_json)
        .unwrap_or_default()
        .iter()
        .any(|addr| addr.normalized_email() == account_email)
}

fn mark_sent_role_members(members: &mut [FolderMember]) {
    let sent_ids: BTreeSet<String> = members
        .iter()
        .filter(|member| !member.is_draft && member.role == Some(SystemRole::Sent))
        .map(|member| member.message_id.clone())
        .collect();
    for member in members {
        if !member.is_draft && sent_ids.contains(&member.message_id) {
            member.is_sent = true;
        }
    }
}

fn thread_members(
    conn: &Connection,
    thread_id: ThreadId,
    source: MemberSource,
) -> StoreResult<Vec<FolderMember>> {
    let (table, uid) = match source {
        MemberSource::ServerCopies => ("message_copies", "member.imap_uid"),
        MemberSource::ShownFolders => ("message_collections", "NULL"),
    };
    type Row = (
        String,
        String,
        String,
        String,
        Option<String>,
        Option<i64>,
        Option<String>,
        bool,
        String,
        String,
    );
    let rows: Vec<Row> = conn
        .prepare(&format!(
            "SELECT member.message_id, m.remote_id, member.collection_id, c.remote_id,
                    c.system_role, {uid}, m.rfc_message_id, m.is_draft, m.from_addr_json,
                    a.primary_email
             FROM messages m
             JOIN accounts a ON a.id = m.account_id
             JOIN {table} member ON member.message_id = m.id
             JOIN collections c ON c.id = member.collection_id
             WHERE m.thread_id = ?1
             ORDER BY 1, 3, 6"
        ))?
        .query_map([thread_id.to_string()], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
            ))
        })?
        .collect::<Result<_, _>>()?;

    let mut members: Vec<FolderMember> = Vec::new();
    for (
        message_id,
        remote_id,
        collection_id,
        collection_remote_id,
        role,
        uid,
        rfc_message_id,
        is_draft,
        from_addr_json,
        primary_email,
    ) in rows
    {
        let collection_id = parse_id(collection_id)?;
        let uid = uid.and_then(|uid| u32::try_from(uid).ok());
        let role: Option<SystemRole> = parse_opt_id(role)?;
        let is_sent = !is_draft
            && (role == Some(SystemRole::Sent)
                || is_sent_from_account(is_draft, &from_addr_json, &primary_email));
        match members.last_mut() {
            Some(last) if last.message_id == message_id && last.collection_id == collection_id => {
                last.uids.extend(uid);
            }
            _ => members.push(FolderMember {
                message_id,
                remote_id,
                collection_id,
                collection_remote_id,
                role,
                uids: uid.into_iter().collect(),
                rfc_message_id,
                is_draft,
                is_sent,
            }),
        }
    }
    mark_sent_role_members(&mut members);
    Ok(members)
}

fn snapshot_thread_members(
    conn: &Connection,
    snapshot: &ThreadUndoSnapshot,
) -> StoreResult<Vec<FolderMember>> {
    if snapshot.folders.is_empty() {
        return Ok(Vec::new());
    }
    let mut msg_stmt = conn.prepare(
        "SELECT m.remote_id, m.rfc_message_id, m.is_draft, m.from_addr_json, a.primary_email
         FROM messages m
         JOIN accounts a ON a.id = m.account_id
         WHERE m.id = ?1",
    )?;
    let mut col_stmt =
        conn.prepare("SELECT remote_id, system_role FROM collections WHERE id = ?1")?;

    #[derive(Clone)]
    struct SnapshotMessageRow {
        remote_id: String,
        rfc_message_id: Option<String>,
        is_draft: bool,
        is_sent: bool,
    }

    let mut msg_cache: HashMap<MessageId, Option<SnapshotMessageRow>> = HashMap::new();
    let mut col_cache: HashMap<CollectionId, Option<(String, Option<SystemRole>)>> = HashMap::new();
    let mut seen: BTreeSet<(MessageId, CollectionId)> = BTreeSet::new();
    let mut members: Vec<FolderMember> = Vec::new();

    for &(message_id, collection_id) in &snapshot.folders {
        if !seen.insert((message_id, collection_id)) {
            continue;
        }
        let msg_info = if let Some(cached) = msg_cache.get(&message_id) {
            cached.clone()
        } else {
            let loaded = msg_stmt
                .query_row([message_id.to_string()], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, bool>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                })
                .optional()?
                .map(
                    |(remote_id, rfc_message_id, is_draft, from_json, primary_email)| {
                        let is_sent = is_sent_from_account(is_draft, &from_json, &primary_email);
                        SnapshotMessageRow {
                            remote_id,
                            rfc_message_id,
                            is_draft,
                            is_sent,
                        }
                    },
                );
            msg_cache.insert(message_id, loaded.clone());
            loaded
        };
        let Some(msg_row) = msg_info else {
            continue;
        };

        let col_info = if let Some(cached) = col_cache.get(&collection_id) {
            cached.clone()
        } else {
            let loaded = col_stmt
                .query_row([collection_id.to_string()], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                })
                .optional()?
                .map(|(col_remote_id, role)| {
                    Ok::<_, crate::error::StoreError>((col_remote_id, parse_opt_id(role)?))
                })
                .transpose()?;
            col_cache.insert(collection_id, loaded.clone());
            loaded
        };
        let Some((collection_remote_id, role)) = col_info else {
            continue;
        };

        members.push(FolderMember {
            message_id: message_id.to_string(),
            remote_id: msg_row.remote_id,
            collection_id,
            collection_remote_id,
            role,
            uids: Vec::new(),
            rfc_message_id: msg_row.rfc_message_id,
            is_draft: msg_row.is_draft,
            is_sent: !msg_row.is_draft && (msg_row.is_sent || role == Some(SystemRole::Sent)),
        });
    }
    mark_sent_role_members(&mut members);
    Ok(members)
}

fn unfiled_draft_targets(
    conn: &Connection,
    snapshot: &ThreadUndoSnapshot,
) -> StoreResult<Vec<MutationTargetMessage>> {
    let filed: BTreeSet<MessageId> = snapshot.folders.iter().map(|(mid, _)| *mid).collect();
    let mut stmt = conn.prepare("SELECT remote_id, is_draft FROM messages WHERE id = ?1")?;
    let mut targets = Vec::new();
    for flag in &snapshot.message_flags {
        if filed.contains(&flag.message_id) {
            continue;
        }
        let row: Option<(String, bool)> = stmt
            .query_row([flag.message_id.to_string()], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        if let Some((remote_id, true)) = row
            && is_server_assigned(&remote_id)
        {
            targets.push(MutationTargetMessage {
                remote_id,
                is_draft: true,
                is_sent: false,
            });
        }
    }
    Ok(targets)
}

/// Which of a thread's folder members a triage action takes along.
#[derive(Debug, Clone, Copy)]
pub(crate) enum MemberScope<'a> {
    Done,
    Reopen,
    Trash,
    Untrash,
    Spam,
    NotSpam,
    Delete,
    Move {
        from: &'a [CollectionId],
        to: &'a [CollectionId],
    },
}

fn is_kept_folder(role: Option<SystemRole>) -> bool {
    matches!(
        role,
        None | Some(SystemRole::Inbox | SystemRole::Archive | SystemRole::Snoozed)
    )
}

/// The first tier that is not empty. Sent mail and drafts are only taken when the thread has
/// nothing else, so filing a conversation leaves the user's own copies where they are.
fn first_tier(members: Vec<FolderMember>, tiers: &[&[SystemRole]]) -> Vec<FolderMember> {
    let is_all_mail = |member: &FolderMember| member.role == Some(SystemRole::AllMail);
    let own_folders: BTreeSet<&str> = members
        .iter()
        .filter(|member| !is_all_mail(member) && member.role != Some(SystemRole::Starred))
        .map(|member| member.message_id.as_str())
        .collect();
    let kept: Vec<FolderMember> = members
        .iter()
        .filter(|member| {
            is_kept_folder(member.role)
                || (is_all_mail(member) && !own_folders.contains(member.message_id.as_str()))
        })
        .cloned()
        .collect();
    if !kept.is_empty() {
        return kept;
    }
    tiers
        .iter()
        .map(|roles| {
            members
                .iter()
                .filter(|member| member.role.is_some_and(|role| roles.contains(&role)))
                .cloned()
                .collect::<Vec<_>>()
        })
        .find(|tier| !tier.is_empty())
        .unwrap_or_default()
}

fn append_draft_members(
    mut chosen: Vec<FolderMember>,
    members: Vec<FolderMember>,
) -> Vec<FolderMember> {
    for member in members {
        if member.role == Some(SystemRole::Drafts)
            && !chosen.iter().any(|existing| {
                existing.message_id == member.message_id
                    && existing.collection_id == member.collection_id
            })
        {
            chosen.push(member);
        }
    }
    chosen
}

pub(crate) fn members_in_scope(
    conn: &Connection,
    thread_id: ThreadId,
    source: MemberSource,
    scope: MemberScope<'_>,
) -> StoreResult<Vec<FolderMember>> {
    let members = thread_members(conn, thread_id, source)?;
    Ok(filter_members_in_scope(members, scope))
}

pub(crate) fn members_in_scope_for_overlay(
    conn: &Connection,
    thread_id: ThreadId,
    snapshot: Option<&ThreadUndoSnapshot>,
    scope: MemberScope<'_>,
) -> StoreResult<Vec<FolderMember>> {
    if let Some(snap) = snapshot.filter(|snap| snap.thread_id == thread_id) {
        return Ok(filter_members_in_scope(
            snapshot_thread_members(conn, snap)?,
            scope,
        ));
    }
    if matches!(scope, MemberScope::Delete) {
        return Ok(Vec::new());
    }
    members_in_scope(conn, thread_id, MemberSource::ShownFolders, scope)
}

fn filter_members_in_scope(
    mut members: Vec<FolderMember>,
    scope: MemberScope<'_>,
) -> Vec<FolderMember> {
    use SystemRole::{AllMail, Archive, Drafts, Inbox, Sent, Spam, Trash};

    let with_role = |members: Vec<FolderMember>, roles: &[SystemRole]| {
        members
            .into_iter()
            .filter(|member| member.role.is_some_and(|role| roles.contains(&role)))
            .collect::<Vec<_>>()
    };
    match scope {
        MemberScope::Done => with_role(members, &[Inbox]),
        MemberScope::Reopen => {
            let roles_of = |message_id: &str| -> BTreeSet<&'static str> {
                members
                    .iter()
                    .filter(|member| member.message_id == message_id)
                    .filter_map(|member| member.role.map(SystemRole::as_str))
                    .collect()
            };
            members
                .iter()
                .filter(|member| {
                    let roles = roles_of(&member.message_id);
                    match member.role {
                        Some(Archive) => !roles.contains(Inbox.as_str()),
                        Some(AllMail) => [Inbox, Archive, Sent, Drafts, Trash, Spam]
                            .iter()
                            .all(|role| !roles.contains(role.as_str())),
                        _ => false,
                    }
                })
                .cloned()
                .collect()
        }
        MemberScope::Untrash => with_role(members, &[Trash]),
        MemberScope::NotSpam => with_role(members, &[Spam]),
        MemberScope::Trash => {
            members.retain(|member| member.role != Some(Trash));
            let chosen = first_tier(members.clone(), &[&[Spam], &[Sent], &[Drafts]]);
            append_draft_members(chosen, members)
        }
        MemberScope::Spam => {
            members.retain(|member| member.role != Some(Spam));
            let chosen = first_tier(members.clone(), &[&[Trash], &[Drafts]]);
            append_draft_members(chosen, members)
        }
        MemberScope::Delete => {
            let discarded = with_role(members.clone(), &[Trash, Spam]);
            if discarded.is_empty() {
                first_tier(members, &[&[Sent], &[Drafts]])
            } else {
                discarded
            }
        }
        MemberScope::Move { from, to } => {
            members.retain(|member| !to.contains(&member.collection_id));
            if from.is_empty() {
                first_tier(members, &[&[Trash, Spam], &[Sent]])
            } else {
                members.retain(|member| from.contains(&member.collection_id));
                members
            }
        }
    }
}

pub(crate) fn scope_of(op: &OutboxOp) -> Option<(&[ThreadId], MemberScope<'_>)> {
    Some(match op {
        OutboxOp::SetThreadsDone {
            thread_ids,
            is_done: true,
        } => (thread_ids, MemberScope::Done),
        OutboxOp::SetThreadsDone { thread_ids, .. } => (thread_ids, MemberScope::Reopen),
        OutboxOp::TrashThreads { thread_ids } => (thread_ids, MemberScope::Trash),
        OutboxOp::UntrashThreads { thread_ids, .. } => (thread_ids, MemberScope::Untrash),
        OutboxOp::SetThreadsSpam {
            thread_ids,
            is_spam: true,
        } => (thread_ids, MemberScope::Spam),
        OutboxOp::SetThreadsSpam { thread_ids, .. } => (thread_ids, MemberScope::NotSpam),
        OutboxOp::DeleteThreadsForever { thread_ids } => (thread_ids, MemberScope::Delete),
        OutboxOp::MoveThreads {
            thread_ids,
            add_collections,
            remove_collections,
        } => (
            thread_ids,
            MemberScope::Move {
                from: remove_collections,
                to: add_collections,
            },
        ),
        OutboxOp::EmptyCollection { .. }
        | OutboxOp::SetReadState { .. }
        | OutboxOp::SetStarredState { .. }
        | OutboxOp::UpsertDraft { .. }
        | OutboxOp::DeleteDraft { .. }
        | OutboxOp::SendMessage { .. } => return None,
    })
}

/// Shows `members` in `target` before the server has moved them. Without a target they leave
/// their folders, and a message with no folder left is hidden.
pub(crate) fn show_members_moved_tx(
    tx: &Transaction<'_>,
    members: &[FolderMember],
    target: Option<CollectionId>,
    now: DateTime<Utc>,
) -> StoreResult<()> {
    for member in members {
        tx.execute(
            "DELETE FROM message_collections WHERE message_id = ?1 AND collection_id = ?2",
            [&member.message_id, &member.collection_id.to_string()],
        )?;
    }
    for member in members {
        if let Some(target) = target {
            add_membership_tx(tx, &member.message_id, &target.to_string())?;
            continue;
        }
        let is_shown: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM message_collections WHERE message_id = ?1)",
            [&member.message_id],
            |r| r.get(0),
        )?;
        if !is_shown {
            orphan_message_tx(tx, &member.message_id, now)?;
        }
    }
    Ok(())
}

pub(crate) fn remove_memberships_tx(
    tx: &Transaction<'_>,
    members: &[FolderMember],
) -> StoreResult<()> {
    for member in members {
        tx.execute(
            "DELETE FROM message_collections WHERE message_id = ?1 AND collection_id = ?2",
            [&member.message_id, &member.collection_id.to_string()],
        )?;
    }
    Ok(())
}

pub(crate) fn collection_with_role_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    role: SystemRole,
) -> StoreResult<Option<CollectionId>> {
    tx.query_row(
        "SELECT id FROM collections WHERE account_id = ?1 AND system_role = ?2
         ORDER BY remote_id LIMIT 1",
        [account_id.to_string(), role.as_str().to_string()],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .map(parse_id)
    .transpose()
}

fn copy_ids_of_message(conn: &Connection, message_id: &str) -> StoreResult<Vec<String>> {
    let copies = conn
        .prepare(
            "SELECT c.remote_id, copy.imap_uid FROM message_copies copy
             JOIN collections c ON c.id = copy.collection_id
             WHERE copy.message_id = ?1
             ORDER BY c.system_role IS 'trash', c.system_role IS NOT 'inbox', copy.imap_uid DESC",
        )?
        .query_map([message_id], |r| {
            Ok(imap_copy_id(&r.get::<_, String>(0)?, r.get(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(copies)
}

/// The id the server knows a draft by, or `None` while it has not been uploaded.
pub(crate) fn remote_draft_id(
    conn: &Connection,
    draft_message_id: MessageId,
) -> StoreResult<Option<String>> {
    let message_id = draft_message_id.to_string();
    if let Some(copy) = copy_ids_of_message(conn, &message_id)?.into_iter().next() {
        return Ok(Some(copy));
    }
    let remote_id: Option<String> = conn
        .query_row(
            "SELECT remote_id FROM messages WHERE id = ?1",
            [&message_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(remote_id.filter(|remote_id| is_server_assigned(remote_id)))
}

impl PimStore {
    /// The UIDs known in a folder, or none when they belong to an older `UIDVALIDITY`.
    pub fn known_copies(
        &self,
        account_id: AccountId,
        collection_remote_id: &str,
        uid_validity: u32,
    ) -> StoreResult<BTreeMap<u32, CopyFlags>> {
        self.read_pool().with_conn(|conn| {
            let copies = conn
                .prepare(
                    "SELECT copy.imap_uid, copy.is_unread, copy.is_starred
                     FROM message_copies copy
                     JOIN collections c ON c.id = copy.collection_id
                     WHERE c.account_id = ?1 AND c.remote_id = ?2 AND c.imap_uid_validity = ?3",
                )?
                .query_map(
                    params![
                        account_id.to_string(),
                        collection_remote_id,
                        i64::from(uid_validity)
                    ],
                    |r| {
                        Ok((
                            r.get(0)?,
                            CopyFlags {
                                is_unread: r.get(1)?,
                                is_starred: r.get(2)?,
                            },
                        ))
                    },
                )?
                .collect::<Result<_, _>>()?;
            Ok(copies)
        })
    }

    /// Finds the stored message for each identity, in the order given.
    pub fn find_messages_by_identity(
        &self,
        account_id: AccountId,
        identities: &[MessageIdentity],
    ) -> StoreResult<Vec<Option<MessageId>>> {
        self.read_pool().with_conn(|conn| {
            identities
                .iter()
                .map(|identity| {
                    let found = crate::imap_reconcile::find_message_by_identity(
                        conn,
                        account_id,
                        identity.rfc_message_id.as_deref(),
                        &identity.header_fingerprint,
                        None,
                        None,
                        None,
                    )?;
                    Ok(found.map(|found| found.message_id))
                })
                .collect()
        })
    }

    /// Finds the message that has the copy `uid` in a folder.
    pub fn message_at_copy(
        &self,
        account_id: AccountId,
        collection_remote_id: &str,
        uid: u32,
    ) -> StoreResult<Option<MessageId>> {
        self.read_pool().with_conn(|conn| {
            conn.query_row(
                "SELECT copy.message_id FROM message_copies copy
                 JOIN collections c ON c.id = copy.collection_id
                 WHERE c.account_id = ?1 AND c.remote_id = ?2 AND copy.imap_uid = ?3",
                params![account_id.to_string(), collection_remote_id, i64::from(uid)],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(parse_id)
            .transpose()
        })
    }

    /// The folder to put a thread back in after a move: the inbox when it is there, or else where
    /// it was filed.
    pub fn home_collection(&self, thread_id: ThreadId) -> StoreResult<Option<CollectionId>> {
        self.read_pool().with_conn(|conn| {
            conn.query_row(
                "SELECT member.collection_id FROM messages m
                 JOIN message_collections member ON member.message_id = m.id
                 JOIN collections c ON c.id = member.collection_id
                 WHERE m.thread_id = ?1 AND m.orphaned_at_ms IS NULL
                   AND (c.system_role IS NULL
                        OR c.system_role IN ('inbox', 'archive', 'spam', 'trash'))
                 ORDER BY CASE c.system_role
                     WHEN 'inbox' THEN 0 WHEN 'archive' THEN 2
                     WHEN 'spam' THEN 3 WHEN 'trash' THEN 4 ELSE 1 END
                 LIMIT 1",
                [thread_id.to_string()],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(parse_id)
            .transpose()
        })
    }

    /// Whether an account has mail that a local search cannot see: messages that are not listed
    /// yet, or that only have their headers here.
    pub fn has_unsearchable_mail(&self, account_id: AccountId) -> StoreResult<bool> {
        let cursor = self
            .get_account(account_id)?
            .map(|account| account.mail_sync_cursor);
        match cursor {
            Some(SyncCursor::Imap { folders })
                if folders
                    .values()
                    .any(|folder| folder.min_synced_uid.is_none_or(|uid| uid > 1)) =>
            {
                return Ok(true);
            }
            Some(SyncCursor::Gmail {
                backfill_page_token: Some(_),
                ..
            }) => {
                return Ok(true);
            }
            _ => {}
        }
        self.read_pool().with_conn(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM messages
                    WHERE account_id = ?1 AND body_cache_state < ?2 AND orphaned_at_ms IS NULL
                 )",
                params![account_id.to_string(), BodyCacheState::BodyCached.as_i64()],
                |r| r.get(0),
            )?)
        })
    }

    /// Unlinks local mail from a server the account no longer uses. The mail itself stays.
    pub fn forget_server_copies(&self, account_id: AccountId) -> StoreResult<()> {
        self.writer().transact(move |tx| {
            tx.execute(
                "DELETE FROM message_copies WHERE collection_id IN
                     (SELECT id FROM collections WHERE account_id = ?1)",
                [account_id.to_string()],
            )?;
            Ok(((), Vec::new()))
        })
    }

    /// The copies a triage mutation applies to, grouped by folder. An empty list means that the
    /// server already is as requested.
    pub fn copies_for_op(&self, op: &OutboxOp) -> StoreResult<Vec<FolderCopies>> {
        let Some((thread_ids, scope)) = scope_of(op) else {
            return Ok(Vec::new());
        };
        self.read_pool().with_conn(|conn| {
            let mut by_folder: BTreeMap<String, Vec<CopyRef>> = BTreeMap::new();
            for thread_id in thread_ids {
                for member in members_in_scope(conn, *thread_id, MemberSource::ServerCopies, scope)?
                {
                    let copies = by_folder.entry(member.collection_remote_id).or_default();
                    copies.extend(member.uids.iter().map(|uid| CopyRef {
                        uid: *uid,
                        rfc_message_id: member.rfc_message_id.clone(),
                        is_draft: member.is_draft,
                        is_sent: member.is_sent,
                    }));
                }
            }
            Ok(by_folder
                .into_iter()
                .map(|(collection_remote_id, copies)| FolderCopies {
                    collection_remote_id,
                    copies,
                })
                .collect())
        })
    }

    /// The server copies a queued outbox mutation applies to, grouped by folder.
    /// Non-delete mutations select target messages from the pre-mutation thread snapshot scope
    /// before filtering live server copies (never falling back onto live Sent copies unless the
    /// snapshot itself selected Sent); permanent deletions fail closed against the exact snapshot
    /// folder membership.
    pub fn copies_for_mutation(&self, mutation_id: MutationId) -> StoreResult<Vec<FolderCopies>> {
        self.read_pool().with_conn(|conn| {
            let row: Option<(String, String)> = conn
                .query_row(
                    "SELECT op_json, undo_snapshot_json FROM outbox_mutations WHERE id = ?1",
                    [mutation_id.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((op_json, snapshot_json)) = row else {
                return Ok(Vec::new());
            };
            let op: OutboxOp = parse_json(&op_json)?;
            let snapshot: UndoSnapshot = parse_json(&snapshot_json)?;
            let Some((thread_ids, scope)) = scope_of(&op) else {
                return Ok(Vec::new());
            };

            let mut by_folder: BTreeMap<String, Vec<CopyRef>> = BTreeMap::new();
            for &thread_id in thread_ids {
                let matching_snapshot = match &snapshot {
                    UndoSnapshot::Thread(snap) if snap.thread_id == thread_id => Some(snap),
                    _ => None,
                };
                let members = if matches!(scope, MemberScope::Delete) {
                    let Some(snap) = matching_snapshot else {
                        continue;
                    };
                    let allowed: BTreeSet<(String, CollectionId)> =
                        filter_members_in_scope(snapshot_thread_members(conn, snap)?, scope)
                            .into_iter()
                            .map(|member| (member.message_id, member.collection_id))
                            .collect();
                    let filed_in_snap: BTreeSet<MessageId> =
                        snap.folders.iter().map(|(mid, _)| *mid).collect();
                    let unfiled_in_snap: BTreeSet<String> = snap
                        .message_flags
                        .iter()
                        .filter(|flag| !filed_in_snap.contains(&flag.message_id))
                        .map(|flag| flag.message_id.to_string())
                        .collect();
                    if allowed.is_empty() && unfiled_in_snap.is_empty() {
                        continue;
                    }
                    thread_members(conn, thread_id, MemberSource::ServerCopies)?
                        .into_iter()
                        .filter(|member| {
                            allowed.contains(&(member.message_id.clone(), member.collection_id))
                                || (allowed.is_empty()
                                    && member.is_draft
                                    && unfiled_in_snap.contains(&member.message_id))
                        })
                        .collect()
                } else {
                    let live_members = thread_members(conn, thread_id, MemberSource::ServerCopies)?;
                    if let Some(snap) = matching_snapshot {
                        let filed_in_snap: BTreeSet<MessageId> =
                            snap.folders.iter().map(|(mid, _)| *mid).collect();
                        let mut unfiled_in_snap: BTreeSet<String> = BTreeSet::new();
                        let mut has_unfiled_non_draft = false;
                        let mut draft_stmt =
                            conn.prepare("SELECT is_draft FROM messages WHERE id = ?1")?;
                        for flag in &snap.message_flags {
                            if !filed_in_snap.contains(&flag.message_id) {
                                let mid = flag.message_id.to_string();
                                let is_draft = draft_stmt
                                    .query_row([&mid], |r| r.get::<_, bool>(0))
                                    .optional()?
                                    .unwrap_or(false);
                                if !is_draft {
                                    has_unfiled_non_draft = true;
                                }
                                unfiled_in_snap.insert(mid);
                            }
                        }

                        let mut snap_chosen =
                            filter_members_in_scope(snapshot_thread_members(conn, snap)?, scope);
                        if has_unfiled_non_draft
                            && matches!(
                                scope,
                                MemberScope::Trash | MemberScope::Move { from: &[], .. }
                            )
                        {
                            snap_chosen.retain(|member| member.role != Some(SystemRole::Sent));
                        }
                        let snapshot_selected_sent = snap_chosen
                            .iter()
                            .any(|member| member.role == Some(SystemRole::Sent));
                        let mut target_ids: BTreeSet<String> = snap_chosen
                            .iter()
                            .map(|member| member.message_id.clone())
                            .collect();
                        target_ids.extend(unfiled_in_snap);

                        let candidates: Vec<FolderMember> = live_members
                            .iter()
                            .filter(|member| {
                                target_ids.contains(&member.message_id)
                                    && (snapshot_selected_sent
                                        || member.role != Some(SystemRole::Sent))
                            })
                            .cloned()
                            .collect();
                        let chosen = filter_members_in_scope(candidates, scope);
                        if chosen.is_empty()
                            && snap_chosen.is_empty()
                            && matches!(scope, MemberScope::Untrash | MemberScope::NotSpam)
                        {
                            filter_members_in_scope(live_members, scope)
                        } else {
                            chosen
                        }
                    } else {
                        filter_members_in_scope(live_members, scope)
                    }
                };

                for member in members {
                    let copies = by_folder.entry(member.collection_remote_id).or_default();
                    copies.extend(member.uids.iter().map(|uid| CopyRef {
                        uid: *uid,
                        rfc_message_id: member.rfc_message_id.clone(),
                        is_draft: member.is_draft,
                        is_sent: member.is_sent,
                    }));
                }
            }
            Ok(by_folder
                .into_iter()
                .map(|(collection_remote_id, copies)| FolderCopies {
                    collection_remote_id,
                    copies,
                })
                .collect())
        })
    }

    /// The server-assigned remote IDs of every message in `thread_ids`.
    pub fn resolve_thread_message_remote_ids(
        &self,
        thread_ids: &[ThreadId],
    ) -> StoreResult<Vec<String>> {
        self.read_pool().with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT remote_id FROM messages WHERE thread_id = ?1")?;
            let mut remote_ids = Vec::new();
            for thread_id in thread_ids {
                let rows = stmt.query_map([thread_id.to_string()], |r| r.get::<_, String>(0))?;
                for remote_id in rows {
                    let remote_id = remote_id?;
                    if is_server_assigned(&remote_id) && !remote_ids.contains(&remote_id) {
                        remote_ids.push(remote_id);
                    }
                }
            }
            Ok(remote_ids)
        })
    }

    /// The server-assigned remote IDs of messages in `collection_id` for `thread_ids`.
    pub fn resolve_collection_message_remote_ids(
        &self,
        collection_id: CollectionId,
        thread_ids: &[ThreadId],
    ) -> StoreResult<Vec<String>> {
        self.read_pool().with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT m.remote_id FROM message_collections mc
                 JOIN messages m ON m.id = mc.message_id
                 WHERE mc.collection_id = ?1 AND m.thread_id = ?2",
            )?;
            let mut remote_ids = Vec::new();
            for thread_id in thread_ids {
                let rows = stmt
                    .query_map([collection_id.to_string(), thread_id.to_string()], |r| {
                        r.get::<_, String>(0)
                    })?;
                for remote_id in rows {
                    let remote_id = remote_id?;
                    if is_server_assigned(&remote_id) && !remote_ids.contains(&remote_id) {
                        remote_ids.push(remote_id);
                    }
                }
            }
            Ok(remote_ids)
        })
    }

    /// The UIDs, in one folder, of the messages of `thread_ids`.
    pub fn copies_in_collection(
        &self,
        collection_id: CollectionId,
        thread_ids: &[ThreadId],
    ) -> StoreResult<Vec<u32>> {
        self.read_pool().with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT copy.imap_uid FROM message_copies copy
                 JOIN messages m ON m.id = copy.message_id
                 WHERE copy.collection_id = ?1 AND m.thread_id = ?2",
            )?;
            let mut uids = Vec::new();
            for thread_id in thread_ids {
                let rows = stmt
                    .query_map([collection_id.to_string(), thread_id.to_string()], |r| {
                        r.get::<_, u32>(0)
                    })?;
                for uid in rows {
                    uids.push(uid?);
                }
            }
            Ok(uids)
        })
    }

    /// Where to download a message that has no body here yet. `None` when it has one, or when no
    /// server holds it.
    pub fn undownloaded_message(
        &self,
        message_id: MessageId,
    ) -> StoreResult<Option<RemoteMessageRef>> {
        self.read_pool().with_conn(|conn| {
            let row: Option<(String, Option<String>, i64)> = conn
                .query_row(
                    "SELECT m.remote_id, t.remote_thread_id, m.body_cache_state
                     FROM messages m JOIN threads t ON t.id = m.thread_id
                     WHERE m.id = ?1",
                    [message_id.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((remote_id, remote_thread_id, cache_state)) = row else {
                return Ok(None);
            };
            if BodyCacheState::try_from(cache_state)? == BodyCacheState::BodyCached {
                return Ok(None);
            }
            server_message_ref(conn, message_id, remote_id, remote_thread_id)
        })
    }

    pub fn message_remote_ids_for_mutation(
        &self,
        mutation_id: MutationId,
    ) -> StoreResult<Vec<String>> {
        Ok(self
            .mutation_target_messages(mutation_id)?
            .into_iter()
            .map(|target| target.remote_id)
            .collect())
    }

    pub fn mutation_target_messages(
        &self,
        mutation_id: MutationId,
    ) -> StoreResult<Vec<MutationTargetMessage>> {
        self.read_pool().with_conn(|conn| {
            let row: Option<(String, String)> = conn
                .query_row(
                    "SELECT op_json, undo_snapshot_json FROM outbox_mutations WHERE id = ?1",
                    [mutation_id.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((op_json, snapshot_json)) = row else {
                return Ok(Vec::new());
            };
            let op: OutboxOp = parse_json(&op_json)?;
            let snapshot: UndoSnapshot = parse_json(&snapshot_json)?;

            match &op {
                OutboxOp::SetReadState { message_ids, .. }
                | OutboxOp::SetStarredState { message_ids, .. } => {
                    return Ok(remote_ids_of_messages(conn, message_ids)?
                        .into_iter()
                        .map(|remote_id| MutationTargetMessage {
                            remote_id,
                            is_draft: false,
                            is_sent: false,
                        })
                        .collect());
                }
                OutboxOp::EmptyCollection {
                    collection_id,
                    thread_ids,
                    ..
                } => {
                    let mut stmt = conn.prepare(
                        "SELECT m.remote_id, m.is_draft, m.from_addr_json, a.primary_email
                         FROM message_collections mc
                         JOIN messages m ON m.id = mc.message_id
                         JOIN accounts a ON a.id = m.account_id
                         WHERE mc.collection_id = ?1 AND m.thread_id = ?2",
                    )?;
                    let mut out = Vec::new();
                    let mut seen = BTreeSet::new();
                    let col_key = collection_id.to_string();
                    for thread_id in thread_ids {
                        let rows = stmt.query_map([&col_key, &thread_id.to_string()], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, bool>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                            ))
                        })?;
                        for row in rows {
                            let (remote_id, is_draft, from_json, primary_email) = row?;
                            if is_server_assigned(&remote_id) && seen.insert(remote_id.clone()) {
                                let is_sent =
                                    is_sent_from_account(is_draft, &from_json, &primary_email);
                                out.push(MutationTargetMessage {
                                    remote_id,
                                    is_draft,
                                    is_sent,
                                });
                            }
                        }
                    }
                    return Ok(out);
                }
                OutboxOp::UpsertDraft { .. }
                | OutboxOp::DeleteDraft { .. }
                | OutboxOp::SendMessage { .. } => return Ok(Vec::new()),
                _ => {}
            }

            let Some((thread_ids, scope)) = scope_of(&op) else {
                return Ok(Vec::new());
            };

            let mut out = Vec::new();
            let mut seen = BTreeSet::new();
            for &thread_id in thread_ids {
                let matching_snapshot = match &snapshot {
                    UndoSnapshot::Thread(snap) if snap.thread_id == thread_id => Some(snap),
                    _ => None,
                };
                let pre_mutation_members = if let Some(snap) = matching_snapshot {
                    snapshot_thread_members(conn, snap)?
                } else if matches!(scope, MemberScope::Delete) {
                    continue;
                } else {
                    let server = thread_members(conn, thread_id, MemberSource::ServerCopies)?;
                    if !server.is_empty() {
                        server
                    } else {
                        thread_members(conn, thread_id, MemberSource::ShownFolders)?
                    }
                };
                let chosen = filter_members_in_scope(pre_mutation_members, scope);
                for member in &chosen {
                    if is_server_assigned(&member.remote_id)
                        && seen.insert(member.remote_id.clone())
                    {
                        out.push(MutationTargetMessage {
                            remote_id: member.remote_id.clone(),
                            is_draft: member.is_draft,
                            is_sent: member.is_sent,
                        });
                    }
                }
                if let Some(snap) = matching_snapshot
                    && (matches!(scope, MemberScope::Trash | MemberScope::Spam)
                        || (matches!(scope, MemberScope::Delete) && chosen.is_empty()))
                {
                    for draft in unfiled_draft_targets(conn, snap)? {
                        if seen.insert(draft.remote_id.clone()) {
                            out.push(draft);
                        }
                    }
                }
            }
            Ok(out)
        })
    }

    pub fn mutation_account_and_created_at(
        &self,
        mutation_id: MutationId,
    ) -> StoreResult<Option<(AccountId, DateTime<Utc>)>> {
        self.read_pool().with_conn(|conn| {
            let row: Option<(String, i64)> = conn
                .query_row(
                    "SELECT account_id, created_at_ms FROM outbox_mutations WHERE id = ?1",
                    [mutation_id.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            row.map(|(aid, created_at_ms)| {
                let account_id: AccountId = parse_id(aid)?;
                let created_at =
                    DateTime::from_timestamp_millis(created_at_ms).unwrap_or_else(Utc::now);
                Ok((account_id, created_at))
            })
            .transpose()
        })
    }

    pub fn outbox_mutation_thread_ids(
        &self,
        mutations: &[OutboxMutation],
    ) -> StoreResult<HashMap<MutationId, Vec<ThreadId>>> {
        self.read_pool().with_conn(|conn| {
            let mut result = HashMap::with_capacity(mutations.len());
            let mut msg_stmt = conn.prepare("SELECT thread_id FROM messages WHERE id = ?1")?;
            let mut snap_stmt =
                conn.prepare("SELECT undo_snapshot_json FROM outbox_mutations WHERE id = ?1")?;
            for mutation in mutations {
                let mut threads: Vec<ThreadId> = Vec::new();
                match &mutation.op {
                    OutboxOp::SetThreadsDone { thread_ids, .. }
                    | OutboxOp::MoveThreads { thread_ids, .. }
                    | OutboxOp::TrashThreads { thread_ids }
                    | OutboxOp::UntrashThreads { thread_ids, .. }
                    | OutboxOp::SetThreadsSpam { thread_ids, .. }
                    | OutboxOp::DeleteThreadsForever { thread_ids }
                    | OutboxOp::EmptyCollection { thread_ids, .. } => {
                        threads.extend(thread_ids.iter().copied());
                    }
                    OutboxOp::UpsertDraft {
                        draft_message_id, ..
                    } => {
                        if let Some(tid) = msg_stmt
                            .query_row([draft_message_id.to_string()], |r| r.get::<_, String>(0))
                            .optional()?
                        {
                            threads.push(parse_id(tid)?);
                        }
                    }
                    OutboxOp::DeleteDraft {
                        draft_message_id, ..
                    } => {
                        if let Some(tid) = msg_stmt
                            .query_row([draft_message_id.to_string()], |r| r.get::<_, String>(0))
                            .optional()?
                        {
                            threads.push(parse_id(tid)?);
                        } else if let Some(snap_json) = snap_stmt
                            .query_row([mutation.id.to_string()], |r| r.get::<_, String>(0))
                            .optional()?
                            && let Ok(UndoSnapshot::DraftThread { thread_id }) =
                                parse_json::<UndoSnapshot>(&snap_json)
                        {
                            threads.push(thread_id);
                        }
                    }
                    OutboxOp::SendMessage {
                        optimistic_message_id,
                        ..
                    } => {
                        if let Some(tid) = msg_stmt
                            .query_row([optimistic_message_id.to_string()], |r| {
                                r.get::<_, String>(0)
                            })
                            .optional()?
                        {
                            threads.push(parse_id(tid)?);
                        }
                    }
                    OutboxOp::SetReadState { message_ids, .. }
                    | OutboxOp::SetStarredState { message_ids, .. } => {
                        for message_id in message_ids {
                            if let Some(tid) = msg_stmt
                                .query_row([message_id.to_string()], |r| r.get::<_, String>(0))
                                .optional()?
                            {
                                let tid = parse_id(tid)?;
                                if !threads.contains(&tid) {
                                    threads.push(tid);
                                }
                            }
                        }
                    }
                }
                if !threads.is_empty() {
                    result.insert(mutation.id, threads);
                }
            }
            Ok(result)
        })
    }

    /// Where the server holds a message, whether or not its body is stored here.
    pub fn remote_message_ref(
        &self,
        message_id: MessageId,
    ) -> StoreResult<Option<RemoteMessageRef>> {
        self.read_pool().with_conn(|conn| {
            let row: Option<(String, Option<String>)> = conn
                .query_row(
                    "SELECT m.remote_id, t.remote_thread_id
                     FROM messages m JOIN threads t ON t.id = m.thread_id
                     WHERE m.id = ?1",
                    [message_id.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match row {
                Some((remote_id, remote_thread_id)) => {
                    server_message_ref(conn, message_id, remote_id, remote_thread_id)
                }
                None => Ok(None),
            }
        })
    }

    pub fn messages_missing_calendar_invites(
        &self,
        account_id: AccountId,
        limit: usize,
    ) -> StoreResult<Vec<MessageId>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        self.read_pool().with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT m.id
                 FROM messages m
                 JOIN attachments a ON a.message_id = m.id
                 LEFT JOIN invite_links il ON il.message_id = m.id
                 WHERE m.account_id = ?1
                   AND m.body_cache_state = ?2
                   AND m.is_draft = 0
                   AND m.orphaned_at_ms IS NULL
                   AND a.is_calendar_invite = 1
                   AND il.message_id IS NULL
                 ORDER BY m.received_at_ms DESC
                 LIMIT ?3",
            )?;
            let rows = stmt
                .query_map(
                    params![
                        account_id.to_string(),
                        BodyCacheState::BodyCached.as_i64(),
                        limit_i64,
                    ],
                    |r| r.get::<_, String>(0),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().map(parse_id).collect()
        })
    }
}

fn server_message_ref(
    conn: &Connection,
    message_id: MessageId,
    remote_id: String,
    remote_thread_id: Option<String>,
) -> StoreResult<Option<RemoteMessageRef>> {
    if let Some(copy_id) = copy_ids_of_message(conn, &message_id.to_string())?
        .into_iter()
        .next()
    {
        let copy = pigeon_core::model::parse_imap_copy_id(&copy_id)
            .map(|(folder, uid)| (folder.to_string(), uid));
        return Ok(Some(RemoteMessageRef {
            remote_id: copy_id,
            remote_thread_id,
            collection_remote_id: copy.as_ref().map(|(folder, _)| folder.clone()),
            imap_uid: copy.map(|(_, uid)| uid),
        }));
    }
    Ok(is_server_assigned(&remote_id).then_some(RemoteMessageRef {
        remote_id,
        remote_thread_id,
        collection_remote_id: None,
        imap_uid: None,
    }))
}

pub(crate) fn remote_ids_of_messages(
    conn: &Connection,
    message_ids: &[MessageId],
) -> StoreResult<Vec<String>> {
    let mut remote_ids = Vec::with_capacity(message_ids.len());
    for message_id in message_ids {
        let message_id = message_id.to_string();
        let copies = copy_ids_of_message(conn, &message_id)?;
        if !copies.is_empty() {
            remote_ids.extend(copies);
            continue;
        }
        let remote_id: Option<String> = conn
            .query_row(
                "SELECT remote_id FROM messages WHERE id = ?1",
                [&message_id],
                |r| r.get(0),
            )
            .optional()?;
        remote_ids.extend(remote_id.filter(|remote_id| is_server_assigned(remote_id)));
    }
    Ok(remote_ids)
}

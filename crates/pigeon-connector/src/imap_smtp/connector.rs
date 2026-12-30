use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use async_trait::async_trait;
use imap_codec::imap_types::flag::Flag;
use pigeon_core::mime::{
    classify_attachment_is_inline, decode_text_bytes, extract_html_referenced_cids,
    fallback_attachment_filename, parse_mime_message, sniff_html_meta_charset,
};
use pigeon_core::model::{
    AccountIdentity, AppendedCopy, AutoSaveSentBehavior, BackfillOutcome, BackfillRequest,
    DeferredAttachmentMeta, FolderMove, FolderPath, FolderUids, HydratedPayload, HydrationMode,
    ImapFolderCursor, MovedUid, MutationId, MutationReceipt, ProviderCapabilities,
    PushTransportMode, RemoteCollection, RemoteMessageRef, SyncCursor, SyncDeltaItem, SyncProgress,
    SystemRole, imap_copy_id, parse_imap_copy_id,
};
use pigeon_store::{CopyFlags, FolderCopies, MessageIdentity};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::driver::{
    AccountSyncDriver, ConnectorError, MailStorePort, PullOutcome, PullScope, RealtimeWakeReason,
    RemoteAttachmentPayload, RemoteAttachmentRef, RemoteMutation, RemoteSearchQuery, SyncContext,
    SyntheticCalendarPart, decode_transfer_encoding, folder_sync_rank, push_deduped_calendar_part,
    synthesize_body_only_rfc5322,
};
use crate::imap_smtp::client::{FolderChanges, ImapSession};
use crate::imap_smtp::config::{ImapAuth, ImapSmtpConfig};
use crate::imap_smtp::folders::{PersonalNamespace, archive_folder, folder_with_role};
use crate::imap_smtp::protocol::{FetchedMessageItem, FolderStatus, ImapBodyPartPlan};
use crate::imap_smtp::sent_dedup::SentDedupTracker;
use crate::imap_smtp::smtp::send_raw_smtp;

const INBOX: &str = "INBOX";
/// How many messages are looked up at a time. A waiting request gets its turn in between.
const HEADER_CHUNK: usize = 50;
const BODY_CHUNK: usize = 25;
const BODY_CHUNK_BYTES: u64 = 8 * 1024 * 1024;
const DELETE_CHUNK: usize = 500;

pub struct ImapSmtpConnector {
    config: ImapSmtpConfig,
    auth: ImapAuth,
    capabilities: ProviderCapabilities,
    sent_dedup: SentDedupTracker,
    /// The signed-in connection, kept between calls. A call takes it out, so a call that is
    /// dropped halfway also drops a connection that is out of step.
    session: Option<ImapSession>,
    folders: Vec<RemoteCollection>,
    namespace: PersonalNamespace,
    /// Each folder as it was when it was last read.
    folder_statuses: HashMap<String, FolderStatus>,
    sleep_wake_rx: Option<async_channel::Receiver<()>>,
    push_mode_sink: Option<Arc<AtomicU8>>,
}

/// How many of the messages to add come with their body, and whether adding them may stop early.
#[derive(Debug, Clone, Copy)]
struct IntakePlan {
    with_body: usize,
    may_yield: bool,
}

struct FolderProgress {
    folder: String,
    base_synced: u32,
    total_messages: Option<u32>,
    folders_done: u16,
    folders_total: u16,
}

impl FolderProgress {
    fn at(&self, added: u32) -> SyncProgress {
        let synced = self.base_synced.saturating_add(added);
        let synced_messages = match self.total_messages {
            Some(total) => synced.min(total),
            None => synced,
        };
        SyncProgress {
            folder: Some(self.folder.clone()),
            synced_messages,
            total_messages: self.total_messages,
            folders_done: self.folders_done,
            folders_total: self.folders_total,
        }
    }
}

impl ImapSmtpConnector {
    pub fn new(config: ImapSmtpConfig, auth: ImapAuth) -> Self {
        let sent_dedup = match config.auto_save_sent_override {
            Some(behavior) => {
                SentDedupTracker::with_behavior(behavior, config.sent_self_heal_window)
            }
            None => {
                SentDedupTracker::for_smtp_host(&config.smtp_host, config.sent_self_heal_window)
            }
        };
        let mut capabilities = ProviderCapabilities::imap_smtp_default();
        capabilities.smtp_auto_saves_to_sent = sent_dedup.behavior();

        Self {
            config,
            auth,
            capabilities,
            sent_dedup,
            session: None,
            folders: Vec::new(),
            namespace: PersonalNamespace::default(),
            folder_statuses: HashMap::new(),
            sleep_wake_rx: None,
            push_mode_sink: None,
        }
    }

    pub fn with_sleep_wake_receiver(mut self, rx: async_channel::Receiver<()>) -> Self {
        self.sleep_wake_rx = Some(rx);
        self
    }

    async fn take_session(&mut self) -> Result<ImapSession, ConnectorError> {
        let mut has_slept = false;
        if let Some(rx) = &self.sleep_wake_rx {
            while rx.try_recv().is_ok() {
                has_slept = true;
            }
        }
        if has_slept {
            self.session = None;
        }
        if let Some(session) = self.session.take() {
            return Ok(session);
        }
        let session = ImapSession::connect(&self.config, &self.auth).await?;
        self.capabilities = session
            .capabilities()
            .to_provider_capabilities(self.sent_dedup.behavior());
        Ok(session)
    }

    fn keep_session(&mut self, session: ImapSession) {
        if !session.is_broken() {
            self.session = Some(session);
        }
    }

    fn sync_capabilities_sent_behavior(&mut self) {
        self.capabilities.smtp_auto_saves_to_sent = self.sent_dedup.behavior();
    }

    async fn refresh_folders(&mut self, session: &mut ImapSession) -> Result<(), ConnectorError> {
        (self.folders, self.namespace) = session.list_folders().await?;
        Ok(())
    }

    fn system_folder(&self, role: SystemRole) -> Option<&RemoteCollection> {
        match role {
            SystemRole::Archive => archive_folder(&self.folders),
            role => folder_with_role(&self.folders, role),
        }
    }

    /// The folder for a role, and the folder itself when it is new to the store. A missing one is
    /// created below the user's own namespace.
    async fn ensure_folder(
        &mut self,
        session: &mut ImapSession,
        role: SystemRole,
    ) -> Result<(String, Option<RemoteCollection>), ConnectorError> {
        if let Some(folder) = self.system_folder(role) {
            return Ok((folder.remote_id.clone(), None));
        }
        self.refresh_folders(session).await?;
        if let Some(folder) = self.system_folder(role) {
            return Ok((folder.remote_id.clone(), Some(folder.clone())));
        }
        let name = match role {
            SystemRole::Sent => "Sent",
            SystemRole::Drafts => "Drafts",
            SystemRole::Trash => "Trash",
            SystemRole::Spam => "Junk",
            _ => "Archive",
        };
        let created = RemoteCollection {
            remote_id: self.namespace.wire_name(name),
            display_name: name.to_string(),
            kind: pigeon_core::model::CollectionKind::ImapFolder,
            system_role: Some(role),
            path: FolderPath {
                parents: Vec::new(),
                delimiter: self.namespace.delimiter,
            },
        };
        session.create_mailbox(&created.remote_id).await?;
        self.folders.push(created.clone());
        Ok((created.remote_id.clone(), Some(created)))
    }

    async fn pull_folders(
        &mut self,
        session: &mut ImapSession,
        context: &mut SyncContext<'_>,
        scope: PullScope,
    ) -> Result<PullOutcome, ConnectorError> {
        if self.folders.is_empty() {
            self.refresh_folders(session).await?;
        }
        let mut cursors = match context.cursor {
            SyncCursor::Imap { folders } => folders.clone(),
            SyncCursor::None | SyncCursor::Gmail { .. } | SyncCursor::MicrosoftGraph { .. } => {
                BTreeMap::new()
            }
        };
        cursors.retain(|name, _| self.folders.iter().any(|folder| folder.remote_id == *name));

        let mut folders = self.folders.clone();
        folders.sort_by(|a, b| {
            folder_sync_rank(a.system_role)
                .cmp(&folder_sync_rank(b.system_role))
                .then_with(|| a.remote_id.cmp(&b.remote_id))
        });
        if scope.is_inbox_only() {
            folders.retain(is_inbox_collection);
        } else if scope.is_non_inbox_only() {
            folders.retain(|folder| !is_inbox_collection(folder));
        }

        let folders_total = u16::try_from(folders.len()).unwrap_or(u16::MAX);
        for (index, folder) in folders.iter().enumerate() {
            let name = folder.remote_id.as_str();
            let folders_done = u16::try_from(index).unwrap_or(u16::MAX);
            if index > 0 && context.should_yield() {
                return Ok(PullOutcome {
                    cursor: SyncCursor::Imap { folders: cursors },
                    is_complete: false,
                    deferred_non_inbox: false,
                });
            }
            let pulled = if scope.changed_only()
                && !self.has_changed(session, name, cursors.get(name)).await?
            {
                continue;
            } else {
                self.pull_folder(
                    session,
                    context,
                    folder,
                    cursors.get(name).cloned(),
                    folders_done,
                    folders_total,
                )
                .await
            };
            match pulled {
                Ok(Some(cursor)) => {
                    cursors.insert(name.to_string(), cursor);
                }
                Ok(None) => {
                    return Ok(PullOutcome {
                        cursor: SyncCursor::Imap { folders: cursors },
                        is_complete: false,
                        deferred_non_inbox: false,
                    });
                }
                Err(ConnectorError::Refused(reason)) if name != INBOX && !session.is_broken() => {
                    warn!(folder = %name, %reason, "skipped a folder the server would not open");
                }
                Err(err) => return Err(err),
            }
        }
        if !scope.is_inbox_only() {
            self.remove_sent_duplicates(session).await?;
        }
        Ok(PullOutcome {
            cursor: SyncCursor::Imap { folders: cursors },
            is_complete: true,
            deferred_non_inbox: false,
        })
    }

    /// Asks the server, without selecting the folder, whether it changed since it was last read.
    async fn has_changed(
        &mut self,
        session: &mut ImapSession,
        name: &str,
        cursor: Option<&ImapFolderCursor>,
    ) -> Result<bool, ConnectorError> {
        let Some(cursor) = cursor else {
            return Ok(true);
        };
        if session.is_selected(name) {
            return session.poll_selected().await;
        }
        let status = match session.folder_status(name).await {
            Ok(status) => status,
            Err(ConnectorError::Refused(_)) if !session.is_broken() => return Ok(true),
            Err(err) => return Err(err),
        };
        let is_same = match self.folder_statuses.get(name) {
            Some(last) => last.is_unchanged(&status),
            None => {
                cursor.uid_validity == status.uid_validity
                    && cursor.uid_next == status.uid_next
                    && cursor.highest_modseq.is_some()
                    && cursor.highest_modseq == status.highest_modseq
            }
        };
        if is_same {
            self.folder_statuses.insert(name.to_string(), status);
        }
        Ok(!is_same)
    }

    /// Brings one folder up to date. Returns `None` when it stopped early for another request;
    /// what it added so far is stored, so the next pull continues from there.
    async fn pull_folder(
        &mut self,
        session: &mut ImapSession,
        context: &mut SyncContext<'_>,
        folder: &RemoteCollection,
        cursor: Option<ImapFolderCursor>,
        folders_done: u16,
        folders_total: u16,
    ) -> Result<Option<ImapFolderCursor>, ConnectorError> {
        let name = folder.remote_id.as_str();
        let selected = session.select_folder(name, cursor.as_ref()).await?;
        let uid_validity = selected.uid_validity;
        let cursor = cursor.filter(|cursor| cursor.uid_validity == uid_validity);
        if cursor.is_none() {
            let numbering = SyncDeltaItem::CollectionUidValidityReset {
                collection_remote_id: name.to_string(),
                new_uid_validity: uid_validity,
            };
            context.sink.push_batch(vec![numbering]).await?;
        }
        let known = context
            .store
            .known_copies(context.account_id, name, uid_validity)
            .await?;

        let synced_from = cursor
            .as_ref()
            .and_then(|cursor| Some((cursor, cursor.min_synced_uid?)));
        let (changes, min_synced_uid) = match synced_from {
            Some((cursor, min_synced_uid)) => (
                session
                    .changes_since(&selected, cursor, min_synced_uid, &known)
                    .await?,
                min_synced_uid,
            ),
            None => {
                let live = session.live_uids(None).await?;
                newest_window(&live, &known, self.config.eager_body_messages)
            }
        };

        let gone = changes
            .vanished_uids
            .iter()
            .map(|uid| SyncDeltaItem::MessageDeleted {
                remote_id: imap_copy_id(name, *uid),
            });
        let reflagged =
            changes
                .changed_flags
                .iter()
                .map(|(uid, flags)| SyncDeltaItem::MessageFlagsChanged {
                    remote_id: imap_copy_id(name, *uid),
                    is_unread: flags.is_unread,
                    is_starred: flags.is_starred,
                });
        let items: Vec<SyncDeltaItem> = gone.chain(reflagged).collect();
        if !items.is_empty() {
            context.sink.push_batch(items).await?;
        }

        let total_messages = selected.messages.max(
            u32::try_from(known.len().saturating_add(changes.new_uids.len())).unwrap_or(u32::MAX),
        );
        let base_synced = u32::try_from(known.len())
            .unwrap_or(u32::MAX)
            .min(total_messages);
        let progress = FolderProgress {
            folder: folder.display_name.clone(),
            base_synced,
            total_messages: Some(total_messages),
            folders_done,
            folders_total,
        };
        context.report_progress(progress.at(0)).await;

        let plan = IntakePlan {
            with_body: self.config.eager_body_messages,
            may_yield: true,
        };
        let is_complete = self
            .add_messages(
                session,
                context,
                folder,
                &changes.new_uids,
                plan,
                Some(&progress),
            )
            .await?;
        if !is_complete {
            return Ok(None);
        }
        let added = u32::try_from(changes.new_uids.len()).unwrap_or(u32::MAX);
        let mut done_progress = progress.at(added);
        done_progress.folders_done = folders_done.saturating_add(1).min(folders_total);
        context.report_progress(done_progress).await;
        self.folder_statuses.insert(
            name.to_string(),
            FolderStatus {
                messages: selected.messages,
                uid_next: selected.uid_next,
                uid_validity,
                unseen: None,
                highest_modseq: selected.highest_modseq,
            },
        );
        Ok(Some(ImapFolderCursor {
            uid_validity,
            uid_next: selected.uid_next,
            highest_modseq: selected.highest_modseq,
            min_synced_uid: Some(min_synced_uid),
        }))
    }

    /// Adds messages to the store, given newest first. One that is already stored under another
    /// Fetches message headers (with `BODYSTRUCTURE` for selective part planning). If the server
    /// returns an undecodable `BODYSTRUCTURE` (such as deeply nested multiparts exceeding codec
    /// recursion limits), reconnects and retries without `BODYSTRUCTURE`, falling back to per-UID
    /// raw MIME fetch if needed so a single pathological message never halts IMAP sync.
    async fn fetch_headers_resilient(
        &self,
        session: &mut ImapSession,
        mailbox: &str,
        uids: &[u32],
    ) -> Result<Vec<FetchedMessageItem>, ConnectorError> {
        match session.fetch_headers_by_uids(mailbox, uids).await {
            Ok(items) => Ok(items),
            Err(ConnectorError::Refused(reason)) => {
                warn!(
                    mailbox,
                    uid_count = uids.len(),
                    reason = %reason,
                    "BODYSTRUCTURE header fetch failed; reconnecting and falling back without BODYSTRUCTURE"
                );
                if session.is_broken() {
                    *session = ImapSession::connect(&self.config, &self.auth).await?;
                }
                match session
                    .fetch_headers_without_bodystructure_by_uids(mailbox, uids)
                    .await
                {
                    Ok(items) => Ok(items),
                    Err(ConnectorError::Refused(fallback_err)) => {
                        warn!(
                            mailbox,
                            uid_count = uids.len(),
                            reason = %fallback_err,
                            "batch header fallback failed; retrying per-UID raw MIME fetch"
                        );
                        if session.is_broken() {
                            *session = ImapSession::connect(&self.config, &self.auth).await?;
                        }
                        let mut recovered = Vec::new();
                        for &uid in uids {
                            match session.fetch_bodies_by_uids(mailbox, &[uid]).await {
                                Ok(mut one) => recovered.append(&mut one),
                                Err(ConnectorError::Refused(uid_err)) => {
                                    warn!(
                                        mailbox,
                                        uid,
                                        reason = %uid_err,
                                        "skipping undecodable IMAP message during per-UID recovery"
                                    );
                                    if session.is_broken() {
                                        *session =
                                            ImapSession::connect(&self.config, &self.auth).await?;
                                    }
                                }
                                Err(err) => return Err(err),
                            }
                        }
                        Ok(recovered)
                    }
                    Err(err) => Err(err),
                }
            }
            Err(err) => Err(err),
        }
    }

    /// UID or folder is only linked, never downloaded again. Returns `false` when it stopped early.
    async fn add_messages(
        &mut self,
        session: &mut ImapSession,
        context: &mut SyncContext<'_>,
        folder: &RemoteCollection,
        uids: &[u32],
        plan: IntakePlan,
        progress: Option<&FolderProgress>,
    ) -> Result<bool, ConnectorError> {
        let name = folder.remote_id.as_str();
        let is_drafts = folder.system_role == Some(SystemRole::Drafts);
        let with_body: BTreeSet<u32> = uids.iter().take(plan.with_body).copied().collect();
        let mut processed = 0u32;

        for (index, chunk) in uids.chunks(HEADER_CHUNK).enumerate() {
            if index > 0 && plan.may_yield && context.should_yield() {
                return Ok(false);
            }
            let headers = self.fetch_headers_resilient(session, name, chunk).await?;
            // A draft keeps its Message-ID when another device edits it, so its identity does not
            // tell that its text is current.
            let missing = if is_drafts {
                headers
            } else {
                link_stored_messages(context, name, headers).await?
            };
            let (full, headers_only): (Vec<_>, Vec<_>) = missing
                .into_iter()
                .filter(|item| !item.is_deleted)
                .partition(|item| {
                    is_drafts || item.uid.is_some_and(|uid| with_body.contains(&uid))
                });

            let headers_only: Vec<SyncDeltaItem> = headers_only
                .into_iter()
                .filter_map(|item| message_item(folder, item))
                .collect();
            if !headers_only.is_empty() {
                context.sink.push_batch(headers_only).await?;
            }
            let (selective, whole_body): (Vec<_>, Vec<_>) = full.into_iter().partition(|item| {
                item.body_plan
                    .as_ref()
                    .is_some_and(|plan| !plan.attachment_sections.is_empty())
            });
            for item in selective {
                if let Some(delta) = fetch_selective_body_item(session, folder, &item).await? {
                    context.sink.push_batch(vec![delta]).await?;
                }
            }
            for uids in body_batches(&whole_body) {
                let bodies = session.fetch_bodies_by_uids(name, &uids).await?;
                let items = bodies
                    .into_iter()
                    .filter_map(|item| message_item(folder, item))
                    .collect();
                context.sink.push_batch(items).await?;
            }
            processed = processed.saturating_add(u32::try_from(chunk.len()).unwrap_or(u32::MAX));
            if let Some(progress) = progress {
                context.report_progress(progress.at(processed)).await;
            }
        }
        Ok(true)
    }

    async fn backfill_folder(
        &mut self,
        session: &mut ImapSession,
        context: &mut SyncContext<'_>,
        request: &BackfillRequest,
    ) -> Result<BackfillOutcome, ConnectorError> {
        if self.folders.is_empty() {
            self.refresh_folders(session).await?;
        }
        let name = request.collection_remote_id.as_deref().unwrap_or(INBOX);
        let not_synced =
            || ConnectorError::CursorExpired(format!("{name} must be synced before its backfill"));
        let folder = self
            .folders
            .iter()
            .find(|folder| folder.remote_id == name)
            .cloned()
            .ok_or_else(not_synced)?;
        let SyncCursor::Imap { folders } = context.cursor else {
            return Err(not_synced());
        };
        let cursor = folders.get(name).ok_or_else(not_synced)?;
        let min_synced_uid = cursor.min_synced_uid.ok_or_else(not_synced)?;
        if min_synced_uid <= 1 {
            return Ok(BackfillOutcome {
                fetched_count: 0,
                next_page_token: None,
                min_synced_uid: Some(1),
                exhausted: true,
            });
        }

        let selected = session.select_folder(name, None).await?;
        if selected.uid_validity != cursor.uid_validity {
            return Err(not_synced());
        }
        let older = session.live_uids(Some(min_synced_uid)).await?;
        let limit = usize::try_from(request.max_messages.max(1)).unwrap_or(usize::MAX);
        let window = &older[..older.len().min(limit)];
        let known = context
            .store
            .known_copies(context.account_id, name, selected.uid_validity)
            .await?;
        let new_uids: Vec<u32> = window
            .iter()
            .filter(|uid| !known.contains_key(uid))
            .copied()
            .collect();
        let total_messages = selected
            .messages
            .max(u32::try_from(known.len().saturating_add(older.len())).unwrap_or(u32::MAX));
        let base_synced =
            total_messages.saturating_sub(u32::try_from(older.len()).unwrap_or(u32::MAX));
        let progress = FolderProgress {
            folder: folder.display_name.clone(),
            base_synced,
            total_messages: Some(total_messages),
            folders_done: 0,
            folders_total: 1,
        };
        context.report_progress(progress.at(0)).await;

        let plan = IntakePlan {
            with_body: 0,
            may_yield: false,
        };
        self.add_messages(session, context, &folder, &new_uids, plan, Some(&progress))
            .await?;

        let window_count = u32::try_from(window.len()).unwrap_or(u32::MAX);
        context.report_progress(progress.at(window_count)).await;

        let min_synced_uid = match window.last() {
            Some(lowest) if window.len() < older.len() => *lowest,
            _ => 1,
        };
        Ok(BackfillOutcome {
            fetched_count: u32::try_from(new_uids.len()).unwrap_or(u32::MAX),
            next_page_token: None,
            min_synced_uid: Some(min_synced_uid),
            exhausted: min_synced_uid == 1,
        })
    }

    async fn search_folders(
        &mut self,
        session: &mut ImapSession,
        context: &mut SyncContext<'_>,
        query: &RemoteSearchQuery,
        max_results: usize,
    ) -> Result<Vec<String>, ConnectorError> {
        let SyncCursor::Imap { folders: cursors } = context.cursor else {
            return Ok(Vec::new());
        };
        if self.folders.is_empty() {
            self.refresh_folders(session).await?;
        }
        let mut folders = match folder_with_role(&self.folders, SystemRole::AllMail) {
            Some(all_mail) => vec![all_mail.clone()],
            None => self.folders.clone(),
        };
        folders.retain(|folder| {
            !matches!(
                folder.system_role,
                Some(SystemRole::Spam | SystemRole::Trash | SystemRole::Drafts)
            )
        });
        folders.sort_by(|a, b| {
            folder_sync_rank(a.system_role)
                .cmp(&folder_sync_rank(b.system_role))
                .then_with(|| a.remote_id.cmp(&b.remote_id))
        });

        let mut hits = Vec::new();
        for folder in &folders {
            let name = folder.remote_id.as_str();
            if hits.len() >= max_results {
                break;
            }
            let Some(cursor) = cursors.get(name) else {
                continue;
            };
            let mut uids = match session.search_folder(name, query).await {
                Ok(uids) => uids,
                Err(ConnectorError::Refused(reason)) if !session.is_broken() => {
                    warn!(folder = %name, %reason, "the server could not search a folder");
                    continue;
                }
                Err(err) => return Err(err),
            };
            uids.truncate(max_results - hits.len());
            let known = context
                .store
                .known_copies(context.account_id, name, cursor.uid_validity)
                .await?;
            let new_uids: Vec<u32> = uids
                .iter()
                .filter(|uid| !known.contains_key(uid))
                .copied()
                .collect();
            let plan = IntakePlan {
                with_body: 0,
                may_yield: false,
            };
            self.add_messages(session, context, folder, &new_uids, plan, None)
                .await?;
            hits.extend(uids.iter().map(|uid| imap_copy_id(name, *uid)));
        }
        Ok(hits)
    }

    async fn fetch_body(
        &mut self,
        target: &RemoteMessageRef,
    ) -> Result<FetchedMessageItem, ConnectorError> {
        let (name, uid) = copy_location(target)?;
        let mut session = self.take_session().await?;
        let fetched = session.fetch_bodies_by_uids(&name, &[uid]).await;
        self.keep_session(session);
        fetched?
            .into_iter()
            .find(|item| item.raw_rfc5322.is_some())
            .ok_or_else(|| {
                ConnectorError::Refused("this message is no longer on the server".to_string())
            })
    }

    /// Files copies in another folder with one command for each folder they are in.
    async fn move_copies(
        &mut self,
        session: &mut ImapSession,
        copies: &[FolderCopies],
        target: &str,
    ) -> Result<Vec<FolderMove>, ConnectorError> {
        let mut moves = Vec::new();
        for folder in copies {
            let source = folder.collection_remote_id.as_str();
            if source == target || folder.copies.is_empty() {
                continue;
            }
            let uids: Vec<u32> = folder.copies.iter().map(|copy| copy.uid).collect();
            let copied = session.move_uids(source, target, &uids).await?;
            let mut target_uid_validity = copied.as_ref().map(|copied| copied.uid_validity);
            let new_uids: HashMap<u32, u32> = copied
                .map(|copied| copied.pairs().into_iter().collect())
                .unwrap_or_default();

            let mut moved = Vec::with_capacity(folder.copies.len());
            for copy in &folder.copies {
                let mut target_uid = new_uids.get(&copy.uid).copied();
                if target_uid.is_none()
                    && let Some(message_id) = &copy.rfc_message_id
                {
                    let found = session.search_header_message_id(target, message_id).await?;
                    target_uid = found.last().copied();
                    target_uid_validity = target_uid_validity.or(session.selected_uid_validity());
                }
                moved.push(MovedUid {
                    source: copy.uid,
                    target: target_uid,
                });
            }
            moves.push(FolderMove {
                source_remote_id: source.to_string(),
                target_remote_id: target.to_string(),
                target_uid_validity,
                uids: moved,
            });
        }
        Ok(moves)
    }

    async fn move_to_role(
        &mut self,
        session: &mut ImapSession,
        copies: &[FolderCopies],
        role: SystemRole,
    ) -> Result<MutationReceipt, ConnectorError> {
        if copies.iter().all(|folder| folder.copies.is_empty()) {
            return Ok(MutationReceipt::default());
        }
        let (target, created) = self.ensure_folder(session, role).await?;
        Ok(MutationReceipt {
            moves: self.move_copies(session, copies, &target).await?,
            created_collections: created.into_iter().collect(),
            ..MutationReceipt::default()
        })
    }

    async fn move_restored_copies(
        &mut self,
        session: &mut ImapSession,
        copies: &[FolderCopies],
        regular_role: SystemRole,
    ) -> Result<MutationReceipt, ConnectorError> {
        let mut draft_folders = Vec::new();
        let mut sent_folders = Vec::new();
        let mut regular_folders = Vec::new();
        let restore_sent_to_sent = regular_role == SystemRole::Archive;
        for folder in copies {
            let mut drafts = Vec::new();
            let mut sent = Vec::new();
            let mut regular = Vec::new();
            for copy in &folder.copies {
                if copy.is_draft {
                    drafts.push(copy.clone());
                } else if restore_sent_to_sent && copy.is_sent {
                    sent.push(copy.clone());
                } else {
                    regular.push(copy.clone());
                }
            }
            if !drafts.is_empty() {
                draft_folders.push(FolderCopies {
                    collection_remote_id: folder.collection_remote_id.clone(),
                    copies: drafts,
                });
            }
            if !sent.is_empty() {
                sent_folders.push(FolderCopies {
                    collection_remote_id: folder.collection_remote_id.clone(),
                    copies: sent,
                });
            }
            if !regular.is_empty() {
                regular_folders.push(FolderCopies {
                    collection_remote_id: folder.collection_remote_id.clone(),
                    copies: regular,
                });
            }
        }

        let mut receipt = MutationReceipt::default();
        let merge_receipt = |receipt: &mut MutationReceipt, moved: MutationReceipt| {
            receipt.moves.extend(moved.moves);
            for created in moved.created_collections {
                if !receipt
                    .created_collections
                    .iter()
                    .any(|known| known.remote_id == created.remote_id)
                {
                    receipt.created_collections.push(created);
                }
            }
        };
        if !regular_folders.is_empty() {
            let moved = self
                .move_to_role(session, &regular_folders, regular_role)
                .await?;
            merge_receipt(&mut receipt, moved);
        }
        if !sent_folders.is_empty() {
            if self.folders.is_empty() {
                self.refresh_folders(session).await?;
            }
            let sent_role = if self.system_folder(SystemRole::Sent).is_some() {
                SystemRole::Sent
            } else {
                regular_role
            };
            let moved = self.move_to_role(session, &sent_folders, sent_role).await?;
            merge_receipt(&mut receipt, moved);
        }
        if !draft_folders.is_empty() {
            let moved = self
                .move_to_role(session, &draft_folders, SystemRole::Drafts)
                .await?;
            merge_receipt(&mut receipt, moved);
        }
        Ok(receipt)
    }

    async fn delete_copies(
        &mut self,
        session: &mut ImapSession,
        folder: &str,
        uids: &[u32],
    ) -> Result<FolderUids, ConnectorError> {
        for chunk in uids.chunks(DELETE_CHUNK) {
            session.expunge_uids(folder, chunk).await?;
        }
        Ok(FolderUids {
            collection_remote_id: folder.to_string(),
            uids: uids.to_vec(),
        })
    }

    async fn change_on_server(
        &mut self,
        session: &mut ImapSession,
        mutation: &RemoteMutation,
    ) -> Result<MutationReceipt, ConnectorError> {
        match mutation {
            RemoteMutation::SetReadState {
                remote_message_ids,
                is_unread,
            } => set_flag(session, remote_message_ids, Flag::Seen, !*is_unread).await,
            RemoteMutation::SetStarredState {
                remote_message_ids,
                is_starred,
            } => set_flag(session, remote_message_ids, Flag::Flagged, *is_starred).await,
            RemoteMutation::SetThreadsDone {
                copies, is_done, ..
            } => {
                let role = if *is_done {
                    SystemRole::Archive
                } else {
                    SystemRole::Inbox
                };
                self.move_to_role(session, copies, role).await
            }
            RemoteMutation::TrashThreads { copies, .. } => {
                self.move_to_role(session, copies, SystemRole::Trash).await
            }
            RemoteMutation::UntrashThreads {
                copies,
                restore_to_inbox,
                ..
            } => {
                let role = if *restore_to_inbox {
                    SystemRole::Inbox
                } else {
                    SystemRole::Archive
                };
                self.move_restored_copies(session, copies, role).await
            }
            RemoteMutation::SetThreadsSpam {
                copies, is_spam, ..
            } => {
                if *is_spam {
                    self.move_to_role(session, copies, SystemRole::Spam).await
                } else {
                    self.move_restored_copies(session, copies, SystemRole::Inbox)
                        .await
                }
            }
            RemoteMutation::MoveThreads {
                copies,
                add_collection_remote_ids,
                ..
            } => {
                let Some(target) = add_collection_remote_ids.first() else {
                    return Ok(MutationReceipt::default());
                };
                Ok(MutationReceipt {
                    moves: self.move_copies(session, copies, target).await?,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::DeleteForever { copies, .. } => {
                let mut expunged = Vec::with_capacity(copies.len());
                for folder in copies {
                    let uids: Vec<u32> = folder.copies.iter().map(|copy| copy.uid).collect();
                    expunged.push(
                        self.delete_copies(session, &folder.collection_remote_id, &uids)
                            .await?,
                    );
                }
                Ok(MutationReceipt {
                    expunged,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::EmptyFolder {
                collection_remote_id,
                uids,
                below_uid,
                ..
            } => {
                session.select_folder(collection_remote_id, None).await?;
                let mut doomed: BTreeSet<u32> = uids.iter().copied().collect();
                if *below_uid > 1 {
                    doomed.extend(session.live_uids(Some(*below_uid)).await?);
                }
                let doomed: Vec<u32> = doomed.into_iter().collect();
                let expunged = self
                    .delete_copies(session, collection_remote_id, &doomed)
                    .await?;
                Ok(MutationReceipt {
                    expunged: vec![expunged],
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::UpsertDraft {
                remote_draft_id,
                raw_rfc5322,
                ..
            } => {
                self.upload_draft(session, remote_draft_id.as_deref(), raw_rfc5322)
                    .await
            }
            RemoteMutation::DeleteDraft { remote_draft_id } => {
                if let Some((folder, uid)) = parse_imap_copy_id(remote_draft_id) {
                    session.expunge_uids(folder, &[uid]).await?;
                }
                Ok(MutationReceipt::default())
            }
            RemoteMutation::SendMessage {
                associated_remote_draft_id,
                rfc_message_id,
                raw_rfc5322,
                ..
            } => {
                self.file_sent_copy(
                    session,
                    raw_rfc5322,
                    rfc_message_id,
                    associated_remote_draft_id.as_deref(),
                )
                .await
            }
        }
    }

    async fn upload_draft(
        &mut self,
        session: &mut ImapSession,
        replaced: Option<&str>,
        raw_rfc5322: &[u8],
    ) -> Result<MutationReceipt, ConnectorError> {
        let (drafts, created) = self.ensure_folder(session, SystemRole::Drafts).await?;
        let flags = vec![Flag::Draft, Flag::Seen];
        let appended = session
            .append_message(&drafts, flags, raw_rfc5322.to_vec())
            .await?;
        let appended = match appended {
            Some(appended) => Some(AppendedCopy {
                collection_remote_id: drafts.clone(),
                uid_validity: Some(appended.uid_validity),
                uid: appended.uid,
            }),
            None => {
                let message_id = parse_mime_message(raw_rfc5322)
                    .ok()
                    .and_then(|draft| draft.rfc_message_id);
                match message_id {
                    Some(message_id) => find_copy(session, &drafts, &message_id).await?,
                    None => None,
                }
            }
        };
        if let Some((folder, uid)) = replaced.and_then(parse_imap_copy_id)
            && let Err(err) = session.expunge_uids(folder, &[uid]).await
        {
            if session.is_broken() {
                return Err(err);
            }
            warn!(error = %err, "could not delete the previous version of a draft");
        }
        Ok(MutationReceipt {
            appended,
            created_collections: created.into_iter().collect(),
            ..MutationReceipt::default()
        })
    }

    /// Makes sure that Sent holds exactly one copy of a message that was sent. Some servers save
    /// one themselves, some of them late.
    async fn file_sent_copy(
        &mut self,
        session: &mut ImapSession,
        raw_rfc5322: &[u8],
        rfc_message_id: &str,
        sent_draft: Option<&str>,
    ) -> Result<MutationReceipt, ConnectorError> {
        let (sent, created) = self.ensure_folder(session, SystemRole::Sent).await?;
        let filed_as = |appended: Option<AppendedCopy>| MutationReceipt {
            appended,
            created_collections: created.into_iter().collect(),
            ..MutationReceipt::default()
        };
        if let Some((folder, uid)) = sent_draft.and_then(parse_imap_copy_id)
            && let Err(err) = session.expunge_uids(folder, &[uid]).await
        {
            if session.is_broken() {
                return Err(err);
            }
            warn!(error = %err, "could not delete the draft of a sent message");
        }

        if let Some(copy) = find_copy(session, &sent, rfc_message_id).await? {
            self.sent_dedup.record_probe_found();
            self.sync_capabilities_sent_behavior();
            return Ok(filed_as(Some(copy)));
        }
        let behavior = self.sent_dedup.behavior();
        if behavior != AutoSaveSentBehavior::KnownRequiresAppend {
            for delay in self.config.sent_probe_delays {
                tokio::time::sleep(delay).await;
                if let Some(copy) = find_copy(session, &sent, rfc_message_id).await? {
                    self.sent_dedup.record_probe_found();
                    self.sync_capabilities_sent_behavior();
                    return Ok(filed_as(Some(copy)));
                }
            }
        }
        if behavior == AutoSaveSentBehavior::KnownAutoSaves {
            return Ok(filed_as(None));
        }

        let appended = session
            .append_message(&sent, vec![Flag::Seen], raw_rfc5322.to_vec())
            .await?;
        if behavior == AutoSaveSentBehavior::Unknown {
            self.sent_dedup.record_probe_missed();
            self.sync_capabilities_sent_behavior();
        }
        let copy = match appended {
            Some(appended) => Some(AppendedCopy {
                collection_remote_id: sent.clone(),
                uid_validity: Some(appended.uid_validity),
                uid: appended.uid,
            }),
            None => find_copy(session, &sent, rfc_message_id).await?,
        };
        if let Some(copy) = &copy {
            self.sent_dedup
                .record_client_append(rfc_message_id, copy.uid, Instant::now());
        }
        Ok(filed_as(copy))
    }

    /// Deletes the copy Pigeon put in Sent when the server saved its own one after all.
    async fn remove_sent_duplicates(
        &mut self,
        session: &mut ImapSession,
    ) -> Result<(), ConnectorError> {
        let tracked = self.sent_dedup.active_tracked_message_ids(Instant::now());
        if tracked.is_empty() {
            return Ok(());
        }
        let (sent, _) = self.ensure_folder(session, SystemRole::Sent).await?;
        let mut matches = Vec::with_capacity(tracked.len());
        for message_id in tracked {
            let uids = session.search_header_message_id(&sent, &message_id).await?;
            matches.push((message_id, uids));
        }
        let duplicates = self
            .sent_dedup
            .evaluate_self_healing_duplicates(&matches, Instant::now());
        if !duplicates.is_empty() {
            session.expunge_uids(&sent, &duplicates).await?;
            self.sync_capabilities_sent_behavior();
        }
        Ok(())
    }

    async fn apply_checkpointed(
        &mut self,
        mutation: &RemoteMutation,
        checkpoint: Option<(MutationId, &dyn MailStorePort)>,
    ) -> Result<MutationReceipt, ConnectorError> {
        if let RemoteMutation::SendMessage {
            raw_rfc5322,
            smtp_transmitted: false,
            ..
        } = mutation
        {
            send_raw_smtp(&self.config, &self.auth, raw_rfc5322).await?;
            if let Some((mutation_id, store)) = checkpoint {
                store.mark_send_smtp_transmitted(mutation_id).await?;
            }
        }
        let mut session = self.take_session().await?;
        let receipt = self.change_on_server(&mut session, mutation).await;
        self.keep_session(session);
        match receipt {
            // The recipients have the message, so giving up on its copy must not bring it back
            // as a draft to send again.
            Err(err @ (ConnectorError::Refused(_) | ConnectorError::Permanent(_)))
                if matches!(mutation, RemoteMutation::SendMessage { .. }) =>
            {
                warn!(error = %err, "sent a message, but could not file its copy in Sent");
                Ok(MutationReceipt::default())
            }
            receipt => receipt,
        }
    }
}

fn is_inbox_collection(folder: &RemoteCollection) -> bool {
    folder.system_role == Some(SystemRole::Inbox) || folder.remote_id.eq_ignore_ascii_case(INBOX)
}

/// The newest messages of a folder that was not synced before. Returns them with the UID the
/// folder is complete from.
fn newest_window(
    live: &[u32],
    known: &BTreeMap<u32, CopyFlags>,
    limit: usize,
) -> (FolderChanges, u32) {
    let window = &live[..live.len().min(limit)];
    let min_synced_uid = match window.last() {
        Some(lowest) if window.len() < live.len() => *lowest,
        _ => 1,
    };
    let live: BTreeSet<u32> = live.iter().copied().collect();
    let changes = FolderChanges {
        vanished_uids: known
            .keys()
            .filter(|uid| !live.contains(uid))
            .copied()
            .collect(),
        changed_flags: Vec::new(),
        new_uids: window
            .iter()
            .filter(|uid| !known.contains_key(uid))
            .copied()
            .collect(),
    };
    (changes, min_synced_uid)
}

/// Links the messages the store already has to their copies in `folder`. Returns the others.
async fn link_stored_messages(
    context: &mut SyncContext<'_>,
    folder: &str,
    headers: Vec<FetchedMessageItem>,
) -> Result<Vec<FetchedMessageItem>, ConnectorError> {
    let identities: Vec<MessageIdentity> = headers
        .iter()
        .map(|item| {
            let parsed = item
                .header_bytes
                .as_deref()
                .and_then(|headers| parse_mime_message(headers).ok());
            match parsed {
                Some(parsed) => MessageIdentity {
                    rfc_message_id: parsed.rfc_message_id,
                    header_fingerprint: parsed.header_fingerprint,
                },
                None => MessageIdentity {
                    rfc_message_id: None,
                    header_fingerprint: String::new(),
                },
            }
        })
        .collect();
    let stored = context
        .store
        .find_messages_by_identity(context.account_id, identities)
        .await?;

    let mut located = Vec::new();
    let mut missing = Vec::new();
    for (item, message_id) in headers.into_iter().zip(stored) {
        match (message_id, item.uid) {
            (Some(message_id), Some(uid)) if !item.is_deleted => {
                let flags = item.flags();
                located.push(SyncDeltaItem::MessageLocated {
                    message_id,
                    remote_id: imap_copy_id(folder, uid),
                    is_unread: flags.is_unread,
                    is_starred: flags.is_starred,
                });
            }
            _ => missing.push(item),
        }
    }
    if !located.is_empty() {
        context.sink.push_batch(located).await?;
    }
    Ok(missing)
}

fn message_item(folder: &RemoteCollection, item: FetchedMessageItem) -> Option<SyncDeltaItem> {
    let uid = item.uid?;
    if item.raw_rfc5322.is_none() && item.header_bytes.is_none() {
        return None;
    }
    Some(SyncDeltaItem::MessageUpserted(HydratedPayload {
        remote_id: imap_copy_id(&folder.remote_id, uid),
        remote_thread_id: None,
        collection_remote_ids: vec![folder.remote_id.clone()],
        is_unread: !item.is_seen,
        is_starred: item.is_flagged,
        is_draft: item.is_draft || folder.system_role == Some(SystemRole::Drafts),
        raw_rfc5322: item.raw_rfc5322,
        raw_headers: item.header_bytes,
        snippet: None,
        internal_date: item.internal_date,
        deferred_attachments: Vec::new(),
    }))
}

async fn fetch_selective_body_item(
    session: &mut ImapSession,
    folder: &RemoteCollection,
    header_item: &FetchedMessageItem,
) -> Result<Option<SyncDeltaItem>, ConnectorError> {
    let Some(uid) = header_item.uid else {
        return Ok(None);
    };
    let Some(plan) = header_item.body_plan.as_ref() else {
        return Ok(None);
    };
    let payload = fetch_selective_body_payload(
        session,
        &folder.remote_id,
        folder.system_role == Some(SystemRole::Drafts),
        uid,
        header_item,
        plan,
    )
    .await?;
    Ok(Some(SyncDeltaItem::MessageUpserted(payload)))
}

async fn fetch_selective_body_payload(
    session: &mut ImapSession,
    folder_remote_id: &str,
    is_drafts_folder: bool,
    uid: u32,
    header_item: &FetchedMessageItem,
    plan: &ImapBodyPartPlan,
) -> Result<HydratedPayload, ConnectorError> {
    let section_refs: Vec<&str> = plan
        .body_sections
        .iter()
        .map(|s| s.section.as_str())
        .collect();
    let fetched = if section_refs.is_empty() {
        None
    } else {
        session
            .fetch_body_sections(folder_remote_id, uid, &section_refs, false)
            .await?
    };

    let mut text_plain: Option<String> = None;
    let mut text_html: Option<String> = None;
    let mut calendar_ics: Vec<SyntheticCalendarPart> = Vec::new();
    let mut seen_calendar_ics: HashMap<String, usize> = HashMap::new();
    let mut body_charset_hint = plan
        .body_sections
        .iter()
        .filter_map(|part| part.charset.as_deref())
        .find(|cs| !is_ascii_or_utf8_charset(cs))
        .map(ToString::to_string);

    if let Some(fetched) = &fetched {
        let decoded_sections: Vec<(&crate::imap_smtp::protocol::ImapBodySectionMeta, Vec<u8>)> =
            plan.body_sections
                .iter()
                .filter_map(|part| {
                    let raw = fetched.fetched_sections.get(&part.section)?;
                    Some((part, decode_transfer_encoding(raw, &part.encoding)))
                })
                .collect();

        if body_charset_hint.is_none() {
            body_charset_hint = decoded_sections
                .iter()
                .filter(|(part, _)| part.mime_type == "text/html")
                .find_map(|(_, bytes)| {
                    sniff_html_meta_charset(bytes).filter(|cs| !is_ascii_or_utf8_charset(cs))
                });
        }

        for (part, decoded) in decoded_sections {
            let is_html = part.mime_type == "text/html";
            let text = decode_text_bytes(
                &decoded,
                part.charset.as_deref(),
                is_html,
                body_charset_hint.as_deref(),
            );
            if part.is_calendar {
                push_deduped_calendar_part(
                    &mut calendar_ics,
                    &mut seen_calendar_ics,
                    text,
                    part.method,
                );
            } else if is_html && text_html.is_none() {
                text_html = Some(text);
            } else if part.mime_type == "text/plain" && text_plain.is_none() {
                text_plain = Some(text);
            }
        }
    }

    let headers = extract_raw_header_pairs(
        header_item.header_bytes.as_deref().unwrap_or(&[]),
        body_charset_hint.as_deref(),
    );
    let body_only_eml = synthesize_body_only_rfc5322(
        &headers,
        text_plain.as_deref(),
        text_html.as_deref(),
        &calendar_ics,
    );
    let referenced_cids = text_html
        .as_deref()
        .map(extract_html_referenced_cids)
        .unwrap_or_default();
    let deferred_attachments = plan
        .attachment_sections
        .iter()
        .map(|att| {
            let is_inline = classify_attachment_is_inline(
                &att.mime_type,
                att.disposition,
                att.has_explicit_filename,
                att.content_id.as_deref(),
                att.is_calendar_invite,
                Some(&referenced_cids),
            );
            let filename = if att.has_explicit_filename {
                att.filename.clone()
            } else {
                fallback_attachment_filename(
                    &att.section,
                    &att.mime_type,
                    is_inline,
                    att.is_calendar_invite,
                )
            };
            DeferredAttachmentMeta {
                remote_part_id: format!(
                    "imap:{folder_remote_id}:{uid}:{}:{}",
                    att.section, att.encoding
                ),
                filename,
                mime_type: att.mime_type.clone(),
                byte_size: att.byte_size,
                content_id: att.content_id.clone(),
                is_inline,
                is_calendar_invite: att.is_calendar_invite,
            }
        })
        .collect();

    Ok(HydratedPayload {
        remote_id: imap_copy_id(folder_remote_id, uid),
        remote_thread_id: None,
        collection_remote_ids: vec![folder_remote_id.to_string()],
        is_unread: !header_item.is_seen,
        is_starred: header_item.is_flagged,
        is_draft: header_item.is_draft || is_drafts_folder,
        raw_rfc5322: Some(body_only_eml),
        raw_headers: None,
        snippet: None,
        internal_date: header_item.internal_date,
        deferred_attachments,
    })
}

fn is_ascii_or_utf8_charset(label: &str) -> bool {
    let trimmed = label.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "utf-8" | "utf8" | "us-ascii" | "ascii" | "ansi_x3.4-1968"
    )
}

fn trim_ascii_ws(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |idx| idx + 1);
    &bytes[start..end]
}

fn extract_raw_header_pairs(raw: &[u8], fallback_charset: Option<&str>) -> Vec<(String, String)> {
    let mut raw_pairs: Vec<(String, Vec<u8>)> = Vec::new();
    for raw_line in raw.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() {
            break;
        }
        if matches!(line[0], b' ' | b'\t') {
            if let Some((_, val)) = raw_pairs.last_mut() {
                let trimmed = trim_ascii_ws(line);
                if !trimmed.is_empty() {
                    if !val.is_empty() {
                        val.push(b' ');
                    }
                    val.extend_from_slice(trimmed);
                }
            }
            continue;
        }
        if let Some(colon) = line.iter().position(|&b| b == b':')
            && let Ok(name) = std::str::from_utf8(&line[..colon])
        {
            raw_pairs.push((
                name.trim().to_string(),
                trim_ascii_ws(&line[colon + 1..]).to_vec(),
            ));
        }
    }
    raw_pairs
        .into_iter()
        .map(|(name, raw_val)| {
            (
                name,
                decode_text_bytes(&raw_val, None, false, fallback_charset),
            )
        })
        .collect()
}

fn parse_imap_attachment_locator(part_id: &str) -> Option<(String, u32, String, String)> {
    let rest = part_id.strip_prefix("imap:")?;
    let mut parts = rest.rsplitn(4, ':');
    let encoding = parts.next()?.to_string();
    let section = parts.next()?.to_string();
    let uid: u32 = parts.next()?.parse().ok()?;
    let folder = parts.next()?.to_string();
    if folder.is_empty() || section.is_empty() {
        return None;
    }
    Some((folder, uid, section, encoding))
}

/// Groups messages so that one answer stays small, whatever size single messages have.
fn body_batches(messages: &[FetchedMessageItem]) -> Vec<Vec<u32>> {
    let mut batches: Vec<Vec<u32>> = Vec::new();
    let mut batch_bytes = 0u64;
    for message in messages {
        let Some(uid) = message.uid else {
            continue;
        };
        let bytes = u64::from(message.size.unwrap_or(0));
        match batches.last_mut() {
            Some(batch) if batch.len() < BODY_CHUNK && batch_bytes + bytes <= BODY_CHUNK_BYTES => {
                batch.push(uid);
                batch_bytes += bytes;
            }
            _ => {
                batches.push(vec![uid]);
                batch_bytes = bytes;
            }
        }
    }
    batches
}

async fn set_flag(
    session: &mut ImapSession,
    remote_message_ids: &[String],
    flag: Flag<'static>,
    is_set: bool,
) -> Result<MutationReceipt, ConnectorError> {
    let mut by_folder: BTreeMap<&str, Vec<u32>> = BTreeMap::new();
    for (folder, uid) in remote_message_ids
        .iter()
        .filter_map(|remote_id| parse_imap_copy_id(remote_id))
    {
        by_folder.entry(folder).or_default().push(uid);
    }
    for (folder, uids) in by_folder {
        session
            .store_flags(folder, &uids, is_set, vec![flag.clone()])
            .await?;
    }
    Ok(MutationReceipt::default())
}

async fn find_copy(
    session: &mut ImapSession,
    folder: &str,
    rfc_message_id: &str,
) -> Result<Option<AppendedCopy>, ConnectorError> {
    let uids = session
        .search_header_message_id(folder, rfc_message_id)
        .await?;
    Ok(uids.last().map(|uid| AppendedCopy {
        collection_remote_id: folder.to_string(),
        uid_validity: session.selected_uid_validity(),
        uid: *uid,
    }))
}

fn copy_location(target: &RemoteMessageRef) -> Result<(String, u32), ConnectorError> {
    match (&target.collection_remote_id, target.imap_uid) {
        (Some(folder), Some(uid)) => Ok((folder.clone(), uid)),
        _ => Err(ConnectorError::Permanent(format!(
            "{} has no IMAP folder and UID",
            target.remote_id
        ))),
    }
}

#[async_trait]
impl AccountSyncDriver for ImapSmtpConnector {
    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }

    async fn verify_identity(&mut self) -> Result<AccountIdentity, ConnectorError> {
        let session = self.take_session().await?;
        self.keep_session(session);
        Ok(AccountIdentity {
            primary_email: self.config.account_email.clone(),
            display_name: self.config.account_email.clone(),
            aliases: Vec::new(),
        })
    }

    async fn list_collections(&mut self) -> Result<Vec<RemoteCollection>, ConnectorError> {
        let mut session = self.take_session().await?;
        let listed = self.refresh_folders(&mut session).await;
        self.keep_session(session);
        listed?;
        Ok(self.folders.clone())
    }

    async fn pull_delta(
        &mut self,
        context: &mut SyncContext<'_>,
        scope: PullScope,
    ) -> Result<PullOutcome, ConnectorError> {
        let mut session = self.take_session().await?;
        let outcome = self.pull_folders(&mut session, context, scope).await;
        self.keep_session(session);
        outcome
    }

    async fn backfill_window(
        &mut self,
        context: &mut SyncContext<'_>,
        request: BackfillRequest,
    ) -> Result<BackfillOutcome, ConnectorError> {
        let mut session = self.take_session().await?;
        let outcome = self.backfill_folder(&mut session, context, &request).await;
        self.keep_session(session);
        outcome
    }

    async fn hydrate_message(
        &mut self,
        target: &RemoteMessageRef,
        mode: HydrationMode,
    ) -> Result<HydratedPayload, ConnectorError> {
        let (folder, uid) = copy_location(target)?;
        let is_drafts = self
            .system_folder(SystemRole::Drafts)
            .is_some_and(|drafts| drafts.remote_id == folder);
        match mode {
            HydrationMode::FullRawMime => {
                let mut session = self.take_session().await?;
                let header_fetched = session.fetch_headers_by_uids(&folder, &[uid]).await;
                let header_item = match header_fetched {
                    Ok(items) => items.into_iter().next(),
                    Err(ConnectorError::Refused(reason)) => {
                        warn!(
                            folder = %folder,
                            uid,
                            reason = %reason,
                            "hydrate BODYSTRUCTURE fetch failed; falling back to full raw MIME fetch"
                        );
                        None
                    }
                    Err(err) => {
                        self.keep_session(session);
                        return Err(err);
                    }
                };
                if let Some(ref item) = header_item
                    && let Some(ref plan) = item.body_plan
                    && !plan.attachment_sections.is_empty()
                {
                    let payload = fetch_selective_body_payload(
                        &mut session,
                        &folder,
                        is_drafts,
                        uid,
                        item,
                        plan,
                    )
                    .await;
                    self.keep_session(session);
                    return payload;
                }
                self.keep_session(session);
                let item = self.fetch_body(target).await?;
                Ok(HydratedPayload {
                    remote_id: target.remote_id.clone(),
                    remote_thread_id: None,
                    collection_remote_ids: vec![folder],
                    is_unread: !item.is_seen,
                    is_starred: item.is_flagged,
                    is_draft: item.is_draft || is_drafts,
                    raw_rfc5322: item.raw_rfc5322,
                    raw_headers: item.header_bytes,
                    snippet: None,
                    internal_date: item.internal_date,
                    deferred_attachments: Vec::new(),
                })
            }
            HydrationMode::MetadataOnly => {
                let mut session = self.take_session().await?;
                let fetched = self
                    .fetch_headers_resilient(&mut session, &folder, &[uid])
                    .await;
                self.keep_session(session);
                let item = fetched?.into_iter().next().ok_or_else(|| {
                    ConnectorError::Refused("this message is no longer on the server".to_string())
                })?;
                Ok(HydratedPayload {
                    remote_id: target.remote_id.clone(),
                    remote_thread_id: None,
                    collection_remote_ids: vec![folder],
                    is_unread: !item.is_seen,
                    is_starred: item.is_flagged,
                    is_draft: item.is_draft || is_drafts,
                    raw_rfc5322: item.raw_rfc5322,
                    raw_headers: item.header_bytes,
                    snippet: None,
                    internal_date: item.internal_date,
                    deferred_attachments: Vec::new(),
                })
            }
        }
    }

    async fn fetch_attachment(
        &mut self,
        target: &RemoteMessageRef,
        attachment: &RemoteAttachmentRef,
    ) -> Result<RemoteAttachmentPayload, ConnectorError> {
        if let Some((folder, uid, section, encoding)) =
            parse_imap_attachment_locator(&attachment.part_id)
        {
            let mut session = self.take_session().await?;
            let raw = session.fetch_single_section(&folder, uid, &section).await;
            self.keep_session(session);
            let bytes = decode_transfer_encoding(&raw?, &encoding);
            return Ok(RemoteAttachmentPayload {
                remote_message_id: target.remote_id.clone(),
                remote_attachment_id: attachment.part_id.clone(),
                bytes,
            });
        }

        let raw = self
            .fetch_body(target)
            .await?
            .raw_rfc5322
            .unwrap_or_default();
        let parsed =
            parse_mime_message(&raw).map_err(|err| ConnectorError::Permanent(err.to_string()))?;
        let found = parsed
            .find_attachment(&attachment.part_id, &attachment.filename)
            .ok_or_else(|| {
                ConnectorError::Refused(format!(
                    "{} is no longer in this message",
                    attachment.filename
                ))
            })?;
        Ok(RemoteAttachmentPayload {
            remote_message_id: target.remote_id.clone(),
            remote_attachment_id: attachment.part_id.clone(),
            bytes: found.bytes.clone(),
        })
    }

    async fn search_remote_messages(
        &mut self,
        context: &mut SyncContext<'_>,
        query: &RemoteSearchQuery,
        max_results: usize,
    ) -> Result<Vec<String>, ConnectorError> {
        let mut session = self.take_session().await?;
        let hits = self
            .search_folders(&mut session, context, query, max_results)
            .await;
        self.keep_session(session);
        hits
    }

    async fn apply_mutation(
        &mut self,
        mutation: &RemoteMutation,
    ) -> Result<MutationReceipt, ConnectorError> {
        self.apply_checkpointed(mutation, None).await
    }

    async fn apply_mutation_for_store(
        &mut self,
        mutation_ids: &[MutationId],
        mutation: &RemoteMutation,
        store: &dyn MailStorePort,
    ) -> Result<MutationReceipt, ConnectorError> {
        let checkpoint = mutation_ids.first().copied().map(|id| (id, store));
        self.apply_checkpointed(mutation, checkpoint).await
    }

    async fn wait_for_realtime_wake(
        &mut self,
        cancel: CancellationToken,
    ) -> Result<RealtimeWakeReason, ConnectorError> {
        if let Some(sink) = &self.push_mode_sink {
            sink.store(
                PushTransportMode::ImapIdleConnecting.as_u8(),
                Ordering::Relaxed,
            );
        }
        let mut session = self.take_session().await?;
        let sleep_rx = self.sleep_wake_rx.clone();
        let last_seen = self.folder_statuses.get(INBOX).copied();
        let sink = self.push_mode_sink.clone();
        let reason = session
            .run_idle_once_with_callback(
                INBOX,
                last_seen,
                self.config.idle_refresh_interval,
                cancel,
                sleep_rx.as_ref(),
                false,
                move || {
                    if let Some(sink) = sink {
                        sink.store(PushTransportMode::ImapIdleActive.as_u8(), Ordering::Relaxed);
                    }
                },
            )
            .await;
        self.keep_session(session);
        reason
    }

    fn attach_push_mode_sink(&mut self, sink: Arc<AtomicU8>) {
        self.push_mode_sink = Some(sink);
    }
}

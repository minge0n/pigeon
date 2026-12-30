use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::AtomicU8;
use std::time::Duration;

use async_trait::async_trait;
use pigeon_core::mime::parse_mime_message;
use pigeon_core::model::{
    AccountIdentity, BackfillOutcome, BackfillRequest, DEFAULT_RECENT_FULL_BODY_COUNT,
    HydratedPayload, HydrationMode, MutationId, MutationReceipt, ProviderCapabilities,
    RemoteCollection, RemoteMessageRef, SyncCursor, SyncDeltaItem, SyncProgress, SystemRole,
};
use pigeon_store::MutationTargetMessage;
use tokio_util::sync::CancellationToken;

use crate::driver::{
    AccountSyncDriver, ConnectorError, MailStorePort, PullOutcome, PullScope, RealtimeWakeReason,
    RemoteAttachmentPayload, RemoteAttachmentRef, RemoteMutation, RemoteSearchQuery, SyncContext,
    folder_sync_rank,
};
use crate::google_cal_oauth::BearerTokenProvider;
use crate::imap_smtp::{ImapAuth, ImapIdleConfig, ImapIdleWatcher};
use crate::microsoft_graph::GraphHttpClient;
use crate::microsoft_graph::mail::{
    self, ConversationMessageInfo, GraphMessageItem, MessageMutationOutcome, discover_folders,
    fetch_attachment_bytes, fetch_message_delta_page, fetch_message_full, fetch_message_metadata,
    fetch_messages_hydrated_bounded, fetch_raw_mime, hydrate_graph_message,
    initial_folder_delta_url, list_conversation_messages, list_folder_message_ids, move_message,
    search_messages, send_mime_mail, set_message_flagged, set_message_read, upsert_draft,
};
use crate::microsoft_graph::oauth::{MICROSOFT_GRAPH_BASE_URL, fetch_microsoft_userinfo_from};

const MIME_FETCH_CONCURRENCY: usize = 4;

#[derive(Clone)]
pub struct MicrosoftGraphMailConfig {
    pub account_email: String,
    pub graph_base_url: String,
    pub token_source: Arc<dyn BearerTokenProvider>,
    pub max_inline_retry_wait: Option<Duration>,
    pub recent_full_body_count: usize,
    pub imap_idle: Option<(ImapIdleConfig, Arc<dyn BearerTokenProvider>)>,
}

impl MicrosoftGraphMailConfig {
    pub fn new(
        account_email: impl Into<String>,
        token_source: Arc<dyn BearerTokenProvider>,
    ) -> Self {
        Self {
            account_email: account_email.into(),
            graph_base_url: MICROSOFT_GRAPH_BASE_URL.to_string(),
            token_source,
            max_inline_retry_wait: None,
            recent_full_body_count: DEFAULT_RECENT_FULL_BODY_COUNT as usize,
            imap_idle: None,
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.graph_base_url = base_url.into();
        self
    }

    pub fn with_max_inline_retry_wait(mut self, max_wait: Duration) -> Self {
        self.max_inline_retry_wait = Some(max_wait);
        self
    }

    pub fn with_recent_full_body_count(mut self, count: usize) -> Self {
        self.recent_full_body_count = count;
        self
    }

    pub fn with_imap_idle(
        mut self,
        config: ImapIdleConfig,
        imap_token_source: Arc<dyn BearerTokenProvider>,
    ) -> Self {
        self.imap_idle = Some((config, imap_token_source));
        self
    }
}

pub struct MicrosoftGraphMailDriver {
    account_email: String,
    client: GraphHttpClient,
    token_source: Arc<dyn BearerTokenProvider>,
    capabilities: ProviderCapabilities,
    recent_full_body_count: usize,
    idle_watcher: Option<ImapIdleWatcher>,
    folders: Vec<RemoteCollection>,
    role_to_folder_id: HashMap<SystemRole, String>,
    folder_id_to_role: HashMap<String, SystemRole>,
    total_items_by_folder: HashMap<String, u32>,
}

#[derive(Clone, Copy)]
enum GraphFallbackScope<'a> {
    Done,
    Reopen,
    Trash,
    Untrash,
    Spam,
    NotSpam,
    Move {
        from: &'a [String],
        to: &'a [String],
    },
}

impl MicrosoftGraphMailDriver {
    pub fn new(config: MicrosoftGraphMailConfig) -> Result<Self, ConnectorError> {
        let mut client =
            GraphHttpClient::new(config.graph_base_url, Arc::clone(&config.token_source))?;
        if let Some(max_wait) = config.max_inline_retry_wait {
            client = client.with_max_inline_retry_wait(max_wait);
        }
        let idle_watcher = config.imap_idle.map(|(idle_cfg, imap_token_source)| {
            let auth = ImapAuth::dynamic_xoauth2(idle_cfg.account_email.clone(), imap_token_source);
            ImapIdleWatcher::new("Microsoft", idle_cfg, auth)
        });
        let mut capabilities = ProviderCapabilities::microsoft_graph_default();
        capabilities.supports_push_idle = idle_watcher.is_some();
        Ok(Self {
            account_email: config.account_email,
            client,
            token_source: config.token_source,
            capabilities,
            recent_full_body_count: config.recent_full_body_count,
            idle_watcher,
            folders: Vec::new(),
            role_to_folder_id: HashMap::new(),
            folder_id_to_role: HashMap::new(),
            total_items_by_folder: HashMap::new(),
        })
    }

    pub fn with_sleep_wake_receiver(mut self, rx: async_channel::Receiver<()>) -> Self {
        if let Some(watcher) = &mut self.idle_watcher {
            watcher.set_sleep_wake_receiver(rx);
        }
        self
    }

    fn destination_for_role(&self, role: SystemRole, well_known: &'static str) -> String {
        self.role_to_folder_id
            .get(&role)
            .cloned()
            .unwrap_or_else(|| well_known.to_string())
    }

    fn apply_discovered_folders(&mut self, discovered: mail::DiscoveredFolders) {
        self.folder_id_to_role = discovered
            .collections
            .iter()
            .filter_map(|col| col.system_role.map(|role| (col.remote_id.clone(), role)))
            .collect();
        self.folders = discovered.collections;
        self.role_to_folder_id = discovered.role_to_folder_id;
        self.total_items_by_folder = discovered.total_items_by_folder;
    }

    async fn ensure_folders(&mut self) -> Result<(), ConnectorError> {
        if self.folders.is_empty() {
            let discovered = discover_folders(&self.client).await?;
            self.apply_discovered_folders(discovered);
        }
        Ok(())
    }

    fn filter_fallback_messages(
        &self,
        messages: Vec<ConversationMessageInfo>,
        scope: GraphFallbackScope<'_>,
    ) -> Vec<ConversationMessageInfo> {
        use SystemRole::{Archive, Drafts, Inbox, Sent, Snoozed, Spam, Trash};

        let role_of = |msg: &ConversationMessageInfo| -> Option<SystemRole> {
            msg.parent_folder_id
                .as_deref()
                .and_then(|id| self.folder_id_to_role.get(id).copied())
        };
        let is_kept = |msg: &ConversationMessageInfo| -> bool {
            !msg.is_draft && matches!(role_of(msg), None | Some(Inbox | Archive | Snoozed))
        };
        let first_tier = |pool: &[ConversationMessageInfo],
                          tiers: &[&[SystemRole]]|
         -> Vec<ConversationMessageInfo> {
            let kept: Vec<ConversationMessageInfo> =
                pool.iter().filter(|msg| is_kept(msg)).cloned().collect();
            if !kept.is_empty() {
                return kept;
            }
            tiers
                .iter()
                .map(|roles| {
                    pool.iter()
                        .filter(|msg| role_of(msg).is_some_and(|r| roles.contains(&r)))
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .find(|tier| !tier.is_empty())
                .unwrap_or_default()
        };
        let append_drafts = |mut chosen: Vec<ConversationMessageInfo>,
                             pool: &[ConversationMessageInfo]| {
            for msg in pool {
                if (msg.is_draft || role_of(msg) == Some(Drafts))
                    && !chosen.iter().any(|existing| existing.id == msg.id)
                {
                    chosen.push(msg.clone());
                }
            }
            chosen
        };

        match scope {
            GraphFallbackScope::Done => messages
                .into_iter()
                .filter(|msg| !msg.is_draft && role_of(msg) == Some(Inbox))
                .collect(),
            GraphFallbackScope::Reopen => messages
                .into_iter()
                .filter(|msg| !msg.is_draft && role_of(msg) == Some(Archive))
                .collect(),
            GraphFallbackScope::Untrash => messages
                .into_iter()
                .filter(|msg| role_of(msg) == Some(Trash))
                .collect(),
            GraphFallbackScope::NotSpam => messages
                .into_iter()
                .filter(|msg| role_of(msg) == Some(Spam))
                .collect(),
            GraphFallbackScope::Trash => {
                let pool: Vec<ConversationMessageInfo> = messages
                    .into_iter()
                    .filter(|msg| role_of(msg) != Some(Trash))
                    .collect();
                let chosen = first_tier(&pool, &[&[Spam], &[Sent], &[Drafts]]);
                append_drafts(chosen, &pool)
            }
            GraphFallbackScope::Spam => {
                let pool: Vec<ConversationMessageInfo> = messages
                    .into_iter()
                    .filter(|msg| role_of(msg) != Some(Spam))
                    .collect();
                let chosen = first_tier(&pool, &[&[Trash], &[Drafts]]);
                append_drafts(chosen, &pool)
            }
            GraphFallbackScope::Move { from, to } => {
                let pool: Vec<ConversationMessageInfo> = messages
                    .into_iter()
                    .filter(|msg| {
                        !msg.parent_folder_id
                            .as_deref()
                            .is_some_and(|id| to.iter().any(|dest| dest == id))
                    })
                    .collect();
                if from.is_empty() {
                    first_tier(&pool, &[&[Trash, Spam], &[Sent]])
                } else {
                    pool.into_iter()
                        .filter(|msg| {
                            msg.parent_folder_id
                                .as_deref()
                                .is_some_and(|id| from.iter().any(|src| src == id))
                        })
                        .collect()
                }
            }
        }
    }

    async fn resolve_store_targets(
        &self,
        mutation_ids: &[MutationId],
        store: &dyn MailStorePort,
    ) -> Result<Vec<MutationTargetMessage>, ConnectorError> {
        let mut targets = Vec::new();
        let mut seen = BTreeSet::new();
        for &mutation_id in mutation_ids {
            for target in store.mutation_target_messages(mutation_id).await? {
                if seen.insert(target.remote_id.clone()) {
                    targets.push(target);
                }
            }
        }
        Ok(targets)
    }

    async fn resolve_target_messages(
        &mut self,
        mutation_ids: &[MutationId],
        remote_thread_ids: &[String],
        scope: GraphFallbackScope<'_>,
        store: Option<&dyn MailStorePort>,
    ) -> Result<Vec<MutationTargetMessage>, ConnectorError> {
        if let Some(store) = store
            && !mutation_ids.is_empty()
        {
            return self.resolve_store_targets(mutation_ids, store).await;
        }

        self.ensure_folders().await?;
        let mut targets: Vec<MutationTargetMessage> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for conv_id in remote_thread_ids {
            let msgs = list_conversation_messages(&self.client, conv_id).await?;
            for msg in self.filter_fallback_messages(msgs, scope) {
                if seen.insert(msg.id.clone()) {
                    targets.push(MutationTargetMessage {
                        remote_id: msg.id,
                        is_draft: msg.is_draft,
                        is_sent: false,
                    });
                }
            }
        }
        Ok(targets)
    }

    async fn apply_mutation_inner(
        &mut self,
        mutation_ids: &[MutationId],
        mutation: &RemoteMutation,
        store: Option<&dyn MailStorePort>,
    ) -> Result<MutationReceipt, ConnectorError> {
        match mutation {
            RemoteMutation::SetThreadsDone {
                remote_thread_ids,
                is_done,
                ..
            } => {
                let scope = if *is_done {
                    GraphFallbackScope::Done
                } else {
                    GraphFallbackScope::Reopen
                };
                let targets = self
                    .resolve_target_messages(mutation_ids, remote_thread_ids, scope, store)
                    .await?;
                let destination = if *is_done {
                    self.destination_for_role(SystemRole::Archive, "archive")
                } else {
                    self.destination_for_role(SystemRole::Inbox, "inbox")
                };
                let mut deleted_remote_ids = Vec::new();
                for target in targets {
                    if move_message(&self.client, &target.remote_id, &destination).await?
                        == MessageMutationOutcome::NotFound
                    {
                        deleted_remote_ids.push(target.remote_id);
                    }
                }
                Ok(MutationReceipt {
                    deleted_remote_ids,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::MoveThreads {
                remote_thread_ids,
                add_collection_remote_ids,
                remove_collection_remote_ids,
                ..
            } => {
                let Some(destination) = add_collection_remote_ids.first() else {
                    return Ok(MutationReceipt::default());
                };
                let scope = GraphFallbackScope::Move {
                    from: remove_collection_remote_ids,
                    to: add_collection_remote_ids,
                };
                let targets = self
                    .resolve_target_messages(mutation_ids, remote_thread_ids, scope, store)
                    .await?;
                let mut deleted_remote_ids = Vec::new();
                for target in targets {
                    if move_message(&self.client, &target.remote_id, destination).await?
                        == MessageMutationOutcome::NotFound
                    {
                        deleted_remote_ids.push(target.remote_id);
                    }
                }
                Ok(MutationReceipt {
                    deleted_remote_ids,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::SetReadState {
                remote_message_ids,
                is_unread,
            } => {
                let mut deleted_remote_ids = Vec::new();
                for id in remote_message_ids {
                    if set_message_read(&self.client, id, !*is_unread).await?
                        == MessageMutationOutcome::NotFound
                    {
                        deleted_remote_ids.push(id.clone());
                    }
                }
                Ok(MutationReceipt {
                    deleted_remote_ids,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::SetStarredState {
                remote_message_ids,
                is_starred,
            } => {
                let mut deleted_remote_ids = Vec::new();
                for id in remote_message_ids {
                    if set_message_flagged(&self.client, id, *is_starred).await?
                        == MessageMutationOutcome::NotFound
                    {
                        deleted_remote_ids.push(id.clone());
                    }
                }
                Ok(MutationReceipt {
                    deleted_remote_ids,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::TrashThreads {
                remote_thread_ids, ..
            } => {
                let targets = self
                    .resolve_target_messages(
                        mutation_ids,
                        remote_thread_ids,
                        GraphFallbackScope::Trash,
                        store,
                    )
                    .await?;
                let destination = self.destination_for_role(SystemRole::Trash, "deleteditems");
                let mut deleted_remote_ids = Vec::new();
                for target in targets {
                    if move_message(&self.client, &target.remote_id, &destination).await?
                        == MessageMutationOutcome::NotFound
                    {
                        deleted_remote_ids.push(target.remote_id);
                    }
                }
                Ok(MutationReceipt {
                    deleted_remote_ids,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::UntrashThreads {
                remote_thread_ids,
                restore_to_inbox,
                ..
            } => {
                let targets = self
                    .resolve_target_messages(
                        mutation_ids,
                        remote_thread_ids,
                        GraphFallbackScope::Untrash,
                        store,
                    )
                    .await?;
                let regular_dest = if *restore_to_inbox {
                    self.destination_for_role(SystemRole::Inbox, "inbox")
                } else {
                    self.destination_for_role(SystemRole::Archive, "archive")
                };
                let drafts_dest = self.destination_for_role(SystemRole::Drafts, "drafts");
                let sent_dest = self
                    .role_to_folder_id
                    .get(&SystemRole::Sent)
                    .cloned()
                    .or_else(|| self.folders.is_empty().then(|| "sentitems".to_string()));
                let mut deleted_remote_ids = Vec::new();
                for target in targets {
                    let destination = if target.is_draft {
                        drafts_dest.as_str()
                    } else if target.is_sent && !*restore_to_inbox {
                        sent_dest.as_deref().unwrap_or(regular_dest.as_str())
                    } else {
                        regular_dest.as_str()
                    };
                    if move_message(&self.client, &target.remote_id, destination).await?
                        == MessageMutationOutcome::NotFound
                    {
                        deleted_remote_ids.push(target.remote_id);
                    }
                }
                Ok(MutationReceipt {
                    deleted_remote_ids,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::SetThreadsSpam {
                remote_thread_ids,
                is_spam,
                ..
            } => {
                let scope = if *is_spam {
                    GraphFallbackScope::Spam
                } else {
                    GraphFallbackScope::NotSpam
                };
                let targets = self
                    .resolve_target_messages(mutation_ids, remote_thread_ids, scope, store)
                    .await?;
                let mut deleted_remote_ids = Vec::new();
                if *is_spam {
                    let destination = self.destination_for_role(SystemRole::Spam, "junkemail");
                    for target in targets {
                        if move_message(&self.client, &target.remote_id, &destination).await?
                            == MessageMutationOutcome::NotFound
                        {
                            deleted_remote_ids.push(target.remote_id);
                        }
                    }
                } else {
                    let regular_dest = self.destination_for_role(SystemRole::Inbox, "inbox");
                    let drafts_dest = self.destination_for_role(SystemRole::Drafts, "drafts");
                    for target in targets {
                        let destination = if target.is_draft {
                            &drafts_dest
                        } else {
                            &regular_dest
                        };
                        if move_message(&self.client, &target.remote_id, destination).await?
                            == MessageMutationOutcome::NotFound
                        {
                            deleted_remote_ids.push(target.remote_id);
                        }
                    }
                }
                Ok(MutationReceipt {
                    deleted_remote_ids,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::DeleteForever {
                remote_message_ids, ..
            } => {
                let targets = if let Some(store) = store
                    && !mutation_ids.is_empty()
                {
                    self.resolve_store_targets(mutation_ids, store).await?
                } else {
                    let mut seen = BTreeSet::new();
                    remote_message_ids
                        .iter()
                        .filter(|id| seen.insert((*id).clone()))
                        .cloned()
                        .map(|remote_id| MutationTargetMessage {
                            remote_id,
                            is_draft: false,
                            is_sent: false,
                        })
                        .collect()
                };
                let mut deleted_remote_ids = Vec::with_capacity(targets.len());
                for target in targets {
                    mail::delete_message(&self.client, &target.remote_id).await?;
                    deleted_remote_ids.push(target.remote_id);
                }
                Ok(MutationReceipt {
                    deleted_remote_ids,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::EmptyFolder {
                collection_remote_id,
                ..
            } => {
                let ids: BTreeSet<String> =
                    list_folder_message_ids(&self.client, collection_remote_id)
                        .await?
                        .into_iter()
                        .collect();
                let mut deleted_remote_ids = Vec::with_capacity(ids.len());
                for id in ids {
                    mail::delete_message(&self.client, &id).await?;
                    deleted_remote_ids.push(id);
                }
                Ok(MutationReceipt {
                    deleted_remote_ids,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::UpsertDraft {
                remote_draft_id,
                raw_rfc5322,
                ..
            } => {
                let (draft_id, conversation_id) =
                    upsert_draft(&self.client, remote_draft_id.as_deref(), raw_rfc5322).await?;
                Ok(MutationReceipt {
                    remote_id: Some(draft_id),
                    remote_thread_id: conversation_id,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::DeleteDraft { remote_draft_id } => {
                mail::delete_message(&self.client, remote_draft_id).await?;
                Ok(MutationReceipt::default())
            }
            RemoteMutation::SendMessage {
                associated_remote_draft_id,
                raw_rfc5322,
                ..
            } => {
                send_mime_mail(&self.client, raw_rfc5322).await?;
                if let Some(draft_id) = associated_remote_draft_id
                    .as_deref()
                    .filter(|id| !id.trim().is_empty())
                {
                    let _ = mail::delete_message(&self.client, draft_id).await;
                }
                Ok(MutationReceipt::default())
            }
        }
    }

    async fn sync_single_folder(
        &self,
        context: &mut SyncContext<'_>,
        folder: &RemoteCollection,
        folder_delta_links: &mut BTreeMap<String, String>,
        folders_done: u16,
        folders_total: u16,
    ) -> Result<bool, ConnectorError> {
        let mut retried_after_expiry = false;

        loop {
            let mut next_url = folder_delta_links
                .get(&folder.remote_id)
                .cloned()
                .unwrap_or_else(|| initial_folder_delta_url(&folder.remote_id));
            let is_incremental = folder_delta_links.contains_key(&folder.remote_id);
            let mut full_bodies_remaining = if is_incremental {
                usize::MAX
            } else {
                self.recent_full_body_count
            };
            let total_messages = self.total_items_by_folder.get(&folder.remote_id).copied();
            let mut synced_messages = 0u32;

            context
                .report_progress(SyncProgress {
                    folder: Some(folder.display_name.clone()),
                    synced_messages,
                    total_messages,
                    folders_done,
                    folders_total,
                })
                .await;

            let mut expired = false;
            loop {
                let page = match fetch_message_delta_page(&self.client, &next_url).await {
                    Ok(page) => page,
                    Err(ConnectorError::CursorExpired(_)) if !retried_after_expiry => {
                        folder_delta_links.remove(&folder.remote_id);
                        retried_after_expiry = true;
                        expired = true;
                        break;
                    }
                    Err(err) => return Err(err),
                };

                let mut delta_items = Vec::new();
                let mut active_items: Vec<GraphMessageItem> = Vec::new();

                for entry in page.value {
                    if entry.removed.is_some() {
                        delta_items.push(SyncDeltaItem::MessageCollectionsUpdated {
                            remote_id: entry.id,
                            add_collection_remote_ids: Vec::new(),
                            remove_collection_remote_ids: vec![folder.remote_id.clone()],
                        });
                    } else {
                        active_items.push(entry);
                    }
                }

                let mut to_download: Vec<GraphMessageItem> = Vec::new();
                for item in active_items {
                    let already_stored = if is_incremental && !item.is_draft() {
                        !context
                            .store
                            .threads_of_messages(context.account_id, vec![item.id.clone()])
                            .await?
                            .is_empty()
                    } else {
                        false
                    };

                    if already_stored {
                        delta_items.push(SyncDeltaItem::MessageFlagsChanged {
                            remote_id: item.id.clone(),
                            is_unread: item.is_unread(),
                            is_starred: item.is_starred(),
                        });
                        delta_items.push(SyncDeltaItem::MessageCollectionsUpdated {
                            remote_id: item.id,
                            add_collection_remote_ids: vec![folder.remote_id.clone()],
                            remove_collection_remote_ids: Vec::new(),
                        });
                    } else {
                        to_download.push(item);
                    }
                }

                let mut full_body_indices: BTreeSet<usize> = BTreeSet::new();
                if is_incremental {
                    full_body_indices.extend(0..to_download.len());
                } else {
                    let mut non_draft_ranked: Vec<(usize, Option<chrono::DateTime<chrono::Utc>>)> =
                        Vec::new();
                    for (idx, item) in to_download.iter().enumerate() {
                        if item.is_draft() {
                            full_body_indices.insert(idx);
                        } else {
                            non_draft_ranked.push((idx, item.received_at()));
                        }
                    }
                    non_draft_ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    let take = full_bodies_remaining.min(non_draft_ranked.len());
                    for (idx, _) in non_draft_ranked.into_iter().take(take) {
                        full_body_indices.insert(idx);
                    }
                    full_bodies_remaining = full_bodies_remaining.saturating_sub(take);
                }

                let download_targets: Vec<(String, String)> = to_download
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| full_body_indices.contains(idx))
                    .map(|(_, item)| (item.id.clone(), folder.remote_id.clone()))
                    .collect();
                let mut full_messages = fetch_messages_hydrated_bounded(
                    &self.client,
                    &download_targets,
                    MIME_FETCH_CONCURRENCY,
                )
                .await?;

                for (idx, item) in to_download.into_iter().enumerate() {
                    if full_body_indices.contains(&idx)
                        && let Some(payload) = full_messages.remove(&item.id)
                    {
                        delta_items.push(SyncDeltaItem::MessageUpserted(payload));
                    } else {
                        delta_items.push(SyncDeltaItem::MessageUpserted(
                            item.to_header_only_payload(&folder.remote_id),
                        ));
                    }
                }

                let batch_count = u32::try_from(delta_items.len()).unwrap_or(u32::MAX);
                if !delta_items.is_empty() {
                    context.sink.push_batch(delta_items).await?;
                }

                synced_messages = synced_messages.saturating_add(batch_count);
                context
                    .report_progress(SyncProgress {
                        folder: Some(folder.display_name.clone()),
                        synced_messages,
                        total_messages,
                        folders_done,
                        folders_total,
                    })
                    .await;

                if let Some(delta_link) = page.delta_link {
                    folder_delta_links.insert(folder.remote_id.clone(), delta_link);
                    break;
                }
                let Some(next_link) = page.next_link else {
                    break;
                };
                if context.should_yield() {
                    return Ok(false);
                }
                next_url = next_link;
            }

            if !expired {
                return Ok(true);
            }
        }
    }
}

#[async_trait]
impl AccountSyncDriver for MicrosoftGraphMailDriver {
    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }

    async fn verify_identity(&mut self) -> Result<AccountIdentity, ConnectorError> {
        let token = self.token_source.bearer_token().await?;
        let info = fetch_microsoft_userinfo_from(self.client.base_url(), &token).await?;
        let primary_email = if info.email.trim().is_empty() {
            self.account_email.clone()
        } else {
            info.email
        };
        let display_name = info.display_name.unwrap_or_else(|| primary_email.clone());
        Ok(AccountIdentity {
            primary_email,
            display_name,
            aliases: Vec::new(),
        })
    }

    async fn list_collections(&mut self) -> Result<Vec<RemoteCollection>, ConnectorError> {
        let discovered = discover_folders(&self.client).await?;
        let collections = discovered.collections.clone();
        self.apply_discovered_folders(discovered);
        Ok(collections)
    }

    async fn pull_delta(
        &mut self,
        context: &mut SyncContext<'_>,
        scope: PullScope,
    ) -> Result<PullOutcome, ConnectorError> {
        self.ensure_folders().await?;

        let mut folder_delta_links = match context.cursor {
            SyncCursor::MicrosoftGraph { folder_delta_links } => folder_delta_links.clone(),
            _ => BTreeMap::new(),
        };

        let mut folders_to_sync: Vec<RemoteCollection> = match scope {
            PullScope::Inbox | PullScope::ChangedInbox => self
                .folders
                .iter()
                .filter(|folder| folder.system_role == Some(SystemRole::Inbox))
                .cloned()
                .collect(),
            PullScope::NonInboxFolders | PullScope::ChangedNonInboxFolders => self
                .folders
                .iter()
                .filter(|folder| folder.system_role != Some(SystemRole::Inbox))
                .cloned()
                .collect(),
            PullScope::AllFolders | PullScope::ChangedFolders => self.folders.clone(),
        };

        folders_to_sync.sort_by(|a, b| {
            folder_sync_rank(a.system_role)
                .cmp(&folder_sync_rank(b.system_role))
                .then_with(|| a.remote_id.cmp(&b.remote_id))
        });

        let folders_total = u16::try_from(folders_to_sync.len()).unwrap_or(u16::MAX);
        for (idx, folder) in folders_to_sync.iter().enumerate() {
            if idx > 0 && context.should_yield() {
                return Ok(PullOutcome {
                    cursor: SyncCursor::MicrosoftGraph { folder_delta_links },
                    is_complete: false,
                    deferred_non_inbox: false,
                });
            }
            let folders_done = u16::try_from(idx).unwrap_or(u16::MAX);
            let completed = self
                .sync_single_folder(
                    context,
                    folder,
                    &mut folder_delta_links,
                    folders_done,
                    folders_total,
                )
                .await?;
            if !completed {
                return Ok(PullOutcome {
                    cursor: SyncCursor::MicrosoftGraph { folder_delta_links },
                    is_complete: false,
                    deferred_non_inbox: false,
                });
            }
        }

        Ok(PullOutcome {
            cursor: SyncCursor::MicrosoftGraph { folder_delta_links },
            is_complete: true,
            deferred_non_inbox: false,
        })
    }

    async fn backfill_window(
        &mut self,
        _context: &mut SyncContext<'_>,
        _request: BackfillRequest,
    ) -> Result<BackfillOutcome, ConnectorError> {
        Ok(BackfillOutcome {
            fetched_count: 0,
            next_page_token: None,
            min_synced_uid: None,
            exhausted: true,
        })
    }

    async fn hydrate_message(
        &mut self,
        target: &RemoteMessageRef,
        mode: HydrationMode,
    ) -> Result<HydratedPayload, ConnectorError> {
        let fallback_folder = target.collection_remote_id.as_deref().unwrap_or("inbox");
        match mode {
            HydrationMode::FullRawMime => {
                let full = fetch_message_full(&self.client, &target.remote_id).await?;
                let mut payload =
                    hydrate_graph_message(&self.client, &full, fallback_folder).await?;
                if payload.remote_thread_id.is_none() {
                    payload.remote_thread_id = target.remote_thread_id.clone();
                }
                Ok(payload)
            }
            HydrationMode::MetadataOnly => {
                let meta = fetch_message_metadata(&self.client, &target.remote_id).await?;
                let mut payload = meta.to_header_only_payload(fallback_folder);
                if payload.remote_thread_id.is_none() {
                    payload.remote_thread_id = target.remote_thread_id.clone();
                }
                Ok(payload)
            }
        }
    }

    async fn fetch_attachment(
        &mut self,
        target: &RemoteMessageRef,
        attachment: &RemoteAttachmentRef,
    ) -> Result<RemoteAttachmentPayload, ConnectorError> {
        if let Some((msg_id, att_id)) = parse_msgraph_attachment_locator(&attachment.part_id) {
            let bytes = fetch_attachment_bytes(&self.client, msg_id, att_id).await?;
            return Ok(RemoteAttachmentPayload {
                remote_message_id: msg_id.to_string(),
                remote_attachment_id: attachment.part_id.clone(),
                bytes,
            });
        }

        let raw = fetch_raw_mime(&self.client, &target.remote_id).await?;
        let parsed = parse_mime_message(&raw).map_err(|err| {
            ConnectorError::Permanent(format!(
                "failed parsing MIME while extracting Microsoft Graph attachment: {err}"
            ))
        })?;
        let found = parsed
            .attachments
            .into_iter()
            .find(|item| {
                (!attachment.part_id.is_empty() && item.part_id == attachment.part_id)
                    || (!attachment.filename.is_empty()
                        && item.filename.eq_ignore_ascii_case(&attachment.filename))
            })
            .ok_or_else(|| {
                ConnectorError::Refused(format!(
                    "attachment '{}' was not found in message {}",
                    attachment.filename, target.remote_id
                ))
            })?;
        Ok(RemoteAttachmentPayload {
            remote_message_id: target.remote_id.clone(),
            remote_attachment_id: found.part_id,
            bytes: found.bytes,
        })
    }

    async fn search_remote_messages(
        &mut self,
        context: &mut SyncContext<'_>,
        query: &RemoteSearchQuery,
        max_results: usize,
    ) -> Result<Vec<String>, ConnectorError> {
        let matches = search_messages(&self.client, query, max_results).await?;
        let matched_ids: Vec<String> = matches.iter().map(|item| item.id.clone()).collect();

        let mut missing_items = Vec::new();
        for item in matches {
            let stored = !context
                .store
                .threads_of_messages(context.account_id, vec![item.id.clone()])
                .await?
                .is_empty();
            if !stored {
                missing_items.push(item);
            }
        }

        if !missing_items.is_empty() {
            let targets: Vec<(String, String)> = missing_items
                .iter()
                .map(|item| {
                    (
                        item.id.clone(),
                        item.parent_folder_id
                            .clone()
                            .unwrap_or_else(|| "inbox".to_string()),
                    )
                })
                .collect();
            let mut full_items =
                fetch_messages_hydrated_bounded(&self.client, &targets, MIME_FETCH_CONCURRENCY)
                    .await?;
            let mut delta_items = Vec::with_capacity(missing_items.len());
            for item in missing_items {
                let fallback = item.parent_folder_id.as_deref().unwrap_or("inbox");
                if let Some(payload) = full_items.remove(&item.id) {
                    delta_items.push(SyncDeltaItem::MessageUpserted(payload));
                } else {
                    delta_items.push(SyncDeltaItem::MessageUpserted(
                        item.to_header_only_payload(fallback),
                    ));
                }
            }
            context.sink.push_batch(delta_items).await?;
        }

        Ok(matched_ids)
    }

    async fn apply_mutation(
        &mut self,
        mutation: &RemoteMutation,
    ) -> Result<MutationReceipt, ConnectorError> {
        self.apply_mutation_inner(&[], mutation, None).await
    }

    async fn apply_mutation_for_store(
        &mut self,
        mutation_ids: &[MutationId],
        mutation: &RemoteMutation,
        store: &dyn MailStorePort,
    ) -> Result<MutationReceipt, ConnectorError> {
        self.apply_mutation_inner(mutation_ids, mutation, Some(store))
            .await
    }

    async fn wait_for_realtime_wake(
        &mut self,
        cancel: CancellationToken,
    ) -> Result<RealtimeWakeReason, ConnectorError> {
        match &mut self.idle_watcher {
            Some(watcher) => watcher.wait_for_wake(cancel).await,
            None => {
                cancel.cancelled().await;
                Ok(RealtimeWakeReason::Cancelled)
            }
        }
    }

    fn is_opportunistic_push(&self) -> bool {
        self.idle_watcher.is_some()
    }

    fn attach_push_mode_sink(&mut self, sink: Arc<AtomicU8>) {
        if let Some(watcher) = &mut self.idle_watcher {
            watcher.attach_push_mode_sink(sink);
        }
    }
}

fn parse_msgraph_attachment_locator(part_id: &str) -> Option<(&str, &str)> {
    let rest = part_id.strip_prefix("msgraph:")?;
    let (msg_id, att_id) = rest.split_once(':')?;
    if msg_id.is_empty() || att_id.is_empty() {
        return None;
    }
    Some((msg_id, att_id))
}

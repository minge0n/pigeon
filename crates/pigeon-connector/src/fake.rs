use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use pigeon_core::mime::{OutgoingAttachment, OutgoingMessageDraft, build_rfc5322_message};
use pigeon_core::model::{
    AccountIdentity, BackfillOutcome, BackfillRequest, CollectionKind, EmailAddress, FolderPath,
    HydratedPayload, HydrationMode, MutationReceipt, ProviderCapabilities, RemoteCollection,
    RemoteMessageRef, SyncCursor, SyncDeltaItem, SystemRole, normalize_message_id,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::driver::{
    AccountSyncDriver, ConnectorError, PullOutcome, PullScope, RealtimeWakeReason,
    RemoteAttachmentPayload, RemoteAttachmentRef, RemoteMutation, RemoteSearchQuery, SyncContext,
    well_known_system_role,
};

#[derive(Debug, Default)]
pub struct FakeFaultQueue {
    pub sync_errors: VecDeque<ConnectorError>,
    pub mutation_errors: VecDeque<ConnectorError>,
}

#[derive(Debug, Clone)]
struct FakeStoredMessage {
    remote_id: String,
    remote_thread_id: String,
    rfc_message_id: Option<String>,
    labels: BTreeSet<String>,
    snippet: String,
    internal_date: DateTime<Utc>,
    raw_rfc5322: Vec<u8>,
}

pub struct FakeMailConnector {
    email: String,
    capabilities: ProviderCapabilities,
    collections: Vec<RemoteCollection>,
    messages: BTreeMap<String, FakeStoredMessage>,
    attachments: BTreeMap<(String, String), Vec<u8>>,
    drafts: BTreeMap<String, Vec<u8>>,
    pending_deltas: Vec<SyncDeltaItem>,
    inbound: Arc<RwLock<Vec<HydratedPayload>>>,
    revision: u64,
    next_id: u64,
    applied_mutations: Arc<RwLock<Vec<RemoteMutation>>>,
    faults: Arc<RwLock<FakeFaultQueue>>,
    wake_notify: Arc<Notify>,
}

impl FakeMailConnector {
    pub fn seeded_default(account_email: impl Into<String>) -> Self {
        let email = account_email.into();
        let collections = vec![
            RemoteCollection {
                remote_id: "INBOX".to_string(),
                display_name: "Inbox".to_string(),
                kind: CollectionKind::ImapFolder,
                system_role: Some(SystemRole::Inbox),
                path: FolderPath::default(),
            },
            RemoteCollection {
                remote_id: "STARRED".to_string(),
                display_name: "Starred".to_string(),
                kind: CollectionKind::ImapFolder,
                system_role: Some(SystemRole::Starred),
                path: FolderPath::default(),
            },
            RemoteCollection {
                remote_id: "SENT".to_string(),
                display_name: "Sent".to_string(),
                kind: CollectionKind::ImapFolder,
                system_role: Some(SystemRole::Sent),
                path: FolderPath::default(),
            },
            RemoteCollection {
                remote_id: "DRAFT".to_string(),
                display_name: "Drafts".to_string(),
                kind: CollectionKind::ImapFolder,
                system_role: Some(SystemRole::Drafts),
                path: FolderPath::default(),
            },
            RemoteCollection {
                remote_id: "TRASH".to_string(),
                display_name: "Trash".to_string(),
                kind: CollectionKind::ImapFolder,
                system_role: Some(SystemRole::Trash),
                path: FolderPath::default(),
            },
            RemoteCollection {
                remote_id: "Label_Work".to_string(),
                display_name: "Work".to_string(),
                kind: CollectionKind::ImapFolder,
                system_role: None,
                path: FolderPath::default(),
            },
        ];

        let t1_date = DateTime::from_timestamp(1_766_224_800, 0).unwrap_or_default();
        let t2_date = DateTime::from_timestamp(1_766_158_200, 0).unwrap_or_default();
        let t3_date = DateTime::from_timestamp(1_766_049_300, 0).unwrap_or_default();

        let att_bytes = b"%PDF-1.7 deterministic fake spec".to_vec();
        let raw_1 = build_rfc5322_message(&OutgoingMessageDraft {
            message_id: Some("<fake-m1@acme.io>".to_string()),
            in_reply_to: None,
            references: Vec::new(),
            from: EmailAddress::new(Some("Alice Chen"), "alice@acme.io"),
            to: vec![EmailAddress::new(Some("Me"), email.as_str())],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: "Q4 Architecture Review".to_string(),
            date: Some(t1_date),
            text_plain: "Please review the attached spec before Friday.".to_string(),
            text_html: None,
            inline_resources: Vec::new(),
            attachments: vec![OutgoingAttachment {
                filename: "spec.pdf".to_string(),
                mime_type: "application/pdf".to_string(),
                bytes: att_bytes.clone(),
            }],
            calendar_part: None,
        })
        .unwrap_or_default();

        let raw_2 = build_rfc5322_message(&OutgoingMessageDraft {
            message_id: Some("<fake-m2@seoul.kr>".to_string()),
            in_reply_to: None,
            references: Vec::new(),
            from: EmailAddress::new(Some("Minji Park"), "minji@seoul.kr"),
            to: vec![EmailAddress::new(Some("Me"), email.as_str())],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: "Korean Hangul IME Checklist".to_string(),
            date: Some(t2_date),
            text_plain: "안녕하세요, 한글 조합 테스트 체크리스트입니다.".to_string(),
            text_html: None,
            inline_resources: Vec::new(),
            attachments: Vec::new(),
            calendar_part: None,
        })
        .unwrap_or_default();

        let raw_3 = build_rfc5322_message(&OutgoingMessageDraft {
            message_id: Some("<fake-m3@acme.io>".to_string()),
            in_reply_to: None,
            references: Vec::new(),
            from: EmailAddress::new(Some("HR Ops"), "hr@acme.io"),
            to: vec![EmailAddress::new(Some("Me"), email.as_str())],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: "Completed Onboarding Notes".to_string(),
            date: Some(t3_date),
            text_plain: "All onboarding steps are marked done.".to_string(),
            text_html: None,
            inline_resources: Vec::new(),
            attachments: Vec::new(),
            calendar_part: None,
        })
        .unwrap_or_default();

        let mut messages = BTreeMap::new();
        messages.insert(
            "fake-m1".to_string(),
            FakeStoredMessage {
                remote_id: "fake-m1".to_string(),
                remote_thread_id: "fake-t1".to_string(),
                rfc_message_id: normalize_message_id("<fake-m1@acme.io>"),
                labels: ["INBOX", "UNREAD"].into_iter().map(String::from).collect(),
                snippet: "Please review the attached spec before Friday.".to_string(),
                internal_date: t1_date,
                raw_rfc5322: raw_1,
            },
        );
        messages.insert(
            "fake-m2".to_string(),
            FakeStoredMessage {
                remote_id: "fake-m2".to_string(),
                remote_thread_id: "fake-t2".to_string(),
                rfc_message_id: normalize_message_id("<fake-m2@seoul.kr>"),
                labels: ["INBOX", "STARRED"].into_iter().map(String::from).collect(),
                snippet: "안녕하세요, 한글 조합 테스트 체크리스트입니다.".to_string(),
                internal_date: t2_date,
                raw_rfc5322: raw_2,
            },
        );
        messages.insert(
            "fake-m3".to_string(),
            FakeStoredMessage {
                remote_id: "fake-m3".to_string(),
                remote_thread_id: "fake-t3".to_string(),
                rfc_message_id: normalize_message_id("<fake-m3@acme.io>"),
                labels: ["Label_Work"].into_iter().map(String::from).collect(),
                snippet: "All onboarding steps are marked done.".to_string(),
                internal_date: t3_date,
                raw_rfc5322: raw_3,
            },
        );

        let mut attachments = BTreeMap::new();
        attachments.insert(("fake-m1".to_string(), "fake-att-1".to_string()), att_bytes);

        Self {
            email,
            capabilities: ProviderCapabilities::imap_smtp_default(),
            collections,
            messages,
            attachments,
            drafts: BTreeMap::new(),
            pending_deltas: Vec::new(),
            inbound: Arc::new(RwLock::new(Vec::new())),
            revision: 1,
            next_id: 100,
            applied_mutations: Arc::new(RwLock::new(Vec::new())),
            faults: Arc::new(RwLock::new(FakeFaultQueue::default())),
            wake_notify: Arc::new(Notify::new()),
        }
    }

    pub fn applied_mutations_handle(&self) -> Arc<RwLock<Vec<RemoteMutation>>> {
        self.applied_mutations.clone()
    }

    /// Messages pushed here arrive with the next incremental sync.
    pub fn inbound_handle(&self) -> Arc<RwLock<Vec<HydratedPayload>>> {
        self.inbound.clone()
    }

    pub fn faults_handle(&self) -> Arc<RwLock<FakeFaultQueue>> {
        self.faults.clone()
    }

    pub fn wake_handle(&self) -> Arc<Notify> {
        self.wake_notify.clone()
    }

    fn take_sync_fault(&self) -> Option<ConnectorError> {
        self.faults
            .write()
            .ok()
            .and_then(|mut q| q.sync_errors.pop_front())
    }

    fn take_mutation_fault(&self) -> Option<ConnectorError> {
        self.faults
            .write()
            .ok()
            .and_then(|mut q| q.mutation_errors.pop_front())
    }

    fn to_payload(msg: &FakeStoredMessage, include_raw: bool) -> HydratedPayload {
        HydratedPayload {
            remote_id: msg.remote_id.clone(),
            remote_thread_id: Some(msg.remote_thread_id.clone()),
            collection_remote_ids: msg.labels.iter().cloned().collect(),
            is_unread: msg.labels.contains("UNREAD"),
            is_starred: msg.labels.contains("STARRED"),
            is_draft: msg.labels.contains("DRAFT"),
            raw_rfc5322: include_raw.then(|| msg.raw_rfc5322.clone()),
            raw_headers: None,
            snippet: Some(msg.snippet.clone()),
            internal_date: Some(msg.internal_date),
            deferred_attachments: Vec::new(),
        }
    }
}

#[async_trait]
impl AccountSyncDriver for FakeMailConnector {
    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }

    async fn verify_identity(&mut self) -> Result<AccountIdentity, ConnectorError> {
        let display_name = self
            .email
            .split('@')
            .next()
            .unwrap_or(&self.email)
            .to_string();
        Ok(AccountIdentity {
            primary_email: self.email.clone(),
            display_name,
            aliases: Vec::new(),
        })
    }

    async fn list_collections(&mut self) -> Result<Vec<RemoteCollection>, ConnectorError> {
        if let Some(err) = self.take_sync_fault() {
            return Err(err);
        }
        Ok(self.collections.clone())
    }

    async fn pull_delta(
        &mut self,
        context: &mut SyncContext<'_>,
        scope: PullScope,
    ) -> Result<PullOutcome, ConnectorError> {
        if let Some(err) = self.take_sync_fault() {
            return Err(err);
        }

        let is_inbox_msg = |msg: &FakeStoredMessage| msg.labels.contains("INBOX");
        let is_inbox_delta = |item: &SyncDeltaItem| match item {
            SyncDeltaItem::MessageUpserted(payload) => {
                payload.collection_remote_ids.iter().any(|id| id == "INBOX")
            }
            _ => true,
        };

        let (items, cursor) = match context.cursor {
            SyncCursor::None | SyncCursor::Gmail { .. } | SyncCursor::MicrosoftGraph { .. } => {
                if scope.is_inbox_only() {
                    let inbox_items = self
                        .messages
                        .values()
                        .filter(|msg| is_inbox_msg(msg))
                        .map(|msg| SyncDeltaItem::MessageUpserted(Self::to_payload(msg, true)))
                        .collect();
                    (inbox_items, SyncCursor::None)
                } else if scope.is_non_inbox_only() {
                    self.pending_deltas.clear();
                    let non_inbox_items = self
                        .messages
                        .values()
                        .filter(|msg| !is_inbox_msg(msg))
                        .map(|msg| SyncDeltaItem::MessageUpserted(Self::to_payload(msg, true)))
                        .collect();
                    (
                        non_inbox_items,
                        SyncCursor::Imap {
                            folders: BTreeMap::new(),
                        },
                    )
                } else {
                    self.pending_deltas.clear();
                    let (inbox, non_inbox): (Vec<_>, Vec<_>) =
                        self.messages.values().partition(|msg| is_inbox_msg(msg));
                    let all = inbox
                        .into_iter()
                        .chain(non_inbox)
                        .map(|msg| SyncDeltaItem::MessageUpserted(Self::to_payload(msg, true)))
                        .collect();
                    (
                        all,
                        SyncCursor::Imap {
                            folders: BTreeMap::new(),
                        },
                    )
                }
            }
            SyncCursor::Imap { .. } => {
                let mut combined = std::mem::take(&mut self.pending_deltas);
                if let Ok(mut inbound) = self.inbound.write() {
                    combined.extend(inbound.drain(..).map(SyncDeltaItem::MessageUpserted));
                }
                let batch = if scope.is_inbox_only() {
                    let (inbox, rest): (Vec<_>, Vec<_>) =
                        combined.into_iter().partition(is_inbox_delta);
                    self.pending_deltas = rest;
                    inbox
                } else if scope.is_non_inbox_only() {
                    let (inbox, rest): (Vec<_>, Vec<_>) =
                        combined.into_iter().partition(is_inbox_delta);
                    self.pending_deltas = inbox;
                    rest
                } else {
                    let (inbox, rest): (Vec<_>, Vec<_>) =
                        combined.into_iter().partition(is_inbox_delta);
                    inbox.into_iter().chain(rest).collect()
                };
                (
                    batch,
                    SyncCursor::Imap {
                        folders: BTreeMap::new(),
                    },
                )
            }
        };
        if !items.is_empty() {
            context.sink.push_batch(items).await?;
        }
        Ok(PullOutcome {
            cursor,
            is_complete: true,
            deferred_non_inbox: false,
        })
    }

    async fn backfill_window(
        &mut self,
        context: &mut SyncContext<'_>,
        request: BackfillRequest,
    ) -> Result<BackfillOutcome, ConnectorError> {
        if let Some(err) = self.take_sync_fault() {
            return Err(err);
        }

        let items: Vec<SyncDeltaItem> = self
            .messages
            .values()
            .filter(|m| {
                request
                    .collection_remote_id
                    .as_ref()
                    .is_none_or(|col| m.labels.contains(col))
                    && request.since.is_none_or(|since| m.internal_date >= since)
            })
            .take(request.max_messages as usize)
            .map(|m| SyncDeltaItem::MessageUpserted(Self::to_payload(m, true)))
            .collect();

        let fetched_count = items.len() as u32;
        if !items.is_empty() {
            context.sink.push_batch(items).await?;
        }

        Ok(BackfillOutcome {
            fetched_count,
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
        let msg = self.messages.get(&target.remote_id).ok_or_else(|| {
            ConnectorError::Permanent(format!("fake message {} not found", target.remote_id))
        })?;
        Ok(Self::to_payload(msg, mode == HydrationMode::FullRawMime))
    }

    async fn fetch_attachment(
        &mut self,
        target: &RemoteMessageRef,
        attachment: &RemoteAttachmentRef,
    ) -> Result<RemoteAttachmentPayload, ConnectorError> {
        let remote_message_id = target.remote_id.as_str();
        let remote_attachment_id = attachment.part_id.as_str();
        let bytes = self
            .attachments
            .get(&(
                remote_message_id.to_string(),
                remote_attachment_id.to_string(),
            ))
            .cloned()
            .ok_or_else(|| {
                ConnectorError::Permanent(format!(
                    "fake attachment {remote_message_id}/{remote_attachment_id} not found"
                ))
            })?;
        Ok(RemoteAttachmentPayload {
            remote_message_id: remote_message_id.to_string(),
            remote_attachment_id: remote_attachment_id.to_string(),
            bytes,
        })
    }

    async fn search_remote_messages(
        &mut self,
        _context: &mut SyncContext<'_>,
        query: &RemoteSearchQuery,
        max_results: usize,
    ) -> Result<Vec<String>, ConnectorError> {
        let contains_all = |raw: &[u8]| {
            let text = String::from_utf8_lossy(raw).to_ascii_lowercase();
            query
                .text
                .iter()
                .all(|term| text.contains(&term.to_ascii_lowercase()))
        };
        Ok(self
            .messages
            .values()
            .filter(|msg| contains_all(&msg.raw_rfc5322))
            .take(max_results)
            .map(|msg| msg.remote_id.clone())
            .collect())
    }

    async fn apply_mutation(
        &mut self,
        mutation: &RemoteMutation,
    ) -> Result<MutationReceipt, ConnectorError> {
        if let Some(err) = self.take_mutation_fault() {
            return Err(err);
        }

        if let Ok(mut log) = self.applied_mutations.write() {
            log.push(mutation.clone());
        }

        self.revision += 1;

        match mutation {
            RemoteMutation::SetThreadsDone {
                remote_thread_ids,
                is_done,
                ..
            } => {
                let target_tids: BTreeSet<&str> =
                    remote_thread_ids.iter().map(String::as_str).collect();
                for msg in self.messages.values_mut() {
                    if target_tids.contains(msg.remote_thread_id.as_str()) {
                        if *is_done {
                            msg.labels.remove("INBOX");
                        } else {
                            msg.labels.insert("INBOX".to_string());
                        }
                    }
                }
                Ok(MutationReceipt {
                    remote_id: None,
                    remote_thread_id: remote_thread_ids.first().cloned(),
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::MoveThreads {
                remote_thread_ids,
                add_collection_remote_ids,
                remove_collection_remote_ids,
                ..
            } => {
                let target_tids: BTreeSet<&str> =
                    remote_thread_ids.iter().map(String::as_str).collect();
                for msg in self.messages.values_mut() {
                    if target_tids.contains(msg.remote_thread_id.as_str()) {
                        for rem in remove_collection_remote_ids {
                            msg.labels.remove(rem);
                        }
                        for add in add_collection_remote_ids {
                            msg.labels.insert(add.clone());
                            if !self.collections.iter().any(|c| c.remote_id == *add) {
                                self.collections.push(RemoteCollection {
                                    remote_id: add.clone(),
                                    display_name: add.clone(),
                                    kind: CollectionKind::ImapFolder,
                                    system_role: well_known_system_role(add),
                                    path: FolderPath::default(),
                                });
                            }
                        }
                    }
                }
                Ok(MutationReceipt {
                    remote_id: None,
                    remote_thread_id: remote_thread_ids.first().cloned(),
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::SetReadState {
                remote_message_ids,
                is_unread,
            } => {
                for id in remote_message_ids {
                    if let Some(msg) = self.messages.get_mut(id) {
                        if *is_unread {
                            msg.labels.insert("UNREAD".to_string());
                        } else {
                            msg.labels.remove("UNREAD");
                        }
                    }
                }
                Ok(MutationReceipt {
                    remote_id: remote_message_ids.first().cloned(),
                    remote_thread_id: None,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::SetStarredState {
                remote_message_ids,
                is_starred,
            } => {
                for id in remote_message_ids {
                    if let Some(msg) = self.messages.get_mut(id) {
                        if *is_starred {
                            msg.labels.insert("STARRED".to_string());
                        } else {
                            msg.labels.remove("STARRED");
                        }
                    }
                }
                Ok(MutationReceipt {
                    remote_id: remote_message_ids.first().cloned(),
                    remote_thread_id: None,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::TrashThreads {
                remote_thread_ids, ..
            }
            | RemoteMutation::UntrashThreads {
                remote_thread_ids, ..
            } => {
                let is_trashed = matches!(mutation, RemoteMutation::TrashThreads { .. });
                let target_tids: BTreeSet<&str> =
                    remote_thread_ids.iter().map(String::as_str).collect();
                for msg in self.messages.values_mut() {
                    if target_tids.contains(msg.remote_thread_id.as_str()) {
                        if is_trashed {
                            msg.labels.remove("INBOX");
                            msg.labels.insert("TRASH".to_string());
                        } else {
                            msg.labels.remove("TRASH");
                        }
                    }
                }
                Ok(MutationReceipt {
                    remote_id: None,
                    remote_thread_id: remote_thread_ids.first().cloned(),
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::SetThreadsSpam { .. }
            | RemoteMutation::DeleteForever { .. }
            | RemoteMutation::EmptyFolder { .. } => Err(ConnectorError::Permanent(
                "the fake server has no IMAP folders".to_string(),
            )),
            RemoteMutation::UpsertDraft {
                remote_draft_id,
                raw_rfc5322,
                ..
            } => {
                let id = remote_draft_id.clone().unwrap_or_else(|| {
                    self.next_id += 1;
                    format!("fake-draft-{}", self.next_id)
                });
                self.drafts.insert(id.clone(), raw_rfc5322.clone());
                Ok(MutationReceipt {
                    remote_id: Some(id),
                    remote_thread_id: None,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::DeleteDraft { remote_draft_id } => {
                self.drafts.remove(remote_draft_id);
                Ok(MutationReceipt {
                    remote_id: Some(remote_draft_id.clone()),
                    remote_thread_id: None,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::SendMessage {
                associated_remote_draft_id,
                remote_thread_id,
                rfc_message_id,
                raw_rfc5322,
                ..
            } => {
                let normalized = normalize_message_id(rfc_message_id);
                if let Some(norm) = &normalized
                    && let Some(existing) = self
                        .messages
                        .values()
                        .find(|m| m.rfc_message_id.as_deref() == Some(norm.as_str()))
                {
                    return Ok(MutationReceipt {
                        remote_id: Some(existing.remote_id.clone()),
                        remote_thread_id: Some(existing.remote_thread_id.clone()),
                        ..MutationReceipt::default()
                    });
                }

                if let Some(draft_id) = associated_remote_draft_id {
                    self.drafts.remove(draft_id);
                }

                self.next_id += 1;
                let msg_id = format!("fake-sent-{}", self.next_id);
                let tid = remote_thread_id
                    .clone()
                    .unwrap_or_else(|| format!("fake-thread-{}", self.next_id));
                let stored = FakeStoredMessage {
                    remote_id: msg_id.clone(),
                    remote_thread_id: tid.clone(),
                    rfc_message_id: normalized,
                    labels: ["SENT"].into_iter().map(String::from).collect(),
                    snippet: String::new(),
                    internal_date: Utc::now(),
                    raw_rfc5322: raw_rfc5322.clone(),
                };
                self.pending_deltas
                    .push(SyncDeltaItem::MessageUpserted(Self::to_payload(
                        &stored, true,
                    )));
                self.messages.insert(msg_id.clone(), stored);

                Ok(MutationReceipt {
                    remote_id: Some(msg_id),
                    remote_thread_id: Some(tid),
                    ..MutationReceipt::default()
                })
            }
        }
    }

    async fn wait_for_realtime_wake(
        &mut self,
        cancel: CancellationToken,
    ) -> Result<RealtimeWakeReason, ConnectorError> {
        tokio::select! {
            _ = cancel.cancelled() => Ok(RealtimeWakeReason::Cancelled),
            _ = self.wake_notify.notified() => Ok(RealtimeWakeReason::RemoteChangeDetected),
            _ = tokio::time::sleep(Duration::from_secs(60)) => Ok(RealtimeWakeReason::HeartbeatElapsed),
        }
    }
}

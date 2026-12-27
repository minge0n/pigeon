pub mod client;
pub mod sync;
pub mod xml;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use pigeon_core::itip::{
    AttendeeIdentitySet, BuiltImipEmail, ExistingEventState, ItipIngestAction,
    apply_itip_action_to_event, process_inbound_itip,
};
use pigeon_core::model::{
    AccountId, CalendarCapabilities, CalendarDeltaItem, CalendarId, CalendarMutationReceipt,
    CalendarOutboxMutation, CalendarSyncCursor, EmailAddress, MutationId, RemoteCalendar,
};
use pigeon_store::{InviteKey, PimStore, SendHoldRequest, StoreError};
use zeroize::Zeroizing;

use crate::cal_store_adapter::PimStoreCalendarAdapter;
use crate::caldav::client::CalDavTransport;
use crate::driver::{
    CalendarDeltaApplyReport, CalendarExpansionWindow, CalendarStorePort, CalendarSyncDriver,
    ConnectorError, PortError, SyncBatchSink,
};
use crate::google_cal_oauth::BearerTokenProvider;

const CALENDAR_RETRY_MS: u64 = 1000;

#[derive(Clone)]
pub enum CalDavAuth {
    Basic {
        username: String,
        password: Zeroizing<String>,
    },
    Bearer {
        token: Zeroizing<String>,
    },
    DynamicBearer {
        provider: Arc<dyn BearerTokenProvider>,
    },
}

impl std::fmt::Debug for CalDavAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Basic { username, .. } => f
                .debug_struct("Basic")
                .field("username", username)
                .field("password", &"[REDACTED]")
                .finish(),
            Self::Bearer { .. } => f
                .debug_struct("Bearer")
                .field("token", &"[REDACTED]")
                .finish(),
            Self::DynamicBearer { .. } => f
                .debug_struct("DynamicBearer")
                .field("provider", &"[DYNAMIC]")
                .finish(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CalDavConfig {
    pub base_url: String,
    pub auth: CalDavAuth,
    pub allow_insecure_http: bool,
    pub retry_once_on_412: bool,
    pub aliases: Vec<String>,
    pub display_name: Option<String>,
}

impl CalDavConfig {
    pub fn basic(
        base_url: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            auth: CalDavAuth::Basic {
                username: username.into(),
                password: Zeroizing::new(password.into()),
            },
            allow_insecure_http: false,
            retry_once_on_412: true,
            aliases: Vec::new(),
            display_name: None,
        }
    }

    pub fn bearer(base_url: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            auth: CalDavAuth::Bearer {
                token: Zeroizing::new(token.into()),
            },
            allow_insecure_http: false,
            retry_once_on_412: true,
            aliases: Vec::new(),
            display_name: None,
        }
    }

    pub fn dynamic_bearer(
        base_url: impl Into<String>,
        provider: Arc<dyn BearerTokenProvider>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            auth: CalDavAuth::DynamicBearer { provider },
            allow_insecure_http: false,
            retry_once_on_412: true,
            aliases: Vec::new(),
            display_name: None,
        }
    }

    pub fn with_insecure_http(mut self, allow: bool) -> Self {
        self.allow_insecure_http = allow;
        self
    }

    pub fn with_retry_once_on_412(mut self, retry: bool) -> Self {
        self.retry_once_on_412 = retry;
        self
    }

    pub fn with_aliases(mut self, aliases: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.aliases = aliases.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_display_name(mut self, display_name: Option<String>) -> Self {
        self.display_name = display_name;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalDavDiscoveryInfo {
    pub context_url: String,
    pub principal_href: String,
    pub calendar_home_set_href: String,
    pub calendar_user_address_set: Vec<String>,
    pub supports_calendar_auto_schedule: bool,
    pub supports_sync_collection: bool,
}

/// How far a run through the calendar outbox got.
#[derive(Debug, Default)]
pub struct CalendarDrain {
    pub processed: usize,
    /// The change that was claimed when the server could not be reached. The rest waits too.
    pub interrupted_by: Option<(MutationId, ConnectorError)>,
}

#[async_trait]
pub trait ImipMailOutboxPort: Send + Sync {
    /// Queues an RFC 6047 mail for SMTP. A mail with a `Message-ID` that was queued before is
    /// left out.
    async fn enqueue_imip_email(
        &self,
        account_id: AccountId,
        from: EmailAddress,
        email: &BuiltImipEmail,
        now: DateTime<Utc>,
    ) -> Result<(), PortError>;
}

#[async_trait]
pub trait CalDavStoreExt: CalendarStorePort {
    async fn list_local_calendar_etags(
        &self,
        calendar_id: CalendarId,
    ) -> Result<HashMap<String, Option<String>>, PortError>;

    /// The newest emailed `REQUEST` for a whole event, or for one occurrence of it.
    async fn find_invite_ics_relpath(&self, key: &InviteKey) -> Result<Option<String>, PortError>;

    async fn save_calendar_capabilities(
        &self,
        account_id: AccountId,
        capabilities: &CalendarCapabilities,
    ) -> Result<(), PortError>;

    async fn store_ics_blob(
        &self,
        account_id: AccountId,
        raw_ics: &str,
    ) -> Result<String, PortError>;

    /// Caches the text the server now holds for a resource, as the base of the next edit.
    async fn record_series_ics(
        &self,
        account_id: AccountId,
        calendar_id: CalendarId,
        ical_uid: &str,
        raw_ics: &str,
    ) -> Result<(), PortError>;
}

#[async_trait]
impl ImipMailOutboxPort for PimStoreCalendarAdapter {
    async fn enqueue_imip_email(
        &self,
        account_id: AccountId,
        from: EmailAddress,
        email: &BuiltImipEmail,
        now: DateTime<Utc>,
    ) -> Result<(), PortError> {
        let store = self.store().clone();
        let email = email.clone();
        tokio::task::spawn_blocking(move || {
            let request = imip_send_request(&store, account_id, from, email, now)
                .map_err(|e| PortError::Storage(e.to_string()))?;
            store
                .enqueue_send_once(request)
                .map_err(|e| PortError::Storage(e.to_string()))
        })
        .await
        .map_err(|e| PortError::Storage(format!("blocking iMIP outbox task failed: {e}")))?
    }
}

pub(crate) fn imip_send_request(
    store: &PimStore,
    account_id: AccountId,
    from: EmailAddress,
    email: BuiltImipEmail,
    now: DateTime<Utc>,
) -> Result<SendHoldRequest, StoreError> {
    let stored = store
        .blobs()
        .write_raw_eml(account_id, &email.raw_rfc5322)?;
    let words: Vec<&str> = email.text_plain.split_whitespace().collect();
    Ok(SendHoldRequest {
        account_id,
        thread_id: None,
        from,
        to: email.to,
        subject: email.subject,
        snippet: words.join(" "),
        rfc_message_id: email.rfc_message_id,
        raw_eml_relpath: stored.relpath,
        associated_remote_draft_id: None,
        hold_duration_secs: 0,
        now,
    })
}

#[async_trait]
impl CalDavStoreExt for PimStoreCalendarAdapter {
    async fn list_local_calendar_etags(
        &self,
        calendar_id: CalendarId,
    ) -> Result<HashMap<String, Option<String>>, PortError> {
        let store = self.store().clone();
        tokio::task::spawn_blocking(move || {
            let events = store
                .list_calendar_events(calendar_id)
                .map_err(|e| PortError::Storage(e.to_string()))?;
            let mut map = HashMap::new();
            for ev in events {
                if !ev.remote_id_or_href.is_empty() {
                    map.entry(ev.remote_id_or_href).or_insert(ev.remote_etag);
                }
            }
            Ok(map)
        })
        .await
        .map_err(|e| PortError::Storage(format!("blocking etag list failed: {e}")))?
    }

    async fn find_invite_ics_relpath(&self, key: &InviteKey) -> Result<Option<String>, PortError> {
        let store = self.store().clone();
        let key = key.clone();
        tokio::task::spawn_blocking(move || {
            let request = store
                .newest_invite_request(&key)
                .map_err(|e| PortError::Storage(e.to_string()))?;
            Ok(request.map(|link| link.raw_invite_ics_relpath))
        })
        .await
        .map_err(|e| PortError::Storage(format!("blocking invite link lookup failed: {e}")))?
    }

    async fn save_calendar_capabilities(
        &self,
        account_id: AccountId,
        capabilities: &CalendarCapabilities,
    ) -> Result<(), PortError> {
        let store = self.store().clone();
        let caps = capabilities.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(mut account) = store
                .get_account(account_id)
                .map_err(|e| PortError::Storage(e.to_string()))?
            {
                account.cal_capabilities = caps;
                store
                    .upsert_account(&account)
                    .map_err(|e| PortError::Storage(e.to_string()))?;
            }
            Ok(())
        })
        .await
        .map_err(|e| PortError::Storage(format!("blocking capability save failed: {e}")))?
    }

    async fn store_ics_blob(
        &self,
        account_id: AccountId,
        raw_ics: &str,
    ) -> Result<String, PortError> {
        let store = self.store().clone();
        let ics = raw_ics.to_string();
        tokio::task::spawn_blocking(move || {
            let stored = store
                .blobs()
                .write_ics(account_id, &ics)
                .map_err(|e| PortError::Storage(e.to_string()))?;
            Ok(stored.relpath)
        })
        .await
        .map_err(|e| PortError::Storage(format!("blocking ics blob write failed: {e}")))?
    }

    async fn record_series_ics(
        &self,
        account_id: AccountId,
        calendar_id: CalendarId,
        ical_uid: &str,
        raw_ics: &str,
    ) -> Result<(), PortError> {
        let relpath = self.store_ics_blob(account_id, raw_ics).await?;
        let store = self.store().clone();
        let uid = ical_uid.to_string();
        tokio::task::spawn_blocking(move || {
            store
                .record_series_ics(calendar_id, &uid, &relpath)
                .map_err(|e| PortError::Storage(e.to_string()))
        })
        .await
        .map_err(|e| PortError::Storage(format!("blocking ics pointer update failed: {e}")))?
    }
}

pub struct CalDavConnector {
    config: CalDavConfig,
    capabilities: CalendarCapabilities,
    account_id: AccountId,
    self_email: String,
    transport: CalDavTransport,
    discovery: Option<CalDavDiscoveryInfo>,
    calendar_supports_sync: HashMap<String, bool>,
    store: Option<Arc<dyn CalDavStoreExt>>,
    imip_outbox: Option<Arc<dyn ImipMailOutboxPort>>,
}

impl CalDavConnector {
    pub fn new(
        config: CalDavConfig,
        account_id: AccountId,
        self_email: impl Into<String>,
    ) -> Result<Self, ConnectorError> {
        let transport = CalDavTransport::new(&config)?;
        Ok(Self {
            config,
            capabilities: CalendarCapabilities::caldav_default(),
            account_id,
            self_email: self_email.into(),
            transport,
            discovery: None,
            calendar_supports_sync: HashMap::new(),
            store: None,
            imip_outbox: None,
        })
    }

    pub fn with_pim_store_adapter(mut self, adapter: Arc<PimStoreCalendarAdapter>) -> Self {
        self.store = Some(adapter.clone());
        self.imip_outbox = Some(adapter);
        self
    }

    pub fn with_store(mut self, store: Arc<dyn CalDavStoreExt>) -> Self {
        self.store = Some(store);
        self
    }

    pub fn with_imip_outbox(mut self, outbox: Arc<dyn ImipMailOutboxPort>) -> Self {
        self.imip_outbox = Some(outbox);
        self
    }

    pub fn discovery(&self) -> Option<&CalDavDiscoveryInfo> {
        self.discovery.as_ref()
    }

    pub fn identity_set(&self) -> AttendeeIdentitySet {
        let user_addresses = self
            .discovery
            .as_ref()
            .map(|d| d.calendar_user_address_set.clone())
            .unwrap_or_default();
        AttendeeIdentitySet::new(self.self_email.clone())
            .with_display_name(self.config.display_name.clone())
            .with_aliases(self.config.aliases.clone())
            .with_calendar_user_addresses(user_addresses)
    }

    pub async fn discover(&mut self) -> Result<CalDavDiscoveryInfo, ConnectorError> {
        let info = self.transport.discover().await?;
        self.capabilities.supports_caldav_auto_schedule = info.supports_calendar_auto_schedule;
        self.discovery = Some(info.clone());

        if let Some(store) = &self.store {
            let _ = store
                .save_calendar_capabilities(self.account_id, &self.capabilities)
                .await;
        }
        Ok(info)
    }

    async fn ensure_discovered(&mut self) -> Result<CalDavDiscoveryInfo, ConnectorError> {
        if let Some(info) = &self.discovery {
            return Ok(info.clone());
        }
        self.discover().await
    }

    pub async fn sync_calendar_with_store(
        &mut self,
        store: &dyn CalDavStoreExt,
        remote_calendar_href: &str,
        window: CalendarExpansionWindow,
    ) -> Result<CalendarDeltaApplyReport, ConnectorError> {
        self.ensure_discovered().await?;
        let supports_sync = self
            .calendar_supports_sync
            .get(remote_calendar_href)
            .copied()
            .unwrap_or(self.capabilities.supports_sync_token);
        let identity = self.identity_set();

        sync::sync_calendar_with_recovery(
            &self.transport,
            store,
            self.account_id,
            remote_calendar_href,
            &identity,
            supports_sync,
            window,
        )
        .await
    }

    pub async fn sync_all_calendars(
        &mut self,
        store: &dyn CalDavStoreExt,
        window: CalendarExpansionWindow,
    ) -> Result<Vec<CalendarDeltaApplyReport>, ConnectorError> {
        let remote_calendars = self.list_calendars().await?;
        let persisted = store
            .upsert_calendars(self.account_id, remote_calendars)
            .await?;

        let mut reports = Vec::with_capacity(persisted.len());
        for cal in persisted {
            let report = self
                .sync_calendar_with_store(store, &cal.remote_id_or_href, window)
                .await?;
            reports.push(report);
        }
        Ok(reports)
    }

    /// Sends the pending calendar changes in order. A refused change is tried again later, up to
    /// `max_attempts` times. After an interruption, the caller must pause the claimed change.
    pub async fn drain_calendar_outbox(
        &mut self,
        store: &dyn CalDavStoreExt,
        imip_outbox: Option<&dyn ImipMailOutboxPort>,
        now: DateTime<Utc>,
        max_attempts: u32,
    ) -> Result<CalendarDrain, ConnectorError> {
        let mut drained = CalendarDrain::default();
        while let Some(mutation) = store
            .claim_next_calendar_mutation(self.account_id, now)
            .await?
        {
            let err = match self.send_mutation(store, imip_outbox, &mutation, now).await {
                Ok(receipt) => {
                    store
                        .complete_calendar_mutation(mutation.id, &receipt)
                        .await?;
                    drained.processed += 1;
                    continue;
                }
                Err(err) => err,
            };
            if err.is_transient() {
                drained.interrupted_by = Some((mutation.id, err));
                break;
            }
            let can_pass = matches!(
                err,
                ConnectorError::Refused(_) | ConnectorError::AuthRevoked(_)
            );
            if can_pass && mutation.attempts < max_attempts {
                let backoff_ms = CALENDAR_RETRY_MS << mutation.attempts.min(6);
                let retry_at = now + Duration::milliseconds(backoff_ms as i64);
                store
                    .schedule_calendar_mutation_retry(mutation.id, &err.to_string(), retry_at)
                    .await?;
                break;
            }
            store
                .rollback_calendar_mutation(mutation.id, &err.to_string())
                .await?;
            drained.processed += 1;
        }
        Ok(drained)
    }

    async fn send_mutation(
        &mut self,
        store: &dyn CalDavStoreExt,
        imip_outbox: Option<&dyn ImipMailOutboxPort>,
        mutation: &CalendarOutboxMutation,
        now: DateTime<Utc>,
    ) -> Result<CalendarMutationReceipt, ConnectorError> {
        self.ensure_discovered().await?;
        let sender = sync::ChangeSender {
            transport: &self.transport,
            store,
            imip_outbox: imip_outbox.or(self.imip_outbox.as_deref()),
            identity: &self.identity_set(),
            capabilities: &self.capabilities,
            retry_once_on_412: self.config.retry_once_on_412,
            account_id: self.account_id,
            mutation_id: mutation.id,
            now,
        };
        sender.send(&mutation.op).await
    }

    pub async fn apply_inbound_itip_message(
        &self,
        store: &PimStoreCalendarAdapter,
        calendar_id: CalendarId,
        raw_ics: &str,
        window: CalendarExpansionWindow,
    ) -> Result<Vec<ItipIngestAction>, ConnectorError> {
        let parsed = pigeon_core::ical::parse_icalendar(raw_ics)
            .map_err(|e| ConnectorError::Permanent(format!("invalid inbound iTIP .ics: {e}")))?;

        let mut existing_states = Vec::new();
        let mut existing_models = Vec::new();
        for parsed_ev in &parsed.events {
            let local = store
                .get_events_by_ical_uid(self.account_id, &parsed_ev.uid)
                .await?;
            for ev in local {
                let attendees = store.get_event_attendees(ev.id).await?;
                existing_states.push(ExistingEventState::new(&ev, attendees.clone()));
                existing_models.push((ev, attendees));
            }
        }

        let actions = process_inbound_itip(raw_ics, &existing_states).map_err(|e| {
            ConnectorError::Permanent(format!("failed to process inbound iTIP: {e}"))
        })?;

        let identity = self.identity_set();
        let mut delta_items = Vec::new();
        for action in &actions {
            match action {
                ItipIngestAction::UpsertRequest { parsed: ev, .. }
                | ItipIngestAction::CancelOccurrence { parsed: ev, .. } => {
                    let (mut model_ev, mut attendees) = sync::parsed_event_to_model(
                        ev,
                        self.account_id,
                        calendar_id,
                        "",
                        None,
                        &identity,
                    );
                    if let Some((prev_ev, _)) = existing_models.iter().find(|(e, _)| {
                        e.ical_uid == ev.uid && e.recurrence_id_utc == ev.recurrence_id_utc
                    }) {
                        model_ev.id = prev_ev.id;
                        model_ev.remote_id_or_href = prev_ev.remote_id_or_href.clone();
                        model_ev.remote_etag = prev_ev.remote_etag.clone();
                        for att in &mut attendees {
                            att.event_id = model_ev.id;
                        }
                    }
                    delta_items.push(CalendarDeltaItem::EventUpserted {
                        event: Box::new(model_ev),
                        attendees,
                        raw_ics: Some(raw_ics.to_string()),
                    });
                }
                ItipIngestAction::UpdateAttendeePartstat { uid, .. }
                | ItipIngestAction::CancelSeries { uid, .. } => {
                    let target_rec = match action {
                        ItipIngestAction::UpdateAttendeePartstat {
                            recurrence_id_utc, ..
                        } => *recurrence_id_utc,
                        _ => None,
                    };
                    if let Some((prev_ev, prev_atts)) = existing_models
                        .iter()
                        .find(|(e, _)| e.ical_uid == *uid && e.recurrence_id_utc == target_rec)
                    {
                        let mut updated_ev = prev_ev.clone();
                        let mut updated_atts = prev_atts.clone();
                        if apply_itip_action_to_event(&mut updated_ev, &mut updated_atts, action) {
                            delta_items.push(CalendarDeltaItem::EventUpserted {
                                event: Box::new(updated_ev),
                                attendees: updated_atts,
                                raw_ics: None,
                            });
                        }
                    }
                }
                ItipIngestAction::IgnoredStale { .. } => {}
            }
        }

        if !delta_items.is_empty() {
            store
                .apply_calendar_delta(
                    self.account_id,
                    calendar_id,
                    delta_items,
                    None,
                    false,
                    window,
                )
                .await?;
        }

        Ok(actions)
    }
}

#[async_trait]
impl CalendarSyncDriver for CalDavConnector {
    fn capabilities(&self) -> &CalendarCapabilities {
        &self.capabilities
    }

    async fn list_calendars(&mut self) -> Result<Vec<RemoteCalendar>, ConnectorError> {
        let info = self.ensure_discovered().await?;
        let found = self
            .transport
            .find_calendars(&info.calendar_home_set_href)
            .await?;

        let mut any_sync = false;
        let mut calendars = Vec::with_capacity(found.len());
        let primary = found.iter().position(|cal| cal.is_writable).unwrap_or(0);
        for (idx, calendar) in found.iter().enumerate() {
            let supports_sync = calendar.collection.supports_sync;
            self.calendar_supports_sync
                .insert(calendar.collection.href.clone(), supports_sync);
            any_sync |= supports_sync;
            calendars.push(sync::found_calendar_to_remote_calendar(
                calendar,
                idx == primary,
            ));
        }

        self.capabilities.supports_sync_token = any_sync;
        if let Some(disc) = &mut self.discovery {
            disc.supports_sync_collection = any_sync;
        }
        if let Some(store) = &self.store {
            let _ = store
                .save_calendar_capabilities(self.account_id, &self.capabilities)
                .await;
        }

        Ok(calendars)
    }

    async fn pull_calendar_delta(
        &mut self,
        remote_calendar_id: &str,
        cursor: Option<&CalendarSyncCursor>,
        sink: &mut dyn SyncBatchSink<CalendarDeltaItem>,
    ) -> Result<CalendarSyncCursor, ConnectorError> {
        self.ensure_discovered().await?;
        let calendar_id = if let Some(store) = &self.store {
            store
                .get_calendar_by_remote_id(self.account_id, remote_calendar_id)
                .await?
                .map(|c| c.id)
                .unwrap_or_else(CalendarId::new_v7)
        } else {
            CalendarId::new_v7()
        };

        let supports_sync = self
            .calendar_supports_sync
            .get(remote_calendar_id)
            .copied()
            .unwrap_or(self.capabilities.supports_sync_token);
        let identity = self.identity_set();

        sync::pull_calendar_delta(
            &self.transport,
            self.store.as_deref(),
            self.account_id,
            calendar_id,
            remote_calendar_id,
            &identity,
            supports_sync,
            cursor,
            sink,
        )
        .await
    }
}

use std::str::FromStr;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use pigeon_core::ical::{clamp_calendar_date, clamp_calendar_ms, clamp_calendar_range};
use pigeon_core::model::{
    Account, AccountId, AttachmentId, AttachmentMeta, BodyCacheState, Calendar,
    CalendarCapabilities, CalendarEvent, CalendarId, CalendarOccurrence, CalendarOutboxMutation,
    CalendarOutboxOp, Collection, CollectionId, CollectionKind, ContactFrecency, EmailAddress,
    EventAttendee, EventId, EventStatus, InviteLink, ItipMethod, Message, MessageId, MutationId,
    OutboxMutation, OutboxOp, OutboxStatus, OutboxTargetKind, ProviderCapabilities, ProviderKind,
    RsvpStatus, SenderPreference, SnoozeEntry, SnoozeState, SyncCursor, SystemRole, ThreadId,
    ThreadSummary,
};
use rusqlite::Row;
use serde::de::DeserializeOwned;

use crate::error::{StoreError, StoreResult};

pub(crate) fn dt_to_ms(dt: DateTime<Utc>) -> i64 {
    dt.timestamp_millis()
}

pub(crate) fn ms_to_dt(ms: i64) -> StoreResult<DateTime<Utc>> {
    Utc.timestamp_millis_opt(ms)
        .single()
        .ok_or_else(|| StoreError::CorruptData(format!("invalid UTC timestamp ms: {ms}")))
}

pub(crate) fn opt_ms_to_dt(ms: Option<i64>) -> StoreResult<Option<DateTime<Utc>>> {
    ms.map(ms_to_dt).transpose()
}

pub(crate) fn parse_naive_date_opt(raw: Option<String>) -> StoreResult<Option<NaiveDate>> {
    raw.map(|value| {
        NaiveDate::parse_from_str(&value, "%Y-%m-%d")
            .map_err(|err| StoreError::CorruptData(format!("invalid NaiveDate {value}: {err}")))
    })
    .transpose()
}

pub(crate) fn format_naive_date_opt(date: Option<NaiveDate>) -> Option<String> {
    date.map(|d| d.format("%Y-%m-%d").to_string())
}

pub(crate) fn parse_id<T>(raw: String) -> StoreResult<T>
where
    T: FromStr<Err = pigeon_core::PimCoreError>,
{
    raw.parse().map_err(StoreError::Core)
}

pub(crate) fn parse_opt_id<T>(raw: Option<String>) -> StoreResult<Option<T>>
where
    T: FromStr<Err = pigeon_core::PimCoreError>,
{
    raw.map(parse_id).transpose()
}

pub(crate) fn parse_json<T: DeserializeOwned>(raw: &str) -> StoreResult<T> {
    serde_json::from_str(raw).map_err(StoreError::Json)
}

pub(crate) fn parse_snooze_state(raw: &str) -> StoreResult<SnoozeState> {
    match raw {
        "scheduled" => Ok(SnoozeState::Scheduled),
        "waking" => Ok(SnoozeState::Waking),
        "completed" => Ok(SnoozeState::Completed),
        "cancelled" => Ok(SnoozeState::Cancelled),
        other => Err(StoreError::CorruptData(format!(
            "invalid snooze_state: {other}"
        ))),
    }
}

pub(crate) fn snooze_state_as_str(state: SnoozeState) -> &'static str {
    match state {
        SnoozeState::Scheduled => "scheduled",
        SnoozeState::Waking => "waking",
        SnoozeState::Completed => "completed",
        SnoozeState::Cancelled => "cancelled",
    }
}

pub(crate) fn row_to_account(row: &Row<'_>) -> StoreResult<Account> {
    let id: AccountId = parse_id(row.get::<_, String>(0)?)?;
    let provider: ProviderKind = parse_id(row.get::<_, String>(1)?)?;
    let primary_email: String = row.get(2)?;
    let display_name: String = row.get(3)?;
    let accent_color_hex: i64 = row.get(4)?;
    let mail_sync_cursor: SyncCursor = parse_json(&row.get::<_, String>(5)?)?;
    let mail_capabilities: ProviderCapabilities = parse_json(&row.get::<_, String>(6)?)?;
    let cal_capabilities: CalendarCapabilities = parse_json(&row.get::<_, String>(7)?)?;
    let settings = parse_json(&row.get::<_, String>(8)?)?;
    let created_at = ms_to_dt(row.get::<_, i64>(9)?)?;

    Ok(Account {
        id,
        provider,
        primary_email,
        display_name,
        accent_color_hex: u32::try_from(accent_color_hex).unwrap_or(0),
        mail_sync_cursor,
        mail_capabilities,
        cal_capabilities,
        settings,
        created_at,
    })
}

pub(crate) fn row_to_collection(row: &Row<'_>) -> StoreResult<Collection> {
    let id: CollectionId = parse_id(row.get::<_, String>(0)?)?;
    let account_id: AccountId = parse_id(row.get::<_, String>(1)?)?;
    let remote_id: String = row.get(2)?;
    let display_name: String = row.get(3)?;
    let kind: CollectionKind = parse_id(row.get::<_, String>(4)?)?;
    let system_role: Option<SystemRole> = parse_opt_id(row.get::<_, Option<String>>(5)?)?;
    let unread_threads: i64 = row.get(6)?;
    let total_threads: i64 = row.get(7)?;
    let imap_uid_validity: Option<i64> = row.get(8)?;
    let imap_uid_next: Option<i64> = row.get(9)?;
    let imap_highest_modseq: Option<i64> = row.get(10)?;
    let imap_min_synced_uid: Option<i64> = row.get(11)?;
    let path = parse_json(&row.get::<_, String>(12)?)?;

    Ok(Collection {
        id,
        account_id,
        remote_id,
        display_name,
        kind,
        system_role,
        unread_threads: u32::try_from(unread_threads).unwrap_or(0),
        total_threads: u32::try_from(total_threads).unwrap_or(0),
        imap_uid_validity: imap_uid_validity.and_then(|v| u32::try_from(v).ok()),
        imap_uid_next: imap_uid_next.and_then(|v| u32::try_from(v).ok()),
        imap_highest_modseq: imap_highest_modseq.and_then(|v| u64::try_from(v).ok()),
        imap_min_synced_uid: imap_min_synced_uid.and_then(|v| u32::try_from(v).ok()),
        path,
    })
}

pub(crate) const THREAD_SELECT_COLUMNS: &str = "id, account_id, remote_thread_id, subject, normalized_subject, snippet, \
    participants_json, message_count, unread_count, in_inbox, is_done_archived, \
    in_trash_only, is_pinned, is_starred, is_muted, has_attachments, \
    has_calendar_invite, invite_rsvp_status, snoozed_until_ms, last_message_at_ms";

pub(crate) fn row_to_thread_summary(row: &Row<'_>) -> StoreResult<ThreadSummary> {
    let id: ThreadId = parse_id(row.get::<_, String>(0)?)?;
    let account_id: AccountId = parse_id(row.get::<_, String>(1)?)?;
    let remote_thread_id: Option<String> = row.get(2)?;
    let subject: String = row.get(3)?;
    let normalized_subject: String = row.get(4)?;
    let snippet: String = row.get(5)?;
    let participants_preview: Vec<EmailAddress> = parse_json(&row.get::<_, String>(6)?)?;
    let message_count: i64 = row.get(7)?;
    let unread_count: i64 = row.get(8)?;
    let in_inbox: i64 = row.get(9)?;
    let is_done_archived: i64 = row.get(10)?;
    let in_trash_only: i64 = row.get(11)?;
    let is_pinned: i64 = row.get(12)?;
    let is_starred: i64 = row.get(13)?;
    let is_muted: i64 = row.get(14)?;
    let has_attachments: i64 = row.get(15)?;
    let has_calendar_invite: i64 = row.get(16)?;
    let invite_rsvp_status: Option<RsvpStatus> = parse_opt_id(row.get::<_, Option<String>>(17)?)?;
    let snoozed_until = opt_ms_to_dt(row.get::<_, Option<i64>>(18)?)?;
    let last_message_at = ms_to_dt(row.get::<_, i64>(19)?)?;

    Ok(ThreadSummary {
        id,
        account_id,
        remote_thread_id,
        subject,
        normalized_subject,
        snippet,
        participants_preview,
        message_count: u32::try_from(message_count).unwrap_or(0),
        unread_count: u32::try_from(unread_count).unwrap_or(0),
        in_inbox: in_inbox != 0,
        is_done_archived: is_done_archived != 0,
        in_trash_only: in_trash_only != 0,
        is_pinned: is_pinned != 0,
        is_starred: is_starred != 0,
        is_muted: is_muted != 0,
        has_attachments: has_attachments != 0,
        has_calendar_invite: has_calendar_invite != 0,
        invite_rsvp_status,
        snoozed_until,
        last_message_at,
        collection_badges: Vec::new(),
    })
}

pub(crate) fn row_to_message(row: &Row<'_>) -> StoreResult<Message> {
    let id: MessageId = parse_id(row.get::<_, String>(0)?)?;
    let thread_id: ThreadId = parse_id(row.get::<_, String>(1)?)?;
    let account_id: AccountId = parse_id(row.get::<_, String>(2)?)?;
    let remote_id: String = row.get(3)?;
    let rfc_message_id: Option<String> = row.get(4)?;
    let header_fingerprint: String = row.get(5)?;
    let orphaned_at = opt_ms_to_dt(row.get::<_, Option<i64>>(6)?)?;
    let in_reply_to: Option<String> = row.get(7)?;
    let references: Vec<String> = parse_json(&row.get::<_, String>(8)?)?;
    let from: Vec<EmailAddress> = parse_json(&row.get::<_, String>(9)?)?;
    let to: Vec<EmailAddress> = parse_json(&row.get::<_, String>(10)?)?;
    let cc: Vec<EmailAddress> = parse_json(&row.get::<_, String>(11)?)?;
    let bcc: Vec<EmailAddress> = parse_json(&row.get::<_, String>(12)?)?;
    let reply_to: Vec<EmailAddress> = parse_json(&row.get::<_, String>(13)?)?;
    let subject: String = row.get(14)?;
    let novel_snippet: String = row.get(15)?;
    let plain_search_text: String = row.get(16)?;
    let sent_at = ms_to_dt(row.get::<_, i64>(17)?)?;
    let received_at = ms_to_dt(row.get::<_, i64>(18)?)?;
    let is_unread: i64 = row.get(19)?;
    let is_starred: i64 = row.get(20)?;
    let is_draft: i64 = row.get(21)?;
    let is_optimistic_send: i64 = row.get(22)?;
    let body_cache_state = BodyCacheState::try_from(row.get::<_, i64>(23)?)?;
    let sanitized_html_relpath: Option<String> = row.get(24)?;
    let quoted_html_relpath: Option<String> = row.get(25)?;
    let raw_eml_relpath: Option<String> = row.get(26)?;

    Ok(Message {
        id,
        thread_id,
        account_id,
        remote_id,
        rfc_message_id,
        header_fingerprint,
        orphaned_at,
        in_reply_to,
        references,
        from,
        to,
        cc,
        bcc,
        reply_to,
        subject,
        novel_snippet,
        plain_search_text,
        sent_at,
        received_at,
        is_unread: is_unread != 0,
        is_starred: is_starred != 0,
        is_draft: is_draft != 0,
        is_optimistic_send: is_optimistic_send != 0,
        body_cache_state,
        sanitized_html_relpath,
        quoted_html_relpath,
        raw_eml_relpath,
    })
}

pub(crate) fn row_to_attachment(row: &Row<'_>) -> StoreResult<AttachmentMeta> {
    let id: AttachmentId = parse_id(row.get::<_, String>(0)?)?;
    let message_id: MessageId = parse_id(row.get::<_, String>(1)?)?;
    let thread_id: ThreadId = parse_id(row.get::<_, String>(2)?)?;
    let remote_part_id: String = row.get(3)?;
    let filename: String = row.get(4)?;
    let mime_type: String = row.get(5)?;
    let byte_size: i64 = row.get(6)?;
    let content_id: Option<String> = row.get(7)?;
    let is_inline: i64 = row.get(8)?;
    let is_calendar_invite: i64 = row.get(9)?;
    let sha256_hex: Option<String> = row.get(10)?;
    let local_cache_relpath: Option<String> = row.get(11)?;

    Ok(AttachmentMeta {
        id,
        message_id,
        thread_id,
        remote_part_id,
        filename,
        mime_type,
        byte_size: u64::try_from(byte_size).unwrap_or(0),
        content_id,
        is_inline: is_inline != 0,
        is_calendar_invite: is_calendar_invite != 0,
        sha256_hex,
        local_cache_relpath,
    })
}

pub(crate) fn row_to_invite_link(row: &Row<'_>) -> StoreResult<InviteLink> {
    let message_id: MessageId = parse_id(row.get::<_, String>(0)?)?;
    let thread_id: ThreadId = parse_id(row.get::<_, String>(1)?)?;
    let account_id: AccountId = parse_id(row.get::<_, String>(2)?)?;
    let itip_method: ItipMethod = parse_id(row.get::<_, String>(3)?)?;
    let ical_uid: String = row.get(4)?;
    let recurrence_id_utc = row.get::<_, Option<i64>>(5)?.map(clamp_calendar_ms);
    let sequence: i64 = row.get(6)?;
    let (snapshot_start, snapshot_end) = clamp_calendar_range(
        clamp_calendar_ms(row.get::<_, i64>(7)?),
        clamp_calendar_ms(row.get::<_, i64>(8)?),
    );
    let snapshot_summary: String = row.get(9)?;
    let organizer_email: Option<String> = row.get(10)?;
    let raw_invite_ics_relpath: String = row.get(11)?;

    Ok(InviteLink {
        message_id,
        thread_id,
        account_id,
        itip_method,
        ical_uid,
        recurrence_id_utc,
        sequence: i32::try_from(sequence).unwrap_or(0),
        snapshot_start,
        snapshot_end,
        snapshot_summary,
        organizer_email,
        raw_invite_ics_relpath,
    })
}

pub(crate) fn row_to_outbox_mutation(row: &Row<'_>) -> StoreResult<OutboxMutation> {
    let id: MutationId = parse_id(row.get::<_, String>(0)?)?;
    let account_id: AccountId = parse_id(row.get::<_, String>(1)?)?;
    let idempotency_key: String = row.get(2)?;
    let target_entity_kind: OutboxTargetKind = parse_id(row.get::<_, String>(3)?)?;
    let target_entity_id: String = row.get(4)?;
    let mutation_seq: i64 = row.get(5)?;
    let op: OutboxOp = parse_json(&row.get::<_, String>(6)?)?;
    let status: OutboxStatus = parse_id(row.get::<_, String>(7)?)?;
    let not_before = opt_ms_to_dt(row.get::<_, Option<i64>>(8)?)?;
    let attempts: i64 = row.get(9)?;
    let next_retry_at = opt_ms_to_dt(row.get::<_, Option<i64>>(10)?)?;
    let last_error: Option<String> = row.get(11)?;
    let created_at = ms_to_dt(row.get::<_, i64>(12)?)?;

    Ok(OutboxMutation {
        id,
        account_id,
        idempotency_key,
        target_entity_kind,
        target_entity_id,
        mutation_seq,
        op,
        status,
        not_before,
        attempts: u32::try_from(attempts).unwrap_or(0),
        next_retry_at,
        last_error,
        created_at,
    })
}

pub(crate) fn row_to_calendar_outbox_mutation(
    row: &Row<'_>,
) -> StoreResult<CalendarOutboxMutation> {
    let id: MutationId = parse_id(row.get::<_, String>(0)?)?;
    let account_id: AccountId = parse_id(row.get::<_, String>(1)?)?;
    let idempotency_key: String = row.get(2)?;
    let target_entity_kind: OutboxTargetKind = parse_id(row.get::<_, String>(3)?)?;
    let target_entity_id: String = row.get(4)?;
    let mutation_seq: i64 = row.get(5)?;
    let op: CalendarOutboxOp = parse_json(&row.get::<_, String>(6)?)?;
    let status: OutboxStatus = parse_id(row.get::<_, String>(7)?)?;
    let attempts: i64 = row.get(8)?;
    let next_retry_at = opt_ms_to_dt(row.get::<_, Option<i64>>(9)?)?;
    let last_error: Option<String> = row.get(10)?;
    let created_at = ms_to_dt(row.get::<_, i64>(11)?)?;

    Ok(CalendarOutboxMutation {
        id,
        account_id,
        idempotency_key,
        target_entity_kind,
        target_entity_id,
        mutation_seq,
        op,
        status,
        attempts: u32::try_from(attempts).unwrap_or(0),
        next_retry_at,
        last_error,
        created_at,
    })
}

pub(crate) fn row_to_snooze_entry(row: &Row<'_>) -> StoreResult<SnoozeEntry> {
    let thread_id: ThreadId = parse_id(row.get::<_, String>(0)?)?;
    let account_id: AccountId = parse_id(row.get::<_, String>(1)?)?;
    let snoozed_at = ms_to_dt(row.get::<_, i64>(2)?)?;
    let wake_at = ms_to_dt(row.get::<_, i64>(3)?)?;
    let restore_collections: Vec<CollectionId> = parse_json(&row.get::<_, String>(4)?)?;
    let synced_collection_id: Option<CollectionId> =
        parse_opt_id(row.get::<_, Option<String>>(5)?)?;
    let state = parse_snooze_state(&row.get::<_, String>(6)?)?;

    Ok(SnoozeEntry {
        thread_id,
        account_id,
        snoozed_at,
        wake_at,
        restore_collections,
        synced_collection_id,
        state,
    })
}

pub(crate) fn row_to_calendar(row: &Row<'_>) -> StoreResult<Calendar> {
    let id: CalendarId = parse_id(row.get::<_, String>(0)?)?;
    let account_id: AccountId = parse_id(row.get::<_, String>(1)?)?;
    let remote_id_or_href: String = row.get(2)?;
    let display_name: String = row.get(3)?;
    let color_hex: i64 = row.get(4)?;
    let timezone_iana: String = row.get(5)?;
    let is_primary: i64 = row.get(6)?;
    let is_writable: i64 = row.get(7)?;
    let is_visible: i64 = row.get(8)?;
    let sync_token_or_ctag: Option<String> = row.get(9)?;

    Ok(Calendar {
        id,
        account_id,
        remote_id_or_href,
        display_name,
        color_hex: u32::try_from(color_hex).unwrap_or(0),
        timezone_iana,
        is_primary: is_primary != 0,
        is_writable: is_writable != 0,
        is_visible: is_visible != 0,
        sync_token_or_ctag,
    })
}

pub(crate) fn row_to_calendar_event(row: &Row<'_>) -> StoreResult<CalendarEvent> {
    let id: EventId = parse_id(row.get::<_, String>(0)?)?;
    let calendar_id: CalendarId = parse_id(row.get::<_, String>(1)?)?;
    let account_id: AccountId = parse_id(row.get::<_, String>(2)?)?;
    let remote_id_or_href: String = row.get(3)?;
    let remote_etag: Option<String> = row.get(4)?;
    let ical_uid: String = row.get(5)?;
    let recurrence_id_utc = row.get::<_, Option<i64>>(6)?.map(clamp_calendar_ms);
    let sequence: i64 = row.get(7)?;
    let summary: String = row.get(8)?;
    let description: String = row.get(9)?;
    let location: Option<String> = row.get(10)?;
    let conference_url: Option<String> = row.get(11)?;
    let (start_utc, end_utc) = clamp_calendar_range(
        clamp_calendar_ms(row.get::<_, i64>(12)?),
        clamp_calendar_ms(row.get::<_, i64>(13)?),
    );
    let timezone_iana: String = row.get(14)?;
    let is_all_day: i64 = row.get(15)?;
    let all_day_start_date =
        parse_naive_date_opt(row.get::<_, Option<String>>(16)?)?.map(clamp_calendar_date);
    let all_day_end_date = parse_naive_date_opt(row.get::<_, Option<String>>(17)?)?
        .map(clamp_calendar_date)
        .map(|end| all_day_start_date.map_or(end, |start| end.max(start)));
    let rrule: Option<String> = row.get(18)?;
    let rdates_ms: Vec<i64> = parse_json(&row.get::<_, String>(19)?)?;
    let exdates_ms: Vec<i64> = parse_json(&row.get::<_, String>(20)?)?;
    let status: EventStatus = parse_id(row.get::<_, String>(21)?)?;
    let organizer_email: Option<String> = row.get(22)?;
    let organizer_name: Option<String> = row.get(23)?;
    let organizer_dtstamp_utc = row.get::<_, Option<i64>>(24)?.map(clamp_calendar_ms);
    let self_rsvp: Option<RsvpStatus> = parse_opt_id(row.get::<_, Option<String>>(25)?)?;
    let raw_ics_relpath: Option<String> = row.get(26)?;

    let rdates_utc: Vec<DateTime<Utc>> = rdates_ms.into_iter().map(clamp_calendar_ms).collect();
    let exdates_utc: Vec<DateTime<Utc>> = exdates_ms.into_iter().map(clamp_calendar_ms).collect();
    let organizer = organizer_email.map(|email| EmailAddress::new(organizer_name, email));

    Ok(CalendarEvent {
        id,
        calendar_id,
        account_id,
        remote_id_or_href,
        remote_etag,
        ical_uid,
        recurrence_id_utc,
        sequence: i32::try_from(sequence).unwrap_or(0),
        summary,
        description,
        location,
        conference_url,
        start_utc,
        end_utc,
        timezone_iana,
        is_all_day: is_all_day != 0,
        all_day_start_date,
        all_day_end_date,
        rrule,
        rdates_utc,
        exdates_utc,
        status,
        organizer,
        organizer_dtstamp_utc,
        self_rsvp,
        raw_ics_relpath,
    })
}

pub(crate) fn row_to_calendar_occurrence(row: &Row<'_>) -> StoreResult<CalendarOccurrence> {
    let event_id: EventId = parse_id(row.get::<_, String>(0)?)?;
    let calendar_id: CalendarId = parse_id(row.get::<_, String>(1)?)?;
    let account_id: AccountId = parse_id(row.get::<_, String>(2)?)?;
    let ical_uid: String = row.get(3)?;
    let (occurrence_start, occurrence_end) = clamp_calendar_range(
        clamp_calendar_ms(row.get::<_, i64>(4)?),
        clamp_calendar_ms(row.get::<_, i64>(5)?),
    );
    let is_all_day: i64 = row.get(6)?;
    let self_rsvp_status: Option<RsvpStatus> = parse_opt_id(row.get::<_, Option<String>>(7)?)?;

    Ok(CalendarOccurrence {
        event_id,
        calendar_id,
        account_id,
        ical_uid,
        occurrence_start,
        occurrence_end,
        is_all_day: is_all_day != 0,
        self_rsvp_status,
    })
}

pub(crate) fn row_to_event_attendee(row: &Row<'_>) -> StoreResult<EventAttendee> {
    let event_id: EventId = parse_id(row.get::<_, String>(0)?)?;
    let email: String = row.get(1)?;
    let display_name: Option<String> = row.get(2)?;
    let is_organizer: i64 = row.get(3)?;
    let is_self: i64 = row.get(4)?;
    let partstat: RsvpStatus = parse_id(row.get::<_, String>(5)?)?;
    let rsvp_requested: i64 = row.get(6)?;
    let attendee_dtstamp_utc = opt_ms_to_dt(row.get::<_, Option<i64>>(7)?)?;
    let comment: Option<String> = row.get(8)?;

    Ok(EventAttendee {
        event_id,
        email,
        display_name,
        is_organizer: is_organizer != 0,
        is_self: is_self != 0,
        partstat,
        rsvp_requested: rsvp_requested != 0,
        attendee_dtstamp_utc,
        comment,
    })
}

pub(crate) fn row_to_sender_preference(row: &Row<'_>) -> StoreResult<SenderPreference> {
    Ok(SenderPreference {
        sender_email_or_domain: row.get(0)?,
        prefer_original_html: row.get::<_, i64>(1)? != 0,
        allow_remote_images: row.get::<_, i64>(2)? != 0,
        updated_at: ms_to_dt(row.get::<_, i64>(3)?)?,
    })
}

pub(crate) fn row_to_contact_frecency(row: &Row<'_>) -> StoreResult<ContactFrecency> {
    Ok(ContactFrecency {
        email: row.get(0)?,
        display_name: row.get(1)?,
        sent_count: u32::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
        received_count: u32::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
        last_interaction_at: ms_to_dt(row.get::<_, i64>(4)?)?,
    })
}

use std::collections::HashMap;
use std::str::FromStr;

use async_trait::async_trait;
use chrono::{DateTime, Datelike, Days, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use pigeon_ai::{PigeonReadToolCall, PigeonToolExecutor};
use pigeon_core::email_ast::html_to_plain_text;
use pigeon_core::ical::expand_events_in_window;
use pigeon_core::model::{
    AccountId, CalendarEvent, CalendarId, EmailAddress, EventId, EventStatus, Message, RsvpStatus,
    ThreadId, WorkSchedule,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::search::{SearchFolder, parse_search_query};
use crate::writer::PimStore;

const DEFAULT_MAIL_SEARCH_LIMIT: usize = 10;
const MAX_MAIL_SEARCH_LIMIT: usize = 25;
const DEFAULT_THREAD_MESSAGES_LIMIT: usize = 20;
const MAX_THREAD_MESSAGES_LIMIT: usize = 50;
const DEFAULT_CONTACT_SEARCH_LIMIT: usize = 15;
const MAX_CONTACT_SEARCH_LIMIT: usize = 50;
const MAX_FREE_SLOTS_RETURNED: usize = 50;
pub const MAX_CALENDAR_QUERY_DAYS: i64 = 90;
pub const MAX_CALENDAR_EVENTS_RETURNED: usize = 200;
pub(crate) const MAX_MESSAGE_BODY_CHARS: usize = 4_000;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiWorkspaceContext {
    pub active_thread_id: Option<ThreadId>,
    pub active_account_id: Option<AccountId>,
    pub active_folder_name: Option<String>,
    pub calendar_range_start: Option<DateTime<Utc>>,
    pub calendar_range_end: Option<DateTime<Utc>>,
    pub work_schedule: Option<WorkSchedule>,
    pub user_timezone: Option<String>,
    pub current_time: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComputedFreeSlot {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub duration_minutes: i64,
}

#[derive(Clone)]
pub struct StorePigeonToolExecutor {
    store: PimStore,
    workspace_context: AiWorkspaceContext,
}

impl StorePigeonToolExecutor {
    pub fn new(store: PimStore, workspace_context: AiWorkspaceContext) -> Self {
        Self {
            store,
            workspace_context,
        }
    }

    fn execute_get_workspace_context(&self) -> Result<Value, String> {
        let now = self.workspace_context.current_time.unwrap_or_else(Utc::now);
        let tz_name = self
            .workspace_context
            .user_timezone
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("UTC");
        let tz = Tz::from_str(tz_name).unwrap_or(Tz::UTC);
        let local_now = now.with_timezone(&tz);

        let active_thread = match self.workspace_context.active_thread_id {
            Some(thread_id) => self
                .store
                .get_thread_summary(thread_id)
                .map_err(|err| err.to_string())?
                .map(|summary| {
                    let account_email = self
                        .store
                        .get_account(summary.account_id)
                        .ok()
                        .flatten()
                        .map(|a| a.primary_email);
                    json!({
                        "thread_id": summary.id.to_string(),
                        "subject": summary.subject,
                        "participants": format_addresses(&summary.participants_preview),
                        "latest_snippet": summary.snippet,
                        "last_message_at": summary.last_message_at.to_rfc3339(),
                        "unread_count": summary.unread_count,
                        "account_email": account_email,
                    })
                }),
            None => None,
        };

        let active_account_email = match self.workspace_context.active_account_id {
            Some(account_id) => self
                .store
                .get_account(account_id)
                .map_err(|err| err.to_string())?
                .map(|a| a.primary_email),
            None => None,
        };

        Ok(json!({
            "current_time_utc": now.to_rfc3339(),
            "current_time_local": local_now.to_rfc3339(),
            "current_date_local": local_now.format("%Y-%m-%d").to_string(),
            "user_timezone": tz.name(),
            "active_account_id": self.workspace_context.active_account_id.map(|id| id.to_string()),
            "active_account_email": active_account_email,
            "active_folder": self.workspace_context.active_folder_name,
            "active_thread": active_thread,
            "calendar_view_range": {
                "start": self.workspace_context.calendar_range_start.map(|dt| dt.to_rfc3339()),
                "end": self.workspace_context.calendar_range_end.map(|dt| dt.to_rfc3339()),
            },
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_search_mail(
        &self,
        query: Option<String>,
        folder: Option<String>,
        from: Option<String>,
        to: Option<String>,
        after: Option<String>,
        before: Option<String>,
        unread_only: Option<bool>,
        has_attachment: Option<bool>,
        limit: Option<u32>,
    ) -> Result<Value, String> {
        let mut parsed = query.as_deref().map(parse_search_query).unwrap_or_default();

        if let Some(raw_folder) = folder.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            match raw_folder.to_ascii_lowercase().as_str() {
                "all" => parsed.includes_trash = true,
                "inbox" => parsed.is_active = Some(true),
                "archive" | "done" => parsed.is_done = Some(true),
                "snoozed" => parsed.is_snoozed = Some(true),
                "sent" => parsed.folders.push(SearchFolder::Sent),
                "drafts" => parsed.folders.push(SearchFolder::Drafts),
                "spam" => parsed.folders.push(SearchFolder::Spam),
                "trash" => {
                    parsed.folders.push(SearchFolder::Trash);
                    parsed.includes_trash = true;
                }
                _ => parsed
                    .folders
                    .push(SearchFolder::Named(raw_folder.to_owned())),
            }
        }
        if let Some(sender) = from.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            parsed.from.push(sender.to_ascii_lowercase());
        }
        if let Some(recipient) = to.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            parsed.to.push(recipient.to_ascii_lowercase());
        }
        if let Some(after_raw) = after.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let day = parse_iso_day_or_datetime(after_raw)
                .ok_or_else(|| format!("invalid after date: {after_raw}"))?;
            parsed.after = Some(parsed.after.map_or(day, |known| known.max(day)));
        }
        if let Some(before_raw) = before.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let day = parse_iso_day_or_datetime(before_raw)
                .ok_or_else(|| format!("invalid before date: {before_raw}"))?;
            parsed.before = Some(parsed.before.map_or(day, |known| known.min(day)));
        }
        if unread_only == Some(true) {
            parsed.is_unread = Some(true);
        }
        if let Some(att) = has_attachment {
            parsed.has_attachment = Some(att);
        }

        let clamped_limit = limit
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_MAIL_SEARCH_LIMIT)
            .clamp(1, MAX_MAIL_SEARCH_LIMIT);

        let threads = self
            .store
            .search_threads(&parsed, clamped_limit)
            .map_err(|err| err.to_string())?;

        let account_emails: HashMap<AccountId, String> = self
            .store
            .list_accounts()
            .map_err(|err| err.to_string())?
            .into_iter()
            .map(|acc| (acc.id, acc.primary_email))
            .collect();

        let items: Vec<Value> = threads
            .into_iter()
            .map(|thread| {
                json!({
                    "thread_id": thread.id.to_string(),
                    "subject": thread.subject,
                    "participants": format_addresses(&thread.participants_preview),
                    "snippet": thread.snippet,
                    "last_message_at": thread.last_message_at.to_rfc3339(),
                    "is_unread": thread.unread_count > 0,
                    "has_attachments": thread.has_attachments,
                    "account_email": account_emails.get(&thread.account_id).cloned(),
                })
            })
            .collect();

        Ok(json!({
            "count": items.len(),
            "threads": items,
        }))
    }

    fn execute_read_thread(
        &self,
        thread_id_raw: &str,
        max_messages: Option<u32>,
    ) -> Result<Value, String> {
        let thread_id = ThreadId::from_str(thread_id_raw.trim())
            .map_err(|_| format!("invalid thread_id: {thread_id_raw}"))?;
        let Some(detail) = self
            .store
            .get_thread_detail(thread_id)
            .map_err(|err| err.to_string())?
        else {
            return Err(format!("thread not found: {thread_id_raw}"));
        };

        let limit = max_messages
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_THREAD_MESSAGES_LIMIT)
            .clamp(1, MAX_THREAD_MESSAGES_LIMIT);
        let total_messages = detail.messages.len();
        let start_idx = total_messages.saturating_sub(limit);
        let truncated = start_idx > 0;

        let mut attachments_by_msg: HashMap<String, Vec<Value>> = HashMap::new();
        for att in detail.attachments.iter().filter(|a| !a.is_inline) {
            attachments_by_msg
                .entry(att.message_id.to_string())
                .or_default()
                .push(json!({
                    "attachment_id": att.id.to_string(),
                    "filename": att.filename,
                    "mime_type": att.mime_type,
                    "byte_size": att.byte_size,
                }));
        }

        let messages: Vec<Value> = detail.messages[start_idx..]
            .iter()
            .map(|msg| {
                let msg_id_str = msg.id.to_string();
                let body_plain = extract_message_plain_text(&self.store, msg, MAX_MESSAGE_BODY_CHARS);
                json!({
                    "message_id": msg_id_str,
                    "from": format_addresses(&msg.from),
                    "to": format_addresses(&msg.to),
                    "cc": format_addresses(&msg.cc),
                    "sent_at": msg.sent_at.to_rfc3339(),
                    "subject": msg.subject,
                    "is_unread": msg.is_unread,
                    "body_plain": body_plain,
                    "attachments": attachments_by_msg.remove(&msg.id.to_string()).unwrap_or_default(),
                })
            })
            .collect();

        Ok(json!({
            "thread_id": detail.thread.id.to_string(),
            "subject": detail.thread.subject,
            "total_messages": total_messages,
            "truncated": truncated,
            "messages": messages,
        }))
    }

    fn execute_list_thread_attachments(&self, thread_id_raw: &str) -> Result<Value, String> {
        let thread_id = ThreadId::from_str(thread_id_raw.trim())
            .map_err(|_| format!("invalid thread_id: {thread_id_raw}"))?;
        let Some(detail) = self
            .store
            .get_thread_detail(thread_id)
            .map_err(|err| err.to_string())?
        else {
            return Err(format!("thread not found: {thread_id_raw}"));
        };

        let attachments: Vec<Value> = detail
            .attachments
            .into_iter()
            .filter(|att| !att.is_inline)
            .map(|att| {
                json!({
                    "attachment_id": att.id.to_string(),
                    "message_id": att.message_id.to_string(),
                    "filename": att.filename,
                    "mime_type": att.mime_type,
                    "byte_size": att.byte_size,
                })
            })
            .collect();

        Ok(json!({
            "thread_id": thread_id.to_string(),
            "attachments": attachments,
        }))
    }

    fn execute_list_calendars(&self) -> Result<Value, String> {
        let calendars = self
            .store
            .list_calendars(None)
            .map_err(|err| err.to_string())?;
        let items: Vec<Value> = calendars
            .into_iter()
            .map(|cal| {
                json!({
                    "calendar_id": cal.id.to_string(),
                    "account_id": cal.account_id.to_string(),
                    "name": cal.display_name,
                    "is_writable": cal.is_writable,
                    "is_primary": cal.is_primary,
                    "is_visible": cal.is_visible,
                    "timezone": cal.timezone_iana,
                })
            })
            .collect();

        Ok(json!({ "calendars": items }))
    }

    fn execute_list_calendar_events(
        &self,
        start_iso: &str,
        end_iso: &str,
        calendar_id: Option<String>,
    ) -> Result<Value, String> {
        let tz = resolve_context_tz(self.workspace_context.user_timezone.as_deref());
        let (window_start, window_end) = parse_iso_window(start_iso, end_iso, tz)?;
        validate_calendar_window_span(window_start, window_end)?;
        let filter_calendar_id = calendar_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|raw| CalendarId::from_str(raw).map_err(|_| format!("invalid calendar_id: {raw}")))
            .transpose()?;

        let (occurrences, events_by_id) = load_expanded_events(
            &self.store,
            window_start,
            window_end,
            filter_calendar_id,
            tz,
        )?;

        let mut items = Vec::with_capacity(occurrences.len().min(MAX_CALENDAR_EVENTS_RETURNED));
        let mut total_occurrences = 0usize;
        for occ in occurrences {
            let Some(event) = events_by_id.get(&occ.event_id) else {
                continue;
            };
            if event.status == EventStatus::Cancelled {
                continue;
            }
            total_occurrences += 1;
            if items.len() >= MAX_CALENDAR_EVENTS_RETURNED {
                continue;
            }
            let attendees = self
                .store
                .get_event_attendees(event.id)
                .map_err(|err| err.to_string())?;
            let attendee_items: Vec<Value> = attendees
                .into_iter()
                .map(|att| {
                    json!({
                        "email": att.email,
                        "name": att.display_name,
                        "rsvp_status": att.partstat.as_str(),
                    })
                })
                .collect();

            items.push(json!({
                "event_id": event.id.to_string(),
                "calendar_id": occ.calendar_id.to_string(),
                "title": event.summary,
                "start": occ.occurrence_start.to_rfc3339(),
                "end": occ.occurrence_end.to_rfc3339(),
                "all_day": occ.is_all_day,
                "location": event.location,
                "conference_url": event.conference_url,
                "organizer": event.organizer.as_ref().map(format_address),
                "attendees": attendee_items,
                "rsvp_status": occ.self_rsvp_status.or(event.self_rsvp).map(RsvpStatus::as_str),
            }));
        }

        let truncated = total_occurrences > items.len();
        Ok(json!({
            "events": items,
            "total_occurrences": total_occurrences,
            "truncated": truncated,
        }))
    }

    fn execute_find_free_slots(
        &self,
        start_iso: &str,
        end_iso: &str,
        duration_minutes: u32,
    ) -> Result<Value, String> {
        if duration_minutes == 0 {
            return Err("duration_minutes must be greater than 0".to_owned());
        }
        let tz = resolve_context_tz(self.workspace_context.user_timezone.as_deref());
        let (window_start, window_end) = parse_iso_window(start_iso, end_iso, tz)?;
        validate_calendar_window_span(window_start, window_end)?;
        let slots = compute_free_slots(
            &self.store,
            window_start,
            window_end,
            duration_minutes,
            self.workspace_context.work_schedule,
            self.workspace_context.user_timezone.as_deref(),
        )?;

        let slot_items: Vec<Value> = slots
            .into_iter()
            .map(|slot| {
                json!({
                    "start": slot.start.to_rfc3339(),
                    "end": slot.end.to_rfc3339(),
                    "duration_minutes": slot.duration_minutes,
                })
            })
            .collect();

        Ok(json!({
            "duration_minutes": duration_minutes,
            "free_slots": slot_items,
        }))
    }

    fn execute_search_contacts(&self, query: &str, limit: Option<u32>) -> Result<Value, String> {
        let clamped_limit = limit
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_CONTACT_SEARCH_LIMIT)
            .clamp(1, MAX_CONTACT_SEARCH_LIMIT);

        let contacts = self
            .store
            .search_known_contacts(query, clamped_limit)
            .map_err(|err| err.to_string())?;

        let items: Vec<Value> = contacts
            .into_iter()
            .map(|contact| {
                json!({
                    "name": if contact.display_name.trim().is_empty() {
                        Value::Null
                    } else {
                        Value::String(contact.display_name)
                    },
                    "email": contact.email,
                    "interaction_count": contact.sent_count.saturating_add(contact.received_count),
                })
            })
            .collect();

        Ok(json!({ "contacts": items }))
    }

    fn execute_list_folders(&self, account_id: Option<String>) -> Result<Value, String> {
        let collections = match account_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => {
                let parsed =
                    AccountId::from_str(raw).map_err(|_| format!("invalid account_id: {raw}"))?;
                self.store
                    .list_collections(parsed)
                    .map_err(|err| err.to_string())?
            }
            None => {
                let accounts = self.store.list_accounts().map_err(|err| err.to_string())?;
                let mut all = Vec::new();
                for account in accounts {
                    all.extend(
                        self.store
                            .list_collections(account.id)
                            .map_err(|err| err.to_string())?,
                    );
                }
                all
            }
        };

        let items: Vec<Value> = collections
            .into_iter()
            .map(|col| {
                json!({
                    "folder_id": col.id.to_string(),
                    "account_id": col.account_id.to_string(),
                    "name": col.display_name,
                    "remote_id": col.remote_id,
                    "system_role": col.system_role.map(|r| r.as_str()),
                    "unread_count": col.unread_threads,
                })
            })
            .collect();

        Ok(json!({ "folders": items }))
    }
}

#[async_trait]
impl PigeonToolExecutor for StorePigeonToolExecutor {
    async fn execute_read_tool(&self, call: PigeonReadToolCall) -> Result<Value, String> {
        match call {
            PigeonReadToolCall::GetWorkspaceContext => self.execute_get_workspace_context(),
            PigeonReadToolCall::SearchMail {
                query,
                folder,
                from,
                to,
                after,
                before,
                unread_only,
                has_attachment,
                limit,
            } => self.execute_search_mail(
                query,
                folder,
                from,
                to,
                after,
                before,
                unread_only,
                has_attachment,
                limit,
            ),
            PigeonReadToolCall::ReadThread {
                thread_id,
                max_messages,
            } => self.execute_read_thread(&thread_id, max_messages),
            PigeonReadToolCall::ListThreadAttachments { thread_id } => {
                self.execute_list_thread_attachments(&thread_id)
            }
            PigeonReadToolCall::ListCalendars => self.execute_list_calendars(),
            PigeonReadToolCall::ListCalendarEvents {
                start_iso,
                end_iso,
                calendar_id,
            } => self.execute_list_calendar_events(&start_iso, &end_iso, calendar_id),
            PigeonReadToolCall::FindFreeSlots {
                start_iso,
                end_iso,
                duration_minutes,
            } => self.execute_find_free_slots(&start_iso, &end_iso, duration_minutes),
            PigeonReadToolCall::SearchContacts { query, limit } => {
                self.execute_search_contacts(&query, limit)
            }
            PigeonReadToolCall::ListFolders { account_id } => self.execute_list_folders(account_id),
        }
    }
}

pub(crate) fn extract_message_plain_text(
    store: &PimStore,
    message: &Message,
    max_chars: usize,
) -> String {
    let raw_text = if !message.plain_search_text.trim().is_empty() {
        message.plain_search_text.clone()
    } else if let Some(relpath) = &message.sanitized_html_relpath {
        store
            .blobs()
            .read_rendered_html(relpath)
            .map(|html| html_to_plain_text(&html))
            .unwrap_or_else(|_| message.novel_snippet.clone())
    } else {
        message.novel_snippet.clone()
    };

    truncate_chars(&raw_text, max_chars)
}

pub(crate) fn compute_free_slots(
    store: &PimStore,
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
    duration_minutes: u32,
    work_schedule: Option<WorkSchedule>,
    user_timezone: Option<&str>,
) -> Result<Vec<ComputedFreeSlot>, String> {
    if window_end <= window_start {
        return Err("end_iso must be after start_iso".to_owned());
    }
    validate_calendar_window_span(window_start, window_end)?;
    if duration_minutes == 0 {
        return Err("duration_minutes must be greater than 0".to_owned());
    }

    let tz = resolve_context_tz(user_timezone);
    let (occurrences, events_by_id) =
        load_expanded_events(store, window_start, window_end, None, tz)?;

    let mut busy: Vec<(DateTime<Utc>, DateTime<Utc>)> = occurrences
        .into_iter()
        .filter(|occ| {
            !occ.is_all_day
                && occ.self_rsvp_status != Some(RsvpStatus::Declined)
                && events_by_id
                    .get(&occ.event_id)
                    .is_some_and(|ev| ev.status != EventStatus::Cancelled)
        })
        .filter_map(|occ| {
            let clamped_start = occ.occurrence_start.max(window_start);
            let clamped_end = occ.occurrence_end.min(window_end);
            (clamped_end > clamped_start).then_some((clamped_start, clamped_end))
        })
        .collect();

    busy.sort_by_key(|&(start, end)| (start, end));
    let merged_busy = merge_intervals(busy);

    let availability_windows = match work_schedule {
        Some(schedule) => work_schedule_windows(window_start, window_end, schedule, tz),
        None => vec![(window_start, window_end)],
    };

    let min_duration = Duration::minutes(i64::from(duration_minutes));
    let mut free_slots = Vec::new();

    for (avail_start, avail_end) in availability_windows {
        let mut cursor = avail_start;
        for &(busy_start, busy_end) in &merged_busy {
            if busy_end <= cursor {
                continue;
            }
            if busy_start >= avail_end {
                break;
            }
            if busy_start > cursor && (busy_start - cursor) >= min_duration {
                free_slots.push(ComputedFreeSlot {
                    start: cursor,
                    end: busy_start,
                    duration_minutes: (busy_start - cursor).num_minutes(),
                });
                if free_slots.len() >= MAX_FREE_SLOTS_RETURNED {
                    return Ok(free_slots);
                }
            }
            cursor = cursor.max(busy_end);
            if cursor >= avail_end {
                break;
            }
        }
        if avail_end > cursor && (avail_end - cursor) >= min_duration {
            free_slots.push(ComputedFreeSlot {
                start: cursor,
                end: avail_end,
                duration_minutes: (avail_end - cursor).num_minutes(),
            });
            if free_slots.len() >= MAX_FREE_SLOTS_RETURNED {
                return Ok(free_slots);
            }
        }
    }

    Ok(free_slots)
}

fn load_expanded_events(
    store: &PimStore,
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
    calendar_filter: Option<CalendarId>,
    display_tz: Tz,
) -> Result<
    (
        Vec<pigeon_core::model::CalendarOccurrence>,
        HashMap<EventId, CalendarEvent>,
    ),
    String,
> {
    let calendar_ids: Vec<CalendarId> = match calendar_filter {
        Some(cal_id) => vec![cal_id],
        None => store
            .list_calendars(None)
            .map_err(|err| err.to_string())?
            .into_iter()
            .map(|c| c.id)
            .collect(),
    };

    let mut all_events = Vec::new();
    let mut events_by_id = HashMap::new();
    for cal_id in calendar_ids {
        let events = store
            .list_calendar_events(cal_id)
            .map_err(|err| err.to_string())?;
        for ev in events {
            events_by_id.insert(ev.id, ev.clone());
            all_events.push(ev);
        }
    }

    let occurrences = expand_events_in_window(&all_events, window_start, window_end, display_tz)
        .map_err(|err| err.to_string())?;

    Ok((occurrences, events_by_id))
}

fn merge_intervals(
    intervals: Vec<(DateTime<Utc>, DateTime<Utc>)>,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let mut merged: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::with_capacity(intervals.len());
    for (start, end) in intervals {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            if end > last.1 {
                last.1 = end;
            }
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn work_schedule_windows(
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
    schedule: WorkSchedule,
    tz: Tz,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let normalized = schedule.normalized();
    let start_day = window_start.with_timezone(&tz).date_naive();
    let end_day = window_end.with_timezone(&tz).date_naive();
    let mut windows = Vec::new();
    let mut day = start_day;

    while day <= end_day {
        if normalized.is_work_day(day.weekday()) {
            let start_time =
                NaiveTime::from_hms_opt(u32::from(normalized.work_day_start_hour), 0, 0)
                    .unwrap_or(NaiveTime::MIN);
            let local_start_dt = day.and_time(start_time);
            let local_end_dt = if normalized.work_day_end_hour >= 24 {
                day.checked_add_days(Days::new(1))
                    .unwrap_or(day)
                    .and_time(NaiveTime::MIN)
            } else {
                let end_time =
                    NaiveTime::from_hms_opt(u32::from(normalized.work_day_end_hour), 0, 0)
                        .unwrap_or(NaiveTime::MIN);
                day.and_time(end_time)
            };

            if let (Some(day_start_utc), Some(day_end_utc)) = (
                tz.from_local_datetime(&local_start_dt)
                    .earliest()
                    .map(|dt| dt.with_timezone(&Utc)),
                tz.from_local_datetime(&local_end_dt)
                    .earliest()
                    .map(|dt| dt.with_timezone(&Utc)),
            ) {
                let clamped_start = day_start_utc.max(window_start);
                let clamped_end = day_end_utc.min(window_end);
                if clamped_end > clamped_start {
                    windows.push((clamped_start, clamped_end));
                }
            }
        }
        let Some(next) = day.checked_add_days(Days::new(1)) else {
            break;
        };
        day = next;
    }

    windows
}

fn resolve_context_tz(raw: Option<&str>) -> Tz {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|name| Tz::from_str(name).ok())
        .unwrap_or(Tz::UTC)
}

fn validate_calendar_window_span(
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
) -> Result<(), String> {
    if window_end - window_start > Duration::days(MAX_CALENDAR_QUERY_DAYS) {
        return Err(format!(
            "calendar query range cannot exceed {MAX_CALENDAR_QUERY_DAYS} days; query at most {MAX_CALENDAR_QUERY_DAYS} days at a time"
        ));
    }
    Ok(())
}

fn parse_iso_day_or_datetime(raw: &str) -> Option<NaiveDate> {
    if let Ok(day) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return Some(day);
    }
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.date_naive())
}

fn parse_iso_window(
    start_iso: &str,
    end_iso: &str,
    tz: Tz,
) -> Result<(DateTime<Utc>, DateTime<Utc>), String> {
    let start = parse_iso_boundary(start_iso.trim(), tz, false)
        .ok_or_else(|| format!("invalid start_iso: {start_iso}"))?;
    let end = parse_iso_boundary(end_iso.trim(), tz, true)
        .ok_or_else(|| format!("invalid end_iso: {end_iso}"))?;
    if end <= start {
        return Err("end_iso must be after start_iso".to_owned());
    }
    Ok((start, end))
}

fn parse_iso_boundary(raw: &str, tz: Tz, is_end: bool) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    let day = NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()?;
    let target_day = if is_end {
        day.checked_add_days(Days::new(1))?
    } else {
        day
    };
    let naive = target_day.and_time(NaiveTime::MIN);
    tz.from_local_datetime(&naive)
        .earliest()
        .map(|dt| dt.with_timezone(&Utc))
}

fn format_address(addr: &EmailAddress) -> String {
    match addr
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => format!("{name} <{}>", addr.email),
        None => addr.email.clone(),
    }
}

fn format_addresses(addrs: &[EmailAddress]) -> Vec<String> {
    addrs.iter().map(format_address).collect()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let prefix: String = trimmed.chars().take(max_chars).collect();
    format!("{prefix}\n...[truncated]")
}

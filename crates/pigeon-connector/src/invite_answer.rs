use chrono::{DateTime, Duration, SubsecRound, Utc};
use pigeon_core::itip::{
    ImipReplyEmailRequest, ItipError, ItipReplyRequest, build_imip_reply_email, build_itip_reply,
};
use pigeon_core::model::{
    AccountId, CalendarEvent, EmailAddress, MessageId, RecurrenceScope, RsvpStatus,
};
use pigeon_store::{CalendarRsvpRequest, InviteKey, MailedAnswer, PimStore, StoreError};
use thiserror::Error;

use crate::caldav::imip_send_request;
use crate::driver::PortError;
use crate::store_adapter::{account_identity, apply_itip_to_calendars};

/// The user's answer to the invitation in a mail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteAnswer {
    pub account_id: AccountId,
    pub message_id: MessageId,
    pub ical_uid: String,
    pub response: RsvpStatus,
}

#[derive(Debug, Error)]
pub enum InviteAnswerError {
    #[error("this message holds no invitation to reply to")]
    NoInvitation,

    #[error("the organizer cancelled this event")]
    Cancelled,

    #[error(transparent)]
    Reply(#[from] ItipError),

    #[error(transparent)]
    Store(#[from] StoreError),

    #[error(transparent)]
    Port(#[from] PortError),
}

/// Answers an emailed invitation. The event goes in a calendar the user can edit, if the account
/// has one, and the calendar outbox then replies. Without one the reply goes out by mail alone
/// and the answer is kept here. Either way the caller has to flush the outbox of the account.
pub fn answer_invite(
    store: &PimStore,
    answer: &InviteAnswer,
    now: DateTime<Utc>,
) -> Result<(), InviteAnswerError> {
    let link = store
        .invite_link(answer.message_id, &answer.ical_uid)?
        .filter(|link| link.account_id == answer.account_id)
        .ok_or(InviteAnswerError::NoInvitation)?;
    let key = InviteKey::of(&link);
    if store.invite_status(&key)?.is_cancelled {
        return Err(InviteAnswerError::Cancelled);
    }
    let request = store
        .newest_invite_request(&key)?
        .ok_or(InviteAnswerError::NoInvitation)?;
    let raw_ics = store
        .blobs()
        .read_ics(&request.raw_invite_ics_relpath, None)?;

    let mut event = editable_event(store, &key)?;
    if event.is_none() {
        let identity = account_identity(store, answer.account_id)?;
        apply_itip_to_calendars(store, answer.account_id, &raw_ics, &identity, now)?;
        event = editable_event(store, &key)?;
    }
    match event {
        Some(event) => answer_in_calendar(store, &key, &event, answer)?,
        None => answer_by_mail(store, key, &raw_ics, answer.response, now)?,
    }
    Ok(())
}

/// The invited event in a calendar the user can edit: the occurrence itself, or its series.
fn editable_event(store: &PimStore, key: &InviteKey) -> Result<Option<CalendarEvent>, StoreError> {
    let calendars = store.list_calendars(Some(key.account_id))?;
    let is_editable = |event: &CalendarEvent| {
        calendars
            .iter()
            .any(|calendar| calendar.id == event.calendar_id && calendar.is_writable)
    };
    let events = store.get_events_by_ical_uid(key.account_id, &key.ical_uid)?;
    let find = |recurrence_id: Option<DateTime<Utc>>| {
        events
            .iter()
            .find(|event| event.recurrence_id_utc == recurrence_id && is_editable(event))
            .cloned()
    };
    Ok(find(key.recurrence_id_utc).or_else(|| find(None)))
}

fn scope_of(key: &InviteKey) -> RecurrenceScope {
    match key.recurrence_id_utc {
        Some(recurrence_id_utc) => RecurrenceScope::SingleOccurrence { recurrence_id_utc },
        None => RecurrenceScope::EntireSeries,
    }
}

fn answer_in_calendar(
    store: &PimStore,
    key: &InviteKey,
    event: &CalendarEvent,
    answer: &InviteAnswer,
) -> Result<(), StoreError> {
    store.enqueue_calendar_rsvp(CalendarRsvpRequest {
        account_id: event.account_id,
        calendar_id: event.calendar_id,
        event_id: event.id,
        ical_uid: event.ical_uid.clone(),
        sequence: event.sequence,
        scope: scope_of(key),
        response: answer.response,
        comment: None,
        source_message_id: Some(answer.message_id),
    })?;
    Ok(())
}

fn answer_by_mail(
    store: &PimStore,
    key: InviteKey,
    raw_ics: &str,
    response: RsvpStatus,
    now: DateTime<Utc>,
) -> Result<(), InviteAnswerError> {
    let status = store.invite_status(&key)?;
    if status.replied_at.is_some() && status.rsvp == Some(response) {
        return Ok(());
    }
    // DTSTAMP counts whole seconds, and the organizer drops a reply that is not newer.
    let now = now.trunc_subsecs(0);
    let replied_at = status
        .replied_at
        .map_or(now, |last| now.max(last + Duration::seconds(1)));

    let identity = account_identity(store, key.account_id)?;
    let reply = build_itip_reply(&ItipReplyRequest {
        source_ics: raw_ics,
        identity: &identity,
        scope: scope_of(&key),
        response,
        comment: None,
        dtstamp_utc: replied_at,
        prodid: None,
    })?;
    let from = EmailAddress::new(
        identity.display_name.clone(),
        identity.primary_email.clone(),
    );
    let email = build_imip_reply_email(&ImipReplyEmailRequest {
        reply: &reply,
        from: from.clone(),
        response,
        comment: None,
        in_reply_to: None,
        references: Vec::new(),
        message_id: None,
        date: replied_at,
    })?;
    let mail = imip_send_request(store, key.account_id, from, email, now)?;
    let answer = MailedAnswer {
        key,
        sequence: reply.sequence,
        response,
        replied_at,
    };
    store.mail_invite_answer(answer, mail)?;
    Ok(())
}

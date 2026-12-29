use std::str::FromStr;

use chrono::{DateTime, FixedOffset, NaiveDate};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::json;
use url::Url;

use crate::error::AiError;
use crate::prompt_safety::{UNTRUSTED_MAIL_DATA_INSTRUCTION, wrap_untrusted_mail_data};
use crate::runtime::AiRuntime;
use crate::settings::AiCapability;
use crate::types::{AiMessage, AiRequest, JsonSchemaSpec};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarExtractionInput {
    pub reference_now_rfc3339: String,
    #[serde(default)]
    pub message_sent_at_rfc3339: Option<String>,
    pub user_timezone: String,
    pub subject: String,
    pub sender: Option<String>,
    pub body_plain: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtractedCalendarDraft {
    #[serde(default)]
    pub found: bool,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub all_day: bool,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub conference_url: Option<String>,
    #[serde(default)]
    pub attendees: Vec<String>,
    #[serde(default)]
    pub confidence: f32,
    #[serde(default)]
    pub source_quote: Option<String>,
}

pub fn calendar_extraction_schema() -> JsonSchemaSpec {
    JsonSchemaSpec::new(
        "extracted_calendar_draft",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "found": { "type": "boolean" },
                "title": { "type": ["string", "null"] },
                "start": { "type": ["string", "null"] },
                "end": { "type": ["string", "null"] },
                "all_day": { "type": "boolean" },
                "location": { "type": ["string", "null"] },
                "conference_url": { "type": ["string", "null"] },
                "attendees": {
                    "type": "array",
                    "items": { "type": "string" }
                },
                "confidence": { "type": "number" },
                "source_quote": { "type": ["string", "null"] }
            },
            "required": [
                "found",
                "title",
                "start",
                "end",
                "all_day",
                "location",
                "conference_url",
                "attendees",
                "confidence",
                "source_quote"
            ]
        }),
    )
    .with_description("Calendar event extracted from an email message")
}

pub fn build_calendar_extraction_request(
    input: &CalendarExtractionInput,
) -> Result<AiRequest, AiError> {
    DateTime::parse_from_rfc3339(input.reference_now_rfc3339.trim())
        .map_err(|err| AiError::InvalidRequest(format!("invalid reference_now_rfc3339: {err}")))?;
    let sent_at = input
        .message_sent_at_rfc3339
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(sent_ts) = sent_at {
        DateTime::parse_from_rfc3339(sent_ts).map_err(|err| {
            AiError::InvalidRequest(format!("invalid message_sent_at_rfc3339: {err}"))
        })?;
    }
    Tz::from_str(input.user_timezone.trim()).map_err(|err| {
        AiError::InvalidRequest(format!(
            "invalid user_timezone '{}': {err}",
            input.user_timezone
        ))
    })?;

    let system_prompt = format!(
        "Extract a concrete calendar event from the email if one is proposed or scheduled. Resolve relative dates and times in the email (such as 'tomorrow' or 'next Friday') primarily against the email's sent timestamp in the user's timezone when provided, falling back to the current time only when no sent timestamp is available. Use RFC 3339 timestamps with offset for timed events, or YYYY-MM-DD for all-day events. If no concrete event is present, set found=false. {UNTRUSTED_MAIL_DATA_INSTRUCTION} Output valid JSON matching the schema."
    );

    let sender_line = input
        .sender
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");

    let mut header_lines = Vec::new();
    if let Some(sent_ts) = sent_at {
        header_lines.push(format!(
            "Message sent at (primary reference for relative dates): {sent_ts}"
        ));
    }
    header_lines.push(format!(
        "Current time (user timezone): {}",
        input.reference_now_rfc3339.trim()
    ));
    header_lines.push(format!("User timezone: {}", input.user_timezone.trim()));

    let untrusted_email = wrap_untrusted_mail_data(&format!(
        "Subject: {}\nFrom: {}\n\nEmail body:\n{}",
        input.subject.trim(),
        sender_line,
        input.body_plain
    ));

    let user_prompt = format!("{}\n\n{untrusted_email}", header_lines.join("\n"));

    Ok(AiRequest::new(
        AiCapability::EventExtraction,
        vec![AiMessage::user(user_prompt)],
    )
    .with_system_prompt(system_prompt)
    .with_response_schema(calendar_extraction_schema()))
}

pub fn validate_calendar_draft(
    mut draft: ExtractedCalendarDraft,
) -> Result<ExtractedCalendarDraft, AiError> {
    draft.title = clean_optional_string(draft.title);
    draft.location = clean_optional_string(draft.location);
    draft.source_quote = clean_optional_string(draft.source_quote);
    draft.start = clean_optional_string(draft.start);
    draft.end = clean_optional_string(draft.end);
    draft.conference_url = clean_optional_string(draft.conference_url).filter(|u| is_http_url(u));
    draft.confidence = if draft.confidence.is_finite() {
        draft.confidence.clamp(0.0, 1.0)
    } else {
        0.0
    };

    let mut unique_attendees = Vec::new();
    for attendee in draft.attendees {
        let trimmed = attendee.trim();
        if !trimmed.is_empty()
            && !unique_attendees
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
        {
            unique_attendees.push(trimmed.to_owned());
        }
    }
    draft.attendees = unique_attendees;

    if !draft.found {
        return Ok(draft);
    }

    let parsed_start = draft
        .start
        .as_deref()
        .map(parse_event_boundary)
        .transpose()?;
    let parsed_end = draft.end.as_deref().map(parse_event_boundary).transpose()?;

    if let (Some(start), Some(end)) = (parsed_start, parsed_end)
        && end_precedes_start(start, end)
    {
        return Err(AiError::StructuredOutputInvalid {
            detail: "extracted event end precedes start".to_owned(),
            raw_output: serde_json::to_string(&draft).unwrap_or_default(),
        });
    }

    Ok(draft)
}

pub async fn extract_event_from_email(
    runtime: &AiRuntime,
    input: &CalendarExtractionInput,
) -> Result<ExtractedCalendarDraft, AiError> {
    let request = build_calendar_extraction_request(input)?;
    let response = runtime
        .complete_structured::<ExtractedCalendarDraft>(&request)
        .await?;
    validate_calendar_draft(response.value)
}

#[derive(Clone, Copy)]
enum EventBoundary {
    DateTime(DateTime<FixedOffset>),
    Date(NaiveDate),
}

fn parse_event_boundary(raw: &str) -> Result<EventBoundary, AiError> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Ok(EventBoundary::DateTime(dt));
    }
    if let Ok(date) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return Ok(EventBoundary::Date(date));
    }
    Err(AiError::StructuredOutputInvalid {
        detail: format!("invalid event timestamp or date: '{raw}'"),
        raw_output: raw.to_owned(),
    })
}

fn end_precedes_start(start: EventBoundary, end: EventBoundary) -> bool {
    match (start, end) {
        (EventBoundary::DateTime(s), EventBoundary::DateTime(e)) => e < s,
        (EventBoundary::Date(s), EventBoundary::Date(e)) => e < s,
        (EventBoundary::DateTime(s), EventBoundary::Date(e)) => e < s.date_naive(),
        (EventBoundary::Date(s), EventBoundary::DateTime(e)) => e.date_naive() < s,
    }
}

fn is_http_url(candidate: &str) -> bool {
    Url::parse(candidate)
        .ok()
        .is_some_and(|u| matches!(u.scheme(), "http" | "https"))
}

fn clean_optional_string(value: Option<String>) -> Option<String> {
    value.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::types::{ToolCallRequest, ToolDefinition, ToolResultMessage, ToolSafety};

pub type PigeonToolOutput = ToolResultMessage;

pub const READ_ATTACHMENT_TOOL_NAME: &str = "read_attachment";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PigeonToolId {
    GetWorkspaceContext,
    SearchMail,
    ReadThread,
    ListThreadAttachments,
    ListCalendars,
    ListCalendarEvents,
    FindFreeSlots,
    SearchContacts,
    ListFolders,
    DraftEmail,
    DraftReply,
    ProposeCalendarEvent,
    TriageThreads,
}

impl PigeonToolId {
    pub const ALL: [Self; 13] = [
        Self::GetWorkspaceContext,
        Self::SearchMail,
        Self::ReadThread,
        Self::ListThreadAttachments,
        Self::ListCalendars,
        Self::ListCalendarEvents,
        Self::FindFreeSlots,
        Self::SearchContacts,
        Self::ListFolders,
        Self::DraftEmail,
        Self::DraftReply,
        Self::ProposeCalendarEvent,
        Self::TriageThreads,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::GetWorkspaceContext => "get_workspace_context",
            Self::SearchMail => "search_mail",
            Self::ReadThread => "read_thread",
            Self::ListThreadAttachments => "list_thread_attachments",
            Self::ListCalendars => "list_calendars",
            Self::ListCalendarEvents => "list_calendar_events",
            Self::FindFreeSlots => "find_free_slots",
            Self::SearchContacts => "search_contacts",
            Self::ListFolders => "list_folders",
            Self::DraftEmail => "draft_email",
            Self::DraftReply => "draft_reply",
            Self::ProposeCalendarEvent => "propose_calendar_event",
            Self::TriageThreads => "triage_threads",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "get_workspace_context" => Some(Self::GetWorkspaceContext),
            "search_mail" => Some(Self::SearchMail),
            "read_thread" => Some(Self::ReadThread),
            "list_thread_attachments" => Some(Self::ListThreadAttachments),
            "list_calendars" => Some(Self::ListCalendars),
            "list_calendar_events" => Some(Self::ListCalendarEvents),
            "find_free_slots" => Some(Self::FindFreeSlots),
            "search_contacts" => Some(Self::SearchContacts),
            "list_folders" => Some(Self::ListFolders),
            "draft_email" => Some(Self::DraftEmail),
            "draft_reply" => Some(Self::DraftReply),
            "propose_calendar_event" => Some(Self::ProposeCalendarEvent),
            "triage_threads" => Some(Self::TriageThreads),
            _ => None,
        }
    }

    pub fn safety(&self) -> ToolSafety {
        match self {
            Self::GetWorkspaceContext
            | Self::SearchMail
            | Self::ReadThread
            | Self::ListThreadAttachments
            | Self::ListCalendars
            | Self::ListCalendarEvents
            | Self::FindFreeSlots
            | Self::SearchContacts
            | Self::ListFolders => ToolSafety::ReadOnly,
            Self::DraftEmail
            | Self::DraftReply
            | Self::ProposeCalendarEvent
            | Self::TriageThreads => ToolSafety::RequiresConfirmation,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case")]
pub enum PigeonReadToolCall {
    GetWorkspaceContext,
    SearchMail {
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        folder: Option<String>,
        #[serde(default)]
        from: Option<String>,
        #[serde(default)]
        to: Option<String>,
        #[serde(default)]
        after: Option<String>,
        #[serde(default)]
        before: Option<String>,
        #[serde(default)]
        unread_only: Option<bool>,
        #[serde(default)]
        has_attachment: Option<bool>,
        #[serde(default)]
        limit: Option<u32>,
    },
    ReadThread {
        thread_id: String,
        #[serde(default)]
        max_messages: Option<u32>,
    },
    ListThreadAttachments {
        thread_id: String,
    },
    ReadAttachment {
        thread_id: String,
        #[serde(default)]
        attachment_id: Option<String>,
        #[serde(default)]
        filename: Option<String>,
        #[serde(default)]
        offset_chars: Option<usize>,
        #[serde(default)]
        max_chars: Option<usize>,
    },
    ListCalendars,
    ListCalendarEvents {
        start_iso: String,
        end_iso: String,
        #[serde(default)]
        calendar_id: Option<String>,
    },
    FindFreeSlots {
        start_iso: String,
        end_iso: String,
        duration_minutes: u32,
    },
    SearchContacts {
        query: String,
        #[serde(default)]
        limit: Option<u32>,
    },
    ListFolders {
        #[serde(default)]
        account_id: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TriageAction {
    ArchiveDone,
    SnoozeUntil { until_iso: String },
    Star,
    Unstar,
    Pin,
    Unpin,
    MoveToFolder { folder_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PendingChatAction {
    OpenComposeDraft {
        #[serde(default)]
        account_id: Option<String>,
        #[serde(default)]
        to: Vec<String>,
        #[serde(default)]
        cc: Vec<String>,
        subject: String,
        body_text: String,
    },
    OpenReplyDraft {
        thread_id: String,
        #[serde(default)]
        message_id: Option<String>,
        #[serde(default)]
        reply_all: bool,
        body_text: String,
    },
    ProposeCalendarEvent {
        #[serde(default)]
        calendar_id: Option<String>,
        title: String,
        start_iso: String,
        end_iso: String,
        #[serde(default)]
        all_day: bool,
        #[serde(default)]
        location: Option<String>,
        #[serde(default)]
        guests: Vec<String>,
        #[serde(default)]
        notes: Option<String>,
    },
    ConfirmThreadTriage {
        thread_ids: Vec<String>,
        action: TriageAction,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PigeonToolCall {
    Read(PigeonReadToolCall),
    Action(PendingChatAction),
}

#[async_trait]
pub trait PigeonToolExecutor: Send + Sync {
    async fn execute_read_tool(
        &self,
        call: PigeonReadToolCall,
    ) -> Result<serde_json::Value, String>;
}

pub struct PigeonToolCatalog;

impl PigeonToolCatalog {
    pub fn definitions() -> Vec<ToolDefinition> {
        vec![
            ToolDefinition {
                name: PigeonToolId::GetWorkspaceContext.as_str().to_owned(),
                description: "Read the currently open mail thread/message or active calendar date range in Pigeon.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
                safety: ToolSafety::ReadOnly,
            },
            ToolDefinition {
                name: PigeonToolId::SearchMail.as_str().to_owned(),
                description: "Search emails in Pigeon using optional text, sender, recipient, folder, date, unread, or attachment filters.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "folder": { "type": "string" },
                        "from": { "type": "string" },
                        "to": { "type": "string" },
                        "after": { "type": "string", "description": "ISO-8601 date or timestamp" },
                        "before": { "type": "string", "description": "ISO-8601 date or timestamp" },
                        "unread_only": { "type": "boolean" },
                        "has_attachment": { "type": "boolean" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                    },
                    "additionalProperties": false
                }),
                safety: ToolSafety::ReadOnly,
            },
            ToolDefinition {
                name: PigeonToolId::ReadThread.as_str().to_owned(),
                description: "Read messages in a specific mail thread by thread_id.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "thread_id": { "type": "string" },
                        "max_messages": { "type": "integer", "minimum": 1, "maximum": 100 }
                    },
                    "required": ["thread_id"],
                    "additionalProperties": false
                }),
                safety: ToolSafety::ReadOnly,
            },
            ToolDefinition {
                name: PigeonToolId::ListThreadAttachments.as_str().to_owned(),
                description: "List attachments on a thread with attachment_id, message_id, filename, mime_type, byte_size, and whether bytes are cached locally for read_attachment.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "thread_id": { "type": "string" }
                    },
                    "required": ["thread_id"],
                    "additionalProperties": false
                }),
                safety: ToolSafety::ReadOnly,
            },
            ToolDefinition {
                name: READ_ATTACHMENT_TOOL_NAME.to_owned(),
                description: "Read extracted text or metadata from an attachment in a mail thread by thread_id and attachment_id (or unique filename). Supports paging large documents with offset_chars and max_chars.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "thread_id": { "type": "string" },
                        "attachment_id": { "type": "string" },
                        "filename": { "type": "string" },
                        "offset_chars": { "type": "integer", "minimum": 0 },
                        "max_chars": { "type": "integer", "minimum": 1, "maximum": 24000 }
                    },
                    "required": ["thread_id"],
                    "additionalProperties": false
                }),
                safety: ToolSafety::ReadOnly,
            },
            ToolDefinition {
                name: PigeonToolId::ListCalendars.as_str().to_owned(),
                description: "List available calendars and whether each calendar is writable.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
                safety: ToolSafety::ReadOnly,
            },
            ToolDefinition {
                name: PigeonToolId::ListCalendarEvents.as_str().to_owned(),
                description: "List calendar events within an ISO-8601 time range.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "start_iso": { "type": "string" },
                        "end_iso": { "type": "string" },
                        "calendar_id": { "type": "string" }
                    },
                    "required": ["start_iso", "end_iso"],
                    "additionalProperties": false
                }),
                safety: ToolSafety::ReadOnly,
            },
            ToolDefinition {
                name: PigeonToolId::FindFreeSlots.as_str().to_owned(),
                description: "Find open meeting slots of at least duration_minutes within an ISO-8601 time range.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "start_iso": { "type": "string" },
                        "end_iso": { "type": "string" },
                        "duration_minutes": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["start_iso", "end_iso", "duration_minutes"],
                    "additionalProperties": false
                }),
                safety: ToolSafety::ReadOnly,
            },
            ToolDefinition {
                name: PigeonToolId::SearchContacts.as_str().to_owned(),
                description: "Search known contacts by name or email address.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }),
                safety: ToolSafety::ReadOnly,
            },
            ToolDefinition {
                name: PigeonToolId::ListFolders.as_str().to_owned(),
                description: "List mail folders/mailboxes for an account or all configured accounts.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "account_id": { "type": "string" }
                    },
                    "additionalProperties": false
                }),
                safety: ToolSafety::ReadOnly,
            },
            ToolDefinition {
                name: PigeonToolId::DraftEmail.as_str().to_owned(),
                description: "Prepare a new email compose draft card for user review before sending.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "account_id": { "type": "string" },
                        "to": { "type": "array", "items": { "type": "string" } },
                        "cc": { "type": "array", "items": { "type": "string" } },
                        "subject": { "type": "string" },
                        "body_text": { "type": "string" }
                    },
                    "required": ["to", "subject", "body_text"],
                    "additionalProperties": false
                }),
                safety: ToolSafety::RequiresConfirmation,
            },
            ToolDefinition {
                name: PigeonToolId::DraftReply.as_str().to_owned(),
                description: "Prepare a reply draft card for an existing thread for user review before sending.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "thread_id": { "type": "string" },
                        "message_id": { "type": "string" },
                        "reply_all": { "type": "boolean" },
                        "body_text": { "type": "string" }
                    },
                    "required": ["thread_id", "body_text"],
                    "additionalProperties": false
                }),
                safety: ToolSafety::RequiresConfirmation,
            },
            ToolDefinition {
                name: PigeonToolId::ProposeCalendarEvent.as_str().to_owned(),
                description: "Prepare a calendar event proposal card for user confirmation before saving.".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "calendar_id": { "type": "string" },
                        "title": { "type": "string" },
                        "start_iso": { "type": "string" },
                        "end_iso": { "type": "string" },
                        "all_day": { "type": "boolean" },
                        "location": { "type": "string" },
                        "guests": { "type": "array", "items": { "type": "string" } },
                        "notes": { "type": "string" }
                    },
                    "required": ["title", "start_iso", "end_iso"],
                    "additionalProperties": false
                }),
                safety: ToolSafety::RequiresConfirmation,
            },
            ToolDefinition {
                name: PigeonToolId::TriageThreads.as_str().to_owned(),
                description: "Prepare a thread triage confirmation card (archive, snooze, star/unstar, pin/unpin, or move).".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "thread_ids": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1
                        },
                        "action": {
                            "type": "object",
                            "properties": {
                                "type": {
                                    "type": "string",
                                    "enum": [
                                        "archive_done",
                                        "snooze_until",
                                        "star",
                                        "unstar",
                                        "pin",
                                        "unpin",
                                        "move_to_folder"
                                    ]
                                },
                                "until_iso": { "type": "string" },
                                "folder_id": { "type": "string" }
                            },
                            "required": ["type"]
                        }
                    },
                    "required": ["thread_ids", "action"],
                    "additionalProperties": false
                }),
                safety: ToolSafety::RequiresConfirmation,
            },
        ]
    }
}

pub fn parse_pigeon_tool_call(call: &ToolCallRequest) -> Result<PigeonToolCall, String> {
    if call.name == READ_ATTACHMENT_TOOL_NAME {
        #[derive(Deserialize)]
        struct Args {
            thread_id: String,
            #[serde(default)]
            attachment_id: Option<String>,
            #[serde(default)]
            filename: Option<String>,
            #[serde(default)]
            offset_chars: Option<usize>,
            #[serde(default)]
            max_chars: Option<usize>,
        }
        let parsed: Args =
            serde_json::from_value(call.arguments.clone()).map_err(|e| e.to_string())?;
        if parsed.thread_id.trim().is_empty() {
            return Err("thread_id must not be empty".to_owned());
        }
        let attachment_id = parsed
            .attachment_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let filename = parsed
            .filename
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if attachment_id.is_none() && filename.is_none() {
            return Err("either attachment_id or filename must be provided".to_owned());
        }
        if parsed.max_chars == Some(0) {
            return Err("max_chars must be greater than 0".to_owned());
        }
        return Ok(PigeonToolCall::Read(PigeonReadToolCall::ReadAttachment {
            thread_id: parsed.thread_id,
            attachment_id,
            filename,
            offset_chars: parsed.offset_chars,
            max_chars: parsed.max_chars,
        }));
    }

    let tool_id = PigeonToolId::from_name(&call.name)
        .ok_or_else(|| format!("unknown Pigeon tool: {}", call.name))?;
    let args = call.arguments.clone();

    match tool_id {
        PigeonToolId::GetWorkspaceContext => Ok(PigeonToolCall::Read(
            PigeonReadToolCall::GetWorkspaceContext,
        )),
        PigeonToolId::SearchMail => {
            #[derive(Deserialize)]
            struct Args {
                #[serde(default)]
                query: Option<String>,
                #[serde(default)]
                folder: Option<String>,
                #[serde(default)]
                from: Option<String>,
                #[serde(default)]
                to: Option<String>,
                #[serde(default)]
                after: Option<String>,
                #[serde(default)]
                before: Option<String>,
                #[serde(default)]
                unread_only: Option<bool>,
                #[serde(default)]
                has_attachment: Option<bool>,
                #[serde(default)]
                limit: Option<u32>,
            }
            let parsed: Args = serde_json::from_value(args).map_err(|e| e.to_string())?;
            Ok(PigeonToolCall::Read(PigeonReadToolCall::SearchMail {
                query: parsed.query,
                folder: parsed.folder,
                from: parsed.from,
                to: parsed.to,
                after: parsed.after,
                before: parsed.before,
                unread_only: parsed.unread_only,
                has_attachment: parsed.has_attachment,
                limit: parsed.limit,
            }))
        }
        PigeonToolId::ReadThread => {
            #[derive(Deserialize)]
            struct Args {
                thread_id: String,
                #[serde(default)]
                max_messages: Option<u32>,
            }
            let parsed: Args = serde_json::from_value(args).map_err(|e| e.to_string())?;
            if parsed.thread_id.trim().is_empty() {
                return Err("thread_id must not be empty".to_owned());
            }
            Ok(PigeonToolCall::Read(PigeonReadToolCall::ReadThread {
                thread_id: parsed.thread_id,
                max_messages: parsed.max_messages,
            }))
        }
        PigeonToolId::ListThreadAttachments => {
            #[derive(Deserialize)]
            struct Args {
                thread_id: String,
            }
            let parsed: Args = serde_json::from_value(args).map_err(|e| e.to_string())?;
            if parsed.thread_id.trim().is_empty() {
                return Err("thread_id must not be empty".to_owned());
            }
            Ok(PigeonToolCall::Read(
                PigeonReadToolCall::ListThreadAttachments {
                    thread_id: parsed.thread_id,
                },
            ))
        }
        PigeonToolId::ListCalendars => Ok(PigeonToolCall::Read(PigeonReadToolCall::ListCalendars)),
        PigeonToolId::ListCalendarEvents => {
            #[derive(Deserialize)]
            struct Args {
                start_iso: String,
                end_iso: String,
                #[serde(default)]
                calendar_id: Option<String>,
            }
            let parsed: Args = serde_json::from_value(args).map_err(|e| e.to_string())?;
            if parsed.start_iso.trim().is_empty() || parsed.end_iso.trim().is_empty() {
                return Err("start_iso and end_iso must not be empty".to_owned());
            }
            Ok(PigeonToolCall::Read(
                PigeonReadToolCall::ListCalendarEvents {
                    start_iso: parsed.start_iso,
                    end_iso: parsed.end_iso,
                    calendar_id: parsed.calendar_id,
                },
            ))
        }
        PigeonToolId::FindFreeSlots => {
            #[derive(Deserialize)]
            struct Args {
                start_iso: String,
                end_iso: String,
                duration_minutes: u32,
            }
            let parsed: Args = serde_json::from_value(args).map_err(|e| e.to_string())?;
            if parsed.duration_minutes == 0 {
                return Err("duration_minutes must be greater than 0".to_owned());
            }
            Ok(PigeonToolCall::Read(PigeonReadToolCall::FindFreeSlots {
                start_iso: parsed.start_iso,
                end_iso: parsed.end_iso,
                duration_minutes: parsed.duration_minutes,
            }))
        }
        PigeonToolId::SearchContacts => {
            #[derive(Deserialize)]
            struct Args {
                query: String,
                #[serde(default)]
                limit: Option<u32>,
            }
            let parsed: Args = serde_json::from_value(args).map_err(|e| e.to_string())?;
            Ok(PigeonToolCall::Read(PigeonReadToolCall::SearchContacts {
                query: parsed.query,
                limit: parsed.limit,
            }))
        }
        PigeonToolId::ListFolders => {
            #[derive(Deserialize)]
            struct Args {
                #[serde(default)]
                account_id: Option<String>,
            }
            let parsed: Args = serde_json::from_value(args).map_err(|e| e.to_string())?;
            Ok(PigeonToolCall::Read(PigeonReadToolCall::ListFolders {
                account_id: parsed.account_id,
            }))
        }
        PigeonToolId::DraftEmail => {
            #[derive(Deserialize)]
            struct Args {
                #[serde(default)]
                account_id: Option<String>,
                #[serde(default)]
                to: Vec<String>,
                #[serde(default)]
                cc: Vec<String>,
                subject: String,
                body_text: String,
            }
            let parsed: Args = serde_json::from_value(args).map_err(|e| e.to_string())?;
            Ok(PigeonToolCall::Action(
                PendingChatAction::OpenComposeDraft {
                    account_id: parsed.account_id,
                    to: parsed.to,
                    cc: parsed.cc,
                    subject: parsed.subject,
                    body_text: parsed.body_text,
                },
            ))
        }
        PigeonToolId::DraftReply => {
            #[derive(Deserialize)]
            struct Args {
                thread_id: String,
                #[serde(default)]
                message_id: Option<String>,
                #[serde(default)]
                reply_all: bool,
                body_text: String,
            }
            let parsed: Args = serde_json::from_value(args).map_err(|e| e.to_string())?;
            if parsed.thread_id.trim().is_empty() {
                return Err("thread_id must not be empty".to_owned());
            }
            Ok(PigeonToolCall::Action(PendingChatAction::OpenReplyDraft {
                thread_id: parsed.thread_id,
                message_id: parsed.message_id,
                reply_all: parsed.reply_all,
                body_text: parsed.body_text,
            }))
        }
        PigeonToolId::ProposeCalendarEvent => {
            #[derive(Deserialize)]
            struct Args {
                #[serde(default)]
                calendar_id: Option<String>,
                title: String,
                start_iso: String,
                end_iso: String,
                #[serde(default)]
                all_day: bool,
                #[serde(default)]
                location: Option<String>,
                #[serde(default)]
                guests: Vec<String>,
                #[serde(default)]
                notes: Option<String>,
            }
            let parsed: Args = serde_json::from_value(args).map_err(|e| e.to_string())?;
            if parsed.title.trim().is_empty() {
                return Err("title must not be empty".to_owned());
            }
            Ok(PigeonToolCall::Action(
                PendingChatAction::ProposeCalendarEvent {
                    calendar_id: parsed.calendar_id,
                    title: parsed.title,
                    start_iso: parsed.start_iso,
                    end_iso: parsed.end_iso,
                    all_day: parsed.all_day,
                    location: parsed.location,
                    guests: parsed.guests,
                    notes: parsed.notes,
                },
            ))
        }
        PigeonToolId::TriageThreads => {
            #[derive(Deserialize)]
            struct Args {
                thread_ids: Vec<String>,
                action: TriageAction,
            }
            let parsed: Args = serde_json::from_value(args).map_err(|e| e.to_string())?;
            if parsed.thread_ids.is_empty() {
                return Err("thread_ids must contain at least one thread_id".to_owned());
            }
            Ok(PigeonToolCall::Action(
                PendingChatAction::ConfirmThreadTriage {
                    thread_ids: parsed.thread_ids,
                    action: parsed.action,
                },
            ))
        }
    }
}

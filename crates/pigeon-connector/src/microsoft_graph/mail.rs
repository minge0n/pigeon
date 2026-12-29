use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{DateTime, Utc};
use pigeon_core::mime::{
    PartDisposition, classify_attachment_is_inline, decode_text_bytes,
    extract_charset_from_content_type, extract_html_referenced_cids, normalize_content_id,
    parse_mime_message,
};
use pigeon_core::model::{
    CollectionKind, DeferredAttachmentMeta, EmailAddress, FolderPath, HydratedPayload, ItipMethod,
    RemoteCollection, SystemRole, normalize_filename_nfc, normalize_text_nfc,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::form_urlencoded;

use crate::driver::{
    ConnectorError, MAX_CALENDAR_ICS_BYTES, RemoteSearchQuery, SyntheticCalendarPart,
    build_rfc5322_header_bytes, extract_content_type_method, push_deduped_calendar_part,
    synthesize_body_only_rfc5322,
};
use crate::microsoft_graph::{GraphHttpClient, GraphWriteStatus, percent_encode_segment};

pub(crate) const IMMUTABLE_ID_HEADERS: [(&str, &str); 1] = [("Prefer", "IdType=\"ImmutableId\"")];
const MESSAGE_SELECT_FIELDS: &str = "id,conversationId,internetMessageId,internetMessageHeaders,subject,from,sender,toRecipients,ccRecipients,replyTo,receivedDateTime,sentDateTime,parentFolderId,bodyPreview,isRead,isDraft,hasAttachments,flag";
const MESSAGE_BASE_SELECT_FIELDS: &str = "id,conversationId,internetMessageId,internetMessageHeaders,subject,from,sender,toRecipients,ccRecipients,replyTo,receivedDateTime,sentDateTime,parentFolderId,body,bodyPreview,isRead,isDraft,hasAttachments,flag";
const MESSAGE_FULL_SELECT_FIELDS: &str = "id,conversationId,internetMessageId,internetMessageHeaders,subject,from,sender,toRecipients,ccRecipients,replyTo,receivedDateTime,sentDateTime,parentFolderId,body,bodyPreview,isRead,isDraft,hasAttachments,flag,microsoft.graph.eventMessage/meetingMessageType";
const ATTACHMENTS_EXPAND_QUERY: &str =
    "attachments($select=id,name,contentType,size,isInline,contentId)";

const WELL_KNOWN_FOLDERS: [(&str, SystemRole); 6] = [
    ("inbox", SystemRole::Inbox),
    ("sentitems", SystemRole::Sent),
    ("drafts", SystemRole::Drafts),
    ("deleteditems", SystemRole::Trash),
    ("junkemail", SystemRole::Spam),
    ("archive", SystemRole::Archive),
];

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GraphPagedList<T> {
    #[serde(default = "Vec::new")]
    pub(crate) value: Vec<T>,
    #[serde(rename = "@odata.nextLink")]
    pub(crate) next_link: Option<String>,
    #[serde(rename = "@odata.deltaLink")]
    pub(crate) delta_link: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GraphMailFolder {
    pub(crate) id: String,
    #[serde(rename = "displayName", default)]
    pub(crate) display_name: String,
    #[serde(rename = "childFolderCount", default)]
    pub(crate) child_folder_count: u32,
    #[serde(rename = "totalItemCount", default)]
    pub(crate) total_item_count: Option<u32>,
    #[serde(rename = "wellKnownName", default)]
    pub(crate) well_known_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GraphFollowupFlag {
    #[serde(rename = "flagStatus")]
    pub(crate) flag_status: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GraphRemovedMarker {}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GraphResponseEmailAddress {
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) address: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GraphResponseRecipient {
    #[serde(rename = "emailAddress")]
    pub(crate) email_address: Option<GraphResponseEmailAddress>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GraphResponseInternetHeader {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) value: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GraphResponseBody {
    #[serde(rename = "contentType", default)]
    pub(crate) content_type: Option<String>,
    #[serde(default)]
    pub(crate) content: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GraphAttachmentMeta {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(rename = "contentType", default)]
    pub(crate) content_type: Option<String>,
    #[serde(default)]
    pub(crate) size: Option<u64>,
    #[serde(rename = "isInline", default)]
    pub(crate) is_inline: Option<bool>,
    #[serde(rename = "contentId", default)]
    pub(crate) content_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GraphMessageItem {
    pub(crate) id: String,
    #[serde(rename = "conversationId")]
    pub(crate) conversation_id: Option<String>,
    #[serde(rename = "internetMessageId", default)]
    pub(crate) internet_message_id: Option<String>,
    #[serde(rename = "internetMessageHeaders", default)]
    pub(crate) internet_message_headers: Vec<GraphResponseInternetHeader>,
    #[serde(default)]
    pub(crate) subject: Option<String>,
    #[serde(default)]
    pub(crate) from: Option<GraphResponseRecipient>,
    #[serde(default)]
    pub(crate) sender: Option<GraphResponseRecipient>,
    #[serde(rename = "toRecipients", default)]
    pub(crate) to_recipients: Vec<GraphResponseRecipient>,
    #[serde(rename = "ccRecipients", default)]
    pub(crate) cc_recipients: Vec<GraphResponseRecipient>,
    #[serde(rename = "replyTo", default)]
    pub(crate) reply_to: Vec<GraphResponseRecipient>,
    #[serde(rename = "parentFolderId")]
    pub(crate) parent_folder_id: Option<String>,
    #[serde(rename = "isRead")]
    pub(crate) is_read: Option<bool>,
    #[serde(rename = "isDraft")]
    pub(crate) is_draft: Option<bool>,
    pub(crate) flag: Option<GraphFollowupFlag>,
    #[serde(rename = "receivedDateTime")]
    pub(crate) received_date_time: Option<String>,
    #[serde(rename = "sentDateTime", default)]
    pub(crate) sent_date_time: Option<String>,
    #[serde(rename = "bodyPreview")]
    pub(crate) body_preview: Option<String>,
    #[serde(default)]
    pub(crate) body: Option<GraphResponseBody>,
    #[serde(default)]
    pub(crate) attachments: Vec<GraphAttachmentMeta>,
    #[serde(rename = "meetingMessageType", default)]
    pub(crate) meeting_message_type: Option<String>,
    #[serde(rename = "@odata.type", default)]
    pub(crate) odata_type: Option<String>,
    #[serde(rename = "@removed")]
    pub(crate) removed: Option<GraphRemovedMarker>,
}

impl GraphMessageItem {
    pub(crate) fn is_meeting_message(&self) -> bool {
        if let Some(kind) = self.meeting_message_type.as_deref().map(str::trim)
            && !kind.is_empty()
        {
            return !kind.eq_ignore_ascii_case("none");
        }
        self.odata_type.as_deref().map(str::trim).is_some_and(|ty| {
            ty.to_ascii_lowercase()
                .starts_with("#microsoft.graph.eventmessage")
        })
    }

    pub(crate) fn itip_method(&self) -> Option<ItipMethod> {
        let kind = self.meeting_message_type.as_deref()?.trim();
        if kind.eq_ignore_ascii_case("meetingRequest") {
            Some(ItipMethod::Request)
        } else if kind.eq_ignore_ascii_case("meetingCancelled") {
            Some(ItipMethod::Cancel)
        } else if kind.eq_ignore_ascii_case("meetingAccepted")
            || kind.eq_ignore_ascii_case("meetingTentativelyAccepted")
            || kind.eq_ignore_ascii_case("meetingTenativelyAccepted")
            || kind.eq_ignore_ascii_case("meetingDeclined")
        {
            Some(ItipMethod::Reply)
        } else {
            None
        }
    }
    pub(crate) fn is_unread(&self) -> bool {
        !self.is_read.unwrap_or(true)
    }

    pub(crate) fn is_starred(&self) -> bool {
        self.flag
            .as_ref()
            .and_then(|flag| flag.flag_status.as_deref())
            .is_some_and(|status| status.eq_ignore_ascii_case("flagged"))
    }

    pub(crate) fn is_draft(&self) -> bool {
        self.is_draft.unwrap_or(false)
    }

    pub(crate) fn received_at(&self) -> Option<DateTime<Utc>> {
        self.received_date_time
            .as_deref()
            .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
            .map(|dt| dt.with_timezone(&Utc))
    }

    pub(crate) fn sent_at(&self) -> Option<DateTime<Utc>> {
        self.sent_date_time
            .as_deref()
            .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
            .map(|dt| dt.with_timezone(&Utc))
            .or_else(|| self.received_at())
    }

    pub(crate) fn synthesize_headers(&self) -> Vec<(String, String)> {
        let mut headers: Vec<(String, String)> = self
            .internet_message_headers
            .iter()
            .map(|h| (h.name.clone(), h.value.clone()))
            .collect();
        let has_header = |headers: &[(String, String)], target: &str| {
            headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(target))
        };

        if !has_header(&headers, "Subject")
            && let Some(subject) = &self.subject
        {
            headers.push(("Subject".to_string(), subject.clone()));
        }
        if !has_header(&headers, "From")
            && let Some(from) = self
                .from
                .as_ref()
                .or(self.sender.as_ref())
                .and_then(format_graph_recipient)
        {
            headers.push(("From".to_string(), from));
        }
        if !has_header(&headers, "To") {
            let to = format_graph_recipient_list(&self.to_recipients);
            if !to.is_empty() {
                headers.push(("To".to_string(), to));
            }
        }
        if !has_header(&headers, "Cc") {
            let cc = format_graph_recipient_list(&self.cc_recipients);
            if !cc.is_empty() {
                headers.push(("Cc".to_string(), cc));
            }
        }
        if !has_header(&headers, "Reply-To") {
            let reply_to = format_graph_recipient_list(&self.reply_to);
            if !reply_to.is_empty() {
                headers.push(("Reply-To".to_string(), reply_to));
            }
        }
        if !has_header(&headers, "Message-ID")
            && let Some(msg_id) = self
                .internet_message_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
        {
            headers.push(("Message-ID".to_string(), msg_id.to_string()));
        }
        if !has_header(&headers, "Date")
            && let Some(dt) = self.sent_at()
        {
            headers.push(("Date".to_string(), dt.to_rfc2822()));
        }
        headers
    }

    pub(crate) fn to_header_only_payload(&self, fallback_folder_id: &str) -> HydratedPayload {
        let folder_id = self
            .parent_folder_id
            .clone()
            .unwrap_or_else(|| fallback_folder_id.to_string());
        let raw_headers = Some(build_rfc5322_header_bytes(&self.synthesize_headers()));
        HydratedPayload {
            remote_id: self.id.clone(),
            remote_thread_id: self.conversation_id.clone(),
            collection_remote_ids: vec![folder_id],
            is_unread: self.is_unread(),
            is_starred: self.is_starred(),
            is_draft: self.is_draft(),
            raw_rfc5322: None,
            raw_headers,
            snippet: self.body_preview.clone(),
            internal_date: self.received_at(),
            deferred_attachments: Vec::new(),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn to_body_only_payload(&self, fallback_folder_id: &str) -> HydratedPayload {
        self.to_body_only_payload_with_calendar(fallback_folder_id, &[])
    }

    pub(crate) fn to_body_only_payload_with_calendar(
        &self,
        fallback_folder_id: &str,
        calendar_ics: &[SyntheticCalendarPart],
    ) -> HydratedPayload {
        let folder_id = self
            .parent_folder_id
            .clone()
            .unwrap_or_else(|| fallback_folder_id.to_string());
        let headers = self.synthesize_headers();
        let (text_plain, text_html) = match &self.body {
            Some(body) => {
                let is_html = body.content_type.as_deref().is_some_and(|ct| {
                    ct.eq_ignore_ascii_case("html") || ct.to_ascii_lowercase().contains("html")
                });
                let content = body.content.as_deref().unwrap_or_default();
                if is_html {
                    (None, Some(content))
                } else {
                    (Some(content), None)
                }
            }
            None => (self.body_preview.as_deref(), None),
        };
        let raw_rfc5322 = Some(synthesize_body_only_rfc5322(
            &headers,
            text_plain,
            text_html,
            calendar_ics,
        ));
        let referenced_cids = text_html
            .map(extract_html_referenced_cids)
            .unwrap_or_default();
        let deferred_attachments = self
            .attachments
            .iter()
            .map(|att| {
                let mime_type = att
                    .content_type
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("application/octet-stream")
                    .to_string();
                let has_explicit_filename = att
                    .name
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty());
                let filename = att
                    .name
                    .as_deref()
                    .map(normalize_filename_nfc)
                    .unwrap_or_else(|| "attachment".to_string());
                let is_calendar = is_calendar_graph_attachment(att);
                let content_id = att.content_id.as_deref().and_then(normalize_content_id);
                let disposition = match att.is_inline {
                    Some(true) => PartDisposition::Inline,
                    Some(false) => PartDisposition::Attachment,
                    None => PartDisposition::Unspecified,
                };
                let is_inline = classify_attachment_is_inline(
                    &mime_type,
                    disposition,
                    has_explicit_filename,
                    content_id.as_deref(),
                    is_calendar,
                    Some(&referenced_cids),
                );
                DeferredAttachmentMeta {
                    remote_part_id: format!("msgraph:{}:{}", self.id, att.id),
                    filename,
                    mime_type,
                    byte_size: att.size.unwrap_or(0),
                    content_id,
                    is_inline,
                    is_calendar_invite: is_calendar,
                }
            })
            .collect();

        HydratedPayload {
            remote_id: self.id.clone(),
            remote_thread_id: self.conversation_id.clone(),
            collection_remote_ids: vec![folder_id],
            is_unread: self.is_unread(),
            is_starred: self.is_starred(),
            is_draft: self.is_draft(),
            raw_rfc5322,
            raw_headers: None,
            snippet: self.body_preview.clone(),
            internal_date: self.received_at(),
            deferred_attachments,
        }
    }

    pub(crate) fn to_raw_mime_payload(
        &self,
        fallback_folder_id: &str,
        raw_mime: Vec<u8>,
    ) -> HydratedPayload {
        let folder_id = self
            .parent_folder_id
            .clone()
            .unwrap_or_else(|| fallback_folder_id.to_string());
        HydratedPayload {
            remote_id: self.id.clone(),
            remote_thread_id: self.conversation_id.clone(),
            collection_remote_ids: vec![folder_id],
            is_unread: self.is_unread(),
            is_starred: self.is_starred(),
            is_draft: self.is_draft(),
            raw_rfc5322: Some(raw_mime),
            raw_headers: None,
            snippet: self.body_preview.clone(),
            internal_date: self.received_at(),
            deferred_attachments: Vec::new(),
        }
    }
}

fn is_calendar_graph_attachment(att: &GraphAttachmentMeta) -> bool {
    let mime_lower = att.content_type.as_deref().map(|ct| {
        ct.split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
    });
    let filename_is_ics = att
        .name
        .as_deref()
        .map(normalize_filename_nfc)
        .is_some_and(|name| name.to_ascii_lowercase().ends_with(".ics"));
    matches!(
        mime_lower.as_deref(),
        Some("text/calendar" | "application/ics")
    ) || filename_is_ics
}

fn format_graph_recipient(recipient: &GraphResponseRecipient) -> Option<String> {
    let addr_obj = recipient.email_address.as_ref()?;
    let address = addr_obj.address.as_deref()?.trim();
    if address.is_empty() {
        return None;
    }
    let name = addr_obj
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case(address));
    match name {
        Some(display) => Some(format!("\"{}\" <{address}>", display.replace('"', "'"))),
        None => Some(address.to_string()),
    }
}

fn format_graph_recipient_list(recipients: &[GraphResponseRecipient]) -> String {
    recipients
        .iter()
        .filter_map(format_graph_recipient)
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Clone)]
pub(crate) struct DiscoveredFolders {
    pub(crate) collections: Vec<RemoteCollection>,
    pub(crate) role_to_folder_id: HashMap<SystemRole, String>,
    pub(crate) total_items_by_folder: HashMap<String, u32>,
}

pub(crate) async fn discover_folders(
    client: &GraphHttpClient,
) -> Result<DiscoveredFolders, ConnectorError> {
    let mut raw_folders: Vec<(GraphMailFolder, Vec<String>)> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();

    collect_folder_tree(
        client,
        "/me/mailFolders?$top=100",
        Vec::new(),
        &mut seen_ids,
        &mut raw_folders,
    )
    .await?;

    let mut id_to_role: HashMap<String, SystemRole> = HashMap::new();
    let mut role_to_folder_id: HashMap<SystemRole, String> = HashMap::new();

    for (folder, _) in &raw_folders {
        if let Some(role) = folder
            .well_known_name
            .as_deref()
            .and_then(well_known_name_to_role)
            .or_else(|| well_known_name_to_role(&folder.id))
        {
            id_to_role.insert(folder.id.clone(), role);
            role_to_folder_id
                .entry(role)
                .or_insert_with(|| folder.id.clone());
        }
    }

    for (well_known, role) in WELL_KNOWN_FOLDERS {
        if role_to_folder_id.contains_key(&role) {
            continue;
        }
        let path = format!("/me/mailFolders/{well_known}?$select=id,displayName,totalItemCount");
        if let Ok(Some(folder)) = client
            .get_json_optional::<GraphMailFolder>(&path, &IMMUTABLE_ID_HEADERS)
            .await
        {
            id_to_role.insert(folder.id.clone(), role);
            role_to_folder_id.insert(role, folder.id.clone());
            if seen_ids.insert(folder.id.clone()) {
                raw_folders.push((folder, Vec::new()));
            }
        }
    }

    for (folder, _) in &raw_folders {
        if id_to_role.contains_key(&folder.id) {
            continue;
        }
        if let Some(role) = display_name_to_role(&folder.display_name)
            && !role_to_folder_id.contains_key(&role)
        {
            id_to_role.insert(folder.id.clone(), role);
            role_to_folder_id.insert(role, folder.id.clone());
        }
    }

    let mut collections = Vec::with_capacity(raw_folders.len());
    let mut total_items_by_folder = HashMap::new();
    for (folder, parents) in raw_folders {
        if let Some(total) = folder.total_item_count {
            total_items_by_folder.insert(folder.id.clone(), total);
        }
        let system_role = id_to_role.get(&folder.id).copied();
        let display_name = if folder.display_name.trim().is_empty() {
            folder.id.clone()
        } else {
            folder.display_name
        };
        let path = if parents.is_empty() {
            FolderPath::default()
        } else {
            FolderPath {
                parents,
                delimiter: Some('/'),
            }
        };
        collections.push(RemoteCollection {
            remote_id: folder.id,
            display_name,
            kind: CollectionKind::ImapFolder,
            system_role,
            path,
        });
    }

    Ok(DiscoveredFolders {
        collections,
        role_to_folder_id,
        total_items_by_folder,
    })
}

async fn collect_folder_tree(
    client: &GraphHttpClient,
    initial_url: &str,
    parents: Vec<String>,
    seen_ids: &mut HashSet<String>,
    out: &mut Vec<(GraphMailFolder, Vec<String>)>,
) -> Result<(), ConnectorError> {
    let mut queue: Vec<(String, Vec<String>)> = vec![(initial_url.to_string(), parents)];

    while let Some((start_url, current_parents)) = queue.pop() {
        let mut next_url = Some(start_url);
        while let Some(url) = next_url {
            let page: GraphPagedList<GraphMailFolder> =
                client.get_json(&url, &IMMUTABLE_ID_HEADERS).await?;
            for folder in page.value {
                if !seen_ids.insert(folder.id.clone()) {
                    continue;
                }
                if folder.child_folder_count > 0 {
                    let mut child_parents = current_parents.clone();
                    let label = if folder.display_name.trim().is_empty() {
                        folder.id.clone()
                    } else {
                        folder.display_name.clone()
                    };
                    child_parents.push(label);
                    let encoded = percent_encode_segment(&folder.id);
                    queue.push((
                        format!("/me/mailFolders/{encoded}/childFolders?$top=100"),
                        child_parents,
                    ));
                }
                out.push((folder, current_parents.clone()));
            }
            next_url = page.next_link;
        }
    }

    Ok(())
}

pub(crate) fn initial_folder_delta_url(folder_id: &str) -> String {
    let encoded = percent_encode_segment(folder_id);
    format!("/me/mailFolders/{encoded}/messages/delta?$select={MESSAGE_SELECT_FIELDS}&$top=50")
}

pub(crate) async fn fetch_message_delta_page(
    client: &GraphHttpClient,
    url_or_path: &str,
) -> Result<GraphPagedList<GraphMessageItem>, ConnectorError> {
    client.get_json(url_or_path, &IMMUTABLE_ID_HEADERS).await
}

pub(crate) async fn fetch_message_metadata(
    client: &GraphHttpClient,
    message_id: &str,
) -> Result<GraphMessageItem, ConnectorError> {
    let encoded = percent_encode_segment(message_id);
    let path = format!("/me/messages/{encoded}?$select={MESSAGE_SELECT_FIELDS}");
    client.get_json(&path, &IMMUTABLE_ID_HEADERS).await
}

fn is_meeting_select_bad_request(err: &ConnectorError) -> bool {
    let ConnectorError::Permanent(detail) = err else {
        return false;
    };
    let lower = detail.to_ascii_lowercase();
    lower.contains("http 400")
        && (lower.contains("meetingmessagetype") || lower.contains("eventmessage"))
}

pub(crate) async fn fetch_message_full(
    client: &GraphHttpClient,
    message_id: &str,
) -> Result<GraphMessageItem, ConnectorError> {
    let encoded = percent_encode_segment(message_id);
    let path = format!(
        "/me/messages/{encoded}?$select={MESSAGE_FULL_SELECT_FIELDS}&$expand={ATTACHMENTS_EXPAND_QUERY}"
    );
    match client.get_json(&path, &IMMUTABLE_ID_HEADERS).await {
        Ok(item) => Ok(item),
        Err(err) if is_meeting_select_bad_request(&err) => {
            let fallback_path = format!(
                "/me/messages/{encoded}?$select={MESSAGE_BASE_SELECT_FIELDS}&$expand={ATTACHMENTS_EXPAND_QUERY}"
            );
            client.get_json(&fallback_path, &IMMUTABLE_ID_HEADERS).await
        }
        Err(err) => Err(err),
    }
}

pub(crate) async fn hydrate_graph_message(
    client: &GraphHttpClient,
    item: &GraphMessageItem,
    fallback_folder_id: &str,
) -> Result<HydratedPayload, ConnectorError> {
    let mut calendar_ics: Vec<SyntheticCalendarPart> = Vec::new();
    let mut seen_calendar_ics: HashMap<String, usize> = HashMap::new();
    let fallback_method = item.itip_method();

    for att in &item.attachments {
        if !is_calendar_graph_attachment(att) || att.size.unwrap_or(0) > MAX_CALENDAR_ICS_BYTES {
            continue;
        }
        match fetch_attachment_bytes(client, &item.id, &att.id).await {
            Ok(bytes) => {
                if (bytes.len() as u64) <= MAX_CALENDAR_ICS_BYTES {
                    let declared_charset = att
                        .content_type
                        .as_deref()
                        .and_then(extract_charset_from_content_type);
                    let method = att
                        .content_type
                        .as_deref()
                        .and_then(extract_content_type_method)
                        .or(fallback_method);
                    let text = decode_text_bytes(&bytes, declared_charset.as_deref(), false, None);
                    push_deduped_calendar_part(
                        &mut calendar_ics,
                        &mut seen_calendar_ics,
                        text,
                        method,
                    );
                }
            }
            Err(ConnectorError::Refused(reason)) => {
                tracing::warn!(
                    message_id = %item.id,
                    attachment_id = %att.id,
                    reason = %reason,
                    "skipping unavailable Microsoft Graph calendar attachment"
                );
            }
            Err(err) => return Err(err),
        }
    }

    if calendar_ics.is_empty() && item.is_meeting_message() {
        match fetch_raw_mime(client, &item.id).await {
            Ok(raw_mime) if !raw_mime.is_empty() => {
                return Ok(item.to_raw_mime_payload(fallback_folder_id, raw_mime));
            }
            Ok(_) => {}
            Err(ConnectorError::Refused(reason)) => {
                tracing::warn!(
                    message_id = %item.id,
                    reason = %reason,
                    "Microsoft Graph raw MIME unavailable for meeting message"
                );
            }
            Err(err) => return Err(err),
        }
    }

    Ok(item.to_body_only_payload_with_calendar(fallback_folder_id, &calendar_ics))
}

pub(crate) async fn fetch_messages_hydrated_bounded(
    client: &GraphHttpClient,
    targets: &[(String, String)],
    max_concurrency: usize,
) -> Result<HashMap<String, HydratedPayload>, ConnectorError> {
    if targets.is_empty() {
        return Ok(HashMap::new());
    }
    let semaphore = Arc::new(Semaphore::new(max_concurrency.max(1)));
    let mut join_set: JoinSet<Result<(String, HydratedPayload), ConnectorError>> = JoinSet::new();

    for (id, fallback_folder_id) in targets {
        let client = client.clone();
        let semaphore = Arc::clone(&semaphore);
        let id = id.clone();
        let fallback_folder_id = fallback_folder_id.clone();
        join_set.spawn(async move {
            let _permit = semaphore.acquire_owned().await.map_err(|_| {
                ConnectorError::Transient("Graph message fetch semaphore closed".to_string())
            })?;
            let item = fetch_message_full(&client, &id).await?;
            let payload = hydrate_graph_message(&client, &item, &fallback_folder_id).await?;
            Ok((id, payload))
        });
    }

    let mut fetched = HashMap::with_capacity(targets.len());
    while let Some(joined) = join_set.join_next().await {
        let (id, payload) = joined.map_err(|err| {
            ConnectorError::Transient(format!("Graph message download task failed: {err}"))
        })??;
        fetched.insert(id, payload);
    }
    Ok(fetched)
}

pub(crate) async fn fetch_attachment_bytes(
    client: &GraphHttpClient,
    message_id: &str,
    attachment_id: &str,
) -> Result<Vec<u8>, ConnectorError> {
    #[derive(Deserialize)]
    struct GraphAttachmentJson {
        #[serde(rename = "contentBytes")]
        content_bytes: Option<String>,
    }

    let encoded_msg = percent_encode_segment(message_id);
    let encoded_att = percent_encode_segment(attachment_id);
    let path = format!("/me/messages/{encoded_msg}/attachments/{encoded_att}/$value");
    let raw = client.get_bytes(&path, &IMMUTABLE_ID_HEADERS).await?;
    if raw.first() == Some(&b'{')
        && let Ok(parsed) = serde_json::from_slice::<GraphAttachmentJson>(&raw)
        && let Some(b64) = parsed.content_bytes
    {
        return BASE64_STANDARD.decode(b64.trim()).map_err(|err| {
            ConnectorError::Permanent(format!(
                "invalid base64 contentBytes in Microsoft Graph attachment: {err}"
            ))
        });
    }
    Ok(raw)
}

pub(crate) async fn fetch_raw_mime(
    client: &GraphHttpClient,
    message_id: &str,
) -> Result<Vec<u8>, ConnectorError> {
    let encoded = percent_encode_segment(message_id);
    let path = format!("/me/messages/{encoded}/$value");
    client.get_bytes(&path, &IMMUTABLE_ID_HEADERS).await
}

#[derive(Serialize)]
struct MoveMessageBody<'a> {
    #[serde(rename = "destinationId")]
    destination_id: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageMutationOutcome {
    Applied,
    NotFound,
}

async fn confirm_message_deleted(
    client: &GraphHttpClient,
    message_id: &str,
    not_found_err: ConnectorError,
) -> Result<MessageMutationOutcome, ConnectorError> {
    let encoded = percent_encode_segment(message_id);
    let path = format!("/me/messages/{encoded}?$select=id");
    if client.get_item_exists(&path, &IMMUTABLE_ID_HEADERS).await? {
        return Err(not_found_err);
    }
    Ok(MessageMutationOutcome::NotFound)
}

pub(crate) async fn move_message(
    client: &GraphHttpClient,
    message_id: &str,
    destination_id: &str,
) -> Result<MessageMutationOutcome, ConnectorError> {
    let encoded = percent_encode_segment(message_id);
    let path = format!("/me/messages/{encoded}/move");
    match client
        .post_json_status(
            &path,
            &IMMUTABLE_ID_HEADERS,
            &MoveMessageBody { destination_id },
        )
        .await?
    {
        GraphWriteStatus::Applied => Ok(MessageMutationOutcome::Applied),
        GraphWriteStatus::NotFound(err) => confirm_message_deleted(client, message_id, err).await,
    }
}

#[derive(Serialize)]
struct PatchReadBody {
    #[serde(rename = "isRead")]
    is_read: bool,
}

pub(crate) async fn set_message_read(
    client: &GraphHttpClient,
    message_id: &str,
    is_read: bool,
) -> Result<MessageMutationOutcome, ConnectorError> {
    let encoded = percent_encode_segment(message_id);
    let path = format!("/me/messages/{encoded}");
    match client
        .patch_json_status(&path, &IMMUTABLE_ID_HEADERS, &PatchReadBody { is_read })
        .await?
    {
        GraphWriteStatus::Applied => Ok(MessageMutationOutcome::Applied),
        GraphWriteStatus::NotFound(err) => confirm_message_deleted(client, message_id, err).await,
    }
}

#[derive(Serialize)]
struct PatchFlagBody<'a> {
    flag: PatchFlagStatus<'a>,
}

#[derive(Serialize)]
struct PatchFlagStatus<'a> {
    #[serde(rename = "flagStatus")]
    flag_status: &'a str,
}

pub(crate) async fn set_message_flagged(
    client: &GraphHttpClient,
    message_id: &str,
    is_starred: bool,
) -> Result<MessageMutationOutcome, ConnectorError> {
    let encoded = percent_encode_segment(message_id);
    let path = format!("/me/messages/{encoded}");
    let flag_status = if is_starred { "flagged" } else { "notFlagged" };
    match client
        .patch_json_status(
            &path,
            &IMMUTABLE_ID_HEADERS,
            &PatchFlagBody {
                flag: PatchFlagStatus { flag_status },
            },
        )
        .await?
    {
        GraphWriteStatus::Applied => Ok(MessageMutationOutcome::Applied),
        GraphWriteStatus::NotFound(err) => confirm_message_deleted(client, message_id, err).await,
    }
}

pub(crate) async fn delete_message(
    client: &GraphHttpClient,
    message_id: &str,
) -> Result<(), ConnectorError> {
    let encoded = percent_encode_segment(message_id);
    let path = format!("/me/messages/{encoded}");
    client
        .delete_allowing_not_found(&path, &IMMUTABLE_ID_HEADERS)
        .await
}

#[derive(Deserialize)]
struct MessageIdOnly {
    id: String,
}

pub(crate) async fn list_folder_message_ids(
    client: &GraphHttpClient,
    folder_id: &str,
) -> Result<Vec<String>, ConnectorError> {
    let encoded = percent_encode_segment(folder_id);
    let mut next_url = Some(format!(
        "/me/mailFolders/{encoded}/messages?$select=id&$top=100"
    ));
    let mut ids = Vec::new();
    while let Some(url) = next_url {
        let page: GraphPagedList<MessageIdOnly> =
            client.get_json(&url, &IMMUTABLE_ID_HEADERS).await?;
        ids.extend(page.value.into_iter().map(|item| item.id));
        next_url = page.next_link;
    }
    Ok(ids)
}

#[derive(Debug, Clone)]
pub(crate) struct ConversationMessageInfo {
    pub(crate) id: String,
    pub(crate) is_draft: bool,
    pub(crate) parent_folder_id: Option<String>,
}

#[derive(Deserialize)]
struct ConversationMessageRef {
    id: String,
    #[serde(rename = "isDraft", default)]
    is_draft: bool,
    #[serde(rename = "parentFolderId", default)]
    parent_folder_id: Option<String>,
}

pub(crate) async fn list_conversation_messages(
    client: &GraphHttpClient,
    conversation_id: &str,
) -> Result<Vec<ConversationMessageInfo>, ConnectorError> {
    let escaped = conversation_id.replace('\'', "''");
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("$filter", &format!("conversationId eq '{escaped}'"))
        .append_pair("$select", "id,isDraft,parentFolderId")
        .append_pair("$top", "100")
        .finish();
    let mut next_url = Some(format!("/me/messages?{query}"));
    let mut messages = Vec::new();
    while let Some(url) = next_url {
        let page: GraphPagedList<ConversationMessageRef> =
            client.get_json(&url, &IMMUTABLE_ID_HEADERS).await?;
        messages.extend(page.value.into_iter().map(|item| ConversationMessageInfo {
            id: item.id,
            is_draft: item.is_draft,
            parent_folder_id: item.parent_folder_id,
        }));
        next_url = page.next_link;
    }
    Ok(messages)
}

pub(crate) async fn send_mime_mail(
    client: &GraphHttpClient,
    raw_rfc5322: &[u8],
) -> Result<(), ConnectorError> {
    // Microsoft Graph accepts raw RFC 5322 MIME as base64 in text/plain on POST /me/sendMail.
    let encoded = BASE64_STANDARD.encode(raw_rfc5322);
    client
        .post_raw_no_content(
            "/me/sendMail",
            &IMMUTABLE_ID_HEADERS,
            "text/plain",
            encoded.into_bytes(),
        )
        .await
}

#[derive(Serialize)]
struct GraphDraftPayload {
    subject: String,
    body: GraphItemBody,
    #[serde(rename = "toRecipients")]
    to_recipients: Vec<GraphRecipient>,
    #[serde(rename = "ccRecipients")]
    cc_recipients: Vec<GraphRecipient>,
    #[serde(rename = "bccRecipients")]
    bcc_recipients: Vec<GraphRecipient>,
    #[serde(
        rename = "internetMessageHeaders",
        skip_serializing_if = "Vec::is_empty"
    )]
    internet_message_headers: Vec<GraphInternetHeader>,
}

#[derive(Serialize)]
struct GraphItemBody {
    #[serde(rename = "contentType")]
    content_type: &'static str,
    content: String,
}

#[derive(Serialize)]
struct GraphRecipient {
    #[serde(rename = "emailAddress")]
    email_address: GraphEmailAddress,
}

#[derive(Serialize)]
struct GraphEmailAddress {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    address: String,
}

#[derive(Serialize)]
struct GraphInternetHeader {
    name: &'static str,
    value: String,
}

#[derive(Deserialize)]
struct CreatedDraftResponse {
    id: String,
    #[serde(rename = "conversationId")]
    conversation_id: Option<String>,
}

fn build_graph_draft_payload(raw_rfc5322: &[u8]) -> Result<GraphDraftPayload, ConnectorError> {
    let parsed = parse_mime_message(raw_rfc5322).map_err(|err| {
        ConnectorError::Permanent(format!("failed parsing draft RFC 5322 MIME: {err}"))
    })?;
    let (content_type, content) = match (&parsed.text_html, &parsed.text_plain) {
        (Some(html), _) => ("HTML", normalize_text_nfc(html)),
        (None, Some(plain)) => ("Text", normalize_text_nfc(plain)),
        (None, None) => ("Text", String::new()),
    };

    let map_recipients = |addrs: &[EmailAddress]| -> Vec<GraphRecipient> {
        addrs
            .iter()
            .filter(|addr| !addr.email.trim().is_empty())
            .map(|addr| GraphRecipient {
                email_address: GraphEmailAddress {
                    name: addr.name.as_deref().map(normalize_text_nfc),
                    address: addr.email.clone(),
                },
            })
            .collect()
    };

    let mut internet_message_headers = Vec::new();
    if let Some(in_reply_to) = &parsed.in_reply_to {
        internet_message_headers.push(GraphInternetHeader {
            name: "In-Reply-To",
            value: in_reply_to.clone(),
        });
    }
    if !parsed.references.is_empty() {
        internet_message_headers.push(GraphInternetHeader {
            name: "References",
            value: parsed.references.join(" "),
        });
    }

    Ok(GraphDraftPayload {
        subject: normalize_text_nfc(&parsed.subject),
        body: GraphItemBody {
            content_type,
            content,
        },
        to_recipients: map_recipients(&parsed.to),
        cc_recipients: map_recipients(&parsed.cc),
        bcc_recipients: map_recipients(&parsed.bcc),
        internet_message_headers,
    })
}

pub(crate) async fn upsert_draft(
    client: &GraphHttpClient,
    remote_draft_id: Option<&str>,
    raw_rfc5322: &[u8],
) -> Result<(String, Option<String>), ConnectorError> {
    let payload = build_graph_draft_payload(raw_rfc5322)?;

    if let Some(existing_id) = remote_draft_id.filter(|id| !id.trim().is_empty()) {
        let encoded = percent_encode_segment(existing_id);
        let path = format!("/me/messages/{encoded}");
        match client
            .patch_json::<_, CreatedDraftResponse>(&path, &IMMUTABLE_ID_HEADERS, &payload)
            .await
        {
            Ok(updated) => return Ok((updated.id, updated.conversation_id)),
            Err(ConnectorError::Permanent(detail)) if detail.contains("404") => {}
            Err(err) => return Err(err),
        }
    }

    let created: CreatedDraftResponse = client
        .post_json("/me/messages", &IMMUTABLE_ID_HEADERS, &payload)
        .await?;
    Ok((created.id, created.conversation_id))
}

pub(crate) async fn search_messages(
    client: &GraphHttpClient,
    query: &RemoteSearchQuery,
    max_results: usize,
) -> Result<Vec<GraphMessageItem>, ConnectorError> {
    let kql = build_kql_search_query(query);
    if kql.is_empty() || max_results == 0 {
        return Ok(Vec::new());
    }
    let top = max_results.clamp(1, 250).to_string();
    let encoded_query = form_urlencoded::Serializer::new(String::new())
        .append_pair("$search", &format!("\"{kql}\""))
        .append_pair("$select", MESSAGE_SELECT_FIELDS)
        .append_pair("$top", &top)
        .finish();
    let path = format!("/me/messages?{encoded_query}");
    let headers = [
        ("Prefer", "IdType=\"ImmutableId\""),
        ("ConsistencyLevel", "eventual"),
    ];
    let page: GraphPagedList<GraphMessageItem> = client.get_json(&path, &headers).await?;
    Ok(page.value)
}

fn build_kql_search_query(query: &RemoteSearchQuery) -> String {
    let mut parts = Vec::new();
    for sender in &query.from {
        let clean = sanitize_kql_term(sender);
        if !clean.is_empty() {
            parts.push(format!("from:{clean}"));
        }
    }
    for recipient in &query.to {
        let clean = sanitize_kql_term(recipient);
        if !clean.is_empty() {
            parts.push(format!("to:{clean}"));
        }
    }
    for term in &query.text {
        let clean = sanitize_kql_term(term);
        if !clean.is_empty() {
            parts.push(clean);
        }
    }
    if let Some(is_unread) = query.is_unread {
        parts.push(if is_unread {
            "isread:false".to_string()
        } else {
            "isread:true".to_string()
        });
    }
    if query.is_starred == Some(true) {
        parts.push("isflagged:true".to_string());
    }
    parts.join(" ")
}

fn sanitize_kql_term(raw: &str) -> String {
    raw.trim().replace('"', "")
}

fn well_known_name_to_role(name: &str) -> Option<SystemRole> {
    match name.trim().to_ascii_lowercase().as_str() {
        "inbox" => Some(SystemRole::Inbox),
        "sentitems" => Some(SystemRole::Sent),
        "drafts" => Some(SystemRole::Drafts),
        "deleteditems" => Some(SystemRole::Trash),
        "junkemail" => Some(SystemRole::Spam),
        "archive" => Some(SystemRole::Archive),
        _ => None,
    }
}

fn display_name_to_role(name: &str) -> Option<SystemRole> {
    match name.trim().to_ascii_lowercase().as_str() {
        "inbox" => Some(SystemRole::Inbox),
        "sent items" | "sent" => Some(SystemRole::Sent),
        "drafts" => Some(SystemRole::Drafts),
        "deleted items" | "trash" => Some(SystemRole::Trash),
        "junk email" | "junk" | "spam" => Some(SystemRole::Spam),
        "archive" => Some(SystemRole::Archive),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use unicode_normalization::UnicodeNormalization as _;

    use super::*;

    #[test]
    fn graph_body_only_payload_normalizes_attachment_filenames() {
        let nfd_hangul: String = "회의록_2026.pdf".nfd().collect();
        assert_ne!(nfd_hangul, "회의록_2026.pdf");

        let item: GraphMessageItem = serde_json::from_value(serde_json::json!({
            "id": "msg-1",
            "conversationId": "conv-1",
            "parentFolderId": "inbox-1",
            "attachments": [
                {
                    "id": "att-1",
                    "name": nfd_hangul,
                    "contentType": "application/pdf",
                    "size": 128
                },
                {
                    "id": "att-2",
                    "name": "dir/invoice\r\n\u{202E}fdp.exe",
                    "contentType": "application/octet-stream",
                    "size": 64
                },
                {
                    "id": "att-3",
                    "name": "invite.ics\n",
                    "contentType": "application/octet-stream",
                    "size": 32
                },
                {
                    "id": "att-4",
                    "name": "   \u{202E}   ",
                    "contentType": "application/octet-stream",
                    "size": 16
                }
            ]
        }))
        .expect("deserialize graph message");

        let payload = item.to_body_only_payload("fallback-folder");
        assert_eq!(payload.deferred_attachments.len(), 4);
        assert_eq!(payload.deferred_attachments[0].filename, "회의록_2026.pdf");
        assert_eq!(payload.deferred_attachments[1].filename, "invoicefdp.exe");
        assert_eq!(payload.deferred_attachments[2].filename, "invite.ics");
        assert!(payload.deferred_attachments[2].is_calendar_invite);
        assert_eq!(payload.deferred_attachments[3].filename, "attachment");
    }

    #[test]
    fn build_graph_draft_payload_normalizes_nfd_hangul_subject_body_and_recipients_to_nfc() {
        let nfd = |s: &str| -> String { s.nfd().collect() };
        let subject_nfc = "2026년 사업계획서 초안";
        let to_nfc = "이수진";
        let cc_nfc = "박영희";
        let bcc_nfc = "최지훈";
        let html_nfc = "<p>2026년 사업계획서 공유드립니다.</p>";

        let raw = format!(
            concat!(
                "From: min@acme.io\r\n",
                "To: \"{to}\" <sujin@acme.io>\r\n",
                "Cc: \"{cc}\" <younghee@acme.io>\r\n",
                "Bcc: \"{bcc}\" <jihoon@acme.io>\r\n",
                "Subject: {subject}\r\n",
                "MIME-Version: 1.0\r\n",
                "Content-Type: text/html; charset=utf-8\r\n",
                "\r\n",
                "{html}\r\n"
            ),
            to = nfd(to_nfc),
            cc = nfd(cc_nfc),
            bcc = nfd(bcc_nfc),
            subject = nfd(subject_nfc),
            html = nfd(html_nfc),
        );

        let payload = build_graph_draft_payload(raw.as_bytes()).expect("build graph draft payload");
        let json = serde_json::to_value(&payload).expect("serialize graph draft payload");

        assert_eq!(json["subject"].as_str(), Some(subject_nfc));
        assert_eq!(json["body"]["contentType"].as_str(), Some("HTML"));
        assert!(
            json["body"]["content"]
                .as_str()
                .is_some_and(|c| c.contains(html_nfc))
        );
        assert_eq!(
            json["toRecipients"][0]["emailAddress"]["name"].as_str(),
            Some(to_nfc)
        );
        assert_eq!(
            json["ccRecipients"][0]["emailAddress"]["name"].as_str(),
            Some(cc_nfc)
        );
        assert_eq!(
            json["bccRecipients"][0]["emailAddress"]["name"].as_str(),
            Some(bcc_nfc)
        );
        assert!(
            !json
                .to_string()
                .chars()
                .any(|c| ('\u{1100}'..='\u{11FF}').contains(&c))
        );
    }

    #[test]
    fn graph_meeting_message_classification_handles_odata_subtypes_none_and_tentative_typo() {
        let base_event: GraphMessageItem = serde_json::from_value(serde_json::json!({
            "id": "m1",
            "@odata.type": "#microsoft.graph.eventMessage"
        }))
        .expect("deserialize base eventMessage");
        assert!(base_event.is_meeting_message());
        assert_eq!(base_event.itip_method(), None);

        let explicit_none: GraphMessageItem = serde_json::from_value(serde_json::json!({
            "id": "m2",
            "@odata.type": "#microsoft.graph.eventMessage",
            "meetingMessageType": "none"
        }))
        .expect("deserialize none eventMessage");
        assert!(!explicit_none.is_meeting_message());
        assert_eq!(explicit_none.itip_method(), None);

        let tentative_standard: GraphMessageItem = serde_json::from_value(serde_json::json!({
            "id": "m3",
            "meetingMessageType": "meetingTentativelyAccepted"
        }))
        .expect("deserialize tentative standard");
        assert!(tentative_standard.is_meeting_message());
        assert_eq!(tentative_standard.itip_method(), Some(ItipMethod::Reply));

        let tentative_typo: GraphMessageItem = serde_json::from_value(serde_json::json!({
            "id": "m4",
            "meetingMessageType": "meetingTenativelyAccepted"
        }))
        .expect("deserialize tentative typo");
        assert!(tentative_typo.is_meeting_message());
        assert_eq!(tentative_typo.itip_method(), Some(ItipMethod::Reply));
    }
}

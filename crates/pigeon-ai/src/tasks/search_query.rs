use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::AiError;
use crate::runtime::AiRuntime;
use crate::settings::AiCapability;
use crate::types::{AiMessage, AiRequest, JsonSchemaSpec};

const BUILTIN_FOLDERS: &[&str] = &[
    "all", "inbox", "archive", "done", "snoozed", "sent", "drafts", "spam", "trash",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NaturalSearchInput {
    pub query: String,
    pub current_date: String,
    pub folder_names: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompiledMailSearch {
    #[serde(default)]
    pub from: Vec<String>,
    #[serde(default)]
    pub to: Vec<String>,
    #[serde(default)]
    pub subject: Vec<String>,
    #[serde(default)]
    pub after: Option<String>,
    #[serde(default)]
    pub before: Option<String>,
    #[serde(default)]
    pub in_folder: Option<String>,
    #[serde(default)]
    pub has_attachment: Option<bool>,
    #[serde(default)]
    pub is_unread: Option<bool>,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub fts_query: String,
}

impl CompiledMailSearch {
    pub fn render_pigeon_query(&self) -> String {
        let mut tokens = Vec::new();

        for sender in &self.from {
            push_operator(&mut tokens, "from", sender);
        }
        for recipient in &self.to {
            push_operator(&mut tokens, "to", recipient);
        }
        for subj in &self.subject {
            push_operator(&mut tokens, "subject", subj);
        }
        if let Some(after) = &self.after {
            tokens.push(format!("after:{after}"));
        }
        if let Some(before) = &self.before {
            tokens.push(format!("before:{before}"));
        }
        if let Some(folder) = &self.in_folder {
            push_operator(&mut tokens, "in", folder);
        }
        if self.has_attachment == Some(true) {
            tokens.push("has:attachment".to_owned());
        }
        match self.is_unread {
            Some(true) => tokens.push("is:unread".to_owned()),
            Some(false) => tokens.push("is:read".to_owned()),
            None => {}
        }
        for keyword in &self.keywords {
            let cleaned = sanitize_token_value(keyword);
            if cleaned.is_empty() {
                continue;
            }
            if needs_quoting(&cleaned) || cleaned.contains(':') {
                tokens.push(format!("\"{cleaned}\""));
            } else {
                tokens.push(cleaned);
            }
        }

        tokens.join(" ")
    }
}

pub fn natural_search_schema() -> JsonSchemaSpec {
    JsonSchemaSpec::new(
        "compiled_mail_search",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "from": { "type": "array", "items": { "type": "string" } },
                "to": { "type": "array", "items": { "type": "string" } },
                "subject": { "type": "array", "items": { "type": "string" } },
                "after": { "type": ["string", "null"] },
                "before": { "type": ["string", "null"] },
                "in_folder": { "type": ["string", "null"] },
                "has_attachment": { "type": ["boolean", "null"] },
                "is_unread": { "type": ["boolean", "null"] },
                "keywords": { "type": "array", "items": { "type": "string" } }
            },
            "required": [
                "from",
                "to",
                "subject",
                "after",
                "before",
                "in_folder",
                "has_attachment",
                "is_unread",
                "keywords"
            ]
        }),
    )
    .with_description("Structured mail search filters compiled from natural language")
}

pub fn build_natural_search_request(input: &NaturalSearchInput) -> Result<AiRequest, AiError> {
    let query = input.query.trim();
    if query.is_empty() {
        return Err(AiError::InvalidRequest(
            "natural language search query cannot be empty".to_owned(),
        ));
    }
    parse_iso_day(input.current_date.trim()).ok_or_else(|| {
        AiError::InvalidRequest(format!(
            "invalid current_date '{}': expected YYYY-MM-DD",
            input.current_date
        ))
    })?;

    let system_prompt = "Translate the user's natural-language mail search into structured search filters. Resolve relative dates against current_date using YYYY-MM-DD format. Only use in_folder if it matches a built-in folder (inbox, sent, drafts, archive, trash, spam, snoozed, all) or one of the provided folder names. Output valid JSON matching the schema.";

    let folders = if input.folder_names.is_empty() {
        "(none)".to_owned()
    } else {
        input.folder_names.join(", ")
    };

    let user_prompt = format!(
        "current_date: {}\navailable_folders: {}\nuser_query: {}",
        input.current_date.trim(),
        folders,
        query
    );

    Ok(AiRequest::new(
        AiCapability::NaturalLanguageSearch,
        vec![AiMessage::user(user_prompt)],
    )
    .with_system_prompt(system_prompt)
    .with_temperature(0.0)
    .with_response_schema(natural_search_schema()))
}

pub fn normalize_compiled_search(
    mut search: CompiledMailSearch,
    allowed_folders: &[String],
) -> CompiledMailSearch {
    search.from = clean_list(search.from);
    search.to = clean_list(search.to);
    search.subject = clean_list(search.subject);
    search.keywords = clean_list(search.keywords);
    search.after = search
        .after
        .as_deref()
        .and_then(|d| parse_iso_day(d.trim()))
        .map(|d| d.format("%Y-%m-%d").to_string());
    search.before = search
        .before
        .as_deref()
        .and_then(|d| parse_iso_day(d.trim()))
        .map(|d| d.format("%Y-%m-%d").to_string());
    search.in_folder = search
        .in_folder
        .as_deref()
        .and_then(|raw| canonicalize_folder(raw, allowed_folders));
    search.fts_query = search.render_pigeon_query();
    search
}

pub async fn compile_natural_search(
    runtime: &AiRuntime,
    input: &NaturalSearchInput,
) -> Result<CompiledMailSearch, AiError> {
    let request = build_natural_search_request(input)?;
    let response = runtime
        .complete_structured::<CompiledMailSearch>(&request)
        .await?;
    Ok(normalize_compiled_search(
        response.value,
        &input.folder_names,
    ))
}

fn canonicalize_folder(raw: &str, allowed_folders: &[String]) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if BUILTIN_FOLDERS.contains(&lower.as_str()) {
        return Some(lower);
    }
    allowed_folders
        .iter()
        .find(|known| known.trim().eq_ignore_ascii_case(trimmed))
        .map(|known| known.trim().to_owned())
}

fn parse_iso_day(value: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .ok()
        .filter(|day| (1000..=9999).contains(&day.year()))
}

fn clean_list(values: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for item in values {
        let cleaned = sanitize_token_value(&item);
        if !cleaned.is_empty() && !out.contains(&cleaned) {
            out.push(cleaned);
        }
    }
    out
}

fn sanitize_token_value(raw: &str) -> String {
    raw.trim().replace('"', "").trim().to_owned()
}

fn needs_quoting(value: &str) -> bool {
    value.chars().any(char::is_whitespace)
}

fn push_operator(tokens: &mut Vec<String>, name: &str, raw_value: &str) {
    let cleaned = sanitize_token_value(raw_value);
    if cleaned.is_empty() {
        return;
    }
    if needs_quoting(&cleaned) {
        tokens.push(format!("{name}:\"{cleaned}\""));
    } else {
        tokens.push(format!("{name}:{cleaned}"));
    }
}

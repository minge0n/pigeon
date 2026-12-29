use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::AiError;
use crate::runtime::AiRuntime;
use crate::settings::AiCapability;
use crate::types::{AiMessage, AiRequest, JsonSchemaSpec};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadBriefMessage {
    pub message_id: String,
    pub message_index: usize,
    pub sender: String,
    pub sent_at: String,
    pub body_plain: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadBriefInput {
    pub thread_subject: String,
    pub messages: Vec<ThreadBriefMessage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CitedBullet {
    pub text: String,
    #[serde(default)]
    pub message_ids: Vec<String>,
    #[serde(default)]
    pub message_indices: Vec<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadCatchUpBrief {
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub decisions: Vec<CitedBullet>,
    #[serde(default)]
    pub open_questions: Vec<CitedBullet>,
    #[serde(default)]
    pub action_items: Vec<CitedBullet>,
}

pub fn thread_brief_schema() -> JsonSchemaSpec {
    let bullet_schema = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "text": { "type": "string" },
            "message_ids": {
                "type": "array",
                "items": { "type": "string" }
            },
            "message_indices": {
                "type": "array",
                "items": { "type": "integer" }
            }
        },
        "required": ["text", "message_ids", "message_indices"]
    });

    JsonSchemaSpec::new(
        "thread_catch_up_brief",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "summary": { "type": "string" },
                "decisions": { "type": "array", "items": bullet_schema },
                "open_questions": { "type": "array", "items": bullet_schema },
                "action_items": { "type": "array", "items": bullet_schema }
            },
            "required": ["summary", "decisions", "open_questions", "action_items"]
        }),
    )
    .with_description("Structured email thread catch-up brief with verified message citations")
}

pub fn build_thread_brief_request(input: &ThreadBriefInput) -> Result<AiRequest, AiError> {
    if input.messages.is_empty() {
        return Err(AiError::InvalidRequest(
            "thread brief requires at least one message".to_owned(),
        ));
    }

    let system_prompt = "Summarize the email thread into a concise catch-up brief separated into decisions, open_questions, and action_items. Every bullet MUST cite only exact message_id and message_index values from the provided messages. Never invent citations. Output valid JSON matching the schema.";

    let mut prompt = format!(
        "Thread subject: {}\n\nMessages:\n",
        input.thread_subject.trim()
    );
    for msg in &input.messages {
        prompt.push_str(&format!(
            "---\nmessage_index: {}\nmessage_id: {}\nfrom: {}\nsent_at: {}\n{}\n",
            msg.message_index,
            msg.message_id,
            msg.sender.trim(),
            msg.sent_at.trim(),
            msg.body_plain
        ));
    }

    Ok(
        AiRequest::new(AiCapability::ThreadSummary, vec![AiMessage::user(prompt)])
            .with_system_prompt(system_prompt)
            .with_temperature(0.1)
            .with_response_schema(thread_brief_schema()),
    )
}

pub fn sanitize_thread_brief(
    brief: ThreadCatchUpBrief,
    messages: &[ThreadBriefMessage],
) -> ThreadCatchUpBrief {
    let id_to_index: HashMap<&str, usize> = messages
        .iter()
        .map(|m| (m.message_id.as_str(), m.message_index))
        .collect();
    let index_to_id: HashMap<usize, &str> = messages
        .iter()
        .map(|m| (m.message_index, m.message_id.as_str()))
        .collect();

    let clean_list = |bullets: Vec<CitedBullet>| -> Vec<CitedBullet> {
        bullets
            .into_iter()
            .filter_map(|bullet| sanitize_bullet(bullet, &id_to_index, &index_to_id))
            .collect()
    };

    ThreadCatchUpBrief {
        summary: brief.summary.trim().to_owned(),
        decisions: clean_list(brief.decisions),
        open_questions: clean_list(brief.open_questions),
        action_items: clean_list(brief.action_items),
    }
}

pub async fn summarize_thread(
    runtime: &AiRuntime,
    input: &ThreadBriefInput,
) -> Result<ThreadCatchUpBrief, AiError> {
    let request = build_thread_brief_request(input)?;
    let response = runtime
        .complete_structured::<ThreadCatchUpBrief>(&request)
        .await?;
    Ok(sanitize_thread_brief(response.value, &input.messages))
}

fn sanitize_bullet(
    bullet: CitedBullet,
    id_to_index: &HashMap<&str, usize>,
    index_to_id: &HashMap<usize, &str>,
) -> Option<CitedBullet> {
    let text = bullet.text.trim();
    if text.is_empty() {
        return None;
    }

    let mut valid_ids: Vec<String> = Vec::new();
    let mut valid_indices: Vec<usize> = Vec::new();

    for raw_id in bullet.message_ids {
        let trimmed = raw_id.trim();
        if let Some(&idx) = id_to_index.get(trimmed) {
            push_unique_string(&mut valid_ids, trimmed);
            push_unique_usize(&mut valid_indices, idx);
        }
    }

    for idx in bullet.message_indices {
        if let Some(&id) = index_to_id.get(&idx) {
            push_unique_string(&mut valid_ids, id);
            push_unique_usize(&mut valid_indices, idx);
        }
    }

    Some(CitedBullet {
        text: text.to_owned(),
        message_ids: valid_ids,
        message_indices: valid_indices,
    })
}

fn push_unique_string(target: &mut Vec<String>, candidate: &str) {
    if !target.iter().any(|existing| existing == candidate) {
        target.push(candidate.to_owned());
    }
}

fn push_unique_usize(target: &mut Vec<usize>, candidate: usize) {
    if !target.contains(&candidate) {
        target.push(candidate);
    }
}

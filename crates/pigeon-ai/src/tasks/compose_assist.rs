use serde::{Deserialize, Serialize};
use serde_json::json;
use unicode_normalization::UnicodeNormalization;

use crate::error::AiError;
use crate::runtime::AiRuntime;
use crate::settings::AiCapability;
use crate::types::{AiMessage, AiRequest, AiStream, JsonSchemaSpec};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreeCalendarSlot {
    pub start_rfc3339: String,
    pub end_rfc3339: String,
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftReplyInput {
    pub original_subject: String,
    pub original_sender: String,
    pub original_body: String,
    pub user_intent: String,
    #[serde(default)]
    pub sent_style_samples: Vec<String>,
    #[serde(default)]
    pub free_calendar_slots: Vec<FreeCalendarSlot>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposeDraft {
    #[serde(default)]
    pub subject: Option<String>,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RewriteTransform {
    Shorten,
    FixGrammar,
    Formalize,
    Casualize,
    Translate { target_language: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewriteSelectionInput {
    pub selection: String,
    #[serde(default)]
    pub surrounding_context: Option<String>,
    pub transform: RewriteTransform,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewrittenText {
    pub text: String,
}

pub fn normalize_nfc(text: &str) -> String {
    text.nfc().collect()
}

pub fn compose_draft_schema() -> JsonSchemaSpec {
    JsonSchemaSpec::new(
        "compose_draft",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "subject": { "type": ["string", "null"] },
                "body": { "type": "string" }
            },
            "required": ["subject", "body"]
        }),
    )
    .with_description("Draft email reply with optional subject and plain-text body")
}

pub fn build_draft_reply_request(input: &DraftReplyInput) -> Result<AiRequest, AiError> {
    if input.user_intent.trim().is_empty() {
        return Err(AiError::InvalidRequest(
            "draft reply requires a non-empty user_intent".to_owned(),
        ));
    }

    let system_prompt = "Draft a clear, natural email reply following the user's intent. Match the tone and writing style of any provided Sent samples without copying unrelated facts. Only suggest meeting times from the provided free calendar slots when scheduling is relevant. Output valid JSON matching the schema.";

    let mut prompt = format!(
        "Original subject: {}\nOriginal sender: {}\n\nOriginal message:\n{}\n\nUser intent:\n{}",
        input.original_subject.trim(),
        input.original_sender.trim(),
        input.original_body,
        input.user_intent.trim()
    );

    if !input.sent_style_samples.is_empty() {
        prompt.push_str("\n\nUser writing style samples (from Sent):");
        for (idx, sample) in input.sent_style_samples.iter().enumerate() {
            prompt.push_str(&format!("\n[Sample {}]\n{}", idx + 1, sample.trim()));
        }
    }

    if !input.free_calendar_slots.is_empty() {
        prompt.push_str("\n\nAvailable calendar slots:");
        for slot in &input.free_calendar_slots {
            match slot
                .label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(label) => prompt.push_str(&format!(
                    "\n- {} to {} ({})",
                    slot.start_rfc3339, slot.end_rfc3339, label
                )),
                None => prompt.push_str(&format!(
                    "\n- {} to {}",
                    slot.start_rfc3339, slot.end_rfc3339
                )),
            }
        }
    }

    Ok(
        AiRequest::new(AiCapability::ComposeAssist, vec![AiMessage::user(prompt)])
            .with_system_prompt(system_prompt)
            .with_temperature(0.4)
            .with_response_schema(compose_draft_schema()),
    )
}

pub async fn draft_reply(
    runtime: &AiRuntime,
    input: &DraftReplyInput,
) -> Result<ComposeDraft, AiError> {
    let request = build_draft_reply_request(input)?;
    let response = runtime
        .complete_structured::<ComposeDraft>(&request)
        .await?;
    Ok(ComposeDraft {
        subject: response
            .value
            .subject
            .map(|s| normalize_nfc(s.trim()))
            .filter(|s| !s.is_empty()),
        body: normalize_nfc(response.value.body.trim()),
    })
}

pub async fn stream_draft_reply(
    runtime: &AiRuntime,
    input: &DraftReplyInput,
) -> Result<AiStream, AiError> {
    let mut request = build_draft_reply_request(input)?;
    request.response_schema = None;
    request.system_prompt = Some(
        "Draft a clear, natural email reply body following the user's intent. Return only the reply body text with no preamble or quotes."
            .to_owned(),
    );
    runtime.stream(&request).await
}

pub fn build_rewrite_selection_request(
    input: &RewriteSelectionInput,
) -> Result<AiRequest, AiError> {
    if input.selection.trim().is_empty() {
        return Err(AiError::InvalidRequest(
            "rewrite selection cannot be empty".to_owned(),
        ));
    }

    let instruction = match &input.transform {
        RewriteTransform::Shorten => "Make the selected text more concise while preserving its meaning.".to_owned(),
        RewriteTransform::FixGrammar => {
            "Fix grammar, spelling, and punctuation in the selected text without changing its tone or meaning."
                .to_owned()
        }
        RewriteTransform::Formalize => {
            "Rewrite the selected text in a polite, professional, formal tone.".to_owned()
        }
        RewriteTransform::Casualize => {
            "Rewrite the selected text in a warm, natural, casual tone.".to_owned()
        }
        RewriteTransform::Translate { target_language } => {
            let lang = target_language.trim();
            if lang.is_empty() {
                return Err(AiError::InvalidRequest(
                    "translate transform requires a non-empty target_language".to_owned(),
                ));
            }
            format!("Translate the selected text naturally into {lang}.")
        }
    };

    let system_prompt = "Rewrite only the selected text according to the instruction. Return only the rewritten text with no quotes, markdown fences, or commentary.";

    let mut prompt = format!("Instruction: {instruction}\n");
    if let Some(ctx) = input
        .surrounding_context
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        prompt.push_str(&format!("\nSurrounding context:\n{ctx}\n"));
    }
    prompt.push_str(&format!("\nSelected text:\n{}", input.selection));

    Ok(
        AiRequest::new(AiCapability::ComposeAssist, vec![AiMessage::user(prompt)])
            .with_system_prompt(system_prompt)
            .with_temperature(0.3),
    )
}

pub async fn rewrite_selection(
    runtime: &AiRuntime,
    input: &RewriteSelectionInput,
) -> Result<RewrittenText, AiError> {
    let request = build_rewrite_selection_request(input)?;
    let response = runtime.complete(&request).await?;
    Ok(RewrittenText {
        text: normalize_nfc(response.text.trim()),
    })
}

pub async fn stream_rewrite_selection(
    runtime: &AiRuntime,
    input: &RewriteSelectionInput,
) -> Result<AiStream, AiError> {
    let request = build_rewrite_selection_request(input)?;
    runtime.stream(&request).await
}

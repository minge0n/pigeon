use serde::de::DeserializeOwned;

use crate::error::AiError;

pub fn parse_structured_json<T: DeserializeOwned>(raw: &str) -> Result<T, AiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AiError::StructuredOutputInvalid {
            detail: "empty response body".to_owned(),
            raw_output: raw.to_owned(),
        });
    }

    let candidate = strip_markdown_fence(trimmed);
    serde_json::from_str::<T>(candidate).map_err(|err| AiError::StructuredOutputInvalid {
        detail: err.to_string(),
        raw_output: raw.to_owned(),
    })
}

fn strip_markdown_fence(input: &str) -> &str {
    let Some(after_open) = input.strip_prefix("```") else {
        return input;
    };
    let Some(newline_idx) = after_open.find('\n') else {
        return input;
    };
    let body = &after_open[newline_idx + 1..];
    match body.trim_end().strip_suffix("```") {
        Some(inner) => inner.trim(),
        None => input,
    }
}

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::model::{AccountId, EmailAddress, ThreadId, normalize_message_id, normalize_subject};

pub const JWZ_SUBJECT_FALLBACK_MIN_CHARS: usize = 12;
pub const JWZ_SUBJECT_FALLBACK_WINDOW_DAYS: i64 = 14;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JwzMessageInput {
    pub rfc_message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub subject: String,
    pub from: Vec<EmailAddress>,
    pub to: Vec<EmailAddress>,
    pub cc: Vec<EmailAddress>,
    pub sent_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubjectThreadCandidate {
    pub thread_id: ThreadId,
    pub normalized_subject: String,
    pub participants: BTreeSet<String>,
    pub last_message_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JwzResolution {
    pub canonical_thread_id: ThreadId,
    pub merged_thread_ids: Vec<ThreadId>,
    pub reference_ids_to_index: Vec<String>,
    pub is_new_thread: bool,
}

fn is_bare_addr_spec(token: &str) -> bool {
    let Some((local, domain)) = token.split_once('@') else {
        return false;
    };
    !local.is_empty() && !domain.is_empty() && !domain.contains('@')
}

pub fn normalize_message_id_tokens(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    if raw.contains('<') && raw.contains('>') {
        let mut cursor = raw;
        while let Some(open) = cursor.find('<') {
            let after_open = &cursor[open + 1..];
            let Some(close) = after_open.find('>') else {
                break;
            };
            let raw_candidate = &after_open[..close];
            let candidate = match raw_candidate.rfind('<') {
                Some(nested) => &raw_candidate[nested + 1..],
                None => raw_candidate,
            };
            if let Some(norm) = normalize_message_id(candidate)
                && seen.insert(norm.clone())
            {
                out.push(norm);
            }
            cursor = &after_open[close + 1..];
        }
        return out;
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return out;
    }

    if !trimmed.chars().any(char::is_whitespace) {
        if let Some(norm) = normalize_message_id(trimmed) {
            out.push(norm);
        }
        return out;
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if !tokens.iter().all(|tok| is_bare_addr_spec(tok)) {
        return out;
    }

    for token in tokens {
        if let Some(norm) = normalize_message_id(token)
            && seen.insert(norm.clone())
        {
            out.push(norm);
        }
    }
    out
}

pub fn extract_ancestor_references(
    in_reply_to: Option<&str>,
    references: &[String],
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    for raw in references {
        for norm in normalize_message_id_tokens(raw) {
            if seen.insert(norm.clone()) {
                out.push(norm);
            }
        }
    }

    if let Some(reply) = in_reply_to {
        for norm in normalize_message_id_tokens(reply) {
            if seen.insert(norm.clone()) {
                out.push(norm);
            }
        }
    }

    out
}

pub fn extract_normalized_references(
    rfc_message_id: Option<&str>,
    in_reply_to: Option<&str>,
    references: &[String],
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    if let Some(mid) = rfc_message_id {
        for norm in normalize_message_id_tokens(mid) {
            if seen.insert(norm.clone()) {
                out.push(norm);
            }
        }
    }

    if let Some(reply) = in_reply_to {
        for norm in normalize_message_id_tokens(reply) {
            if seen.insert(norm.clone()) {
                out.push(norm);
            }
        }
    }

    for raw in references {
        for norm in normalize_message_id_tokens(raw) {
            if seen.insert(norm.clone()) {
                out.push(norm);
            }
        }
    }

    out
}

pub fn extract_participant_emails(
    from: &[EmailAddress],
    to: &[EmailAddress],
    cc: &[EmailAddress],
) -> BTreeSet<String> {
    from.iter()
        .chain(to)
        .chain(cc)
        .map(EmailAddress::normalized_email)
        .filter(|email| !email.is_empty())
        .collect()
}

pub fn is_subject_fallback_eligible(input: &JwzMessageInput) -> bool {
    if !extract_ancestor_references(input.in_reply_to.as_deref(), &input.references).is_empty() {
        return false;
    }
    normalize_subject(&input.subject).chars().count() >= JWZ_SUBJECT_FALLBACK_MIN_CHARS
}

pub fn deterministic_thread_id(account_id: AccountId, anchor: &str) -> ThreadId {
    let normalized_anchor =
        normalize_message_id(anchor).unwrap_or_else(|| anchor.trim().to_ascii_lowercase());
    let mut hasher = Sha256::new();
    hasher.update(b"gpui-mail:jwz-thread:v1:");
    hasher.update(account_id.as_uuid().as_bytes());
    hasher.update(b":");
    hasher.update(normalized_anchor.as_bytes());
    let digest = hasher.finalize();

    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    ThreadId::from_uuid(Uuid::from_bytes(bytes))
}

pub fn thread_anchor_key(input: &JwzMessageInput, fallback_fingerprint: &str) -> String {
    let ancestors = extract_ancestor_references(input.in_reply_to.as_deref(), &input.references);
    if let Some(root) = ancestors.first() {
        return root.clone();
    }
    if let Some(mid) = input
        .rfc_message_id
        .as_deref()
        .and_then(|raw| normalize_message_id_tokens(raw).into_iter().next())
    {
        return mid;
    }
    fallback_fingerprint.to_string()
}

pub fn resolve_jwz_thread(
    input: &JwzMessageInput,
    existing_ref_threads: &BTreeMap<String, ThreadId>,
    subject_candidates: &[SubjectThreadCandidate],
    new_thread_id: impl FnOnce() -> ThreadId,
) -> JwzResolution {
    let reference_ids_to_index = extract_normalized_references(
        input.rfc_message_id.as_deref(),
        input.in_reply_to.as_deref(),
        &input.references,
    );

    let mut matched: BTreeSet<ThreadId> = BTreeSet::new();
    for ref_id in &reference_ids_to_index {
        if let Some(&tid) = existing_ref_threads.get(ref_id) {
            matched.insert(tid);
        }
    }

    if let Some(&canonical_thread_id) = matched.iter().next() {
        let merged_thread_ids: Vec<ThreadId> = matched
            .into_iter()
            .filter(|&tid| tid != canonical_thread_id)
            .collect();
        return JwzResolution {
            canonical_thread_id,
            merged_thread_ids,
            reference_ids_to_index,
            is_new_thread: false,
        };
    }

    if is_subject_fallback_eligible(input) {
        let target_subject = normalize_subject(&input.subject);
        let participants = extract_participant_emails(&input.from, &input.to, &input.cc);
        let max_delta = Duration::days(JWZ_SUBJECT_FALLBACK_WINDOW_DAYS);

        let best = subject_candidates
            .iter()
            .filter(|cand| cand.normalized_subject == target_subject)
            .filter(|cand| !participants.is_disjoint(&cand.participants))
            .filter_map(|cand| {
                let delta = (cand.last_message_at - input.sent_at).abs();
                (delta <= max_delta).then_some((delta, cand.thread_id))
            })
            .min_by_key(|(delta, tid)| (*delta, *tid));

        if let Some((_, canonical_thread_id)) = best {
            return JwzResolution {
                canonical_thread_id,
                merged_thread_ids: Vec::new(),
                reference_ids_to_index,
                is_new_thread: false,
            };
        }
    }

    JwzResolution {
        canonical_thread_id: new_thread_id(),
        merged_thread_ids: Vec::new(),
        reference_ids_to_index,
        is_new_thread: true,
    }
}

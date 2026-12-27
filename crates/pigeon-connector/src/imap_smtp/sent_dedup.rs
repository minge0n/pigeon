use std::time::Duration;

use pigeon_core::model::{AutoSaveSentBehavior, normalize_message_id};
use tokio::time::Instant;

pub const PRE_SEEDED_AUTO_SAVE_HOSTS: &[&str] = &[
    "smtp.gmail.com",
    "smtp.office365.com",
    "smtp-mail.outlook.com",
    "smtp.fastmail.com",
    "smtp.mail.me.com",
    "smtp.mail.yahoo.com",
];

pub fn pre_seeded_auto_save_behavior(smtp_host: &str) -> AutoSaveSentBehavior {
    let lower = smtp_host.trim().to_ascii_lowercase();
    if PRE_SEEDED_AUTO_SAVE_HOSTS.iter().any(|&h| h == lower) {
        AutoSaveSentBehavior::KnownAutoSaves
    } else {
        AutoSaveSentBehavior::Unknown
    }
}

#[derive(Debug, Clone)]
pub struct TrackedClientSentAppend {
    pub rfc_message_id: String,
    pub appended_uid: u32,
    pub appended_at: Instant,
}

#[derive(Debug, Clone)]
pub struct SentDedupTracker {
    behavior: AutoSaveSentBehavior,
    consecutive_probe_misses: u8,
    self_heal_window: Duration,
    recent_appends: Vec<TrackedClientSentAppend>,
}

impl SentDedupTracker {
    pub fn for_smtp_host(smtp_host: &str, self_heal_window: Duration) -> Self {
        Self {
            behavior: pre_seeded_auto_save_behavior(smtp_host),
            consecutive_probe_misses: 0,
            self_heal_window,
            recent_appends: Vec::new(),
        }
    }

    pub fn with_behavior(behavior: AutoSaveSentBehavior, self_heal_window: Duration) -> Self {
        Self {
            behavior,
            consecutive_probe_misses: 0,
            self_heal_window,
            recent_appends: Vec::new(),
        }
    }

    pub fn behavior(&self) -> AutoSaveSentBehavior {
        self.behavior
    }

    pub fn record_probe_found(&mut self) {
        self.behavior = AutoSaveSentBehavior::KnownAutoSaves;
        self.consecutive_probe_misses = 0;
    }

    pub fn record_probe_missed(&mut self) {
        self.consecutive_probe_misses = self.consecutive_probe_misses.saturating_add(1);
        if self.consecutive_probe_misses >= 2 {
            self.behavior = AutoSaveSentBehavior::KnownRequiresAppend;
        }
    }

    pub fn record_client_append(&mut self, rfc_message_id: &str, appended_uid: u32, now: Instant) {
        let norm = normalize_message_id(rfc_message_id)
            .unwrap_or_else(|| rfc_message_id.trim().to_ascii_lowercase());
        self.recent_appends.push(TrackedClientSentAppend {
            rfc_message_id: norm,
            appended_uid,
            appended_at: now,
        });
    }

    pub fn active_tracked_message_ids(&mut self, now: Instant) -> Vec<String> {
        let window = self.self_heal_window;
        self.recent_appends
            .retain(|entry| now.saturating_duration_since(entry.appended_at) <= window);
        self.recent_appends
            .iter()
            .map(|e| e.rfc_message_id.clone())
            .collect()
    }

    pub fn evaluate_self_healing_duplicates(
        &mut self,
        sent_matches: &[(String, Vec<u32>)],
        now: Instant,
    ) -> Vec<u32> {
        let window = self.self_heal_window;
        self.recent_appends
            .retain(|entry| now.saturating_duration_since(entry.appended_at) <= window);

        let mut to_expunge = Vec::new();
        let mut healed_ids = Vec::new();

        for (raw_mid, uids) in sent_matches {
            if uids.len() < 2 {
                continue;
            }
            let norm = normalize_message_id(raw_mid)
                .unwrap_or_else(|| raw_mid.trim().to_ascii_lowercase());
            for entry in &self.recent_appends {
                if entry.rfc_message_id == norm && uids.contains(&entry.appended_uid) {
                    to_expunge.push(entry.appended_uid);
                    healed_ids.push(norm.clone());
                }
            }
        }

        if !to_expunge.is_empty() {
            self.behavior = AutoSaveSentBehavior::KnownAutoSaves;
            self.consecutive_probe_misses = 0;
            self.recent_appends
                .retain(|entry| !healed_ids.contains(&entry.rfc_message_id));
        }

        to_expunge.sort_unstable();
        to_expunge.dedup();
        to_expunge
    }
}

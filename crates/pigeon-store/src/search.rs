use chrono::{Datelike, Local, NaiveDate, NaiveTime, TimeDelta, TimeZone};
use pigeon_core::model::{
    AccountId, CollectionId, EmailAddress, SystemRole, ThreadId, ThreadSummary,
};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Transaction, params, params_from_iter};
use unicode_normalization::UnicodeNormalization;

use crate::codec::{THREAD_SELECT_COLUMNS, parse_id, parse_json, row_to_thread_summary};
use crate::error::StoreResult;
use crate::mail_queries::{FolderScope, MAIL_ENABLED_ACCOUNT_PREDICATE, folder_condition};
use crate::writer::PimStore;

/// Each term adds two index lookups, so a pasted paragraph is cut here.
const MAX_TEXT_TERMS: usize = 32;

const RARE_MATCHES: usize = 2_000;

const WORD_COLUMNS: &str = "{subject participants_flat plain_search_text attachment_names}";
const PAIR_COLUMNS: &str = "{subject_pairs other_pairs}";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchOrder {
    #[default]
    Newest,
    /// By bm25. A search without text has nothing to rank and stays newest first.
    Relevance,
}

/// A folder of an `in:` operator that no other field stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchFolder {
    Sent,
    Drafts,
    Spam,
    Trash,
    Named(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedSearchQuery {
    pub account_id: Option<AccountId>,
    pub from: Vec<String>,
    pub to: Vec<String>,
    pub subject: Vec<String>,
    /// The entries of `subject` that match as whole words only.
    pub quoted_subject: Vec<String>,
    /// Mail sent before this day starts, in local time.
    pub before: Option<NaiveDate>,
    /// Mail sent on this day or later, in local time.
    pub after: Option<NaiveDate>,
    pub folders: Vec<SearchFolder>,
    /// Whether the user asked for mail in Trash too, with `in:trash` or `in:all`.
    pub includes_trash: bool,
    pub has_attachment: Option<bool>,
    pub has_invite: Option<bool>,
    pub is_unread: Option<bool>,
    pub is_active: Option<bool>,
    pub is_done: Option<bool>,
    pub is_starred: Option<bool>,
    pub is_pinned: Option<bool>,
    pub is_snoozed: Option<bool>,
    pub free_text_terms: Vec<String>,
    /// The entries of `free_text_terms` that match as whole words only.
    pub quoted_text_terms: Vec<String>,
    pub order: SearchOrder,
}

impl ParsedSearchQuery {
    /// Whether `name:value` is an operator. Any other token is text to look for.
    fn apply_operator(&mut self, name: &str, raw_value: &str) -> bool {
        let value = unquote(raw_value);
        let keyword = value.to_ascii_lowercase();
        match name.to_ascii_lowercase().as_str() {
            "from" | "to" | "subject" | "before" | "after" | "in" | "has" | "is"
                if value.is_empty() => {}
            "from" => self.from.push(keyword),
            "to" => self.to.push(keyword),
            "subject" => push_term(raw_value, &mut self.subject, &mut self.quoted_subject),
            "before" => match parse_day(value) {
                Some(day) => self.before = Some(self.before.map_or(day, |known| known.min(day))),
                None => return false,
            },
            "after" => match parse_day(value) {
                Some(day) => self.after = Some(self.after.map_or(day, |known| known.max(day))),
                None => return false,
            },
            "in" => match keyword.as_str() {
                "all" => self.includes_trash = true,
                "inbox" => self.is_active = Some(true),
                "archive" | "done" => self.is_done = Some(true),
                "snoozed" => self.is_snoozed = Some(true),
                "sent" => self.folders.push(SearchFolder::Sent),
                "drafts" => self.folders.push(SearchFolder::Drafts),
                "spam" => self.folders.push(SearchFolder::Spam),
                "trash" => {
                    self.folders.push(SearchFolder::Trash);
                    self.includes_trash = true;
                }
                _ => self.folders.push(SearchFolder::Named(value.to_string())),
            },
            "has" => match keyword.as_str() {
                "attachment" | "attachments" => self.has_attachment = Some(true),
                "invite" | "invites" | "calendar" => self.has_invite = Some(true),
                _ => return false,
            },
            "is" => match keyword.as_str() {
                "unread" => self.is_unread = Some(true),
                "read" => self.is_unread = Some(false),
                "active" | "inbox" => self.is_active = Some(true),
                "done" | "archived" => self.is_done = Some(true),
                "starred" | "star" => self.is_starred = Some(true),
                "pinned" | "pin" => self.is_pinned = Some(true),
                "snoozed" => self.is_snoozed = Some(true),
                _ => return false,
            },
            _ => return false,
        }
        true
    }

    fn text_matches(&self) -> Vec<TextMatch> {
        let subjects = self.subject.iter().map(|text| {
            let is_quoted = self.quoted_subject.contains(text);
            TextMatch::new(text, is_quoted, TextScope::Subject)
        });
        let anywhere = self.free_text_terms.iter().map(|text| {
            let is_quoted = self.quoted_text_terms.contains(text);
            TextMatch::new(text, is_quoted, TextScope::Anywhere)
        });
        subjects
            .chain(anywhere)
            .flatten()
            .take(MAX_TEXT_TERMS)
            .collect()
    }
}

pub fn parse_search_query(input: &str) -> ParsedSearchQuery {
    let mut query = ParsedSearchQuery::default();
    for token in tokenize_search_input(input) {
        let is_operator = !token.starts_with('"')
            && token
                .split_once(':')
                .is_some_and(|(name, value)| query.apply_operator(name, value));
        if !is_operator {
            push_term(
                &token,
                &mut query.free_text_terms,
                &mut query.quoted_text_terms,
            );
        }
    }
    query
}

fn tokenize_search_input(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for ch in input.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn push_term(token: &str, terms: &mut Vec<String>, quoted_terms: &mut Vec<String>) {
    let text = unquote(token);
    if text.is_empty() {
        return;
    }
    if is_quoted(token) {
        quoted_terms.push(text.to_string());
        terms.push(text.to_string());
    } else {
        terms.push(without_prefix_star(text).to_string());
    }
}

fn unquote(token: &str) -> &str {
    token.trim().trim_matches('"').trim()
}

/// A quotation that is still open is still being typed, so its last word may be incomplete.
fn is_quoted(token: &str) -> bool {
    token.len() > 1 && token.starts_with('"') && token.ends_with('"')
}

/// `archit*` asks for what every unquoted term already does.
fn without_prefix_star(text: &str) -> &str {
    let stem = text.trim_end_matches('*');
    if stem.is_empty() { text } else { stem }
}

fn parse_day(value: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .ok()
        .filter(|day| (1000..=9999).contains(&day.year()))
}

fn day_start_ms(day: NaiveDate) -> i64 {
    let midnight = day.and_time(NaiveTime::MIN);
    // A clock that moves forward at midnight has no 00:00 on that day.
    let first_hour = midnight + TimeDelta::hours(1);
    [midnight, first_hour]
        .iter()
        .find_map(|start| Local.from_local_datetime(start).earliest())
        .map_or_else(
            || midnight.and_utc().timestamp_millis(),
            |start| start.timestamp_millis(),
        )
}

#[derive(Debug, Clone, Copy)]
enum TextScope {
    Anywhere,
    Subject,
}

/// The FTS5 queries of one term. A message matches when either finds it.
struct TextMatch {
    words: String,
    stems: Option<String>,
}

impl TextMatch {
    /// `None` when the text has no letter or digit, which no index holds.
    fn new(text: &str, is_quoted: bool, scope: TextScope) -> Option<Self> {
        if !text.contains(char::is_alphanumeric) {
            return None;
        }
        let text: String = text.nfc().collect();
        let (word_columns, pair_columns) = match scope {
            TextScope::Anywhere => (WORD_COLUMNS, PAIR_COLUMNS),
            TextScope::Subject => ("subject", "subject_pairs"),
        };
        if is_quoted {
            return Some(Self {
                words: format!("{word_columns} : {}", fts_string(&text)),
                stems: None,
            });
        }

        let ends_in_word = text.ends_with(char::is_alphanumeric);
        if !text.contains(is_written_without_word_breaks) {
            let phrase = fts_string(&text);
            let prefix_star = if ends_in_word { " *" } else { "" };
            return Some(Self {
                words: format!("{word_columns} : {phrase}{prefix_star}"),
                stems: Some(match scope {
                    TextScope::Anywhere => phrase,
                    TextScope::Subject => format!("subject : {phrase}"),
                }),
            });
        }

        let mut runs = alphanumeric_runs(&text).peekable();
        let mut parts = Vec::new();
        while let Some(run) = runs.next() {
            parts.push(if run.contains(is_written_without_word_breaks) {
                format!("{pair_columns} : {}", pair_phrase(run))
            } else {
                let is_last = runs.peek().is_none();
                let prefix_star = if is_last && ends_in_word { " *" } else { "" };
                format!("{word_columns} : {}{prefix_star}", fts_string(run))
            });
        }
        Some(Self {
            words: parts.join(" AND "),
            stems: None,
        })
    }
}

/// Quotes text for FTS5, which has no syntax inside a string but ends its query at a NUL.
fn fts_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\0', " ").replace('"', "\"\""))
}

fn alphanumeric_runs(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|run| !run.is_empty())
}

/// Hangul joins particles to nouns, and Han and kana have no spaces, so the tokenizer gives one
/// token for text that holds several words.
fn is_written_without_word_breaks(c: char) -> bool {
    matches!(c,
        '\u{1100}'..='\u{11FF}'     // Hangul Jamo
        | '\u{3040}'..='\u{30FF}'   // Hiragana and Katakana
        | '\u{3130}'..='\u{318F}'   // Hangul Compatibility Jamo
        | '\u{31F0}'..='\u{31FF}'   // Katakana Phonetic Extensions
        | '\u{3400}'..='\u{4DBF}'   // CJK Extension A
        | '\u{4E00}'..='\u{9FFF}'   // CJK Unified Ideographs
        | '\u{AC00}'..='\u{D7FF}'   // Hangul Syllables and Jamo Extended-B
        | '\u{F900}'..='\u{FAFF}'   // CJK Compatibility Ideographs
        | '\u{20000}'..='\u{3FFFF}' // CJK Extensions B and later
    )
}

/// `회의록을` becomes `회의 의록 록을 을`. The single character that ends each word keeps the pairs
/// of two words from forming a phrase.
fn character_pairs(text: &str) -> String {
    let mut pairs = String::new();
    for run in alphanumeric_runs(text).filter(|run| run.contains(is_written_without_word_breaks)) {
        let mut chars = run.chars().peekable();
        while let Some(first) = chars.next() {
            pairs.push(first);
            pairs.extend(chars.peek());
            pairs.push(' ');
        }
    }
    pairs
}

fn pair_phrase(run: &str) -> String {
    let chars: Vec<char> = run.chars().collect();
    if let [only] = chars[..] {
        return format!("\"{only}\" *");
    }
    let pairs: Vec<String> = chars.windows(2).map(String::from_iter).collect();
    format!("\"{}\"", pairs.join(" "))
}

/// Writes a stored message to both search indexes, in place of what they held for it.
pub(crate) fn index_message_tx(tx: &Transaction<'_>, rowid: i64) -> StoreResult<()> {
    let stored = tx
        .prepare_cached(
            "SELECT m.subject, m.from_addr_json, m.to_addrs_json, m.cc_addrs_json,
                    m.plain_search_text,
                    (SELECT group_concat(filename, ' ') FROM attachments WHERE message_id = m.id)
             FROM messages m WHERE m.rowid = ?1",
        )?
        .query_row([rowid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                [r.get::<_, String>(1)?, r.get(2)?, r.get(3)?],
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })
        .optional()?;
    let Some((subject, address_lists, body, attachment_names)) = stored else {
        return Ok(());
    };

    let mut participants = Vec::new();
    for addresses in &address_lists {
        for address in parse_json::<Vec<EmailAddress>>(addresses)? {
            participants.extend(address.name);
            participants.push(address.email);
        }
    }
    let subject: String = subject.nfc().collect();
    let participants: String = participants.join(" ").nfc().collect();
    let body: String = body.nfc().collect();
    let attachment_names: String = attachment_names.unwrap_or_default().nfc().collect();
    let other_pairs = [&participants, &body, &attachment_names]
        .map(|text| character_pairs(text))
        .concat();

    tx.prepare_cached("DELETE FROM messages_fts WHERE rowid = ?1")?
        .execute([rowid])?;
    tx.prepare_cached(
        "INSERT INTO messages_fts
             (rowid, subject, participants_flat, plain_search_text, attachment_names)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        rowid,
        subject,
        participants,
        body,
        attachment_names
    ])?;
    tx.prepare_cached("DELETE FROM message_words_fts WHERE rowid = ?1")?
        .execute([rowid])?;
    tx.prepare_cached(
        "INSERT INTO message_words_fts
             (rowid, subject, participants_flat, plain_search_text, attachment_names,
              subject_pairs, other_pairs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .execute(params![
        rowid,
        subject,
        participants,
        body,
        attachment_names,
        character_pairs(&subject),
        other_pairs,
    ])?;
    Ok(())
}

/// Stored messages that `message_words_fts` does not hold yet, the newest last.
pub(crate) fn unindexed_messages(conn: &Connection) -> StoreResult<Vec<i64>> {
    let rowids = conn
        .prepare(
            "SELECT rowid FROM messages
             WHERE rowid NOT IN (SELECT rowid FROM message_words_fts)
             ORDER BY rowid ASC",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(rowids)
}

/// The condition for `in:<name>`, which finds a folder by its name or its path on the server.
fn named_folder_condition(
    conn: &Connection,
    name: &str,
    bind: &mut impl FnMut(Value) -> String,
) -> StoreResult<String> {
    let comparable = |name: &str| name.nfc().collect::<String>().to_lowercase();
    let wanted = comparable(name);
    let folders: Vec<(String, String, String)> = conn
        .prepare("SELECT id, display_name, remote_id FROM collections")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;

    let mut conditions = Vec::new();
    for (id, display_name, remote_id) in folders {
        if comparable(&display_name) == wanted || comparable(&remote_id) == wanted {
            let id: CollectionId = parse_id(id)?;
            conditions.push(folder_condition(FolderScope::Collection(id), bind));
        }
    }
    if conditions.is_empty() {
        return Ok("0".to_string());
    }
    Ok(format!("({})", conditions.join(" OR ")))
}

/// Whether so few messages match that looking up each of them is faster than going through the
/// threads from the newest until enough match.
fn is_rare_match(conn: &Connection, index: &str, expression: &str) -> StoreResult<bool> {
    let sql = format!("SELECT 1 FROM {index} WHERE {index} MATCH ?1 LIMIT 1 OFFSET {RARE_MATCHES}");
    let has_more = conn.prepare_cached(&sql)?.exists([expression])?;
    Ok(!has_more)
}

fn like_pattern(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

fn thread_conditions(
    conn: &Connection,
    query: &ParsedSearchQuery,
    bind: &mut impl FnMut(Value) -> String,
) -> StoreResult<Vec<String>> {
    let mut conditions: Vec<String> = vec![MAIL_ENABLED_ACCOUNT_PREDICATE.to_string()];
    if let Some(account_id) = query.account_id {
        let account_id = bind(Value::Text(account_id.to_string()));
        conditions.push(format!("account_id = {account_id}"));
    }
    for (column, wanted) in [
        ("has_attachments", query.has_attachment),
        ("has_calendar_invite", query.has_invite),
        ("unread_count > 0", query.is_unread),
        ("is_starred", query.is_starred),
        ("is_pinned", query.is_pinned),
    ] {
        if let Some(wanted) = wanted {
            conditions.push(format!("({column}) = {}", i64::from(wanted)));
        }
    }
    for (condition, wanted) in [
        ("in_inbox = 1 AND snoozed_until_ms IS NULL", query.is_active),
        ("is_done_archived = 1", query.is_done),
        ("snoozed_until_ms IS NOT NULL", query.is_snoozed),
    ] {
        if wanted == Some(true) {
            conditions.push(condition.to_string());
        }
    }
    for folder in &query.folders {
        conditions.push(match folder {
            SearchFolder::Sent => folder_condition(FolderScope::Role(SystemRole::Sent), bind),
            SearchFolder::Drafts => folder_condition(FolderScope::Role(SystemRole::Drafts), bind),
            SearchFolder::Spam => folder_condition(FolderScope::Role(SystemRole::Spam), bind),
            SearchFolder::Trash => folder_condition(FolderScope::Trash, bind),
            SearchFolder::Named(name) => named_folder_condition(conn, name, bind)?,
        });
    }
    Ok(conditions)
}

/// The conditions on the message `m` that need no text index.
fn message_conditions(
    query: &ParsedSearchQuery,
    bind: &mut impl FnMut(Value) -> String,
) -> Vec<String> {
    let mut conditions = Vec::new();
    for sender in &query.from {
        let pattern = bind(Value::Text(like_pattern(sender)));
        conditions.push(format!(
            "LOWER(m.from_addr_json) LIKE {pattern} ESCAPE '\\'"
        ));
    }
    for recipient in &query.to {
        let pattern = bind(Value::Text(like_pattern(recipient)));
        conditions.push(format!(
            "(LOWER(m.to_addrs_json) LIKE {pattern} ESCAPE '\\'
              OR LOWER(m.cc_addrs_json) LIKE {pattern} ESCAPE '\\')"
        ));
    }
    if let Some(day) = query.before {
        let start = bind(Value::Integer(day_start_ms(day)));
        conditions.push(format!("m.sent_at_ms < {start}"));
    }
    if let Some(day) = query.after {
        let start = bind(Value::Integer(day_start_ms(day)));
        conditions.push(format!("m.sent_at_ms >= {start}"));
    }
    conditions
}

pub fn search_threads_on_conn(
    conn: &Connection,
    query: &ParsedSearchQuery,
    limit: usize,
) -> StoreResult<Vec<ThreadSummary>> {
    search_among(conn, query, None, limit)
}

/// With `candidates`, only those threads can be found.
fn search_among(
    conn: &Connection,
    query: &ParsedSearchQuery,
    candidates: Option<&[ThreadId]>,
    limit: usize,
) -> StoreResult<Vec<ThreadSummary>> {
    let text_matches = query.text_matches();
    let asks_for_text = !query.free_text_terms.is_empty() || !query.subject.is_empty();
    if asks_for_text && text_matches.is_empty() {
        return Ok(Vec::new());
    }

    let mut values: Vec<Value> = Vec::new();
    let mut bind = |value: Value| {
        values.push(value);
        format!("?{}", values.len())
    };
    let mut thread_conditions = thread_conditions(conn, query, &mut bind)?;
    if let Some(candidates) = candidates {
        let ids: Vec<String> = candidates
            .iter()
            .map(|id| bind(Value::Text(id.to_string())))
            .collect();
        thread_conditions.push(format!("id IN ({})", ids.join(", ")));
    }
    let mut message_conditions = message_conditions(query, &mut bind);

    let is_ranked = query.order == SearchOrder::Relevance && !text_matches.is_empty();
    let term_count = text_matches.len();
    let mut term_ranks: Vec<String> = Vec::new();
    let mut has_rare_term = false;
    for (term, text_match) in text_matches.into_iter().enumerate() {
        let mut lookups = vec![("message_words_fts", text_match.words)];
        lookups.extend(text_match.stems.map(|stems| ("messages_fts", stems)));
        let mut found = Vec::new();
        let mut is_rare = !is_ranked;
        for (index, expression) in lookups {
            is_rare = is_rare && is_rare_match(conn, index, &expression)?;
            let expression = bind(Value::Text(expression));
            found.push(format!(
                "SELECT rowid FROM {index} WHERE {index} MATCH {expression}"
            ));
            term_ranks.push(format!(
                "SELECT rowid, {term}, bm25({index}) FROM {index}
                 WHERE {index} MATCH {expression}"
            ));
        }
        has_rare_term |= is_rare;
        if !is_ranked {
            message_conditions.push(format!("m.rowid IN ({})", found.join(" UNION ALL ")));
        }
    }
    let looks_at_messages = !message_conditions.is_empty();
    message_conditions.push("m.orphaned_at_ms IS NULL".to_string());
    let messages_match = message_conditions.join(" AND ");

    let newest_first = "last_message_at_ms DESC, id DESC";
    let (ranking, source, order) = if is_ranked {
        // Both indexes can find a message for one term; the better match counts.
        let ranking = format!(
            "WITH term_ranks(message_rowid, term, score) AS MATERIALIZED ({}),
             message_scores(message_rowid, score) AS MATERIALIZED (
                 SELECT message_rowid, SUM(score) FROM (
                     SELECT message_rowid, MIN(score) AS score FROM term_ranks
                     GROUP BY message_rowid, term
                 ) GROUP BY message_rowid HAVING COUNT(*) = {term_count}
             ) ",
            term_ranks.join(" UNION ALL ")
        );
        let source = format!(
            "threads JOIN (
                 SELECT m.thread_id AS matched_thread, MIN(scored.score) AS score
                 FROM message_scores scored
                 JOIN messages m ON m.rowid = scored.message_rowid
                 WHERE {messages_match}
                 GROUP BY m.thread_id
             ) ON matched_thread = id"
        );
        (ranking, source, format!("score ASC, {newest_first}"))
    } else {
        if looks_at_messages {
            // Going through the threads from the newest is slow when all recent ones are ruled out.
            thread_conditions.push(if has_rare_term || query.before.is_some() {
                format!("id IN (SELECT m.thread_id FROM messages m WHERE {messages_match})")
            } else {
                format!(
                    "EXISTS (SELECT 1 FROM messages m
                             WHERE m.thread_id = threads.id AND {messages_match})"
                )
            });
        }
        (
            String::new(),
            "threads".to_string(),
            newest_first.to_string(),
        )
    };

    let limit = bind(Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
    let filter = if thread_conditions.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", thread_conditions.join(" AND "))
    };
    let sql = format!(
        "{ranking}SELECT {THREAD_SELECT_COLUMNS} FROM {source} {filter}
         ORDER BY {order} LIMIT {limit}"
    );
    conn.prepare(&sql)?
        .query_map(params_from_iter(values), |r| Ok(row_to_thread_summary(r)))?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .collect()
}

impl PimStore {
    pub fn search_threads(
        &self,
        query: &ParsedSearchQuery,
        limit: usize,
    ) -> StoreResult<Vec<ThreadSummary>> {
        self.read_pool()
            .with_conn(|conn| search_threads_on_conn(conn, query, limit))
    }

    /// Which of `candidates` match every part of a search but its free text. A mail server that
    /// found the text knows nothing about the rest.
    pub fn matching_all_but_text(
        &self,
        query: &ParsedSearchQuery,
        candidates: &[ThreadId],
    ) -> StoreResult<Vec<ThreadSummary>> {
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let query = ParsedSearchQuery {
            free_text_terms: Vec::new(),
            quoted_text_terms: Vec::new(),
            order: SearchOrder::Newest,
            ..query.clone()
        };
        self.read_pool()
            .with_conn(|conn| search_among(conn, &query, Some(candidates), candidates.len()))
    }
}

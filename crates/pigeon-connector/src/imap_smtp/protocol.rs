use std::collections::{BTreeMap, VecDeque};
use std::num::{NonZeroU32, NonZeroU64};

use chrono::{DateTime, Utc};
use imap_codec::imap_types::auth::AuthMechanism;
use imap_codec::imap_types::body::{BodyStructure, SpecificFields};
use imap_codec::imap_types::command::{Command, CommandBody, FetchModifier, SelectParameter};
use imap_codec::imap_types::core::{
    AString, Atom, Charset, IString, Literal, QuotedChar, Tag, Vec1,
};
use imap_codec::imap_types::extensions::enable::CapabilityEnable;
use imap_codec::imap_types::extensions::uidplus::{UidElement, UidSet};
use imap_codec::imap_types::fetch::{
    MacroOrMessageDataItemNames, MessageDataItem, MessageDataItemName, Part, Section,
};
use imap_codec::imap_types::flag::{Flag, FlagFetch, FlagNameAttribute, StoreResponse, StoreType};
use imap_codec::imap_types::mailbox::{ListMailbox, Mailbox};
use imap_codec::imap_types::response::{Capability, Code, Data, Status, StatusBody};
use imap_codec::imap_types::search::SearchKey;
use imap_codec::imap_types::secret::Secret;
use imap_codec::imap_types::sequence::{SeqOrUid, Sequence, SequenceSet};
use imap_codec::imap_types::status::{StatusDataItem, StatusDataItemName};
use imap_next::client::{Client as ImapNextClient, Event as ImapEvent};
use imap_next::{Interrupt, Io, State};
use pigeon_core::mime::{
    PartDisposition, classify_attachment_is_inline, decode_header_bytes, decode_text_bytes,
    fallback_attachment_filename, normalize_content_id,
};
use pigeon_core::model::{
    AutoSaveSentBehavior, ImapFolderCursor, ItipMethod, ProviderCapabilities, ProviderKind,
    SystemRole, normalize_filename_nfc,
};

use pigeon_store::CopyFlags;

use crate::driver::MAX_CALENDAR_ICS_BYTES;

use crate::driver::{ConnectorError, RemoteSearchQuery};
use crate::imap_smtp::folders::{ListedMailbox, PersonalNamespace};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImapServerCapabilities {
    pub imap4rev1: bool,
    pub idle: bool,
    pub move_ext: bool,
    pub uidplus: bool,
    pub condstore: bool,
    pub qresync: bool,
    pub special_use: bool,
    pub sasl_ir: bool,
    pub auth_xoauth2: bool,
    pub enable: bool,
    pub literal_plus: bool,
    pub starttls: bool,
    pub namespace: bool,
}

impl ImapServerCapabilities {
    pub fn apply_capabilities<'a>(&mut self, caps: impl IntoIterator<Item = &'a Capability<'a>>) {
        for cap in caps {
            match cap {
                Capability::Imap4Rev1 => self.imap4rev1 = true,
                Capability::Idle => self.idle = true,
                Capability::Move => self.move_ext = true,
                Capability::UidPlus => self.uidplus = true,
                Capability::CondStore => self.condstore = true,
                Capability::QResync => self.qresync = true,
                Capability::SaslIr => self.sasl_ir = true,
                Capability::Enable => self.enable = true,
                Capability::Namespace => self.namespace = true,
                Capability::LiteralPlus | Capability::LiteralMinus => self.literal_plus = true,
                Capability::Auth(mech) => {
                    if mech.to_string().eq_ignore_ascii_case("XOAUTH2") {
                        self.auth_xoauth2 = true;
                    }
                }
                Capability::Other(_) => {
                    let s = cap.to_string();
                    if s.eq_ignore_ascii_case("SPECIAL-USE") {
                        self.special_use = true;
                    } else if s.eq_ignore_ascii_case("STARTTLS") {
                        self.starttls = true;
                    }
                }
                _ => {}
            }
        }
    }

    pub fn select_sync_tier(&self, cursor: Option<&ImapFolderCursor>) -> SyncTier {
        let has_modseq = cursor.is_some_and(|c| c.highest_modseq.is_some_and(|m| m > 0));
        if self.qresync && has_modseq {
            SyncTier::QResync
        } else if self.condstore && has_modseq {
            SyncTier::CondStore
        } else {
            SyncTier::BasicUidWindow
        }
    }

    pub fn to_provider_capabilities(
        &self,
        auto_save: AutoSaveSentBehavior,
    ) -> ProviderCapabilities {
        ProviderCapabilities {
            provider_kind: ProviderKind::ImapSmtpCalDav,
            supports_multi_membership: false,
            supports_server_thread_id: false,
            supports_native_query_syntax: false,
            supports_push_idle: self.idle,
            supports_qresync: self.qresync,
            supports_condstore: self.condstore,
            supports_uid_move: self.move_ext,
            supports_append_uid: self.uidplus,
            smtp_auto_saves_to_sent: auto_save,
            max_concurrent_connections: 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncTier {
    QResync,
    CondStore,
    BasicUidWindow,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectMetadata {
    pub exists: Option<u32>,
    pub uid_validity: Option<u32>,
    pub uid_next: Option<u32>,
    pub highest_modseq: Option<u64>,
    pub no_modseq: bool,
    /// The UIDs that are gone, as inclusive ranges: a server may answer with one that spans the
    /// whole folder.
    pub vanished: Vec<(u32, u32)>,
}

impl SelectMetadata {
    pub fn apply_code(&mut self, code: &Code<'_>) {
        match code {
            Code::UidValidity(uv) => self.uid_validity = Some(uv.get()),
            Code::UidNext(un) => self.uid_next = Some(un.get()),
            Code::HighestModSeq(ms) => self.highest_modseq = Some(ms.get()),
            Code::NoModSeq => self.no_modseq = true,
            _ => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyUidResponse {
    pub uid_validity: u32,
    pub source_uids: UidSet,
    pub dest_uids: UidSet,
}

impl CopyUidResponse {
    pub fn pairs(&self) -> Vec<(u32, u32)> {
        let src = expand_uid_set(&self.source_uids);
        let dst = expand_uid_set(&self.dest_uids);
        src.into_iter().zip(dst).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppendUidResponse {
    pub uid_validity: u32,
    pub uid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImapBodySectionMeta {
    pub section: String,
    pub mime_type: String,
    pub charset: Option<String>,
    pub encoding: String,
    pub is_calendar: bool,
    pub method: Option<ItipMethod>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImapAttachmentSectionMeta {
    pub section: String,
    pub encoding: String,
    pub filename: String,
    pub mime_type: String,
    pub byte_size: u64,
    pub content_id: Option<String>,
    pub disposition: PartDisposition,
    pub has_explicit_filename: bool,
    pub is_inline: bool,
    pub is_calendar_invite: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImapBodyPartPlan {
    pub body_sections: Vec<ImapBodySectionMeta>,
    pub attachment_sections: Vec<ImapAttachmentSectionMeta>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchedMessageItem {
    pub seq: u32,
    pub uid: Option<u32>,
    pub is_seen: bool,
    pub is_flagged: bool,
    pub is_draft: bool,
    pub is_deleted: bool,
    pub modseq: Option<u64>,
    pub internal_date: Option<DateTime<Utc>>,
    pub size: Option<u32>,
    pub raw_rfc5322: Option<Vec<u8>>,
    pub header_bytes: Option<Vec<u8>>,
    pub body_plan: Option<ImapBodyPartPlan>,
    pub fetched_sections: BTreeMap<String, Vec<u8>>,
}

impl FetchedMessageItem {
    pub fn flags(&self) -> CopyFlags {
        CopyFlags {
            is_unread: !self.is_seen,
            is_starred: self.is_flagged,
        }
    }
}

pub fn expand_uid_set(set: &UidSet) -> Vec<u32> {
    let mut out = Vec::new();
    for elem in set.0.as_ref() {
        match elem {
            UidElement::Single(u) => out.push(u.get()),
            UidElement::Range(start, end) => {
                let (lo, hi) = if start.get() <= end.get() {
                    (start.get(), end.get())
                } else {
                    (end.get(), start.get())
                };
                for u in lo..=hi {
                    out.push(u);
                }
            }
        }
    }
    out
}

fn sequence_ranges(set: &SequenceSet) -> Vec<(u32, u32)> {
    set.0
        .as_ref()
        .iter()
        .filter_map(|sequence| match sequence {
            Sequence::Single(SeqOrUid::Value(uid)) => Some((uid.get(), uid.get())),
            Sequence::Range(SeqOrUid::Value(a), SeqOrUid::Value(b)) => {
                Some((a.get().min(b.get()), a.get().max(b.get())))
            }
            _ => None,
        })
        .collect()
}

fn uid_ranges(uids: &[u32]) -> Vec<String> {
    let mut sorted = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    sorted
        .chunk_by(|a, b| a.checked_add(1) == Some(*b))
        .map(|run| match run {
            [only] => only.to_string(),
            _ => format!("{}:{}", run[0], run[run.len() - 1]),
        })
        .collect()
}

pub fn format_uid_sequence_set(uids: &[u32]) -> Result<SequenceSet, ConnectorError> {
    if uids.is_empty() {
        return Err(ConnectorError::Permanent("empty IMAP UID list".to_string()));
    }
    SequenceSet::try_from(uid_ranges(uids).join(",").as_str())
        .map_err(|err| ConnectorError::Permanent(format!("invalid UID sequence set: {err}")))
}

/// The role a mailbox has by its RFC 6154 `SPECIAL-USE` attribute.
fn special_use_role(attributes: &[FlagNameAttribute<'_>]) -> Option<SystemRole> {
    attributes.iter().find_map(|attribute| {
        let FlagNameAttribute::Extension(_) = attribute else {
            return None;
        };
        let name = attribute.to_string().to_ascii_lowercase();
        match name.trim_start_matches('\\') {
            "inbox" => Some(SystemRole::Inbox),
            "archive" => Some(SystemRole::Archive),
            "all" => Some(SystemRole::AllMail),
            "sent" => Some(SystemRole::Sent),
            "drafts" => Some(SystemRole::Drafts),
            "trash" => Some(SystemRole::Trash),
            "junk" => Some(SystemRole::Spam),
            "flagged" => Some(SystemRole::Starred),
            _ => None,
        }
    })
}

pub fn build_xoauth2_sasl_bytes(username: &str, access_token: &str) -> Vec<u8> {
    format!("user={username}\x01auth=Bearer {access_token}\x01\x01").into_bytes()
}

fn tag(label: &str) -> Tag<'static> {
    Tag::try_from(label.to_string()).expect("valid IMAP tag")
}

fn to_mailbox(name: &str) -> Result<Mailbox<'static>, ConnectorError> {
    Mailbox::try_from(name.to_string())
        .map_err(|err| ConnectorError::Permanent(format!("invalid IMAP mailbox '{name}': {err}")))
}

pub fn build_capability_command() -> CommandBody<'static> {
    CommandBody::Capability
}

pub fn build_login_command(
    username: &str,
    password: &str,
) -> Result<CommandBody<'static>, ConnectorError> {
    CommandBody::login(username.to_string(), password.to_string())
        .map_err(|err| ConnectorError::Permanent(format!("invalid IMAP LOGIN args: {err}")))
}

pub fn build_authenticate_xoauth2_command(
    initial_response: Option<Vec<u8>>,
) -> Result<CommandBody<'static>, ConnectorError> {
    let mech = AuthMechanism::try_from("XOAUTH2")
        .map_err(|err| ConnectorError::Permanent(format!("invalid XOAUTH2 mechanism: {err}")))?;
    Ok(CommandBody::Authenticate {
        mechanism: mech,
        initial_response: initial_response.map(|bytes| Secret::new(bytes.into())),
    })
}

pub fn build_enable_qresync_command() -> Result<CommandBody<'static>, ConnectorError> {
    let qresync = CapabilityEnable::from(
        Atom::try_from("QRESYNC".to_string())
            .map_err(|err| ConnectorError::Permanent(err.to_string()))?,
    );
    let caps =
        Vec1::<CapabilityEnable<'static>>::try_from(vec![qresync, CapabilityEnable::CondStore])
            .map_err(|err| ConnectorError::Permanent(format!("invalid ENABLE caps: {err:?}")))?;
    Ok(CommandBody::Enable { capabilities: caps })
}

pub fn build_list_command() -> Result<CommandBody<'static>, ConnectorError> {
    let reference = Mailbox::try_from(String::new())
        .map_err(|err| ConnectorError::Permanent(err.to_string()))?;
    let wildcard = ListMailbox::try_from("*".to_string())
        .map_err(|err| ConnectorError::Permanent(err.to_string()))?;
    Ok(CommandBody::List {
        reference,
        mailbox_wildcard: wildcard,
    })
}

pub fn build_namespace_command() -> CommandBody<'static> {
    CommandBody::Namespace
}

pub fn build_status_command(
    mailbox: &str,
    with_modseq: bool,
) -> Result<CommandBody<'static>, ConnectorError> {
    let mut items = vec![
        StatusDataItemName::Messages,
        StatusDataItemName::UidNext,
        StatusDataItemName::UidValidity,
        StatusDataItemName::Unseen,
    ];
    if with_modseq {
        items.push(StatusDataItemName::HighestModSeq);
    }
    Ok(CommandBody::Status {
        mailbox: to_mailbox(mailbox)?,
        item_names: items.into(),
    })
}

pub fn build_create_command(mailbox: &str) -> Result<CommandBody<'static>, ConnectorError> {
    Ok(CommandBody::Create {
        mailbox: to_mailbox(mailbox)?,
    })
}

pub fn build_select_command(
    mailbox: &str,
    tier: SyncTier,
    cursor: Option<&ImapFolderCursor>,
) -> Result<CommandBody<'static>, ConnectorError> {
    let mb = to_mailbox(mailbox)?;
    let parameters = match tier {
        SyncTier::QResync => {
            if let Some(cur) = cursor
                && let (Some(uv), Some(ms)) = (
                    NonZeroU32::new(cur.uid_validity),
                    cur.highest_modseq.and_then(NonZeroU64::new),
                )
            {
                vec![SelectParameter::QResync {
                    uid_validity: uv,
                    mod_sequence_value: ms,
                    known_uids: None,
                    seq_match_data: None,
                }]
            } else {
                vec![SelectParameter::CondStore]
            }
        }
        SyncTier::CondStore => vec![SelectParameter::CondStore],
        SyncTier::BasicUidWindow => Vec::new(),
    };

    Ok(CommandBody::Select {
        mailbox: mb,
        parameters,
    })
}

pub fn build_examine_command(mailbox: &str) -> Result<CommandBody<'static>, ConnectorError> {
    Ok(CommandBody::Examine {
        mailbox: to_mailbox(mailbox)?,
        parameters: Vec::new(),
    })
}

pub fn build_condstore_fetch_command(
    highest_modseq: u64,
) -> Result<CommandBody<'static>, ConnectorError> {
    let seq =
        SequenceSet::try_from("1:*").map_err(|err| ConnectorError::Permanent(err.to_string()))?;
    let modseq = NonZeroU64::new(highest_modseq.max(1)).expect("non-zero modseq");
    Ok(CommandBody::Fetch {
        sequence_set: seq,
        macro_or_item_names: MacroOrMessageDataItemNames::MessageDataItemNames(vec![
            MessageDataItemName::Uid,
            MessageDataItemName::Flags,
            MessageDataItemName::ModSeq,
        ]),
        uid: true,
        modifiers: vec![FetchModifier::ChangedSince(modseq)],
    })
}

/// Asks for the flags of every message from `start_uid` up, and of the `below` ones.
pub fn build_uid_flags_command(
    start_uid: u32,
    below: &[u32],
) -> Result<CommandBody<'static>, ConnectorError> {
    let newer = format!("{}:*", start_uid.max(1));
    let spec = if below.is_empty() {
        newer
    } else {
        format!("{},{newer}", uid_ranges(below).join(","))
    };
    let set = SequenceSet::try_from(spec.as_str())
        .map_err(|err| ConnectorError::Permanent(err.to_string()))?;
    Ok(uid_fetch(
        set,
        vec![MessageDataItemName::Uid, MessageDataItemName::Flags],
    ))
}

pub fn build_uid_fetch_headers_command(
    uids: &[u32],
) -> Result<CommandBody<'static>, ConnectorError> {
    Ok(uid_fetch(
        format_uid_sequence_set(uids)?,
        vec![
            MessageDataItemName::Uid,
            MessageDataItemName::Flags,
            MessageDataItemName::InternalDate,
            MessageDataItemName::Rfc822Size,
            MessageDataItemName::BodyStructure,
            MessageDataItemName::BodyExt {
                section: Some(Section::Header(None)),
                partial: None,
                peek: true,
            },
        ],
    ))
}

pub fn build_uid_fetch_headers_without_bodystructure_command(
    uids: &[u32],
) -> Result<CommandBody<'static>, ConnectorError> {
    Ok(uid_fetch(
        format_uid_sequence_set(uids)?,
        vec![
            MessageDataItemName::Uid,
            MessageDataItemName::Flags,
            MessageDataItemName::InternalDate,
            MessageDataItemName::Rfc822Size,
            MessageDataItemName::BodyExt {
                section: Some(Section::Header(None)),
                partial: None,
                peek: true,
            },
        ],
    ))
}

pub fn build_uid_fetch_sections_command(
    uid: u32,
    sections: &[&str],
    include_header: bool,
) -> Result<CommandBody<'static>, ConnectorError> {
    let mut items = vec![
        MessageDataItemName::Uid,
        MessageDataItemName::Flags,
        MessageDataItemName::InternalDate,
    ];
    if include_header {
        items.push(MessageDataItemName::BodyExt {
            section: Some(Section::Header(None)),
            partial: None,
            peek: true,
        });
    }
    for section in sections {
        let part = parse_imap_section_part(section)?;
        items.push(MessageDataItemName::BodyExt {
            section: Some(Section::Part(part)),
            partial: None,
            peek: true,
        });
    }
    Ok(uid_fetch(format_uid_sequence_set(&[uid])?, items))
}

fn parse_imap_section_part(section: &str) -> Result<Part, ConnectorError> {
    let nums: Result<Vec<NonZeroU32>, _> = section
        .split('.')
        .map(|seg| {
            seg.parse::<u32>()
                .ok()
                .and_then(NonZeroU32::new)
                .ok_or_else(|| {
                    ConnectorError::Permanent(format!("invalid IMAP section '{section}'"))
                })
        })
        .collect();
    let vec1 = Vec1::try_from(nums?)
        .map_err(|_| ConnectorError::Permanent(format!("empty IMAP section '{section}'")))?;
    Ok(Part(vec1))
}

fn format_imap_section_part(part: &Part) -> String {
    part.0
        .as_ref()
        .iter()
        .map(|n| n.get().to_string())
        .collect::<Vec<_>>()
        .join(".")
}

pub fn build_uid_fetch_bodies_command(
    uids: &[u32],
) -> Result<CommandBody<'static>, ConnectorError> {
    Ok(uid_fetch(
        format_uid_sequence_set(uids)?,
        vec![
            MessageDataItemName::Uid,
            MessageDataItemName::Flags,
            MessageDataItemName::InternalDate,
            MessageDataItemName::BodyExt {
                section: None,
                partial: None,
                peek: true,
            },
        ],
    ))
}

fn uid_fetch(
    sequence_set: SequenceSet,
    items: Vec<MessageDataItemName<'static>>,
) -> CommandBody<'static> {
    CommandBody::Fetch {
        sequence_set,
        macro_or_item_names: MacroOrMessageDataItemNames::MessageDataItemNames(items),
        uid: true,
        modifiers: Vec::new(),
    }
}

pub fn build_uid_move_command(
    uids: &[u32],
    dest_mailbox: &str,
) -> Result<CommandBody<'static>, ConnectorError> {
    Ok(CommandBody::Move {
        sequence_set: format_uid_sequence_set(uids)?,
        mailbox: to_mailbox(dest_mailbox)?,
        uid: true,
    })
}

pub fn build_uid_copy_command(
    uids: &[u32],
    dest_mailbox: &str,
) -> Result<CommandBody<'static>, ConnectorError> {
    Ok(CommandBody::Copy {
        sequence_set: format_uid_sequence_set(uids)?,
        mailbox: to_mailbox(dest_mailbox)?,
        uid: true,
    })
}

pub fn build_uid_store_flags_command(
    uids: &[u32],
    add: bool,
    flags: Vec<Flag<'static>>,
) -> Result<CommandBody<'static>, ConnectorError> {
    Ok(CommandBody::Store {
        sequence_set: format_uid_sequence_set(uids)?,
        kind: if add {
            StoreType::Add
        } else {
            StoreType::Remove
        },
        response: StoreResponse::Silent,
        flags,
        uid: true,
        modifiers: Vec::new(),
    })
}

pub fn build_uid_expunge_command(uids: &[u32]) -> Result<CommandBody<'static>, ConnectorError> {
    Ok(CommandBody::ExpungeUid {
        sequence_set: format_uid_sequence_set(uids)?,
    })
}

fn uid_search(
    criteria: Vec<SearchKey<'static>>,
    charset: Option<Charset<'static>>,
) -> Result<CommandBody<'static>, ConnectorError> {
    let criteria = Vec1::try_from(criteria)
        .map_err(|err| ConnectorError::Permanent(format!("invalid SEARCH criteria: {err:?}")))?;
    Ok(CommandBody::Search {
        charset,
        criteria,
        uid: true,
    })
}

fn search_text(text: &str) -> Result<AString<'static>, ConnectorError> {
    AString::try_from(text.to_string()).map_err(|err| ConnectorError::Permanent(err.to_string()))
}

pub fn build_uid_search_header_message_id(
    rfc_message_id: &str,
) -> Result<CommandBody<'static>, ConnectorError> {
    let criteria = SearchKey::Header(search_text("Message-ID")?, search_text(rfc_message_id)?);
    uid_search(vec![criteria], None)
}

/// Lists the messages of a folder that are not marked for deletion, or only those below a UID.
pub fn build_uid_search_live_command(
    below_uid: Option<u32>,
) -> Result<CommandBody<'static>, ConnectorError> {
    let mut criteria = Vec::new();
    if let Some(below_uid) = below_uid {
        let spec = format!("1:{}", below_uid.saturating_sub(1).max(1));
        let older = SequenceSet::try_from(spec.as_str())
            .map_err(|err| ConnectorError::Permanent(err.to_string()))?;
        criteria.push(SearchKey::Uid(older));
    }
    criteria.push(SearchKey::Undeleted);
    uid_search(criteria, None)
}

pub fn build_uid_search_command(
    query: &RemoteSearchQuery,
) -> Result<CommandBody<'static>, ConnectorError> {
    let mut criteria = vec![SearchKey::Undeleted];
    for sender in &query.from {
        criteria.push(SearchKey::From(search_text(sender)?));
    }
    for recipient in &query.to {
        criteria.push(SearchKey::To(search_text(recipient)?));
    }
    for term in &query.text {
        criteria.push(SearchKey::Text(search_text(term)?));
    }
    match query.is_unread {
        Some(true) => criteria.push(SearchKey::Unseen),
        Some(false) => criteria.push(SearchKey::Seen),
        None => {}
    }
    if query.is_starred == Some(true) {
        criteria.push(SearchKey::Flagged);
    }
    let is_ascii = [&query.from, &query.to, &query.text]
        .into_iter()
        .flatten()
        .all(|term| term.is_ascii());
    let charset = if is_ascii {
        None
    } else {
        Some(
            Charset::try_from("UTF-8".to_string())
                .map_err(|err| ConnectorError::Permanent(err.to_string()))?,
        )
    };
    uid_search(criteria, charset)
}

pub fn build_append_command(
    mailbox: &str,
    flags: Vec<Flag<'static>>,
    raw_rfc5322: Vec<u8>,
) -> Result<CommandBody<'static>, ConnectorError> {
    let literal = Literal::try_from(raw_rfc5322)
        .map_err(|err| ConnectorError::Permanent(format!("invalid APPEND literal: {err}")))?;
    Ok(CommandBody::Append {
        mailbox: to_mailbox(mailbox)?,
        flags,
        date: None,
        message: imap_codec::imap_types::extensions::binary::LiteralOrLiteral8::Literal(literal),
    })
}

pub fn build_idle_command() -> CommandBody<'static> {
    CommandBody::Idle
}

pub fn extract_capabilities(data: &Data<'_>, caps: &mut ImapServerCapabilities) {
    if let Data::Capability(list) = data {
        caps.apply_capabilities(list.as_ref().iter());
    }
}

fn mailbox_name(mailbox: &Mailbox<'_>) -> String {
    match mailbox {
        Mailbox::Inbox => "INBOX".to_string(),
        Mailbox::Other(other) => String::from_utf8_lossy(other.inner().as_ref()).into_owned(),
    }
}

pub fn extract_listed_mailbox(data: &Data<'_>) -> Option<ListedMailbox> {
    let Data::List {
        items,
        delimiter,
        mailbox,
    } = data
    else {
        return None;
    };
    Some(ListedMailbox {
        wire_name: mailbox_name(mailbox),
        delimiter: delimiter.as_ref().map(QuotedChar::inner),
        special_use: special_use_role(items),
        is_selectable: !items.contains(&FlagNameAttribute::Noselect),
    })
}

pub fn extract_personal_namespace(data: &Data<'_>) -> Option<PersonalNamespace> {
    let Data::Namespace { personal, .. } = data else {
        return None;
    };
    let namespace = personal.first()?;
    Some(PersonalNamespace {
        prefix: String::from_utf8_lossy(namespace.prefix.as_ref()).into_owned(),
        delimiter: namespace.delimiter.as_ref().map(QuotedChar::inner),
    })
}

/// What `STATUS` says about a folder. Two equal answers mean that nothing changed in between, up
/// to what the server can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FolderStatus {
    pub messages: u32,
    pub uid_next: u32,
    pub uid_validity: u32,
    pub unseen: Option<u32>,
    pub highest_modseq: Option<u64>,
}

impl FolderStatus {
    /// `unseen` only counts when both know it: a folder that was just read does not tell.
    pub fn is_unchanged(&self, now: &FolderStatus) -> bool {
        let is_same_unseen = match (self.unseen, now.unseen) {
            (Some(before), Some(now)) => before == now,
            _ => true,
        };
        is_same_unseen
            && Self {
                unseen: None,
                ..*self
            } == Self {
                unseen: None,
                ..*now
            }
    }
}

pub fn extract_folder_status(data: &Data<'_>) -> Option<FolderStatus> {
    let Data::Status { items, .. } = data else {
        return None;
    };
    let mut status = FolderStatus::default();
    for item in items.iter() {
        match item {
            StatusDataItem::Messages(count) => status.messages = *count,
            StatusDataItem::UidNext(uid) => status.uid_next = uid.get(),
            StatusDataItem::UidValidity(validity) => status.uid_validity = validity.get(),
            StatusDataItem::Unseen(count) => status.unseen = Some(*count),
            StatusDataItem::HighestModSeq(modseq) => {
                status.highest_modseq = Some(*modseq).filter(|modseq| *modseq > 0);
            }
            _ => {}
        }
    }
    Some(status)
}

pub fn extract_select_data(data: &Data<'_>, meta: &mut SelectMetadata) {
    match data {
        Data::Exists(n) => meta.exists = Some(*n),
        Data::Vanished { known_uids, .. } => meta.vanished.extend(sequence_ranges(known_uids)),
        _ => {}
    }
}

pub fn extract_status_copyuid(status: &Status<'_>) -> Option<CopyUidResponse> {
    let code = status_code(status)?;
    if let Code::CopyUid {
        uid_validity,
        source,
        destination,
    } = code
    {
        return Some(CopyUidResponse {
            uid_validity: uid_validity.get(),
            source_uids: source.clone(),
            dest_uids: destination.clone(),
        });
    }
    None
}

pub fn extract_status_appenduid(status: &Status<'_>) -> Option<AppendUidResponse> {
    let code = status_code(status)?;
    if let Code::AppendUid { uid_validity, uid } = code {
        return Some(AppendUidResponse {
            uid_validity: uid_validity.get(),
            uid: uid.get(),
        });
    }
    None
}

pub fn status_code<'a>(status: &'a Status<'a>) -> Option<&'a Code<'a>> {
    match status {
        Status::Untagged(StatusBody { code, .. })
        | Status::Tagged(imap_codec::imap_types::response::Tagged {
            body: StatusBody { code, .. },
            ..
        }) => code.as_ref(),
        Status::Bye(imap_codec::imap_types::response::Bye { code, .. }) => code.as_ref(),
    }
}

pub fn extract_search_uids(data: &Data<'_>) -> Vec<u32> {
    match data {
        Data::Search(uids, _) => uids.iter().map(|u| u.get()).collect(),
        _ => Vec::new(),
    }
}

pub fn extract_fetched_item(data: &Data<'_>) -> Option<FetchedMessageItem> {
    let Data::Fetch { seq, items } = data else {
        return None;
    };
    let mut fetched = FetchedMessageItem {
        seq: seq.get(),
        ..Default::default()
    };
    for item in items.as_ref() {
        match item {
            MessageDataItem::Uid(uid) => fetched.uid = Some(uid.get()),
            MessageDataItem::ModSeq(ms) => fetched.modseq = Some(ms.get()),
            MessageDataItem::Rfc822Size(size) => fetched.size = Some(*size),
            MessageDataItem::InternalDate(date) => {
                fetched.internal_date = Some(date.as_ref().with_timezone(&Utc));
            }
            MessageDataItem::Flags(flags) => {
                for flag_fetch in flags {
                    if let FlagFetch::Flag(flag) = flag_fetch {
                        match flag {
                            Flag::Seen => fetched.is_seen = true,
                            Flag::Flagged => fetched.is_flagged = true,
                            Flag::Draft => fetched.is_draft = true,
                            Flag::Deleted => fetched.is_deleted = true,
                            _ => {}
                        }
                    }
                }
            }
            MessageDataItem::BodyExt {
                section,
                data: body,
                ..
            } => {
                if let Some(bytes) = body.0.as_ref() {
                    let vec = bytes.as_ref().to_vec();
                    match section {
                        None => fetched.raw_rfc5322 = Some(vec),
                        Some(Section::Header(_)) | Some(Section::HeaderFields(_, _)) => {
                            fetched.header_bytes = Some(vec);
                        }
                        Some(Section::Part(part)) => {
                            fetched
                                .fetched_sections
                                .insert(format_imap_section_part(part), vec);
                        }
                        _ => {}
                    }
                }
            }
            MessageDataItem::BodyStructure(structure) | MessageDataItem::Body(structure) => {
                fetched.body_plan = Some(plan_body_structure(structure));
            }
            MessageDataItem::Rfc822(nstr) => {
                if let Some(bytes) = nstr.0.as_ref() {
                    fetched.raw_rfc5322 = Some(bytes.as_ref().to_vec());
                }
            }
            MessageDataItem::Rfc822Header(nstr) => {
                if let Some(bytes) = nstr.0.as_ref() {
                    fetched.header_bytes = Some(bytes.as_ref().to_vec());
                }
            }
            _ => {}
        }
    }
    Some(fetched)
}

fn istring_lossy(value: &IString<'_>) -> String {
    String::from_utf8_lossy(value.as_ref()).into_owned()
}

fn find_param(params: &[(IString<'_>, IString<'_>)], key: &str) -> Option<String> {
    params.iter().find_map(|(k, v)| {
        istring_lossy(k)
            .eq_ignore_ascii_case(key)
            .then(|| istring_lossy(v))
    })
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_bytes(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%'
            && i + 2 < input.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(input[i + 1]), hex_nibble(input[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn split_rfc2231_prefix(raw: &[u8]) -> Option<(Option<&str>, &[u8])> {
    let first_quote = raw.iter().position(|&b| b == b'\'')?;
    let after_first = &raw[first_quote + 1..];
    let second_quote = after_first.iter().position(|&b| b == b'\'')?;
    let charset = std::str::from_utf8(&raw[..first_quote])
        .ok()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let value = &after_first[second_quote + 1..];
    Some((charset, value))
}

fn decode_rfc2231_extended(raw: &[u8], fallback_charset: Option<&str>) -> String {
    if let Some((charset, value)) = split_rfc2231_prefix(raw) {
        let bytes = percent_decode_bytes(value);
        decode_text_bytes(&bytes, charset, false, fallback_charset)
    } else {
        let bytes = percent_decode_bytes(raw);
        decode_header_bytes(&bytes, fallback_charset)
    }
}

fn decode_filename_param(
    params: &[(IString<'_>, IString<'_>)],
    key: &str,
    fallback_charset: Option<&str>,
) -> Option<String> {
    let key_lower = key.to_ascii_lowercase();
    let extended_single = format!("{key_lower}*");
    let continuation_prefix = format!("{key_lower}*");

    let mut single_extended: Option<&[u8]> = None;
    let mut continuations: Vec<(usize, bool, &[u8])> = Vec::new();
    let mut plain: Option<&[u8]> = None;

    for (k, v) in params {
        let k_lower = istring_lossy(k).trim().to_ascii_lowercase();
        let raw_val = v.as_ref();
        if k_lower == extended_single {
            single_extended = Some(raw_val);
        } else if let Some(rest) = k_lower.strip_prefix(&continuation_prefix) {
            let (digits, is_extended) = match rest.strip_suffix('*') {
                Some(prefix) => (prefix, true),
                None => (rest, false),
            };
            if !digits.is_empty()
                && digits.bytes().all(|b| b.is_ascii_digit())
                && let Ok(index) = digits.parse::<usize>()
            {
                continuations.push((index, is_extended, raw_val));
            }
        } else if k_lower == key_lower && plain.is_none() {
            plain = Some(raw_val);
        }
    }

    let decoded = if let Some(raw) = single_extended {
        Some(decode_rfc2231_extended(raw, fallback_charset))
    } else if !continuations.is_empty() {
        continuations.sort_by_key(|(idx, _, _)| *idx);
        let any_extended = continuations.iter().any(|(_, ext, _)| *ext);
        if any_extended {
            let mut charset: Option<String> = None;
            let mut combined = Vec::new();
            for (pos, (_, is_extended, raw)) in continuations.into_iter().enumerate() {
                if pos == 0 && is_extended {
                    if let Some((cs, value)) = split_rfc2231_prefix(raw) {
                        charset = cs.map(ToString::to_string);
                        combined.extend_from_slice(&percent_decode_bytes(value));
                    } else {
                        combined.extend_from_slice(&percent_decode_bytes(raw));
                    }
                } else if is_extended {
                    combined.extend_from_slice(&percent_decode_bytes(raw));
                } else {
                    combined.extend_from_slice(raw);
                }
            }
            Some(decode_text_bytes(
                &combined,
                charset.as_deref(),
                false,
                fallback_charset,
            ))
        } else {
            let mut combined = Vec::new();
            for (_, _, raw) in continuations {
                combined.extend_from_slice(raw);
            }
            Some(decode_header_bytes(&combined, fallback_charset))
        }
    } else {
        plain.map(|raw| decode_header_bytes(raw, fallback_charset))
    };

    decoded
        .map(|s| normalize_filename_nfc(s.trim()))
        .filter(|s| !s.is_empty())
}

fn is_ascii_or_utf8_charset(label: &str) -> bool {
    let trimmed = label.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "utf-8" | "utf8" | "us-ascii" | "ascii" | "ansi_x3.4-1968"
    )
}

const MAX_BODY_STRUCTURE_WALK_DEPTH: usize = 32;

fn find_body_charset_hint(structure: &BodyStructure<'_>, depth: usize) -> Option<String> {
    if depth >= MAX_BODY_STRUCTURE_WALK_DEPTH {
        return None;
    }
    match structure {
        BodyStructure::Multi { bodies, .. } => bodies
            .as_ref()
            .iter()
            .find_map(|child| find_body_charset_hint(child, depth + 1)),
        BodyStructure::Single { body, .. } => {
            if matches!(body.specific, SpecificFields::Text { .. }) {
                find_param(&body.basic.parameter_list, "charset")
                    .filter(|cs| !cs.trim().is_empty() && !is_ascii_or_utf8_charset(cs))
            } else {
                None
            }
        }
    }
}

pub fn plan_body_structure(structure: &BodyStructure<'_>) -> ImapBodyPartPlan {
    let mut plan = ImapBodyPartPlan::default();
    let mut path = Vec::new();
    let charset_hint = find_body_charset_hint(structure, 0);
    walk_body_structure(structure, &mut path, charset_hint.as_deref(), &mut plan, 0);
    plan
}

fn walk_body_structure(
    structure: &BodyStructure<'_>,
    path: &mut Vec<u32>,
    charset_hint: Option<&str>,
    plan: &mut ImapBodyPartPlan,
    depth: usize,
) {
    if depth >= MAX_BODY_STRUCTURE_WALK_DEPTH {
        return;
    }
    match structure {
        BodyStructure::Multi { bodies, .. } => {
            for (idx, child) in bodies.as_ref().iter().enumerate() {
                path.push((idx + 1) as u32);
                walk_body_structure(child, path, charset_hint, plan, depth + 1);
                path.pop();
            }
        }
        BodyStructure::Single {
            body,
            extension_data,
        } => {
            let section = if path.is_empty() {
                "1".to_string()
            } else {
                path.iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(".")
            };
            let mime_type = match &body.specific {
                SpecificFields::Text { subtype, .. } => {
                    format!("text/{}", istring_lossy(subtype).to_ascii_lowercase())
                }
                SpecificFields::Basic { r#type, subtype } => format!(
                    "{}/{}",
                    istring_lossy(r#type).to_ascii_lowercase(),
                    istring_lossy(subtype).to_ascii_lowercase()
                ),
                SpecificFields::Message { .. } => "message/rfc822".to_string(),
            };
            let encoding =
                istring_lossy(&body.basic.content_transfer_encoding).to_ascii_lowercase();
            let charset = find_param(&body.basic.parameter_list, "charset");
            let content_id = body
                .basic
                .id
                .0
                .as_ref()
                .map(istring_lossy)
                .and_then(|id| normalize_content_id(&id));

            let (disp_type, disp_filename) = extension_data
                .as_ref()
                .and_then(|ext| ext.tail.as_ref())
                .and_then(|disp| disp.disposition.as_ref())
                .map(|(kind, params)| {
                    (
                        Some(istring_lossy(kind)),
                        decode_filename_param(params, "filename", charset_hint),
                    )
                })
                .unwrap_or((None, None));
            let param_name =
                decode_filename_param(&body.basic.parameter_list, "name", charset_hint);
            let filename = disp_filename.or(param_name);
            let disposition = PartDisposition::from_header(disp_type.as_deref());
            let has_explicit_filename = filename.is_some();
            let is_calendar = mime_type == "text/calendar"
                || mime_type == "application/ics"
                || filename
                    .as_deref()
                    .is_some_and(|name| name.to_ascii_lowercase().ends_with(".ics"));
            let is_inline = classify_attachment_is_inline(
                &mime_type,
                disposition,
                has_explicit_filename,
                content_id.as_deref(),
                is_calendar,
                None,
            );

            let is_body_part = ((mime_type == "text/plain" || mime_type == "text/html")
                && disposition != PartDisposition::Attachment
                && filename.is_none())
                || (is_calendar && u64::from(body.basic.size) <= MAX_CALENDAR_ICS_BYTES);

            if is_body_part {
                let method = is_calendar
                    .then(|| {
                        find_param(&body.basic.parameter_list, "method")
                            .and_then(|m| m.parse::<ItipMethod>().ok())
                    })
                    .flatten();
                plan.body_sections.push(ImapBodySectionMeta {
                    section,
                    mime_type,
                    charset,
                    encoding,
                    is_calendar,
                    method,
                });
            } else {
                let resolved_name = filename.unwrap_or_else(|| {
                    fallback_attachment_filename(&section, &mime_type, is_inline, is_calendar)
                });
                plan.attachment_sections.push(ImapAttachmentSectionMeta {
                    section,
                    encoding,
                    filename: resolved_name,
                    mime_type,
                    byte_size: u64::from(body.basic.size),
                    content_id,
                    disposition,
                    has_explicit_filename,
                    is_inline,
                    is_calendar_invite: is_calendar,
                });
            }
        }
    }
}

pub struct SansIoClientDriver {
    client: ImapNextClient,
    tag_counter: u64,
    pending_events: VecDeque<ImapEvent>,
}

impl SansIoClientDriver {
    pub fn new(client: ImapNextClient) -> Self {
        Self {
            client,
            tag_counter: 0,
            pending_events: VecDeque::new(),
        }
    }

    pub fn feed_bytes(&mut self, bytes: &[u8]) {
        self.client.enqueue_input(bytes);
    }

    pub fn send_command_and_drain(&mut self, body: CommandBody<'static>) -> Vec<u8> {
        self.tag_counter += 1;
        let cmd = Command {
            tag: tag(&format!("A{}", self.tag_counter)),
            body,
        };
        let _ = self.client.enqueue_command(cmd);
        self.drain_output()
    }

    pub fn cancel_idle_and_drain(&mut self) -> Vec<u8> {
        let _ = self.client.set_idle_done();
        self.drain_output()
    }

    pub fn drain_output(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            match self.client.next() {
                Ok(event) => self.pending_events.push_back(event),
                Err(Interrupt::Io(Io::Output(bytes))) => out.extend(bytes),
                Err(Interrupt::Io(Io::NeedMoreInput)) | Err(Interrupt::Error(_)) => break,
            }
        }
        out
    }

    pub fn next_event(&mut self) -> Option<ImapEvent> {
        if let Some(ev) = self.pending_events.pop_front() {
            return Some(ev);
        }
        loop {
            match self.client.next() {
                Ok(event) => return Some(event),
                Err(Interrupt::Io(Io::Output(_))) => continue,
                Err(Interrupt::Io(Io::NeedMoreInput)) | Err(Interrupt::Error(_)) => return None,
            }
        }
    }
}

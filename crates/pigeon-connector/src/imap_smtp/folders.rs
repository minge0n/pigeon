use std::collections::BTreeSet;

use base64::Engine as _;
use base64::alphabet::IMAP_MUTF7;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use pigeon_core::model::{CollectionKind, FolderPath, RemoteCollection, SystemRole};
use unicode_normalization::UnicodeNormalization;

const MUTF7: GeneralPurpose = GeneralPurpose::new(
    &IMAP_MUTF7,
    GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_padding_mode(DecodePaddingMode::RequireNone)
        .with_decode_allow_trailing_bits(true),
);

/// The names mail programs give the system folders, by role and in order of preference. Names are
/// compared without case, spaces, and punctuation.
const ROLE_NAMES: [(SystemRole, &[&str]); 6] = [
    (
        SystemRole::Sent,
        &[
            "Sent",
            "Sent Messages",
            "Sent Items",
            "Sent Mail",
            "보낸편지함",
            "보낸메일함",
            "보낸메일",
            "보낸항목",
            "送信済み",
            "送信済みメール",
            "送信済みアイテム",
            "已发送",
            "已发送邮件",
            "已傳送",
            "寄件備份",
            "Gesendet",
            "Gesendete Objekte",
            "Gesendete Elemente",
            "Envoyés",
            "Messages envoyés",
            "Éléments envoyés",
            "Enviados",
            "Mensajes enviados",
            "Elementos enviados",
            "Itens enviados",
            "Mensagens enviadas",
            "Inviati",
            "Posta inviata",
            "Verzonden",
            "Verzonden items",
            "Отправленные",
            "Wysłane",
            "Skickat",
        ],
    ),
    (
        SystemRole::Drafts,
        &[
            "Drafts",
            "Draft",
            "임시보관함",
            "임시저장함",
            "임시저장",
            "下書き",
            "草稿",
            "草稿箱",
            "Entwürfe",
            "Brouillons",
            "Borradores",
            "Rascunhos",
            "Bozze",
            "Concepten",
            "Черновики",
            "Szkice",
            "Utkast",
        ],
    ),
    (
        SystemRole::Trash,
        &[
            "Trash",
            "Deleted Messages",
            "Deleted Items",
            "Bin",
            "휴지통",
            "지운편지함",
            "삭제된편지함",
            "삭제한메일",
            "ゴミ箱",
            "削除済みアイテム",
            "已删除",
            "已删除邮件",
            "垃圾桶",
            "Papierkorb",
            "Gelöschte Objekte",
            "Gelöschte Elemente",
            "Corbeille",
            "Éléments supprimés",
            "Papelera",
            "Elementos eliminados",
            "Lixeira",
            "Itens excluídos",
            "Cestino",
            "Posta eliminata",
            "Prullenbak",
            "Verwijderde items",
            "Корзина",
            "Удаленные",
            "Kosz",
            "Papperskorgen",
        ],
    ),
    (
        SystemRole::Spam,
        &[
            "Junk",
            "Spam",
            "Junk Email",
            "Bulk Mail",
            "스팸편지함",
            "스팸메일함",
            "스팸메일",
            "스팸함",
            "스팸",
            "정크메일",
            "迷惑メール",
            "垃圾邮件",
            "垃圾郵件",
            "Spamverdacht",
            "Courrier indésirable",
            "Indésirables",
            "Correo no deseado",
            "Lixo eletrônico",
            "Posta indesiderata",
            "Ongewenste e-mail",
            "Спам",
            "Skräppost",
        ],
    ),
    (
        SystemRole::Archive,
        &[
            "Archive",
            "Archives",
            "보관함",
            "보관편지함",
            "보관메일함",
            "アーカイブ",
            "归档",
            "封存",
            "Archiv",
            "Archivo",
            "Archivados",
            "Arquivo",
            "Arquivados",
            "Archivio",
            "Archief",
            "Архив",
            "Archiwum",
            "Arkiv",
        ],
    ),
    (SystemRole::AllMail, &["All Mail", "전체보관함"]),
];

/// The folder that Gmail keeps its system folders in, in either of its spellings.
const GMAIL_PARENTS: [&str; 2] = ["[Gmail]", "[Google Mail]"];

/// Reads a mailbox name as the server spells it (RFC 3501 §5.1.3). Text that is not valid
/// modified UTF-7 is shown as it is.
pub fn decode_mailbox_name(wire: &str) -> String {
    try_decode_mailbox_name(wire).unwrap_or_else(|| wire.to_string())
}

fn try_decode_mailbox_name(wire: &str) -> Option<String> {
    let mut name = String::with_capacity(wire.len());
    let mut rest = wire;
    while let Some(start) = rest.find('&') {
        name.push_str(&rest[..start]);
        let shifted = &rest[start + 1..];
        let end = shifted.find('-')?;
        let encoded = &shifted[..end];
        if encoded.is_empty() {
            name.push('&');
        } else {
            let bytes = MUTF7.decode(encoded).ok()?;
            let units: Vec<u16> = bytes
                .chunks(2)
                .map(|pair| Some(u16::from_be_bytes([pair[0], *pair.get(1)?])))
                .collect::<Option<_>>()?;
            name.push_str(&String::from_utf16(&units).ok()?);
        }
        rest = &shifted[end + 1..];
    }
    name.push_str(rest);
    Some(name)
}

/// Spells a name the way mailbox commands need it (RFC 3501 §5.1.3).
pub fn encode_mailbox_name(name: &str) -> String {
    let mut wire = String::with_capacity(name.len());
    let mut shifted: Vec<u8> = Vec::new();
    let flush = |shifted: &mut Vec<u8>, wire: &mut String| {
        if !shifted.is_empty() {
            wire.push('&');
            wire.push_str(&MUTF7.encode(&*shifted));
            wire.push('-');
            shifted.clear();
        }
    };
    for ch in name.chars() {
        if matches!(ch, ' '..='~') {
            flush(&mut shifted, &mut wire);
            wire.push(ch);
            if ch == '&' {
                wire.push('-');
            }
        } else {
            let mut units = [0; 2];
            for unit in ch.encode_utf16(&mut units) {
                shifted.extend(unit.to_be_bytes());
            }
        }
    }
    flush(&mut shifted, &mut wire);
    wire
}

/// The part of the server's name space that holds the user's own folders.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PersonalNamespace {
    /// Comes before the name of every folder but INBOX, for example `INBOX.`.
    pub prefix: String,
    pub delimiter: Option<char>,
}

impl PersonalNamespace {
    /// The wire name for a new top-level folder.
    pub fn wire_name(&self, folder: &str) -> String {
        format!("{}{}", self.prefix, encode_mailbox_name(folder))
    }
}

/// One `LIST` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedMailbox {
    pub wire_name: String,
    pub delimiter: Option<char>,
    pub special_use: Option<SystemRole>,
    pub is_selectable: bool,
}

/// Servers without `NAMESPACE` can still keep every folder below INBOX.
pub fn infer_namespace(listed: &[ListedMailbox]) -> PersonalNamespace {
    let delimiter = listed.iter().find_map(|mailbox| mailbox.delimiter);
    let prefix = match delimiter {
        Some(delimiter) => format!("INBOX{delimiter}"),
        None => return PersonalNamespace::default(),
    };
    let mut others = listed
        .iter()
        .filter(|mailbox| !mailbox.wire_name.eq_ignore_ascii_case("INBOX"))
        .peekable();
    let is_below_inbox = others.peek().is_some()
        && others.all(|mailbox| {
            mailbox
                .wire_name
                .get(..prefix.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(&prefix))
        });
    PersonalNamespace {
        prefix: if is_below_inbox {
            prefix
        } else {
            String::new()
        },
        delimiter,
    }
}

/// Turns the `LIST` replies into folders with readable names, their place in the tree, and at
/// most one folder for each role. `SPECIAL-USE` decides a role before any name does.
pub fn describe_folders(
    listed: &[ListedMailbox],
    namespace: &PersonalNamespace,
) -> Vec<RemoteCollection> {
    let mut folders: Vec<RemoteCollection> = listed
        .iter()
        .filter(|mailbox| mailbox.is_selectable)
        .map(|mailbox| describe_folder(mailbox, namespace))
        .collect();

    let mut taken: BTreeSet<&str> = BTreeSet::new();
    for folder in &mut folders {
        if let Some(role) = folder.system_role
            && !taken.insert(role.as_str())
        {
            folder.system_role = None;
        }
    }
    for (role, names) in ROLE_NAMES {
        if taken.contains(role.as_str()) {
            continue;
        }
        let named = names.iter().find_map(|name| {
            let name = comparable(name);
            folders.iter().position(|folder| {
                folder.system_role.is_none()
                    && can_hold_system_folder(&folder.path)
                    && comparable(&folder.display_name) == name
            })
        });
        if let Some(index) = named {
            folders[index].system_role = Some(role);
        }
    }
    folders
}

fn describe_folder(mailbox: &ListedMailbox, namespace: &PersonalNamespace) -> RemoteCollection {
    let is_inbox = mailbox.wire_name.eq_ignore_ascii_case("INBOX");
    let own_name = mailbox
        .wire_name
        .strip_prefix(namespace.prefix.as_str())
        .filter(|name| !name.is_empty() && !is_inbox)
        .unwrap_or(&mailbox.wire_name);
    let mut levels: Vec<String> = match mailbox.delimiter {
        Some(delimiter) => own_name.split(delimiter).map(decode_mailbox_name).collect(),
        None => vec![decode_mailbox_name(own_name)],
    };
    let display_name = levels.pop().unwrap_or_default();
    RemoteCollection {
        remote_id: mailbox.wire_name.clone(),
        display_name,
        kind: CollectionKind::ImapFolder,
        system_role: if is_inbox {
            Some(SystemRole::Inbox)
        } else {
            mailbox.special_use
        },
        path: FolderPath {
            parents: levels,
            delimiter: mailbox.delimiter,
        },
    }
}

fn can_hold_system_folder(path: &FolderPath) -> bool {
    match path.parents.as_slice() {
        [] => true,
        [parent] => GMAIL_PARENTS.contains(&parent.as_str()),
        _ => false,
    }
}

fn comparable(name: &str) -> String {
    name.nfc()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The folder Done files mail in.
pub fn archive_folder(folders: &[RemoteCollection]) -> Option<&RemoteCollection> {
    folder_with_role(folders, SystemRole::Archive)
        .or_else(|| folder_with_role(folders, SystemRole::AllMail))
}

pub fn folder_with_role(
    folders: &[RemoteCollection],
    role: SystemRole,
) -> Option<&RemoteCollection> {
    folders
        .iter()
        .find(|folder| folder.system_role == Some(role))
}

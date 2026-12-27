use std::collections::BTreeSet;

use gpui::SharedString;
use pigeon_core::model::{AccountId, Collection, SystemRole};

/// One line of an account's folder tree, from top to bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FolderRow {
    /// Names the line across launches, so a folder that was closed stays closed.
    pub(crate) key: String,
    pub(crate) name: SharedString,
    pub(crate) depth: usize,
    /// `None` for a level that only groups other folders.
    pub(crate) folder: Option<Collection>,
    pub(crate) has_children: bool,
    pub(crate) is_open: bool,
}

#[derive(Default)]
struct FolderNode {
    name: String,
    folder: Option<Collection>,
    children: Vec<FolderNode>,
}

impl FolderNode {
    fn child_mut(&mut self, name: &str) -> &mut FolderNode {
        let known = self.children.iter().position(|child| child.name == name);
        let index = known.unwrap_or_else(|| {
            self.children.push(FolderNode {
                name: name.to_string(),
                ..FolderNode::default()
            });
            self.children.len() - 1
        });
        &mut self.children[index]
    }

    fn role(&self) -> Option<SystemRole> {
        self.folder.as_ref()?.system_role
    }

    fn sort(&mut self) {
        self.children
            .sort_by_cached_key(|child| (role_rank(child.role()), child.name.to_lowercase()));
        for child in &mut self.children {
            child.sort();
        }
    }
}

fn role_rank(role: Option<SystemRole>) -> usize {
    match role {
        Some(SystemRole::Inbox) => 0,
        Some(SystemRole::Drafts) => 1,
        Some(SystemRole::Sent) => 2,
        Some(SystemRole::Archive) => 3,
        Some(SystemRole::Spam) => 4,
        Some(SystemRole::Trash) => 5,
        _ => 6,
    }
}

/// Servers name their own folders in many ways, so Pigeon shows one name for each.
pub(crate) fn folder_name(folder: &Collection) -> &str {
    match folder.system_role {
        Some(SystemRole::Inbox) => "Inbox",
        Some(SystemRole::Drafts) => "Drafts",
        Some(SystemRole::Sent) => "Sent",
        Some(SystemRole::Archive) => "Archive",
        Some(SystemRole::Spam) => "Spam",
        Some(SystemRole::Trash) => "Trash",
        _ => &folder.display_name,
    }
}

/// Folders that only repeat mail from other folders have no place of their own.
pub(crate) fn is_real_folder(folder: &Collection) -> bool {
    !matches!(
        folder.system_role,
        Some(SystemRole::AllMail | SystemRole::Starred | SystemRole::Snoozed)
    )
}

/// The folders of `account_id` as an indented list. `closed` holds the keys of the folders whose
/// children are hidden.
pub(crate) fn folder_rows(
    account_id: AccountId,
    collections: &[Collection],
    closed: &BTreeSet<String>,
) -> Vec<FolderRow> {
    let mut root = FolderNode::default();
    let folders = collections
        .iter()
        .filter(|folder| folder.account_id == account_id && is_real_folder(folder));
    for folder in folders {
        // Gmail files its own folders below "[Gmail]", which says nothing to the user.
        let parents: &[String] = match folder.system_role {
            Some(_) => &[],
            None => &folder.path.parents,
        };
        let parent = parents
            .iter()
            .fold(&mut root, |node, name| node.child_mut(name));
        parent.child_mut(&folder.display_name).folder = Some(folder.clone());
    }
    root.sort();

    let mut rows = Vec::new();
    push_rows(&root, &account_id.to_string(), 0, closed, &mut rows);
    rows
}

fn push_rows(
    node: &FolderNode,
    key: &str,
    depth: usize,
    closed: &BTreeSet<String>,
    rows: &mut Vec<FolderRow>,
) {
    for child in &node.children {
        let key = format!("{key}/{}", child.name);
        let is_open = !closed.contains(&key);
        let name = child.folder.as_ref().map_or(&*child.name, folder_name);
        rows.push(FolderRow {
            key: key.clone(),
            name: SharedString::from(name.to_string()),
            depth,
            folder: child.folder.clone(),
            has_children: !child.children.is_empty(),
            is_open,
        });
        if is_open {
            push_rows(child, &key, depth + 1, closed, rows);
        }
    }
}

#[cfg(test)]
mod tests {
    use pigeon_core::model::{CollectionId, CollectionKind, FolderPath};

    use super::*;

    fn folder(
        account_id: AccountId,
        name: &str,
        parents: &[&str],
        system_role: Option<SystemRole>,
    ) -> Collection {
        Collection {
            id: CollectionId::new_v7(),
            account_id,
            remote_id: name.to_string(),
            display_name: name.to_string(),
            kind: CollectionKind::ImapFolder,
            system_role,
            unread_threads: 0,
            total_threads: 0,
            imap_uid_validity: None,
            imap_uid_next: None,
            imap_highest_modseq: None,
            imap_min_synced_uid: None,
            path: FolderPath {
                parents: parents.iter().map(ToString::to_string).collect(),
                delimiter: Some('/'),
            },
        }
    }

    fn outline(rows: &[FolderRow]) -> Vec<String> {
        rows.iter()
            .map(|row| {
                let marker = if row.folder.is_none() { " (group)" } else { "" };
                format!("{}{}{marker}", "  ".repeat(row.depth), row.name)
            })
            .collect()
    }

    #[test]
    fn folders_nest_by_path_with_system_folders_first() {
        let account_id = AccountId::new_v7();
        let collections = [
            folder(account_id, "2026", &["여행", "영수증"], None),
            folder(account_id, "work", &[], None),
            folder(
                account_id,
                "Junk E-mail",
                &["[Gmail]"],
                Some(SystemRole::Spam),
            ),
            folder(account_id, "INBOX", &[], Some(SystemRole::Inbox)),
            folder(
                account_id,
                "All Mail",
                &["[Gmail]"],
                Some(SystemRole::AllMail),
            ),
            folder(account_id, "Archive", &[], Some(SystemRole::Archive)),
            folder(account_id, "2024", &["Archive"], None),
            folder(account_id, "Bills", &[], None),
            folder(AccountId::new_v7(), "Someone else's", &[], None),
        ];

        let open = folder_rows(account_id, &collections, &BTreeSet::new());
        assert_eq!(
            outline(&open),
            [
                "Inbox",
                "Archive",
                "  2024",
                "Spam",
                "Bills",
                "work",
                "여행 (group)",
                "  영수증 (group)",
                "    2026",
            ]
        );

        let travel = open.iter().find(|row| row.name == "여행").expect("row");
        assert!(travel.has_children);
        let closed = BTreeSet::from([travel.key.clone()]);
        let rows = folder_rows(account_id, &collections, &closed);
        assert_eq!(rows.last().map(|row| row.name.as_ref()), Some("여행"));
        assert_eq!(rows.len(), open.len() - 2);
    }
}

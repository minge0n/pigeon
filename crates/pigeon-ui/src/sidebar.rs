use gpui::{
    AnyElement, ClickEvent, Context, MouseButton, MouseDownEvent, Pixels, Point, SharedString,
    Window, div, prelude::*, px,
};
use noon::{
    Dot, HoverFade, Icon, IconName, MotionExt, NoonAppExt, ProjectHue, ToastTone, TypeScale,
    mix_srgb, tabular_nums,
};
use pigeon_core::model::{Account, AccountId, InboxFilterMode, SystemRole};

use crate::actions::SyncNow;
use crate::bridge::{BackendError, MailUiBackend, ThreadListQuery, UndoReceipt};
use crate::folder_actions::DraggedThreads;
use crate::folder_picker::folder_icon;
use crate::folder_tree::{FolderRow, folder_rows};
use crate::preferences::Preferences;
use crate::thread_list::MailFolder;
use crate::thread_list_triage::conversations;
use crate::workspace::PigeonWorkspace;
use crate::workspace_menu::{MenuPlacement, MenuSpec};

const SIDEBAR_ROW_HEIGHT: f32 = 30.0;
const FOLDER_INDENT: f32 = 14.0;

/// The button that shows or hides the folders below one.
struct Disclosure {
    key: String,
    is_open: bool,
}

struct SidebarRow {
    id: SharedString,
    icon: AnyElement,
    label: SharedString,
    count: Option<usize>,
    active: bool,
    checked: bool,
    depth: usize,
    disclosure: Option<Disclosure>,
    /// `None` for a line that only groups folders.
    folder: Option<MailFolder>,
    account: Option<AccountId>,
}

fn account_name(account: &Account) -> SharedString {
    let name = account.display_name.trim();
    if name.is_empty() {
        account.primary_email.clone().into()
    } else {
        name.to_string().into()
    }
}

fn mark_folder_read(
    backend: &dyn MailUiBackend,
    folder: MailFolder,
    account: Option<AccountId>,
) -> Result<Vec<UndoReceipt>, BackendError> {
    let scope = folder.scope(account);
    if !matches!(folder, MailFolder::Starred | MailFolder::Pinned) {
        return backend.mark_scope_all_read(scope);
    }
    let query = ThreadListQuery {
        scope,
        inbox_filter: InboxFilterMode::ActiveAndDoneInline,
        ..ThreadListQuery::default()
    };
    backend
        .list_threads(&query)
        .into_iter()
        .filter(|thread| folder.keeps(thread) && thread.unread_count > 0)
        .map(|thread| backend.set_thread_unread(thread.id, false))
        .collect()
}

impl PigeonWorkspace {
    fn open_folder_menu(
        &mut self,
        folder: MailFolder,
        account: Option<AccountId>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut entries = vec![MenuSpec::item(
            "Mark All as Read",
            IconName::Mail,
            move |this, _, cx| this.mark_all_read(folder, account, cx),
        )];
        let emptied = match self.role_of(folder) {
            Some(role @ SystemRole::Trash) => Some(("Empty Trash…", role)),
            Some(role @ SystemRole::Spam) => Some(("Empty Spam…", role)),
            _ => None,
        };
        if let Some((label, role)) = emptied {
            let owner = match folder {
                MailFolder::Collection(account_id, _) => Some(account_id),
                _ => account,
            };
            entries.push(
                MenuSpec::item(label, IconName::Trash, move |this, window, cx| {
                    this.ask_to_empty(role, owner, window, cx)
                })
                .danger(),
            );
        }
        entries.extend([
            MenuSpec::Separator,
            MenuSpec::item("Sync All Accounts", IconName::RefreshCw, |this, _, cx| {
                this.sync_now(cx)
            })
            .shortcut(SyncNow),
        ]);
        self.open_menu(MenuPlacement::At(position), None, entries, window, cx);
    }

    fn mark_all_read(
        &mut self,
        folder: MailFolder,
        account: Option<AccountId>,
        cx: &mut Context<Self>,
    ) {
        let backend = self.backend.clone();
        cx.spawn(async move |this, cx| {
            let marked = cx
                .background_executor()
                .spawn(async move { mark_folder_read(backend.as_ref(), folder, account) })
                .await;
            this.update(cx, |this, cx| {
                match marked {
                    Ok(receipts) if receipts.is_empty() => {
                        this.push_toast("No unread mail here", ToastTone::Default, false, cx)
                    }
                    Ok(receipts) => {
                        let label = format!("{} marked as read", conversations(receipts.len()));
                        let results = receipts.into_iter().map(Ok).collect();
                        this.record_results(results, label.into(), cx);
                    }
                    Err(err) => this.push_toast(err.to_string(), ToastTone::Error, false, cx),
                }
                this.reload_snapshot(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn folder_count(&self, folder: MailFolder) -> Option<usize> {
        let counts = &self.folder_counts;
        let count = match folder {
            MailFolder::Inbox => counts.active_inbox,
            MailFolder::Snoozed => counts.snoozed,
            MailFolder::Drafts => counts.drafts,
            MailFolder::Spam => counts.spam,
            MailFolder::Collection(_, collection_id) => self
                .collections
                .iter()
                .find(|collection| collection.id == collection_id)
                .map_or(0, |collection| match collection.system_role {
                    Some(SystemRole::Spam | SystemRole::Drafts) => collection.total_threads,
                    _ => collection.unread_threads,
                } as usize),
            _ => 0,
        };
        (count > 0).then_some(count)
    }

    fn render_sidebar_row(
        &self,
        row: SidebarRow,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.noon().colors;
        let SidebarRow {
            id,
            icon,
            label,
            count,
            active,
            checked,
            depth,
            disclosure,
            folder,
            account,
        } = row;
        let selector = id.clone();
        let fade = SharedString::from(format!("{id}-fade"));
        let destination = folder.and_then(|folder| self.destination_of(folder, account));
        let row = div()
            .id(id)
            .debug_selector(move || selector.to_string())
            .h(px(SIDEBAR_ROW_HEIGHT))
            .flex_shrink_0()
            .mx(px(8.0))
            .pl(px(8.0 + FOLDER_INDENT * depth as f32))
            .pr(px(8.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .rounded(px(noon::Radius::SM))
            .text_size(px(TypeScale::SM))
            .when(active, |el| el.font_weight(noon::FontWeight::MEDIUM))
            .cursor_pointer()
            .on_click(
                cx.listener(move |this, _: &ClickEvent, window, cx| on_click(this, window, cx)),
            )
            .when_some(folder, |el, folder| {
                el.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        this.open_folder_menu(folder, account, event.position, window, cx)
                    }),
                )
            })
            .when_some(destination, |el, destination| {
                el.can_drop(move |dragged, _, _| {
                    dragged
                        .downcast_ref::<DraggedThreads>()
                        .is_some_and(|threads| destination.accepts(threads.account_id))
                })
                .drag_over::<DraggedThreads>(move |style, threads, _, _| {
                    if destination.accepts(threads.account_id) {
                        style.bg(colors.info.soft).text_color(colors.text_1)
                    } else {
                        style
                    }
                })
                .on_drop(cx.listener(
                    move |this, threads: &DraggedThreads, window, cx| {
                        this.drop_threads(threads, destination, window, cx)
                    },
                ))
            })
            .child(
                div()
                    .w(px(16.0))
                    .flex_shrink_0()
                    .flex()
                    .justify_center()
                    .child(icon),
            )
            .child(div().flex_1().min_w_0().truncate().child(label))
            .when(checked, |el| {
                el.child(Icon::new(IconName::Check).size(14.0).color(colors.text_2))
            })
            .when_some(count, |el, count| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .font_features(tabular_nums())
                        .child(count.to_string()),
                )
            })
            .when_some(disclosure, |el, disclosure| {
                el.child(self.render_disclosure(disclosure, cx))
            });
        HoverFade::new(fade, row, active, move |row, emphasis| {
            let strength = if checked { 1.0 } else { emphasis.strongest() };
            row.bg(mix_srgb(
                colors.surface_2,
                emphasis.selected,
                colors.tint.opacity(emphasis.hover),
            ))
            .text_color(mix_srgb(colors.text_1, strength, colors.text_2))
        })
    }

    fn render_disclosure(&self, disclosure: Disclosure, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let Disclosure { key, is_open } = disclosure;
        let selector = format!("disclosure-{key}");
        let spring = SharedString::from(format!("disclosure-chevron-{key}"));
        div()
            .id(SharedString::from(selector.clone()))
            .debug_selector(move || selector.clone())
            .flex_shrink_0()
            .size(px(20.0))
            .mr(px(-4.0))
            .rounded(px(noon::Radius::XS))
            .flex()
            .items_center()
            .justify_center()
            .hover(|style| style.bg(colors.surface_3))
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                toggle_folder(&key, is_open, cx);
            }))
            .child(div().size(px(14.0)).spring_to(
                spring,
                if is_open { 90.0 } else { 0.0 },
                move |el, degrees| {
                    el.child(
                        Icon::new(IconName::ChevronRight)
                            .size(14.0)
                            .color(colors.text_3)
                            .rotate(degrees),
                    )
                },
            ))
            .into_any_element()
    }

    /// The account's own folders. With one account the shared list above already has its Inbox,
    /// Sent, Spam, and the like.
    fn account_folders(&self, account: &Account, cx: &Context<Self>) -> Vec<FolderRow> {
        let closed = &Preferences::global(cx).closed_folders;
        let lists_all = self.mail_accounts.len() > 1;
        folder_rows(account.id, &self.collections, closed)
            .into_iter()
            .filter(|row| {
                let role = row.folder.as_ref().and_then(|folder| folder.system_role);
                lists_all || role.is_none() || row.has_children
            })
            .collect()
    }

    fn render_account_folders(&self, account: &Account, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let colors = cx.noon().colors;
        let account_id = account.id;
        let rows = self.account_folders(account, cx);
        if rows.is_empty() {
            return Vec::new();
        }
        let section_key = account_id.to_string();
        let is_open = !Preferences::global(cx)
            .closed_folders
            .contains(&section_key);
        let heading = self.render_account_heading(account_name(account), section_key, is_open, cx);
        let mut elements = vec![heading];
        if !is_open {
            return elements;
        }
        for row in rows {
            let folder = row
                .folder
                .as_ref()
                .map(|folder| MailFolder::Collection(account_id, folder.id));
            let active = folder == Some(self.mail.folder);
            let id = match &row.folder {
                Some(folder) => format!("label-{}", folder.id),
                None => format!("group-{}", row.key),
            };
            let role = row.folder.as_ref().and_then(|folder| folder.system_role);
            let (key, is_open) = (row.key.clone(), row.is_open);
            let element = self.render_sidebar_row(
                SidebarRow {
                    id: id.into(),
                    icon: Icon::new(folder_icon(role))
                        .size(16.0)
                        .color(if active { colors.text_1 } else { colors.text_3 })
                        .into_any_element(),
                    label: row.name,
                    count: folder.and_then(|folder| self.folder_count(folder)),
                    active,
                    checked: false,
                    depth: row.depth,
                    disclosure: row.has_children.then_some(Disclosure {
                        key: row.key,
                        is_open: row.is_open,
                    }),
                    folder,
                    account: None,
                },
                move |this, window, cx| match folder {
                    Some(folder) => this.set_folder(folder, None, window, cx),
                    None => toggle_folder(&key, is_open, cx),
                },
                cx,
            );
            elements.push(element.into_any_element());
        }
        elements
    }

    fn render_account_heading(
        &self,
        name: SharedString,
        key: String,
        is_open: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let toggled = key.clone();
        div()
            .id(SharedString::from(format!("folders-of-{key}")))
            .pl(px(16.0))
            .pr(px(12.0))
            .pt(px(14.0))
            .pb(px(6.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .text_size(px(TypeScale::XS2))
            .font_weight(noon::FontWeight::MEDIUM)
            .text_color(colors.text_3)
            .cursor_pointer()
            .hover(|style| style.text_color(colors.text_1))
            .on_click(
                cx.listener(move |_, _: &ClickEvent, _, cx| toggle_folder(&toggled, is_open, cx)),
            )
            .child(div().flex_1().min_w_0().truncate().child(name))
            .child(self.render_disclosure(Disclosure { key, is_open }, cx))
            .into_any_element()
    }

    fn render_section_label(
        &self,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.noon().colors;
        div()
            .px(px(16.0))
            .pt(px(14.0))
            .pb(px(6.0))
            .text_size(px(TypeScale::XS2))
            .font_weight(noon::FontWeight::MEDIUM)
            .text_color(colors.text_3)
            .child(label)
    }

    pub(crate) fn render_mail_sidebar(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let current_folder = self.mail.folder;
        let current_account = self.mail.account_filter;

        let column = div()
            .id("mail-sidebar")
            .size_full()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .pb(px(12.0));
        if self.mail_accounts.is_empty() {
            return column.into_any_element();
        }
        let mut column = column.child(self.render_section_label("Accounts", cx));

        let unified_active = current_account.is_none();
        column = column.child(
            self.render_sidebar_row(
                SidebarRow {
                    id: "account-unified".into(),
                    icon: Icon::new(IconName::Layers)
                        .size(16.0)
                        .color(colors.text_2)
                        .into_any_element(),
                    label: "All accounts".into(),
                    count: None,
                    active: false,
                    checked: unified_active,
                    depth: 0,
                    disclosure: None,
                    folder: Some(MailFolder::Inbox),
                    account: None,
                },
                |this, window, cx| this.set_folder(MailFolder::Inbox, None, window, cx),
                cx,
            ),
        );
        for account in self.mail_accounts.clone() {
            let account_id: AccountId = account.id;
            column = column.child(
                self.render_sidebar_row(
                    SidebarRow {
                        id: SharedString::from(format!("account-{account_id}")),
                        icon: Dot::project(ProjectHue::from_hex(account.accent_color_hex))
                            .size(8.0)
                            .into_any_element(),
                        label: account_name(&account),
                        count: None,
                        active: false,
                        checked: current_account == Some(account_id),
                        depth: 0,
                        disclosure: None,
                        folder: Some(MailFolder::Inbox),
                        account: Some(account_id),
                    },
                    move |this, window, cx| {
                        this.set_folder(MailFolder::Inbox, Some(account_id), window, cx)
                    },
                    cx,
                ),
            );
        }

        column = column.child(self.render_section_label("Folders", cx));
        for folder in MailFolder::UNIFIED {
            let active = current_folder == folder;
            column = column.child(
                self.render_sidebar_row(
                    SidebarRow {
                        id: SharedString::from(format!("folder-{}", folder.label())),
                        icon: Icon::new(folder.icon())
                            .size(16.0)
                            .color(if active { colors.text_1 } else { colors.text_3 })
                            .into_any_element(),
                        label: folder.label().into(),
                        count: self.folder_count(folder),
                        active,
                        checked: false,
                        depth: 0,
                        disclosure: None,
                        folder: Some(folder),
                        account: None,
                    },
                    move |this, window, cx| this.set_folder(folder, None, window, cx),
                    cx,
                ),
            );
        }

        for account in self.mail_accounts.clone() {
            column = column.children(self.render_account_folders(&account, cx));
        }
        column.into_any_element()
    }
}

fn toggle_folder(key: &str, is_open: bool, cx: &mut Context<PigeonWorkspace>) {
    Preferences::update(cx, |preferences| {
        if is_open {
            preferences.closed_folders.insert(key.to_string());
        } else {
            preferences.closed_folders.remove(key);
        }
    });
    cx.notify();
}

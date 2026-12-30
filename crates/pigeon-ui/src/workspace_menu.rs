use std::rc::Rc;

use gpui::{
    Action, AnyElement, ClickEvent, ClipboardItem, Context, MouseButton, Pixels, Point,
    SharedString, Window, deferred, div, prelude::*,
};
use noon::{ContextMenu, IconName, MenuEntry, MenuEntryItem, ToastTone, step_menu_index};
use pigeon_core::model::ThreadId;

use crate::actions::{CTX_POPOVER, ConfirmItem, SelectNextItem, SelectPrevItem};
use crate::shortcuts;
use crate::workspace::{Overlay, PigeonWorkspace};

const MENU_SCRIM_LAYER: usize = 65;
const MENU_WIDTH: f32 = 252.0;

type MenuCommand = Rc<dyn Fn(&mut PigeonWorkspace, &mut Window, &mut Context<PigeonWorkspace>)>;

pub(crate) struct MenuItemSpec {
    label: SharedString,
    icon: IconName,
    /// The menu shows the keys that run this.
    shortcut: Option<Box<dyn Action>>,
    is_danger: bool,
    is_disabled: bool,
    run: MenuCommand,
}

pub(crate) enum MenuSpec {
    Item(MenuItemSpec),
    Separator,
}

impl MenuSpec {
    pub(crate) fn item(
        label: impl Into<SharedString>,
        icon: IconName,
        run: impl Fn(&mut PigeonWorkspace, &mut Window, &mut Context<PigeonWorkspace>) + 'static,
    ) -> Self {
        Self::Item(MenuItemSpec {
            label: label.into(),
            icon,
            shortcut: None,
            is_danger: false,
            is_disabled: false,
            run: Rc::new(run),
        })
    }

    pub(crate) fn shortcut(mut self, action: impl Action) -> Self {
        if let Self::Item(item) = &mut self {
            item.shortcut = Some(Box::new(action));
        }
        self
    }

    pub(crate) fn danger(mut self) -> Self {
        if let Self::Item(item) = &mut self {
            item.is_danger = true;
        }
        self
    }

    pub(crate) fn disabled(mut self, is_disabled: bool) -> Self {
        if let Self::Item(item) = &mut self {
            item.is_disabled = is_disabled;
        }
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum MenuPlacement {
    At(Point<Pixels>),
    /// Hangs from the reader toolbar's More button, which draws the panel itself.
    ReaderOverflow,
}

/// The one open menu of the workspace: a context menu, or the reader's overflow menu.
pub struct WorkspaceMenu {
    pub(crate) placement: MenuPlacement,
    pub(crate) entries: Vec<MenuSpec>,
    pub(crate) highlighted: Option<usize>,
    /// The thread row the menu acts on, which stays outlined while the menu is open.
    pub(crate) thread: Option<ThreadId>,
}

impl PigeonWorkspace {
    pub(crate) fn open_menu(
        &mut self,
        placement: MenuPlacement,
        thread: Option<ThreadId>,
        entries: Vec<MenuSpec>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.overlay = Some(Overlay::Menu(WorkspaceMenu {
            placement,
            entries,
            highlighted: None,
            thread,
        }));
        // The press that opened the menu would otherwise focus the element behind it.
        window.prevent_default();
        cx.stop_propagation();
        self.focus_primary(window, cx);
        cx.notify();
    }

    fn open_workspace_menu(&self) -> Option<&WorkspaceMenu> {
        match &self.overlay {
            Some(Overlay::Menu(menu)) => Some(menu),
            _ => None,
        }
    }

    pub fn open_menu_labels(&self) -> Option<Vec<SharedString>> {
        let menu = self.open_workspace_menu()?;
        Some(
            menu.entries
                .iter()
                .filter_map(|entry| match entry {
                    MenuSpec::Item(item) => Some(item.label.clone()),
                    MenuSpec::Separator => None,
                })
                .collect(),
        )
    }

    pub(crate) fn menu_thread(&self) -> Option<ThreadId> {
        self.open_workspace_menu()?.thread
    }

    /// The rows of the open menu, if it is the one shown at `placement`.
    pub(crate) fn menu_entries(
        &self,
        placement: MenuPlacement,
        cx: &mut Context<Self>,
    ) -> Option<Vec<MenuEntry>> {
        let menu = self
            .open_workspace_menu()
            .filter(|menu| menu.placement == placement)?;
        let entries = menu.entries.iter().enumerate();
        Some(
            entries
                .map(|(index, entry)| match entry {
                    MenuSpec::Separator => MenuEntry::separator(),
                    MenuSpec::Item(item) => {
                        let mut row = MenuEntryItem::new(("menu-item", index), item.label.clone())
                            .icon(item.icon)
                            .danger(item.is_danger)
                            .disabled(item.is_disabled)
                            .active(menu.highlighted == Some(index))
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                this.run_menu_entry(index, window, cx)
                            }));
                        let keys = item.shortcut.as_deref();
                        if let Some(keys) = keys.and_then(|it| shortcuts::hint(it, cx)) {
                            row = row.shortcut(keys);
                        }
                        MenuEntry::item(row)
                    }
                })
                .collect(),
        )
    }

    fn move_menu_highlight(&mut self, direction: i8, cx: &mut Context<Self>) {
        let Some(menu) = self.open_workspace_menu() else {
            return;
        };
        let steps: Vec<MenuEntry> = menu
            .entries
            .iter()
            .map(|entry| match entry {
                MenuSpec::Separator => MenuEntry::separator(),
                MenuSpec::Item(item) => MenuEntry::item(
                    MenuEntryItem::new("step", item.label.clone()).disabled(item.is_disabled),
                ),
            })
            .collect();
        let next = step_menu_index(&steps, menu.highlighted, direction);
        if let Some(Overlay::Menu(menu)) = &mut self.overlay {
            menu.highlighted = next;
            cx.notify();
        }
    }

    fn run_menu_entry(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let command = self
            .open_workspace_menu()
            .and_then(|menu| match menu.entries.get(index) {
                Some(MenuSpec::Item(item)) if !item.is_disabled => Some(item.run.clone()),
                _ => None,
            });
        if let Some(command) = command {
            self.close_overlay(window, cx);
            command(self, window, cx);
        }
    }

    /// A clear layer over the window. It holds the keyboard focus, and a press on it closes the
    /// menu and does nothing else, like the area outside a native menu.
    pub(crate) fn render_menu_overlay(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let placement = self.open_workspace_menu()?.placement;
        let panel = match placement {
            MenuPlacement::At(position) => self.menu_entries(placement, cx).map(|entries| {
                ContextMenu::new(entries)
                    .width(MENU_WIDTH)
                    .dense(true)
                    .at(position)
            }),
            MenuPlacement::ReaderOverflow => None,
        };
        let close = |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
            cx.stop_propagation();
            this.close_overlay(window, cx);
        };
        let scrim = div()
            .id("menu-scrim")
            .key_context(CTX_POPOVER)
            .track_focus(&self.popover_focus)
            .absolute()
            .inset_0()
            .occlude()
            .on_action(cx.listener(|this, _: &SelectPrevItem, _, cx| {
                this.move_menu_highlight(-1, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectNextItem, _, cx| {
                this.move_menu_highlight(1, cx);
            }))
            .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| {
                let highlighted = this.open_workspace_menu().and_then(|menu| menu.highlighted);
                if let Some(index) = highlighted {
                    this.run_menu_entry(index, window, cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| close(this, window, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, window, cx| close(this, window, cx)),
            );
        let overlay = div()
            .track_focus(&self.overlay_focus)
            .absolute()
            .inset_0()
            .child(scrim)
            .children(panel);
        Some(
            deferred(overlay)
                .with_priority(MENU_SCRIM_LAYER)
                .into_any_element(),
        )
    }

    pub(crate) fn copy_text(
        &mut self,
        text: impl Into<String>,
        confirmation: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.into()));
        self.push_toast(confirmation, ToastTone::Default, false, cx);
    }
}

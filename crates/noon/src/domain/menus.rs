use gpui::{
    Anchor, AnyElement, App, ClickEvent, ElementId, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, Point, RenderOnce, SharedString, Styled, Window, anchored, deferred,
    div, px,
};

use crate::components::kbd::Kbd;
use crate::components::menu::{MenuItem, MenuLabel, MenuSeparator};
use crate::components::popover::PopoverSurface;
use crate::icons::{Icon, IconName};
use crate::theme::NoonAppExt;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

const MENU_LAYER: usize = 70;
const DROPDOWN_GAP_PX: f32 = 6.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MenuAlign {
    #[default]
    Start,
    End,
}

pub struct MenuEntryItem {
    pub id: ElementId,
    pub label: SharedString,
    pub icon: Option<IconName>,
    pub leading: Option<AnyElement>,
    pub shortcut: Option<SharedString>,
    pub key_char: Option<char>,
    pub checked: Option<bool>,
    pub active: bool,
    pub danger: bool,
    pub disabled: bool,
    pub has_submenu: bool,
    pub on_click: Option<ClickHandler>,
}

impl MenuEntryItem {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            leading: None,
            shortcut: None,
            key_char: None,
            checked: None,
            active: false,
            danger: false,
            disabled: false,
            has_submenu: false,
            on_click: None,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn leading(mut self, element: impl IntoElement) -> Self {
        self.leading = Some(element.into_any_element());
        self
    }

    pub fn shortcut(mut self, shortcut: impl Into<SharedString>) -> Self {
        self.shortcut = Some(shortcut.into());
        self
    }

    pub fn key_char(mut self, ch: char) -> Self {
        self.key_char = Some(ch.to_ascii_lowercase());
        self
    }

    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = Some(checked);
        self
    }

    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    pub fn danger(mut self, danger: bool) -> Self {
        self.danger = danger;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn has_submenu(mut self, has_submenu: bool) -> Self {
        self.has_submenu = has_submenu;
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

pub enum MenuEntry {
    Item(MenuEntryItem),
    Separator,
    Label(SharedString),
}

impl MenuEntry {
    pub fn item(item: MenuEntryItem) -> Self {
        Self::Item(item)
    }

    pub fn separator() -> Self {
        Self::Separator
    }

    pub fn label(label: impl Into<SharedString>) -> Self {
        Self::Label(label.into())
    }
}

pub fn step_menu_index(entries: &[MenuEntry], from: Option<usize>, dir: i8) -> Option<usize> {
    let items: Vec<(usize, bool)> = entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| match entry {
            MenuEntry::Item(it) => Some((idx, !it.disabled)),
            _ => None,
        })
        .collect();
    if items.is_empty() {
        return None;
    }
    let count = items.len();
    let current_pos = from.and_then(|target| items.iter().position(|(idx, _)| *idx == target));
    let start = match current_pos {
        Some(pos) => pos as isize,
        None => {
            if dir >= 0 {
                -1
            } else {
                count as isize
            }
        }
    };
    let step_dir: isize = if dir >= 0 { 1 } else { -1 };
    for offset in 1..=count {
        let pos = (start + step_dir * offset as isize).rem_euclid(count as isize) as usize;
        if items[pos].1 {
            return Some(items[pos].0);
        }
    }
    None
}

fn render_entries(entries: Vec<MenuEntry>, width_px: f32, dense: bool, cx: &App) -> AnyElement {
    let colors = cx.noon().colors;
    let mut surface = PopoverSurface::new().width(width_px);
    if dense {
        surface = surface.max_height(None);
    }

    for entry in entries {
        match entry {
            MenuEntry::Separator => {
                surface = surface.child(MenuSeparator::new());
            }
            MenuEntry::Label(text) => {
                surface = surface.child(MenuLabel::new(text));
            }
            MenuEntry::Item(item) => {
                let mut row = MenuItem::new(item.id, item.label)
                    .active(item.active)
                    .selected(item.checked.unwrap_or(false))
                    .danger(item.danger)
                    .disabled(item.disabled)
                    .dense(dense);

                if let Some(leading) = item.leading {
                    row = row.leading(leading);
                } else if let Some(icon) = item.icon {
                    let icon_color = if item.danger {
                        colors.danger.text
                    } else if item.checked.unwrap_or(false) {
                        colors.text_1
                    } else {
                        colors.text_2
                    };
                    row = row.leading(Icon::new(icon).size(15.0).color(icon_color));
                }

                if let Some(shortcut) = item.shortcut {
                    row = row.hint(Kbd::new(shortcut));
                }

                if item.checked == Some(true) {
                    row = row.trailing(Icon::new(IconName::Check).size(15.0).color(colors.text_1));
                } else if item.has_submenu {
                    row = row.trailing(
                        Icon::new(IconName::ChevronRight)
                            .size(14.0)
                            .color(colors.text_3),
                    );
                }

                if let Some(handler) = item.on_click {
                    row = row.on_click(move |event, window, cx| handler(event, window, cx));
                }

                surface = surface.child(row);
            }
        }
    }

    div()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(surface)
        .into_any_element()
}

#[derive(IntoElement)]
pub struct ContextMenu {
    entries: Vec<MenuEntry>,
    submenu: Option<Vec<MenuEntry>>,
    width_px: f32,
    submenu_width_px: f32,
    position: Option<Point<Pixels>>,
    dense: bool,
}

impl ContextMenu {
    pub fn new(entries: Vec<MenuEntry>) -> Self {
        Self {
            entries,
            submenu: None,
            width_px: 248.0,
            submenu_width_px: 232.0,
            position: None,
            dense: false,
        }
    }

    pub fn width(mut self, width_px: f32) -> Self {
        self.width_px = width_px.max(160.0);
        self
    }

    pub fn submenu(mut self, entries: Vec<MenuEntry>) -> Self {
        self.submenu = Some(entries);
        self
    }

    pub fn submenu_width(mut self, width_px: f32) -> Self {
        self.submenu_width_px = width_px.max(160.0);
        self
    }

    pub fn at(mut self, position: Point<Pixels>) -> Self {
        self.position = Some(position);
        self
    }

    pub fn dense(mut self, dense: bool) -> Self {
        self.dense = dense;
        self
    }
}

impl RenderOnce for ContextMenu {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let root_surface = render_entries(self.entries, self.width_px, self.dense, cx);
        let content: AnyElement = if let Some(sub) = self.submenu {
            div()
                .flex()
                .items_start()
                .gap(px(4.0))
                .child(root_surface)
                .child(render_entries(sub, self.submenu_width_px, self.dense, cx))
                .into_any_element()
        } else {
            root_surface
        };

        if let Some(pos) = self.position {
            deferred(
                anchored()
                    .position(pos)
                    .snap_to_window_with_margin(px(8.0))
                    .child(content),
            )
            .with_priority(MENU_LAYER)
            .into_any_element()
        } else {
            content
        }
    }
}

#[derive(IntoElement)]
pub struct DropdownMenu {
    trigger: AnyElement,
    entries: Vec<MenuEntry>,
    open: bool,
    align: MenuAlign,
    width_px: f32,
    dense: bool,
}

impl DropdownMenu {
    pub fn new(trigger: impl IntoElement, entries: Vec<MenuEntry>) -> Self {
        Self {
            trigger: trigger.into_any_element(),
            entries,
            open: false,
            align: MenuAlign::Start,
            width_px: 248.0,
            dense: false,
        }
    }

    pub fn open(mut self, open: bool) -> Self {
        self.open = open;
        self
    }

    pub fn align(mut self, align: MenuAlign) -> Self {
        self.align = align;
        self
    }

    pub fn width(mut self, width_px: f32) -> Self {
        self.width_px = width_px.max(160.0);
        self
    }

    pub fn dense(mut self, dense: bool) -> Self {
        self.dense = dense;
        self
    }
}

impl RenderOnce for DropdownMenu {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut container = div().relative().flex().flex_col().child(self.trigger);

        if self.open {
            let panel = render_entries(self.entries, self.width_px, self.dense, cx);
            let (slot, corner) = match self.align {
                MenuAlign::Start => (div().left_0(), Anchor::TopLeft),
                MenuAlign::End => (div().right_0(), Anchor::TopRight),
            };
            container = container.child(
                slot.absolute().bottom_0().child(
                    deferred(
                        anchored()
                            .anchor(corner)
                            .snap_to_window_with_margin(px(8.0))
                            .child(div().pt(px(DROPDOWN_GAP_PX)).child(panel)),
                    )
                    .with_priority(MENU_LAYER),
                ),
            );
        }

        container
    }
}

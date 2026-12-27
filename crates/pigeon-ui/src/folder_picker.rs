use std::collections::BTreeSet;

use gpui::{
    App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, Render, ScrollHandle,
    SharedString, Subscription, Window, prelude::*,
};
use noon::IconName;
use pigeon_core::model::{AccountId, Collection, CollectionId, SystemRole};

use crate::actions::{SelectNextItem, SelectPrevItem};
use crate::folder_tree::folder_rows;
use crate::palette::{PickerRow, picker_empty, picker_list, picker_surface};
use crate::text_input::{TextInput, TextInputEvent};

const PATH_SEPARATOR: &str = " › ";

pub(crate) fn folder_icon(role: Option<SystemRole>) -> IconName {
    match role {
        Some(SystemRole::Inbox) => IconName::Inbox,
        Some(SystemRole::Archive) => IconName::Archive,
        Some(SystemRole::Sent) => IconName::ArrowUpRight,
        Some(SystemRole::Drafts) => IconName::FileText,
        Some(SystemRole::Spam) => IconName::AlertCircle,
        Some(SystemRole::Trash) => IconName::Trash,
        _ => IconName::Folder,
    }
}

/// Mail the user wrote stays in Sent and Drafts, so nothing else can be filed there.
pub(crate) fn takes_mail(role: Option<SystemRole>) -> bool {
    !matches!(role, Some(SystemRole::Sent | SystemRole::Drafts))
}

struct FolderChoice {
    id: CollectionId,
    label: SharedString,
    icon: IconName,
}

pub(crate) enum FolderPickerEvent {
    Dismissed,
    Picked(CollectionId),
}

/// Finds a folder of one account by typing part of its name.
pub struct FolderPicker {
    input: Entity<TextInput>,
    choices: Vec<FolderChoice>,
    matches: Vec<usize>,
    highlighted: usize,
    scroll: ScrollHandle,
    _subscription: Subscription,
}

impl EventEmitter<FolderPickerEvent> for FolderPicker {}

impl FolderPicker {
    /// Offers the folders of `account_id`, except `current`, where the mail already is.
    pub(crate) fn new(
        account_id: AccountId,
        collections: &[Collection],
        current: Option<CollectionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut path: Vec<SharedString> = Vec::new();
        let mut choices = Vec::new();
        for row in folder_rows(account_id, collections, &BTreeSet::new()) {
            path.truncate(row.depth);
            path.push(row.name.clone());
            let folder = row
                .folder
                .filter(|folder| Some(folder.id) != current && takes_mail(folder.system_role));
            if let Some(folder) = folder {
                choices.push(FolderChoice {
                    id: folder.id,
                    label: path.join(PATH_SEPARATOR).into(),
                    icon: folder_icon(folder.system_role),
                });
            }
        }

        let input =
            cx.new(|cx| TextInput::new("Move to folder…", window, cx).with_borderless(true));
        let subscription = cx.subscribe_in(&input, window, Self::on_input_event);
        Self {
            input,
            matches: (0..choices.len()).collect(),
            choices,
            highlighted: 0,
            scroll: ScrollHandle::new(),
            _subscription: subscription,
        }
    }

    pub fn matched_labels(&self) -> Vec<SharedString> {
        self.matches
            .iter()
            .map(|index| self.choices[*index].label.clone())
            .collect()
    }

    fn refilter(&mut self, query: &str) {
        let query = query.trim();
        let mut scored: Vec<(u32, usize)> = self
            .choices
            .iter()
            .enumerate()
            .filter_map(|(index, choice)| {
                if query.is_empty() {
                    return Some((0, index));
                }
                noon::utils::choseong::match_score(&choice.label, query).map(|score| (score, index))
            })
            .collect();
        scored.sort_by_key(|(score, index)| (std::cmp::Reverse(*score), *index));
        self.matches = scored.into_iter().map(|(_, index)| index).collect();
        self.highlighted = 0;
        self.scroll.scroll_to_item(0);
    }

    fn on_input_event(
        &mut self,
        _: &Entity<TextInput>,
        event: &TextInputEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed(text) => {
                self.refilter(text);
                cx.notify();
            }
            TextInputEvent::Submitted(_) => self.pick_highlighted(cx),
            TextInputEvent::Cancelled => cx.emit(FolderPickerEvent::Dismissed),
            TextInputEvent::TabPressed
            | TextInputEvent::BackTabPressed
            | TextInputEvent::BackspaceOnEmpty => {}
        }
    }

    fn pick_highlighted(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.matches.get(self.highlighted) {
            cx.emit(FolderPickerEvent::Picked(self.choices[*index].id));
        }
    }

    fn move_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(last) = self.matches.len().checked_sub(1) else {
            return;
        };
        self.highlighted = self.highlighted.saturating_add_signed(delta).min(last);
        self.scroll.scroll_to_item(self.highlighted);
        cx.notify();
    }
}

impl Focusable for FolderPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Render for FolderPicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<_> = self
            .matches
            .iter()
            .enumerate()
            .map(|(position, index)| {
                let choice = &self.choices[*index];
                PickerRow {
                    id: SharedString::from(format!("folder-choice-{}", choice.id)),
                    icon: choice.icon,
                    label: choice.label.clone(),
                    shortcut: None,
                    is_highlighted: position == self.highlighted,
                }
                .render(cx)
                .on_mouse_move(cx.listener(move |this, _, _, cx| {
                    if this.highlighted != position {
                        this.highlighted = position;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.highlighted = position;
                    this.pick_highlighted(cx);
                }))
            })
            .collect();
        let list = if rows.is_empty() {
            picker_empty("No folder has that name", cx)
        } else {
            picker_list("folder-choices", &self.scroll, rows)
        };
        picker_surface(IconName::Folder, &self.input, list, cx)
            .on_action(cx.listener(|this, _: &SelectPrevItem, _, cx| this.move_highlight(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNextItem, _, cx| this.move_highlight(1, cx)))
    }
}

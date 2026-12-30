use gpui::{AnyElement, App, ClickEvent, Context, SharedString, Task, Window, div, prelude::*, px};
use noon::{IconButton, IconName, MotionDuration, MotionExt, NoonAppExt};
use pigeon_ai::AiCapability;

use crate::actions::{ToggleAiChat, ToggleMyDayDrawer};
use crate::chrome::toolbar_button;
use crate::pane_divider::{PaneDivider, PaneEdge, PaneResize};
use crate::preferences::Preferences;
use crate::thread_list_width::{LIST_MIN_WIDTH_PX, READER_MIN_WIDTH_PX};
use crate::workspace::{MY_DAY_WIDTH, PigeonWorkspace, SIDEBAR_WIDTH};
use crate::{ai, shortcuts};

const AI_CHAT_WIDTH: f32 = 340.0;
/// The narrowest room beside the rail in which AI Chat gets its full width.
const ROOMY_CONTENT_WIDTH: f32 = 720.0;
/// The narrowest room beside the rail that fits a conversation list and a reader.
const CROWDED_CONTENT_WIDTH: f32 = LIST_MIN_WIDTH_PX + READER_MIN_WIDTH_PX;
const RAIL_MIN_WIDTH: f32 = 280.0;
const RAIL_MAX_WIDTH: f32 = 560.0;

const DIVIDER: PaneDivider = PaneDivider {
    id: "right-rail-divider",
    label: "Right sidebar width",
    edge: PaneEdge::Left,
    resize: |workspace| &mut workspace.rail.resize,
    width: PigeonWorkspace::rail_width,
    save: PigeonWorkspace::save_rail_width,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RailContent {
    MyDay,
    AiChat,
}

/// The panel at the right edge. My Day and AI Chat share it, so the reader never has to make room
/// for both.
pub(crate) struct RightRail {
    open: Option<RailContent>,
    /// Stays visible while the rail closes.
    leaving: Option<RailContent>,
    /// Counts the changes, so that each one plays its transition and the first frame none.
    generation: u64,
    previous_width: f32,
    closing: Task<()>,
    /// Whether the sidebar closed to make room, and nobody opened or closed it since.
    displaced_sidebar: bool,
    resize: Option<PaneResize>,
}

impl RightRail {
    pub(crate) fn new(open: Option<RailContent>) -> Self {
        Self {
            open,
            leaving: None,
            generation: 0,
            previous_width: 0.0,
            closing: Task::ready(()),
            displaced_sidebar: false,
            resize: None,
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open.is_some()
    }

    pub(crate) fn shows(&self, content: RailContent) -> bool {
        self.open == Some(content)
    }

    /// Leaves the sidebar to the user from now on.
    pub(crate) fn forget_sidebar(&mut self) {
        self.displaced_sidebar = false;
    }
}

impl PigeonWorkspace {
    pub(crate) fn rail_width(&self, window: &Window, cx: &App) -> f32 {
        match self.rail.open {
            Some(content) => self.width_of(content, window, cx),
            None => 0.0,
        }
    }

    fn width_of(&self, content: RailContent, window: &Window, cx: &App) -> f32 {
        let sidebar = if self.sidebar.open {
            SIDEBAR_WIDTH
        } else {
            0.0
        };
        let room = window.viewport_size().width / px(1.0) - sidebar;
        let held = self.rail.resize.as_ref().and_then(|resize| resize.width);
        if let Some(chosen) = held.or(Preferences::global(cx).right_rail_width) {
            return chosen
                .min(RAIL_MAX_WIDTH)
                .min(room - CROWDED_CONTENT_WIDTH)
                .max(RAIL_MIN_WIDTH);
        }
        match content {
            RailContent::AiChat if room - AI_CHAT_WIDTH >= ROOMY_CONTENT_WIDTH => AI_CHAT_WIDTH,
            RailContent::AiChat | RailContent::MyDay => MY_DAY_WIDTH,
        }
    }

    fn save_rail_width(&mut self, width: Option<f32>, window: &mut Window, cx: &mut Context<Self>) {
        if width.is_none() {
            self.rail.previous_width = self.rail_width(window, cx);
            self.rail.generation += 1;
        }
        Preferences::update(cx, |preferences| preferences.right_rail_width = width);
    }

    /// `None` while the rail is closed.
    pub(crate) fn render_rail_divider(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let width = self.rail_width(window, cx);
        let is_held = self.rail.resize.is_some();
        self.rail
            .is_open()
            .then(|| DIVIDER.render(width, is_held, cx))
    }

    pub(crate) fn show_in_rail(
        &mut self,
        content: Option<RailContent>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.rail.open == content {
            return;
        }
        self.rail.previous_width = self.rail_width(window, cx);
        self.rail.resize = None;
        self.rail.generation += 1;
        self.rail.leaving = self.rail.open.filter(|_| content.is_none());
        self.rail.open = content;
        self.make_room_for_chat(window, cx);
        self.rail.closing = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(MotionDuration::PANEL).await;
            this.update(cx, |this, cx| {
                this.rail.leaving = None;
                cx.notify();
            })
            .ok();
        });
        let is_my_day_open = content == Some(RailContent::MyDay);
        Preferences::update(cx, |preferences| preferences.my_day_open = is_my_day_open);
        cx.notify();
    }

    /// A window too small for the sidebar and AI Chat shows only the chat, until it goes again.
    /// This is not a choice of the user, so it is not saved. My Day takes no room from the sidebar.
    fn make_room_for_chat(&mut self, window: &Window, cx: &App) {
        if !self.rail.shows(RailContent::AiChat) {
            if std::mem::take(&mut self.rail.displaced_sidebar) {
                self.sidebar.set_open(true);
            }
        } else if self.sidebar.open && self.content_width(window, cx) < CROWDED_CONTENT_WIDTH {
            self.sidebar.set_open(false);
            self.rail.displaced_sidebar = true;
        }
    }

    pub(crate) fn toggle_my_day(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_closing = self.rail.shows(RailContent::MyDay);
        let replaces_chat = self.rail.shows(RailContent::AiChat);
        self.show_in_rail((!is_closing).then_some(RailContent::MyDay), window, cx);
        if replaces_chat {
            self.focus_primary(window, cx);
        } else {
            self.ensure_valid_focus(window, cx);
        }
    }

    /// Forgets the chat and stops its answer.
    pub(crate) fn drop_ai_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(chat) = self.ai_chat.take() else {
            return;
        };
        chat.update(cx, |chat, cx| chat.stop(cx));
        if self.rail.shows(RailContent::AiChat) {
            self.show_in_rail(None, window, cx);
        }
        self.rail.leaving = None;
        self.focus_primary(window, cx);
    }

    /// The buttons for My Day and AI Chat. The open rail carries both in the place where the
    /// toolbar beside it had them, so neither moves.
    pub(crate) fn render_rail_toggles(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let chat = ai::offers(AiCapability::SidebarChat, cx).then(|| {
            let button = toolbar_button("toggle-ai-chat", IconName::Chat)
                .active(self.rail.shows(RailContent::AiChat))
                .tooltip("AI Chat")
                .when_some(shortcuts::hint(&ToggleAiChat, cx), IconButton::shortcut)
                .on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.toggle_ai_chat(window, cx)),
                );
            div()
                .debug_selector(|| "toggle-ai-chat".to_string())
                .child(button)
        });
        let my_day = toolbar_button("toggle-my-day", IconName::CalendarClock)
            .active(self.rail.shows(RailContent::MyDay))
            .tooltip("My Day")
            .when_some(
                shortcuts::hint(&ToggleMyDayDrawer, cx),
                IconButton::shortcut,
            )
            .on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.toggle_my_day(window, cx)),
            );
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(4.0))
            .children(chat)
            .child(
                div()
                    .debug_selector(|| "toggle-my-day".to_string())
                    .child(my_day),
            )
    }

    /// How many buttons the rail puts into the toolbar beside it.
    pub(crate) fn rail_toggle_count(&self, cx: &Context<Self>) -> usize {
        match self.rail.is_open() {
            true => 0,
            false => 1 + usize::from(ai::offers(AiCapability::SidebarChat, cx)),
        }
    }

    pub(crate) fn render_right_rail(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let shown = self.rail.open.or(self.rail.leaving);
        let width = self.rail_width(window, cx);
        let from = match self.rail.generation {
            0 => width,
            _ => self.rail.previous_width,
        };
        let content = shown.map(|shown| {
            let (id, content) = match shown {
                RailContent::MyDay => ("my-day-panel", self.render_my_day(window, cx)),
                RailContent::AiChat => ("ai-chat-panel", self.render_ai_chat(cx)),
            };
            div()
                .debug_selector(move || id.to_string())
                .w(px(self.width_of(shown, window, cx)))
                .h_full()
                .child(content)
        });
        div()
            .h_full()
            .flex_shrink_0()
            .when(self.rail.is_open(), |el| {
                el.border_l_1().border_color(colors.border)
            })
            .child(
                div()
                    .h_full()
                    .bg(colors.bg_sidebar)
                    .children(content)
                    .width_transition(
                        SharedString::from(format!("right-rail-{}", self.rail.generation)),
                        from,
                        width,
                        MotionDuration::PANEL,
                    ),
            )
            .into_any_element()
    }
}

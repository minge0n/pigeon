use gpui::{
    AnyElement, App, ClickEvent, Context, Div, KeyDownEvent, MouseButton, Pixels, Point,
    ScrollHandle, SharedString, Stateful, Window, div, point, prelude::*, px,
};
use noon::{
    Button, ButtonSize, FontWeight, Icon, IconButton, IconName, Kbd, MotionDuration, MotionExt,
    NoonAppExt, NoonColors, ProgressBar, ProgressSize, Radius, Segment, SegmentedControl,
    SegmentedSize, Spinner, TypeScale, tabular_nums,
};
use pigeon_core::model::{AccountId, Collection, SyncProgress, SyncState};

use crate::actions::{
    ComposeNew, CreateEvent, OpenSettings, SyncNow, ToggleCommandPalette, ToggleSidebar,
    ToggleTheme,
};
use crate::composer::ComposeRequest;
use crate::folder_tree::folder_name;
use crate::settings::SettingsTab;
use crate::shortcuts;
use crate::theme::{ThemeMode, toggle_appearance};
use crate::updater_ui::render_update_banner;
use crate::windows::show_settings;
use crate::workspace::{PigeonWorkspace, SIDEBAR_WIDTH, WorkspaceMode};

/// Every pane starts with a toolbar of this height, so one hairline runs across the window.
pub const TOOLBAR_HEIGHT: f32 = 44.0;
/// Room for the window buttons that macOS draws into a toolbar. Other systems have a title bar.
pub const TRAFFIC_LIGHT_SAFE_ZONE: f32 = if cfg!(target_os = "macos") { 84.0 } else { 0.0 };
pub const TOOLBAR_BUTTON_SIZE: f32 = 28.0;
const TRAFFIC_LIGHT_DIAMETER: f32 = 14.0;
const TRAFFIC_LIGHT_X: f32 = 16.0;
const FOOTER_HEIGHT: f32 = 40.0;
/// Puts the sync bar below the label, which stays in the middle of the footer.
const SYNC_BAR_BOTTOM: f32 = 6.0;
const FULL_SEARCH_PILL_MIN_WIDTH: f32 = 640.0;

/// Centers the 14 px window buttons in the toolbar.
pub fn traffic_light_position() -> Point<Pixels> {
    point(
        px(TRAFFIC_LIGHT_X),
        px((TOOLBAR_HEIGHT - TRAFFIC_LIGHT_DIAMETER) / 2.0),
    )
}

/// Where the content of a toolbar starts at the left edge of a window. `margin` is what it keeps
/// where there are no window buttons.
pub(crate) fn leading_inset(window: &Window, margin: f32) -> f32 {
    if window.is_fullscreen() {
        margin
    } else {
        TRAFFIC_LIGHT_SAFE_ZONE.max(margin)
    }
}

/// A pane toolbar. Empty space moves the window, and a double-click runs the titlebar action.
pub fn toolbar(id: &'static str, colors: NoonColors) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_string())
        .h(px(TOOLBAR_HEIGHT))
        .flex_shrink_0()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(8.0))
        .border_b_1()
        .border_color(colors.border)
        .on_mouse_down(MouseButton::Left, |event, window, _| {
            if event.click_count == 2 {
                window.titlebar_double_click();
            } else {
                window.start_window_move();
            }
        })
}

/// The top of a composer, editor or viewer window: room for the window buttons, and its title in
/// the middle.
pub(crate) fn window_titlebar(
    id: &'static str,
    title: impl Into<SharedString>,
    window: &Window,
    cx: &App,
) -> Stateful<Div> {
    toolbar(id, cx.noon().colors)
        .justify_center()
        .px(px(leading_inset(window, 0.0)))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(TypeScale::SM))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title.into()),
        )
}

/// Holds toolbar controls so a press on them never starts a window drag.
pub fn toolbar_group() -> Div {
    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap(px(2.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

/// Scrolls a list up or down the way the keys of a page do. Returns whether `event` was such a key.
pub(crate) fn scroll_with_key(scroll: &ScrollHandle, event: &KeyDownEvent, line: f32) -> bool {
    let page = scroll.bounds().size.height - px(line);
    let end = scroll.max_offset().y;
    let distance = match event.keystroke.key.as_str() {
        "up" => px(-line),
        "down" => px(line),
        "pageup" => -page,
        "pagedown" => page,
        "home" => -end,
        "end" => end,
        _ => return false,
    };
    let offset = scroll.offset();
    let y = (offset.y - distance).clamp(-end, px(0.0));
    scroll.set_offset(point(offset.x, y));
    true
}

pub fn toolbar_button(id: &'static str, icon: IconName) -> IconButton {
    IconButton::new(id, icon)
        .size(TOOLBAR_BUTTON_SIZE)
        .icon_size(16.0)
}

/// The name of the folder that a server calls `raw`.
pub(crate) fn folder_label(
    collections: &[Collection],
    account: Option<AccountId>,
    raw: &str,
) -> String {
    let known = collections
        .iter()
        .filter(|folder| account.is_none_or(|account| folder.account_id == account))
        .find(|folder| folder.remote_id == raw || folder.display_name == raw);
    match known {
        Some(folder) => folder_name(folder).to_string(),
        None if raw.eq_ignore_ascii_case("inbox") => "Inbox".to_string(),
        None => raw.to_string(),
    }
}

fn grouped(count: u32) -> String {
    let digits = count.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// What is syncing and how far it is, apart, so that a narrow line can cut the first and keep the
/// second.
fn sync_progress_parts(
    progress: Option<&SyncProgress>,
    folder_label: impl Fn(&str) -> String,
) -> (String, Option<String>) {
    let folder = progress.and_then(|progress| progress.folder.as_deref());
    let amount = progress.and_then(|progress| match progress.total_messages {
        Some(total) if total > 0 => Some(format!(
            "· {} / {}",
            grouped(progress.synced_messages.min(total)),
            grouped(total)
        )),
        _ if progress.folders_total > 0 => Some(format!(
            "({}/{})",
            progress.folders_done.min(progress.folders_total),
            progress.folders_total
        )),
        _ => None,
    });
    let subject = match (folder, &amount) {
        (Some(folder), _) => format!("Syncing {}", folder_label(folder)),
        (None, Some(_)) => "Syncing".to_string(),
        (None, None) => "Syncing…".to_string(),
    };
    (subject, amount)
}

pub(crate) fn sync_progress_label(
    progress: Option<&SyncProgress>,
    folder_label: impl Fn(&str) -> String,
) -> String {
    match sync_progress_parts(progress, folder_label) {
        (subject, Some(amount)) => format!("{subject} {amount}"),
        (subject, None) => subject,
    }
}

fn sync_state_label(state: Option<&SyncState>) -> &'static str {
    match state {
        Some(SyncState::Syncing { .. }) => "Syncing…",
        Some(SyncState::AuthRequired { .. }) => "Sign-in required",
        Some(SyncState::Error { .. }) => "Sync failed",
        Some(SyncState::Backoff { .. }) => "Retrying soon",
        Some(SyncState::Idle) | None => "Up to date",
    }
}

/// What the button that switches between light and dark shows, and what it says.
pub(crate) fn appearance_switch(cx: &App) -> (IconName, &'static str) {
    if ThemeMode::current(cx).is_dark() {
        (IconName::Sun, "Switch to light appearance")
    } else {
        (IconName::Moon, "Switch to dark appearance")
    }
}

impl PigeonWorkspace {
    pub(crate) fn content_width(&self, window: &Window, cx: &App) -> f32 {
        let mut width = window.viewport_size().width / px(1.0);
        if self.sidebar.open {
            width -= SIDEBAR_WIDTH;
        }
        (width - self.rail_width(window, cx)).max(0.0)
    }

    fn render_mode_switch(&self, full_width: bool, cx: &mut Context<Self>) -> SegmentedControl {
        let segment = |id: &'static str, label: &'static str, mode: WorkspaceMode| {
            Segment::new(id, label).active(self.mode == mode).on_click(
                cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.set_mode(mode, window, cx)
                }),
            )
        };
        SegmentedControl::new("mode-switch")
            .size(SegmentedSize::Sm)
            .full_width(full_width)
            .segment(segment("mode-mail", "Mail", WorkspaceMode::Mail))
            .segment(segment(
                "mode-calendar",
                "Calendar",
                WorkspaceMode::Calendar,
            ))
    }

    fn render_sidebar_toggle(&self, cx: &mut Context<Self>) -> IconButton {
        toolbar_button("toggle-sidebar", IconName::PanelLeft)
            .tooltip(if self.sidebar.open {
                "Hide sidebar"
            } else {
                "Show sidebar"
            })
            .when_some(shortcuts::hint(&ToggleSidebar, cx), IconButton::shortcut)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_sidebar(cx)))
    }

    /// What the button at the top of the sidebar makes in the current mode, and its shortcut.
    fn creation(&self, cx: &App) -> (&'static str, IconName, Option<SharedString>) {
        match self.mode {
            WorkspaceMode::Mail => {
                let keys = shortcuts::hint(&ComposeNew, cx);
                ("New Mail", IconName::SquarePen, keys)
            }
            WorkspaceMode::Calendar => {
                let keys = shortcuts::hint(&CreateEvent, cx);
                ("New Event", IconName::Plus, keys)
            }
        }
    }

    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.mode {
            WorkspaceMode::Mail => self.open_composer(ComposeRequest::New, cx),
            WorkspaceMode::Calendar => self.on_create_event(&CreateEvent, window, cx),
        }
    }

    fn render_create_button(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (label, icon, keys) = self.creation(cx);
        div().debug_selector(|| "create".to_string()).child(
            Button::primary("create", label)
                .size(ButtonSize::Sm)
                .block(true)
                .leading_icon(icon)
                .when_some(keys, Button::kbd)
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.create(window, cx))),
        )
    }

    fn render_collapsed_create_button(&self, cx: &mut Context<Self>) -> IconButton {
        let (label, icon, keys) = self.creation(cx);
        toolbar_button("create", icon)
            .tooltip(label)
            .when_some(keys, IconButton::shortcut)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.create(window, cx)))
    }

    /// Goes first in the leftmost content toolbar. While the sidebar is collapsed it clears the
    /// window buttons and carries the sidebar's controls.
    pub(crate) fn render_leading_toolbar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let generation = self.sidebar.generation;
        let safe_zone = leading_inset(window, 12.0);
        let target = if self.sidebar.open { 0.0 } else { safe_zone };
        let from = if generation == 0 {
            target
        } else {
            safe_zone - target
        };
        let mut items = vec![
            div()
                .h_full()
                .width_transition(
                    SharedString::from(format!("traffic-light-gap-{generation}")),
                    from,
                    target,
                    MotionDuration::PANEL,
                )
                .into_any_element(),
        ];
        if !self.sidebar.open {
            items.push(
                toolbar_group()
                    .gap(px(6.0))
                    .debug_selector(|| "collapsed-toolbar-controls".to_string())
                    .child(self.render_sidebar_toggle(cx))
                    .child(self.render_mode_switch(false, cx))
                    .child(self.render_collapsed_create_button(cx))
                    .fade_in(
                        SharedString::from(format!("collapsed-controls-{generation}")),
                        MotionDuration::PANEL,
                    )
                    .into_any_element(),
            );
        }
        items
    }

    /// Goes last in the rightmost content toolbar.
    pub(crate) fn render_trailing_toolbar(
        &self,
        toolbar_width: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        toolbar_group()
            .gap(px(4.0))
            .child(if toolbar_width >= FULL_SEARCH_PILL_MIN_WIDTH {
                self.render_palette_pill(cx)
            } else {
                toolbar_button("palette-trigger", IconName::Search)
                    .tooltip("Run a command")
                    .when_some(
                        shortcuts::hint(&ToggleCommandPalette, cx),
                        IconButton::shortcut,
                    )
                    .on_click(
                        cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.open_palette(window, cx)
                        }),
                    )
                    .into_any_element()
            })
            .when(!self.rail.is_open(), |el| {
                el.child(self.render_rail_toggles(cx))
            })
    }

    fn render_palette_pill(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        div()
            .id("palette-trigger")
            .flex()
            .items_center()
            .gap(px(8.0))
            .h(px(TOOLBAR_BUTTON_SIZE))
            .w(px(176.0))
            .pl(px(10.0))
            .pr(px(5.0))
            .rounded(px(Radius::FULL))
            .border_1()
            .border_color(colors.border)
            .text_size(px(TypeScale::XS))
            .text_color(colors.text_3)
            .cursor_pointer()
            .hover(|style| style.border_color(colors.border_strong))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.open_palette(window, cx)))
            .child(Icon::new(IconName::Search).size(12.0).color(colors.text_3))
            .child(div().flex_1().min_w_0().truncate().child("Commands"))
            .children(shortcuts::hint(&ToggleCommandPalette, cx).map(Kbd::new))
            .into_any_element()
    }

    /// The state of the sync in words, and how much of it is done when that is known.
    fn render_sync_status(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        let progress = self.sync_progress.as_ref().filter(|_| self.is_syncing());
        let (subject, amount) = if self.is_syncing() {
            sync_progress_parts(progress, |raw| folder_label(&self.collections, None, raw))
        } else {
            let mut states = self.sync_states.values();
            let problem = states.find(|state| !matches!(state, SyncState::Idle));
            (sync_state_label(problem).to_string(), None)
        };
        let label = match &amount {
            Some(amount) => format!("{subject} {amount}"),
            None => subject.clone(),
        };
        let bar = progress.and_then(SyncProgress::fraction).map(|fraction| {
            div()
                .debug_selector(|| "sync-progress-bar".to_string())
                .absolute()
                .bottom(px(SYNC_BAR_BOTTOM))
                .left_0()
                .right_0()
                .child(ProgressBar::new(fraction).size(ProgressSize::Sm))
        });
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .items_center()
            .child(
                div()
                    .debug_selector(move || label)
                    .min_w_0()
                    .flex()
                    .gap(px(3.0))
                    .text_size(px(TypeScale::XS2))
                    .text_color(colors.text_3)
                    .child(div().min_w_0().truncate().child(subject))
                    .children(amount.map(|amount| {
                        div()
                            .flex_shrink_0()
                            .font_features(tabular_nums())
                            .child(amount)
                    })),
            )
            .children(bar)
    }

    /// The bar already shows that a sync runs, so its room goes to the label.
    fn render_sync_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.is_syncing() {
            let button = toolbar_button("sync-now", IconName::RefreshCw)
                .icon_size(14.0)
                .tooltip("Sync all accounts")
                .when_some(shortcuts::hint(&SyncNow, cx), IconButton::shortcut)
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.sync_now(cx)));
            return Some(button.into_any_element());
        }
        let has_bar = self
            .sync_progress
            .as_ref()
            .is_some_and(|progress| progress.fraction().is_some());
        (!has_bar).then(|| {
            div()
                .size(px(TOOLBAR_BUTTON_SIZE))
                .flex()
                .items_center()
                .justify_center()
                .child(Spinner::new().size(14.0))
                .into_any_element()
        })
    }

    fn render_sidebar_footer(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        let (theme_icon, theme_hint) = appearance_switch(cx);
        div()
            .debug_selector(|| "sidebar-footer".to_string())
            .h(px(FOOTER_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(2.0))
            .pl(px(16.0))
            .pr(px(8.0))
            .border_t_1()
            .border_color(colors.border)
            .child(self.render_sync_status(cx))
            .children(self.render_sync_button(cx))
            .child(
                toolbar_button("toggle-theme", theme_icon)
                    .icon_size(14.0)
                    .tooltip(theme_hint)
                    .when_some(shortcuts::hint(&ToggleTheme, cx), IconButton::shortcut)
                    .on_click(|_, _, cx| toggle_appearance(cx)),
            )
            .child(
                toolbar_button("open-settings", IconName::Settings)
                    .icon_size(14.0)
                    .tooltip("Settings")
                    .when_some(shortcuts::hint(&OpenSettings, cx), IconButton::shortcut)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        show_settings(this.backend.clone(), SettingsTab::General, cx)
                    })),
            )
    }

    pub(crate) fn render_sidebar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let body = match self.mode {
            WorkspaceMode::Mail => self.render_mail_sidebar(window, cx),
            WorkspaceMode::Calendar => self.render_calendar_sidebar(window, cx),
        };
        let colors = cx.noon().colors;
        let controls = if self.sidebar.open {
            toolbar_group().child(self.render_sidebar_toggle(cx))
        } else {
            div()
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                toolbar("sidebar-toolbar", colors)
                    .pl(px(leading_inset(window, 12.0)))
                    .pr(px(8.0))
                    .justify_end()
                    .child(controls),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .pt(px(12.0))
                    .child(self.render_create_button(cx))
                    .child(
                        div()
                            .debug_selector(|| "mode-switcher".to_string())
                            .child(self.render_mode_switch(true, cx)),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(div().size_full().child(body).fade_in(
                        SharedString::from(format!("sidebar-mode-{}", self.mode_generation)),
                        MotionDuration::SETTLE,
                    )),
            )
            .children(
                render_update_banner(cx)
                    .map(|banner| div().flex_shrink_0().px(px(12.0)).py(px(8.0)).child(banner)),
            )
            .child(self.render_sidebar_footer(cx))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_names_the_folder_and_the_best_known_amount() {
        let label = |progress: SyncProgress| {
            sync_progress_label(Some(&progress), |raw| folder_label(&[], None, raw))
        };
        let inbox = SyncProgress {
            folder: Some("INBOX".to_string()),
            ..SyncProgress::default()
        };

        assert_eq!(
            label(SyncProgress {
                synced_messages: 420,
                total_messages: Some(2140),
                folders_done: 2,
                folders_total: 6,
                ..inbox.clone()
            }),
            "Syncing Inbox · 420 / 2,140"
        );
        assert_eq!(
            label(SyncProgress {
                folders_done: 2,
                folders_total: 6,
                ..inbox.clone()
            }),
            "Syncing Inbox (2/6)"
        );
        assert_eq!(
            label(SyncProgress {
                synced_messages: 1_234_567,
                total_messages: Some(1_000_000),
                ..SyncProgress::default()
            }),
            "Syncing · 1,000,000 / 1,000,000"
        );
        assert_eq!(label(inbox), "Syncing Inbox");
        assert_eq!(sync_progress_label(None, str::to_string), "Syncing…");
    }
}

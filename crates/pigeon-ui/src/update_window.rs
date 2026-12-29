use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Bounds, Context, Entity, FocusHandle, Focusable, Hsla, KeyDownEvent, Pixels,
    Render, ScrollHandle, SharedString, Size, Subscription, Window, WindowOptions, canvas, div,
    fill, point, prelude::*, px, size,
};
use noon::{
    Button, ButtonSize, FontWeight, NoonAppExt, PigeonMark, ProgressBar, ProgressSize, Radius,
    Spinner, TypeScale, tabular_nums,
};
use pigeon_updater::{IncompatibleMailbox, RELEASES_PAGE_URL, UpdateError};
use semver::Version;

use crate::actions::{
    CTX_UPDATE, CloseWindow, ConfirmItem, Dismiss, NextControl, OpenSettings, PrevControl,
};
use crate::bridge::MailUiBackend;
use crate::chrome::window_titlebar;
use crate::lifecycle::follow_activation;
use crate::release_notes::{ReleaseNote, parse_release_notes, render_release_notes};
use crate::secondary_windows::{SubjectWindow, WindowSubject, show_window, with_window_actions};
use crate::settings::SettingsTab;
use crate::updater_ui::{UpdateStatus, UpdaterController, megabytes, percent};
use crate::visit::close_window;
use crate::windows::{find_window, show_settings, window_options};

const WINDOW_SIZE: Size<Pixels> = size(px(540.0), px(460.0));
const WINDOW_MIN_SIZE: Size<Pixels> = size(px(460.0), px(360.0));
const GUTTER: f32 = 20.0;
const LINE_SCROLL_PX: f32 = 40.0;
const THUMB_WIDTH: f32 = 5.0;
const THUMB_INSET: f32 = 3.0;
/// Keeps the thumb out of the rounded corners.
const THUMB_END_INSET: f32 = Radius::MD;
const THUMB_MIN_LENGTH: f32 = 28.0;

/// What is new in an update, how far it got, and what the user can do about it.
pub struct UpdateWindow {
    backend: Arc<dyn MailUiBackend>,
    controller: Entity<UpdaterController>,
    root_focus: FocusHandle,
    notes: Vec<ReleaseNote>,
    /// The version that `notes` are about.
    notes_version: Option<Version>,
    scroll: ScrollHandle,
    _subscriptions: [Subscription; 2],
}

/// Opens the update window, or brings it forward.
pub fn show_update_window(cx: &mut App) {
    open_update_window(true, cx);
}

/// Shows an update that nobody asked for. The keyboard stays where the user is typing.
pub(crate) fn offer_update(cx: &mut App) {
    if find_window::<UpdateWindow>(cx).is_none() {
        open_update_window(false, cx);
    }
}

fn open_update_window(takes_focus: bool, cx: &mut App) {
    let Some((controller, backend)) =
        UpdaterController::global(cx).zip(UpdaterController::backend(cx))
    else {
        return;
    };
    show_window(
        Some(WindowSubject::Update),
        move |cx| update_window_options(takes_focus, cx),
        move |window, cx| UpdateWindow::new(backend, controller, window, cx),
        cx,
    )
    .detach();
}

fn update_window_options(takes_focus: bool, cx: &App) -> WindowOptions {
    let options = window_options("Software Update", WINDOW_SIZE, true, cx);
    WindowOptions {
        focus: options.focus && takes_focus,
        window_min_size: Some(WINDOW_MIN_SIZE),
        is_minimizable: false,
        ..options
    }
}

struct Headline {
    title: SharedString,
    detail: SharedString,
    is_problem: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StepState {
    Ready,
    /// Something else has to finish first.
    Waiting,
    Running,
}

struct Step {
    label: SharedString,
    state: StepState,
    act: Rc<dyn Fn(&mut App)>,
}

impl UpdateWindow {
    fn new(
        backend: Arc<dyn MailUiBackend>,
        controller: Entity<UpdaterController>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        follow_activation(window, cx);
        let root_focus = cx.focus_handle();
        root_focus.focus(window, cx);
        let status = cx.observe(&controller, |this, _, cx| {
            this.refresh_notes(cx);
            cx.notify();
        });
        // A button that goes away takes the focus with it, and no key would reach the window.
        let focus_lost =
            cx.on_focus_lost(window, |this, window, cx| this.root_focus.focus(window, cx));
        let mut this = Self {
            backend,
            controller,
            root_focus,
            notes: Vec::new(),
            notes_version: None,
            scroll: ScrollHandle::new(),
            _subscriptions: [status, focus_lost],
        };
        this.refresh_notes(cx);
        this
    }

    /// Notes of the same version keep their place, whatever happens to its download.
    fn refresh_notes(&mut self, cx: &App) {
        let Some(update) = self.controller.read(cx).status().update() else {
            return;
        };
        if self.notes_version.as_ref() != Some(&update.version) {
            self.notes = parse_release_notes(&update.notes);
            self.notes_version = Some(update.version.clone());
            self.scroll = ScrollHandle::new();
        }
    }

    fn headline(&self, cx: &App) -> Headline {
        let state = self.controller.read(cx);
        let current = state.current_version();
        let (title, detail) = match (state.setup_error(), state.status()) {
            (Some(UpdateError::Blocked(_)), _) => (
                "This copy of Pigeon can't update itself".to_string(),
                "Download the latest version and move it to the Applications folder.".to_string(),
            ),
            (Some(_), _) => (
                "This copy of Pigeon can't update itself".to_string(),
                "Download the latest version to update.".to_string(),
            ),
            (None, UpdateStatus::Idle) => (
                format!("Pigeon {current}"),
                "Check whether there is a newer version.".to_string(),
            ),
            (None, UpdateStatus::Checking) => (
                "Checking for updates…".to_string(),
                format!("You have {current}."),
            ),
            (None, UpdateStatus::UpToDate) => (
                "Pigeon is up to date".to_string(),
                format!("{current} is the latest version."),
            ),
            (None, UpdateStatus::NeedsNewerMacOs { version, minimum }) => (
                format!("Pigeon {version} needs macOS {minimum}"),
                format!("Update macOS to install it. You have {current}."),
            ),
            (None, UpdateStatus::IncompatibleMailbox(IncompatibleMailbox { version, .. })) => (
                format!("Pigeon {version} can't open your mailbox"),
                format!("{current} already upgraded it. Wait for the next release."),
            ),
            (None, UpdateStatus::Available(update)) => {
                let title = if update.is_channel_switch {
                    format!("Stable {} is available", update.version)
                } else {
                    format!("Pigeon {} is available", update.version)
                };
                let detail = if state.install_blocker().is_some() {
                    "Move Pigeon to the Applications folder and open it again, or download the \
                     new version."
                        .to_string()
                } else if update.is_channel_switch {
                    format!("You have {current}. You keep your mail and settings.")
                } else {
                    let download = megabytes(update.size_bytes());
                    format!("You have {current}. The download is {download}.")
                };
                (title, detail)
            }
            (None, UpdateStatus::Downloading { update, .. }) => (
                format!("Downloading Pigeon {}…", update.version),
                if state.installs_when_ready() {
                    "Pigeon will close and open again when it's done.".to_string()
                } else {
                    "You can close this window and keep working.".to_string()
                },
            ),
            (None, UpdateStatus::Ready { update, .. }) => (
                format!("Pigeon {} is ready to install", update.version),
                "Pigeon will close and open again.".to_string(),
            ),
            (None, UpdateStatus::Installing(update)) => (
                format!("Installing Pigeon {}…", update.version),
                "Pigeon will close and open again.".to_string(),
            ),
            (None, UpdateStatus::Installed(update)) => (
                format!("Pigeon {} is installed", update.version),
                "Quit and reopen Pigeon to use the new version.".to_string(),
            ),
            (None, UpdateStatus::Failed { message, update }) => {
                let title = match update {
                    Some(update) => format!("Couldn't install Pigeon {}", update.version),
                    None => "Couldn't check for updates".to_string(),
                };
                return Headline {
                    title: title.into(),
                    detail: message.clone(),
                    is_problem: true,
                };
            }
        };
        Headline {
            title: title.into(),
            detail: detail.into(),
            is_problem: false,
        }
    }

    fn step(
        &self,
        label: impl Into<SharedString>,
        act: impl Fn(&mut UpdaterController, &mut Context<UpdaterController>) + 'static,
    ) -> Step {
        let controller = self.controller.clone();
        Step {
            label: label.into(),
            state: StepState::Ready,
            act: Rc::new(move |cx| controller.update(cx, |controller, cx| act(controller, cx))),
        }
    }

    /// The one thing that brings the update further. `None` when there is only waiting or closing.
    fn next_step(&self, cx: &App) -> Option<Step> {
        let state = self.controller.read(cx);
        let needs_manual_download = state.setup_error().is_some()
            || (matches!(state.status(), UpdateStatus::Available(_))
                && state.install_blocker().is_some());
        if needs_manual_download {
            return Some(Step {
                label: "Download".into(),
                state: StepState::Ready,
                act: Rc::new(|cx| cx.open_url(RELEASES_PAGE_URL)),
            });
        }
        match state.status() {
            UpdateStatus::Available(update) if update.is_channel_switch => Some(self.step(
                format!("Switch to Stable {}", update.version),
                UpdaterController::switch_to_stable,
            )),
            UpdateStatus::Available(_) => {
                Some(self.step("Install Update", UpdaterController::download_and_stage))
            }
            // Holds the place of the next button, so a late click on Cancel cannot relaunch.
            UpdateStatus::Downloading { .. } => Some(Step {
                state: StepState::Waiting,
                ..self.step("Relaunch Now", |_, _| {})
            }),
            UpdateStatus::Ready { .. } => {
                Some(self.step("Relaunch Now", UpdaterController::apply_and_restart))
            }
            UpdateStatus::Installing(_) => Some(Step {
                state: StepState::Running,
                ..self.step("Relaunch Now", |_, _| {})
            }),
            UpdateStatus::Failed {
                update: Some(_), ..
            } => Some(self.step("Try Again", UpdaterController::download_and_stage)),
            UpdateStatus::Failed { update: None, .. } => {
                Some(self.step("Try Again", UpdaterController::check_now))
            }
            UpdateStatus::Idle => {
                Some(self.step("Check for Updates", UpdaterController::check_now))
            }
            UpdateStatus::Checking
            | UpdateStatus::UpToDate
            | UpdateStatus::NeedsNewerMacOs { .. }
            | UpdateStatus::IncompatibleMailbox(_)
            | UpdateStatus::Installed(_) => None,
        }
    }

    /// Whether all that is left to do is to close the window.
    fn has_final_answer(&self, cx: &App) -> bool {
        matches!(
            self.controller.read(cx).status(),
            UpdateStatus::UpToDate
                | UpdateStatus::NeedsNewerMacOs { .. }
                | UpdateStatus::IncompatibleMailbox(_)
                | UpdateStatus::Installed(_)
        )
    }

    /// Return presses the default button, unless Tab moved to another one.
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.root_focus.is_focused(window) {
            cx.propagate();
            return;
        }
        match self.next_step(cx) {
            Some(step) if step.state == StepState::Ready => (step.act)(cx),
            None if self.has_final_answer(cx) => close_window(window, cx),
            _ => {}
        }
    }

    fn scroll_with_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let page = self.scroll.bounds().size.height - px(LINE_SCROLL_PX);
        let end = self.scroll.max_offset().y;
        let distance = match event.keystroke.key.as_str() {
            "up" => px(-LINE_SCROLL_PX),
            "down" => px(LINE_SCROLL_PX),
            "pageup" => -page,
            "pagedown" => page,
            "home" => -end,
            "end" => end,
            _ => return,
        };
        let offset = self.scroll.offset();
        let y = (offset.y - distance).clamp(-end, px(0.0));
        self.scroll.set_offset(point(offset.x, y));
        cx.stop_propagation();
        cx.notify();
    }

    fn render_mark(&self, cx: &App) -> AnyElement {
        let colors = cx.noon().colors;
        let mark = if matches!(self.controller.read(cx).status(), UpdateStatus::Checking) {
            Spinner::new()
                .size(20.0)
                .color(colors.accent_fg)
                .into_any_element()
        } else {
            PigeonMark::new()
                .size(24.0)
                .color(colors.accent_fg)
                .into_any_element()
        };
        div()
            .flex_shrink_0()
            .size(px(44.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(Radius::MD))
            .bg(colors.accent)
            .child(mark)
            .into_any_element()
    }

    /// The version on offer above its release notes, which take all the room that is left.
    fn render_update(&self, headline: Headline, cx: &App) -> AnyElement {
        let colors = cx.noon().colors;
        let header = div()
            .debug_selector(|| "update-window-header".to_string())
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(14.0))
            .child(self.render_mark(cx))
            .child(render_headline(headline, cx).flex_1());
        let notes = div()
            .debug_selector(|| "update-window-notes".to_string())
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .rounded(px(Radius::LG))
            .border_1()
            .border_color(colors.border)
            .bg(colors.surface_2)
            .overflow_hidden()
            .child(
                div()
                    .id("update-window-notes")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .px(px(16.0))
                    .py(px(12.0))
                    .child(render_release_notes(&self.notes, cx)),
            )
            .child(render_scroll_thumb(
                &self.scroll,
                colors.text_3.opacity(0.6),
            ));
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .px(px(GUTTER))
            .pt(px(8.0))
            .pb(px(16.0))
            .child(header)
            .child(
                div()
                    .flex_shrink_0()
                    .mt(px(16.0))
                    .mb(px(8.0))
                    .text_size(px(TypeScale::XS))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(colors.text_3)
                    .child("What's new"),
            )
            .child(notes)
            .into_any_element()
    }

    fn render_message(&self, headline: Headline, cx: &App) -> AnyElement {
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(16.0))
            .px(px(GUTTER * 2.0))
            .child(self.render_mark(cx))
            .child(render_headline(headline, cx).w_full().text_center())
            .into_any_element()
    }

    fn render_progress(&self, cx: &App) -> Option<AnyElement> {
        let UpdateStatus::Downloading { progress, .. } = self.controller.read(cx).status() else {
            return None;
        };
        let label = if progress.is_downloaded() {
            "Verifying…".to_string()
        } else {
            format!(
                "{}% · {} of {}",
                percent(*progress),
                megabytes(progress.downloaded_bytes),
                megabytes(progress.total_bytes)
            )
        };
        let progress = div()
            .debug_selector(|| "update-window-progress".to_string())
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(ProgressBar::new(progress.fraction()).size(ProgressSize::Sm))
            .child(
                div()
                    .text_size(px(TypeScale::XS))
                    .font_features(tabular_nums())
                    .text_color(cx.noon().colors.text_3)
                    .child(label),
            );
        Some(progress.into_any_element())
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> gpui::Div {
        let status = self.controller.read(cx).status();
        let is_downloading = matches!(status, UpdateStatus::Downloading { .. });
        let has_final_answer = self.has_final_answer(cx);
        let close_label = if status.update().is_some() && !has_final_answer {
            "Later"
        } else {
            "Close"
        };
        let next_step = self.next_step(cx);
        // All of these share one id, so the focus stays here when Cancel turns into Later. It would
        // fall back to the window otherwise, where Return relaunches.
        const SECONDARY: &str = "update-window-secondary";
        let secondary = if is_downloading {
            let cancel = self.step("Cancel", UpdaterController::cancel_download);
            Button::outline(SECONDARY, cancel.label).on_click(move |_, _, cx| (cancel.act)(cx))
        } else {
            let close = if has_final_answer {
                Button::primary(SECONDARY, close_label)
            } else {
                Button::outline(SECONDARY, close_label)
            };
            close.on_click(|_, window, cx| close_window(window, cx))
        };
        div()
            .debug_selector(|| "update-window-footer".to_string())
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(GUTTER))
            .py(px(12.0))
            .border_t_1()
            .border_color(cx.noon().colors.border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .pr(px(8.0))
                    .children(self.render_progress(cx)),
            )
            .child(
                div()
                    .debug_selector(|| "update-window-secondary".to_string())
                    .child(secondary.size(ButtonSize::Sm).tab_stop(true)),
            )
            .children(next_step.map(|step| {
                div()
                    .debug_selector(|| "update-window-next-step".to_string())
                    .child(
                        Button::primary("update-window-next-step", step.label)
                            .size(ButtonSize::Sm)
                            .loading(step.state == StepState::Running)
                            .disabled(step.state == StepState::Waiting)
                            .tab_stop(true)
                            .on_click(move |_, _, cx| (step.act)(cx)),
                    )
            }))
    }
}

fn render_headline(headline: Headline, cx: &App) -> gpui::Div {
    let colors = cx.noon().colors;
    div()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(3.0))
        .child(
            div()
                .text_size(px(TypeScale::LG))
                .font_weight(FontWeight::SEMIBOLD)
                .child(headline.title),
        )
        .child(
            div()
                .line_height(px(19.0))
                .text_color(if headline.is_problem {
                    colors.danger.text
                } else {
                    colors.text_2
                })
                .child(headline.detail),
        )
}

/// Shows that there is more to read, and how much. GPUI draws no scroll bars.
fn render_scroll_thumb(scroll: &ScrollHandle, color: Hsla) -> impl IntoElement {
    let scroll = scroll.clone();
    canvas(
        |_, _, _| {},
        move |track, _, window, _| {
            let hidden = scroll.max_offset().y;
            if hidden <= px(0.0) {
                return;
            }
            let visible = scroll.bounds().size.height;
            let room = track.size.height - px(2.0 * THUMB_END_INSET);
            let length = (room * (visible / (visible + hidden))).max(px(THUMB_MIN_LENGTH));
            let top = (room - length) * (-scroll.offset().y / hidden);
            let origin = point(track.left(), track.top() + px(THUMB_END_INSET) + top);
            let thumb = Bounds::new(origin, size(px(THUMB_WIDTH), length));
            window.paint_quad(fill(thumb, color).corner_radii(px(THUMB_WIDTH / 2.0)));
        },
    )
    .absolute()
    .top_0()
    .bottom_0()
    .right(px(THUMB_INSET))
    .w(px(THUMB_WIDTH))
}

impl SubjectWindow for UpdateWindow {
    fn subject(&self, _: &App) -> Option<WindowSubject> {
        Some(WindowSubject::Update)
    }
}

impl Focusable for UpdateWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.root_focus.clone()
    }
}

impl Render for UpdateWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let headline = self.headline(cx);
        let has_update = self.controller.read(cx).status().update().is_some();
        let body = if has_update && !self.notes.is_empty() {
            self.render_update(headline, cx)
        } else {
            self.render_message(headline, cx)
        };
        let footer = self.render_footer(cx);
        let root = div()
            .id("update-window")
            .debug_selector(|| "update-window".to_string())
            .key_context(CTX_UPDATE)
            .track_focus(&self.root_focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.bg)
            .text_color(colors.text_1)
            .text_size(px(TypeScale::SM))
            .on_action(cx.listener(|_, _: &CloseWindow, window, cx| close_window(window, cx)))
            .on_action(cx.listener(|_, _: &Dismiss, window, cx| close_window(window, cx)))
            .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| this.confirm(window, cx)))
            .on_action(cx.listener(|_, _: &NextControl, window, cx| window.focus_next(cx)))
            .on_action(cx.listener(|_, _: &PrevControl, window, cx| window.focus_prev(cx)))
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| {
                show_settings(this.backend.clone(), SettingsTab::General, cx)
            }))
            .on_key_down(cx.listener(|this, event, _, cx| this.scroll_with_key(event, cx)));
        with_window_actions(root)
            .child(window_titlebar("update-titlebar", "Software Update", window, cx).border_b_0())
            .child(body)
            .child(footer)
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;
    use crate::windows::BackgroundQa;

    #[gpui::test]
    fn only_a_window_the_user_asked_for_takes_the_keyboard(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let offered = update_window_options(false, cx);
            assert!(offered.show && !offered.focus);
            let requested = update_window_options(true, cx);
            assert!(requested.show && requested.focus);

            cx.set_global(BackgroundQa);
            let hidden = update_window_options(true, cx);
            assert!(!hidden.show && !hidden.focus);
        });
    }
}

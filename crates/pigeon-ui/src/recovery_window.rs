use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable, Render, SharedString,
    Subscription, Window, div, prelude::*, px,
};
use noon::{Alert, AlertTone, Button, ButtonSize, NoonAppExt, TypeScale};
use pigeon_store::StoreError;

use crate::actions::{CTX_RECOVERY, CloseWindow, NextControl, PrevControl, ToggleTheme};
use crate::advanced_settings::{AdvancedSettings, AdvancedSettingsEvent, action_bar};
use crate::alert_window::{KEYCHAIN_FAILURE_TITLE, store_failure_title, technical_detail};
use crate::chrome::window_titlebar;
use crate::env_file::PigeonEnv;
use crate::platform_text::host;
use crate::theme::toggle_appearance;
use crate::window_frame::window_frame;

const GUTTER: f32 = 32.0;

/// Why a launch stopped before there was a mailbox.
#[derive(Debug, Clone)]
pub enum StartupFailure {
    CredentialVault(Rc<StoreError>),
    MailStore(Rc<StoreError>),
}

impl StartupFailure {
    pub fn title(&self) -> &'static str {
        match self {
            Self::CredentialVault(_) => KEYCHAIN_FAILURE_TITLE,
            Self::MailStore(err) => store_failure_title(err),
        }
    }

    fn advice(&self) -> &'static str {
        match self {
            Self::CredentialVault(_) => {
                concat!(
                    host!(unlock_vault),
                    ", or keep passwords in memory only. Then retry."
                )
            }
            Self::MailStore(err) => match err.as_ref() {
                StoreError::UnsupportedSchemaVersion { .. } => {
                    "Install the latest version of Pigeon, or choose another data folder and retry."
                }
                _ => {
                    "Check the disk, or choose another data folder and retry. Mail on your server \
                     is not affected."
                }
            },
        }
    }

    pub fn detail(&self) -> String {
        match self {
            Self::CredentialVault(err) | Self::MailStore(err) => err.to_string(),
        }
    }
}

/// Launches again with what was saved. The windows of the app are open when it succeeds.
pub type RetryLaunch = Rc<dyn Fn(PigeonEnv, &mut App) -> Result<(), StartupFailure>>;

/// The advanced settings after a launch that failed, while there is no mailbox and maybe no
/// Keychain.
pub struct RecoveryWindow {
    failure: StartupFailure,
    has_failed_again: bool,
    editor: Entity<AdvancedSettings>,
    retry: RetryLaunch,
    focus: FocusHandle,
    _editor: [Subscription; 2],
}

impl RecoveryWindow {
    pub(crate) fn new(
        env: PigeonEnv,
        failure: StartupFailure,
        retry: RetryLaunch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        window.on_window_should_close(cx, |_, cx| {
            cx.quit();
            false
        });
        let editor = cx.new(|cx| AdvancedSettings::new(env, window, cx));
        let events = [
            cx.observe(&editor, |_, _, cx| cx.notify()),
            cx.subscribe_in(&editor, window, |this, _, event, window, cx| match event {
                AdvancedSettingsEvent::Submitted => this.save_and_retry(window, cx),
            }),
        ];
        Self {
            failure,
            has_failed_again: false,
            editor,
            retry,
            focus,
            _editor: events,
        }
    }

    pub fn failure(&self) -> &StartupFailure {
        &self.failure
    }

    pub fn editor(&self) -> &Entity<AdvancedSettings> {
        &self.editor
    }

    fn save_and_retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.has_failed_again = false;
        cx.notify();
        let saved = self.editor.update(cx, |editor, cx| editor.save(window, cx));
        let Some(env) = saved else {
            return;
        };
        match (self.retry)(env.clone(), cx) {
            Ok(()) => window.remove_window(),
            Err(failure) => {
                self.failure = failure;
                self.has_failed_again = true;
                self.editor
                    .update(cx, |editor, cx| editor.set_launched(env, cx));
            }
        }
    }

    fn render_failure(&self, cx: &App) -> impl IntoElement {
        div()
            .debug_selector(|| "recovery-failure".to_string())
            .flex_shrink_0()
            .px(px(GUTTER))
            .pt(px(16.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                Alert::new(AlertTone::Warn)
                    .title(self.failure.title())
                    .description(self.failure.advice()),
            )
            .child(technical_detail(self.failure.detail(), cx))
    }

    fn render_actions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let problem = self.editor.read(cx).problem();
        let is_problem = problem.is_some() || self.has_failed_again;
        let status: SharedString = match problem {
            Some(problem) => problem,
            None if self.has_failed_again => "Pigeon still can't start".into(),
            None => "".into(),
        };
        let quit = Button::outline("recovery-quit", "Quit")
            .size(ButtonSize::Sm)
            .tab_stop(true)
            .on_click(|_, _, cx| cx.quit());
        let retry = Button::primary("recovery-retry", "Save & Retry Launch")
            .size(ButtonSize::Sm)
            .tab_stop(true)
            .on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.save_and_retry(window, cx)),
            );
        let buttons: [AnyElement; 2] = [
            div()
                .debug_selector(|| "recovery-quit".to_string())
                .child(quit)
                .into_any_element(),
            div()
                .debug_selector(|| "recovery-retry".to_string())
                .child(retry)
                .into_any_element(),
        ];
        action_bar(status, is_problem, buttons, cx).px(px(GUTTER))
    }
}

impl Focusable for RecoveryWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for RecoveryWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let root = div()
            .id("recovery-root")
            .key_context(CTX_RECOVERY)
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.bg)
            .text_color(colors.text_1)
            .text_size(px(TypeScale::SM))
            .on_action(|_: &CloseWindow, _, cx| cx.quit())
            .on_action(|_: &ToggleTheme, _, cx| toggle_appearance(cx))
            .on_action(cx.listener(|_, _: &NextControl, window, cx| window.focus_next(cx)))
            .on_action(cx.listener(|_, _: &PrevControl, window, cx| window.focus_prev(cx)))
            .child(window_titlebar(
                "recovery-titlebar",
                "Advanced Settings",
                window,
                cx,
            ))
            .child(self.render_failure(cx))
            .child(
                div()
                    .id("recovery-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(GUTTER))
                    .py(px(20.0))
                    .child(self.editor.clone()),
            )
            .child(self.render_actions(cx));
        window_frame(root, window, cx)
    }
}

use std::sync::Arc;

use gpui::{
    App, ClickEvent, Context, Entity, FocusHandle, Focusable, Render, Subscription, Window, div,
    prelude::*, px,
};
use noon::{FontWeight, IconButton, IconName, NoonAppExt, PigeonMark, Radius, TypeScale};

use crate::LaunchOptions;
use crate::account_setup::{AccountSetup, AccountSetupEvent, SetupStep};
use crate::actions::{
    CTX_ONBOARDING, CloseWindow, Dismiss, MinimizeWindow, SelectNextItem, ToggleTheme,
};
use crate::bridge::MailUiBackend;
use crate::chrome::{appearance_switch, leading_inset, toolbar, toolbar_button, toolbar_group};
use crate::lifecycle::{close_main_window, follow_activation, hide_instead_of_closing};
use crate::shortcuts;
use crate::theme::toggle_appearance;
use crate::window_frame::window_frame;
use crate::windows::open_main_window_replacing;

const GUTTER: f32 = 48.0;
const WELCOME_SUBTITLE: &str = "Enter your email address to start.";

pub struct OnboardingWindow {
    backend: Arc<dyn MailUiBackend>,
    options: LaunchOptions,
    root_focus: FocusHandle,
    setup: Entity<AccountSetup>,
    is_leaving: bool,
    _subscriptions: Vec<Subscription>,
}

impl OnboardingWindow {
    pub fn new(
        backend: Arc<dyn MailUiBackend>,
        options: LaunchOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let setup = cx.new(|cx| AccountSetup::new(backend.clone(), GUTTER, window, cx));
        let subscriptions = vec![
            cx.subscribe_in(&setup, window, Self::on_setup_event),
            cx.observe(&setup, |_, _, cx| cx.notify()),
        ];
        setup.focus_handle(cx).focus(window, cx);
        follow_activation(window, cx);
        window.on_window_should_close(cx, |_, cx| !hide_instead_of_closing(cx));
        Self {
            backend,
            options,
            root_focus: cx.focus_handle(),
            setup,
            is_leaving: false,
            _subscriptions: subscriptions,
        }
    }

    pub fn setup(&self) -> &Entity<AccountSetup> {
        &self.setup
    }

    fn on_setup_event(
        &mut self,
        _: &Entity<AccountSetup>,
        event: &AccountSetupEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            AccountSetupEvent::Cancelled => {}
            AccountSetupEvent::AccountAdded(_) | AccountSetupEvent::AccountUpdated(_) => {
                if !self.is_leaving {
                    self.is_leaving = true;
                    open_main_window_replacing(
                        self.backend.clone(),
                        self.options.clone(),
                        window,
                        cx,
                    );
                }
            }
        }
    }

    fn render_toolbar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        let title = self.setup.read(cx).title(cx);
        let (theme_icon, theme_hint) = appearance_switch(cx);
        toolbar("onboarding-toolbar", colors)
            .border_color(if title.is_some() {
                colors.border
            } else {
                gpui::transparent_black()
            })
            .pl(px(leading_inset(window, 8.0)))
            .pr(px(8.0))
            .relative()
            .children(title.clone().map(|title| {
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(TypeScale::SM))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title)
            }))
            .child(toolbar_group().when(title.is_some(), |el| {
                el.child(
                    toolbar_button("onboarding-back", IconName::ChevronLeft)
                        .tooltip("Back")
                        .shortcut("esc")
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.setup.update(cx, |setup, cx| setup.go_back(window, cx))
                        })),
                )
            }))
            .child(div().flex_1())
            .child(
                toolbar_group().child(
                    toolbar_button("onboarding-theme", theme_icon)
                        .icon_size(14.0)
                        .tooltip(theme_hint)
                        .when_some(shortcuts::hint(&ToggleTheme, cx), IconButton::shortcut)
                        .on_click(|_, _, cx| toggle_appearance(cx)),
                ),
            )
    }

    fn render_welcome(&self, cx: &App) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        div()
            .flex()
            .flex_col()
            .items_center()
            .pt(px(20.0))
            .pb(px(28.0))
            .child(
                div()
                    .size(px(64.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(Radius::LG))
                    .bg(colors.accent)
                    .child(PigeonMark::new().size(24.0).color(colors.accent_fg)),
            )
            .child(
                div()
                    .mt(px(18.0))
                    .text_size(px(TypeScale::XL3))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Welcome to Pigeon"),
            )
            .child(
                div()
                    .debug_selector(|| WELCOME_SUBTITLE.to_string())
                    .mt(px(6.0))
                    .text_size(px(TypeScale::BASE))
                    .text_color(colors.text_2)
                    .text_center()
                    .child(WELCOME_SUBTITLE),
            )
    }
}

impl Focusable for OnboardingWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.root_focus.clone()
    }
}

impl Render for OnboardingWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let is_first_step = self.setup.read(cx).step() == SetupStep::Email;
        if !self.root_focus.contains_focused(window, cx) {
            // A field that appears in this frame counts as focused only once the frame is drawn.
            cx.defer_in(window, |this, window, cx| {
                if !this.root_focus.contains_focused(window, cx) {
                    this.setup.focus_handle(cx).focus(window, cx);
                }
            });
        }
        let root = div()
            .id("onboarding-root")
            .key_context(CTX_ONBOARDING)
            .track_focus(&self.root_focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.bg)
            .text_color(colors.text_1)
            .text_size(px(TypeScale::SM))
            .on_action(cx.listener(|this, _: &SelectNextItem, window, cx| {
                this.setup.focus_handle(cx).focus(window, cx)
            }))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                this.setup.update(cx, |setup, cx| setup.go_back(window, cx))
            }))
            .on_action(|_: &ToggleTheme, _, cx| toggle_appearance(cx))
            .on_action(|_: &MinimizeWindow, window, _| window.minimize_window())
            .on_action(|_: &CloseWindow, window, cx| close_main_window(window, cx))
            .child(self.render_toolbar(window, cx))
            .child(
                div()
                    .id("onboarding-body")
                    .flex_1()
                    .min_h_0()
                    .when(is_first_step, |el| {
                        el.px(px(GUTTER))
                            .pt(px(56.0))
                            .child(self.render_welcome(cx))
                    })
                    .child(self.setup.clone()),
            );
        window_frame(root, window, cx)
    }
}

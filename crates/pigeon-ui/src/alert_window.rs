use std::path::PathBuf;
use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, Context, FocusHandle, Focusable, Render, SharedString, Task,
    Window, WindowHandle, div, prelude::*, px,
};
use noon::{
    Button, ButtonSize, FontTokens, FontWeight, Icon, IconName, NoonAppExt, Radius, Spinner,
    TypeScale,
};
use pigeon_store::StoreError;
use pigeon_updater::RELEASES_PAGE_URL;

use crate::actions::{CTX_ALERT, CloseWindow, ConfirmItem, Dismiss};
use crate::windows::{open_alert_window, reveal_in_finder};

type AlertCommand = Rc<dyn Fn(&mut Window, &mut App)>;

#[derive(Clone)]
pub struct AlertButton {
    label: SharedString,
    run: AlertCommand,
}

impl AlertButton {
    pub fn new(
        label: impl Into<SharedString>,
        run: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            run: Rc::new(run),
        }
    }

    fn quit(label: &'static str) -> Self {
        Self::new(label, |_, cx| cx.quit())
    }
}

/// What an alert window says, and what the user can do about it. The last button is the default,
/// and the first one is also what Escape and the close button do.
#[derive(Clone)]
pub struct AlertContent {
    pub title: SharedString,
    pub message: SharedString,
    /// The technical reason, for a bug report.
    pub detail: Option<SharedString>,
    pub is_busy: bool,
    pub buttons: Vec<AlertButton>,
}

/// A small window for something that must be said while no other window can say it.
pub struct AlertWindow {
    content: AlertContent,
    focus: FocusHandle,
}

impl AlertWindow {
    pub(crate) fn new(content: AlertContent, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        window.on_window_should_close(cx, |window, cx| {
            let first = window
                .root::<Self>()
                .flatten()
                .and_then(|alert| alert.read(cx).content.buttons.first().cloned());
            if let Some(first) = first {
                (first.run)(window, cx);
            }
            false
        });
        Self { content, focus }
    }

    pub fn title(&self) -> &SharedString {
        &self.content.title
    }

    pub fn message(&self) -> &SharedString {
        &self.content.message
    }

    pub fn button_labels(&self) -> Vec<SharedString> {
        let buttons = self.content.buttons.iter();
        buttons.map(|button| button.label.clone()).collect()
    }

    pub(crate) fn set_content(&mut self, content: AlertContent, cx: &mut Context<Self>) {
        self.content = content;
        cx.notify();
    }

    fn press(button: Option<&AlertButton>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(run) = button.map(|button| button.run.clone()) {
            window.defer(cx, move |window, cx| run(window, cx));
        }
    }

    fn render_buttons(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let default = self.content.buttons.len().saturating_sub(1);
        self.content
            .buttons
            .iter()
            .enumerate()
            .map(|(index, button)| {
                let id = SharedString::from(format!("alert-button-{index}"));
                let selector = id.clone();
                let element = if index == default {
                    Button::primary(id, button.label.clone())
                } else {
                    Button::outline(id, button.label.clone())
                };
                let pressed = button.clone();
                div()
                    .debug_selector(move || selector.to_string())
                    .child(element.size(ButtonSize::Sm).on_click(cx.listener(
                        move |_, _: &ClickEvent, window, cx| {
                            Self::press(Some(&pressed), window, cx)
                        },
                    )))
                    .into_any_element()
            })
            .collect()
    }
}

impl Focusable for AlertWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for AlertWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let content = &self.content;
        let icon = if content.is_busy {
            Spinner::new().size(18.0).into_any_element()
        } else {
            Icon::new(IconName::Alert)
                .size(20.0)
                .color(colors.warn.text)
                .into_any_element()
        };
        let buttons = self.render_buttons(cx);

        div()
            .id("alert-root")
            .key_context(CTX_ALERT)
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(16.0))
            .pt(px(44.0))
            .px(px(24.0))
            .pb(px(20.0))
            .bg(colors.bg)
            .text_color(colors.text_1)
            .text_size(px(TypeScale::SM))
            .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| {
                Self::press(this.content.buttons.last(), window, cx)
            }))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                Self::press(this.content.buttons.first(), window, cx)
            }))
            .on_action(cx.listener(|this, _: &CloseWindow, window, cx| {
                Self::press(this.content.buttons.first(), window, cx)
            }))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(14.0))
                    .child(div().flex_shrink_0().pt(px(2.0)).child(icon))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(TypeScale::MD))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(content.title.clone()),
                            )
                            .child(
                                div()
                                    .line_height(px(20.0))
                                    .text_color(colors.text_2)
                                    .child(content.message.clone()),
                            )
                            .children(content.detail.clone().map(|detail| {
                                div()
                                    .mt(px(6.0))
                                    .px(px(10.0))
                                    .py(px(8.0))
                                    .rounded(px(Radius::SM))
                                    .bg(colors.surface_2)
                                    .font_family(FontTokens::MONO_FAMILY)
                                    .text_size(px(TypeScale::XS))
                                    .text_color(colors.text_3)
                                    .child(detail)
                            })),
                    ),
            )
            .child(div().flex().justify_end().gap(px(8.0)).children(buttons))
    }
}

/// Says why the mailbox could not be opened. Nothing was changed, so quitting is safe.
pub fn show_store_failure(
    err: &StoreError,
    data_dir: PathBuf,
    cx: &mut App,
) -> Task<gpui::Result<WindowHandle<AlertWindow>>> {
    let content = match err {
        StoreError::UnsupportedSchemaVersion { .. } => AlertContent {
            title: "This mailbox needs a newer Pigeon".into(),
            message: "A newer version of Pigeon has already upgraded your mailbox, and this \
                      version cannot read it. Your mail is safe. Install the newer version to \
                      continue."
                .into(),
            detail: Some(err.to_string().into()),
            is_busy: false,
            buttons: vec![
                AlertButton::quit("Quit"),
                AlertButton::new("Get the Latest Version", |_, cx| {
                    cx.open_url(RELEASES_PAGE_URL)
                }),
            ],
        },
        _ => AlertContent {
            title: "Pigeon could not open your mailbox".into(),
            message: "The mail database on this Mac may be damaged, or the disk may be full. \
                      Mail on your server is not affected. Check the disk, then open Pigeon again."
                .into(),
            detail: Some(err.to_string().into()),
            is_busy: false,
            buttons: vec![
                AlertButton::new("Show Data Folder", move |_, cx| {
                    reveal_in_finder(&data_dir, cx)
                }),
                AlertButton::quit("Quit"),
            ],
        },
    };
    open_alert_window(content, cx)
}

/// Asks before passwords are only kept in memory.
pub fn show_keychain_failure(
    err: &StoreError,
    go_on: impl Fn(&mut App) + 'static,
    cx: &mut App,
) -> Task<gpui::Result<WindowHandle<AlertWindow>>> {
    let content = AlertContent {
        title: "Pigeon cannot use the Keychain".into(),
        message: "Your saved passwords are out of reach, so your accounts cannot sync. You can \
                  go on without them and sign in again, but Pigeon forgets those passwords when \
                  you quit."
            .into(),
        detail: Some(err.to_string().into()),
        is_busy: false,
        buttons: vec![
            AlertButton::quit("Quit"),
            AlertButton::new("Continue Without Keychain", move |window, cx| {
                go_on(cx);
                window.remove_window();
            }),
        ],
    };
    open_alert_window(content, cx)
}

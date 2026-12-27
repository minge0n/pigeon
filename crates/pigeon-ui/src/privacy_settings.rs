use chrono::Utc;
use gpui::{
    AnyElement, ClickEvent, Context, Entity, Focusable, SharedString, Subscription, Window, div,
    prelude::*, px,
};
use noon::{Button, ButtonSize, Icon, IconName, NoonAppExt, SettingRow, TypeScale};
use pigeon_core::model::{EmailAddress, SenderPreference};

use crate::account_card::render_question_text;
use crate::preferences::Preferences;
use crate::recipient_field::is_deliverable;
use crate::secondary_windows::update_readers;
use crate::settings::{SettingsWindow, setting_switch};
use crate::text_input::{TextInput, TextInputEvent};

const SENDER_LIST_MAX_HEIGHT: f32 = 220.0;
const SENDER_ROW_HEIGHT: f32 = 36.0;

/// The senders whose images always load, and the field that adds one.
pub(crate) struct TrustedSenders {
    addresses: Vec<String>,
    field: Entity<TextInput>,
    problem: Option<SharedString>,
    pub(crate) is_clearing: bool,
    _typing: Subscription,
}

impl TrustedSenders {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        let field = cx.new(|cx| TextInput::new("name@example.com", window, cx));
        let typing = cx.subscribe_in(
            &field,
            window,
            |settings, _, event, window, cx| match event {
                TextInputEvent::Submitted(_) => settings.add_trusted_sender(window, cx),
                TextInputEvent::Changed(_) => {
                    settings.trusted_senders.problem = None;
                    cx.notify();
                }
                TextInputEvent::TabPressed => window.focus_next(cx),
                TextInputEvent::BackTabPressed => window.focus_prev(cx),
                TextInputEvent::Cancelled => settings.root_focus.focus(window, cx),
                TextInputEvent::BackspaceOnEmpty => {}
            },
        );
        Self {
            addresses: Vec::new(),
            field,
            problem: None,
            is_clearing: false,
            _typing: typing,
        }
    }
}

impl SettingsWindow {
    pub(crate) fn refresh_trusted_senders(&mut self) {
        self.trusted_senders.addresses = self.backend.trusted_image_senders();
    }

    pub fn trusted_sender_addresses(&self) -> &[String] {
        &self.trusted_senders.addresses
    }

    pub fn trusted_sender_field(&self) -> &Entity<TextInput> {
        &self.trusted_senders.field
    }

    fn trust_sender(&mut self, address: &str, is_trusted: bool, cx: &mut Context<Self>) {
        let preference = SenderPreference {
            sender_email_or_domain: address.to_string(),
            allow_remote_images: is_trusted,
            updated_at: Utc::now(),
            ..self.backend.sender_preference(address)
        };
        self.trusted_senders.problem = self
            .backend
            .set_sender_preference(preference)
            .err()
            .map(|_| "Couldn't update this sender. Try again.".into());
        self.refresh_trusted_senders();
        update_readers(|reader, cx| reader.load_reader_images(cx), cx);
        cx.notify();
    }

    fn add_trusted_sender(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self
            .trusted_senders
            .field
            .read(cx)
            .text()
            .trim()
            .to_ascii_lowercase();
        if !is_deliverable(&EmailAddress::new(None::<String>, typed.clone())) {
            self.trusted_senders.problem = Some("Enter a complete email address".into());
            self.trusted_senders
                .field
                .focus_handle(cx)
                .focus(window, cx);
            cx.notify();
            return;
        }
        self.trust_sender(&typed, true, cx);
        self.trusted_senders
            .field
            .update(cx, |field, cx| field.clear(window, cx));
    }

    /// Asks first, because the list cannot be brought back.
    fn ask_to_clear_trusted_senders(&mut self, is_clearing: bool, cx: &mut Context<Self>) {
        self.trusted_senders.is_clearing = is_clearing;
        cx.notify();
    }

    fn clear_trusted_senders(&mut self, cx: &mut Context<Self>) {
        self.trusted_senders.is_clearing = false;
        for address in self.trusted_senders.addresses.clone() {
            self.trust_sender(&address, false, cx);
        }
    }

    fn render_trusted_sender(
        &self,
        index: usize,
        address: &str,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let colors = cx.noon().colors;
        let removed = address.to_string();
        div()
            .debug_selector(move || format!("trusted-sender-{index}"))
            .h(px(SENDER_ROW_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(8.0))
            .border_t_1()
            .border_color(colors.border)
            .text_size(px(TypeScale::SM))
            .child(Icon::new(IconName::User).size(14.0).color(colors.text_3))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(address.to_string()),
            )
            .child(
                div()
                    .debug_selector(move || format!("trusted-sender-remove-{index}"))
                    .child(
                        Button::ghost(("trusted-sender-remove", index), "Remove")
                            .size(ButtonSize::Xs)
                            .tab_stop(true)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.trust_sender(&removed, false, cx)
                            })),
                    ),
            )
    }

    fn render_trusted_senders(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let senders = &self.trusted_senders;
        let rows: Vec<_> = senders
            .addresses
            .iter()
            .enumerate()
            .map(|(index, address)| self.render_trusted_sender(index, address, cx))
            .collect();
        let has_senders = !rows.is_empty();
        let add = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(div().w(px(240.0)).child(senders.field.clone()))
            .child(
                div()
                    .debug_selector(|| "trusted-sender-add".to_string())
                    .child(
                        Button::outline("trusted-sender-add", "Add")
                            .size(ButtonSize::Sm)
                            .leading_icon(IconName::Plus)
                            .tab_stop(true)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.add_trusted_sender(window, cx)
                            })),
                    ),
            );
        div()
            .border_t_1()
            .border_color(colors.border)
            .pb(px(12.0))
            .child(SettingRow::new("Always load images from").control(add))
            .children(senders.problem.clone().map(|problem| {
                div()
                    .debug_selector(|| "trusted-sender-problem".to_string())
                    .pb(px(10.0))
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.danger.text)
                    .child(problem)
            }))
            .child(
                div()
                    .id("trusted-senders")
                    .max_h(px(SENDER_LIST_MAX_HEIGHT))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(rows),
            )
            .when(has_senders, |el| el.child(self.render_clear_senders(cx)))
            .into_any_element()
    }

    fn render_clear_senders(&self, cx: &mut Context<Self>) -> gpui::Div {
        let row = div().pt(px(8.0)).flex().items_center().gap(px(8.0));
        if !self.trusted_senders.is_clearing {
            return row.justify_end().child(
                div()
                    .debug_selector(|| "trusted-senders-clear".to_string())
                    .child(
                        Button::ghost("trusted-senders-clear", "Remove All…")
                            .size(ButtonSize::Xs)
                            .tab_stop(true)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.ask_to_clear_trusted_senders(true, cx)
                            })),
                    ),
            );
        }
        let question = match self.trusted_senders.addresses.len() {
            1 => "Remove 1 trusted sender?".to_string(),
            count => format!("Remove all {count} trusted senders?"),
        };
        row.child(render_question_text(question, None, cx))
            .child(
                Button::outline("trusted-senders-keep", "Keep")
                    .size(ButtonSize::Xs)
                    .tab_stop(true)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.ask_to_clear_trusted_senders(false, cx)
                    })),
            )
            .child(
                div()
                    .debug_selector(|| "trusted-senders-confirm".to_string())
                    .child(
                        Button::danger("trusted-senders-confirm", "Remove All")
                            .size(ButtonSize::Xs)
                            .tab_stop(true)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.clear_trusted_senders(cx)
                            })),
                    ),
            )
    }

    pub(crate) fn render_privacy(&self, cx: &mut Context<Self>) -> AnyElement {
        let preferences = Preferences::get(cx);
        let images = self.render_card(
            vec![
                SettingRow::new("Block remote images")
                    .control(setting_switch(
                        "setting-block-images",
                        !preferences.always_load_remote_images,
                        |preferences, is_on| preferences.always_load_remote_images = !is_on,
                    ))
                    .into_any_element(),
                self.render_trusted_senders(cx),
            ],
            cx,
        );
        let links = self.render_card(
            vec![
                SettingRow::new("Remove tracking from links")
                    .control(setting_switch(
                        "setting-strip-tracking",
                        preferences.strip_link_tracking,
                        |preferences, is_on| preferences.strip_link_tracking = is_on,
                    ))
                    .into_any_element(),
            ],
            cx,
        );
        div()
            .flex()
            .flex_col()
            .gap(px(24.0))
            .child(self.render_section("Images", images, cx))
            .child(self.render_section("Links", links, cx))
            .into_any_element()
    }
}

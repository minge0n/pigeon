use std::collections::HashMap;

use gpui::{
    AnyElement, ClickEvent, Context, Entity, Focusable, SharedString, Subscription, Window, div,
    prelude::*, px,
};
use noon::{
    Button, ButtonSize, EmptyBlock, Field, FontTokens, FontWeight, HelpText, Icon, IconName, Label,
    NoonAppExt, Radius, Segment, SegmentedControl, SegmentedSize, TypeScale,
};
use pigeon_core::model::{Account, AccountId, MessageId, SignatureTemplate};

use crate::multiline_input::{MultilineInputEvent, MultilineTextInput};
use crate::reader_body::{MessageBodyHost, QuoteKey};
use crate::select::{Select, SelectEvent, SelectOption};
use crate::settings::{SettingsTab, SettingsWindow};
use crate::signatures::{
    delete_template, has_images, render_signature, save_template, signature_card,
};
use crate::text_input::{TextInput, TextInputEvent};

const LIST_WIDTH: f32 = 168.0;
const BODY_MIN_HEIGHT: f32 = 110.0;
const BODY_MAX_HEIGHT: f32 = 220.0;
const DEFAULT_FIELD_WIDTH: f32 = 164.0;
const NO_SIGNATURE: &str = "None";

/// The template that is open in Settings. Every change is saved as it is typed.
struct TemplateEditor {
    template: SignatureTemplate,
    name: Entity<TextInput>,
    body: Entity<MultilineTextInput>,
    /// The HTML from before a switch to plain text, for as long as the text made from it is not
    /// changed.
    html_behind_text: Option<(String, String)>,
    preview_id: MessageId,
    is_deleting: bool,
    problem: Option<SharedString>,
    _subscriptions: [Subscription; 2],
}

struct DefaultFields {
    new_messages: Entity<Select>,
    replies: Entity<Select>,
    _subscriptions: [Subscription; 2],
}

#[derive(Default)]
pub(crate) struct SignatureManager {
    templates: Vec<SignatureTemplate>,
    editor: Option<TemplateEditor>,
    defaults: HashMap<AccountId, DefaultFields>,
}

fn has_markup(text: &str) -> bool {
    text.contains('<') && text.contains('>')
}

impl SettingsWindow {
    pub(crate) fn refresh_signatures(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.signatures.templates = self.backend.signature_templates();
        let templates = &self.signatures.templates;
        let is_open = self.signatures.editor.as_ref().is_some_and(|editor| {
            templates
                .iter()
                .any(|template| template.id == editor.template.id)
        });
        if !is_open {
            let first = templates.first().cloned();
            self.signatures.editor =
                first.map(|template| Self::template_editor(template, window, cx));
        }
        self.refresh_signature_defaults(window, cx);
    }

    fn refresh_signature_defaults(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let accounts: Vec<Account> = self
            .accounts
            .iter()
            .filter(|account| account.settings.mail_enabled)
            .cloned()
            .collect();
        self.signatures
            .defaults
            .retain(|id, _| accounts.iter().any(|account| account.id == *id));
        let options: Vec<SelectOption> = std::iter::once(SelectOption::new(NO_SIGNATURE))
            .chain(
                self.signatures
                    .templates
                    .iter()
                    .map(|template| SelectOption::new(template.name.clone())),
            )
            .collect();
        for account in accounts {
            let account_id = account.id;
            let fields = self
                .signatures
                .defaults
                .entry(account_id)
                .or_insert_with(|| Self::default_fields(account_id, window, cx));
            let index_of = |id: &Option<String>| {
                let templates = &self.signatures.templates;
                templates
                    .iter()
                    .position(|template| Some(&template.id) == id.as_ref())
                    .map_or(0, |index| index + 1)
            };
            let settings = &account.settings;
            for (field, chosen) in [
                (&fields.new_messages, &settings.default_new_signature_id),
                (&fields.replies, &settings.default_reply_signature_id),
            ] {
                let selected = index_of(chosen);
                field.update(cx, |field, cx| {
                    field.set_options(options.clone(), selected, cx)
                });
            }
        }
    }

    fn default_fields(
        account_id: AccountId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DefaultFields {
        let field = |id: &str, name: &'static str, cx: &mut Context<Self>| {
            let id = format!("signature-{id}-{account_id}");
            cx.new(|cx| Select::new(id, name, Vec::new(), 0, cx).width(DEFAULT_FIELD_WIDTH))
        };
        let new_messages = field("new", "Signature for new messages", cx);
        let replies = field("reply", "Signature for replies and forwards", cx);
        let subscriptions = [&new_messages, &replies].map(|field| {
            cx.subscribe_in(
                field,
                window,
                move |this, _, _: &SelectEvent, window, cx| {
                    this.save_signature_defaults(account_id, window, cx)
                },
            )
        });
        DefaultFields {
            new_messages,
            replies,
            _subscriptions: subscriptions,
        }
    }

    fn save_signature_defaults(
        &mut self,
        account_id: AccountId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(fields) = self.signatures.defaults.get(&account_id) else {
            return;
        };
        let chosen = |field: &Entity<Select>| {
            let index = field.read(cx).selected().checked_sub(1)?;
            let template = self.signatures.templates.get(index)?;
            Some(template.id.clone())
        };
        let saved = self.backend.set_account_default_signatures(
            account_id,
            chosen(&fields.new_messages),
            chosen(&fields.replies),
        );
        self.error = saved.err().map(|err| err.message().to_string().into());
        self.reload(window, cx);
    }

    fn template_editor(
        template: SignatureTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TemplateEditor {
        let name = cx.new(|cx| {
            let mut input = TextInput::new("Work", window, cx);
            input.set_text(template.name.clone(), window, cx);
            input
        });
        let body = cx.new(|cx| {
            let mut input = MultilineTextInput::new(
                "Your name, role, and how to reach you",
                px(BODY_MIN_HEIGHT),
                px(BODY_MAX_HEIGHT),
                window,
                cx,
            );
            input.set_text(&template.body, window, cx);
            input
        });
        let subscriptions = [
            cx.subscribe_in(&name, window, Self::on_signature_name_event),
            cx.subscribe_in(&body, window, Self::on_signature_body_event),
        ];
        TemplateEditor {
            template,
            name,
            body,
            html_behind_text: None,
            preview_id: MessageId::new_v7(),
            is_deleting: false,
            problem: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn signature_inputs(&self) -> Option<(&Entity<TextInput>, &Entity<MultilineTextInput>)> {
        let editor = self.signatures.editor.as_ref()?;
        Some((&editor.name, &editor.body))
    }

    pub fn open_signature(&self) -> Option<&SignatureTemplate> {
        let editor = self.signatures.editor.as_ref()?;
        Some(&editor.template)
    }

    fn on_signature_name_event(
        &mut self,
        _: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed(_) => self.save_signature(window, cx),
            TextInputEvent::Submitted(_) | TextInputEvent::TabPressed => {
                if let Some(editor) = &self.signatures.editor {
                    editor.body.focus_handle(cx).focus(window, cx);
                }
            }
            TextInputEvent::Cancelled => self.root_focus.focus(window, cx),
            TextInputEvent::BackTabPressed | TextInputEvent::BackspaceOnEmpty => {}
        }
    }

    fn on_signature_body_event(
        &mut self,
        _: &Entity<MultilineTextInput>,
        event: &MultilineInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            MultilineInputEvent::Changed => self.save_signature(window, cx),
            MultilineInputEvent::Cancelled => self.root_focus.focus(window, cx),
            MultilineInputEvent::BackTabPressed => {
                if let Some(editor) = &self.signatures.editor {
                    editor.name.focus_handle(cx).focus(window, cx);
                }
            }
            MultilineInputEvent::TabPressed => window.focus_next(cx),
            MultilineInputEvent::PastedFiles(_) => {}
        }
    }

    fn save_signature(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.signatures.editor else {
            return;
        };
        editor.template.name = editor.name.read(cx).text().to_string();
        editor.template.body = editor.body.read(cx).text().to_string();
        let saved = save_template(self.backend.as_ref(), editor.template.clone(), cx);
        editor.problem = saved.err().map(|err| err.message().to_string().into());
        self.signatures.templates = self.backend.signature_templates();
        self.refresh_signature_defaults(window, cx);
        cx.notify();
    }

    pub fn add_signature(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let taken: Vec<&str> = self
            .signatures
            .templates
            .iter()
            .map(|template| template.name.as_str())
            .collect();
        let name = (1..)
            .map(|number| match number {
                1 => "Signature".to_string(),
                number => format!("Signature {number}"),
            })
            .find(|name| !taken.contains(&name.as_str()))
            .unwrap_or_default();
        let template = SignatureTemplate::new(name, "", false);
        match save_template(self.backend.as_ref(), template, cx) {
            Ok(template) => {
                self.error = None;
                self.show_signature(template, window, cx);
                self.refresh_signatures(window, cx);
            }
            Err(err) => self.error = Some(err.message().to_string().into()),
        }
        cx.notify();
    }

    fn show_signature(
        &mut self,
        template: SignatureTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = Self::template_editor(template, window, cx);
        let is_new = editor.template.body.is_empty();
        let focus = if is_new {
            editor.name.focus_handle(cx)
        } else {
            editor.body.focus_handle(cx)
        };
        self.signatures.editor = Some(editor);
        focus.focus(window, cx);
        cx.notify();
    }

    fn delete_signature(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.signatures.editor.take() else {
            return;
        };
        let deleted = delete_template(self.backend.as_ref(), &editor.template.id, cx);
        self.error = deleted.err().map(|err| err.message().to_string().into());
        self.reload(window, cx);
        self.root_focus.focus(window, cx);
    }

    /// Keeps what the signature says when its format changes.
    pub fn set_signature_format(
        &mut self,
        is_html: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = &mut self.signatures.editor else {
            return;
        };
        if editor.template.is_html == is_html {
            return;
        }
        let body = editor.body.read(cx).text().to_string();
        let converted = if is_html {
            match editor.html_behind_text.take() {
                Some((text, html)) if text == body => html,
                _ if has_markup(&body) => body,
                _ => editor.template.sanitized_html_body(),
            }
        } else {
            let text = editor.template.plain_text_body();
            editor.html_behind_text = Some((text.clone(), body));
            text
        };
        editor.template.is_html = is_html;
        editor
            .body
            .update(cx, |input, cx| input.set_text(&converted, window, cx));
        self.save_signature(window, cx);
    }

    fn render_template_list(&self, cx: &mut Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        let open_id = self.open_signature().map(|template| template.id.clone());
        let rows = self
            .signatures
            .templates
            .iter()
            .enumerate()
            .map(|(index, template)| {
                let is_open = Some(&template.id) == open_id.as_ref();
                let shown = template.clone();
                let name = match template.name.trim() {
                    "" => "Untitled",
                    name => name,
                };
                div()
                    .id(("signature-row", index))
                    .debug_selector(move || format!("signature-row-{index}"))
                    .h(px(32.0))
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .rounded(px(Radius::SM))
                    .text_size(px(TypeScale::SM))
                    .cursor_pointer()
                    .when(is_open, |el| {
                        el.bg(colors.surface_2).font_weight(FontWeight::MEDIUM)
                    })
                    .hover(|style| style.bg(colors.surface_2))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.show_signature(shown.clone(), window, cx)
                    }))
                    .child(div().flex_1().min_w_0().truncate().child(name.to_string()))
                    .when(template.is_html, |el| {
                        el.child(
                            div()
                                .text_size(px(TypeScale::XS2))
                                .text_color(colors.text_3)
                                .child("HTML"),
                        )
                    })
            });
        div()
            .w(px(LIST_WIDTH))
            .flex_shrink_0()
            .p(px(8.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .border_r_1()
            .border_color(colors.border)
            .children(rows)
            .child(
                div()
                    .debug_selector(|| "signature-add".to_string())
                    .pt(px(6.0))
                    .flex()
                    .child(
                        Button::ghost("signature-add", "New Signature")
                            .size(ButtonSize::Xs)
                            .leading_icon(IconName::Plus)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.add_signature(window, cx)
                            })),
                    ),
            )
    }

    fn render_template_editor(
        &self,
        editor: &TemplateEditor,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let tokens = cx.noon();
        let colors = tokens.colors;
        let template = &editor.template;
        let is_html = template.is_html;
        let is_writing = editor.body.focus_handle(cx).is_focused(window);
        let format = SegmentedControl::new("signature-format")
            .size(SegmentedSize::Sm)
            .tab_stop(true)
            .segments(
                [("Plain text", false), ("HTML", true)].map(|(label, choice)| {
                    Segment::new(SharedString::from(format!("signature-{label}")), label)
                        .active(is_html == choice)
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.set_signature_format(choice, window, cx)
                        }))
                }),
            );
        let body = div()
            .px(px(10.0))
            .py(px(8.0))
            .rounded(px(Radius::MD))
            .border_1()
            .border_color(if is_writing {
                colors.ring_color
            } else {
                colors.input
            })
            .bg(colors.field)
            .when(is_writing, |el| el.shadow(tokens.shadows.ring))
            .when(is_html, |el| el.font_family(FontTokens::MONO_FAMILY))
            .child(editor.body.clone());
        let preview = if template.is_empty() {
            div()
                .text_size(px(TypeScale::SM))
                .text_color(colors.text_3)
                .child("Your signature appears here as you write it.")
                .into_any_element()
        } else {
            render_signature(template, editor.preview_id, cx)
        };
        let delete = if editor.is_deleting {
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(TypeScale::SM))
                        .child("Delete this signature? Accounts that use it send without one."),
                )
                .child(
                    Button::outline("signature-keep", "Keep")
                        .size(ButtonSize::Xs)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.ask_to_delete_signature(false, cx)
                        })),
                )
                .child(
                    div()
                        .debug_selector(|| "signature-delete-confirm".to_string())
                        .child(
                            Button::danger("signature-delete-confirm", "Delete Signature")
                                .size(ButtonSize::Xs)
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.delete_signature(window, cx)
                                })),
                        ),
                )
        } else {
            div().flex().justify_end().child(
                div()
                    .debug_selector(|| "signature-delete".to_string())
                    .child(
                        Button::danger_ghost("signature-delete", "Delete…")
                            .size(ButtonSize::Xs)
                            .leading_icon(IconName::Trash)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.ask_to_delete_signature(true, cx)
                            })),
                    ),
            )
        };
        div()
            .flex_1()
            .min_w_0()
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(px(12.0))
                    .child(
                        div().flex_1().min_w_0().child(
                            Field::new()
                                .label(Label::new("Name"))
                                .control(editor.name.clone()),
                        ),
                    )
                    .child(format),
            )
            .children(editor.problem.clone().map(|problem| {
                div()
                    .debug_selector(|| "signature-problem".to_string())
                    .child(HelpText::new(problem).danger(true))
            }))
            .child(
                Field::new()
                    .label(Label::new(if is_html { "HTML" } else { "Text" }))
                    .control(body),
            )
            .child(
                Field::new()
                    .label(Label::new("Preview"))
                    .control(
                        div()
                            .debug_selector(|| "signature-preview".to_string())
                            .child(signature_card(preview, cx)),
                    )
                    .help(HelpText::new(if has_images(template) {
                        "Recipients also see the images."
                    } else if is_html {
                        "Mail apps without HTML show the text alone."
                    } else {
                        "Added below your message."
                    })),
            )
            .child(delete)
    }

    fn ask_to_delete_signature(&mut self, is_deleting: bool, cx: &mut Context<Self>) {
        if let Some(editor) = &mut self.signatures.editor {
            editor.is_deleting = is_deleting;
            cx.notify();
        }
    }

    fn render_signature_defaults(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let colors = cx.noon().colors;
        let heading = |text: &'static str| {
            div()
                .w(px(DEFAULT_FIELD_WIDTH))
                .text_size(px(TypeScale::XS))
                .text_color(colors.text_2)
                .child(text)
        };
        let header = div()
            .flex()
            .gap(px(12.0))
            .pt(px(12.0))
            .child(div().flex_1())
            .child(heading("New messages"))
            .child(heading("Replies & forwards"));
        let rows = self.accounts.iter().filter_map(|account| {
            let fields = self.signatures.defaults.get(&account.id)?;
            let label = match account.display_name.trim() {
                "" => account.primary_email.clone(),
                label => label.to_string(),
            };
            Some(
                div()
                    .py(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(TypeScale::SM))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(label),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(TypeScale::XS))
                                    .text_color(colors.text_3)
                                    .child(account.primary_email.clone()),
                            ),
                    )
                    .child(fields.new_messages.clone())
                    .child(fields.replies.clone())
                    .into_any_element(),
            )
        });
        std::iter::once(header.into_any_element())
            .chain(rows)
            .collect()
    }

    pub(crate) fn render_signatures(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let error = self
            .error
            .clone()
            .map(|error| HelpText::new(error).danger(true));
        let Some(editor) = &self.signatures.editor else {
            let add = Button::primary("signature-add", "New Signature")
                .size(ButtonSize::Sm)
                .leading_icon(IconName::Plus)
                .on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.add_signature(window, cx)),
                );
            return div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    EmptyBlock::new("No signatures yet")
                        .icon(IconName::SquarePen)
                        .description("A signature goes below your messages, as plain text or HTML.")
                        .action(
                            div()
                                .debug_selector(|| "signature-add".to_string())
                                .child(add),
                        ),
                )
                .children(error)
                .into_any_element();
        };
        let manager = div()
            .flex()
            .items_stretch()
            .rounded(px(Radius::LG))
            .border_1()
            .border_color(colors.border)
            .child(self.render_template_list(cx))
            .child(self.render_template_editor(editor, window, cx));
        let defaults = self.render_signature_defaults(cx);
        div()
            .flex()
            .flex_col()
            .gap(px(24.0))
            .child(self.render_section("Signatures", manager, cx))
            .children(error)
            .child(self.render_section("Defaults", self.render_card(defaults, cx), cx))
            .into_any_element()
    }

    /// Which signatures the account uses, and the way to change that.
    pub(crate) fn render_account_signature_line(
        &self,
        account: &Account,
        index: usize,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let colors = cx.noon().colors;
        let name_of = |id: &Option<String>| {
            let mut templates = self.signatures.templates.iter();
            templates
                .find(|template| Some(&template.id) == id.as_ref())
                .map(|template| template.name.clone())
        };
        let settings = &account.settings;
        let text = match (
            name_of(&settings.default_new_signature_id),
            name_of(&settings.default_reply_signature_id),
        ) {
            (None, None) => "No signature".to_string(),
            (Some(new), Some(reply)) if new == reply => format!("Signature: {new}"),
            (Some(new), None) => format!("Signature: {new} for new messages"),
            (None, Some(reply)) => format!("Signature: {reply} for replies"),
            (Some(new), Some(reply)) => {
                format!("Signature: {new} for new messages, {reply} for replies")
            }
        };
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .text_size(px(TypeScale::XS))
            .text_color(colors.text_2)
            .child(
                Icon::new(IconName::SquarePen)
                    .size(12.0)
                    .color(colors.text_3),
            )
            .child(div().flex_1().min_w_0().truncate().child(text))
            .child(
                Button::outline(("edit-signatures", index), "Edit Signatures…")
                    .size(ButtonSize::Xs)
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.select_tab(SettingsTab::Signatures, window, cx)
                    })),
            )
    }
}

/// The preview only shows the signature. Its links lead nowhere.
impl MessageBodyHost for SettingsWindow {
    fn toggle_quote(&mut self, _: QuoteKey, _: &mut Context<Self>) {}

    fn open_link(&mut self, _: &str, _: &mut Window, _: &mut Context<Self>) {}
}

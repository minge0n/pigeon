use gpui::{
    AnyElement, App, ClickEvent, Context, DragMoveEvent, ExternalPaths, MouseButton, PlatformInput,
    Render, SharedString, Window, anchored, deferred, div, point, prelude::*, px, relative,
};
use noon::{
    Button, ButtonSize, Chip, DropdownMenu, FontWeight, Icon, IconButton, IconName, MenuEntry,
    MenuEntryItem, ModalOverlay, ModalSurface, NoonAppExt, Radius, Segment, SegmentedControl,
    SegmentedSize, Spinner, TypeScale, tabular_nums,
};
use pim_core::markdown_mime::ComposeMode;

use crate::actions::{
    AttachFiles, CTX_COMPOSER, CTX_POPOVER, ConfirmItem, Dismiss, FormatBold, FormatBulletedList,
    FormatCode, FormatItalic, FormatNumberedList, FormatQuote, FormatStrikethrough, InsertLink,
    SelectNextItem, SelectPrevItem, SendMessage, TogglePreview,
};
use crate::attachment_files::{filename_label, human_size};
use crate::composer::{
    Composer, ComposerPane, DraftStatus, MIN_BODY_HEIGHT, body_heights, invalid_recipient_message,
};
use crate::composer_format::MarkdownFormat;
use crate::reader_body::{BodyImage, BodyRenderer};

const MODAL_WIDTH: f32 = 680.0;
const MODAL_BOTTOM_INSET: f32 = 16.0;
const DOCKED_READER_MIN_HEIGHT: f32 = 160.0;
const SIDE_PADDING: f32 = 20.0;
const BODY_PADDING_TOP: f32 = 8.0;
const BODY_PADDING_BOTTOM: f32 = 14.0;
const FIELD_LABEL_WIDTH: f32 = 56.0;
const FROM_MENU_WIDTH: f32 = 320.0;
const MENU_SCRIM_LAYER: usize = 65;

struct FormatButton {
    id: &'static str,
    icon: IconName,
    label: &'static str,
    keys: &'static str,
    format: MarkdownFormat,
}

const INLINE_FORMATS: [FormatButton; 5] = [
    FormatButton {
        id: "format-bold",
        icon: IconName::Bold,
        label: "Bold",
        keys: "⌘B",
        format: MarkdownFormat::Bold,
    },
    FormatButton {
        id: "format-italic",
        icon: IconName::Italic,
        label: "Italic",
        keys: "⌘I",
        format: MarkdownFormat::Italic,
    },
    FormatButton {
        id: "format-strikethrough",
        icon: IconName::Strikethrough,
        label: "Strikethrough",
        keys: "⇧⌘X",
        format: MarkdownFormat::Strikethrough,
    },
    FormatButton {
        id: "format-code",
        icon: IconName::Code,
        label: "Code",
        keys: "⌘E",
        format: MarkdownFormat::Code,
    },
    FormatButton {
        id: "format-link",
        icon: IconName::Link,
        label: "Link",
        keys: "⇧⌘K",
        format: MarkdownFormat::Link,
    },
];

const BLOCK_FORMATS: [FormatButton; 3] = [
    FormatButton {
        id: "format-bulleted-list",
        icon: IconName::List,
        label: "Bulleted list",
        keys: "⇧⌘8",
        format: MarkdownFormat::BulletedList,
    },
    FormatButton {
        id: "format-numbered-list",
        icon: IconName::ListOrdered,
        label: "Numbered list",
        keys: "⇧⌘7",
        format: MarkdownFormat::NumberedList,
    },
    FormatButton {
        id: "format-quote",
        icon: IconName::Quote,
        label: "Quote",
        keys: "⇧⌘.",
        format: MarkdownFormat::Quote,
    },
];

/// GPUI delivers no drop while the keyboard was the last input, which is the normal case for
/// someone who types a message and then drags in a file from Finder. A mouse move ends that.
fn accept_drop_after_typing(
    drag: &DragMoveEvent<ExternalPaths>,
    window: &mut Window,
    cx: &mut App,
) {
    if !window.last_input_was_keyboard() {
        return;
    }
    let move_event = drag.event.clone();
    window.defer(cx, move |window, cx| {
        window.dispatch_event(PlatformInput::MouseMove(move_event), cx);
    });
}

impl Composer {
    fn render_envelope_row(&self, content: impl IntoElement, cx: &App) -> gpui::Div {
        div()
            .flex_shrink_0()
            .min_h(px(40.0))
            .px(px(SIDE_PADDING))
            .py(px(7.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .border_b_1()
            .border_color(cx.noon().colors.border)
            .child(content)
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        let (icon, title) = match self.draft.mode {
            ComposeMode::New => (IconName::SquarePen, "New message"),
            ComposeMode::Reply => (IconName::Reply, "Reply"),
            ComposeMode::ReplyAll => (IconName::ReplyAll, "Reply all"),
            ComposeMode::Forward => (IconName::Forward, "Forward"),
        };
        let context = (!self.shows_subject()).then(|| self.draft.subject.clone());
        let segment = |id: &'static str, label: &'static str, pane: ComposerPane| {
            Segment::new(id, label).active(self.pane == pane).on_click(
                cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.set_pane(pane, window, cx)
                }),
            )
        };
        let panes = SegmentedControl::new("composer-panes")
            .size(SegmentedSize::Sm)
            .segment(segment("composer-write", "Write", ComposerPane::Write))
            .segment(segment(
                "composer-preview",
                "Preview",
                ComposerPane::Preview,
            ));

        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(8.0))
            .h(px(if self.is_modal() { 48.0 } else { 44.0 }))
            .pl(px(SIDE_PADDING))
            .pr(px(12.0))
            .border_b_1()
            .border_color(colors.border)
            .child(Icon::new(icon).size(14.0).color(colors.text_2))
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(TypeScale::SM))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .font_features(tabular_nums())
                    .children(context),
            )
            .child(
                div()
                    .id("composer-panes-tip")
                    .flex_shrink_0()
                    .tooltip(|_, cx| {
                        noon::tooltip_view("See what you send", Some("⇧⌘P".into()), cx)
                    })
                    .child(panes),
            )
            .child(
                IconButton::new("composer-close", IconName::X)
                    .size(28.0)
                    .icon_size(14.0)
                    .tooltip("Save draft and close")
                    .shortcut("esc")
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.close(window, cx);
                    })),
            )
    }

    fn render_from_row(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        let sender = self
            .sending_account()
            .map(|account| account.primary_email.clone())
            .unwrap_or_default();
        let trigger = div()
            .id("composer-from")
            .debug_selector(|| "composer-from".to_string())
            .h(px(24.0))
            .px(px(8.0))
            .ml(px(-8.0))
            .flex()
            .items_center()
            .gap(px(6.0))
            .rounded(px(Radius::XS))
            .text_size(px(TypeScale::SM))
            .cursor_pointer()
            .hover(|style| style.bg(colors.surface_2))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.open_from_menu(window, cx);
            }))
            .child(sender)
            .child(
                Icon::new(IconName::ChevronsUpDown)
                    .size(12.0)
                    .color(colors.text_3),
            );
        let entries = self
            .accounts
            .iter()
            .enumerate()
            .map(|(index, account)| {
                let name = account.display_name.trim();
                let label = if name.is_empty() {
                    account.primary_email.clone()
                } else {
                    format!("{name} · {}", account.primary_email)
                };
                MenuEntry::item(
                    MenuEntryItem::new(("composer-from-account", index), label)
                        .checked(account.id == self.draft.account_id)
                        .active(self.from_menu == Some(index))
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.choose_account(index, window, cx)
                        })),
                )
            })
            .collect();
        let is_open = self.from_menu.is_some();

        let content = div()
            .key_context(CTX_POPOVER)
            .track_focus(&self.from_menu_focus)
            .on_action(cx.listener(|this, _: &SelectPrevItem, _, cx| this.move_from_menu(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNextItem, _, cx| this.move_from_menu(1, cx)))
            .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| {
                if let Some(index) = this.from_menu {
                    this.choose_account(index, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                this.close_from_menu(window, cx);
            }))
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .child(
                div()
                    .w(px(FIELD_LABEL_WIDTH))
                    .flex_shrink_0()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .child("From"),
            )
            .child(
                DropdownMenu::new(trigger, entries)
                    .open(is_open)
                    .dense(true)
                    .width(FROM_MENU_WIDTH),
            )
            .when(is_open, |el| {
                let viewport = window.viewport_size();
                el.child(
                    deferred(
                        anchored().position(point(px(0.0), px(0.0))).child(
                            div()
                                .w(viewport.width)
                                .h(viewport.height)
                                .occlude()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        cx.stop_propagation();
                                        window.prevent_default();
                                        this.close_from_menu(window, cx);
                                    }),
                                ),
                        ),
                    )
                    .with_priority(MENU_SCRIM_LAYER),
                )
            });
        self.render_envelope_row(content, cx)
    }

    fn render_envelope(&self, window: &Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let colors = cx.noon().colors;
        let mut rows = Vec::new();
        if self.accounts.len() > 1 {
            rows.push(self.render_from_row(window, cx).into_any_element());
        }
        let copies_toggle = (!self.shows_copies).then(|| {
            div()
                .id("composer-show-copies")
                .flex_shrink_0()
                .h(px(24.0))
                .px(px(6.0))
                .flex()
                .items_center()
                .rounded(px(Radius::XS))
                .text_size(px(TypeScale::XS))
                .text_color(colors.text_3)
                .cursor_pointer()
                .hover(|style| style.bg(colors.surface_2).text_color(colors.text_1))
                .on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.show_copies(window, cx)),
                )
                .child("Cc Bcc")
        });
        rows.push(
            self.render_envelope_row(self.to.clone(), cx)
                .children(copies_toggle)
                .into_any_element(),
        );
        if self.shows_copies {
            for field in [&self.cc, &self.bcc] {
                rows.push(
                    self.render_envelope_row(field.clone(), cx)
                        .into_any_element(),
                );
            }
        }
        if let Some(email) = self.invalid_recipient(cx) {
            rows.push(
                div()
                    .debug_selector(|| "composer-invalid-recipient".to_string())
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(SIDE_PADDING))
                    .py(px(6.0))
                    .border_b_1()
                    .border_color(colors.border)
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.danger.text)
                    .child(
                        Icon::new(IconName::AlertCircle)
                            .size(13.0)
                            .color(colors.danger.text),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(invalid_recipient_message(&email)),
                    )
                    .into_any_element(),
            );
        }
        if self.shows_subject() {
            rows.push(
                self.render_envelope_row(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_weight(FontWeight::MEDIUM)
                        .child(self.subject.clone()),
                    cx,
                )
                .into_any_element(),
            );
        }
        rows
    }

    fn render_format_strip(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        let is_disabled = self.pane == ComposerPane::Preview;
        let mut button = |action: FormatButton| {
            let format = action.format;
            IconButton::new(action.id, action.icon)
                .size(26.0)
                .icon_size(15.0)
                .disabled(is_disabled)
                .tooltip(action.label)
                .shortcut(action.keys)
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.format(format, window, cx)
                }))
        };
        div()
            .flex_shrink_0()
            .debug_selector(|| "composer-format-strip".to_string())
            .flex()
            .items_center()
            .gap(px(2.0))
            .px(px(SIDE_PADDING - 6.0))
            .pt(px(8.0))
            .children(INLINE_FORMATS.map(&mut button))
            .child(
                div()
                    .w(px(1.0))
                    .h(px(14.0))
                    .mx(px(6.0))
                    .bg(colors.border_strong),
            )
            .children(BLOCK_FORMATS.map(&mut button))
    }

    fn render_preview(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let image_for = |_: &pim_core::email_ast::ImageSource| BodyImage::Placeholder;
        let mut renderer = BodyRenderer::new(
            self.preview_id,
            colors,
            &self.preview_open_quotes,
            &image_for,
        );
        let blocks = self
            .preview
            .as_ref()
            .map(|ast| renderer.blocks(&ast.blocks, cx))
            .unwrap_or_default();
        let (preferred_height, max_height) = body_heights(self.draft.mode);
        div()
            .id("composer-preview-body")
            .debug_selector(|| "composer-preview-body".to_string())
            .track_focus(&self.preview_focus)
            .flex_initial()
            .min_h(px(MIN_BODY_HEIGHT))
            .max_h(px(max_height))
            .overflow_y_scroll()
            .child(
                div()
                    .min_h(px(preferred_height))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .text_size(px(TypeScale::MD))
                    .line_height(relative(1.6))
                    .text_color(colors.text_1)
                    .when(blocks.is_empty(), |el| {
                        el.child(
                            div()
                                .text_size(px(TypeScale::SM))
                                .text_color(colors.text_3)
                                .child("Nothing to preview yet."),
                        )
                    })
                    .children(blocks),
            )
            .into_any_element()
    }

    fn render_attachments(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let colors = cx.noon().colors;
        let is_loading = self.loading_attachments > 0;
        if self.draft.attachments.is_empty() && !is_loading {
            return None;
        }
        let chips = self
            .draft
            .attachments
            .iter()
            .enumerate()
            .map(|(index, file)| {
                let size = human_size(file.bytes.len() as u64);
                Chip::new(format!("{} · {size}", filename_label(&file.filename))).on_remove(
                    ("composer-attachment-remove", index),
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.remove_attachment(index, cx);
                    }),
                )
            });
        Some(
            div()
                .debug_selector(|| "composer-attachments".to_string())
                .flex_shrink_0()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .px(px(SIDE_PADDING))
                .pb(px(10.0))
                .children(chips)
                .when(is_loading, |el| {
                    el.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .text_size(px(TypeScale::XS))
                            .text_color(colors.text_3)
                            .child(Spinner::new().size(12.0))
                            .child("Adding files…"),
                    )
                }),
        )
    }

    fn render_quote_toggle(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let colors = cx.noon().colors;
        let included = self.draft.quoted_context.as_ref()?.include_in_send;
        Some(
            div()
                .id("composer-quote-toggle")
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(6.0))
                .h(px(28.0))
                .px(px(8.0))
                .rounded(px(Radius::XS))
                .text_size(px(TypeScale::XS))
                .text_color(colors.text_3)
                .cursor_pointer()
                .hover(|style| style.bg(colors.surface_2).text_color(colors.text_1))
                .on_click(
                    cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_quoted_original(cx)),
                )
                .child(
                    Icon::new(if included {
                        IconName::Check
                    } else {
                        IconName::Minus
                    })
                    .size(12.0)
                    .color(colors.text_3),
                )
                .child("Quote original"),
        )
    }

    fn footer_status(&self) -> Option<(SharedString, bool)> {
        if let Some(error) = &self.error {
            return Some((error.clone(), true));
        }
        match self.draft_status {
            DraftStatus::Unsaved => None,
            DraftStatus::Saving => Some(("Saving…".into(), false)),
            DraftStatus::Saved => Some(("Draft saved".into(), false)),
            DraftStatus::Failed => Some(("Draft not saved".into(), true)),
        }
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        let status = self.footer_status().map(|(text, is_problem)| {
            div()
                .truncate()
                .text_color(if is_problem {
                    colors.danger.text
                } else {
                    colors.text_3
                })
                .child(text)
        });
        let discard = if self.is_modal() {
            Button::ghost("composer-discard", "Discard draft")
                .size(ButtonSize::Sm)
                .leading_icon(IconName::Trash)
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.discard(window, cx)))
                .into_any_element()
        } else {
            IconButton::new("composer-discard", IconName::Trash)
                .size(28.0)
                .icon_size(15.0)
                .tooltip("Discard draft")
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.discard(window, cx)))
                .into_any_element()
        };
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(16.0))
            .py(px(10.0))
            .border_t_1()
            .border_color(colors.border)
            .child(
                Button::primary("composer-send", "Send")
                    .size(ButtonSize::Sm)
                    .kbd("⌘↵")
                    .loading(self.is_sending)
                    .on_click(
                        cx.listener(|this, _: &ClickEvent, window, cx| this.send(window, cx)),
                    ),
            )
            .child(
                IconButton::new("composer-attach", IconName::Paperclip)
                    .size(28.0)
                    .icon_size(15.0)
                    .tooltip("Attach files…")
                    .shortcut("⇧⌘U")
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.prompt_for_attachments(window, cx)
                    })),
            )
            .children(self.render_quote_toggle(cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(TypeScale::XS))
                    .children(status),
            )
            .child(discard)
    }
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let header = self.render_header(cx);
        let footer = self.render_footer(cx);
        let message = match self.pane {
            ComposerPane::Write => self.body.clone().into_any_element(),
            ComposerPane::Preview => self.render_preview(cx),
        };
        let content = div()
            .id("composer-content")
            .flex_initial()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .children(self.render_envelope(window, cx))
            .child(self.render_format_strip(cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_initial()
                    .min_h(px(MIN_BODY_HEIGHT + BODY_PADDING_TOP + BODY_PADDING_BOTTOM))
                    .px(px(SIDE_PADDING))
                    .pt(px(BODY_PADDING_TOP))
                    .pb(px(BODY_PADDING_BOTTOM))
                    .child(message),
            )
            .children(self.render_attachments(cx));

        let root = div()
            .key_context(CTX_COMPOSER)
            .debug_selector(|| "composer".to_string())
            .on_action(cx.listener(|this, _: &SendMessage, window, cx| this.send(window, cx)))
            .on_action(cx.listener(|this, _: &AttachFiles, window, cx| {
                this.prompt_for_attachments(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &TogglePreview, window, cx| this.toggle_preview(window, cx)),
            )
            .when(self.pane == ComposerPane::Preview, |el| {
                el.on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                    this.set_pane(ComposerPane::Write, window, cx)
                }))
            })
            .drag_over::<ExternalPaths>(|style, _, _, _| style.opacity(0.75))
            .on_drag_move(accept_drop_after_typing)
            .on_drop(cx.listener(|this, dropped: &ExternalPaths, window, cx| {
                this.attach_paths(dropped.paths().to_vec(), window, cx)
            }))
            .w_full();
        macro_rules! bind_formats {
            ($root:expr, $($action:ty => $format:ident),+ $(,)?) => {
                $root$(.on_action(cx.listener(|this, _: &$action, window, cx| {
                    this.format_from_keyboard(MarkdownFormat::$format, window, cx)
                })))+
            };
        }
        let root = bind_formats!(root,
            FormatBold => Bold,
            FormatItalic => Italic,
            FormatStrikethrough => Strikethrough,
            FormatCode => Code,
            InsertLink => Link,
            FormatBulletedList => BulletedList,
            FormatNumberedList => NumberedList,
            FormatQuote => Quote,
        );

        let window_height = window.viewport_size().height / px(1.0);
        if self.is_modal() {
            let max_height = window_height - ModalOverlay::TOP_INSET_PX - MODAL_BOTTOM_INSET;
            return root.flex().justify_center().child(
                ModalSurface::new()
                    .max_width(MODAL_WIDTH)
                    .max_height(max_height)
                    .child(header)
                    .child(content)
                    .child(footer),
            );
        }
        root.flex()
            .flex_col()
            .flex_shrink_0()
            .max_h(px(window_height - DOCKED_READER_MIN_HEIGHT))
            .border_t_1()
            .border_color(colors.border_strong)
            .bg(colors.bg)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if !window.default_prevented() {
                        this.refocus(window, cx);
                        window.prevent_default();
                    }
                }),
            )
            .child(header)
            .child(content)
            .child(footer)
    }
}

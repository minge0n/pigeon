use gpui::{
    AnyElement, ClickEvent, ClipboardItem, Context, FocusHandle, Role, SharedString, Window, div,
    prelude::*, px, relative,
};
use noon::{
    Button, ButtonSize, FontWeight, Icon, IconName, MotionDuration, MotionExt, NoonAppExt, Radius,
    SETTLE_RISE_PX, TypeScale,
};

use crate::actions::Dismiss;
use crate::ai_chat::AiChat;
use crate::external_urls::{open_external_web_url, web_url};
use crate::link_tracking::message_link;

const TITLE: &str = "Open External Link?";
const WARNING: &str =
    "AI wrote this link. Its address can carry text from your mail to the site, so check it first.";
/// A longer address scrolls.
const ADDRESS_MAX_HEIGHT: f32 = 120.0;

/// A link in an answer that was clicked, and that opens only once the user says so. Mail that the
/// assistant read can make it write any address, with text from other mail in it.
pub(crate) struct ClickedLink {
    /// What the browser gets, in the form that hides nothing.
    address: SharedString,
    focus: FocusHandle,
}

impl AiChat {
    /// Asks about a link to a web page. Other links do nothing.
    pub(crate) fn ask_about_link(
        &mut self,
        href: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(url) = web_url(&message_link(href, cx)) else {
            tracing::warn!("an AI answer links to something that is not a web page");
            return;
        };
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        self.clicked_link = Some(ClickedLink {
            address: url.to_string().into(),
            focus,
        });
        cx.notify();
    }

    fn close_link(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<SharedString> {
        let link = self.clicked_link.take()?;
        self.focus_input(window, cx);
        Some(link.address)
    }

    pub(crate) fn render_clicked_link(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let link = self.clicked_link.as_ref()?;
        let colors = cx.noon().colors;
        let address = link.address.clone();
        let selector = format!("ai-chat-link-address {address}");
        let button = |name: &'static str, button: Button| {
            let button = button.size(ButtonSize::Xs).tab_stop(true);
            div().debug_selector(move || name.to_string()).child(button)
        };
        let open = Button::primary("ai-chat-link-open", "Open Link").on_click(cx.listener(
            |this, _: &ClickEvent, window, cx| {
                if let Some(address) = this.close_link(window, cx) {
                    open_external_web_url(&address, cx);
                }
            },
        ));
        let copy = Button::outline("ai-chat-link-copy", "Copy Link").on_click(cx.listener(
            |this, _: &ClickEvent, window, cx| {
                if let Some(address) = this.close_link(window, cx) {
                    cx.write_to_clipboard(ClipboardItem::new_string(address.to_string()));
                }
            },
        ));
        let cancel = Button::ghost("ai-chat-link-cancel", "Cancel").on_click(cx.listener(
            |this, _: &ClickEvent, window, cx| {
                this.close_link(window, cx);
            },
        ));
        let panel = div()
            .id("ai-chat-link")
            .debug_selector(|| "ai-chat-link".to_string())
            .track_focus(&link.focus)
            .role(Role::AlertDialog)
            .aria_label(TITLE)
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                this.close_link(window, cx);
            }))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .mx(px(14.0))
            .mb(px(12.0))
            .p(px(12.0))
            .rounded(px(Radius::LG))
            .border_1()
            .border_color(colors.border_strong)
            .bg(colors.card_bg)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(
                        Icon::new(IconName::External)
                            .size(14.0)
                            .color(colors.text_2),
                    )
                    .child(TITLE),
            )
            .child(
                div()
                    .id("ai-chat-link-address")
                    .debug_selector(move || selector)
                    .max_h(px(ADDRESS_MAX_HEIGHT))
                    .overflow_y_scroll()
                    .min_w_0()
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(Radius::SM))
                    .bg(colors.surface_2)
                    .font_family(cx.noon_fonts().mono)
                    .text_size(px(TypeScale::XS))
                    .line_height(relative(1.5))
                    .child(address),
            )
            .child(
                div()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_2)
                    .child(WARNING),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(6.0))
                    .child(button("ai-chat-link-open", open))
                    .child(button("ai-chat-link-copy", copy))
                    .child(button("ai-chat-link-cancel", cancel)),
            )
            .rise_in("ai-chat-link-in", SETTLE_RISE_PX, MotionDuration::SETTLE);
        Some(panel.into_any_element())
    }
}

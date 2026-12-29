use gpui::{AnyElement, Context, Focusable, Window, prelude::*};
use noon::{Button, ToastTone, tooltip_view};
use pigeon_ai::{AiCapability, AiError};

use crate::ai;
use crate::conversation_summary::mail_button;
use crate::workspace::PigeonWorkspace;

impl PigeonWorkspace {
    /// Replaces the phrase in the search field with the filter it stands for. The user sees the
    /// filter, can change it, and gets the phrase back with Undo.
    pub(crate) fn search_with_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let phrase = self.mail.search_query.trim().to_string();
        if !self.mail.search_open || phrase.is_empty() {
            self.open_search(window, cx);
            return;
        }
        self.mail.search_input.focus_handle(cx).focus(window, cx);
        let request = self.backend.compile_search(phrase);
        self.mail.ai_search = Some(cx.spawn_in(window, async move |this, cx| {
            let filter = request.await.map(|compiled| compiled.fts_query);
            this.update_in(cx, |this, window, cx| {
                this.apply_ai_filter(filter, window, cx)
            })
            .ok();
        }));
        cx.notify();
    }

    fn apply_ai_filter(
        &mut self,
        filter: Result<String, AiError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mail.ai_search = None;
        cx.notify();
        match filter {
            Ok(filter) if filter.trim().is_empty() => self.push_toast(
                "AI found nothing to filter by. Name a sender, a date or a word.",
                ToastTone::Default,
                false,
                cx,
            ),
            Ok(filter) => {
                let input = self.mail.search_input.clone();
                input.update(cx, |input, cx| input.replace_text(&filter, window, cx));
            }
            Err(err) => self.push_toast(ai::problem(&err, cx).message, ToastTone::Error, false, cx),
        }
    }

    pub(crate) fn render_ai_search_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        ai::offers(AiCapability::NaturalLanguageSearch, cx).then(|| {
            let button = Button::outline("ai-search", "Search with AI")
                .loading(self.mail.ai_search.is_some())
                .disabled(self.mail.search_query.trim().is_empty());
            mail_button("ai-search", button, Self::search_with_ai, cx)
                .tooltip(|_, cx| {
                    tooltip_view("Search with AI turns your words into a filter", None, cx)
                })
                .into_any_element()
        })
    }
}

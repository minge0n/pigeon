use std::ops::Range;

use gpui::{AnyElement, App, Context, div, prelude::*, px, relative};
use noon::{NoonAppExt, Radius, TypeScale};
use pigeon_core::email_ast::{EmailBodyInput, build_email_ast};
use pigeon_core::model::{Account, MessageId, SignatureTemplate};

use crate::bridge::{BackendError, MailUiBackend};
use crate::preferences::Preferences;
use crate::reader_body::{BodyImage, BodyRenderer, MessageBodyHost};

/// The line that separates a signature from the message in plain text.
const SIGNATURE_MARK: &str = "--";

/// The backend keeps the templates. Composer reads them from the preferences, so every change goes
/// to both.
fn mirror(backend: &dyn MailUiBackend, cx: &mut App) {
    let templates = backend.signature_templates();
    Preferences::update(cx, |preferences| {
        preferences.signature_templates = templates.clone()
    });
}

pub(crate) fn save_template(
    backend: &dyn MailUiBackend,
    template: SignatureTemplate,
    cx: &mut App,
) -> Result<SignatureTemplate, BackendError> {
    let saved = backend.upsert_signature_template(template)?;
    mirror(backend, cx);
    Ok(saved)
}

pub(crate) fn delete_template(
    backend: &dyn MailUiBackend,
    template_id: &str,
    cx: &mut App,
) -> Result<(), BackendError> {
    backend.delete_signature_template(template_id)?;
    mirror(backend, cx);
    Ok(())
}

/// Brings the signatures up to date at launch: the text that earlier versions kept for each account
/// becomes a template that the account uses.
pub(crate) fn prepare(backend: &dyn MailUiBackend, cx: &mut App) {
    for account in backend.accounts() {
        let Some(text) = Preferences::global(cx)
            .signature_for(account.id)
            .map(str::to_string)
        else {
            continue;
        };
        if let Err(err) = adopt(backend, &account, text) {
            tracing::warn!(error = %err, "could not turn a signature into a template");
            continue;
        }
        Preferences::update(cx, |preferences| {
            preferences.account_signatures.remove(&account.id);
        });
    }
    mirror(backend, cx);
}

fn adopt(backend: &dyn MailUiBackend, account: &Account, text: String) -> Result<(), BackendError> {
    let label = match account.display_name.trim() {
        "" => account.primary_email.as_str(),
        label => label,
    };
    let template = SignatureTemplate::new(label, text, false);
    let id = backend.upsert_signature_template(template)?.id;
    let settings = &account.settings;
    let or_adopted = |chosen: &Option<String>| chosen.clone().or_else(|| Some(id.clone()));
    backend.set_account_default_signatures(
        account.id,
        or_adopted(&settings.default_new_signature_id),
        or_adopted(&settings.default_reply_signature_id),
    )?;
    Ok(())
}

/// Where the plain form of an HTML signature lies at the end of a saved draft, whose text part
/// carries it below a line with two dashes.
pub(crate) fn plain_form_at_end(body: &str, template: &SignatureTemplate) -> Option<Range<usize>> {
    if !template.is_html {
        return None;
    }
    let plain = template.plain_text_body();
    let wanted: Vec<&str> = plain.lines().map(str::trim_end).collect();
    if wanted.is_empty() {
        return None;
    }
    let trimmed = body.trim_end();
    let lines: Vec<&str> = trimmed.lines().collect();
    let first = lines.len().checked_sub(wanted.len())?;
    let is_same = lines[first..]
        .iter()
        .zip(&wanted)
        .all(|(line, wanted)| line.trim_end() == *wanted);
    if !is_same {
        return None;
    }
    let has_mark = first > 0 && lines[first - 1].trim_end() == SIGNATURE_MARK;
    let cut = if has_mark { first - 1 } else { first };
    let kept: usize = lines[..cut].iter().map(|line| line.len() + 1).sum();
    Some(body[..kept.min(body.len())].trim_end().len()..body.len())
}

/// A signature as a recipient sees it. Links do nothing here.
pub(crate) fn render_signature<H: MessageBodyHost>(
    template: &SignatureTemplate,
    preview_id: MessageId,
    cx: &mut Context<H>,
) -> AnyElement {
    let colors = cx.noon().colors;
    let html = template.sanitized_html_body();
    let ast = build_email_ast(&EmailBodyInput {
        html: Some(&html),
        plain_text: None,
        known_cids: &Default::default(),
        calendar_banner: None,
    });
    let open_quotes = Default::default();
    let image_for = |_: &pigeon_core::email_ast::ImageSource| BodyImage::Placeholder;
    let mut renderer = BodyRenderer::new(preview_id, colors, &open_quotes, &image_for);
    let blocks = renderer.blocks(&ast.blocks, cx);
    div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .min_w_0()
        .text_size(px(TypeScale::BASE))
        .line_height(relative(1.5))
        .text_color(colors.text_1)
        .children(blocks)
        .into_any_element()
}

/// The frame around a rendered signature.
pub(crate) fn signature_card(content: AnyElement, cx: &App) -> gpui::Div {
    let colors = cx.noon().colors;
    div()
        .min_w_0()
        .px(px(14.0))
        .py(px(12.0))
        .rounded(px(Radius::MD))
        .border_1()
        .border_color(colors.border)
        .bg(colors.card_bg)
        .child(content)
}

/// Whether recipients see more than the preview shows.
pub(crate) fn has_images(template: &SignatureTemplate) -> bool {
    template.is_html && template.body.to_ascii_lowercase().contains("<img")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plain_form_of_an_html_signature_is_found_below_its_dashes() {
        let template = SignatureTemplate::new("Work", "<b>Min Kim</b><br>Acme", true);
        let body = "Hello\n\nSee you\n\n-- \nMin Kim\nAcme\n";
        let range = plain_form_at_end(body, &template).expect("found");
        assert_eq!(&body[..range.start], "Hello\n\nSee you");

        let unmarked = "Hello\n\nMin Kim\nAcme";
        let range = plain_form_at_end(unmarked, &template).expect("found");
        assert_eq!(&unmarked[..range.start], "Hello");

        assert_eq!(plain_form_at_end("Hello\n\nMin Kim, Acme", &template), None);
        let plain = SignatureTemplate::new("Work", "Min Kim", false);
        assert_eq!(plain_form_at_end("Hello\n\nMin Kim", &plain), None);
    }
}

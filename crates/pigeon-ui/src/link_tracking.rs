use gpui::App;
use url::{Url, form_urlencoded};

use crate::external_urls::open_external_web_url;
use crate::preferences::Preferences;

/// Query parameters that only tell the sender who clicked, and from where, besides every `utm_` one.
const TRACKING_PARAMETERS: [&str; 12] = [
    "fbclid", "gclid", "dclid", "msclkid", "yclid", "twclid", "igshid", "mc_eid", "mkt_tok", "_gl",
    "_hsenc", "_hsmi",
];

fn is_tracking(pair: &str) -> bool {
    form_urlencoded::parse(pair.as_bytes())
        .next()
        .is_some_and(|(name, _)| {
            let name = name.to_ascii_lowercase();
            name.starts_with("utm_") || TRACKING_PARAMETERS.contains(&name.as_str())
        })
}

/// The link without tracking parameters. The other parameters keep their order and their encoding,
/// and a link without tracking comes back as it was written.
pub fn without_tracking(href: &str) -> String {
    let Ok(mut url) = Url::parse(href.trim()) else {
        return href.to_string();
    };
    let Some(query) = url.query() else {
        return href.to_string();
    };
    let pairs: Vec<&str> = query.split('&').collect();
    let kept: Vec<&str> = pairs
        .iter()
        .copied()
        .filter(|pair| !is_tracking(pair))
        .collect();
    if kept.len() == pairs.len() {
        return href.to_string();
    }
    let kept = (!kept.is_empty()).then(|| kept.join("&"));
    url.set_query(kept.as_deref());
    url.to_string()
}

/// The link that Pigeon follows for one in a message.
pub(crate) fn message_link(href: &str, cx: &App) -> String {
    if Preferences::global(cx).strip_link_tracking {
        without_tracking(href)
    } else {
        href.to_string()
    }
}

/// Opens a link from a message in the browser.
pub(crate) fn open_message_link(href: &str, cx: &App) {
    open_external_web_url(&message_link(href, cx), cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_tracking_parameters_leave_a_link() {
        for (link, clean) in [
            (
                "https://shop.example/a%20b/?id=7&utm_source=mail&q=caf%C3%A9+au+lait&gclid=x#top",
                "https://shop.example/a%20b/?id=7&q=caf%C3%A9+au+lait#top",
            ),
            (
                "https://shop.example/sale?UTM_Campaign=may&fbclid=1&mc_eid=2&mkt_tok=3",
                "https://shop.example/sale",
            ),
            (
                "https://shop.example/p?utm_id=1&utm_source_platform=2&Utm_Creative_Format=3&utm_marketing_tactic=4&id=7",
                "https://shop.example/p?id=7",
            ),
            (
                "https://shop.example/p?dclid=1&MSCLKID=2&yclid=3&twclid=4&igshid=5&_gl=6&_hsenc=7&_hsmi=8",
                "https://shop.example/p",
            ),
            (
                "https://shop.example?utm=keep&autm_foo=keep&source=keep&my_utm_source=keep",
                "https://shop.example?utm=keep&autm_foo=keep&source=keep&my_utm_source=keep",
            ),
            ("not a link?utm_source=mail", "not a link?utm_source=mail"),
        ] {
            assert_eq!(without_tracking(link), clean);
        }
    }
}

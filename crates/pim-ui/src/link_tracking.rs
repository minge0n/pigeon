use gpui::App;
use url::{Url, form_urlencoded};

use crate::preferences::Preferences;

/// Query parameters that only tell the sender who clicked, and from where.
const TRACKING_PARAMETERS: [&str; 9] = [
    "utm_source",
    "utm_medium",
    "utm_campaign",
    "utm_term",
    "utm_content",
    "fbclid",
    "gclid",
    "mc_eid",
    "mkt_tok",
];

fn is_tracking(pair: &str) -> bool {
    form_urlencoded::parse(pair.as_bytes())
        .next()
        .is_some_and(|(name, _)| {
            TRACKING_PARAMETERS
                .iter()
                .any(|tracking| name.eq_ignore_ascii_case(tracking))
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

/// Opens a link from a message in the browser.
pub(crate) fn open_message_link(href: &str, cx: &App) {
    if Preferences::global(cx).strip_link_tracking {
        cx.open_url(&without_tracking(href));
    } else {
        cx.open_url(href);
    }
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
                "https://shop.example?utm=keep&source=keep&my_utm_source=keep",
                "https://shop.example?utm=keep&source=keep&my_utm_source=keep",
            ),
            ("not a link?utm_source=mail", "not a link?utm_source=mail"),
        ] {
            assert_eq!(without_tracking(link), clean);
        }
    }
}

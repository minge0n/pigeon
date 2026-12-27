use std::collections::BTreeSet;
use std::io::Cursor;

use http::StatusCode;
use libdav::dav::FoundCollection;
use libdav::encoding::normalise_percent_encoded;
use libdav::requests::ParseResponseError;
use libdav::{PropertyName, names};
use quick_xml::Writer;
use quick_xml::events::{BytesEnd, BytesStart, Event};

use crate::driver::ConnectorError;

pub const NS_DAV: &str = "DAV:";
pub const NS_CALDAV: &str = "urn:ietf:params:xml:ns:caldav";
pub const NS_CALENDAR_SERVER: &str = "http://calendarserver.org/ns/";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CalendarMetaProps {
    pub ctag: Option<String>,
    pub timezone_vcal: Option<String>,
}

pub fn build_calendar_meta_propfind_xml() -> Result<String, ConnectorError> {
    let mut writer = Writer::new(Cursor::new(Vec::new()));

    let mut propfind = BytesStart::new("D:propfind");
    propfind.push_attribute(("xmlns:D", NS_DAV));
    propfind.push_attribute(("xmlns:CS", NS_CALENDAR_SERVER));
    propfind.push_attribute(("xmlns:C", NS_CALDAV));

    writer
        .write_event(Event::Start(propfind))
        .map_err(xml_write_err)?;
    writer
        .write_event(Event::Start(BytesStart::new("D:prop")))
        .map_err(xml_write_err)?;
    writer
        .write_event(Event::Empty(BytesStart::new("CS:getctag")))
        .map_err(xml_write_err)?;
    writer
        .write_event(Event::Empty(BytesStart::new("C:calendar-timezone")))
        .map_err(xml_write_err)?;
    writer
        .write_event(Event::End(BytesEnd::new("D:prop")))
        .map_err(xml_write_err)?;
    writer
        .write_event(Event::End(BytesEnd::new("D:propfind")))
        .map_err(xml_write_err)?;

    let bytes = writer.into_inner().into_inner();
    String::from_utf8(bytes)
        .map_err(|e| ConnectorError::Permanent(format!("invalid UTF-8 in PROPFIND XML: {e}")))
}

pub fn parse_calendar_meta_response(body: &[u8]) -> Result<CalendarMetaProps, ConnectorError> {
    let xml_text = std::str::from_utf8(body).map_err(|e| {
        ConnectorError::Permanent(format!("CalDAV XML response is not valid UTF-8: {e}"))
    })?;
    let doc = roxmltree::Document::parse(xml_text)
        .map_err(|e| ConnectorError::Permanent(format!("failed to parse CalDAV XML: {e}")))?;

    let ctag = doc
        .descendants()
        .find(|node| {
            node.is_element()
                && node.tag_name().name() == "getctag"
                && (node.tag_name().namespace() == Some(NS_CALENDAR_SERVER)
                    || node.tag_name().namespace().is_none())
        })
        .or_else(|| {
            doc.descendants()
                .find(|node| node.is_element() && node.tag_name().name() == "getctag")
        })
        .and_then(|node| node.text())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let timezone_vcal = doc
        .descendants()
        .find(|node| node.is_element() && node.tag_name().name() == "calendar-timezone")
        .and_then(|node| node.text())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    Ok(CalendarMetaProps {
        ctag,
        timezone_vcal,
    })
}

pub static CURRENT_USER_PRIVILEGE_SET: PropertyName =
    PropertyName::from_static(NS_DAV, "current-user-privilege-set");

static SCHEDULE_INBOX: PropertyName = PropertyName::from_static(NS_CALDAV, "schedule-inbox");
static SCHEDULE_OUTBOX: PropertyName = PropertyName::from_static(NS_CALDAV, "schedule-outbox");

pub fn parse_calendar_write_access(listing: &roxmltree::Document<'_>) -> Vec<bool> {
    listing
        .descendants()
        .filter(|node| node.tag_name() == names::RESPONSE)
        .filter(|response| is_calendar_response(*response))
        .map(|response| holds_events(response) && grants_changes(response))
        .collect()
}

pub fn parse_propfind_hrefs(
    body: &[u8],
    property: &PropertyName,
) -> Result<Vec<String>, ParseResponseError> {
    let xml_text = std::str::from_utf8(body)?;
    let doc = roxmltree::Document::parse(xml_text)?;
    let mut hrefs = Vec::new();
    for response in doc
        .root_element()
        .descendants()
        .filter(|node| node.tag_name() == names::RESPONSE)
    {
        for propstat in ok_propstats(response) {
            for prop in propstat
                .descendants()
                .filter(|node| node.tag_name() == *property)
            {
                for href_node in prop
                    .children()
                    .filter(|node| node.tag_name() == names::HREF)
                {
                    if let Some(raw) = href_node.text().map(str::trim).filter(|s| !s.is_empty()) {
                        hrefs.push(extract_href_path(raw));
                    }
                }
            }
        }
    }
    Ok(hrefs)
}

pub fn parse_calendar_collections(
    doc: &roxmltree::Document<'_>,
    requested_home_href: &str,
    additional_properties: &[&'static PropertyName],
) -> Result<Vec<(FoundCollection, bool)>, ParseResponseError> {
    let mut items = Vec::new();
    let normalized_requested = comparable_href(requested_home_href);

    for response in doc
        .root_element()
        .descendants()
        .filter(|node| node.tag_name() == names::RESPONSE)
    {
        let has_propstat = response
            .children()
            .any(|node| node.tag_name() == names::PROPSTAT);
        if !has_propstat {
            if let Some(status) = direct_status_code(response) {
                if is_transient_discovery_status(status) {
                    return Err(ParseResponseError::BadStatusCode(status));
                }
                if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
                    && response_href(response)
                        .is_some_and(|href| comparable_href(&href) == normalized_requested)
                {
                    return Err(ParseResponseError::BadStatusCode(status));
                }
            }
            continue;
        }

        for propstat in response
            .children()
            .filter(|node| node.tag_name() == names::PROPSTAT)
        {
            if let Some(status) = direct_status_code(propstat)
                && is_transient_discovery_status(status)
            {
                return Err(ParseResponseError::BadStatusCode(status));
            }
        }

        if !is_calendar_response(response) {
            continue;
        }

        let Some(href) = response_href(response) else {
            continue;
        };

        let etag = reported_property(response, &names::GETETAG)
            .and_then(|node| node.text())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let supports_sync =
            reported_property(response, &names::SUPPORTED_REPORT_SET).is_some_and(|node| {
                node.descendants()
                    .any(|child| child.tag_name() == names::SYNC_COLLECTION)
            });

        let properties = additional_properties
            .iter()
            .map(|property| {
                let value = reported_property_with_local_fallback(response, property)
                    .and_then(|node| node.text())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                (*property, value)
            })
            .collect();

        let is_writable = holds_events(response) && grants_changes(response);
        items.push((
            FoundCollection {
                href,
                etag,
                supports_sync,
                properties,
            },
            is_writable,
        ));
    }

    Ok(items)
}

pub fn extract_href_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let path = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        url::Url::parse(trimmed)
            .map(|parsed| parsed.path().to_string())
            .unwrap_or_else(|_| trimmed.to_string())
    } else {
        trimmed.to_string()
    };
    let normalized = normalise_percent_encoded(&path)
        .map(|cow| cow.into_owned())
        .unwrap_or(path);
    if normalized.is_empty() {
        "/".to_string()
    } else {
        normalized
    }
}

fn comparable_href(raw: &str) -> String {
    extract_href_path(raw).trim_end_matches('/').to_string()
}

fn response_href(response: roxmltree::Node<'_, '_>) -> Option<String> {
    response
        .children()
        .find(|node| node.tag_name() == names::HREF)
        .or_else(|| {
            response
                .descendants()
                .find(|node| node.tag_name() == names::HREF)
        })
        .and_then(|node| node.text())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(extract_href_path)
}

fn direct_status_code(node: roxmltree::Node<'_, '_>) -> Option<StatusCode> {
    node.children()
        .find(|child| child.tag_name() == names::STATUS)
        .and_then(|status| status.text())
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .and_then(|code| StatusCode::from_u16(code).ok())
}

fn is_transient_discovery_status(status: StatusCode) -> bool {
    status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS
}

fn ok_propstats<'a, 'input>(
    response: roxmltree::Node<'a, 'input>,
) -> impl Iterator<Item = roxmltree::Node<'a, 'input>> {
    response
        .children()
        .filter(|node| node.tag_name() == names::PROPSTAT)
        .filter(|propstat| direct_status_code(*propstat).is_none_or(|status| status.is_success()))
}

fn is_calendar_response(response: roxmltree::Node<'_, '_>) -> bool {
    let Some(kind) = reported_property(response, &names::RESOURCETYPE) else {
        return false;
    };
    let is_calendar = kind
        .descendants()
        .any(|node| node.tag_name() == names::CALENDAR);
    let is_schedule_box = kind
        .descendants()
        .any(|node| node.tag_name() == SCHEDULE_INBOX || node.tag_name() == SCHEDULE_OUTBOX);
    is_calendar && !is_schedule_box
}

fn reported_property<'a, 'input>(
    response: roxmltree::Node<'a, 'input>,
    property: &PropertyName,
) -> Option<roxmltree::Node<'a, 'input>> {
    ok_propstats(response).find_map(|propstat| {
        propstat
            .descendants()
            .find(|node| node.tag_name() == *property)
    })
}

fn reported_property_with_local_fallback<'a, 'input>(
    response: roxmltree::Node<'a, 'input>,
    property: &PropertyName,
) -> Option<roxmltree::Node<'a, 'input>> {
    reported_property(response, property).or_else(|| {
        ok_propstats(response).find_map(|propstat| {
            propstat
                .descendants()
                .find(|node| node.tag_name().name() == property.name())
        })
    })
}

/// RFC 4791 section 5.2.3: a calendar that does not list its component types takes all of them.
fn holds_events(response: roxmltree::Node<'_, '_>) -> bool {
    let Some(set) = reported_property(response, &names::SUPPORTED_CALENDAR_COMPONENT_SET) else {
        return true;
    };
    let mut components = set
        .descendants()
        .filter(|node| node.tag_name() == names::COMP)
        .filter_map(|component| component.attribute("name"))
        .peekable();
    components.peek().is_none() || components.any(|name| name.eq_ignore_ascii_case("VEVENT"))
}

/// One flag stands for creating, changing and deleting, so all three have to be granted.
fn grants_changes(response: roxmltree::Node<'_, '_>) -> bool {
    let Some(set) = reported_property(response, &CURRENT_USER_PRIVILEGE_SET) else {
        return true;
    };
    let granted: BTreeSet<&str> = set
        .descendants()
        .filter(|node| node.tag_name().name() == "privilege")
        .flat_map(|privilege| privilege.children())
        .filter(|node| node.tag_name().namespace() == Some(NS_DAV))
        .map(|node| node.tag_name().name())
        .collect();
    ["all", "write"].iter().any(|name| granted.contains(name))
        || ["write-content", "bind", "unbind"]
            .iter()
            .all(|name| granted.contains(name))
}

pub fn parse_dav_error_precondition(body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?;
    let doc = roxmltree::Document::parse(text).ok()?;
    let root = doc.root_element();
    if root.tag_name().name() == "error" {
        root.children()
            .find(|n| n.is_element())
            .map(|n| n.tag_name().name().to_string())
    } else {
        None
    }
}

pub fn parse_apple_color_hex(raw: &str) -> Option<u32> {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    let rgb_hex = match hex.len() {
        6 => hex,
        8 => &hex[..6],
        _ => return None,
    };
    u32::from_str_radix(rgb_hex, 16).ok()
}

fn xml_write_err(err: std::io::Error) -> ConnectorError {
    ConnectorError::Permanent(format!("failed to construct CalDAV XML request: {err}"))
}

#[cfg(test)]
mod tests {
    use http::StatusCode;
    use libdav::names;
    use libdav::requests::ParseResponseError;

    use super::parse_calendar_collections;

    #[test]
    fn partial_server_error_or_rate_limit_propstat_rejects_calendar_discovery() {
        for (status_line, expected) in [
            (
                "HTTP/1.1 500 Internal Server Error",
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                "HTTP/1.1 503 Service Unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                "HTTP/1.1 429 Too Many Requests",
                StatusCode::TOO_MANY_REQUESTS,
            ),
        ] {
            let xml = format!(
                r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/cal/personal/</D:href>
    <D:propstat>
      <D:prop>
        <D:resourcetype><D:collection/><C:calendar/></D:resourcetype>
        <D:displayname>Personal</D:displayname>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/cal/work/</D:href>
    <D:propstat>
      <D:prop><D:resourcetype/></D:prop>
      <D:status>{status_line}</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#
            );
            let doc = roxmltree::Document::parse(&xml).expect("parse xml");
            let err = parse_calendar_collections(&doc, "/cal/", &[&names::DISPLAY_NAME])
                .expect_err("transient propstat failure must not return partial calendar list");
            assert!(
                matches!(err, ParseResponseError::BadStatusCode(code) if code == expected),
                "expected {expected}, got {err:?}"
            );
        }

        let direct_503 = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/cal/personal/</D:href>
    <D:propstat>
      <D:prop><D:resourcetype><D:collection/><C:calendar/></D:resourcetype></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/cal/work/</D:href>
    <D:status>HTTP/1.1 503 Service Unavailable</D:status>
  </D:response>
</D:multistatus>"#;
        let doc = roxmltree::Document::parse(direct_503).expect("parse xml");
        let err = parse_calendar_collections(&doc, "/cal/", &[&names::DISPLAY_NAME])
            .expect_err("direct 503 response must not return partial calendar list");
        assert!(matches!(
            err,
            ParseResponseError::BadStatusCode(StatusCode::SERVICE_UNAVAILABLE)
        ));
    }

    #[test]
    fn missing_optional_property_404_propstat_still_parses_calendar() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:A="http://apple.com/ns/ical/">
  <D:response>
    <D:href>/cal/personal/</D:href>
    <D:propstat>
      <D:prop>
        <D:resourcetype><D:collection/><C:calendar/></D:resourcetype>
        <D:displayname>Personal</D:displayname>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
    <D:propstat>
      <D:prop><A:calendar-color/></D:prop>
      <D:status>HTTP/1.1 404 Not Found</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;
        let doc = roxmltree::Document::parse(xml).expect("parse xml");
        let found = parse_calendar_collections(
            &doc,
            "/cal/",
            &[&names::DISPLAY_NAME, &names::CALENDAR_COLOUR],
        )
        .expect("404 on optional property must not fail discovery");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0.href, "/cal/personal/");
    }
}

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use pigeon_connector::caldav::CalDavConfig;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::ME;

/// What a calendar tells about itself, besides its name.
#[derive(Debug, Clone, Copy, Default)]
pub struct Reported {
    /// The content of `current-user-privilege-set`, or `None` when the server does not know it.
    pub privileges: Option<&'static str>,
    /// The content of `supported-calendar-component-set`, or `None` when it is missing.
    pub components: Option<&'static str>,
}

#[derive(Debug, Clone)]
struct Resource {
    version: u32,
    ics: String,
}

#[derive(Debug, Default)]
struct State {
    schedules_itself: bool,
    calendars: Vec<(&'static str, Reported)>,
    resources: BTreeMap<String, Resource>,
    deleted: BTreeMap<String, u32>,
    version: u32,
    requests: Vec<(String, String)>,
}

/// A loopback CalDAV server with real `If-Match` and `If-None-Match` rules. The methods act as
/// another calendar program on the same account would.
pub struct CalDavServer {
    server: MockServer,
    state: Arc<Mutex<State>>,
}

struct Responder(Arc<Mutex<State>>);

fn event_href(calendar: &str, file: &str) -> String {
    format!("/calendars/me/{calendar}/{file}")
}

impl CalDavServer {
    /// A server that leaves the mail to guests and organizers to its clients.
    pub async fn start(calendars: &[(&'static str, Reported)]) -> Self {
        Self::start_with(calendars, false).await
    }

    /// A server with RFC 6638 `calendar-auto-schedule`.
    pub async fn start_scheduling(calendars: &[(&'static str, Reported)]) -> Self {
        Self::start_with(calendars, true).await
    }

    async fn start_with(calendars: &[(&'static str, Reported)], schedules_itself: bool) -> Self {
        let state = Arc::new(Mutex::new(State {
            schedules_itself,
            calendars: calendars.to_vec(),
            ..State::default()
        }));
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(Responder(Arc::clone(&state)))
            .mount(&server)
            .await;
        Self { server, state }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("server state")
    }

    pub fn config(&self) -> CalDavConfig {
        CalDavConfig::basic(self.server.uri(), ME, "secret")
            .with_insecure_http(true)
            .with_display_name(Some("Me".to_string()))
    }

    pub fn save(&self, calendar: &str, file: &str, ics: &str) {
        self.state()
            .save(&event_href(calendar, file), ics.to_string());
    }

    pub fn report(&self, calendar: &str, reported: Reported) {
        for (name, current) in &mut self.state().calendars {
            if *name == calendar {
                *current = reported;
            }
        }
    }

    /// Every resource of a calendar, unfolded.
    pub fn resources(&self, calendar: &str) -> Vec<String> {
        let folder = event_href(calendar, "");
        self.state()
            .resources
            .iter()
            .filter(|(href, _)| href.starts_with(&folder))
            .map(|(_, resource)| resource.ics.replace("\r\n ", ""))
            .collect()
    }

    /// The paths that were requested with this method.
    pub fn requested(&self, method: &str) -> Vec<String> {
        self.state()
            .requests
            .iter()
            .filter(|(requested, _)| requested == method)
            .map(|(_, path)| path.clone())
            .collect()
    }
}

impl State {
    fn save(&mut self, href: &str, ics: String) -> u32 {
        self.version += 1;
        let version = self.version;
        self.resources
            .insert(href.to_string(), Resource { version, ics });
        self.deleted.remove(href);
        version
    }

    fn home_listing(&self) -> String {
        self.calendars
            .iter()
            .map(|(name, reported)| {
                let mut known = format!(
                    "<D:resourcetype><D:collection/><C:calendar/></D:resourcetype>\
                     <D:displayname>{name}</D:displayname>\
                     <D:supported-report-set><D:supported-report><D:report><D:sync-collection/>\
                     </D:report></D:supported-report></D:supported-report-set>"
                );
                let mut unknown = String::new();
                for (property, content) in [
                    ("D:current-user-privilege-set", reported.privileges),
                    ("C:supported-calendar-component-set", reported.components),
                ] {
                    match content {
                        Some(content) => {
                            known.push_str(&format!("<{property}>{content}</{property}>"));
                        }
                        None => unknown.push_str(&format!("<{property}/>")),
                    }
                }
                format!(
                    "<D:response><D:href>{}</D:href>\
                     <D:propstat><D:prop>{known}</D:prop>\
                     <D:status>HTTP/1.1 200 OK</D:status></D:propstat>\
                     <D:propstat><D:prop>{unknown}</D:prop>\
                     <D:status>HTTP/1.1 404 Not Found</D:status></D:propstat></D:response>",
                    event_href(name, "")
                )
            })
            .collect()
    }

    /// Answers `sync-collection` with what changed since the token, and `calendar-multiget` with
    /// the resources it names.
    fn report(&self, folder: &str, body: &str) -> String {
        let is_multiget = body.contains("calendar-multiget");
        let since: u32 = body
            .split_once("token-")
            .and_then(|(_, rest)| rest.split('<').next())
            .and_then(|version| version.parse().ok())
            .unwrap_or_default();
        let is_wanted = |href: &str, version: u32| {
            href.starts_with(folder)
                && if is_multiget {
                    body.contains(href)
                } else {
                    version > since
                }
        };
        let resources = self
            .resources
            .iter()
            .filter(|(href, resource)| is_wanted(href, resource.version))
            .map(|(href, Resource { version, ics })| {
                format!(
                    "<D:response><D:href>{href}</D:href><D:propstat><D:prop>\
                     <D:getetag>\"v{version}\"</D:getetag><C:calendar-data>{ics}</C:calendar-data>\
                     </D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
                )
            });
        let deleted = self
            .deleted
            .iter()
            .filter(|(href, version)| is_wanted(href, **version))
            .map(|(href, _)| {
                format!(
                    "<D:response><D:href>{href}</D:href>\
                     <D:status>HTTP/1.1 404 Not Found</D:status></D:response>"
                )
            });
        resources.chain(deleted).collect()
    }

    fn change(&mut self, request: &Request) -> ResponseTemplate {
        let href = request.url.path().to_string();
        let header = |name: &str| {
            let value = request.headers.get(name)?;
            value.to_str().ok().map(str::to_string)
        };
        let current = self
            .resources
            .get(&href)
            .map(|resource| format!("\"v{}\"", resource.version));
        let is_allowed = match (&current, header("If-Match")) {
            (Some(etag), Some(expected)) => *etag == expected,
            (Some(_), None) => header("If-None-Match").is_none(),
            (None, expected) => expected.is_none(),
        };
        if !is_allowed {
            return ResponseTemplate::new(412);
        }
        if request.method.as_str() == "DELETE" {
            self.resources.remove(&href);
            self.version += 1;
            self.deleted.insert(href, self.version);
            return ResponseTemplate::new(204);
        }
        let ics = String::from_utf8(request.body.clone()).expect("UTF-8 iCalendar");
        let etag = format!("\"v{}\"", self.save(&href, ics));
        ResponseTemplate::new(201).insert_header("ETag", etag.as_str())
    }
}

fn multistatus(content: &str) -> ResponseTemplate {
    ResponseTemplate::new(207)
        .insert_header("Content-Type", "application/xml; charset=utf-8")
        .set_body_string(format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\" \
             xmlns:C=\"urn:ietf:params:xml:ns:caldav\">{content}</D:multistatus>"
        ))
}

fn principal_property(href: &str, property: &str) -> ResponseTemplate {
    multistatus(&format!(
        "<D:response><D:href>{href}</D:href><D:propstat><D:prop>{property}</D:prop>\
         <D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
    ))
}

impl Respond for Responder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut state = self.0.lock().expect("server state");
        let path = request.url.path().to_string();
        let method = request.method.as_str().to_string();
        state.requests.push((method.clone(), path.clone()));
        let body = String::from_utf8_lossy(&request.body);
        match (method.as_str(), path.as_str()) {
            ("GET", "/.well-known/caldav") => {
                ResponseTemplate::new(301).insert_header("Location", "/dav/")
            }
            ("GET", _) => ResponseTemplate::new(200),
            ("OPTIONS", _) => {
                let mut features = "1, 2, 3, access-control, calendar-access".to_string();
                if state.schedules_itself {
                    features.push_str(", calendar-schedule, calendar-auto-schedule");
                }
                ResponseTemplate::new(200).insert_header("DAV", features.as_str())
            }
            ("PROPFIND", "/dav/") => principal_property(
                &path,
                "<D:current-user-principal><D:href>/principals/me/</D:href>\
                 </D:current-user-principal>",
            ),
            ("PROPFIND", "/principals/me/") if body.contains("calendar-home-set") => {
                principal_property(
                    &path,
                    "<C:calendar-home-set><D:href>/calendars/me/</D:href></C:calendar-home-set>",
                )
            }
            ("PROPFIND", "/principals/me/") => principal_property(
                &path,
                &format!(
                    "<C:calendar-user-address-set><D:href>mailto:{ME}</D:href>\
                     </C:calendar-user-address-set>"
                ),
            ),
            ("PROPFIND", "/calendars/me/") => multistatus(&state.home_listing()),
            ("REPORT", folder) => multistatus(&format!(
                "{}<D:sync-token>token-{}</D:sync-token>",
                state.report(folder, &body),
                state.version
            )),
            ("PUT" | "DELETE", _) => state.change(request),
            _ => ResponseTemplate::new(404),
        }
    }
}

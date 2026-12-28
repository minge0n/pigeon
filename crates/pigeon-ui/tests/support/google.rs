//! A Google on this Mac: its token and userinfo endpoints, Gmail over IMAP and SMTP, and Google
//! Calendar. A test also plays the part of the browser. Nothing leaves the loopback interface.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use pigeon_connector::caldav::CalDavConfig;
use pigeon_connector::google_cal_oauth::{GoogleOAuthClientConfig, pkce_s256_challenge};
use pigeon_connector::imap_smtp::{ImapAuth, ImapSmtpConfig};
use pigeon_connector::{AccountConnection, ProbeTimeouts, verify_imap_smtp_caldav_connection};
use pigeon_ui::sqlite_backend::{GoogleAccountCheck, GoogleServices};
use pigeon_ui::{AccountVerificationError, ConnectionVerifier};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use url::Url;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};
use zeroize::Zeroizing;

use crate::servers::imap_server::loopback_tls;

pub const CLIENT_ID: &str = "pigeon-desktop.oauth.example";
pub const APP_PASSWORD: &str = "abcdefghijklmnop";

#[derive(Default)]
struct Session {
    /// Who chose an account in the browser.
    email: String,
    challenge: String,
    sign_ins: usize,
    hides_identity: bool,
}

impl Session {
    fn access_token(&self) -> String {
        format!("access-{}", self.sign_ins)
    }
}

type Shared = Arc<Mutex<Session>>;

pub struct FakeGoogle {
    web: MockServer,
    ca_der: Vec<u8>,
    imap_port: u16,
    smtp_port: u16,
    session: Shared,
}

/// A letter in the inbox that the Gmail API serves.
pub struct ApiLetter {
    pub id: &'static str,
    pub rfc_message_id: &'static str,
    pub subject: &'static str,
}

/// What the browser was asked to open.
pub struct AuthorizePage {
    pub params: HashMap<String, String>,
}

impl AuthorizePage {
    pub fn open(url: &str) -> Self {
        let url = Url::parse(url).expect("a URL");
        Self {
            params: url.query_pairs().into_owned().collect(),
        }
    }

    pub fn param(&self, name: &str) -> &str {
        self.params.get(name).map(String::as_str).unwrap_or("")
    }

    async fn return_to_pigeon(&self, answer: &[(&str, &str)]) {
        let mut back = Url::parse(self.param("redirect_uri")).expect("a redirect address");
        back.query_pairs_mut()
            .append_pair("state", self.param("state"))
            .extend_pairs(answer);
        let port = back.port().expect("a loopback port");
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("Pigeon listens");
        let target = format!("{}?{}", back.path(), back.query().unwrap_or(""));
        let request = format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        stream.write_all(request.as_bytes()).await.expect("ask");
        let mut page = String::new();
        stream.read_to_string(&mut page).await.expect("a page");
        assert!(page.starts_with("HTTP/1.1 200"), "{page}");
    }

    pub async fn deny(&self) {
        self.return_to_pigeon(&[("error", "access_denied")]).await;
    }

    /// Whether Pigeon still waits for the browser.
    pub async fn is_awaited(&self) -> bool {
        let port = Url::parse(self.param("redirect_uri"))
            .ok()
            .and_then(|url| url.port())
            .expect("a loopback port");
        TcpStream::connect(("127.0.0.1", port)).await.is_ok()
    }
}

fn sasl_payload(encoded: &str) -> String {
    let bytes = BASE64.decode(encoded.trim()).unwrap_or_default();
    String::from_utf8(bytes).unwrap_or_default()
}

/// Google ties a token to the account it was made for.
fn accepts_token(session: &Shared, encoded: &str) -> bool {
    let session = session.lock().expect("session");
    sasl_payload(encoded)
        == format!(
            "user={}\u{1}auth=Bearer {}\u{1}\u{1}",
            session.email,
            session.access_token()
        )
}

fn imap_reply(session: &Shared, line: &str) -> String {
    let mut words = line.splitn(3, ' ');
    let tag = words.next().unwrap_or("*");
    let command = words.next().unwrap_or("").to_ascii_uppercase();
    let rest = words.next().unwrap_or("");
    let is_allowed = match command.as_str() {
        "AUTHENTICATE" => accepts_token(session, rest.rsplit(' ').next().unwrap_or("")),
        "LOGIN" => rest.contains(APP_PASSWORD),
        _ => true,
    };
    if !is_allowed {
        return format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials (Failure)\r\n");
    }
    let data = match command.as_str() {
        "CAPABILITY" => "* CAPABILITY IMAP4rev1 AUTH=XOAUTH2 SASL-IR\r\n",
        "LIST" => "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n",
        "LOGOUT" => "* BYE\r\n",
        _ => "",
    };
    format!("{data}{tag} OK done\r\n")
}

fn smtp_reply(session: &Shared, line: &str) -> String {
    let command = line.to_ascii_uppercase();
    let encoded = line.rsplit(' ').next().unwrap_or("");
    if command.starts_with("EHLO") {
        return "250-localhost\r\n250 AUTH XOAUTH2 PLAIN LOGIN\r\n".to_string();
    }
    if command.starts_with("AUTH") {
        let is_allowed = if command.contains("XOAUTH2") {
            accepts_token(session, encoded)
        } else {
            sasl_payload(encoded).ends_with(APP_PASSWORD)
        };
        return if is_allowed {
            "235 accepted\r\n".to_string()
        } else {
            "535 5.7.8 Username and Password not accepted\r\n".to_string()
        };
    }
    "250 OK\r\n".to_string()
}

async fn serve_lines(
    tls: TlsAcceptor,
    session: Shared,
    greeting: &'static str,
    reply: fn(&Shared, &str) -> String,
) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (tls, session) = (tls.clone(), session.clone());
            tokio::spawn(async move {
                let Ok(stream) = tls.accept(tcp).await else {
                    return;
                };
                let (read, mut write) = tokio::io::split(stream);
                let mut lines = BufReader::new(read).lines();
                write.write_all(greeting.as_bytes()).await.ok();
                while let Ok(Some(line)) = lines.next_line().await {
                    let answer = reply(&session, &line);
                    if write.write_all(answer.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

fn calendar_reply(session: &Shared, request: &Request) -> ResponseTemplate {
    let session = session.lock().expect("session");
    let bearer = format!("Bearer {}", session.access_token());
    let is_allowed = request
        .headers
        .get("authorization")
        .is_some_and(|sent| sent.as_bytes() == bearer.as_bytes());
    let owner = request.url.path().split('/').nth(3).unwrap_or("");
    if !is_allowed || owner.replace("%40", "@") != session.email {
        return ResponseTemplate::new(401);
    }
    let base = format!("/caldav/v2/{owner}");
    let properties = if request.url.path().ends_with("/user") {
        format!(
            "<d:current-user-principal><d:href>{base}/user</d:href></d:current-user-principal>\
             <c:calendar-home-set><d:href>{base}/events/</d:href></c:calendar-home-set>"
        )
    } else {
        "<d:resourcetype><d:collection/><c:calendar/></d:resourcetype>\
         <d:displayname>Work</d:displayname>\
         <c:supported-calendar-component-set><c:comp name=\"VEVENT\"/>\
         </c:supported-calendar-component-set>"
            .to_string()
    };
    ResponseTemplate::new(207)
        .insert_header("content-type", "application/xml; charset=utf-8")
        .insert_header("DAV", "1, 2, calendar-access")
        .set_body_string(format!(
            "<?xml version=\"1.0\"?>\
             <d:multistatus xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\">\
             <d:response><d:href>{}</d:href><d:propstat><d:prop>{properties}</d:prop>\
             <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>",
            request.url.path()
        ))
}

fn token_reply(session: &Shared, request: &Request) -> ResponseTemplate {
    let form: HashMap<String, String> = url::form_urlencoded::parse(&request.body)
        .into_owned()
        .collect();
    let session = session.lock().expect("session");
    let verifier = form.get("code_verifier").map(String::as_str).unwrap_or("");
    let is_valid = form.get("client_id").map(String::as_str) == Some(CLIENT_ID)
        && form.get("code") == Some(&format!("code-{}", session.sign_ins))
        && pkce_s256_challenge(verifier) == session.challenge;
    if !is_valid {
        return ResponseTemplate::new(400).set_body_json(json!({ "error": "invalid_grant" }));
    }
    ResponseTemplate::new(200).set_body_json(json!({
        "access_token": session.access_token(),
        "refresh_token": format!("refresh-{}", session.sign_ins),
        "expires_in": 3600,
        "token_type": "Bearer",
    }))
}

fn userinfo_reply(session: &Shared) -> ResponseTemplate {
    let session = session.lock().expect("session");
    if session.hides_identity {
        return ResponseTemplate::new(503);
    }
    ResponseTemplate::new(200).set_body_json(json!({ "email": session.email, "name": "Min Kim" }))
}

impl FakeGoogle {
    pub async fn start() -> Self {
        let session = Shared::default();
        let (ca_der, tls) = loopback_tls();
        let imap_port = serve_lines(
            tls.clone(),
            session.clone(),
            "* OK [CAPABILITY IMAP4rev1 AUTH=XOAUTH2 SASL-IR] ready\r\n",
            imap_reply,
        )
        .await;
        let smtp_port =
            serve_lines(tls, session.clone(), "220 localhost ESMTP\r\n", smtp_reply).await;

        let web = MockServer::start().await;
        let shared = session.clone();
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(move |request: &Request| token_reply(&shared, request))
            .mount(&web)
            .await;
        let shared = session.clone();
        Mock::given(method("GET"))
            .and(path("/userinfo"))
            .respond_with(move |_: &Request| userinfo_reply(&shared))
            .mount(&web)
            .await;
        for verb in ["PROPFIND", "OPTIONS"] {
            let shared = session.clone();
            Mock::given(method(verb))
                .respond_with(move |request: &Request| calendar_reply(&shared, request))
                .mount(&web)
                .await;
        }
        Self {
            web,
            ca_der,
            imap_port,
            smtp_port,
            session,
        }
    }

    pub fn client(&self) -> GoogleOAuthClientConfig {
        GoogleOAuthClientConfig {
            token_endpoint: format!("{}/token", self.web.uri()),
            ..GoogleOAuthClientConfig::new(CLIENT_ID, Some("desktop-secret".to_string()))
        }
    }

    /// Where the Gmail and Google Calendar APIs answer.
    pub fn api_base_url(&self) -> String {
        self.web.uri()
    }

    /// Google no longer says who a token belongs to.
    pub fn hide_identity(&self) {
        self.session.lock().expect("session").hides_identity = true;
    }

    /// Serves an inbox and an empty calendar over the Google APIs, to whoever signs in first.
    pub async fn serve_api(&self, owner: &str, letters: &[ApiLetter]) {
        let listed: Vec<_> = letters
            .iter()
            .map(|letter| json!({ "id": letter.id, "threadId": letter.id }))
            .collect();
        let mut replies = vec![
            (
                "/gmail/v1/users/me/profile".to_string(),
                json!({ "emailAddress": owner, "historyId": "300" }),
            ),
            (
                "/gmail/v1/users/me/labels".to_string(),
                json!({ "labels": [{ "id": "INBOX", "name": "INBOX", "type": "system" }] }),
            ),
            (
                "/gmail/v1/users/me/messages".to_string(),
                json!({ "messages": listed }),
            ),
            (
                "/users/me/calendarList".to_string(),
                json!({ "items": [{
                    "id": owner, "summary": "Min", "timeZone": "UTC",
                    "accessRole": "owner", "primary": true
                }]}),
            ),
            (
                format!("/calendars/{}/events", owner.replace('@', "%40")),
                json!({ "timeZone": "UTC", "nextSyncToken": "sync-1", "items": [] }),
            ),
        ];
        replies.extend(letters.iter().map(|letter| {
            let message = json!({
                "id": letter.id,
                "threadId": letter.id,
                "labelIds": ["INBOX"],
                "payload": {
                    "mimeType": "text/plain",
                    "headers": [
                        { "name": "From", "value": "alice@example.com" },
                        { "name": "To", "value": owner },
                        { "name": "Subject", "value": letter.subject },
                        { "name": "Date", "value": "Mon, 21 Sep 2026 14:13:20 +0000" },
                        { "name": "Message-ID", "value": letter.rfc_message_id }
                    ],
                    "body": { "size": 4, "data": "Qm9keQ" }
                }
            });
            (
                format!("/gmail/v1/users/me/messages/{}", letter.id),
                message,
            )
        }));
        for (at, body) in replies {
            Mock::given(method("GET"))
                .and(path(at))
                .and(header("authorization", "Bearer access-1"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&self.web)
                .await;
        }
    }

    fn mail_servers(&self, email: &str) -> ImapSmtpConfig {
        let mut config = ImapSmtpConfig::standard(email, "127.0.0.1", "127.0.0.1");
        config.imap_port = self.imap_port;
        config.smtp_port = self.smtp_port;
        config.server_name_override = Some("localhost".to_string());
        config.custom_ca_der = Some(self.ca_der.clone());
        config
    }

    /// Signs in to these servers with the tokens that Pigeon got from the sign-in.
    pub fn services(self: &Arc<Self>, client: Option<GoogleOAuthClientConfig>) -> GoogleServices {
        let google = Arc::clone(self);
        GoogleServices {
            client,
            userinfo_endpoint: format!("{}/userinfo", self.web.uri()),
            verifier: Arc::new(move |check: GoogleAccountCheck| {
                let google = Arc::clone(&google);
                Box::pin(async move {
                    let owner = check.email.replace('@', "%40");
                    let principal = format!("{}/caldav/v2/{owner}/user", google.web.uri());
                    let caldav =
                        CalDavConfig::dynamic_bearer(principal, check.token_source.clone())
                            .with_insecure_http(true);
                    let timeouts = ProbeTimeouts::default();
                    if !check.scopes.includes_mail() {
                        let calendars =
                            pigeon_connector::verify_google_caldav_oauth(&caldav, timeouts).await?;
                        return Ok(pigeon_connector::ConnectionProbeReport {
                            mailbox_count: 0,
                            calendar_count: Some(calendars),
                        });
                    }
                    let connection = AccountConnection {
                        imap_smtp: google.mail_servers(&check.email),
                        auth: ImapAuth::dynamic_xoauth2(&check.email, check.token_source),
                        caldav: check.scopes.includes_calendar().then_some(caldav),
                    };
                    verify_imap_smtp_caldav_connection(&connection, timeouts).await
                })
            }),
        }
    }

    /// Checks an app password against the same servers. No calendar takes one.
    pub fn password_verifier(self: &Arc<Self>) -> ConnectionVerifier {
        let google = Arc::clone(self);
        let runtime = tokio::runtime::Handle::current();
        Arc::new(move |request| {
            assert_eq!(request.imap_host, "imap.gmail.com");
            assert_eq!(
                request.caldav_url, None,
                "Google Calendar refuses passwords"
            );
            let google = Arc::clone(&google);
            let check = runtime.spawn(async move {
                let connection = AccountConnection {
                    imap_smtp: google.mail_servers(&request.email),
                    auth: ImapAuth::Login {
                        username: request.email.clone(),
                        password: Zeroizing::new(request.app_password.clone()),
                    },
                    caldav: None,
                };
                verify_imap_smtp_caldav_connection(&connection, ProbeTimeouts::default()).await
            });
            Box::pin(async move {
                check
                    .await
                    .expect("the check runs")
                    .map_err(AccountVerificationError::Connection)
            })
        })
    }

    /// Chooses `email` in the browser and allows the access that Pigeon asks for.
    pub async fn approve(&self, page: &AuthorizePage, email: &str) {
        let code = {
            let mut session = self.session.lock().expect("session");
            session.email = email.to_string();
            session.challenge = page.param("code_challenge").to_string();
            session.sign_ins += 1;
            format!("code-{}", session.sign_ins)
        };
        page.return_to_pigeon(&[("code", &code)]).await;
    }
}

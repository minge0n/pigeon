use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use pigeon_connector::caldav::CalDavConfig;
use pigeon_connector::imap_smtp::{ImapAuth, ImapSmtpConfig, ImapTlsMode, SmtpTlsMode};
use pigeon_connector::{
    AccountConnection, ConnectionProbeError, ProbeFailure, ProbeService, ProbeTimeouts,
    verify_imap_smtp_caldav_connection,
};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeroize::Zeroizing;

const EMAIL: &str = "min@example.test";
const PASSWORD: &str = "correct-horse";

struct LoopbackTls {
    ca_der: Vec<u8>,
    acceptor: TlsAcceptor,
}

fn loopback_tls() -> LoopbackTls {
    let mut ca_params = CertificateParams::new(Vec::new()).expect("CA params");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Loopback test CA");
    let ca_key = KeyPair::generate().expect("CA key");
    let ca_der = ca_params
        .self_signed(&ca_key)
        .expect("CA certificate")
        .der()
        .to_vec();
    let server_key = KeyPair::generate().expect("server key");
    let mut server_params =
        CertificateParams::new(vec!["localhost".to_string()]).expect("server params");
    server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let today = chrono::Utc::now().date_naive();
    let day = |date: chrono::NaiveDate| {
        use chrono::Datelike;
        rcgen::date_time_ymd(date.year(), date.month() as u8, date.day() as u8)
    };
    server_params.not_before = day(today - chrono::Days::new(2));
    server_params.not_after = day(today + chrono::Days::new(300));
    let server_cert = server_params
        .signed_by(&server_key, &Issuer::from_params(&ca_params, &ca_key))
        .expect("server certificate");
    let server_config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("TLS versions")
    .with_no_client_auth()
    .with_single_cert(
        vec![CertificateDer::from(server_cert.der().to_vec())],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(server_key.serialize_der())),
    )
    .expect("server TLS config");
    LoopbackTls {
        ca_der,
        acceptor: TlsAcceptor::from(Arc::new(server_config)),
    }
}

async fn serve_imap(stream: impl AsyncRead + AsyncWrite + Unpin, refusal: &'static str) {
    let mut stream = BufReader::new(stream);
    stream
        .write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n")
        .await
        .ok();
    let mut line = String::new();
    while stream.read_line(&mut line).await.is_ok_and(|read| read > 0) {
        let command = std::mem::take(&mut line);
        let (tag, rest) = command.trim_end().split_once(' ').unwrap_or_default();
        let reply = match rest.split(' ').next().unwrap_or_default() {
            "LOGIN" if rest.contains(PASSWORD) => format!("{tag} OK LOGIN completed\r\n"),
            "LOGIN" => format!("{tag} NO {refusal}\r\n"),
            "LIST" => format!(
                "* LIST (\\Inbox) \"/\" INBOX\r\n* LIST (\\Sent) \"/\" Sent\r\n{tag} OK done\r\n"
            ),
            "CAPABILITY" => format!("* CAPABILITY IMAP4rev1\r\n{tag} OK done\r\n"),
            _ => format!("* BYE\r\n{tag} OK done\r\n"),
        };
        stream.write_all(reply.as_bytes()).await.ok();
    }
}

async fn serve_smtp(stream: impl AsyncRead + AsyncWrite + Unpin, greets: bool) {
    let expected = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(format!("\0{EMAIL}\0{PASSWORD}"))
    };
    let mut stream = BufReader::new(stream);
    if greets {
        stream.write_all(b"220 localhost ESMTP\r\n").await.ok();
    }
    let mut line = String::new();
    while stream.read_line(&mut line).await.is_ok_and(|read| read > 0) {
        let command = std::mem::take(&mut line);
        let reply = match command.split_whitespace().next().unwrap_or_default() {
            "EHLO" => "250-localhost\r\n250 AUTH PLAIN\r\n",
            "AUTH" if command.trim_end().ends_with(&expected) => "235 2.7.0 Accepted\r\n",
            "AUTH" => "535 5.7.8 Username and password not accepted\r\n",
            "QUIT" => "221 Bye\r\n",
            _ => "250 OK\r\n",
        };
        stream.write_all(reply.as_bytes()).await.ok();
    }
}

async fn upgrade_smtp_with_starttls(tcp: TcpStream, acceptor: TlsAcceptor) {
    let mut stream = BufReader::new(tcp);
    stream.write_all(b"220 localhost ESMTP\r\n").await.ok();
    let mut line = String::new();
    while stream.read_line(&mut line).await.is_ok_and(|read| read > 0) {
        if std::mem::take(&mut line).starts_with("STARTTLS") {
            stream.write_all(b"220 Go ahead\r\n").await.ok();
            if let Ok(tls) = acceptor.accept(stream.into_inner()).await {
                serve_smtp(tls, false).await;
            }
            return;
        }
        stream
            .write_all(b"250-localhost\r\n250 STARTTLS\r\n")
            .await
            .ok();
    }
}

struct Listening {
    port: u16,
    connections: Arc<AtomicUsize>,
}

async fn listen<F>(serve: impl Fn(TcpStream) -> F + Send + 'static) -> Listening
where
    F: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("address").port();
    let connections = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::clone(&connections);
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            accepted.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(serve(tcp));
        }
    });
    Listening { port, connections }
}

struct MailServers {
    tls: LoopbackTls,
    imap: Listening,
    smtp: Listening,
}

impl MailServers {
    async fn start() -> Self {
        Self::refusing_with("[AUTHENTICATIONFAILED] Invalid credentials (Failure)").await
    }

    async fn refusing_with(refusal: &'static str) -> Self {
        let tls = loopback_tls();
        let acceptor = tls.acceptor.clone();
        let imap = listen(move |tcp| {
            let acceptor = acceptor.clone();
            async move {
                if let Ok(stream) = acceptor.accept(tcp).await {
                    serve_imap(stream, refusal).await;
                }
            }
        })
        .await;
        let acceptor = tls.acceptor.clone();
        let smtp = listen(move |tcp| {
            let acceptor = acceptor.clone();
            async move {
                if let Ok(stream) = acceptor.accept(tcp).await {
                    serve_smtp(stream, true).await;
                }
            }
        })
        .await;
        Self { tls, imap, smtp }
    }

    fn connection(&self) -> AccountConnection {
        let mut imap_smtp = ImapSmtpConfig::standard(EMAIL, "localhost", "localhost");
        imap_smtp.imap_port = self.imap.port;
        imap_smtp.smtp_port = self.smtp.port;
        imap_smtp.custom_ca_der = Some(self.tls.ca_der.clone());
        AccountConnection {
            imap_smtp,
            auth: sign_in_with(PASSWORD),
            caldav: None,
        }
    }
}

fn sign_in_with(password: &str) -> ImapAuth {
    ImapAuth::Login {
        username: EMAIL.to_string(),
        password: Zeroizing::new(password.to_string()),
    }
}

fn short_timeouts() -> ProbeTimeouts {
    ProbeTimeouts {
        connect: Duration::from_secs(5),
        sign_in: Duration::from_millis(500),
    }
}

async fn probe_failure(connection: &AccountConnection) -> ConnectionProbeError {
    verify_imap_smtp_caldav_connection(connection, ProbeTimeouts::default())
        .await
        .expect_err("the probe must fail")
}

fn dav_response(href: &str, property: &str) -> ResponseTemplate {
    ResponseTemplate::new(207).set_body_raw(
        format!(
            r#"<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:response><D:href>{href}</D:href><D:propstat><D:prop>{property}</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"#
        ),
        "application/xml",
    )
}

async fn calendar_server() -> MockServer {
    let server = MockServer::start().await;
    let respond = |target: &'static str, body: &'static str, reply: ResponseTemplate| {
        Mock::given(method("PROPFIND"))
            .and(path(target))
            .and(body_string_contains(body))
            .respond_with(reply)
            .mount(&server)
    };
    respond(
        "/dav/",
        "current-user-principal",
        dav_response(
            "/dav/",
            "<D:current-user-principal><D:href>/me/</D:href></D:current-user-principal>",
        ),
    )
    .await;
    respond(
        "/me/",
        "calendar-home-set",
        dav_response(
            "/me/",
            "<C:calendar-home-set><D:href>/calendars/</D:href></C:calendar-home-set>",
        ),
    )
    .await;
    respond(
        "/calendars/",
        "resourcetype",
        dav_response(
            "/calendars/work/",
            "<D:resourcetype><D:collection/><C:calendar/></D:resourcetype>",
        ),
    )
    .await;
    server
}

fn caldav_at(url: String) -> Option<CalDavConfig> {
    Some(CalDavConfig::basic(url, EMAIL, PASSWORD).with_insecure_http(true))
}

#[tokio::test]
async fn correct_servers_and_password_report_mailboxes_and_calendars() {
    let servers = MailServers::start().await;
    let calendars = calendar_server().await;
    let mut connection = servers.connection();
    connection.caldav = caldav_at(format!("{}/dav/", calendars.uri()));

    let report = verify_imap_smtp_caldav_connection(&connection, ProbeTimeouts::default())
        .await
        .expect("every server accepts the sign-in");
    assert_eq!(report.mailbox_count, 2);
    assert_eq!(report.calendar_count, Some(1));
}

#[tokio::test]
async fn smtp_submission_port_signs_in_over_starttls() {
    let servers = MailServers::start().await;
    let acceptor = servers.tls.acceptor.clone();
    let submission = listen(move |tcp| upgrade_smtp_with_starttls(tcp, acceptor.clone())).await;
    let mut connection = servers.connection();
    connection.imap_smtp.smtp_port = submission.port;
    connection.imap_smtp.smtp_tls = SmtpTlsMode::StartTls;

    let report = verify_imap_smtp_caldav_connection(&connection, ProbeTimeouts::default())
        .await
        .expect("STARTTLS sign-in works");
    assert_eq!(report.calendar_count, None);
}

#[tokio::test]
async fn wrong_password_stops_at_imap_and_repeats_the_servers_reason() {
    let servers = MailServers::start().await;
    let mut connection = servers.connection();
    connection.auth = sign_in_with("wrong");

    let err = probe_failure(&connection).await;
    assert_eq!(err.service, ProbeService::Imap);
    assert_eq!(
        err.to_string(),
        format!(
            "IMAP sign-in failed for localhost:{}. Check your email address and app password. The server said: Invalid credentials (Failure)",
            servers.imap.port
        )
    );
    assert_eq!(
        servers.smtp.connections.load(Ordering::SeqCst),
        0,
        "one wrong password is one failed attempt"
    );
}

#[tokio::test]
async fn an_overloaded_imap_server_is_not_a_wrong_password() {
    let servers = MailServers::refusing_with("[UNAVAILABLE] Try again later").await;
    let mut connection = servers.connection();
    connection.auth = sign_in_with("wrong");

    let err = probe_failure(&connection).await;
    assert!(!err.is_sign_in_rejected(), "{err}");
}

#[tokio::test]
async fn a_password_that_only_smtp_rejects_names_the_smtp_server() {
    let servers = MailServers::start().await;
    let mut connection = servers.connection();
    connection.auth = sign_in_with(&format!("{PASSWORD}-imap-only"));

    let err = probe_failure(&connection).await;
    assert_eq!(err.service, ProbeService::Smtp);
    assert!(err.is_sign_in_rejected());
    let message = err.to_string();
    let endpoint = format!("localhost:{}", servers.smtp.port);
    assert!(
        message.starts_with(&format!(
            "Pigeon can receive mail but can't send it. {endpoint} refused your app password."
        )),
        "{message}"
    );
}

#[tokio::test]
async fn connection_problems_name_the_server_and_the_cause() {
    let servers = MailServers::start().await;
    let closed_port = {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        listener.local_addr().expect("address").port()
    };
    let plaintext = listen(|mut tcp| async move {
        let mut buf = [0u8; 1024];
        if let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(2), tcp.read(&mut buf)).await
            && n > 0
        {
            while matches!(
                tokio::time::timeout(Duration::from_millis(20), tcp.read(&mut buf)).await,
                Ok(Ok(1..))
            ) {}
        }
        tcp.write_all(b"* OK plaintext IMAP\r\n").await.ok();
        tcp.flush().await.ok();
        tcp.shutdown().await.ok();
        let _ = tokio::time::timeout(Duration::from_millis(200), async {
            while matches!(tcp.read(&mut buf).await, Ok(1..)) {}
        })
        .await;
    })
    .await;

    let mut refused = servers.connection();
    refused.imap_smtp.imap_port = closed_port;
    let err = probe_failure(&refused).await;
    assert_eq!(err.failure, ProbeFailure::Refused);
    assert!(
        err.to_string()
            .contains(&format!("localhost:{closed_port}"))
    );

    let mut smtp_refused = servers.connection();
    smtp_refused.imap_smtp.smtp_port = closed_port;
    let err = probe_failure(&smtp_refused).await;
    assert_eq!(
        (err.service, err.failure),
        (ProbeService::Smtp, ProbeFailure::Refused)
    );

    let mut unknown_host = servers.connection();
    unknown_host.imap_smtp.imap_host = "imap.pigeon.invalid".to_string();
    let err = probe_failure(&unknown_host).await;
    assert_eq!(err.failure, ProbeFailure::HostNotFound);
    assert!(
        err.to_string()
            .starts_with("Pigeon couldn't find imap.pigeon.invalid:"),
        "{err}"
    );

    let mut wrong_protocol = servers.connection();
    wrong_protocol.imap_smtp.imap_port = plaintext.port;
    let err = probe_failure(&wrong_protocol).await;
    assert_eq!(err.failure, ProbeFailure::NoSecureConnection);
    assert!(
        err.to_string()
            .contains("didn't start a secure connection."),
        "{err}"
    );

    let mut swapped_ports = servers.connection();
    swapped_ports.imap_smtp.imap_port = servers.smtp.port;
    let err = probe_failure(&swapped_ports).await;
    assert_eq!(err.failure, ProbeFailure::NotMailServer);
    assert!(
        err.to_string()
            .contains("doesn't answer like a mail server."),
        "{err}"
    );

    let mut untrusted = servers.connection();
    untrusted.imap_smtp.custom_ca_der = None;
    let err = probe_failure(&untrusted).await;
    assert!(
        matches!(err.failure, ProbeFailure::UntrustedCertificate { .. }),
        "{err}"
    );
    assert!(
        err.to_string()
            .contains("Pigeon can't trust the certificate of")
            && err
                .to_string()
                .contains("this Mac doesn't trust its issuer"),
        "{err}"
    );

    let unreachable = ConnectionProbeError {
        service: ProbeService::CalDav,
        endpoint: "https://cal.example.test/dav/".to_string(),
        failure: ProbeFailure::Unreachable,
    };
    assert!(
        unreachable.to_string().contains(
            "Pigeon couldn't open calendars. Pigeon couldn't reach https://cal.example.test/dav/."
        ),
        "{unreachable}"
    );
}

#[tokio::test]
async fn a_silent_server_times_out() {
    let servers = MailServers::start().await;
    let silent = listen(|tcp| async move {
        let _open = tcp;
        std::future::pending::<()>().await;
    })
    .await;

    let mut silent_imap = servers.connection();
    silent_imap.imap_smtp.imap_port = silent.port;
    silent_imap.imap_smtp.imap_tls = ImapTlsMode::StartTls;
    let mut silent_smtp = servers.connection();
    silent_smtp.imap_smtp.smtp_port = silent.port;

    for (connection, service) in [
        (silent_imap, ProbeService::Imap),
        (silent_smtp, ProbeService::Smtp),
    ] {
        let err = verify_imap_smtp_caldav_connection(&connection, short_timeouts())
            .await
            .expect_err("the server never answers");
        assert_eq!(
            (err.service, &err.failure),
            (service, &ProbeFailure::TimedOut)
        );
        assert!(err.to_string().contains("didn't answer in time."), "{err}");
    }
}

#[tokio::test]
async fn caldav_problems_say_that_mail_already_works() {
    let servers = MailServers::start().await;
    let refusing = MockServer::start().await;
    Mock::given(method("PROPFIND"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&refusing)
        .await;
    let website = MockServer::start().await;
    Mock::given(method("PROPFIND"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>Hello"))
        .mount(&website)
        .await;
    let empty = MockServer::start().await;

    for (address, failure) in [
        (refusing.uri(), ProbeFailure::HttpStatus(401)),
        (empty.uri(), ProbeFailure::HttpStatus(404)),
        (website.uri(), ProbeFailure::NoCalendarService),
    ] {
        let mut connection = servers.connection();
        connection.caldav = caldav_at(address.clone());
        let err = probe_failure(&connection).await;
        assert_eq!(err.service, ProbeService::CalDav);
        assert_eq!(err.failure, failure);
        let message = err.to_string();
        assert!(
            message.starts_with("Mail works, but")
                && message.contains(&address)
                && message.ends_with("Check the CalDAV address, or connect mail only."),
            "{message}"
        );
    }
}

#[tokio::test]
async fn dropping_the_probe_closes_its_connection() {
    let (closed_tx, closed_rx) = async_channel::bounded(1);
    let silent = listen(move |mut tcp| {
        let closed_tx = closed_tx.clone();
        async move {
            let mut received = Vec::new();
            tcp.read_to_end(&mut received).await.ok();
            closed_tx.send(()).await.ok();
        }
    })
    .await;
    let mut connection = MailServers::start().await.connection();
    connection.imap_smtp.imap_port = silent.port;

    let probe = tokio::spawn(async move {
        verify_imap_smtp_caldav_connection(&connection, ProbeTimeouts::default()).await
    });
    while silent.connections.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    probe.abort();
    tokio::time::timeout(Duration::from_secs(2), closed_rx.recv())
        .await
        .expect("the server sees the connection close")
        .expect("server is running");
}

#[test]
fn grouped_app_password_normalizes_only_for_gmail_and_yahoo_hosts() {
    use pigeon_connector::normalize_app_password;

    for host in [
        "imap.gmail.com",
        "smtp.gmail.com",
        "imap.gmail.com:993",
        "imap.mail.yahoo.com",
        "smtp.mail.yahoo.com",
    ] {
        assert_eq!(
            normalize_app_password(host, "abcd efgh ijkl mnop"),
            "abcdefghijklmnop",
            "host {host}"
        );
        assert_eq!(
            normalize_app_password(host, "  ABCD EFGH IJKL MNOP  "),
            "ABCDEFGHIJKLMNOP",
            "host {host}"
        );
        assert_eq!(
            normalize_app_password(host, "abcd efgh ijkl 1234"),
            "abcd efgh ijkl 1234",
            "non-alpha secret unchanged on {host}"
        );
        assert_eq!(
            normalize_app_password(host, "short pass"),
            "short pass",
            "non-16-char secret unchanged on {host}"
        );
    }

    for custom_host in [
        "imap.migadu.com",
        "imap.purelymail.com",
        "imap.fastmail.com",
        "mail.acme.example",
    ] {
        assert_eq!(
            normalize_app_password(custom_host, "abcd efgh ijkl mnop"),
            "abcd efgh ijkl mnop",
            "custom host {custom_host} must preserve spaces"
        );
    }

    let auth = ImapAuth::Login {
        username: "user@gmail.com".to_string(),
        password: Zeroizing::new("abcd efgh ijkl mnop".to_string()),
    };
    let normalized_gmail = auth.normalized_for_host("imap.gmail.com");
    match normalized_gmail {
        ImapAuth::Login { password, .. } => assert_eq!(password.as_str(), "abcdefghijklmnop"),
        ImapAuth::XOAuth2 { .. } | ImapAuth::DynamicXOAuth2 { .. } => panic!("expected Login"),
    }
    let untouched_migadu = auth.normalized_for_host("imap.migadu.com");
    match untouched_migadu {
        ImapAuth::Login { password, .. } => assert_eq!(password.as_str(), "abcd efgh ijkl mnop"),
        ImapAuth::XOAuth2 { .. } | ImapAuth::DynamicXOAuth2 { .. } => panic!("expected Login"),
    }
}

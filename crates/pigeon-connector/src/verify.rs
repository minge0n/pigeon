use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use pigeon_core::model::GoogleSignInServices;
use rustls::{CertificateError, Error as TlsError};
use tokio::time::timeout;

use crate::caldav::CalDavConfig;
use crate::caldav::client::{CalDavError, CalDavTransport};
use crate::driver::{AccountSyncDriver, CalendarSyncDriver, ConnectorError};
use crate::google_api::{
    DEFAULT_GCAL_API_BASE_URL, DEFAULT_GMAIL_API_BASE_URL, GmailApiClient, GmailApiConfig,
    GoogleApiError, GoogleCalendarApiConfig, GoogleCalendarClient, GoogleHttpConfig,
};
use crate::google_cal_oauth::BearerTokenProvider;
use crate::imap_smtp::{
    ImapAuth, ImapOpenError, ImapSession, ImapSmtpConfig, SmtpAuthOpenError,
    is_smtp_sign_in_rejection, open_authenticated_smtp_connection,
};
use crate::microsoft_graph::{
    MicrosoftGraphCalendarConfig, MicrosoftGraphCalendarConnector, MicrosoftGraphMailConfig,
    MicrosoftGraphMailDriver,
};

pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(12);
const GMAIL_IMAP_HOST: &str = "imap.gmail.com";
const LOGOUT_GRACE: Duration = Duration::from_secs(1);
const MAX_SERVER_REPLY_CHARS: usize = 160;

/// The limit for each step of a check: connecting, signing in, and reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeTimeouts {
    pub connect: Duration,
    pub sign_in: Duration,
}

impl Default for ProbeTimeouts {
    fn default() -> Self {
        Self {
            connect: DEFAULT_PROBE_TIMEOUT,
            sign_in: DEFAULT_PROBE_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AccountConnection {
    pub imap_smtp: ImapSmtpConfig,
    pub auth: ImapAuth,
    pub caldav: Option<CalDavConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionProbeReport {
    pub mailbox_count: usize,
    /// `None` when the account has no CalDAV address.
    pub calendar_count: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeService {
    Imap,
    Smtp,
    CalDav,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeFailure {
    SignInRejected { server_reply: Option<String> },
    HostNotFound,
    Refused,
    Unreachable,
    TimedOut,
    Disconnected,
    UntrustedCertificate { reason: &'static str },
    NoSecureConnection,
    NotMailServer,
    HttpStatus(u16),
    NoCalendarService,
    UnexpectedReply(String),
}

/// A failed connection check. `Display` is the text to show to the person signing in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionProbeError {
    pub service: ProbeService,
    /// `host:port` for mail servers, the address as typed for CalDAV.
    pub endpoint: String,
    pub failure: ProbeFailure,
}

impl ConnectionProbeError {
    pub fn is_sign_in_rejected(&self) -> bool {
        matches!(
            self.failure,
            ProbeFailure::SignInRejected { .. } | ProbeFailure::HttpStatus(401 | 403)
        )
    }

    fn password_name(&self) -> &'static str {
        if self.endpoint.starts_with(GMAIL_IMAP_HOST) {
            "16-character app password"
        } else {
            "app password"
        }
    }

    fn write_connection_problem(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let endpoint = &self.endpoint;
        match &self.failure {
            ProbeFailure::HostNotFound => write!(
                f,
                "Pigeon could not find {endpoint}. Check the server name and your internet connection."
            ),
            ProbeFailure::Refused => write!(
                f,
                "{endpoint} refused the connection. Check the server name and port."
            ),
            ProbeFailure::Unreachable => write!(
                f,
                "Pigeon could not reach {endpoint}. Check your internet connection."
            ),
            ProbeFailure::TimedOut => write!(
                f,
                "{endpoint} did not answer in time. Check the server name, the port, and your internet connection."
            ),
            ProbeFailure::Disconnected => write!(
                f,
                "{endpoint} closed the connection. Check the port, then try again."
            ),
            ProbeFailure::UntrustedCertificate { reason } => write!(
                f,
                "Pigeon cannot trust the certificate of {endpoint} because {reason}."
            ),
            ProbeFailure::NoSecureConnection => write!(
                f,
                "{endpoint} did not start a secure connection. Check the server name and port."
            ),
            ProbeFailure::NotMailServer => write!(
                f,
                "{endpoint} does not answer like a mail server. Check the server name and port."
            ),
            ProbeFailure::HttpStatus(status) => write!(f, "{endpoint} answered HTTP {status}."),
            ProbeFailure::NoCalendarService => {
                write!(f, "{endpoint} has no CalDAV calendars.")
            }
            ProbeFailure::UnexpectedReply(reply) => {
                write!(f, "{endpoint} sent an unexpected reply: {reply}")
            }
            ProbeFailure::SignInRejected { .. } => {
                write!(f, "{endpoint} refused your sign-in.")
            }
        }
    }
}

impl fmt::Display for ConnectionProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let endpoint = &self.endpoint;
        let password = self.password_name();
        match (self.service, &self.failure) {
            (ProbeService::Imap, ProbeFailure::SignInRejected { .. }) => write!(
                f,
                "IMAP sign-in failed for {endpoint}. Check your email address and {password}."
            )?,
            (ProbeService::Imap, _) => self.write_connection_problem(f)?,
            (ProbeService::Smtp, ProbeFailure::SignInRejected { .. }) => write!(
                f,
                "Pigeon can receive mail but can't send it. {endpoint} refused your {password}."
            )?,
            (ProbeService::Smtp, _) => {
                f.write_str("Pigeon can receive mail but can't send it. ")?;
                self.write_connection_problem(f)?;
            }
            (ProbeService::CalDav, failure) => {
                match failure {
                    ProbeFailure::HttpStatus(status @ (401 | 403)) => write!(
                        f,
                        "Mail works, but {endpoint} refused your calendar sign-in (HTTP {status})."
                    )?,
                    ProbeFailure::HttpStatus(status) => write!(
                        f,
                        "Mail works, but Pigeon couldn't open calendars at {endpoint} (HTTP {status})."
                    )?,
                    ProbeFailure::NoCalendarService => write!(
                        f,
                        "Mail works, but Pigeon couldn't open calendars at {endpoint}."
                    )?,
                    _ => {
                        f.write_str("Mail works, but Pigeon couldn't open calendars. ")?;
                        self.write_connection_problem(f)?;
                    }
                }
                f.write_str(" Check the CalDAV address, or connect mail only.")?;
            }
        }
        if let ProbeFailure::SignInRejected {
            server_reply: Some(reply),
        } = &self.failure
        {
            write!(f, " The server said: {reply}")?;
        }
        Ok(())
    }
}

impl StdError for ConnectionProbeError {}

/// Signs in to every server of an account and reports the first problem.
///
/// The servers are tried one after another, so a wrong password counts as a single failed attempt.
/// Dropping the future closes the open connection.
pub async fn verify_imap_smtp_caldav_connection(
    connection: &AccountConnection,
    timeouts: ProbeTimeouts,
) -> Result<ConnectionProbeReport, ConnectionProbeError> {
    let AccountConnection {
        imap_smtp,
        auth,
        caldav,
    } = connection;

    let mailbox_count = probe_imap(imap_smtp, auth, timeouts)
        .await
        .map_err(|failure| ConnectionProbeError {
            service: ProbeService::Imap,
            endpoint: format!("{}:{}", imap_smtp.imap_host, imap_smtp.imap_port),
            failure,
        })?;
    probe_smtp(imap_smtp, auth, timeouts)
        .await
        .map_err(|failure| ConnectionProbeError {
            service: ProbeService::Smtp,
            endpoint: format!("{}:{}", imap_smtp.smtp_host, imap_smtp.smtp_port),
            failure,
        })?;
    let calendar_count =
        match caldav {
            Some(config) => Some(probe_caldav(config, timeouts).await.map_err(|failure| {
                ConnectionProbeError {
                    service: ProbeService::CalDav,
                    endpoint: config.base_url.clone(),
                    failure,
                }
            })?),
            None => None,
        };

    Ok(ConnectionProbeReport {
        mailbox_count,
        calendar_count,
    })
}

pub async fn verify_google_caldav_oauth(
    config: &CalDavConfig,
    timeouts: ProbeTimeouts,
) -> Result<usize, ConnectionProbeError> {
    probe_caldav(config, timeouts)
        .await
        .map_err(|failure| ConnectionProbeError {
            service: ProbeService::CalDav,
            endpoint: config.base_url.clone(),
            failure,
        })
}

pub async fn verify_google_oauth_account(
    email: &str,
    display_name: Option<String>,
    token_source: Arc<dyn BearerTokenProvider>,
    timeouts: ProbeTimeouts,
) -> Result<ConnectionProbeReport, ConnectionProbeError> {
    verify_google_oauth_account_for_services(
        email,
        display_name,
        token_source,
        GoogleSignInServices::ALL,
        timeouts,
    )
    .await
}

pub async fn verify_google_oauth_account_for_services(
    email: &str,
    display_name: Option<String>,
    token_source: Arc<dyn BearerTokenProvider>,
    services: GoogleSignInServices,
    timeouts: ProbeTimeouts,
) -> Result<ConnectionProbeReport, ConnectionProbeError> {
    verify_google_oauth_account_for_services_with_endpoints(
        email,
        display_name,
        token_source,
        services,
        DEFAULT_GMAIL_API_BASE_URL,
        DEFAULT_GCAL_API_BASE_URL,
        timeouts,
    )
    .await
}

pub async fn verify_google_oauth_account_for_services_with_endpoints(
    _email: &str,
    _display_name: Option<String>,
    token_source: Arc<dyn BearerTokenProvider>,
    services: GoogleSignInServices,
    gmail_base_url: &str,
    gcal_base_url: &str,
    timeouts: ProbeTimeouts,
) -> Result<ConnectionProbeReport, ConnectionProbeError> {
    if services.is_empty() {
        return Err(ConnectionProbeError {
            service: ProbeService::Imap,
            endpoint: format!(
                "{}/gmail/v1/users/me/profile",
                gmail_base_url.trim_end_matches('/')
            ),
            failure: ProbeFailure::UnexpectedReply(
                "Choose at least Mail or Calendar to connect.".to_string(),
            ),
        });
    }

    let step_timeout = timeouts.connect + timeouts.sign_in;
    let http_config = GoogleHttpConfig {
        timeout: step_timeout,
        max_retries: 0,
        retry_base_delay: Duration::from_millis(100),
    };

    let mailbox_count = if services.mail {
        let gmail_endpoint = format!(
            "{}/gmail/v1/users/me/profile",
            gmail_base_url.trim_end_matches('/')
        );
        let client = GmailApiClient::new(
            Arc::clone(&token_source),
            GmailApiConfig::default()
                .with_base_url(gmail_base_url)
                .with_http_config(http_config.clone()),
        )
        .map_err(|err| ConnectionProbeError {
            service: ProbeService::Imap,
            endpoint: gmail_endpoint.clone(),
            failure: reply_failure(&err),
        })?;
        within(step_timeout, async {
            let _profile = client
                .get_profile()
                .await
                .map_err(google_api_probe_failure)?;
            let labels = client
                .list_labels()
                .await
                .map_err(google_api_probe_failure)?;
            Ok(labels.len().max(1))
        })
        .await
        .map_err(|failure| ConnectionProbeError {
            service: ProbeService::Imap,
            endpoint: gmail_endpoint,
            failure,
        })?
    } else {
        0
    };

    let calendar_count = if services.calendar {
        let gcal_endpoint = format!(
            "{}/users/me/calendarList",
            gcal_base_url.trim_end_matches('/')
        );
        let client = GoogleCalendarClient::new(
            token_source,
            GoogleCalendarApiConfig::default()
                .with_base_url(gcal_base_url)
                .with_http_config(http_config),
        )
        .map_err(|err| ConnectionProbeError {
            service: ProbeService::CalDav,
            endpoint: gcal_endpoint.clone(),
            failure: reply_failure(&err),
        })?;
        let count = within(step_timeout, async {
            let calendars = client
                .list_calendars()
                .await
                .map_err(google_api_probe_failure)?;
            Ok(calendars.len())
        })
        .await
        .map_err(|failure| ConnectionProbeError {
            service: ProbeService::CalDav,
            endpoint: gcal_endpoint,
            failure,
        })?;
        Some(count)
    } else {
        None
    };

    Ok(ConnectionProbeReport {
        mailbox_count,
        calendar_count,
    })
}

fn google_api_probe_failure(err: GoogleApiError) -> ProbeFailure {
    match err {
        GoogleApiError::Http { status, .. } => ProbeFailure::HttpStatus(status),
        GoogleApiError::Connector(connector_err) => reply_failure(&connector_err),
    }
}

pub async fn verify_microsoft_graph_account_for_services(
    email: &str,
    graph_base_url: &str,
    token_source: Arc<dyn BearerTokenProvider>,
    services: GoogleSignInServices,
    timeouts: ProbeTimeouts,
) -> Result<ConnectionProbeReport, ConnectionProbeError> {
    let endpoint = graph_base_url.trim().trim_end_matches('/').to_string();
    if services.is_empty() {
        return Err(ConnectionProbeError {
            service: ProbeService::Imap,
            endpoint,
            failure: ProbeFailure::UnexpectedReply(
                "Choose at least Mail or Calendar to connect.".to_string(),
            ),
        });
    }

    let limit = timeouts.connect + timeouts.sign_in;
    let mailbox_count = if services.mail {
        let mail_cfg = MicrosoftGraphMailConfig::new(email, Arc::clone(&token_source))
            .with_base_url(&endpoint);
        let mut driver =
            MicrosoftGraphMailDriver::new(mail_cfg).map_err(|err| ConnectionProbeError {
                service: ProbeService::Imap,
                endpoint: endpoint.clone(),
                failure: reply_failure(&err),
            })?;
        within(limit, async {
            let folders = driver
                .list_collections()
                .await
                .map_err(|err| graph_probe_failure(&err))?;
            Ok(folders.len())
        })
        .await
        .map_err(|failure| ConnectionProbeError {
            service: ProbeService::Imap,
            endpoint: endpoint.clone(),
            failure,
        })?
    } else {
        0
    };

    let calendar_count = if services.calendar {
        let cal_cfg =
            MicrosoftGraphCalendarConfig::new(email, token_source).with_base_url(&endpoint);
        let mut connector =
            MicrosoftGraphCalendarConnector::new(cal_cfg, pigeon_core::model::AccountId::new_v7())
                .map_err(|err| ConnectionProbeError {
                    service: ProbeService::CalDav,
                    endpoint: endpoint.clone(),
                    failure: reply_failure(&err),
                })?;
        let count = within(limit, async {
            let calendars = connector
                .list_calendars()
                .await
                .map_err(|err| graph_probe_failure(&err))?;
            Ok(calendars.len())
        })
        .await
        .map_err(|failure| ConnectionProbeError {
            service: ProbeService::CalDav,
            endpoint: endpoint.clone(),
            failure,
        })?;
        Some(count)
    } else {
        None
    };

    Ok(ConnectionProbeReport {
        mailbox_count,
        calendar_count,
    })
}

fn graph_probe_failure(err: &ConnectorError) -> ProbeFailure {
    if err.is_auth_revoked() {
        return ProbeFailure::SignInRejected {
            server_reply: Some(tidy_reply(&err.detail())).filter(|text| !text.is_empty()),
        };
    }
    let detail = err.detail();
    if detail.contains("HTTP 403") {
        return ProbeFailure::HttpStatus(403);
    }
    if detail.contains("HTTP 404") {
        return ProbeFailure::HttpStatus(404);
    }
    if detail.contains("HTTP 429") {
        return ProbeFailure::HttpStatus(429);
    }
    reply_failure(err)
}

async fn within<T>(
    limit: Duration,
    step: impl Future<Output = Result<T, ProbeFailure>>,
) -> Result<T, ProbeFailure> {
    timeout(limit, step)
        .await
        .unwrap_or(Err(ProbeFailure::TimedOut))
}

async fn resolve_host(host: &str, port: u16) -> Result<(), ProbeFailure> {
    tokio::net::lookup_host((host, port))
        .await
        .ok()
        .and_then(|mut addresses| addresses.next())
        .map(|_| ())
        .ok_or(ProbeFailure::HostNotFound)
}

async fn probe_imap(
    config: &ImapSmtpConfig,
    auth: &ImapAuth,
    timeouts: ProbeTimeouts,
) -> Result<usize, ProbeFailure> {
    let mut session = within(timeouts.connect, async {
        resolve_host(&config.imap_host, config.imap_port).await?;
        ImapSession::open(config).await.map_err(|err| match &err {
            ImapOpenError::Connect(source) | ImapOpenError::Tls(source) => {
                transport_failure(source)
            }
            ImapOpenError::Protocol(_) => ProbeFailure::NotMailServer,
        })
    })
    .await?;

    let normalized_auth = auth.normalized_for_host(&config.imap_host);
    let mailbox_count = within(timeouts.sign_in, async {
        match session.sign_in(&normalized_auth).await {
            Ok(()) => {}
            Err(err) if err.is_auth_revoked() => {
                if let ImapAuth::DynamicXOAuth2 {
                    username,
                    token_source,
                } = &normalized_auth
                {
                    let refreshed = token_source
                        .invalidate_and_refresh()
                        .await
                        .map_err(|refresh_err| reply_failure(&refresh_err))?;
                    session =
                        ImapSession::open(config)
                            .await
                            .map_err(|open_err| match &open_err {
                                ImapOpenError::Connect(source) | ImapOpenError::Tls(source) => {
                                    transport_failure(source)
                                }
                                ImapOpenError::Protocol(_) => ProbeFailure::NotMailServer,
                            })?;
                    session
                        .sign_in(&ImapAuth::XOAuth2 {
                            username: username.clone(),
                            access_token: refreshed,
                        })
                        .await
                        .map_err(|retry_err| reply_failure(&retry_err))?;
                } else {
                    return Err(reply_failure(&err));
                }
            }
            Err(err) => return Err(reply_failure(&err)),
        }
        let mailboxes = session
            .list_mailboxes()
            .await
            .map_err(|err| reply_failure(&err))?;
        Ok(mailboxes.len())
    })
    .await?;

    let _ = timeout(LOGOUT_GRACE, session.logout()).await;
    if mailbox_count == 0 {
        return Err(ProbeFailure::UnexpectedReply(
            "the account has no mailboxes".to_string(),
        ));
    }
    Ok(mailbox_count)
}

async fn probe_smtp(
    config: &ImapSmtpConfig,
    auth: &ImapAuth,
    timeouts: ProbeTimeouts,
) -> Result<(), ProbeFailure> {
    within(
        timeouts.connect,
        resolve_host(&config.smtp_host, config.smtp_port),
    )
    .await?;

    let probe_result = within(timeouts.connect + timeouts.sign_in, async {
        let mut conn = open_authenticated_smtp_connection(config, auth)
            .await
            .map_err(smtp_open_failure)?;
        let is_connected = conn.test_connected().await;
        let _ = timeout(LOGOUT_GRACE, conn.quit()).await;
        Ok(is_connected)
    })
    .await?;
    if probe_result {
        Ok(())
    } else {
        Err(ProbeFailure::Disconnected)
    }
}

async fn probe_caldav(
    config: &CalDavConfig,
    timeouts: ProbeTimeouts,
) -> Result<usize, ProbeFailure> {
    let url = url::Url::parse(&config.base_url)
        .map_err(|_| ProbeFailure::UnexpectedReply("the address is not a valid URL".to_string()))?;
    if let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) {
        within(timeouts.connect, resolve_host(host, port)).await?;
    }

    let mut transport = CalDavTransport::new(config).map_err(|err| reply_failure(&err))?;
    within(timeouts.connect + timeouts.sign_in, async {
        let service = transport.discover().await.map_err(caldav_failure)?;
        let calendars = transport
            .find_calendars(&service.calendar_home_set_href)
            .await
            .map_err(caldav_failure)?;
        let has_calendar_home = service.calendar_home_set_href != service.principal_href;
        if calendars.is_empty() && !has_calendar_home {
            return Err(ProbeFailure::NoCalendarService);
        }
        Ok(calendars.len())
    })
    .await
}

fn smtp_open_failure(err: SmtpAuthOpenError) -> ProbeFailure {
    match err {
        SmtpAuthOpenError::Smtp(err) => smtp_failure(err),
        SmtpAuthOpenError::XOAuth2Rejected(reply) => ProbeFailure::SignInRejected {
            server_reply: Some(tidy_reply(&reply)).filter(|text| !text.is_empty()),
        },
        SmtpAuthOpenError::Setup(err) => reply_failure(&err),
    }
}

fn smtp_failure(err: lettre::transport::smtp::Error) -> ProbeFailure {
    let reply = err
        .source()
        .map(|source| tidy_reply(&source.to_string()))
        .unwrap_or_default();
    if is_smtp_sign_in_rejection(&err) {
        return ProbeFailure::SignInRejected {
            server_reply: Some(reply).filter(|reply| !reply.is_empty()),
        };
    }
    if err.status().is_some() || err.is_client() {
        return ProbeFailure::UnexpectedReply(reply);
    }
    transport_failure(&err)
}

fn caldav_failure(err: CalDavError) -> ProbeFailure {
    match err {
        CalDavError::Status(status) => ProbeFailure::HttpStatus(status.as_u16()),
        CalDavError::Transport(source) => transport_failure(source.as_ref()),
        CalDavError::Protocol(connector_err) => {
            if connector_err.is_auth_revoked() {
                ProbeFailure::SignInRejected {
                    server_reply: Some(tidy_reply(&connector_err.detail()))
                        .filter(|text| !text.is_empty()),
                }
            } else {
                let detail = connector_err.detail();
                let lower = detail.to_ascii_lowercase();
                if lower.contains("oauth")
                    || lower.contains("token")
                    || lower.contains("failed to parse caldav xml")
                    || lower.contains("invalid utf-8 in propfind xml")
                    || lower.contains("caldav xml response is not valid utf-8")
                    || lower.contains("invalid caldav response")
                {
                    ProbeFailure::UnexpectedReply(tidy_reply(&detail))
                } else {
                    ProbeFailure::NoCalendarService
                }
            }
        }
    }
}

fn reply_failure(err: &ConnectorError) -> ProbeFailure {
    let reply = tidy_reply(&err.detail());
    if err.is_auth_revoked() {
        ProbeFailure::SignInRejected {
            server_reply: Some(reply),
        }
    } else {
        ProbeFailure::UnexpectedReply(reply)
    }
}

fn tidy_reply(reply: &str) -> String {
    let words: Vec<&str> = reply.split_whitespace().collect();
    let line = words.join(" ");
    match line.char_indices().nth(MAX_SERVER_REPLY_CHARS) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line,
    }
}

fn transport_failure(err: &(dyn StdError + 'static)) -> ProbeFailure {
    known_transport_failure(err)
        .unwrap_or_else(|| ProbeFailure::UnexpectedReply(tidy_reply(&err.to_string())))
}

/// `io::Error::source` skips the error it wraps, so TLS errors are found through `get_ref`.
fn known_transport_failure(err: &(dyn StdError + 'static)) -> Option<ProbeFailure> {
    if let Some(err) = err.downcast_ref::<TlsError>() {
        return Some(tls_failure(err));
    }
    if let Some(err) = err.downcast_ref::<io::Error>() {
        let wrapped = err
            .get_ref()
            .and_then(|inner| known_transport_failure(inner));
        if wrapped.is_some() {
            return wrapped;
        }
        match err.kind() {
            io::ErrorKind::ConnectionRefused => return Some(ProbeFailure::Refused),
            io::ErrorKind::TimedOut => return Some(ProbeFailure::TimedOut),
            io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NetworkDown => return Some(ProbeFailure::Unreachable),
            io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof => return Some(ProbeFailure::Disconnected),
            _ => {}
        }
    }
    err.source().and_then(known_transport_failure)
}

fn tls_failure(err: &TlsError) -> ProbeFailure {
    let TlsError::InvalidCertificate(problem) = err else {
        return ProbeFailure::NoSecureConnection;
    };
    let reason = match problem {
        CertificateError::Expired | CertificateError::ExpiredContext { .. } => "it has expired",
        CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
            "it is not valid yet. Check the date on this Mac"
        }
        CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
            "it belongs to a different server name"
        }
        CertificateError::UnknownIssuer => "this Mac does not trust its issuer",
        CertificateError::Revoked => "its issuer revoked it",
        _ => "it is not valid",
    };
    ProbeFailure::UntrustedCertificate { reason }
}

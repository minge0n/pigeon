use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use pim_core::model::GoogleSignInServices;
use rustls::{CertificateError, Error as TlsError};
use tokio::time::timeout;

use crate::caldav::CalDavConfig;
use crate::caldav::client::{CalDavError, CalDavTransport};
use crate::driver::ConnectorError;
use crate::google_cal_oauth::{BearerTokenProvider, google_caldav_v2_principal_url};
use crate::imap_smtp::{
    ImapAuth, ImapOpenError, ImapSession, ImapSmtpConfig, SmtpAuthOpenError,
    is_smtp_sign_in_rejection, open_authenticated_smtp_connection,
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
                "IMAP succeeded, but SMTP sign-in failed on {endpoint}. Check that your {password} also allows sending."
            )?,
            (ProbeService::Smtp, _) => {
                f.write_str("IMAP succeeded, but SMTP failed. ")?;
                self.write_connection_problem(f)?;
            }
            (ProbeService::CalDav, failure) => {
                match failure {
                    ProbeFailure::HttpStatus(status @ (401 | 403)) => write!(
                        f,
                        "Mail servers verified, but CalDAV sign-in failed at {endpoint} (HTTP {status})."
                    )?,
                    ProbeFailure::HttpStatus(status) => write!(
                        f,
                        "Mail servers verified, but CalDAV discovery failed at {endpoint} (HTTP {status})."
                    )?,
                    _ => {
                        f.write_str("Mail servers verified, but CalDAV failed. ")?;
                        self.write_connection_problem(f)?;
                    }
                }
                f.write_str(" Fix the CalDAV address, or continue with mail only.")?;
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
    if services.is_empty() {
        return Err(ConnectionProbeError {
            service: ProbeService::Imap,
            endpoint: GMAIL_IMAP_HOST.to_string(),
            failure: ProbeFailure::UnexpectedReply(
                "Choose at least Mail or Calendar to connect.".to_string(),
            ),
        });
    }

    let caldav = services.calendar.then(|| {
        CalDavConfig::dynamic_bearer(
            google_caldav_v2_principal_url(email),
            Arc::clone(&token_source),
        )
        .with_display_name(display_name.filter(|name| !name.is_empty()))
    });

    if !services.mail {
        let caldav = caldav.expect("calendar is enabled when mail is disabled");
        let calendar_count = verify_google_caldav_oauth(&caldav, timeouts).await?;
        return Ok(ConnectionProbeReport {
            mailbox_count: 0,
            calendar_count: Some(calendar_count),
        });
    }

    let imap_smtp = ImapSmtpConfig::standard(email, GMAIL_IMAP_HOST, "smtp.gmail.com");
    let auth = ImapAuth::dynamic_xoauth2(email, token_source);
    let connection = AccountConnection {
        imap_smtp,
        auth,
        caldav,
    };
    verify_imap_smtp_caldav_connection(&connection, timeouts).await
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
        CalDavError::Protocol(_) => ProbeFailure::NoCalendarService,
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

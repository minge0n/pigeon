use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use pigeon_core::model::{AutoSaveSentBehavior, DEFAULT_RECENT_FULL_BODY_COUNT};
use rustls::pki_types::CertificateDer;
use rustls_platform_verifier::Verifier;
use zeroize::Zeroizing;

use crate::driver::ConnectorError;
use crate::google_cal_oauth::BearerTokenProvider;

pub const DEFAULT_IDLE_REFRESH_INTERVAL: Duration = Duration::from_secs(14 * 60);
pub const DEFAULT_SENT_PROBE_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(6),
];
pub const DEFAULT_SENT_SELF_HEAL_WINDOW: Duration = Duration::from_secs(120);
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
pub const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImapTlsMode {
    ImplicitTls,
    StartTls,
}

impl ImapTlsMode {
    pub fn for_port(port: u16) -> Self {
        match port {
            143 => Self::StartTls,
            _ => Self::ImplicitTls,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmtpTlsMode {
    ImplicitTls,
    StartTls,
}

impl SmtpTlsMode {
    pub fn for_port(port: u16) -> Self {
        match port {
            465 => Self::ImplicitTls,
            _ => Self::StartTls,
        }
    }
}

const GROUPED_APP_PASSWORD_HOSTS: [&str; 8] = [
    "imap.gmail.com",
    "smtp.gmail.com",
    "gmail",
    "google",
    "google_workspace",
    "imap.mail.yahoo.com",
    "smtp.mail.yahoo.com",
    "yahoo",
];

pub fn normalize_app_password(host_or_provider: &str, raw_secret: &str) -> String {
    let key = host_or_provider
        .trim()
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if !GROUPED_APP_PASSWORD_HOSTS.contains(&key.as_str()) {
        return raw_secret.to_string();
    }
    let stripped: String = raw_secret.trim().chars().filter(|ch| *ch != ' ').collect();
    if stripped.len() == 16 && stripped.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        stripped
    } else {
        raw_secret.to_string()
    }
}

#[derive(Clone)]
pub enum ImapAuth {
    Login {
        username: String,
        password: Zeroizing<String>,
    },
    XOAuth2 {
        username: String,
        access_token: Zeroizing<String>,
    },
    DynamicXOAuth2 {
        username: String,
        token_source: Arc<dyn BearerTokenProvider>,
    },
}

impl ImapAuth {
    pub fn dynamic_xoauth2(
        username: impl Into<String>,
        token_source: Arc<dyn BearerTokenProvider>,
    ) -> Self {
        Self::DynamicXOAuth2 {
            username: username.into(),
            token_source,
        }
    }

    pub fn normalized_for_host(&self, host: &str) -> Self {
        match self {
            Self::Login { username, password } => Self::Login {
                username: username.clone(),
                password: Zeroizing::new(normalize_app_password(host, password.as_str())),
            },
            Self::XOAuth2 {
                username,
                access_token,
            } => Self::XOAuth2 {
                username: username.clone(),
                access_token: access_token.clone(),
            },
            Self::DynamicXOAuth2 {
                username,
                token_source,
            } => Self::DynamicXOAuth2 {
                username: username.clone(),
                token_source: Arc::clone(token_source),
            },
        }
    }
}

impl fmt::Debug for ImapAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Login { username, .. } => f
                .debug_struct("Login")
                .field("username", username)
                .field("password", &"[REDACTED]")
                .finish(),
            Self::XOAuth2 { username, .. } => f
                .debug_struct("XOAuth2")
                .field("username", username)
                .field("access_token", &"[REDACTED]")
                .finish(),
            Self::DynamicXOAuth2 { username, .. } => f
                .debug_struct("DynamicXOAuth2")
                .field("username", username)
                .field("token_source", &"[DYNAMIC]")
                .finish(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImapSmtpConfig {
    pub account_email: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_tls: ImapTlsMode,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_tls: SmtpTlsMode,
    pub server_name_override: Option<String>,
    pub custom_ca_der: Option<Vec<u8>>,
    pub idle_refresh_interval: Duration,
    pub sent_probe_delays: [Duration; 3],
    pub sent_self_heal_window: Duration,
    /// How long opening a connection may take, sign-in excluded.
    pub connect_timeout: Duration,
    /// How long the server may take to answer a command that transfers no messages.
    pub command_timeout: Duration,
    /// How many of a folder's newest messages come with their body. Older ones arrive as headers
    /// and are downloaded when they are opened.
    pub eager_body_messages: usize,
    pub auto_save_sent_override: Option<AutoSaveSentBehavior>,
}

impl ImapSmtpConfig {
    pub fn standard(
        account_email: impl Into<String>,
        imap_host: impl Into<String>,
        smtp_host: impl Into<String>,
    ) -> Self {
        Self {
            account_email: account_email.into(),
            imap_host: imap_host.into(),
            imap_port: 993,
            imap_tls: ImapTlsMode::ImplicitTls,
            smtp_host: smtp_host.into(),
            smtp_port: 465,
            smtp_tls: SmtpTlsMode::ImplicitTls,
            server_name_override: None,
            custom_ca_der: None,
            idle_refresh_interval: DEFAULT_IDLE_REFRESH_INTERVAL,
            sent_probe_delays: DEFAULT_SENT_PROBE_DELAYS,
            sent_self_heal_window: DEFAULT_SENT_SELF_HEAL_WINDOW,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            command_timeout: DEFAULT_COMMAND_TIMEOUT,
            eager_body_messages: DEFAULT_RECENT_FULL_BODY_COUNT as usize,
            auto_save_sent_override: None,
        }
    }

    pub fn imap_tls_server_name(&self) -> &str {
        self.server_name_override
            .as_deref()
            .unwrap_or(self.imap_host.as_str())
    }

    pub fn smtp_tls_server_name(&self) -> &str {
        self.server_name_override
            .as_deref()
            .unwrap_or(self.smtp_host.as_str())
    }
}

/// Trusts what macOS trusts, and `custom_ca_der` as well. The SMTP transport is built on the same
/// platform verifier, so one certificate gets one verdict.
pub fn build_rustls_client_config(
    custom_ca_der: Option<&[u8]>,
) -> Result<Arc<rustls::ClientConfig>, ConnectorError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let extra_roots = custom_ca_der.map(|der| CertificateDer::from(der.to_vec()));
    let verifier = Verifier::new_with_extra_roots(extra_roots, Arc::clone(&provider))
        .map_err(|err| ConnectorError::Permanent(format!("invalid custom CA cert: {err}")))?;
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| ConnectorError::Permanent(format!("TLS protocol setup failed: {err}")))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();

    Ok(Arc::new(cfg))
}

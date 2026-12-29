use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use lettre::transport::smtp::Error as SmtpError;
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::transport::smtp::client::{AsyncSmtpConnection, Certificate, Tls, TlsParameters};
use lettre::transport::smtp::extension::ClientId;
use lettre::{AsyncSmtpTransport, Tokio1Executor};
use zeroize::Zeroizing;

use crate::driver::ConnectorError;
use crate::imap_smtp::config::{ImapAuth, ImapSmtpConfig, SmtpTlsMode};

/// The RFC 4954 replies that refuse credentials. Other permanent replies refuse the message.
const SIGN_IN_REJECTION_CODES: [u16; 4] = [530, 534, 535, 538];

pub enum SmtpAuthOpenError {
    Smtp(SmtpError),
    XOAuth2Rejected(String),
    Setup(ConnectorError),
}

impl SmtpAuthOpenError {
    pub fn is_sign_in_rejection(&self) -> bool {
        match self {
            Self::Smtp(err) => is_smtp_sign_in_rejection(err),
            Self::XOAuth2Rejected(_) => true,
            Self::Setup(err) => err.is_auth_revoked(),
        }
    }
}

pub fn is_smtp_sign_in_rejection(err: &SmtpError) -> bool {
    err.status()
        .is_some_and(|code| SIGN_IN_REJECTION_CODES.contains(&u16::from(code)))
        || (err.is_client() && err.to_string().contains("does not expect a challenge"))
}

fn build_smtp_tls_parameters(config: &ImapSmtpConfig) -> Result<TlsParameters, ConnectorError> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let mut tls_builder = TlsParameters::builder(config.smtp_tls_server_name().to_string());
    if let Some(ca_der) = &config.custom_ca_der {
        let cert = Certificate::from_der(ca_der.clone())
            .map_err(|err| ConnectorError::Permanent(format!("invalid SMTP custom CA: {err}")))?;
        tls_builder = tls_builder.add_root_certificate(cert);
    }
    tls_builder
        .build()
        .map_err(|err| ConnectorError::Permanent(format!("SMTP TLS build failed: {err}")))
}

const SMTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SMTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

async fn connect_encrypted_smtp(
    config: &ImapSmtpConfig,
) -> Result<AsyncSmtpConnection, SmtpAuthOpenError> {
    let tls_params = build_smtp_tls_parameters(config).map_err(SmtpAuthOpenError::Setup)?;
    let hello = ClientId::default();
    let connect_timeout = Some(config.connect_timeout.min(SMTP_CONNECT_TIMEOUT));
    match config.smtp_tls {
        SmtpTlsMode::ImplicitTls => AsyncSmtpConnection::connect_tokio1(
            (config.smtp_host.as_str(), config.smtp_port),
            connect_timeout,
            &hello,
            Some(tls_params),
            None,
        )
        .await
        .map_err(SmtpAuthOpenError::Smtp),
        SmtpTlsMode::StartTls => {
            let mut conn = AsyncSmtpConnection::connect_tokio1(
                (config.smtp_host.as_str(), config.smtp_port),
                connect_timeout,
                &hello,
                None,
                None,
            )
            .await
            .map_err(SmtpAuthOpenError::Smtp)?;
            tokio::time::timeout(SMTP_CONNECT_TIMEOUT, conn.starttls(tls_params, &hello))
                .await
                .map_err(|_| {
                    SmtpAuthOpenError::Setup(ConnectorError::Transient(
                        "SMTP STARTTLS timed out".to_string(),
                    ))
                })?
                .map_err(SmtpAuthOpenError::Smtp)?;
            Ok(conn)
        }
    }
}

async fn authenticate_smtp_once(
    config: &ImapSmtpConfig,
    auth: &ImapAuth,
) -> Result<AsyncSmtpConnection, SmtpAuthOpenError> {
    let mut conn = connect_encrypted_smtp(config).await?;
    let normalized = auth.normalized_for_host(&config.smtp_host);
    match normalized {
        ImapAuth::Login { username, password } => {
            let creds = Credentials::new(username, password.as_str().to_string());
            conn.auth(&[Mechanism::Plain, Mechanism::Login], &creds)
                .await
                .map_err(SmtpAuthOpenError::Smtp)?;
            Ok(conn)
        }
        ImapAuth::XOAuth2 {
            username,
            access_token,
        } => {
            let sasl = Zeroizing::new(format!(
                "user={username}\x01auth=Bearer {}\x01\x01",
                access_token.as_str()
            ));
            let initial = Zeroizing::new(BASE64_STANDARD.encode(sasl.as_bytes()));
            let command = Zeroizing::new(format!("AUTH XOAUTH2 {}\r\n", initial.as_str()));
            let response = match conn.command(command.as_str()).await {
                Ok(response) => response,
                Err(err) => {
                    conn.abort().await;
                    return Err(SmtpAuthOpenError::Smtp(err));
                }
            };
            // Gmail responds to an invalid XOAUTH2 token with 334 <base64 error JSON>
            // and requires an empty CRLF before returning 535 5.7.8.
            if response.has_code(334) {
                let abort_result = conn.command("\r\n").await;
                conn.abort().await;
                return match abort_result {
                    Err(err) if is_smtp_sign_in_rejection(&err) => {
                        Err(SmtpAuthOpenError::Smtp(err))
                    }
                    Err(err) => Err(SmtpAuthOpenError::XOAuth2Rejected(err.to_string())),
                    Ok(final_resp) => {
                        let detail = final_resp.message().collect::<Vec<_>>().join(" ");
                        Err(SmtpAuthOpenError::XOAuth2Rejected(if detail.is_empty() {
                            "XOAUTH2 authentication rejected".to_string()
                        } else {
                            detail
                        }))
                    }
                };
            }
            Ok(conn)
        }
        ImapAuth::DynamicXOAuth2 { .. } => {
            conn.abort().await;
            Err(SmtpAuthOpenError::Setup(ConnectorError::Permanent(
                "DynamicXOAuth2 must be resolved before authenticate_smtp_once".to_string(),
            )))
        }
    }
}

pub async fn open_authenticated_smtp_connection(
    config: &ImapSmtpConfig,
    auth: &ImapAuth,
) -> Result<AsyncSmtpConnection, SmtpAuthOpenError> {
    match auth {
        ImapAuth::DynamicXOAuth2 {
            username,
            token_source,
        } => {
            let initial_token = token_source
                .bearer_token()
                .await
                .map_err(SmtpAuthOpenError::Setup)?;
            let first = authenticate_smtp_once(
                config,
                &ImapAuth::XOAuth2 {
                    username: username.clone(),
                    access_token: initial_token,
                },
            )
            .await;
            match first {
                Ok(conn) => Ok(conn),
                Err(err) if err.is_sign_in_rejection() => {
                    let refreshed = token_source
                        .invalidate_and_refresh()
                        .await
                        .map_err(SmtpAuthOpenError::Setup)?;
                    authenticate_smtp_once(
                        config,
                        &ImapAuth::XOAuth2 {
                            username: username.clone(),
                            access_token: refreshed,
                        },
                    )
                    .await
                }
                Err(err) => Err(err),
            }
        }
        other => authenticate_smtp_once(config, other).await,
    }
}

pub async fn build_smtp_transport_async(
    config: &ImapSmtpConfig,
    auth: &ImapAuth,
) -> Result<AsyncSmtpTransport<Tokio1Executor>, ConnectorError> {
    match auth {
        ImapAuth::DynamicXOAuth2 {
            username,
            token_source,
        } => {
            let access_token = token_source.bearer_token().await?;
            build_smtp_transport(
                config,
                &ImapAuth::XOAuth2 {
                    username: username.clone(),
                    access_token,
                },
            )
        }
        other => build_smtp_transport(config, other),
    }
}

pub fn build_smtp_transport(
    config: &ImapSmtpConfig,
    auth: &ImapAuth,
) -> Result<AsyncSmtpTransport<Tokio1Executor>, ConnectorError> {
    let tls_params = build_smtp_tls_parameters(config)?;
    let tls = match config.smtp_tls {
        SmtpTlsMode::ImplicitTls => Tls::Wrapper(tls_params),
        SmtpTlsMode::StartTls => Tls::Required(tls_params),
    };

    let normalized_auth = auth.normalized_for_host(&config.smtp_host);
    let (creds, mechanisms) = match &normalized_auth {
        ImapAuth::Login { username, password } => (
            Credentials::new(username.clone(), password.as_str().to_string()),
            vec![Mechanism::Plain, Mechanism::Login],
        ),
        ImapAuth::XOAuth2 {
            username,
            access_token,
        } => (
            Credentials::new(username.clone(), access_token.as_str().to_string()),
            vec![Mechanism::Xoauth2],
        ),
        ImapAuth::DynamicXOAuth2 { .. } => {
            return Err(ConnectorError::Permanent(
                "DynamicXOAuth2 requires build_smtp_transport_async".to_string(),
            ));
        }
    };

    Ok(
        AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&config.smtp_host)
            .port(config.smtp_port)
            .timeout(Some(SMTP_REQUEST_TIMEOUT))
            .tls(tls)
            .credentials(creds)
            .authentication(mechanisms)
            .build(),
    )
}

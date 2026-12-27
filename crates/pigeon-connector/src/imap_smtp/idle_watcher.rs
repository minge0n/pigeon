use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use pigeon_core::model::PushTransportMode;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info};

use crate::driver::{ConnectorError, RealtimeWakeReason};
use crate::imap_smtp::client::ImapSession;
use crate::imap_smtp::config::{
    DEFAULT_COMMAND_TIMEOUT, DEFAULT_CONNECT_TIMEOUT, DEFAULT_IDLE_REFRESH_INTERVAL, ImapAuth,
    ImapSmtpConfig, ImapTlsMode,
};

pub const GMAIL_IMAP_HOST: &str = "imap.gmail.com";
pub const OUTLOOK_IMAP_HOST: &str = "outlook.office365.com";
pub const DEFAULT_IMAP_TLS_PORT: u16 = 993;

const INBOX: &str = "INBOX";

#[derive(Debug, Clone)]
pub struct ImapIdleConfig {
    pub account_email: String,
    pub host: String,
    pub port: u16,
    pub tls: ImapTlsMode,
    pub server_name_override: Option<String>,
    pub custom_ca_der: Option<Vec<u8>>,
    pub refresh_interval: Duration,
    pub connect_timeout: Duration,
    pub command_timeout: Duration,
}

impl ImapIdleConfig {
    pub fn gmail(account_email: impl Into<String>) -> Self {
        Self::new(account_email, GMAIL_IMAP_HOST)
    }

    pub fn outlook(account_email: impl Into<String>) -> Self {
        Self::new(account_email, OUTLOOK_IMAP_HOST)
    }

    pub fn new(account_email: impl Into<String>, host: impl Into<String>) -> Self {
        Self {
            account_email: account_email.into(),
            host: host.into(),
            port: DEFAULT_IMAP_TLS_PORT,
            tls: ImapTlsMode::ImplicitTls,
            server_name_override: None,
            custom_ca_der: None,
            refresh_interval: DEFAULT_IDLE_REFRESH_INTERVAL,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            command_timeout: DEFAULT_COMMAND_TIMEOUT,
        }
    }

    pub fn with_endpoint(mut self, host: impl Into<String>, port: u16) -> Self {
        self.host = host.into();
        self.port = port;
        self
    }

    pub fn with_tls(mut self, tls: ImapTlsMode) -> Self {
        self.tls = tls;
        self
    }

    pub fn with_server_name_override(mut self, server_name: impl Into<String>) -> Self {
        self.server_name_override = Some(server_name.into());
        self
    }

    pub fn with_custom_ca_der(mut self, der: Vec<u8>) -> Self {
        self.custom_ca_der = Some(der);
        self
    }

    pub fn with_refresh_interval(mut self, interval: Duration) -> Self {
        self.refresh_interval = interval;
        self
    }

    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn with_command_timeout(mut self, timeout: Duration) -> Self {
        self.command_timeout = timeout;
        self
    }

    fn to_imap_config(&self) -> ImapSmtpConfig {
        let mut cfg = ImapSmtpConfig::standard(&self.account_email, &self.host, &self.host);
        cfg.imap_port = self.port;
        cfg.imap_tls = self.tls;
        cfg.server_name_override = self.server_name_override.clone();
        cfg.custom_ca_der = self.custom_ca_der.clone();
        cfg.idle_refresh_interval = self.refresh_interval;
        cfg.connect_timeout = self.connect_timeout;
        cfg.command_timeout = self.command_timeout;
        cfg
    }
}

pub struct ImapIdleWatcher {
    provider_label: &'static str,
    config: ImapIdleConfig,
    auth: ImapAuth,
    session: Option<ImapSession>,
    sleep_wake_rx: Option<async_channel::Receiver<()>>,
    push_mode_sink: Option<Arc<AtomicU8>>,
    permanently_unavailable: bool,
}

impl ImapIdleWatcher {
    pub fn new(provider_label: &'static str, config: ImapIdleConfig, auth: ImapAuth) -> Self {
        Self {
            provider_label,
            config,
            auth,
            session: None,
            sleep_wake_rx: None,
            push_mode_sink: None,
            permanently_unavailable: false,
        }
    }

    pub fn set_sleep_wake_receiver(&mut self, rx: async_channel::Receiver<()>) {
        self.sleep_wake_rx = Some(rx);
    }

    pub fn attach_push_mode_sink(&mut self, sink: Arc<AtomicU8>) {
        self.push_mode_sink = Some(sink);
    }

    fn set_mode(&self, mode: PushTransportMode) {
        if let Some(sink) = &self.push_mode_sink {
            sink.store(mode.as_u8(), Ordering::Relaxed);
        }
    }

    fn drain_sleep_wake(&mut self) -> bool {
        let mut woke = false;
        if let Some(rx) = &self.sleep_wake_rx {
            while rx.try_recv().is_ok() {
                woke = true;
            }
        }
        woke
    }

    /// Opportunistically watches `INBOX` with read-only `EXAMINE` + `IDLE`.
    /// Never returns `ConnectorError::AuthRevoked` so a disabled/rejected IMAP side-channel
    /// silently falls back to REST delta polling without surfacing an account auth error.
    pub async fn wait_for_wake(
        &mut self,
        cancel: CancellationToken,
    ) -> Result<RealtimeWakeReason, ConnectorError> {
        if self.permanently_unavailable {
            self.set_mode(PushTransportMode::PollingFallback);
            return Err(ConnectorError::Permanent(format!(
                "{} IMAP IDLE disabled; using REST polling",
                self.provider_label
            )));
        }

        if self.drain_sleep_wake() {
            self.session = None;
        }

        let mut session = match self.session.take() {
            Some(existing) => existing,
            None => {
                self.set_mode(PushTransportMode::ImapIdleConnecting);
                let imap_cfg = self.config.to_imap_config();
                match ImapSession::connect(&imap_cfg, &self.auth).await {
                    Ok(session) => {
                        if !session.capabilities().idle {
                            info!(
                                provider = self.provider_label,
                                host = %self.config.host,
                                "IMAP server does not advertise IDLE; falling back to REST polling"
                            );
                            self.permanently_unavailable = true;
                            self.set_mode(PushTransportMode::PollingFallback);
                            return Err(ConnectorError::Permanent(format!(
                                "{} IMAP server does not support IDLE",
                                self.provider_label
                            )));
                        }
                        session
                    }
                    Err(err) => return Err(self.downgrade_error(err)),
                }
            }
        };

        let sleep_rx = self.sleep_wake_rx.clone();
        let sink = self.push_mode_sink.clone();
        let outcome = session
            .run_idle_once_with_callback(
                INBOX,
                None,
                self.config.refresh_interval,
                cancel,
                sleep_rx.as_ref(),
                true,
                move || {
                    if let Some(sink) = sink {
                        sink.store(PushTransportMode::ImapIdleActive.as_u8(), Ordering::Relaxed);
                    }
                },
            )
            .await;

        if !session.is_broken() && outcome.is_ok() {
            self.session = Some(session);
        }

        match outcome {
            Ok(reason) => Ok(reason),
            Err(err) => Err(self.downgrade_error(err)),
        }
    }

    fn downgrade_error(&mut self, err: ConnectorError) -> ConnectorError {
        self.set_mode(PushTransportMode::PollingFallback);
        if err.is_transient() {
            debug!(
                provider = self.provider_label,
                host = %self.config.host,
                error = %err,
                "IMAP IDLE temporarily unavailable; falling back to REST delta polling"
            );
            return ConnectorError::Transient(format!(
                "{} IMAP IDLE temporarily unavailable: {}",
                self.provider_label,
                err.detail()
            ));
        }
        info!(
            provider = self.provider_label,
            host = %self.config.host,
            error = %err,
            "IMAP IDLE unavailable; falling back to REST delta polling"
        );
        self.permanently_unavailable = true;
        ConnectorError::Permanent(format!(
            "{} IMAP IDLE unavailable: {}",
            self.provider_label,
            err.detail()
        ))
    }
}

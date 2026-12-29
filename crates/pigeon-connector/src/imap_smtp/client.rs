use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use imap_codec::imap_types::auth::AuthenticateData;
use imap_codec::imap_types::command::{Command, CommandBody};
use imap_codec::imap_types::core::Tag;
use imap_codec::imap_types::flag::Flag;
use imap_codec::imap_types::response::{Code, Data, Status, StatusBody, StatusKind};
use imap_codec::imap_types::secret::Secret;
use imap_next::client::{
    Client as ImapNextClient, Event as ImapEvent, Options as ImapClientOptions,
};
use imap_next::stream::{Error as StreamError, Stream as ImapStream};
use pigeon_core::model::{ImapFolderCursor, RemoteCollection};
use pigeon_store::CopyFlags;
use rustls::pki_types::ServerName;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::{TlsConnector, TlsStream};
use tokio_util::sync::CancellationToken;

use crate::driver::{ConnectorError, RealtimeWakeReason, RemoteSearchQuery};
use crate::imap_smtp::config::{ImapAuth, ImapSmtpConfig, ImapTlsMode, build_rustls_client_config};
use crate::imap_smtp::folders::{
    ListedMailbox, PersonalNamespace, describe_folders, infer_namespace,
};
use crate::imap_smtp::protocol::{
    AppendUidResponse, CopyUidResponse, FetchedMessageItem, FolderStatus, ImapServerCapabilities,
    SelectMetadata, SyncTier, build_append_command, build_authenticate_xoauth2_command,
    build_capability_command, build_condstore_fetch_command, build_create_command,
    build_enable_qresync_command, build_examine_command, build_idle_command, build_list_command,
    build_login_command, build_namespace_command, build_select_command, build_status_command,
    build_uid_copy_command, build_uid_expunge_command, build_uid_fetch_bodies_command,
    build_uid_fetch_headers_command, build_uid_fetch_headers_without_bodystructure_command,
    build_uid_fetch_sections_command, build_uid_flags_command, build_uid_move_command,
    build_uid_search_command, build_uid_search_header_message_id, build_uid_search_live_command,
    build_uid_store_flags_command, build_xoauth2_sasl_bytes, extract_capabilities,
    extract_fetched_item, extract_folder_status, extract_listed_mailbox,
    extract_personal_namespace, extract_search_uids, extract_select_data, extract_status_appenduid,
    extract_status_copyuid, status_code,
};

/// The longest a transfer of message bodies may take.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long the server may take to end `IDLE` before the connection counts as dead.
const IDLE_DONE_TIMEOUT: Duration = Duration::from_secs(5);

/// A folder as `SELECT` described it, and how its changes can be read.
#[derive(Debug, Clone)]
pub struct SelectedFolder {
    pub uid_validity: u32,
    pub uid_next: u32,
    pub messages: u32,
    pub highest_modseq: Option<u64>,
    vanished: Vec<(u32, u32)>,
    tier: SyncTier,
}

/// What happened in a folder since it was last synced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderChanges {
    pub vanished_uids: Vec<u32>,
    pub changed_flags: Vec<(u32, CopyFlags)>,
    /// Newest first.
    pub new_uids: Vec<u32>,
}

/// Why [`ImapSession::open`] could not reach the server.
#[derive(Debug, Error)]
pub enum ImapOpenError {
    #[error("IMAP connection failed: {0}")]
    Connect(#[source] std::io::Error),
    #[error("IMAP TLS handshake failed: {0}")]
    Tls(#[source] std::io::Error),
    #[error(transparent)]
    Protocol(#[from] ConnectorError),
}

impl From<ImapOpenError> for ConnectorError {
    fn from(err: ImapOpenError) -> Self {
        match err {
            ImapOpenError::Protocol(err) => err,
            unreachable => Self::Transient(unreachable.to_string()),
        }
    }
}

pub struct ImapSession {
    stream: ImapStream,
    client: ImapNextClient,
    tag_counter: u64,
    capabilities: ImapServerCapabilities,
    selected_mailbox: Option<String>,
    selected_uid_validity: Option<u32>,
    command_timeout: Duration,
    /// The server told of changes in the selected folder that nobody has read yet.
    has_unread_changes: bool,
    is_broken: bool,
}

impl ImapSession {
    pub async fn connect(config: &ImapSmtpConfig, auth: &ImapAuth) -> Result<Self, ConnectorError> {
        let normalized_auth = auth.normalized_for_host(&config.imap_host);
        if let ImapAuth::DynamicXOAuth2 {
            username,
            token_source,
        } = &normalized_auth
        {
            let access_token = token_source.bearer_token().await?;
            let mut session = Self::open(config).await?;
            return match session
                .sign_in(&ImapAuth::XOAuth2 {
                    username: username.clone(),
                    access_token,
                })
                .await
            {
                Ok(()) => Ok(session),
                Err(err) if err.is_auth_revoked() => {
                    let refreshed = token_source.invalidate_and_refresh().await?;
                    let mut retry_session = Self::open(config).await?;
                    retry_session
                        .sign_in(&ImapAuth::XOAuth2 {
                            username: username.clone(),
                            access_token: refreshed,
                        })
                        .await?;
                    Ok(retry_session)
                }
                Err(err) => Err(err),
            };
        }
        let mut session = Self::open(config).await?;
        session.sign_in(&normalized_auth).await?;
        Ok(session)
    }

    /// Opens a secure connection and reads what the server supports. Sends no credentials.
    pub async fn open(config: &ImapSmtpConfig) -> Result<Self, ImapOpenError> {
        tokio::time::timeout(config.connect_timeout, Self::open_connection(config))
            .await
            .unwrap_or_else(|_| Err(ImapOpenError::Connect(std::io::ErrorKind::TimedOut.into())))
    }

    async fn open_connection(config: &ImapSmtpConfig) -> Result<Self, ImapOpenError> {
        let tls_cfg = build_rustls_client_config(config.custom_ca_der.as_deref())?;
        let connector = TlsConnector::from(tls_cfg);
        let server_name = ServerName::try_from(config.imap_tls_server_name().to_string())
            .map_err(|err| ConnectorError::Permanent(format!("invalid TLS server name: {err}")))?;

        let tcp = TcpStream::connect((config.imap_host.as_str(), config.imap_port))
            .await
            .map_err(ImapOpenError::Connect)?;

        let mut capabilities = ImapServerCapabilities::default();
        let (mut stream, mut client, tag_counter) = match config.imap_tls {
            ImapTlsMode::ImplicitTls => {
                let tls = connector
                    .connect(server_name, tcp)
                    .await
                    .map_err(ImapOpenError::Tls)?;
                let stream = ImapStream::tls(TlsStream::Client(tls));
                let client = ImapNextClient::new(ImapClientOptions::default());
                (stream, client, 0u64)
            }
            ImapTlsMode::StartTls => {
                let mut reader = BufReader::new(tcp);
                let mut greeting_line = String::new();
                reader
                    .read_line(&mut greeting_line)
                    .await
                    .map_err(ImapOpenError::Connect)?;
                let mut tcp = reader.into_inner();
                tcp.write_all(b"A0 STARTTLS\r\n")
                    .await
                    .map_err(ImapOpenError::Connect)?;
                tcp.flush().await.map_err(ImapOpenError::Connect)?;
                let mut reader = BufReader::new(tcp);
                let mut resp_line = String::new();
                loop {
                    resp_line.clear();
                    let n = reader
                        .read_line(&mut resp_line)
                        .await
                        .map_err(ImapOpenError::Connect)?;
                    if n == 0 {
                        return Err(ImapOpenError::Connect(
                            std::io::ErrorKind::ConnectionAborted.into(),
                        ));
                    }
                    if resp_line.starts_with("A0 ") {
                        if !resp_line.to_ascii_uppercase().starts_with("A0 OK") {
                            return Err(ConnectorError::Permanent(format!(
                                "IMAP STARTTLS rejected: {}",
                                resp_line.trim()
                            ))
                            .into());
                        }
                        break;
                    }
                }
                let raw_tcp = reader.into_inner();
                let tls = connector
                    .connect(server_name, raw_tcp)
                    .await
                    .map_err(ImapOpenError::Tls)?;
                let tls_stream = ImapStream::tls(TlsStream::Client(tls));
                let mut opts = ImapClientOptions::default();
                opts.discard_greeting = true;
                (tls_stream, ImapNextClient::new(opts), 1u64)
            }
        };

        if config.imap_tls == ImapTlsMode::ImplicitTls {
            let greeting = read_greeting(&mut stream, &mut client).await?;
            if let Some(Code::Capability(caps)) = greeting.code {
                capabilities.apply_capabilities(caps.as_ref().iter());
            }
        }

        let mut session = Self {
            stream,
            client,
            tag_counter,
            capabilities,
            selected_mailbox: None,
            selected_uid_validity: None,
            command_timeout: config.command_timeout,
            has_unread_changes: false,
            is_broken: false,
        };

        if !session.capabilities.imap4rev1 {
            session.refresh_capabilities().await?;
        }
        Ok(session)
    }

    pub async fn sign_in(&mut self, auth: &ImapAuth) -> Result<(), ConnectorError> {
        self.authenticate(auth).await?;
        self.refresh_capabilities().await?;

        if self.capabilities.enable && (self.capabilities.qresync || self.capabilities.condstore) {
            let enable_cmd = build_enable_qresync_command()?;
            let _ = self.execute(enable_cmd).await;
        }
        Ok(())
    }

    pub fn capabilities(&self) -> &ImapServerCapabilities {
        &self.capabilities
    }

    /// Whether the connection is lost or out of step, so that it cannot be used again.
    pub fn is_broken(&self) -> bool {
        self.is_broken
    }

    async fn refresh_capabilities(&mut self) -> Result<(), ConnectorError> {
        let (data_list, status) = self.execute(build_capability_command()).await?;
        ensure_ok(&status, "CAPABILITY")?;
        for data in &data_list {
            extract_capabilities(data, &mut self.capabilities);
        }
        if let Some(Code::Capability(caps)) = status_code(&status) {
            self.capabilities.apply_capabilities(caps.as_ref().iter());
        }
        Ok(())
    }

    async fn authenticate(&mut self, auth: &ImapAuth) -> Result<(), ConnectorError> {
        match auth {
            ImapAuth::Login { username, password } => {
                let cmd = build_login_command(username, password.as_str())?;
                let (_, status) = self.execute(cmd).await?;
                ensure_auth_ok(&status)?;
                Ok(())
            }
            ImapAuth::XOAuth2 {
                username,
                access_token,
            } => {
                self.authenticate_xoauth2(username, access_token.as_str())
                    .await
            }
            ImapAuth::DynamicXOAuth2 {
                username,
                token_source,
            } => {
                let access_token = token_source.bearer_token().await?;
                self.authenticate_xoauth2(username, access_token.as_str())
                    .await
            }
        }
    }

    async fn authenticate_xoauth2(
        &mut self,
        username: &str,
        access_token: &str,
    ) -> Result<(), ConnectorError> {
        let sasl = build_xoauth2_sasl_bytes(username, access_token);
        let initial = self.capabilities.sasl_ir.then(|| sasl.clone());
        let cmd = build_authenticate_xoauth2_command(initial.clone())?;
        let cmd_tag = next_tag(&mut self.tag_counter);
        self.client.enqueue_command(Command {
            tag: cmd_tag.clone(),
            body: cmd,
        });
        let mut sent_sasl = initial.is_some();
        let mut sent_empty_error_ack = false;
        loop {
            let event = self.next_event_within(self.command_timeout).await?;
            match event {
                ImapEvent::AuthenticateContinuationRequestReceived { .. } => {
                    let data = if !sent_sasl {
                        sent_sasl = true;
                        AuthenticateData::Continue(Secret::new(sasl.clone().into()))
                    } else if !sent_empty_error_ack {
                        // Google sends a base64 error JSON challenge and expects an empty line before tagged NO.
                        sent_empty_error_ack = true;
                        AuthenticateData::Continue(Secret::new(Vec::new().into()))
                    } else {
                        AuthenticateData::Cancel
                    };
                    let _ = self.client.set_authenticate_data(data);
                }
                ImapEvent::AuthenticateStatusReceived { status, .. } => {
                    ensure_auth_ok(&status)?;
                    return Ok(());
                }
                ImapEvent::StatusReceived { status } if is_matching_tag(&status, &cmd_tag) => {
                    ensure_auth_ok(&status)?;
                    return Ok(());
                }
                _ => {}
            }
        }
    }

    pub fn is_selected(&self, mailbox: &str) -> bool {
        self.selected_mailbox.as_deref() == Some(mailbox)
    }

    pub fn selected_uid_validity(&self) -> Option<u32> {
        self.selected_uid_validity
    }

    /// Lets the server report changes in the selected folder, and returns whether there are any.
    pub async fn poll_selected(&mut self) -> Result<bool, ConnectorError> {
        let (_, status) = self.execute(CommandBody::Noop).await?;
        ensure_ok(&status, "NOOP")?;
        Ok(self.has_unread_changes)
    }

    pub async fn list_mailboxes(&mut self) -> Result<Vec<RemoteCollection>, ConnectorError> {
        Ok(self.list_folders().await?.0)
    }

    /// Lists the folders that hold mail, and where the user's own folders live.
    pub async fn list_folders(
        &mut self,
    ) -> Result<(Vec<RemoteCollection>, PersonalNamespace), ConnectorError> {
        let (data_list, status) = self.execute(build_list_command()?).await?;
        ensure_ok(&status, "LIST")?;
        let listed: Vec<ListedMailbox> = data_list
            .iter()
            .filter_map(extract_listed_mailbox)
            .collect();
        let namespace = match self.personal_namespace().await? {
            Some(namespace) => namespace,
            None => infer_namespace(&listed),
        };
        Ok((describe_folders(&listed, &namespace), namespace))
    }

    async fn personal_namespace(&mut self) -> Result<Option<PersonalNamespace>, ConnectorError> {
        if !self.capabilities.namespace {
            return Ok(None);
        }
        let (data_list, status) = self.execute(build_namespace_command()).await?;
        if ensure_ok(&status, "NAMESPACE").is_err() {
            return Ok(None);
        }
        Ok(data_list.iter().find_map(extract_personal_namespace))
    }

    pub async fn create_mailbox(&mut self, name: &str) -> Result<(), ConnectorError> {
        let (_, status) = self.execute(build_create_command(name)?).await?;
        ensure_ok(&status, "CREATE")
    }

    /// Asks about a folder without selecting it.
    pub async fn folder_status(&mut self, mailbox: &str) -> Result<FolderStatus, ConnectorError> {
        let with_modseq = self.capabilities.condstore || self.capabilities.qresync;
        let (data_list, status) = self
            .execute(build_status_command(mailbox, with_modseq)?)
            .await?;
        ensure_ok(&status, "STATUS")?;
        data_list
            .iter()
            .find_map(extract_folder_status)
            .ok_or_else(|| ConnectorError::Refused("IMAP STATUS gave no answer".to_string()))
    }

    async fn examine_mailbox(&mut self, mailbox: &str) -> Result<SelectMetadata, ConnectorError> {
        self.selected_mailbox = None;
        let cmd = build_examine_command(mailbox)?;
        let (data_list, status, untagged_statuses) = self.execute_with_untagged(cmd).await?;
        ensure_ok(&status, "EXAMINE")?;

        let mut meta = SelectMetadata::default();
        for data in &data_list {
            extract_select_data(data, &mut meta);
        }
        for ust in &untagged_statuses {
            if let Some(code) = status_code(ust) {
                meta.apply_code(code);
            }
        }
        if let Some(code) = status_code(&status) {
            meta.apply_code(code);
        }
        self.selected_mailbox = Some(mailbox.to_string());
        self.selected_uid_validity = meta.uid_validity;
        self.has_unread_changes = false;
        Ok(meta)
    }

    async fn select_mailbox(
        &mut self,
        mailbox: &str,
        tier: SyncTier,
        cursor: Option<&ImapFolderCursor>,
    ) -> Result<SelectMetadata, ConnectorError> {
        self.selected_mailbox = None;
        let cmd = build_select_command(mailbox, tier, cursor)?;
        let (data_list, status, untagged_statuses) = self.execute_with_untagged(cmd).await?;
        ensure_ok(&status, "SELECT")?;

        let mut meta = SelectMetadata::default();
        for data in &data_list {
            extract_select_data(data, &mut meta);
        }
        for ust in &untagged_statuses {
            if let Some(code) = status_code(ust) {
                meta.apply_code(code);
            }
        }
        if let Some(code) = status_code(&status) {
            meta.apply_code(code);
        }
        self.selected_mailbox = Some(mailbox.to_string());
        self.selected_uid_validity = meta.uid_validity;
        self.has_unread_changes = false;
        Ok(meta)
    }

    /// Selects a folder to read what changed in it since `cursor`.
    pub async fn select_folder(
        &mut self,
        mailbox: &str,
        cursor: Option<&ImapFolderCursor>,
    ) -> Result<SelectedFolder, ConnectorError> {
        let tier = self.capabilities.select_sync_tier(cursor);
        let meta = self.select_mailbox(mailbox, tier, cursor).await?;
        Ok(SelectedFolder {
            uid_validity: meta.uid_validity.unwrap_or(1),
            uid_next: meta.uid_next.unwrap_or(1),
            messages: meta.exists.unwrap_or(0),
            highest_modseq: meta.highest_modseq.filter(|_| !meta.no_modseq),
            vanished: meta.vanished,
            tier,
        })
    }

    /// Compares the selected folder with the copies known here. Mail below `min_synced_uid` that
    /// is not known is left to the backfill. Messages marked `\\Deleted` count as gone, because a
    /// server without `UIDPLUS` keeps moved ones that way.
    pub async fn changes_since(
        &mut self,
        folder: &SelectedFolder,
        cursor: &ImapFolderCursor,
        min_synced_uid: u32,
        known: &BTreeMap<u32, CopyFlags>,
    ) -> Result<FolderChanges, ConnectorError> {
        let known_modseq = cursor.highest_modseq.unwrap_or(1);
        let items = match folder.tier {
            SyncTier::QResync if folder.highest_modseq == cursor.highest_modseq => Vec::new(),
            SyncTier::QResync | SyncTier::CondStore => {
                let command = build_condstore_fetch_command(known_modseq)?;
                self.fetch(command, "UID FETCH CHANGEDSINCE").await?
            }
            SyncTier::BasicUidWindow => {
                let below: Vec<u32> = known.range(..min_synced_uid).map(|(uid, _)| *uid).collect();
                let command = build_uid_flags_command(min_synced_uid, &below)?;
                self.fetch(command, "UID FETCH FLAGS").await?
            }
        };

        let mut reported: BTreeMap<u32, CopyFlags> = BTreeMap::new();
        let mut deleted: BTreeSet<u32> = BTreeSet::new();
        for item in &items {
            let Some(uid) = item.uid else {
                continue;
            };
            if item.is_deleted {
                deleted.insert(uid);
            } else {
                reported.insert(uid, item.flags());
            }
        }

        let live: BTreeSet<u32> = match folder.tier {
            SyncTier::QResync => {
                let is_gone = |uid: u32| {
                    deleted.contains(&uid)
                        || folder
                            .vanished
                            .iter()
                            .any(|(first, last)| (*first..=*last).contains(&uid))
                };
                let known = known.keys().copied();
                known
                    .chain(reported.keys().copied())
                    .filter(|uid| !is_gone(*uid))
                    .collect()
            }
            SyncTier::CondStore => self.live_uids(None).await?.into_iter().collect(),
            SyncTier::BasicUidWindow => reported.keys().copied().collect(),
        };

        Ok(FolderChanges {
            vanished_uids: known
                .keys()
                .filter(|uid| !live.contains(uid))
                .copied()
                .collect(),
            changed_flags: reported
                .iter()
                .filter(|(uid, flags)| known.get(uid).is_some_and(|known| known != *flags))
                .map(|(uid, flags)| (*uid, *flags))
                .collect(),
            new_uids: live
                .range(min_synced_uid..)
                .rev()
                .filter(|uid| !known.contains_key(uid))
                .copied()
                .collect(),
        })
    }

    /// The messages in the selected folder that are not marked `\\Deleted`, newest first.
    pub async fn live_uids(&mut self, below_uid: Option<u32>) -> Result<Vec<u32>, ConnectorError> {
        let mut uids = self
            .search(build_uid_search_live_command(below_uid)?, "UID SEARCH")
            .await?;
        if let Some(below_uid) = below_uid {
            uids.retain(|uid| *uid < below_uid);
        }
        uids.reverse();
        Ok(uids)
    }

    /// Searches a folder on the server. Returns the matches newest first.
    pub async fn search_folder(
        &mut self,
        mailbox: &str,
        query: &RemoteSearchQuery,
    ) -> Result<Vec<u32>, ConnectorError> {
        self.ensure_selected(mailbox).await?;
        let mut uids = self
            .search(build_uid_search_command(query)?, "UID SEARCH")
            .await?;
        uids.reverse();
        Ok(uids)
    }

    async fn search(
        &mut self,
        command: CommandBody<'static>,
        op: &str,
    ) -> Result<Vec<u32>, ConnectorError> {
        let (data_list, status) = self.execute(command).await?;
        ensure_ok(&status, op)?;
        let uids: BTreeSet<u32> = data_list.iter().flat_map(extract_search_uids).collect();
        Ok(uids.into_iter().collect())
    }

    async fn fetch(
        &mut self,
        command: CommandBody<'static>,
        op: &str,
    ) -> Result<Vec<FetchedMessageItem>, ConnectorError> {
        let (data_list, status) = self.execute(command).await?;
        ensure_ok(&status, op)?;
        Ok(data_list.iter().filter_map(extract_fetched_item).collect())
    }

    pub async fn fetch_headers_by_uids(
        &mut self,
        mailbox: &str,
        uids: &[u32],
    ) -> Result<Vec<FetchedMessageItem>, ConnectorError> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_selected(mailbox).await?;
        self.fetch(build_uid_fetch_headers_command(uids)?, "UID FETCH HEADER")
            .await
    }

    pub async fn fetch_headers_without_bodystructure_by_uids(
        &mut self,
        mailbox: &str,
        uids: &[u32],
    ) -> Result<Vec<FetchedMessageItem>, ConnectorError> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_selected(mailbox).await?;
        self.fetch(
            build_uid_fetch_headers_without_bodystructure_command(uids)?,
            "UID FETCH HEADER (no BODYSTRUCTURE)",
        )
        .await
    }

    pub async fn fetch_bodies_by_uids(
        &mut self,
        mailbox: &str,
        uids: &[u32],
    ) -> Result<Vec<FetchedMessageItem>, ConnectorError> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_selected(mailbox).await?;
        self.fetch(build_uid_fetch_bodies_command(uids)?, "UID FETCH BODY[]")
            .await
    }

    pub async fn fetch_body_sections(
        &mut self,
        mailbox: &str,
        uid: u32,
        sections: &[&str],
        include_header: bool,
    ) -> Result<Option<FetchedMessageItem>, ConnectorError> {
        self.ensure_selected(mailbox).await?;
        let items = self
            .fetch(
                build_uid_fetch_sections_command(uid, sections, include_header)?,
                "UID FETCH BODY[SECTION]",
            )
            .await?;
        Ok(items.into_iter().next())
    }

    pub async fn fetch_single_section(
        &mut self,
        mailbox: &str,
        uid: u32,
        section: &str,
    ) -> Result<Vec<u8>, ConnectorError> {
        let fetched = self
            .fetch_body_sections(mailbox, uid, &[section], false)
            .await?
            .ok_or_else(|| {
                ConnectorError::Refused("this message is no longer on the server".to_string())
            })?;
        fetched
            .fetched_sections
            .get(section)
            .cloned()
            .ok_or_else(|| {
                ConnectorError::Refused(format!(
                    "IMAP section {section} was not returned for UID {uid}"
                ))
            })
    }

    pub async fn move_uids(
        &mut self,
        src_mailbox: &str,
        dst_mailbox: &str,
        uids: &[u32],
    ) -> Result<Option<CopyUidResponse>, ConnectorError> {
        if uids.is_empty() {
            return Ok(None);
        }
        self.ensure_selected(src_mailbox).await?;
        if self.capabilities.move_ext {
            let (_, status, untagged) = self
                .execute_with_untagged(build_uid_move_command(uids, dst_mailbox)?)
                .await?;
            ensure_ok(&status, "UID MOVE")?;
            let copyuid = extract_status_copyuid(&status)
                .or_else(|| untagged.iter().find_map(extract_status_copyuid));
            return Ok(copyuid);
        }

        let (_, copy_status, untagged) = self
            .execute_with_untagged(build_uid_copy_command(uids, dst_mailbox)?)
            .await?;
        ensure_ok(&copy_status, "UID COPY")?;
        let copyuid = extract_status_copyuid(&copy_status)
            .or_else(|| untagged.iter().find_map(extract_status_copyuid));

        self.delete_selected(uids).await?;
        Ok(copyuid)
    }

    /// Deletes messages of the selected folder. Without `UIDPLUS` they are only marked: a plain
    /// `EXPUNGE` would also delete what other clients marked.
    async fn delete_selected(&mut self, uids: &[u32]) -> Result<(), ConnectorError> {
        let mark = build_uid_store_flags_command(uids, true, vec![Flag::Deleted])?;
        let (_, marked) = self.execute(mark).await?;
        ensure_ok(&marked, "UID STORE \\Deleted")?;
        if !self.capabilities.uidplus {
            return Ok(());
        }
        let (_, expunged) = self.execute(build_uid_expunge_command(uids)?).await?;
        ensure_ok(&expunged, "UID EXPUNGE")
    }

    pub async fn store_flags(
        &mut self,
        mailbox: &str,
        uids: &[u32],
        add: bool,
        flags: Vec<Flag<'static>>,
    ) -> Result<(), ConnectorError> {
        if uids.is_empty() {
            return Ok(());
        }
        self.ensure_selected(mailbox).await?;
        let (_, status) = self
            .execute(build_uid_store_flags_command(uids, add, flags)?)
            .await?;
        ensure_ok(&status, "UID STORE")
    }

    pub async fn append_message(
        &mut self,
        mailbox: &str,
        flags: Vec<Flag<'static>>,
        raw_rfc5322: Vec<u8>,
    ) -> Result<Option<AppendUidResponse>, ConnectorError> {
        let (_, status, untagged) = self
            .execute_with_untagged(build_append_command(mailbox, flags, raw_rfc5322)?)
            .await?;
        ensure_ok(&status, "APPEND")?;
        Ok(extract_status_appenduid(&status)
            .or_else(|| untagged.iter().find_map(extract_status_appenduid)))
    }

    pub async fn search_header_message_id(
        &mut self,
        mailbox: &str,
        rfc_message_id: &str,
    ) -> Result<Vec<u32>, ConnectorError> {
        self.ensure_selected(mailbox).await?;
        self.search(
            build_uid_search_header_message_id(rfc_message_id)?,
            "UID SEARCH HEADER Message-ID",
        )
        .await
    }

    pub async fn expunge_uids(
        &mut self,
        mailbox: &str,
        uids: &[u32],
    ) -> Result<(), ConnectorError> {
        if uids.is_empty() {
            return Ok(());
        }
        self.ensure_selected(mailbox).await?;
        self.delete_selected(uids).await
    }

    /// Waits in `IDLE` until the folder changes. Returns at once when it changed since the caller
    /// last read it: `last_seen` is the folder as it was then.
    pub async fn run_idle_once(
        &mut self,
        mailbox: &str,
        last_seen: Option<FolderStatus>,
        refresh_interval: Duration,
        cancel: CancellationToken,
        sleep_wake_rx: Option<&async_channel::Receiver<()>>,
    ) -> Result<RealtimeWakeReason, ConnectorError> {
        self.run_idle_once_with_callback(
            mailbox,
            last_seen,
            refresh_interval,
            cancel,
            sleep_wake_rx,
            false,
            || {},
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn run_idle_once_with_callback(
        &mut self,
        mailbox: &str,
        last_seen: Option<FolderStatus>,
        refresh_interval: Duration,
        cancel: CancellationToken,
        sleep_wake_rx: Option<&async_channel::Receiver<()>>,
        read_only_examine: bool,
        on_idle_accepted: impl FnOnce(),
    ) -> Result<RealtimeWakeReason, ConnectorError> {
        if !self.is_selected(mailbox) {
            let meta = if read_only_examine {
                self.examine_mailbox(mailbox).await?
            } else {
                self.select_mailbox(mailbox, SyncTier::BasicUidWindow, None)
                    .await?
            };
            let is_as_seen = last_seen.is_none_or(|seen| {
                meta.uid_next
                    .is_none_or(|uid_next| uid_next == seen.uid_next)
                    && meta.exists.is_none_or(|exists| exists == seen.messages)
            });
            self.has_unread_changes = !is_as_seen;
        }
        if self.has_unread_changes {
            self.has_unread_changes = false;
            return Ok(RealtimeWakeReason::RemoteChangeDetected);
        }

        let cmd_tag = next_tag(&mut self.tag_counter);
        self.client.enqueue_command(Command {
            tag: cmd_tag.clone(),
            body: build_idle_command(),
        });
        let mut has_change = false;
        let mut on_idle_accepted = Some(on_idle_accepted);
        loop {
            match self.next_event_within(self.command_timeout).await? {
                ImapEvent::IdleAccepted { .. } => {
                    if let Some(cb) = on_idle_accepted.take() {
                        cb();
                    }
                    break;
                }
                ImapEvent::IdleRejected { status, .. } => {
                    return Err(ConnectorError::Permanent(format!(
                        "IMAP IDLE rejected: {}",
                        server_reply(&status)
                    )));
                }
                event => has_change |= is_folder_change(&event),
            }
        }

        let sleep_wake = async {
            match sleep_wake_rx {
                Some(rx) if rx.recv().await.is_ok() => {}
                _ => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(sleep_wake);
        let refresh = tokio::time::sleep(refresh_interval);
        tokio::pin!(refresh);

        let mut reason = RealtimeWakeReason::RemoteChangeDetected;
        while !has_change {
            tokio::select! {
                _ = cancel.cancelled() => {
                    reason = RealtimeWakeReason::Cancelled;
                    break;
                }
                _ = &mut sleep_wake => {
                    // The connection did not survive the sleep, whatever it looks like.
                    self.is_broken = true;
                    return Ok(RealtimeWakeReason::SystemWoke);
                }
                _ = &mut refresh => {
                    reason = RealtimeWakeReason::HeartbeatElapsed;
                    break;
                }
                event = self.next_event() => {
                    let event = event?;
                    if matches!(&event, ImapEvent::StatusReceived { status } if is_matching_tag(status, &cmd_tag)) {
                        return Ok(RealtimeWakeReason::HeartbeatElapsed);
                    }
                    has_change = is_folder_change(&event);
                }
            }
        }

        let _ = self.client.set_idle_done();
        loop {
            match self.next_event_within(IDLE_DONE_TIMEOUT).await? {
                ImapEvent::StatusReceived { status } if is_matching_tag(&status, &cmd_tag) => break,
                event => has_change |= is_folder_change(&event),
            }
        }
        if has_change {
            reason = RealtimeWakeReason::RemoteChangeDetected;
        }
        Ok(reason)
    }

    pub async fn logout(mut self) {
        let _ = self.execute(CommandBody::Logout).await;
    }

    async fn ensure_selected(&mut self, mailbox: &str) -> Result<(), ConnectorError> {
        if self.is_selected(mailbox) {
            return Ok(());
        }
        let _ = self
            .select_mailbox(mailbox, SyncTier::BasicUidWindow, None)
            .await?;
        Ok(())
    }

    async fn execute(
        &mut self,
        body: CommandBody<'static>,
    ) -> Result<(Vec<Data<'static>>, Status<'static>), ConnectorError> {
        let (data, status, _) = self.execute_with_untagged(body).await?;
        Ok((data, status))
    }

    async fn execute_with_untagged(
        &mut self,
        body: CommandBody<'static>,
    ) -> Result<(Vec<Data<'static>>, Status<'static>, Vec<Status<'static>>), ConnectorError> {
        let limit = match body {
            CommandBody::Fetch { .. } | CommandBody::Append { .. } => TRANSFER_TIMEOUT,
            _ => self.command_timeout,
        };
        let is_fetch = matches!(body, CommandBody::Fetch { .. });
        let cmd_tag = next_tag(&mut self.tag_counter);
        self.client.enqueue_command(Command {
            tag: cmd_tag.clone(),
            body,
        });

        let mut data_list = Vec::new();
        let mut untagged_statuses = Vec::new();
        loop {
            let event = self.next_event_within(limit).await?;
            let is_answer = is_fetch
                && matches!(&event, ImapEvent::DataReceived { data } if matches!(data, Data::Fetch { .. }));
            self.has_unread_changes |= is_folder_change(&event) && !is_answer;
            match event {
                ImapEvent::DataReceived { data } => data_list.push(data),
                ImapEvent::StatusReceived { status } => {
                    if is_matching_tag(&status, &cmd_tag) {
                        return Ok((data_list, status, untagged_statuses));
                    }
                    untagged_statuses.push(status);
                }
                ImapEvent::CommandRejected { status, .. } => {
                    return Ok((data_list, status, untagged_statuses));
                }
                _ => {}
            }
        }
    }

    async fn next_event_within(&mut self, limit: Duration) -> Result<ImapEvent, ConnectorError> {
        match tokio::time::timeout(limit, self.next_event()).await {
            Ok(event) => event,
            Err(_) => {
                self.is_broken = true;
                Err(ConnectorError::Transient(
                    "the IMAP server did not answer in time".to_string(),
                ))
            }
        }
    }

    async fn next_event(&mut self) -> Result<ImapEvent, ConnectorError> {
        self.stream.next(&mut self.client).await.map_err(|err| {
            self.is_broken = true;
            match err {
                StreamError::State(err) => ConnectorError::Refused(format!(
                    "the IMAP server sent an unreadable reply: {err}"
                )),
                lost => ConnectorError::Transient(format!("IMAP connection lost: {lost}")),
            }
        })
    }
}

/// Whether the server says, unasked, that the selected folder changed.
fn is_folder_change(event: &ImapEvent) -> bool {
    matches!(
        event,
        ImapEvent::DataReceived {
            data: Data::Exists(_) | Data::Expunge(_) | Data::Fetch { .. } | Data::Vanished { .. }
        }
    )
}

fn next_tag(counter: &mut u64) -> Tag<'static> {
    *counter = counter.saturating_add(1);
    Tag::try_from(format!("A{}", *counter)).expect("valid IMAP tag")
}

async fn read_greeting(
    stream: &mut ImapStream,
    client: &mut ImapNextClient,
) -> Result<imap_codec::imap_types::response::Greeting<'static>, ConnectorError> {
    loop {
        let ev = stream
            .next(&mut *client)
            .await
            .map_err(|err| ConnectorError::Transient(format!("IMAP greeting failed: {err}")))?;
        if let ImapEvent::GreetingReceived { greeting } = ev {
            return Ok(greeting);
        }
    }
}

fn is_matching_tag(status: &Status<'_>, expected: &Tag<'_>) -> bool {
    matches!(status, Status::Tagged(tagged) if &tagged.tag == expected)
}

/// RFC 5530 codes for a refusal that says nothing about the password.
const TEMPORARY_REFUSAL_CODES: [&[u8]; 4] = [b"UNAVAILABLE", b"INUSE", b"LIMIT", b"SERVERBUG"];

fn server_reply(status: &Status<'_>) -> String {
    let text = match status {
        Status::Tagged(tagged) => &tagged.body.text,
        Status::Untagged(body) => &body.text,
        Status::Bye(bye) => &bye.text,
    };
    text.to_string()
}

fn is_temporary_refusal(status: &Status<'_>) -> bool {
    let code = match status {
        Status::Bye(_) => return true,
        Status::Tagged(tagged) => tagged.body.code.as_ref(),
        Status::Untagged(body) => body.code.as_ref(),
    };
    matches!(code, Some(Code::Other(other))
        if TEMPORARY_REFUSAL_CODES.contains(&other.inner().to_ascii_uppercase().as_slice()))
}

fn ensure_ok(status: &Status<'_>, op: &str) -> Result<(), ConnectorError> {
    match status {
        Status::Tagged(tagged) if tagged.body.kind == StatusKind::Ok => Ok(()),
        Status::Untagged(StatusBody {
            kind: StatusKind::Ok,
            ..
        }) => Ok(()),
        refused if is_temporary_refusal(refused) => Err(ConnectorError::Transient(format!(
            "IMAP {op} is unavailable: {}",
            server_reply(refused)
        ))),
        refused => Err(ConnectorError::Refused(format!(
            "IMAP {op} failed: {}",
            server_reply(refused)
        ))),
    }
}

fn ensure_auth_ok(status: &Status<'_>) -> Result<(), ConnectorError> {
    match status {
        Status::Tagged(tagged) if tagged.body.kind == StatusKind::Ok => Ok(()),
        refused if is_temporary_refusal(refused) => Err(ConnectorError::Transient(format!(
            "IMAP sign-in is unavailable: {}",
            server_reply(refused)
        ))),
        rejected => Err(ConnectorError::AuthRevoked(server_reply(rejected))),
    }
}

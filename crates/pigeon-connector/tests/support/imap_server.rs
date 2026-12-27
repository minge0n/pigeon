use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

/// How a server lets a client find what changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncSupport {
    QResync,
    CondStore,
    PlainUids,
}

#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub sync: SyncSupport,
    pub has_move: bool,
    pub has_uidplus: bool,
    pub has_idle: bool,
    pub delimiter: char,
    /// The prefix the server reports with `NAMESPACE`, or `None` when it does not know it.
    pub namespace: Option<&'static str>,
    /// Puts a copy of every message sent over SMTP in Sent after this time.
    pub saves_sent_after: Option<Duration>,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            sync: SyncSupport::QResync,
            has_move: true,
            has_uidplus: true,
            has_idle: true,
            delimiter: '/',
            namespace: None,
            saves_sent_after: None,
        }
    }
}

#[derive(Debug, Clone)]
struct StoredMail {
    modseq: u64,
    flags: BTreeSet<String>,
    raw: Vec<u8>,
}

#[derive(Debug, Clone)]
struct Mailbox {
    special_use: Option<&'static str>,
    uid_validity: u32,
    next_uid: u32,
    highest_modseq: u64,
    mail: BTreeMap<u32, StoredMail>,
    vanished: Vec<(u64, u32)>,
}

impl Mailbox {
    fn append(&mut self, raw: Vec<u8>, flags: BTreeSet<String>) -> u32 {
        let uid = self.next_uid;
        self.next_uid += 1;
        self.highest_modseq += 1;
        self.mail.insert(
            uid,
            StoredMail {
                modseq: self.highest_modseq,
                flags,
                raw,
            },
        );
        uid
    }

    fn remove(&mut self, uid: u32) -> Option<StoredMail> {
        let removed = self.mail.remove(&uid)?;
        self.highest_modseq += 1;
        self.vanished.push((self.highest_modseq, uid));
        Some(removed)
    }

    fn sequence_number(&self, uid: u32) -> usize {
        self.mail.range(..=uid).count()
    }
}

struct State {
    options: ServerOptions,
    mailboxes: BTreeMap<String, Mailbox>,
    log: Vec<String>,
    body_fetches: usize,
    header_fetches: usize,
    /// The words the next refused commands start with, and the answer they get.
    refusals: VecDeque<(String, String)>,
    outgoing: Vec<Vec<u8>>,
    next_uid_validity: u32,
}

/// Tells idle connections that a folder changed: its name, and the lines to send.
type Push = (String, String);

struct Shared {
    state: Mutex<State>,
    pushes: broadcast::Sender<Push>,
    acceptor: TlsAcceptor,
}

/// Loopback IMAP and SMTP servers with one set of folders. The methods act as another mail
/// program on the same account would.
pub struct MailServer {
    shared: Arc<Shared>,
    ca_der: Vec<u8>,
    imap_addr: SocketAddr,
    smtp_addr: SocketAddr,
    listeners: Mutex<Vec<JoinHandle<()>>>,
    /// Goes up when every open connection has to close.
    stops: watch::Sender<u32>,
}

impl MailServer {
    pub async fn start() -> Self {
        Self::start_with(ServerOptions::default()).await
    }

    /// A server with the usual folders, each marked with its `SPECIAL-USE`.
    pub async fn start_with(options: ServerOptions) -> Self {
        let server = Self::start_empty(options).await;
        for (name, special_use) in [
            ("Archive", "\\Archive"),
            ("Sent", "\\Sent"),
            ("Drafts", "\\Drafts"),
            ("Trash", "\\Trash"),
            ("Junk", "\\Junk"),
        ] {
            server.add_folder(name, Some(special_use));
        }
        server
    }

    /// A server that only has an INBOX.
    pub async fn start_empty(options: ServerOptions) -> Self {
        let (ca_der, acceptor) = loopback_tls();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                options,
                mailboxes: BTreeMap::new(),
                log: Vec::new(),
                body_fetches: 0,
                header_fetches: 0,
                refusals: VecDeque::new(),
                outgoing: Vec::new(),
                next_uid_validity: 100,
            }),
            pushes: broadcast::channel(256).0,
            acceptor,
        });
        let imap = TcpListener::bind("127.0.0.1:0").await.expect("bind IMAP");
        let smtp = TcpListener::bind("127.0.0.1:0").await.expect("bind SMTP");
        let server = Self {
            shared,
            ca_der,
            imap_addr: imap.local_addr().expect("IMAP address"),
            smtp_addr: smtp.local_addr().expect("SMTP address"),
            listeners: Mutex::new(Vec::new()),
            stops: watch::channel(0).0,
        };
        server.add_folder("INBOX", None);
        server.listen(imap, smtp);
        server
    }

    fn listen(&self, imap: TcpListener, smtp: TcpListener) {
        let mut listeners = self.listeners.lock().expect("listeners");
        for (listener, is_imap) in [(imap, true), (smtp, false)] {
            let shared = Arc::clone(&self.shared);
            let stops = self.stops.subscribe();
            listeners.push(tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    let shared = Arc::clone(&shared);
                    let mut stops = stops.clone();
                    tokio::spawn(async move {
                        let serve = async {
                            let Ok(tls) = shared.acceptor.accept(tcp).await else {
                                return;
                            };
                            if is_imap {
                                Connection::new(tls, shared).serve().await;
                            } else {
                                serve_smtp(tls, shared).await;
                            }
                        };
                        tokio::select! {
                            _ = serve => {}
                            _ = stops.changed() => {}
                        }
                    });
                }
            }));
        }
    }

    /// Closes every connection and refuses new ones.
    pub fn stop(&self) {
        self.stops.send_modify(|stops| *stops += 1);
        for listener in self.listeners.lock().expect("listeners").drain(..) {
            listener.abort();
        }
    }

    /// Answers again, on the same ports.
    pub async fn restart(&self) {
        let imap = rebind(self.imap_addr).await;
        let smtp = rebind(self.smtp_addr).await;
        self.listen(imap, smtp);
    }

    /// Closes the open connections, and answers new ones.
    pub async fn drop_connections(&self) {
        self.stop();
        self.restart().await;
    }

    pub fn imap_addr(&self) -> SocketAddr {
        self.imap_addr
    }

    pub fn smtp_addr(&self) -> SocketAddr {
        self.smtp_addr
    }

    pub fn ca_der(&self) -> &[u8] {
        &self.ca_der
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared.state.lock().expect("server state")
    }

    pub fn add_folder(&self, name: &str, special_use: Option<&'static str>) {
        create_mailbox(&mut self.state(), name, special_use);
    }

    pub fn remove_folder(&self, name: &str) {
        self.state().mailboxes.remove(name);
    }

    pub fn folder_names(&self) -> Vec<String> {
        self.state().mailboxes.keys().cloned().collect()
    }

    pub fn deliver(&self, folder: &str, raw: Vec<u8>) -> u32 {
        self.deliver_with_flags(folder, raw, &[])
    }

    pub fn deliver_with_flags(&self, folder: &str, raw: Vec<u8>, flags: &[&str]) -> u32 {
        let mut state = self.state();
        let mailbox = state.mailboxes.get_mut(folder).expect("folder exists");
        let uid = mailbox.append(raw, flags.iter().map(|flag| flag.to_string()).collect());
        let line = format!("* {} EXISTS\r\n", mailbox.mail.len());
        drop(state);
        self.push(folder, line);
        uid
    }

    pub fn set_flag(&self, folder: &str, uid: u32, flag: &str, is_set: bool) {
        let mut state = self.state();
        let mailbox = state.mailboxes.get_mut(folder).expect("folder exists");
        let number = mailbox.sequence_number(uid);
        mailbox.highest_modseq += 1;
        let modseq = mailbox.highest_modseq;
        let mail = mailbox.mail.get_mut(&uid).expect("message exists");
        mail.modseq = modseq;
        if is_set {
            mail.flags.insert(flag.to_string());
        } else {
            mail.flags.remove(flag);
        }
        let flags: Vec<String> = mail.flags.iter().cloned().collect();
        drop(state);
        let line = format!(
            "* {number} FETCH (UID {uid} FLAGS ({}))\r\n",
            flags.join(" ")
        );
        self.push(folder, line);
    }

    pub fn expunge(&self, folder: &str, uid: u32) {
        let mut state = self.state();
        let mailbox = state.mailboxes.get_mut(folder).expect("folder exists");
        let number = mailbox.sequence_number(uid);
        mailbox.remove(uid).expect("message exists");
        let line = match state.options.sync {
            SyncSupport::QResync => format!("* VANISHED {uid}\r\n"),
            _ => format!("* {number} EXPUNGE\r\n"),
        };
        drop(state);
        self.push(folder, line);
    }

    pub fn move_mail(&self, from: &str, uid: u32, to: &str) -> u32 {
        let raw = self.raw(from, uid);
        let flags = self.flags(from, uid);
        self.expunge(from, uid);
        let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
        self.deliver_with_flags(to, raw, &flags)
    }

    /// Numbers a folder again, as after a restore from backup.
    pub fn renumber(&self, folder: &str) {
        let mut state = self.state();
        state.next_uid_validity += 1;
        let uid_validity = state.next_uid_validity;
        let mailbox = state.mailboxes.get_mut(folder).expect("folder exists");
        let mail = std::mem::take(&mut mailbox.mail);
        mailbox.uid_validity = uid_validity;
        mailbox.vanished.clear();
        for mail in mail.into_values() {
            mailbox.append(mail.raw, mail.flags);
        }
    }

    fn push(&self, folder: &str, line: String) {
        let _ = self.shared.pushes.send((folder.to_string(), line));
    }

    pub fn uids(&self, folder: &str) -> Vec<u32> {
        self.state().mailboxes[folder]
            .mail
            .keys()
            .copied()
            .collect()
    }

    pub fn count(&self, folder: &str) -> usize {
        self.uids(folder).len()
    }

    pub fn raw(&self, folder: &str, uid: u32) -> Vec<u8> {
        self.state().mailboxes[folder].mail[&uid].raw.clone()
    }

    pub fn flags(&self, folder: &str, uid: u32) -> BTreeSet<String> {
        self.state().mailboxes[folder].mail[&uid].flags.clone()
    }

    /// The messages that went out over SMTP.
    pub fn sent(&self) -> Vec<Vec<u8>> {
        self.state().outgoing.clone()
    }

    pub fn body_fetches(&self) -> usize {
        self.state().body_fetches
    }

    pub fn header_fetches(&self) -> usize {
        self.state().header_fetches
    }

    /// How many messages of a folder are not marked for deletion.
    pub fn live_count(&self, folder: &str) -> usize {
        let is_live = |mail: &&StoredMail| !mail.flags.contains("\\Deleted");
        let state = self.state();
        state.mailboxes[folder]
            .mail
            .values()
            .filter(is_live)
            .count()
    }

    /// How many commands so far started with `words`.
    pub fn commands(&self, words: &str) -> usize {
        self.log()
            .iter()
            .filter(|line| line.starts_with(words))
            .count()
    }

    pub fn log(&self) -> Vec<String> {
        self.state().log.clone()
    }

    pub fn clear_log(&self) {
        self.state().log.clear();
    }

    /// Answers `NO` to the next `times` commands that start with `words`.
    pub fn refuse(&self, words: &str, times: usize) {
        self.refuse_with(words, "not allowed", times);
    }

    pub fn refuse_with(&self, words: &str, answer: &str, times: usize) {
        let refusal = (words.to_string(), answer.to_string());
        self.state()
            .refusals
            .extend(std::iter::repeat_n(refusal, times));
    }
}

impl Drop for MailServer {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn rebind(addr: SocketAddr) -> TcpListener {
    for _ in 0..200 {
        if let Ok(listener) = TcpListener::bind(addr).await {
            return listener;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("could not listen on {addr} again");
}

fn create_mailbox(state: &mut State, name: &str, special_use: Option<&'static str>) {
    state.next_uid_validity += 1;
    let mailbox = Mailbox {
        special_use,
        uid_validity: state.next_uid_validity,
        next_uid: 1,
        highest_modseq: 1,
        mail: BTreeMap::new(),
        vanished: Vec::new(),
    };
    state.mailboxes.insert(name.to_string(), mailbox);
}

/// Certificates that macOS accepts for TLS servers: valid for a year, and marked for that use.
pub fn loopback_tls() -> (Vec<u8>, TlsAcceptor) {
    let mut ca_params = CertificateParams::new(Vec::new()).expect("CA params");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Loopback test CA");
    let ca_key = KeyPair::generate().expect("CA key");
    let ca_cert = ca_params.self_signed(&ca_key).expect("CA certificate");
    let issuer = Issuer::from_params(&ca_params, &ca_key);

    let mut params = CertificateParams::new(vec!["localhost".to_string()]).expect("server params");
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let today = chrono::Utc::now().date_naive();
    let day = |date: chrono::NaiveDate| {
        use chrono::Datelike;
        rcgen::date_time_ymd(date.year(), date.month() as u8, date.day() as u8)
    };
    params.not_before = day(today - chrono::Days::new(2));
    params.not_after = day(today + chrono::Days::new(300));
    let key = KeyPair::generate().expect("server key");
    let cert = params.signed_by(&key, &issuer).expect("server certificate");

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert.der().to_vec())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .expect("server TLS config");
    (ca_cert.der().to_vec(), TlsAcceptor::from(Arc::new(config)))
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Text(Vec<u8>),
    Open,
    Close,
}

impl Token {
    fn text(&self) -> String {
        match self {
            Self::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            Self::Open => "(".to_string(),
            Self::Close => ")".to_string(),
        }
    }
}

struct Connection {
    reader: BufReader<ReadHalf<TlsStream<TcpStream>>>,
    writer: WriteHalf<TlsStream<TcpStream>>,
    shared: Arc<Shared>,
    pushes: broadcast::Receiver<Push>,
    selected: Option<String>,
}

impl Connection {
    fn new(tls: TlsStream<TcpStream>, shared: Arc<Shared>) -> Self {
        let (reader, writer) = tokio::io::split(tls);
        let pushes = shared.pushes.subscribe();
        Self {
            reader: BufReader::new(reader),
            writer,
            shared,
            pushes,
            selected: None,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.shared.state.lock().expect("server state")
    }

    async fn write(&mut self, bytes: &[u8]) -> Option<()> {
        self.writer.write_all(bytes).await.ok()?;
        self.writer.flush().await.ok()
    }

    fn capabilities(&self) -> String {
        let options = self.state().options.clone();
        let mut names = vec!["IMAP4rev1", "ENABLE", "SPECIAL-USE"];
        match options.sync {
            SyncSupport::QResync => names.extend(["CONDSTORE", "QRESYNC"]),
            SyncSupport::CondStore => names.push("CONDSTORE"),
            SyncSupport::PlainUids => {}
        }
        for (name, is_supported) in [
            ("MOVE", options.has_move),
            ("UIDPLUS", options.has_uidplus),
            ("IDLE", options.has_idle),
            ("NAMESPACE", options.namespace.is_some()),
        ] {
            if is_supported {
                names.push(name);
            }
        }
        names.join(" ")
    }

    async fn serve(mut self) -> Option<()> {
        let greeting = format!("* OK [CAPABILITY {}] ready\r\n", self.capabilities());
        self.write(greeting.as_bytes()).await?;
        loop {
            let tokens = self.read_command().await?;
            let mut words = tokens.iter().map(Token::text);
            let tag = words.next()?;
            let mut name = words.next()?.to_ascii_uppercase();
            let mut args = &tokens[2..];
            if name == "UID" {
                name = format!("UID {}", args.first()?.text().to_ascii_uppercase());
                args = &args[1..];
            }
            let line: Vec<String> = args.iter().map(Token::text).collect();
            let refusal = {
                let mut state = self.state();
                let line = format!("{name} {}", line.join(" "));
                let refused = state
                    .refusals
                    .iter()
                    .position(|(words, _)| line.starts_with(words));
                state.log.push(line);
                refused.and_then(|index| state.refusals.remove(index))
            };
            if let Some((_, answer)) = refusal {
                self.write(format!("{tag} NO {answer}\r\n").as_bytes())
                    .await?;
                continue;
            }
            if name == "IDLE" {
                self.idle(&tag).await?;
                continue;
            }
            let (reply, end) = self.answer(&name, args);
            let changes = self.take_pushes();
            self.write(&reply).await?;
            self.write(changes.as_bytes()).await?;
            self.write(format!("{tag} {end}\r\n").as_bytes()).await?;
            if name == "LOGOUT" {
                return None;
            }
        }
    }

    /// The changes of the selected folder since the last command.
    fn take_pushes(&mut self) -> String {
        let mut lines = String::new();
        while let Ok((folder, line)) = self.pushes.try_recv() {
            if self.selected.as_ref() == Some(&folder) {
                lines.push_str(&line);
            }
        }
        lines
    }

    async fn read_command(&mut self) -> Option<Vec<Token>> {
        let mut tokens = Vec::new();
        loop {
            let mut line = Vec::new();
            if self.reader.read_until(b'\n', &mut line).await.ok()? == 0 {
                return None;
            }
            while matches!(line.last(), Some(b'\r' | b'\n')) {
                line.pop();
            }
            let literal = literal_len(&line);
            if let Some((start, _, _)) = literal {
                line.truncate(start);
            }
            tokenize(&line, &mut tokens);
            let Some((_, len, is_synchronizing)) = literal else {
                return Some(tokens);
            };
            if is_synchronizing {
                self.write(b"+ go on\r\n").await?;
            }
            let mut bytes = vec![0; len];
            self.reader.read_exact(&mut bytes).await.ok()?;
            tokens.push(Token::Text(bytes));
        }
    }

    async fn idle(&mut self, tag: &str) -> Option<()> {
        self.write(b"+ idling\r\n").await?;
        loop {
            let mut line = String::new();
            tokio::select! {
                push = self.pushes.recv() => {
                    let (folder, line) = push.ok()?;
                    if self.selected.as_ref() == Some(&folder) {
                        self.write(line.as_bytes()).await?;
                    }
                }
                read = self.reader.read_line(&mut line) => {
                    if read.ok()? == 0 {
                        return None;
                    }
                    return self.write(format!("{tag} OK done\r\n").as_bytes()).await;
                }
            }
        }
    }

    fn answer(&mut self, name: &str, args: &[Token]) -> (Vec<u8>, String) {
        let ok = |reply: String| (reply.into_bytes(), "OK done".to_string());
        let no = |why: &str| (Vec::new(), format!("NO {why}"));
        let first = args.first().map(Token::text).unwrap_or_default();
        match name {
            "CAPABILITY" => ok(format!("* CAPABILITY {}\r\n", self.capabilities())),
            "LOGIN" | "ENABLE" | "NOOP" => ok(String::new()),
            "LOGOUT" => ok("* BYE\r\n".to_string()),
            "NAMESPACE" => {
                let state = self.state();
                let prefix = state.options.namespace.unwrap_or_default();
                let delimiter = state.options.delimiter;
                ok(format!(
                    "* NAMESPACE ((\"{prefix}\" \"{delimiter}\")) NIL NIL\r\n"
                ))
            }
            "LIST" => {
                let state = self.state();
                let delimiter = state.options.delimiter;
                let lines = state.mailboxes.iter().map(|(name, mailbox)| {
                    let special_use = mailbox.special_use.unwrap_or_default();
                    format!("* LIST ({special_use}) \"{delimiter}\" \"{name}\"\r\n")
                });
                ok(lines.collect())
            }
            "CREATE" => {
                create_mailbox(&mut self.state(), &first, None);
                ok(String::new())
            }
            "STATUS" => {
                let state = self.state();
                let Some(mailbox) = state.mailboxes.get(&first) else {
                    return no("no such folder");
                };
                let is_unseen = |mail: &&StoredMail| !mail.flags.contains("\\Seen");
                let modseq = match state.options.sync {
                    SyncSupport::PlainUids => String::new(),
                    _ => format!(" HIGHESTMODSEQ {}", mailbox.highest_modseq),
                };
                ok(format!(
                    "* STATUS \"{first}\" (MESSAGES {} UIDNEXT {} UIDVALIDITY {} UNSEEN {}{modseq})\r\n",
                    mailbox.mail.len(),
                    mailbox.next_uid,
                    mailbox.uid_validity,
                    mailbox.mail.values().filter(is_unseen).count(),
                ))
            }
            "SELECT" => {
                self.selected = None;
                let reply = {
                    let state = self.state();
                    state
                        .mailboxes
                        .get(&first)
                        .map(|mailbox| select_reply(mailbox, state.options.sync, args))
                };
                let Some(reply) = reply else {
                    return no("no such folder");
                };
                while self.pushes.try_recv().is_ok() {}
                self.selected = Some(first);
                ok(reply)
            }
            "APPEND" => {
                let Some(Token::Text(raw)) = args.last() else {
                    return no("no message");
                };
                let flags = args[1..args.len() - 1]
                    .iter()
                    .filter(|token| matches!(token, Token::Text(_)))
                    .map(Token::text)
                    .collect();
                let mut state = self.state();
                let has_uidplus = state.options.has_uidplus;
                let Some(mailbox) = state.mailboxes.get_mut(&first) else {
                    return no("[TRYCREATE] no such folder");
                };
                let uid = mailbox.append(raw.clone(), flags);
                let code = if has_uidplus {
                    format!("[APPENDUID {} {uid}] ", mailbox.uid_validity)
                } else {
                    String::new()
                };
                (Vec::new(), format!("OK {code}done"))
            }
            "UID FETCH" => self.fetch(&first, &args[1..]),
            "UID SEARCH" => {
                let state = self.state();
                let Some(mailbox) = self
                    .selected
                    .as_ref()
                    .and_then(|name| state.mailboxes.get(name))
                else {
                    return no("nothing selected");
                };
                let uids: Vec<String> = mailbox
                    .mail
                    .iter()
                    .filter(|(uid, mail)| matches_search(**uid, mail, args))
                    .map(|(uid, _)| uid.to_string())
                    .collect();
                ok(format!("* SEARCH {}\r\n", uids.join(" ")))
            }
            "UID STORE" => {
                let mut state = self.state();
                let Some(mailbox) = selected_mut(&self.selected, &mut state) else {
                    return no("nothing selected");
                };
                let is_set = args[1].text().starts_with('+');
                for uid in uids_in(&first, &mailbox.mail) {
                    mailbox.highest_modseq += 1;
                    let modseq = mailbox.highest_modseq;
                    let mail = mailbox.mail.get_mut(&uid).expect("listed uid");
                    mail.modseq = modseq;
                    for flag in args[2..]
                        .iter()
                        .filter(|token| matches!(token, Token::Text(_)))
                    {
                        if is_set {
                            mail.flags.insert(flag.text());
                        } else {
                            mail.flags.remove(&flag.text());
                        }
                    }
                }
                ok(String::new())
            }
            "UID EXPUNGE" | "EXPUNGE" => {
                let mut state = self.state();
                let Some(mailbox) = selected_mut(&self.selected, &mut state) else {
                    return no("nothing selected");
                };
                let set = if name == "EXPUNGE" {
                    "1:*"
                } else {
                    first.as_str()
                };
                for uid in uids_in(set, &mailbox.mail) {
                    if mailbox.mail[&uid].flags.contains("\\Deleted") {
                        mailbox.remove(uid);
                    }
                }
                ok(String::new())
            }
            "UID MOVE" | "UID COPY" => self.copy(&first, &args[1].text(), name == "UID MOVE"),
            other => no(&format!("unknown command {other}")),
        }
    }

    fn copy(&mut self, set: &str, target: &str, is_move: bool) -> (Vec<u8>, String) {
        let mut state = self.state();
        let has_uidplus = state.options.has_uidplus;
        if !state.mailboxes.contains_key(target) {
            return (Vec::new(), "NO [TRYCREATE] no such folder".to_string());
        }
        let Some(source) = selected_mut(&self.selected, &mut state) else {
            return (Vec::new(), "NO nothing selected".to_string());
        };
        let uids = uids_in(set, &source.mail);
        let copied: Vec<StoredMail> = uids.iter().map(|uid| source.mail[uid].clone()).collect();
        if is_move {
            for uid in &uids {
                source.remove(*uid);
            }
        }
        let target = state.mailboxes.get_mut(target).expect("target exists");
        let new_uids: Vec<String> = copied
            .into_iter()
            .map(|mail| target.append(mail.raw, mail.flags).to_string())
            .collect();
        let old_uids: Vec<String> = uids.iter().map(u32::to_string).collect();
        let code = if has_uidplus && !uids.is_empty() {
            format!(
                "[COPYUID {} {} {}] ",
                target.uid_validity,
                old_uids.join(","),
                new_uids.join(",")
            )
        } else {
            String::new()
        };
        (Vec::new(), format!("OK {code}done"))
    }

    fn fetch(&mut self, set: &str, items: &[Token]) -> (Vec<u8>, String) {
        let wanted: Vec<String> = items
            .iter()
            .map(|item| item.text().to_ascii_uppercase())
            .collect();
        let has = |name: &str| wanted.iter().any(|item| item == name);
        let changed_since: u64 = wanted
            .iter()
            .position(|item| item == "CHANGEDSINCE")
            .and_then(|index| wanted.get(index + 1)?.parse().ok())
            .unwrap_or(0);

        let mut state = self.state();
        let sync = state.options.sync;
        let Some(mailbox) = self
            .selected
            .as_ref()
            .and_then(|name| state.mailboxes.get(name))
        else {
            return (Vec::new(), "NO nothing selected".to_string());
        };
        let mut reply = Vec::new();
        let mut bodies = 0;
        let mut headers = 0;
        for uid in uids_in(set, &mailbox.mail) {
            let mail = &mailbox.mail[&uid];
            if mail.modseq <= changed_since {
                continue;
            }
            let flags: Vec<&str> = mail.flags.iter().map(String::as_str).collect();
            let number = mailbox.sequence_number(uid);
            let mut line = format!("* {number} FETCH (UID {uid} FLAGS ({})", flags.join(" "));
            if sync != SyncSupport::PlainUids {
                line.push_str(&format!(" MODSEQ ({})", mail.modseq));
            }
            if has("INTERNALDATE") {
                line.push_str(" INTERNALDATE \"21-Sep-2026 13:33:20 +0000\"");
            }
            if has("RFC822.SIZE") {
                line.push_str(&format!(" RFC822.SIZE {}", mail.raw.len()));
            }
            reply.extend_from_slice(line.as_bytes());
            let content = if has("BODY.PEEK[]") {
                bodies += 1;
                Some(("BODY[]", mail.raw.as_slice()))
            } else if has("BODY.PEEK[HEADER]") {
                headers += 1;
                let end = mail.raw.windows(4).position(|at| at == b"\r\n\r\n");
                let end = end.map_or(mail.raw.len(), |at| at + 4);
                Some(("BODY[HEADER]", &mail.raw[..end]))
            } else {
                None
            };
            if let Some((name, bytes)) = content {
                reply.extend_from_slice(format!(" {name} {{{}}}\r\n", bytes.len()).as_bytes());
                reply.extend_from_slice(bytes);
            }
            reply.extend_from_slice(b")\r\n");
        }
        state.body_fetches += bodies;
        state.header_fetches += headers;
        (reply, "OK done".to_string())
    }
}

fn selected_mut<'a>(selected: &Option<String>, state: &'a mut State) -> Option<&'a mut Mailbox> {
    state.mailboxes.get_mut(selected.as_ref()?)
}

fn select_reply(mailbox: &Mailbox, sync: SyncSupport, args: &[Token]) -> String {
    let mut reply = format!(
        "* {} EXISTS\r\n* OK [UIDVALIDITY {}] ok\r\n* OK [UIDNEXT {}] ok\r\n",
        mailbox.mail.len(),
        mailbox.uid_validity,
        mailbox.next_uid
    );
    if sync != SyncSupport::PlainUids {
        reply.push_str(&format!(
            "* OK [HIGHESTMODSEQ {}] ok\r\n",
            mailbox.highest_modseq
        ));
    }
    let numbers: Vec<u64> = args
        .iter()
        .filter_map(|arg| arg.text().parse().ok())
        .collect();
    let is_qresync = args.iter().any(|arg| arg.text() == "QRESYNC");
    if let (true, [uid_validity, modseq]) = (is_qresync, numbers.as_slice())
        && *uid_validity == u64::from(mailbox.uid_validity)
    {
        let vanished: Vec<String> = mailbox
            .vanished
            .iter()
            .filter(|(at, _)| at > modseq)
            .map(|(_, uid)| uid.to_string())
            .collect();
        if !vanished.is_empty() {
            reply.push_str(&format!("* VANISHED (EARLIER) {}\r\n", vanished.join(",")));
        }
    }
    reply
}

fn uids_in(set: &str, mail: &BTreeMap<u32, StoredMail>) -> Vec<u32> {
    let highest = mail.keys().next_back().copied().unwrap_or(0);
    let bound = |text: &str| match text {
        "*" => highest,
        number => number.parse().expect("a UID"),
    };
    let mut uids = BTreeSet::new();
    for part in set.split(',') {
        let (from, to) = part.split_once(':').unwrap_or((part, part));
        let (from, to) = (bound(from), bound(to));
        uids.extend(mail.range(from.min(to)..=from.max(to)).map(|(uid, _)| *uid));
    }
    uids.into_iter().collect()
}

fn matches_search(uid: u32, mail: &StoredMail, criteria: &[Token]) -> bool {
    let raw = String::from_utf8_lossy(&mail.raw).to_lowercase();
    let header = |name: &str| {
        let prefix = format!("{}:", name.to_lowercase());
        raw.lines()
            .take_while(|line| !line.is_empty())
            .find(|line| line.starts_with(&prefix))
            .unwrap_or_default()
            .to_string()
    };
    let mut words = criteria.iter().map(Token::text);
    while let Some(key) = words.next() {
        let mut next = || words.next().unwrap_or_default().to_lowercase();
        let is_match = match key.to_ascii_uppercase().as_str() {
            "CHARSET" => {
                next();
                true
            }
            "ALL" => true,
            "UNDELETED" => !mail.flags.contains("\\Deleted"),
            "SEEN" => mail.flags.contains("\\Seen"),
            "UNSEEN" => !mail.flags.contains("\\Seen"),
            "FLAGGED" => mail.flags.contains("\\Flagged"),
            "UID" => {
                let set = next();
                let (from, to) = set.split_once(':').unwrap_or((&set, &set));
                (from.parse().unwrap_or(0)..=to.parse().unwrap_or(u32::MAX)).contains(&uid)
            }
            "HEADER" => {
                let name = next();
                let value = next();
                header(&name).contains(&value)
            }
            "FROM" => header("from").contains(&next()),
            "TO" => header("to").contains(&next()),
            "TEXT" => raw.contains(&next()),
            other => panic!("the loopback server does not know SEARCH {other}"),
        };
        if !is_match {
            return false;
        }
    }
    true
}

/// Finds a literal at the end of a line: where it starts, its size, and whether the client waits.
fn literal_len(line: &[u8]) -> Option<(usize, usize, bool)> {
    let inner = line.strip_suffix(b"}")?;
    let start = inner.iter().rposition(|byte| *byte == b'{')?;
    let size = std::str::from_utf8(&inner[start + 1..]).ok()?;
    let digits = size.trim_end_matches('+');
    Some((start, digits.parse().ok()?, digits.len() == size.len()))
}

fn tokenize(line: &[u8], tokens: &mut Vec<Token>) {
    let mut rest = line;
    while let Some((&byte, tail)) = rest.split_first() {
        match byte {
            b' ' => rest = tail,
            b'(' => {
                tokens.push(Token::Open);
                rest = tail;
            }
            b')' => {
                tokens.push(Token::Close);
                rest = tail;
            }
            b'"' => {
                let mut text = Vec::new();
                let mut bytes = tail.iter();
                while let Some(&byte) = bytes.next() {
                    match byte {
                        b'"' => break,
                        b'\\' => text.extend(bytes.next()),
                        _ => text.push(byte),
                    }
                }
                tokens.push(Token::Text(text));
                rest = bytes.as_slice();
            }
            _ => {
                let end = rest
                    .iter()
                    .position(|byte| matches!(byte, b' ' | b'(' | b')'))
                    .unwrap_or(rest.len());
                tokens.push(Token::Text(rest[..end].to_vec()));
                rest = &rest[end..];
            }
        }
    }
}

fn accept_outgoing(shared: &Arc<Shared>, raw: Vec<u8>) {
    let mut state = shared.state.lock().expect("server state");
    state.outgoing.push(raw.clone());
    let Some(delay) = state.options.saves_sent_after else {
        return;
    };
    drop(state);
    let shared = Arc::clone(shared);
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        let mut state = shared.state.lock().expect("server state");
        let sent = state.mailboxes.get_mut("Sent").expect("Sent exists");
        sent.append(raw, BTreeSet::from(["\\Seen".to_string()]));
    });
}

async fn serve_smtp(tls: TlsStream<TcpStream>, shared: Arc<Shared>) -> Option<()> {
    let (reader, mut writer) = tokio::io::split(tls);
    let mut reader = BufReader::new(reader);
    writer.write_all(b"220 ready\r\n").await.ok()?;
    let mut message: Option<Vec<u8>> = None;
    loop {
        writer.flush().await.ok()?;
        let mut line = Vec::new();
        if reader.read_until(b'\n', &mut line).await.ok()? == 0 {
            return None;
        }
        if let Some(mut raw) = message.take() {
            if line == b".\r\n" {
                accept_outgoing(&shared, raw);
                writer.write_all(b"250 queued\r\n").await.ok()?;
            } else {
                raw.extend_from_slice(&line);
                message = Some(raw);
            }
            continue;
        }
        let command = String::from_utf8_lossy(&line).to_ascii_uppercase();
        let reply: &[u8] = if command.starts_with("EHLO") {
            b"250-localhost\r\n250-AUTH PLAIN LOGIN\r\n250 8BITMIME\r\n"
        } else if command.starts_with("AUTH") {
            b"235 welcome\r\n"
        } else if command.starts_with("DATA") {
            message = Some(Vec::new());
            b"354 go on\r\n"
        } else if command.starts_with("QUIT") {
            b"221 bye\r\n"
        } else {
            b"250 ok\r\n"
        };
        writer.write_all(reply).await.ok()?;
    }
}

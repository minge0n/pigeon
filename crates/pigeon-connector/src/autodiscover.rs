use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use async_trait::async_trait;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::timeout;

pub const DEFAULT_AUTODISCOVER_TIMEOUT: Duration = Duration::from_millis(2500);
const MIN_PER_SERVER_TIMEOUT: Duration = Duration::from_millis(250);

const DNS_TYPE_MX: u16 = 15;
const DNS_TYPE_TXT: u16 = 16;
const DNS_TYPE_SRV: u16 = 33;
const DNS_CLASS_IN: u16 = 1;
const MAX_DNS_POINTER_HOPS: usize = 16;
const MAX_UDP_PACKET_BYTES: usize = 4096;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DnsError {
    #[error("invalid domain name: {0}")]
    InvalidDomain(String),

    #[error("no system DNS nameservers configured")]
    NoNameservers,

    #[error("DNS lookup timed out")]
    TimedOut,

    #[error("DNS transport error: {0}")]
    Io(String),

    #[error("malformed DNS response: {0}")]
    Protocol(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MxRecord {
    pub preference: u16,
    pub exchange: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrvRecord {
    pub priority: u16,
    pub weight: u16,
    pub port: u16,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectedProvider {
    GoogleWorkspace,
    ICloudCustomDomain,
    Fastmail,
    Zoho,
    Migadu,
    Purelymail,
    Microsoft365,
    NaverWorks,
    Naver,
    Kakao,
    ProtonMail,
    DiscoveredServers {
        imap_host: String,
        imap_port: u16,
        smtp_host: String,
        smtp_port: u16,
        caldav_url: Option<String>,
    },
}

#[async_trait]
pub trait DnsResolver: Send + Sync {
    async fn lookup_mx(&self, domain: &str) -> Result<Vec<MxRecord>, DnsError>;
    async fn lookup_txt(&self, domain: &str) -> Result<Vec<String>, DnsError>;
    async fn lookup_srv(&self, name: &str) -> Result<Vec<SrvRecord>, DnsError>;
}

pub async fn autodiscover_domain(
    domain: &str,
    lookup_timeout: Duration,
) -> Result<Option<DetectedProvider>, DnsError> {
    let resolver = SystemDnsResolver::from_system().with_total_timeout(lookup_timeout);
    autodiscover_domain_with_resolver(domain, &resolver, lookup_timeout).await
}

pub async fn autodiscover_domain_with_resolver(
    domain: &str,
    resolver: &dyn DnsResolver,
    lookup_timeout: Duration,
) -> Result<Option<DetectedProvider>, DnsError> {
    let normalized = normalize_query_domain(domain)?;
    timeout(lookup_timeout, detect_domain(&normalized, resolver))
        .await
        .unwrap_or(Err(DnsError::TimedOut))
}

async fn detect_domain(
    domain: &str,
    resolver: &dyn DnsResolver,
) -> Result<Option<DetectedProvider>, DnsError> {
    let mut mx_records = resolver.lookup_mx(domain).await.unwrap_or_default();
    mx_records.sort_by_key(|record| record.preference);
    for record in &mx_records {
        if let Some(provider) = match_provider_host(&record.exchange) {
            return Ok(Some(provider));
        }
    }

    let imaps_name = format!("_imaps._tcp.{domain}");
    let submissions_name = format!("_submissions._tcp.{domain}");
    let submission_name = format!("_submission._tcp.{domain}");
    let caldavs_name = format!("_caldavs._tcp.{domain}");
    let (txt_res, imaps_res, submissions_res, submission_res, caldavs_res) = tokio::join!(
        resolver.lookup_txt(domain),
        resolver.lookup_srv(&imaps_name),
        resolver.lookup_srv(&submissions_name),
        resolver.lookup_srv(&submission_name),
        resolver.lookup_srv(&caldavs_name),
    );

    if let Ok(txt_records) = txt_res {
        for record in &txt_records {
            if let Some(provider) = match_spf_provider(record) {
                return Ok(Some(provider));
            }
        }
    }

    let imap_srv = imaps_res.ok().and_then(pick_safe_srv);
    let smtp_srv = submissions_res
        .ok()
        .and_then(pick_safe_srv)
        .or_else(|| submission_res.ok().and_then(pick_safe_srv));

    if let (Some(imap), Some(smtp)) = (imap_srv, smtp_srv) {
        let caldav_url = caldavs_res.ok().and_then(pick_safe_srv).map(|srv| {
            if srv.port == 443 {
                format!("https://{}", srv.target)
            } else {
                format!("https://{}:{}", srv.target, srv.port)
            }
        });
        return Ok(Some(DetectedProvider::DiscoveredServers {
            imap_host: imap.target,
            imap_port: imap.port,
            smtp_host: smtp.target,
            smtp_port: smtp.port,
            caldav_url,
        }));
    }

    Ok(None)
}

fn normalize_query_domain(raw: &str) -> Result<String, DnsError> {
    let trimmed = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if !is_safe_discovered_hostname(&trimmed) {
        return Err(DnsError::InvalidDomain(raw.to_string()));
    }
    Ok(trimmed)
}

pub fn is_safe_discovered_hostname(raw: &str) -> bool {
    let host = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host.starts_with('[') || host.ends_with(']') || host.parse::<IpAddr>().is_ok() {
        return false;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    if labels.iter().any(|label| !is_valid_dns_label(label)) {
        return false;
    }
    let last = labels[labels.len() - 1];
    if last.chars().all(|ch| ch.is_ascii_digit()) {
        return false;
    }
    if matches!(last, "localhost" | "local" | "internal")
        || host.ends_with(".home.arpa")
        || host == "home.arpa"
    {
        return false;
    }
    true
}

fn is_valid_dns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn pick_safe_srv(mut records: Vec<SrvRecord>) -> Option<SrvRecord> {
    records.sort_by(|a, b| a.priority.cmp(&b.priority).then(b.weight.cmp(&a.weight)));
    records.into_iter().find_map(|mut record| {
        if record.port == 0 {
            return None;
        }
        let cleaned = record
            .target
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if !is_safe_discovered_hostname(&cleaned) {
            return None;
        }
        record.target = cleaned;
        Some(record)
    })
}

fn host_matches_suffix(host: &str, suffix: &str) -> bool {
    host == suffix
        || host
            .strip_suffix(suffix)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

pub fn match_provider_host(raw_host: &str) -> Option<DetectedProvider> {
    let host = raw_host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    if host_matches_suffix(&host, "google.com") || host_matches_suffix(&host, "googlemail.com") {
        return Some(DetectedProvider::GoogleWorkspace);
    }
    if host_matches_suffix(&host, "icloud.com") {
        return Some(DetectedProvider::ICloudCustomDomain);
    }
    if host_matches_suffix(&host, "messagingengine.com") {
        return Some(DetectedProvider::Fastmail);
    }
    if host_matches_suffix(&host, "zoho.com")
        || host_matches_suffix(&host, "zoho.eu")
        || host_matches_suffix(&host, "zoho.in")
        || host_matches_suffix(&host, "zohomail.com")
    {
        return Some(DetectedProvider::Zoho);
    }
    if host_matches_suffix(&host, "migadu.com") {
        return Some(DetectedProvider::Migadu);
    }
    if host_matches_suffix(&host, "purelymail.com") {
        return Some(DetectedProvider::Purelymail);
    }
    if host_matches_suffix(&host, "mail.protection.outlook.com") {
        return Some(DetectedProvider::Microsoft365);
    }
    if host_matches_suffix(&host, "worksmobile.com") {
        return Some(DetectedProvider::NaverWorks);
    }
    if host_matches_suffix(&host, "naver.com") {
        return Some(DetectedProvider::Naver);
    }
    if host_matches_suffix(&host, "daum.net") || host_matches_suffix(&host, "kakao.com") {
        return Some(DetectedProvider::Kakao);
    }
    if host_matches_suffix(&host, "protonmail.ch") {
        return Some(DetectedProvider::ProtonMail);
    }
    None
}

fn match_spf_provider(txt: &str) -> Option<DetectedProvider> {
    let trimmed = txt.trim();
    if !trimmed.to_ascii_lowercase().starts_with("v=spf1") {
        return None;
    }
    for token in trimmed.split_whitespace().skip(1) {
        let lower = token.to_ascii_lowercase();
        let target = lower
            .strip_prefix("include:")
            .or_else(|| lower.strip_prefix("redirect="));
        if let Some(host) = target {
            if host_matches_suffix(host, "protection.outlook.com") {
                return Some(DetectedProvider::Microsoft365);
            }
            if let Some(provider) = match_provider_host(host) {
                return Some(provider);
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct SystemDnsResolver {
    nameservers: Vec<SocketAddr>,
    per_server_timeout: Duration,
}

impl SystemDnsResolver {
    pub fn from_system() -> Self {
        let nameservers = load_system_nameservers();
        let per_server_timeout = split_budget(DEFAULT_AUTODISCOVER_TIMEOUT, nameservers.len());
        Self {
            nameservers,
            per_server_timeout,
        }
    }

    pub fn with_nameservers(nameservers: Vec<SocketAddr>) -> Self {
        let per_server_timeout = split_budget(DEFAULT_AUTODISCOVER_TIMEOUT, nameservers.len());
        Self {
            nameservers,
            per_server_timeout,
        }
    }

    pub fn with_total_timeout(mut self, total_timeout: Duration) -> Self {
        self.per_server_timeout = split_budget(total_timeout, self.nameservers.len());
        self
    }

    pub fn with_per_server_timeout(mut self, per_server_timeout: Duration) -> Self {
        self.per_server_timeout = per_server_timeout;
        self
    }

    async fn query_raw(&self, qname: &str, qtype: u16) -> Result<Vec<u8>, DnsError> {
        if self.nameservers.is_empty() {
            return Err(DnsError::NoNameservers);
        }

        let mut last_err = DnsError::NoNameservers;
        for &server in &self.nameservers {
            let tx_id = random_dns_tx_id()?;
            let packet = encode_dns_query(tx_id, qname, qtype)?;
            match timeout(
                self.per_server_timeout,
                exchange_udp_or_tcp(server, &packet, tx_id),
            )
            .await
            {
                Ok(Ok(response)) => return Ok(response),
                Ok(Err(err)) => last_err = err,
                Err(_) => last_err = DnsError::TimedOut,
            }
        }
        Err(last_err)
    }
}

fn split_budget(total_timeout: Duration, server_count: usize) -> Duration {
    if server_count <= 1 {
        return total_timeout;
    }
    let slice = total_timeout / u32::try_from(server_count).unwrap_or(u32::MAX);
    slice.max(MIN_PER_SERVER_TIMEOUT.min(total_timeout))
}

fn random_dns_tx_id() -> Result<u16, DnsError> {
    let mut bytes = [0u8; 2];
    aws_lc_rs::rand::fill(&mut bytes)
        .map_err(|_| DnsError::Io("system random generator failed for DNS query".to_string()))?;
    Ok(u16::from_be_bytes(bytes))
}

#[async_trait]
impl DnsResolver for SystemDnsResolver {
    async fn lookup_mx(&self, domain: &str) -> Result<Vec<MxRecord>, DnsError> {
        let response = self.query_raw(domain, DNS_TYPE_MX).await?;
        parse_mx_response(&response)
    }

    async fn lookup_txt(&self, domain: &str) -> Result<Vec<String>, DnsError> {
        let response = self.query_raw(domain, DNS_TYPE_TXT).await?;
        parse_txt_response(&response)
    }

    async fn lookup_srv(&self, name: &str) -> Result<Vec<SrvRecord>, DnsError> {
        let response = self.query_raw(name, DNS_TYPE_SRV).await?;
        parse_srv_response(&response)
    }
}

fn fallback_nameservers() -> Vec<SocketAddr> {
    vec![
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 53),
    ]
}

fn resolve_nameservers_or_fallback(discovered: Vec<SocketAddr>) -> Vec<SocketAddr> {
    if discovered.is_empty() {
        fallback_nameservers()
    } else {
        discovered
    }
}

fn push_unique_nameserver(servers: &mut Vec<SocketAddr>, ip: IpAddr) {
    let addr = SocketAddr::new(ip, 53);
    if !servers.contains(&addr) {
        servers.push(addr);
    }
}

#[cfg(any(target_os = "windows", test))]
fn parse_dns_ip_candidate(raw: &str) -> Option<IpAddr> {
    let candidate = raw.split('%').next()?.trim();
    candidate.parse::<IpAddr>().ok()
}

#[cfg(any(target_os = "windows", test))]
fn is_usable_dns_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !v4.is_unspecified(),
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            let is_link_local = (first & 0xffc0) == 0xfe80;
            let is_site_local = (first & 0xffc0) == 0xfec0;
            !v6.is_unspecified() && !is_link_local && !is_site_local
        }
    }
}

#[cfg(any(target_os = "windows", test))]
fn parse_windows_ipconfig_dns_servers(output: &str) -> Vec<SocketAddr> {
    let mut servers = Vec::new();
    let mut in_dns_section = false;

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_dns_section = false;
            continue;
        }

        if let Some((label, value)) = line.split_once(':') {
            let label_lower = label.to_ascii_lowercase();
            let is_dns_header = label_lower.contains("dns") && label.contains('.');
            if is_dns_header {
                if let Some(ip) = parse_dns_ip_candidate(value.trim()) {
                    if is_usable_dns_ip(ip) {
                        push_unique_nameserver(&mut servers, ip);
                    }
                    in_dns_section = true;
                } else {
                    in_dns_section = false;
                }
                continue;
            }
            if !in_dns_section {
                continue;
            }
        }

        if in_dns_section {
            if let Some(ip) = parse_dns_ip_candidate(trimmed) {
                if is_usable_dns_ip(ip) {
                    push_unique_nameserver(&mut servers, ip);
                }
            } else {
                in_dns_section = false;
            }
        }
    }

    servers
}

#[cfg(target_os = "windows")]
fn load_windows_nameservers() -> Vec<SocketAddr> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let system_root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("SYSTEMROOT"))
        .filter(|val| !val.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
    let ipconfig = system_root.join("System32").join("ipconfig.exe");
    let Ok(output) = Command::new(ipconfig)
        .arg("/all")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_windows_ipconfig_dns_servers(&String::from_utf8_lossy(&output.stdout))
}

fn load_system_nameservers() -> Vec<SocketAddr> {
    #[cfg(target_os = "windows")]
    let discovered = load_windows_nameservers();
    #[cfg(not(target_os = "windows"))]
    let discovered = std::fs::read_to_string("/etc/resolv.conf")
        .map(|contents| parse_resolv_conf(&contents))
        .unwrap_or_default();

    resolve_nameservers_or_fallback(discovered)
}

pub fn parse_resolv_conf(contents: &str) -> Vec<SocketAddr> {
    let mut servers = Vec::new();
    for line in contents.lines() {
        let stripped = line.split(['#', ';']).next().unwrap_or("").trim();
        let mut parts = stripped.split_whitespace();
        if parts.next() == Some("nameserver")
            && let Some(raw_ip) = parts.next()
            && let Ok(ip) = raw_ip.parse::<IpAddr>()
        {
            push_unique_nameserver(&mut servers, ip);
        }
    }
    servers
}

async fn exchange_udp_or_tcp(
    server: SocketAddr,
    packet: &[u8],
    expected_tx_id: u16,
) -> Result<Vec<u8>, DnsError> {
    let bind_addr: SocketAddr = if server.is_ipv6() {
        SocketAddr::from(([0u16; 8], 0))
    } else {
        SocketAddr::from(([0u8; 4], 0))
    };
    let socket = UdpSocket::bind(bind_addr)
        .await
        .map_err(|err| DnsError::Io(err.to_string()))?;
    socket
        .connect(server)
        .await
        .map_err(|err| DnsError::Io(err.to_string()))?;
    socket
        .send(packet)
        .await
        .map_err(|err| DnsError::Io(err.to_string()))?;

    let mut buf = vec![0u8; MAX_UDP_PACKET_BYTES];
    let len = socket
        .recv(&mut buf)
        .await
        .map_err(|err| DnsError::Io(err.to_string()))?;
    buf.truncate(len);

    validate_header(&buf, expected_tx_id)?;
    let is_truncated = (buf[2] & 0x02) != 0;
    if is_truncated {
        return exchange_tcp(server, packet, expected_tx_id).await;
    }
    Ok(buf)
}

async fn exchange_tcp(
    server: SocketAddr,
    packet: &[u8],
    expected_tx_id: u16,
) -> Result<Vec<u8>, DnsError> {
    let mut stream = TcpStream::connect(server)
        .await
        .map_err(|err| DnsError::Io(err.to_string()))?;
    let packet_len = u16::try_from(packet.len())
        .map_err(|_| DnsError::Protocol("DNS query exceeds 65535 bytes".to_string()))?;
    stream
        .write_all(&packet_len.to_be_bytes())
        .await
        .map_err(|err| DnsError::Io(err.to_string()))?;
    stream
        .write_all(packet)
        .await
        .map_err(|err| DnsError::Io(err.to_string()))?;

    let mut len_buf = [0u8; 2];
    stream
        .read_exact(&mut len_buf)
        .await
        .map_err(|err| DnsError::Io(err.to_string()))?;
    let resp_len = usize::from(u16::from_be_bytes(len_buf));
    let mut resp = vec![0u8; resp_len];
    stream
        .read_exact(&mut resp)
        .await
        .map_err(|err| DnsError::Io(err.to_string()))?;
    validate_header(&resp, expected_tx_id)?;
    Ok(resp)
}

fn validate_header(packet: &[u8], expected_tx_id: u16) -> Result<(), DnsError> {
    if packet.len() < 12 {
        return Err(DnsError::Protocol(
            "DNS packet shorter than 12 bytes".to_string(),
        ));
    }
    let tx_id = u16::from_be_bytes([packet[0], packet[1]]);
    if tx_id != expected_tx_id {
        return Err(DnsError::Protocol(
            "DNS transaction ID mismatch".to_string(),
        ));
    }
    let is_response = (packet[2] & 0x80) != 0;
    if !is_response {
        return Err(DnsError::Protocol(
            "DNS packet is not a response".to_string(),
        ));
    }
    Ok(())
}

pub fn encode_dns_query(tx_id: u16, qname: &str, qtype: u16) -> Result<Vec<u8>, DnsError> {
    let trimmed = qname.trim().trim_end_matches('.');
    if trimmed.is_empty() || trimmed.len() > 253 {
        return Err(DnsError::InvalidDomain(qname.to_string()));
    }
    let mut buf = Vec::with_capacity(12 + trimmed.len() + 6);
    buf.extend_from_slice(&tx_id.to_be_bytes());
    buf.extend_from_slice(&0x0100u16.to_be_bytes());
    buf.extend_from_slice(&1u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());

    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(DnsError::InvalidDomain(qname.to_string()));
        }
        buf.push(label.len() as u8);
        buf.extend_from_slice(label.as_bytes());
    }
    buf.push(0);
    buf.extend_from_slice(&qtype.to_be_bytes());
    buf.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    Ok(buf)
}

struct RawAnswer<'a> {
    rtype: u16,
    rdata: &'a [u8],
    rdata_offset: usize,
}

fn parse_answers(packet: &[u8]) -> Result<Vec<RawAnswer<'_>>, DnsError> {
    if packet.len() < 12 {
        return Err(DnsError::Protocol(
            "DNS packet shorter than header".to_string(),
        ));
    }
    let rcode = packet[3] & 0x0F;
    if rcode != 0 {
        return Ok(Vec::new());
    }
    let qdcount = u16::from_be_bytes([packet[4], packet[5]]);
    let ancount = u16::from_be_bytes([packet[6], packet[7]]);

    let mut offset = 12usize;
    for _ in 0..qdcount {
        (_, offset) = read_dns_name(packet, offset)?;
        offset = offset
            .checked_add(4)
            .filter(|&end| end <= packet.len())
            .ok_or_else(|| DnsError::Protocol("truncated DNS question".to_string()))?;
    }

    let mut answers = Vec::with_capacity(usize::from(ancount));
    for _ in 0..ancount {
        (_, offset) = read_dns_name(packet, offset)?;
        let header_end = offset
            .checked_add(10)
            .filter(|&end| end <= packet.len())
            .ok_or_else(|| DnsError::Protocol("truncated DNS answer header".to_string()))?;
        let rtype = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
        let rdlength = usize::from(u16::from_be_bytes([packet[offset + 8], packet[offset + 9]]));
        let rdata_offset = header_end;
        let rdata_end = rdata_offset
            .checked_add(rdlength)
            .filter(|&end| end <= packet.len())
            .ok_or_else(|| DnsError::Protocol("truncated DNS answer rdata".to_string()))?;
        answers.push(RawAnswer {
            rtype,
            rdata: &packet[rdata_offset..rdata_end],
            rdata_offset,
        });
        offset = rdata_end;
    }
    Ok(answers)
}

fn read_dns_name(packet: &[u8], start: usize) -> Result<(String, usize), DnsError> {
    let mut labels = Vec::new();
    let mut offset = start;
    let mut next_offset_after_name = None;
    let mut hops = 0usize;

    loop {
        let &len = packet
            .get(offset)
            .ok_or_else(|| DnsError::Protocol("unexpected end of DNS name".to_string()))?;
        if len == 0 {
            let final_offset = next_offset_after_name.unwrap_or(offset + 1);
            return Ok((labels.join("."), final_offset));
        }
        if (len & 0xC0) == 0xC0 {
            let &second = packet.get(offset + 1).ok_or_else(|| {
                DnsError::Protocol("truncated DNS compression pointer".to_string())
            })?;
            let pointer = usize::from(u16::from_be_bytes([len & 0x3F, second]));
            if pointer >= packet.len() {
                return Err(DnsError::Protocol(
                    "DNS compression pointer out of bounds".to_string(),
                ));
            }
            if next_offset_after_name.is_none() {
                next_offset_after_name = Some(offset + 2);
            }
            hops += 1;
            if hops > MAX_DNS_POINTER_HOPS {
                return Err(DnsError::Protocol(
                    "DNS compression pointer loop".to_string(),
                ));
            }
            offset = pointer;
            continue;
        }
        if (len & 0xC0) != 0 {
            return Err(DnsError::Protocol("unsupported DNS label type".to_string()));
        }
        let label_len = usize::from(len);
        let label_start = offset + 1;
        let label_end = label_start
            .checked_add(label_len)
            .filter(|&end| end <= packet.len())
            .ok_or_else(|| DnsError::Protocol("truncated DNS label".to_string()))?;
        let label = std::str::from_utf8(&packet[label_start..label_end])
            .map_err(|_| DnsError::Protocol("non-UTF-8 DNS label".to_string()))?;
        labels.push(label.to_ascii_lowercase());
        offset = label_end;
    }
}

pub fn parse_mx_response(packet: &[u8]) -> Result<Vec<MxRecord>, DnsError> {
    let mut records = Vec::new();
    for answer in parse_answers(packet)? {
        if answer.rtype != DNS_TYPE_MX || answer.rdata.len() < 3 {
            continue;
        }
        let preference = u16::from_be_bytes([answer.rdata[0], answer.rdata[1]]);
        let (exchange, _) = read_dns_name(packet, answer.rdata_offset + 2)?;
        if !exchange.is_empty() {
            records.push(MxRecord {
                preference,
                exchange,
            });
        }
    }
    Ok(records)
}

pub fn parse_txt_response(packet: &[u8]) -> Result<Vec<String>, DnsError> {
    let mut records = Vec::new();
    for answer in parse_answers(packet)? {
        if answer.rtype != DNS_TYPE_TXT {
            continue;
        }
        let mut cursor = 0usize;
        let mut joined = String::new();
        while cursor < answer.rdata.len() {
            let chunk_len = usize::from(answer.rdata[cursor]);
            let start = cursor + 1;
            let end = start
                .checked_add(chunk_len)
                .filter(|&e| e <= answer.rdata.len())
                .ok_or_else(|| DnsError::Protocol("truncated TXT record string".to_string()))?;
            joined.push_str(&String::from_utf8_lossy(&answer.rdata[start..end]));
            cursor = end;
        }
        if !joined.is_empty() {
            records.push(joined);
        }
    }
    Ok(records)
}

pub fn parse_srv_response(packet: &[u8]) -> Result<Vec<SrvRecord>, DnsError> {
    let mut records = Vec::new();
    for answer in parse_answers(packet)? {
        if answer.rtype != DNS_TYPE_SRV || answer.rdata.len() < 7 {
            continue;
        }
        let priority = u16::from_be_bytes([answer.rdata[0], answer.rdata[1]]);
        let weight = u16::from_be_bytes([answer.rdata[2], answer.rdata[3]]);
        let port = u16::from_be_bytes([answer.rdata[4], answer.rdata[5]]);
        let (target, _) = read_dns_name(packet, answer.rdata_offset + 6)?;
        records.push(SrvRecord {
            priority,
            weight,
            port,
            target,
        });
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_system_nameservers_fall_back_to_public_resolvers() {
        let fallback = resolve_nameservers_or_fallback(Vec::new());
        assert_eq!(
            fallback,
            vec![
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 53),
            ]
        );

        let configured = vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9)), 53)];
        assert_eq!(
            resolve_nameservers_or_fallback(configured.clone()),
            configured
        );
    }

    #[test]
    fn parses_windows_ipconfig_dns_servers_and_skips_placeholders() {
        let sample = "\
Ethernet adapter Ethernet:

   Connection-specific DNS Suffix  . : corp.example
   IPv4 Address. . . . . . . . . . . : 192.168.1.50
   DNS Servers . . . . . . . . . . . : fec0:0:0:ffff::1%1
                                       192.168.1.1
                                       2001:4860:4860::8888
                                       fe80::1%12
   NetBIOS over Tcpip. . . . . . . . : Enabled

무선 LAN 어댑터 Wi-Fi:

   DNS 서버 . . . . . . . . . . . . : 168.126.63.1
                                      192.168.1.1
";
        let servers = parse_windows_ipconfig_dns_servers(sample);
        assert_eq!(
            servers,
            vec![
                "192.168.1.1:53".parse().expect("ipv4"),
                "[2001:4860:4860::8888]:53".parse().expect("ipv6"),
                "168.126.63.1:53".parse().expect("kor dns"),
            ]
        );
    }
}

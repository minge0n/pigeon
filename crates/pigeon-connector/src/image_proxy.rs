use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::{Host, Url};

pub const DEFAULT_MAX_IMAGE_BYTES: usize = 15 * 1024 * 1024;
pub const DEFAULT_MEMORY_CACHE_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_GENERIC_USER_AGENT: &str = "Mozilla/5.0";

#[derive(Debug, Clone)]
pub struct ImageProxyConfig {
    pub max_bytes: usize,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub max_redirects: usize,
    pub user_agent: String,
    pub allow_insecure_localhost: bool,
    pub memory_cache_max_bytes: usize,
    pub disk_cache_dir: Option<PathBuf>,
}

impl Default for ImageProxyConfig {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_IMAGE_BYTES,
            connect_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(15),
            max_redirects: 5,
            user_agent: DEFAULT_GENERIC_USER_AGENT.to_string(),
            allow_insecure_localhost: false,
            memory_cache_max_bytes: DEFAULT_MEMORY_CACHE_BYTES,
            disk_cache_dir: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedImage {
    pub bytes: Vec<u8>,
    pub content_type: String,
    pub sha256_hex: String,
    pub from_cache: bool,
}

#[derive(Debug, Error)]
pub enum ImageProxyError {
    #[error("invalid image URL: {0}")]
    InvalidUrl(String),
    #[error("disallowed URL scheme or insecure host: {0}")]
    InsecureScheme(String),
    #[error("redirect blocked: {0}")]
    RedirectBlocked(String),
    #[error("remote image server returned HTTP {0}")]
    HttpStatus(u16),
    #[error("image transport error: {0}")]
    Transport(String),
    #[error("disallowed Content-Type (expected image/*): {0}")]
    DisallowedContentType(String),
    #[error("image payload failed magic-byte validation: {0}")]
    InvalidMagicBytes(String),
    #[error("SVG payload rejected due to active/scripted content: {0}")]
    UnsafeSvg(String),
    #[error("image exceeded maximum allowed size ({actual} > {limit} bytes)")]
    TooLarge { actual: usize, limit: usize },
    #[error("image cache I/O error: {0}")]
    CacheIo(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiskCacheIndexEntry {
    content_type: String,
    sha256_hex: String,
}

#[derive(Debug, Default)]
struct MemoryCache {
    entries: HashMap<String, CachedImage>,
    order: VecDeque<String>,
    total_bytes: usize,
}

impl MemoryCache {
    fn get(&self, url_key: &str) -> Option<CachedImage> {
        self.entries.get(url_key).map(|entry| CachedImage {
            bytes: entry.bytes.clone(),
            content_type: entry.content_type.clone(),
            sha256_hex: entry.sha256_hex.clone(),
            from_cache: true,
        })
    }

    fn insert(&mut self, url_key: String, entry: CachedImage, max_bytes: usize) {
        if max_bytes == 0 || entry.bytes.len() > max_bytes {
            return;
        }
        if let Some(prev) = self.entries.remove(&url_key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes.len());
            self.order.retain(|k| k != &url_key);
        }

        while self.total_bytes.saturating_add(entry.bytes.len()) > max_bytes {
            let Some(oldest_key) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes.len());
            }
        }

        self.total_bytes = self.total_bytes.saturating_add(entry.bytes.len());
        self.order.push_back(url_key.clone());
        self.entries.insert(url_key, entry);
    }
}

struct ImageProxyInner {
    config: ImageProxyConfig,
    client: reqwest::Client,
    memory_cache: RwLock<MemoryCache>,
}

#[derive(Clone)]
pub struct RemoteImageProxy {
    inner: Arc<ImageProxyInner>,
}

impl RemoteImageProxy {
    pub fn new(config: ImageProxyConfig) -> Result<Self, ImageProxyError> {
        let max_redirects = config.max_redirects;
        let allow_insecure_localhost = config.allow_insecure_localhost;

        let mut default_headers = HeaderMap::new();
        let ua_value = HeaderValue::from_str(&config.user_agent)
            .map_err(|err| ImageProxyError::Transport(err.to_string()))?;
        default_headers.insert(USER_AGENT, ua_value);
        default_headers.insert(
            ACCEPT,
            HeaderValue::from_static(
                "image/avif,image/webp,image/png,image/jpeg,image/gif,*/*;q=0.1",
            ),
        );

        let redirect_policy = Policy::custom(move |attempt| {
            if attempt.previous().len() > max_redirects {
                return attempt.error(ImageProxyError::RedirectBlocked(format!(
                    "exceeded redirect limit of {max_redirects}"
                )));
            }
            if let Err(err) = validate_target_url(attempt.url(), allow_insecure_localhost) {
                return attempt.error(err);
            }
            attempt.follow()
        });

        let mut builder = reqwest::Client::builder()
            .default_headers(default_headers)
            .referer(false)
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout)
            .redirect(redirect_policy);
        if !allow_insecure_localhost {
            builder = builder.dns_resolver(Arc::new(SsrfSafeDnsResolver));
        }
        let client = builder
            .build()
            .map_err(|err| ImageProxyError::Transport(err.to_string()))?;

        if let Some(dir) = &config.disk_cache_dir {
            fs::create_dir_all(dir).map_err(|err| ImageProxyError::CacheIo(err.to_string()))?;
        }

        Ok(Self {
            inner: Arc::new(ImageProxyInner {
                config,
                client,
                memory_cache: RwLock::new(MemoryCache::default()),
            }),
        })
    }

    pub fn get_cached(&self, raw_url: &str) -> Option<CachedImage> {
        let parsed = Url::parse(raw_url).ok()?;
        let url_key = sha256_hex(parsed.as_str().as_bytes());
        if let Ok(cache) = self.inner.memory_cache.read()
            && let Some(hit) = cache.get(&url_key)
        {
            return Some(hit);
        }
        let disk_dir = self.inner.config.disk_cache_dir.as_ref()?;
        let disk_hit = read_disk_cache(disk_dir, &url_key).ok()??;
        if let Ok(mut cache) = self.inner.memory_cache.write() {
            cache.insert(
                url_key,
                disk_hit.clone(),
                self.inner.config.memory_cache_max_bytes,
            );
        }
        Some(disk_hit)
    }

    pub async fn fetch(&self, raw_url: &str) -> Result<CachedImage, ImageProxyError> {
        let parsed = Url::parse(raw_url.trim())
            .map_err(|err| ImageProxyError::InvalidUrl(err.to_string()))?;
        validate_target_url(&parsed, self.inner.config.allow_insecure_localhost)?;

        let url_key = sha256_hex(parsed.as_str().as_bytes());
        if let Some(hit) = self.get_cached(parsed.as_str()) {
            return Ok(hit);
        }

        let mut response = self
            .inner
            .client
            .get(parsed.clone())
            .send()
            .await
            .map_err(classify_reqwest_error)?;

        let status = response.status();
        if !status.is_success() {
            return Err(ImageProxyError::HttpStatus(status.as_u16()));
        }

        let raw_content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();

        let normalized_ct = normalize_image_content_type(&raw_content_type)?;

        let max_bytes = self.inner.config.max_bytes;
        if let Some(declared_len) = response.content_length()
            && declared_len > max_bytes as u64
        {
            return Err(ImageProxyError::TooLarge {
                actual: declared_len.min(usize::MAX as u64) as usize,
                limit: max_bytes,
            });
        }

        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|err| ImageProxyError::Transport(err.to_string()))?
        {
            let next_len = body.len().saturating_add(chunk.len());
            if next_len > max_bytes {
                return Err(ImageProxyError::TooLarge {
                    actual: next_len,
                    limit: max_bytes,
                });
            }
            body.extend_from_slice(&chunk);
        }

        let verified_ct = validate_image_payload(&normalized_ct, &body)?;
        let content_hash = sha256_hex(&body);

        let result = CachedImage {
            bytes: body,
            content_type: verified_ct,
            sha256_hex: content_hash,
            from_cache: false,
        };

        if let Some(disk_dir) = &self.inner.config.disk_cache_dir {
            write_disk_cache(disk_dir, &url_key, &result)?;
        }
        if let Ok(mut cache) = self.inner.memory_cache.write() {
            cache.insert(
                url_key,
                result.clone(),
                self.inner.config.memory_cache_max_bytes,
            );
        }

        Ok(result)
    }
}

pub fn validate_target_url(
    url: &Url,
    allow_insecure_localhost: bool,
) -> Result<(), ImageProxyError> {
    match url.scheme() {
        "https" => {
            if allow_insecure_localhost && is_loopback_host(url) {
                return Ok(());
            }
            validate_public_host(url)
        }
        "http" if allow_insecure_localhost && is_loopback_host(url) => Ok(()),
        _ => Err(ImageProxyError::InsecureScheme(url.to_string())),
    }
}

fn validate_public_host(url: &Url) -> Result<(), ImageProxyError> {
    match url.host() {
        None => Err(ImageProxyError::InvalidUrl(url.to_string())),
        Some(Host::Domain(domain)) => {
            let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
            if normalized.is_empty()
                || normalized == "localhost"
                || normalized.ends_with(".localhost")
                || normalized.ends_with(".local")
                || normalized.ends_with(".internal")
            {
                return Err(ImageProxyError::InsecureScheme(url.to_string()));
            }
            Ok(())
        }
        Some(Host::Ipv4(v4)) => {
            if is_disallowed_ip(IpAddr::V4(v4)) {
                return Err(ImageProxyError::InsecureScheme(url.to_string()));
            }
            Ok(())
        }
        Some(Host::Ipv6(v6)) => {
            if is_disallowed_ip(IpAddr::V6(v6)) {
                return Err(ImageProxyError::InsecureScheme(url.to_string()));
            }
            Ok(())
        }
    }
}

pub fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                || (a == 100 && (64..=127).contains(&b))
                || (a == 198 && (b == 18 || b == 19))
                || a >= 240
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_disallowed_ip(IpAddr::V4(mapped));
            }
            if !v6.is_unspecified()
                && !v6.is_loopback()
                && let Some(compat) = v6.to_ipv4()
            {
                return is_disallowed_ip(IpAddr::V4(compat));
            }
            let first = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || (first & 0xffc0) == 0xfec0
        }
    }
}

struct SsrfSafeDnsResolver;

impl Resolve for SsrfSafeDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> { Box::new(err) })?
                .collect();
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    format!("DNS resolution returned no addresses for {host}"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            if let Some(blocked) = addrs.iter().find(|addr| is_disallowed_ip(addr.ip())) {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("blocked non-global IP {} for host {host}", blocked.ip()),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

fn is_loopback_host(url: &Url) -> bool {
    matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

fn classify_reqwest_error(err: reqwest::Error) -> ImageProxyError {
    if err.is_redirect() {
        return ImageProxyError::RedirectBlocked(err.to_string());
    }
    ImageProxyError::Transport(err.to_string())
}

fn normalize_image_content_type(raw: &str) -> Result<String, ImageProxyError> {
    let essence = raw
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !essence.starts_with("image/") || essence.len() <= "image/".len() {
        return Err(ImageProxyError::DisallowedContentType(raw.to_string()));
    }
    Ok(essence)
}

pub fn validate_image_payload(content_type: &str, bytes: &[u8]) -> Result<String, ImageProxyError> {
    let normalized = normalize_image_content_type(content_type)?;
    if bytes.is_empty() {
        return Err(ImageProxyError::InvalidMagicBytes(
            "empty image payload".to_string(),
        ));
    }

    if normalized == "image/svg+xml" {
        validate_static_svg(bytes)?;
        return Ok(normalized);
    }

    if !matches_raster_magic_bytes(bytes) {
        return Err(ImageProxyError::InvalidMagicBytes(format!(
            "payload does not match known raster image signature for {normalized}"
        )));
    }

    Ok(normalized)
}

fn matches_raster_magic_bytes(bytes: &[u8]) -> bool {
    if bytes.len() >= 8 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return true;
    }
    if bytes.len() >= 3 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return true;
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return true;
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return true;
    }
    if bytes.len() >= 2 && bytes.starts_with(b"BM") {
        return true;
    }
    if bytes.len() >= 4 && bytes.starts_with(&[0x00, 0x00, 0x01, 0x00]) {
        return true;
    }
    if bytes.len() >= 4 && (bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*")) {
        return true;
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let brand = &bytes[8..12];
        if matches!(brand, b"avif" | b"avis" | b"heic" | b"heix" | b"mif1") {
            return true;
        }
    }
    false
}

fn validate_static_svg(bytes: &[u8]) -> Result<(), ImageProxyError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| ImageProxyError::InvalidMagicBytes("SVG is not valid UTF-8".to_string()))?;
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    let lower = trimmed.to_ascii_lowercase();

    if !(lower.starts_with("<svg") || (lower.starts_with("<?xml") && lower.contains("<svg"))) {
        return Err(ImageProxyError::InvalidMagicBytes(
            "payload claiming image/svg+xml does not start with an SVG root".to_string(),
        ));
    }

    const FORBIDDEN_FRAGMENTS: [&str; 9] = [
        "<script",
        "</script",
        "<foreignobject",
        "<iframe",
        "<object",
        "<embed",
        "javascript:",
        "vbscript:",
        "data:text/html",
    ];
    for forbidden in FORBIDDEN_FRAGMENTS {
        if lower.contains(forbidden) {
            return Err(ImageProxyError::UnsafeSvg(format!(
                "contains forbidden token `{forbidden}`"
            )));
        }
    }

    if has_inline_event_handler(&lower) {
        return Err(ImageProxyError::UnsafeSvg(
            "contains inline on* event handler attribute".to_string(),
        ));
    }

    Ok(())
}

fn has_inline_event_handler(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i + 4 < bytes.len() {
        let preceded_by_boundary = i == 0
            || bytes[i - 1].is_ascii_whitespace()
            || bytes[i - 1] == b'/'
            || bytes[i - 1] == b'<';
        if preceded_by_boundary && bytes[i] == b'o' && bytes[i + 1] == b'n' {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
                j += 1;
            }
            if j > i + 2 {
                let mut k = j;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < bytes.len() && bytes[k] == b'=' {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn read_disk_cache(root: &Path, url_key: &str) -> Result<Option<CachedImage>, ImageProxyError> {
    let url_shard = &url_key[..2];
    let index_path = root
        .join("urls")
        .join(url_shard)
        .join(format!("{url_key}.json"));
    let index_bytes = match fs::read(&index_path) {
        Ok(b) => b,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(ImageProxyError::CacheIo(err.to_string())),
    };
    let entry: DiskCacheIndexEntry = serde_json::from_slice(&index_bytes)
        .map_err(|err| ImageProxyError::CacheIo(err.to_string()))?;

    let blob_shard = &entry.sha256_hex[..2];
    let blob_path = root
        .join("blobs")
        .join(blob_shard)
        .join(format!("{}.img", entry.sha256_hex));
    let bytes = match fs::read(&blob_path) {
        Ok(b) => b,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(ImageProxyError::CacheIo(err.to_string())),
    };

    if sha256_hex(&bytes) != entry.sha256_hex {
        return Ok(None);
    }

    Ok(Some(CachedImage {
        bytes,
        content_type: entry.content_type,
        sha256_hex: entry.sha256_hex,
        from_cache: true,
    }))
}

fn write_disk_cache(
    root: &Path,
    url_key: &str,
    image: &CachedImage,
) -> Result<(), ImageProxyError> {
    let blob_shard = &image.sha256_hex[..2];
    let blob_dir = root.join("blobs").join(blob_shard);
    fs::create_dir_all(&blob_dir).map_err(|err| ImageProxyError::CacheIo(err.to_string()))?;
    let blob_path = blob_dir.join(format!("{}.img", image.sha256_hex));
    if !blob_path.exists() {
        atomic_write_file(&blob_path, &image.bytes)?;
    }

    let url_shard = &url_key[..2];
    let url_dir = root.join("urls").join(url_shard);
    fs::create_dir_all(&url_dir).map_err(|err| ImageProxyError::CacheIo(err.to_string()))?;
    let index_path = url_dir.join(format!("{url_key}.json"));
    let index = DiskCacheIndexEntry {
        content_type: image.content_type.clone(),
        sha256_hex: image.sha256_hex.clone(),
    };
    let index_json =
        serde_json::to_vec(&index).map_err(|err| ImageProxyError::CacheIo(err.to_string()))?;
    atomic_write_file(&index_path, &index_json)?;

    Ok(())
}

fn atomic_write_file(dest: &Path, bytes: &[u8]) -> Result<(), ImageProxyError> {
    let parent = dest
        .parent()
        .ok_or_else(|| ImageProxyError::CacheIo("missing parent directory".to_string()))?;
    let tmp_path = parent.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        sha256_hex(bytes).get(..12).unwrap_or("img")
    ));
    fs::write(&tmp_path, bytes).map_err(|err| ImageProxyError::CacheIo(err.to_string()))?;
    fs::rename(&tmp_path, dest).map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        ImageProxyError::CacheIo(err.to_string())
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

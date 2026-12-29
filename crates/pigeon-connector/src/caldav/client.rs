use std::error::Error as StdError;
use std::future::Future;
use std::time::Duration;

use base64::Engine as _;
use http::header::{AUTHORIZATION, LOCATION};
use http::{HeaderValue, Method, Request, StatusCode, Uri};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use libdav::caldav::{GetCalendarResources, GetUserAddressSet};
use libdav::dav::{
    CheckSupport, Delete, FoundCollection, ListResources, ListedResource, Propfind, PutResource,
    RequestError, SyncCollection, SyncCollectionResponse, WebDavClient, WebDavError,
};
use libdav::requests::{DavRequest, ParseResponseError};
use libdav::xmlutils::validate_xml_response;
use libdav::{
    CalDavClient, CheckSupportError, Depth, FetchedResource, PropertyName, caldav_service_for_url,
    names,
};
use thiserror::Error;
use tower_http::auth::AddAuthorization;
use tracing::warn;
use zeroize::Zeroizing;

use crate::caldav::xml::{
    CURRENT_USER_PRIVILEGE_SET, CalendarMetaProps, build_calendar_meta_propfind_xml,
    extract_href_path, parse_calendar_collections, parse_calendar_meta_response,
    parse_dav_error_precondition, parse_propfind_hrefs,
};
use crate::caldav::{CalDavAuth, CalDavConfig, CalDavDiscoveryInfo};
use crate::driver::ConnectorError;

pub type CalDavHttpService = AddAuthorization<Client<HttpsConnector<HttpConnector>, String>>;

/// A failed calendar request, with the cause kept so callers can tell people what to fix.
#[derive(Debug, Error)]
pub enum CalDavError {
    #[error("CalDAV HTTP error {0}")]
    Status(StatusCode),
    #[error("CalDAV transport error: {0}")]
    Transport(#[source] Box<dyn StdError + Send + Sync>),
    #[error(transparent)]
    Protocol(#[from] ConnectorError),
}

impl From<CalDavError> for ConnectorError {
    fn from(err: CalDavError) -> Self {
        match err {
            CalDavError::Status(status) => classify_status_code(status, &[]),
            CalDavError::Transport(_) => Self::Transient(err.to_string()),
            CalDavError::Protocol(err) => err,
        }
    }
}

impl<E: StdError + Send + Sync + 'static> From<RequestError<E>> for CalDavError {
    fn from(err: RequestError<E>) -> Self {
        Self::Transport(match err {
            RequestError::Http(source) => source,
            RequestError::Client(source) => Box::new(source),
        })
    }
}

impl<E: StdError + Send + Sync + 'static> From<WebDavError<E>> for CalDavError {
    fn from(err: WebDavError<E>) -> Self {
        match err {
            WebDavError::Request(err) => err.into(),
            WebDavError::BadStatusCode(status) => Self::Status(status),
            other => Self::Protocol(map_webdav_err(other)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundCalendar {
    pub collection: FoundCollection,
    pub is_writable: bool,
}

const CALENDAR_ADDITIONAL_PROPS: &[&PropertyName] = &[
    &names::DISPLAY_NAME,
    &names::CALENDAR_COLOUR,
    &names::SUPPORTED_CALENDAR_COMPONENT_SET,
    &CURRENT_USER_PRIVILEGE_SET,
];

const CALENDAR_PROPFIND_PROPS: &[&PropertyName] = &[
    &names::RESOURCETYPE,
    &names::GETETAG,
    &names::SUPPORTED_REPORT_SET,
    &names::DISPLAY_NAME,
    &names::CALENDAR_COLOUR,
    &names::SUPPORTED_CALENDAR_COMPONENT_SET,
    &CURRENT_USER_PRIVILEGE_SET,
];

struct FindCalendarsWithAccess<'a> {
    home_href: &'a str,
    depth: Depth,
}

impl<'a> FindCalendarsWithAccess<'a> {
    fn new(calendar_home_set_href: &'a str) -> Self {
        Self {
            home_href: calendar_home_set_href,
            depth: Depth::One,
        }
    }

    fn with_depth(mut self, depth: Depth) -> Self {
        self.depth = depth;
        self
    }
}

impl DavRequest for FindCalendarsWithAccess<'_> {
    type Response = Vec<FoundCalendar>;
    type ParseError = ParseResponseError;
    type Error<E> = WebDavError<E>;

    fn prepare_request(&self, base_url: Uri) -> Result<Request<String>, http::Error> {
        // Avoid `Prefer: depth-noroot`, which omits calendar collections when a server
        // points calendar-home-set directly at a calendar resource.
        Propfind::new(self.home_href)
            .with_properties(CALENDAR_PROPFIND_PROPS)
            .with_depth(self.depth)
            .prepare_request(base_url)
    }

    fn parse_response(
        &self,
        parts: &http::response::Parts,
        body: &[u8],
    ) -> Result<Self::Response, ParseResponseError> {
        if !parts.status.is_success() {
            log_http_error("PROPFIND", self.home_href, parts.status, body);
            return Err(ParseResponseError::BadStatusCode(parts.status));
        }
        let doc = validate_xml_response(parts, body)?;
        let parsed = parse_calendar_collections(&doc, self.home_href, CALENDAR_ADDITIONAL_PROPS)?;
        Ok(parsed
            .into_iter()
            .map(|(collection, is_writable)| FoundCalendar {
                collection,
                is_writable,
            })
            .collect())
    }
}

/// Queries a single href-valued DAV property while ignoring non-2xx sibling propstats
/// (RFC 4918 section 9.1), which `libdav::dav::FindPropertyHrefs` rejects via `check_multistatus`.
struct ResilientPropertyHrefs<'a> {
    path: &'a str,
    property: &'a PropertyName,
}

impl<'a> ResilientPropertyHrefs<'a> {
    fn new(path: &'a str, property: &'a PropertyName) -> Self {
        Self { path, property }
    }
}

impl DavRequest for ResilientPropertyHrefs<'_> {
    type Response = Vec<String>;
    type ParseError = ParseResponseError;
    type Error<E> = WebDavError<E>;

    fn prepare_request(&self, base_url: Uri) -> Result<Request<String>, http::Error> {
        Propfind::new(self.path)
            .with_properties(&[self.property])
            .with_depth(Depth::Zero)
            .prepare_request(base_url)
    }

    fn parse_response(
        &self,
        parts: &http::response::Parts,
        body: &[u8],
    ) -> Result<Self::Response, ParseResponseError> {
        if !parts.status.is_success() {
            log_http_error("PROPFIND", self.path, parts.status, body);
            return Err(ParseResponseError::BadStatusCode(parts.status));
        }
        parse_propfind_hrefs(body, self.property)
    }
}

const CALDAV_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const CALDAV_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

fn uri_origin(uri: &Uri) -> Option<(String, String, u16)> {
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let host = uri.host()?.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    let port = uri.port_u16().unwrap_or(default_port);
    Some((scheme, host, port))
}

fn caldav_timeout_error() -> CalDavError {
    CalDavError::Transport(Box::new(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "CalDAV request timed out",
    )))
}

fn resolve_redirect_uri(base: &Uri, location: &str) -> Option<Uri> {
    let base_url = url::Url::parse(&base.to_string()).ok()?;
    let joined = base_url.join(location.trim()).ok()?;
    joined.as_str().parse::<Uri>().ok()
}

pub struct CalDavTransport {
    base_url: Uri,
    http_client: Client<HttpsConnector<HttpConnector>, String>,
    auth: CalDavAuth,
}

impl CalDavTransport {
    pub fn new(config: &CalDavConfig) -> Result<Self, ConnectorError> {
        let base_url: Uri = config.base_url.parse().map_err(|e| {
            ConnectorError::Permanent(format!(
                "invalid CalDAV base URL '{}': {e}",
                config.base_url
            ))
        })?;

        let mut tcp = HttpConnector::new();
        tcp.set_connect_timeout(Some(CALDAV_CONNECT_TIMEOUT));
        tcp.enforce_http(false);

        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let builder = HttpsConnectorBuilder::new()
            .with_provider_and_native_roots(provider)
            .map_err(|e| {
                ConnectorError::Permanent(format!("failed to initialize native TLS roots: {e}"))
            })?;

        let connector = if config.allow_insecure_http {
            builder
                .https_or_http()
                .enable_http1()
                .enable_http2()
                .wrap_connector(tcp)
        } else {
            builder
                .https_only()
                .enable_http1()
                .enable_http2()
                .wrap_connector(tcp)
        };

        let http_client = Client::builder(TokioExecutor::new()).build(connector);
        Ok(Self {
            base_url,
            http_client,
            auth: config.auth.clone(),
        })
    }

    async fn authorization_header(
        &self,
        token_override: Option<&Zeroizing<String>>,
    ) -> Result<HeaderValue, ConnectorError> {
        let raw = match (&self.auth, token_override) {
            (_, Some(token)) => Zeroizing::new(format!("Bearer {}", token.as_str())),
            (CalDavAuth::Basic { username, password }, None) => {
                let encoded = Zeroizing::new(
                    base64::engine::general_purpose::STANDARD
                        .encode(format!("{username}:{}", password.as_str()).as_bytes()),
                );
                Zeroizing::new(format!("Basic {}", encoded.as_str()))
            }
            (CalDavAuth::Bearer { token }, None) => {
                Zeroizing::new(format!("Bearer {}", token.as_str()))
            }
            (CalDavAuth::DynamicBearer { provider }, None) => {
                let token = provider.bearer_token().await?;
                Zeroizing::new(format!("Bearer {}", token.as_str()))
            }
        };
        let mut header = HeaderValue::from_str(raw.as_str()).map_err(|e| {
            ConnectorError::Permanent(format!("invalid CalDAV Authorization header: {e}"))
        })?;
        header.set_sensitive(true);
        Ok(header)
    }

    /// Follows RFC 6764 `/.well-known/caldav` redirects while stripping `Authorization` if a
    /// redirect crosses to a different scheme, host, or port.
    async fn find_context_path_origin_safe(
        &self,
        initial_url: &Uri,
        token_override: Option<&Zeroizing<String>>,
    ) -> Result<Option<Uri>, CalDavError> {
        let Ok(service) = caldav_service_for_url(initial_url) else {
            return Ok(None);
        };
        let Some(host) = initial_url.host() else {
            return Ok(None);
        };
        let port = initial_url
            .port_u16()
            .unwrap_or_else(|| service.default_port());
        let Ok(mut uri) = Uri::builder()
            .scheme(service.scheme())
            .authority(format!("{host}:{port}"))
            .path_and_query(service.well_known_path())
            .build()
        else {
            return Ok(None);
        };
        let initial_origin = uri_origin(&uri);
        let auth_header = self.authorization_header(token_override).await?;

        for hop in 0..5 {
            let mut req_builder = Request::builder().method(Method::GET).uri(&uri);
            if initial_origin.is_some() && uri_origin(&uri) == initial_origin {
                req_builder = req_builder.header(AUTHORIZATION, auth_header.clone());
            }
            let Ok(req) = req_builder.body(String::new()) else {
                return Ok(None);
            };
            let resp = tokio::time::timeout(CALDAV_REQUEST_TIMEOUT, self.http_client.request(req))
                .await
                .map_err(|_| caldav_timeout_error())?
                .map_err(|err| CalDavError::Transport(Box::new(err)))?;
            let status = resp.status();
            if !status.is_redirection() {
                if hop > 0 {
                    if initial_origin.is_some() && uri_origin(&uri) == initial_origin {
                        return Ok(Some(uri));
                    }
                    warn!(
                        redirected_to = %uri,
                        "refusing cross-origin CalDAV .well-known redirect target"
                    );
                    return Ok(None);
                }
                if status == StatusCode::UNAUTHORIZED {
                    return Err(CalDavError::Status(StatusCode::UNAUTHORIZED));
                }
                return Ok(None);
            }
            let Some(location) = resp
                .headers()
                .get(LOCATION)
                .and_then(|val| val.to_str().ok())
            else {
                return Ok(None);
            };
            let Some(next_uri) = resolve_redirect_uri(&uri, location) else {
                return Ok(None);
            };
            uri = next_uri;
        }
        Ok(None)
    }

    async fn build_client(
        &self,
        token_override: Option<Zeroizing<String>>,
    ) -> Result<CalDavClient<CalDavHttpService>, ConnectorError> {
        let authed = match (&self.auth, token_override) {
            (_, Some(token)) => AddAuthorization::bearer(self.http_client.clone(), token.as_str())
                .as_sensitive(true),
            (CalDavAuth::Basic { username, password }, None) => {
                AddAuthorization::basic(self.http_client.clone(), username, password.as_str())
                    .as_sensitive(true)
            }
            (CalDavAuth::Bearer { token }, None) => {
                AddAuthorization::bearer(self.http_client.clone(), token.as_str())
                    .as_sensitive(true)
            }
            (CalDavAuth::DynamicBearer { provider }, None) => {
                let token = provider.bearer_token().await?;
                AddAuthorization::bearer(self.http_client.clone(), token.as_str())
                    .as_sensitive(true)
            }
        };
        Ok(CalDavClient::new(WebDavClient::new(
            self.base_url.clone(),
            authed,
        )))
    }

    async fn refresh_dynamic_bearer(&self) -> Result<Option<Zeroizing<String>>, ConnectorError> {
        match &self.auth {
            CalDavAuth::DynamicBearer { provider } => {
                Ok(Some(provider.invalidate_and_refresh().await?))
            }
            CalDavAuth::Basic { .. } | CalDavAuth::Bearer { .. } => Ok(None),
        }
    }

    async fn with_client_retry<T, E, F, Fut>(
        &self,
        is_unauthorized: impl Fn(&E) -> bool,
        map_connector_err: impl Fn(ConnectorError) -> E,
        mut op: F,
    ) -> Result<T, E>
    where
        F: FnMut(CalDavClient<CalDavHttpService>) -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        let client = self.build_client(None).await.map_err(&map_connector_err)?;
        let first = match tokio::time::timeout(CALDAV_REQUEST_TIMEOUT, op(client)).await {
            Ok(res) => res,
            Err(_) => {
                return Err(map_connector_err(ConnectorError::Transient(
                    "CalDAV request timed out".to_string(),
                )));
            }
        };
        match first {
            Ok(value) => Ok(value),
            Err(err) if is_unauthorized(&err) => {
                let Some(refreshed) = self
                    .refresh_dynamic_bearer()
                    .await
                    .map_err(&map_connector_err)?
                else {
                    return Err(err);
                };
                let retry_client = self
                    .build_client(Some(refreshed))
                    .await
                    .map_err(&map_connector_err)?;
                match tokio::time::timeout(CALDAV_REQUEST_TIMEOUT, op(retry_client)).await {
                    Ok(res) => res,
                    Err(_) => Err(map_connector_err(ConnectorError::Transient(
                        "CalDAV request timed out".to_string(),
                    ))),
                }
            }
            Err(err) => Err(err),
        }
    }

    pub async fn discover(&mut self) -> Result<CalDavDiscoveryInfo, CalDavError> {
        let client = self.build_client(None).await?;
        let first = match tokio::time::timeout(
            CALDAV_REQUEST_TIMEOUT,
            self.discover_with_client(client, None),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => return Err(caldav_timeout_error()),
        };
        match first {
            Ok(info) => Ok(info),
            Err(CalDavError::Status(StatusCode::UNAUTHORIZED)) => {
                let Some(refreshed) = self.refresh_dynamic_bearer().await? else {
                    return Err(CalDavError::Status(StatusCode::UNAUTHORIZED));
                };
                let retry_client = self.build_client(Some(refreshed.clone())).await?;
                match tokio::time::timeout(
                    CALDAV_REQUEST_TIMEOUT,
                    self.discover_with_client(retry_client, Some(&refreshed)),
                )
                .await
                {
                    Ok(res) => res,
                    Err(_) => Err(caldav_timeout_error()),
                }
            }
            Err(err) => Err(err),
        }
    }

    async fn discover_with_client(
        &mut self,
        mut client: CalDavClient<CalDavHttpService>,
        token_override: Option<&Zeroizing<String>>,
    ) -> Result<CalDavDiscoveryInfo, CalDavError> {
        let initial_url = client.base_url().clone();
        let has_explicit_path = !initial_url.path().is_empty() && initial_url.path() != "/";
        match self
            .find_context_path_origin_safe(&initial_url, token_override)
            .await
        {
            Ok(Some(resolved)) => {
                self.base_url = resolved.clone();
                client.webdav_client.base_url = resolved;
            }
            Ok(None) => {}
            // Google CalDAV v2 returns 401 on /.well-known/caldav even for valid Bearer tokens;
            // fall through to PROPFIND on the explicit base_url path when one is configured.
            Err(CalDavError::Status(StatusCode::UNAUTHORIZED)) if !has_explicit_path => {
                return Err(CalDavError::Status(StatusCode::UNAUTHORIZED));
            }
            Err(_) => {}
        }

        let raw_base_path = match client.base_url().path() {
            "" => "/",
            path => path,
        }
        .to_string();
        let fallback_principal = extract_href_path(&raw_base_path);
        let principal_href = match client
            .request(ResilientPropertyHrefs::new(
                &raw_base_path,
                &names::CURRENT_USER_PRINCIPAL,
            ))
            .await
        {
            Ok(hrefs) if !hrefs.is_empty() => hrefs[0].clone(),
            Ok(_) if !has_explicit_path && raw_base_path != "/" => client
                .request(ResilientPropertyHrefs::new(
                    "/",
                    &names::CURRENT_USER_PRINCIPAL,
                ))
                .await?
                .into_iter()
                .next()
                .unwrap_or(fallback_principal),
            Ok(_) => fallback_principal,
            Err(WebDavError::BadStatusCode(StatusCode::NOT_FOUND))
                if !has_explicit_path && raw_base_path != "/" =>
            {
                client
                    .request(ResilientPropertyHrefs::new(
                        "/",
                        &names::CURRENT_USER_PRINCIPAL,
                    ))
                    .await?
                    .into_iter()
                    .next()
                    .unwrap_or(fallback_principal)
            }
            Err(err) => return Err(err.into()),
        };

        let home_sets = client
            .request(ResilientPropertyHrefs::new(
                &principal_href,
                &names::CALENDAR_HOME_SET,
            ))
            .await?;
        let calendar_home_set_href = home_sets
            .into_iter()
            .next()
            .unwrap_or_else(|| principal_href.clone());

        let principal_uri = client
            .relative_uri(&principal_href)
            .map_err(|e| ConnectorError::Permanent(format!("invalid principal URI: {e}")))?;
        let calendar_user_address_set =
            match client.request(GetUserAddressSet::new(&principal_uri)).await {
                Ok(resp) => resp.addresses,
                Err(_) => Vec::new(),
            };

        let home_full_uri = client
            .relative_uri(&calendar_home_set_href)
            .map_err(|e| ConnectorError::Permanent(format!("invalid calendar home URI: {e}")))?;

        let supports_calendar_auto_schedule =
            match probe_auto_schedule(&client, &home_full_uri).await? {
                Some(supported) => supported,
                None if calendar_home_set_href != principal_href => {
                    probe_auto_schedule(&client, &principal_uri)
                        .await?
                        .unwrap_or(false)
                }
                None => false,
            };

        Ok(CalDavDiscoveryInfo {
            context_url: client.base_url().to_string(),
            principal_href,
            calendar_home_set_href,
            calendar_user_address_set,
            supports_calendar_auto_schedule,
            supports_sync_collection: false,
        })
    }

    pub async fn find_calendars(
        &self,
        calendar_home_set_href: &str,
    ) -> Result<Vec<FoundCalendar>, CalDavError> {
        self.with_client_retry(
            |err| matches!(err, CalDavError::Status(StatusCode::UNAUTHORIZED)),
            CalDavError::from,
            |client| async move {
                match client
                    .request(FindCalendarsWithAccess::new(calendar_home_set_href))
                    .await
                {
                    Ok(calendars) if !calendars.is_empty() => Ok(calendars),
                    Ok(empty) => {
                        if let Some(fallback_href) =
                            google_caldav_v2_events_fallback_href(calendar_home_set_href)
                            && let Ok(fallback) = client
                                .request(
                                    FindCalendarsWithAccess::new(&fallback_href)
                                        .with_depth(Depth::Zero),
                                )
                                .await
                            && !fallback.is_empty()
                        {
                            return Ok(fallback);
                        }
                        Ok(empty)
                    }
                    Err(WebDavError::BadStatusCode(
                        status @ (StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED),
                    )) => {
                        if let Some(fallback_href) =
                            google_caldav_v2_events_fallback_href(calendar_home_set_href)
                        {
                            return client
                                .request(
                                    FindCalendarsWithAccess::new(&fallback_href)
                                        .with_depth(Depth::Zero),
                                )
                                .await
                                .map_err(CalDavError::from);
                        }
                        Err(CalDavError::Status(status))
                    }
                    Err(err) => Err(err.into()),
                }
            },
        )
        .await
    }

    pub async fn fetch_calendar_meta(
        &self,
        calendar_href: &str,
    ) -> Result<CalendarMetaProps, ConnectorError> {
        self.with_client_retry(
            ConnectorError::is_auth_revoked,
            |err| err,
            |client| async move {
                let uri = client.relative_uri(calendar_href).map_err(|e| {
                    ConnectorError::Permanent(format!("invalid calendar href: {e}"))
                })?;
                let body = build_calendar_meta_propfind_xml()?;
                let req = Request::builder()
                    .method(
                        Method::from_bytes(b"PROPFIND")
                            .map_err(|e| ConnectorError::Permanent(e.to_string()))?,
                    )
                    .uri(uri)
                    .header("Depth", "0")
                    .header("Content-Type", "application/xml; charset=utf-8")
                    .body(body)
                    .map_err(|e| ConnectorError::Permanent(e.to_string()))?;

                let (parts, resp_body) = client.request_raw(req).await.map_err(|e| {
                    ConnectorError::Transient(format!("CalDAV PROPFIND failed: {e}"))
                })?;

                if !parts.status.is_success() {
                    log_http_error("PROPFIND", calendar_href, parts.status, &resp_body);
                    return Err(classify_status_code(parts.status, &resp_body));
                }

                parse_calendar_meta_response(&resp_body)
            },
        )
        .await
    }

    pub async fn sync_collection(
        &self,
        calendar_href: &str,
        sync_token: Option<&str>,
    ) -> Result<SyncCollectionResponse, ConnectorError> {
        self.with_client_retry(
            ConnectorError::is_auth_revoked,
            |err| err,
            |client| async move {
                let req = match sync_token {
                    Some(tok) if !tok.is_empty() => {
                        SyncCollection::new(calendar_href).with_sync_token(tok)
                    }
                    _ => SyncCollection::new(calendar_href),
                };
                client.request(req).await.map_err(map_sync_collection_err)
            },
        )
        .await
    }

    pub async fn list_resources(
        &self,
        calendar_href: &str,
    ) -> Result<Vec<ListedResource>, ConnectorError> {
        self.with_client_retry(
            ConnectorError::is_auth_revoked,
            |err| err,
            |client| async move {
                let resp = client
                    .request(ListResources::new(calendar_href))
                    .await
                    .map_err(map_webdav_err)?;
                Ok(resp.resources)
            },
        )
        .await
    }

    pub async fn get_calendar_resources(
        &self,
        calendar_href: &str,
        hrefs: &[String],
    ) -> Result<Vec<FetchedResource>, ConnectorError> {
        if hrefs.is_empty() {
            return Ok(Vec::new());
        }
        self.with_client_retry(
            ConnectorError::is_auth_revoked,
            |err| err,
            |client| async move {
                let resp = client
                    .request(GetCalendarResources::new(calendar_href).with_hrefs(hrefs))
                    .await
                    .map_err(map_webdav_err)?;
                Ok(resp.resources)
            },
        )
        .await
    }

    pub async fn put_create(
        &self,
        resource_href: &str,
        raw_ics: String,
    ) -> Result<Option<String>, ConnectorError> {
        let raw_ics = raw_ics.as_str();
        self.with_client_retry(
            ConnectorError::is_auth_revoked,
            |err| err,
            |client| async move {
                let resp = client
                    .request(
                        PutResource::new(resource_href)
                            .create(raw_ics.to_string(), "text/calendar; charset=utf-8"),
                    )
                    .await
                    .map_err(map_webdav_err)?;
                Ok(resp.etag)
            },
        )
        .await
    }

    pub async fn put_update(
        &self,
        resource_href: &str,
        raw_ics: String,
        etag: &str,
    ) -> Result<Option<String>, ConnectorError> {
        let raw_ics = raw_ics.as_str();
        self.with_client_retry(
            ConnectorError::is_auth_revoked,
            |err| err,
            |client| async move {
                let resp = client
                    .request(PutResource::new(resource_href).update(
                        raw_ics.to_string(),
                        "text/calendar; charset=utf-8",
                        etag,
                    ))
                    .await
                    .map_err(map_webdav_err)?;
                Ok(resp.etag)
            },
        )
        .await
    }

    pub async fn delete_resource(
        &self,
        resource_href: &str,
        etag: Option<&str>,
    ) -> Result<(), ConnectorError> {
        self.with_client_retry(
            ConnectorError::is_auth_revoked,
            |err| err,
            |client| async move {
                let res = match etag {
                    Some(tag) if !tag.is_empty() => {
                        client
                            .request(Delete::new(resource_href).with_etag(tag))
                            .await
                    }
                    _ => client.request(Delete::new(resource_href).force()).await,
                };

                match res {
                    Ok(_)
                    | Err(WebDavError::BadStatusCode(StatusCode::NOT_FOUND | StatusCode::GONE)) => {
                        Ok(())
                    }
                    Err(err) => Err(map_webdav_err(err)),
                }
            },
        )
        .await
    }
}

/// Returns `Ok(Some(true))` if advertised, `Ok(Some(false))` if the endpoint answered with a
/// `DAV` header that omitted `calendar-auto-schedule`, or `Ok(None)` if OPTIONS was unsupported
/// so the caller can try another endpoint (such as the principal on Google CalDAV v2).
async fn probe_auto_schedule(
    client: &CalDavClient<CalDavHttpService>,
    uri: &Uri,
) -> Result<Option<bool>, CalDavError> {
    match client
        .request(CheckSupport::new(uri, "calendar-auto-schedule"))
        .await
    {
        Ok(()) => Ok(Some(true)),
        Err(CheckSupportError::NotAdvertised) => Ok(Some(false)),
        Err(CheckSupportError::BadStatusCode(StatusCode::UNAUTHORIZED)) => {
            Err(CalDavError::Status(StatusCode::UNAUTHORIZED))
        }
        Err(CheckSupportError::Request(err)) => Err(err.into()),
        Err(
            CheckSupportError::MissingHeader
            | CheckSupportError::BadStatusCode(_)
            | CheckSupportError::HeaderNotAscii(_)
            | CheckSupportError::InvalidInput(_),
        ) => Ok(None),
    }
}

fn google_caldav_v2_events_fallback_href(home_href: &str) -> Option<String> {
    let trimmed = home_href.trim_end_matches('/');
    let rest = trimmed.strip_prefix("/caldav/v2/")?;
    let calid = rest
        .split('/')
        .next()
        .filter(|segment| !segment.is_empty())?;
    let candidate = format!("/caldav/v2/{calid}/events/");
    if candidate.trim_end_matches('/') == trimmed {
        None
    } else {
        Some(candidate)
    }
}

fn log_http_error(method: &str, path: &str, status: StatusCode, body: &[u8]) {
    let snippet: String = String::from_utf8_lossy(body)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(240)
        .collect();
    warn!(
        method,
        path,
        status = status.as_u16(),
        body_snippet = %snippet,
        "CalDAV request returned non-success HTTP status"
    );
}

fn map_sync_collection_err<E: std::fmt::Display>(err: WebDavError<E>) -> ConnectorError {
    match err {
        WebDavError::PreconditionFailed(precondition)
            if precondition.name() == &names::VALID_SYNC_TOKEN =>
        {
            ConnectorError::CursorExpired(format!("CalDAV sync-token expired: {precondition}"))
        }
        WebDavError::BadStatusCode(StatusCode::GONE) => {
            ConnectorError::CursorExpired("CalDAV sync-collection returned 410 Gone".to_string())
        }
        other => map_webdav_err(other),
    }
}

fn map_webdav_err<E: std::fmt::Display>(err: WebDavError<E>) -> ConnectorError {
    match err {
        WebDavError::Request(req_err) => {
            ConnectorError::Transient(format!("CalDAV transport error: {req_err}"))
        }
        WebDavError::BadStatusCode(status) => classify_status_code(status, &[]),
        WebDavError::PreconditionFailed(precondition) => {
            if precondition.name() == &names::VALID_SYNC_TOKEN {
                ConnectorError::CursorExpired(format!(
                    "CalDAV valid-sync-token failed: {precondition}"
                ))
            } else {
                ConnectorError::Conflict412(format!("CalDAV precondition failed: {precondition}"))
            }
        }
        WebDavError::Xml(xml_err) => {
            ConnectorError::Permanent(format!("CalDAV XML parse error: {xml_err}"))
        }
        WebDavError::InvalidInput(http_err) => {
            ConnectorError::Permanent(format!("invalid CalDAV HTTP request: {http_err}"))
        }
        WebDavError::InvalidResponse(resp_err) => {
            ConnectorError::Permanent(format!("invalid CalDAV response: {resp_err}"))
        }
    }
}

fn classify_status_code(status: StatusCode, body: &[u8]) -> ConnectorError {
    if status == StatusCode::FORBIDDEN
        && parse_dav_error_precondition(body).as_deref() == Some("valid-sync-token")
    {
        return ConnectorError::CursorExpired(
            "CalDAV valid-sync-token precondition failed".to_string(),
        );
    }
    if status == StatusCode::PRECONDITION_FAILED {
        return ConnectorError::Conflict412("CalDAV returned 412 Precondition Failed".to_string());
    }
    if status == StatusCode::GONE {
        return ConnectorError::CursorExpired("CalDAV returned 410 Gone".to_string());
    }
    if status == StatusCode::UNAUTHORIZED {
        return ConnectorError::AuthRevoked("CalDAV returned 401 Unauthorized".to_string());
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        return ConnectorError::RateLimited {
            retry_after_ms: 1000,
        };
    }
    if status.is_server_error() || status == StatusCode::REQUEST_TIMEOUT {
        return ConnectorError::Transient(format!("CalDAV server error HTTP {status}"));
    }
    ConnectorError::Permanent(format!("CalDAV HTTP error {status}"))
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[tokio::test]
    async fn well_known_cross_origin_redirect_strips_authorization_header() {
        let origin = MockServer::start().await;
        let foreign = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/.well-known/caldav"))
            .respond_with(
                ResponseTemplate::new(301)
                    .insert_header("Location", format!("{}/steal", foreign.uri())),
            )
            .mount(&origin)
            .await;

        Mock::given(method("GET"))
            .and(path("/steal"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&foreign)
            .await;

        let config = CalDavConfig {
            base_url: origin.uri(),
            auth: CalDavAuth::Bearer {
                token: Zeroizing::new("super-secret-caldav-token".to_string()),
            },
            allow_insecure_http: true,
            retry_once_on_412: false,
            aliases: Vec::new(),
            display_name: None,
        };
        let transport = CalDavTransport::new(&config).expect("transport");
        let initial_uri: Uri = origin.uri().parse().expect("uri");
        let resolved = transport
            .find_context_path_origin_safe(&initial_uri, None)
            .await
            .expect("discovery");
        assert!(
            resolved.is_none(),
            "cross-origin redirect target must not be adopted as authenticated CalDAV base"
        );

        let foreign_reqs = foreign.received_requests().await.expect("foreign requests");
        assert_eq!(foreign_reqs.len(), 1);
        assert!(
            !foreign_reqs[0].headers.contains_key("authorization"),
            "Authorization header must be stripped on cross-origin redirect"
        );
    }
}

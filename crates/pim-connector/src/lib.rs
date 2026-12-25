#![forbid(unsafe_code)]

pub mod autodiscover;
pub mod cal_store_adapter;
pub mod caldav;
pub mod coordinator;
pub mod driver;
pub mod fake;
pub mod google_api;
pub mod google_cal_oauth;
pub mod image_proxy;
pub mod imap_smtp;
pub mod invite_answer;
pub mod microsoft_graph;
pub mod store_adapter;
pub mod verify;

pub use autodiscover::{
    DEFAULT_AUTODISCOVER_TIMEOUT, DetectedProvider, DnsError, DnsResolver, MxRecord, SrvRecord,
    SystemDnsResolver, autodiscover_domain, autodiscover_domain_with_resolver,
    is_safe_discovered_hostname,
};
pub use cal_store_adapter::PimStoreCalendarAdapter;
pub use imap_smtp::normalize_app_password;
pub use invite_answer::{InviteAnswer, InviteAnswerError, answer_invite};
pub use store_adapter::PimStoreMailAdapter;
pub use verify::{
    AccountConnection, ConnectionProbeError, ConnectionProbeReport, ProbeFailure, ProbeService,
    ProbeTimeouts, verify_google_caldav_oauth, verify_google_oauth_account,
    verify_google_oauth_account_for_services,
    verify_google_oauth_account_for_services_with_endpoints, verify_imap_smtp_caldav_connection,
    verify_microsoft_graph_account_for_services,
};

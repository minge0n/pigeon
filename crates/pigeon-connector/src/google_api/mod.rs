pub mod gcal;
pub mod gmail;
pub mod http;

pub const DEFAULT_GMAIL_API_BASE_URL: &str = "https://gmail.googleapis.com";
pub const DEFAULT_GCAL_API_BASE_URL: &str = "https://www.googleapis.com/calendar/v3";

pub use gcal::{
    GoogleCalendarApiConfig, GoogleCalendarClient, GoogleCalendarConnector, GoogleCalendarEntry,
};
pub use gmail::{
    GMAIL_ALL_MAIL_REMOTE_ID, GmailApiClient, GmailApiConfig, GmailApiDriver, GmailProfile,
    GmailSendAs,
};
pub use http::{GoogleApiError, GoogleHttpClient, GoogleHttpConfig};

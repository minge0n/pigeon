//! Short phrases for what connectors, macOS, Google and Microsoft report when a connection fails.

use std::sync::LazyLock;

use pigeon_connector::driver::ConnectorError;
use pigeon_connector::{ConnectionProbeError, ProbeFailure, ProbeService};
use regex::Regex;

use crate::platform_text::host;

const EXPIRED_SIGN_IN: [&str; 3] = ["invalid_grant", "oauth token rejected", "refresh token is"];

const PHRASES: [(&[&str], &str); 6] = [
    (
        &["caldav returned 401"],
        "The calendar server refused the sign-in",
    ),
    (
        &[
            "timed out",
            "did not answer in time",
            "didn't answer in time",
            "deadline has elapsed",
        ],
        "Connection timed out",
    ),
    (
        &[
            "failed to lookup address",
            "nodename nor servname",
            "dns error",
        ],
        "Server not found",
    ),
    (
        &[
            "connection refused",
            "unreachable",
            "no route to host",
            "network is down",
            "error sending request",
        ],
        "Server unreachable",
    ),
    (
        &["certificate", "tls handshake"],
        "The secure connection failed",
    ),
    (
        &[
            "connection reset",
            "connection lost",
            "connection closed",
            "broken pipe",
            "unexpected eof",
            "unexpected end of file",
            "response read failed",
        ],
        "Connection lost",
    ),
];

const DISK_FULL: [&str; 3] = ["disk is full", "no space left", "disk quota"];
const KEYCHAIN: [&str; 2] = ["keychain", "credential vault"];
const LOCAL_STORE: [&str; 7] = [
    "sqlite",
    "constraint failed",
    "database is",
    "storage error",
    "local store",
    "corrupt stored data",
    "writer thread",
];
const REQUEST_FAILED: [&str; 3] = [
    "request failed",
    "response read failed",
    "error sending request",
];
const SLOW_DOWN: [&str; 3] = ["rate limited", "ratelimit", "too many requests"];
/// Words of a program, which no server writes in an answer for people.
const TECHNICAL: [&str; 9] = [
    "error:",
    "failure:",
    "rejection:",
    "http",
    "json",
    "::",
    "{",
    "_",
    "expected",
];

/// Says in a few words what went wrong. What a server said itself to people stays, without its
/// codes. The raw reason is in the log.
pub(crate) fn plain_problem(raw: &str) -> String {
    known_problem(raw).unwrap_or_else(|| "Sync failed".to_string())
}

/// `None` when the reason would mean nothing to the user.
pub(crate) fn known_problem(raw: &str) -> Option<String> {
    let lowercase = raw.to_lowercase();
    let says = |signs: &[&str]| signs.iter().any(|sign| lowercase.contains(sign));
    if says(&EXPIRED_SIGN_IN) {
        let provider = if says(&["microsoft"]) {
            "Microsoft"
        } else {
            "Google"
        };
        return Some(format!("{provider} sign-in expired"));
    }
    if let Some((_, phrase)) = PHRASES.iter().find(|(signs, _)| says(signs)) {
        return Some(phrase.to_string());
    }
    let is_calendar = says(&["calendar", "caldav"]);
    let phrase = if says(&DISK_FULL) {
        concat!("This ", host!(computer), "'s disk is full")
    } else if says(&KEYCHAIN) {
        concat!("Pigeon couldn't use the ", host!(vault))
    } else if says(&LOCAL_STORE) && is_calendar {
        concat!(
            "Pigeon couldn't save calendar changes on this ",
            host!(computer)
        )
    } else if says(&LOCAL_STORE) {
        concat!("Pigeon couldn't save new mail on this ", host!(computer))
    } else if says(&SLOW_DOWN) {
        "The server asked Pigeon to slow down"
    } else {
        match http_status(&lowercase) {
            Some(403) => "The server denied access",
            Some(404 | 410) if is_calendar => "A calendar wasn't found on the server",
            Some(404 | 410) => "Some mail wasn't found on the server",
            Some(429) => "The server asked Pigeon to slow down",
            Some(500..=599) => "The server had a problem",
            _ => return server_answer(raw),
        }
    };
    Some(phrase.to_string())
}

/// The code in "Google API HTTP 404 (notFound)", "CalDAV HTTP error 500" and the like.
fn http_status(lowercase: &str) -> Option<u16> {
    static STATUS: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"\bhttp(?: error| status)? (\d{3})\b").ok());
    STATUS.as_ref()?.captures(lowercase)?[1].parse().ok()
}

fn server_answer(raw: &str) -> Option<String> {
    let text = raw.trim();
    let text = match text.split_once(']') {
        Some((code, reply)) if code.starts_with('[') && !reply.trim().is_empty() => reply.trim(),
        _ => text,
    };
    let text = text.split(" (os error ").next().unwrap_or(text);
    let text = text.trim_end_matches('.').trim_end_matches("(Failure)");
    let text = text.trim_end().trim_end_matches('.');
    let lowercase = text.to_lowercase();
    let is_technical = TECHNICAL.iter().any(|sign| lowercase.contains(sign));
    (!text.is_empty() && !is_technical).then(|| text.to_string())
}

/// Whether a refused sign-in was for the calendar, which can sign in on its own.
pub(crate) fn is_calendar_sign_in(raw: &str) -> bool {
    let lowercase = raw.to_lowercase();
    lowercase.contains("caldav") || lowercase.contains("oauth")
}

/// A service that people sign in to in the browser, and what they call its two parts.
struct SignInProvider {
    name: &'static str,
    mail: &'static str,
    calendar: &'static str,
}

const GOOGLE: SignInProvider = SignInProvider {
    name: "Google",
    mail: "Gmail",
    calendar: "Google Calendar",
};
const MICROSOFT: SignInProvider = SignInProvider {
    name: "Microsoft",
    mail: "Outlook mail",
    calendar: "Outlook calendar",
};

impl SignInProvider {
    /// Why the browser part of a sign-in did not finish, and what to do next.
    fn sign_in_problem(&self, err: &ConnectorError) -> String {
        let Self {
            name,
            mail,
            calendar,
        } = self;
        let reason = err.detail().to_lowercase();
        let says = |sign: &str| reason.contains(sign);
        if says("cancelled") {
            format!("{name} sign-in was cancelled")
        } else if says("did not grant") {
            let refused = match (says("mail"), says("calendar")) {
                (true, true) => format!("{mail} and {calendar}"),
                (false, true) => calendar.to_string(),
                _ => mail.to_string(),
            };
            format!(
                "Pigeon didn't get access to {refused}. Sign in again and allow every permission."
            )
        } else if says("denied") {
            "Pigeon didn't get access. Sign in again and allow access in the browser.".to_string()
        } else if says("sign-in timed out") {
            "The sign-in in the browser took too long. Try again.".to_string()
        } else if err.is_transient() {
            self.unreachable()
        } else {
            format!("Couldn't sign in to {name}. Try again.")
        }
    }

    fn unreachable(&self) -> String {
        format!(
            "Pigeon couldn't reach {}. Check your internet connection, then try again.",
            self.name
        )
    }

    fn server_problem(&self, service: ProbeService) -> String {
        format!("{} had a problem. Try again later.", self.part(service))
    }

    fn part(&self, service: ProbeService) -> &'static str {
        match service {
            ProbeService::CalDav => self.calendar,
            ProbeService::Imap | ProbeService::Smtp => self.mail,
        }
    }
}

pub(crate) fn google_sign_in_problem(err: &ConnectorError) -> String {
    let reason = err.detail().to_lowercase();
    if reason.contains("invalid_client") || reason.contains("unauthorized_client") {
        return "Google doesn't know this OAuth client. Check its client ID and secret."
            .to_string();
    }
    GOOGLE.sign_in_problem(err)
}

pub(crate) fn microsoft_sign_in_problem(err: &ConnectorError) -> String {
    MICROSOFT.sign_in_problem(err)
}

pub(crate) fn google_connection_problem(err: &ConnectionProbeError) -> String {
    let part = GOOGLE.part(err.service);
    match &err.failure {
        ProbeFailure::SignInRejected { .. } | ProbeFailure::HttpStatus(401) => {
            format!("{part} refused access. Sign in again, or ask your administrator to allow it.")
        }
        ProbeFailure::HttpStatus(403) => {
            format!("{part} denied access. Ask your administrator to allow it.")
        }
        ProbeFailure::HttpStatus(500..=599) => GOOGLE.server_problem(err.service),
        ProbeFailure::HttpStatus(code) => {
            format!("{part} returned an unexpected response (HTTP {code}). Try again in a moment.")
        }
        ProbeFailure::NoCalendarService => {
            "Google Calendar didn't return any calendars for this account.".to_string()
        }
        ProbeFailure::UntrustedCertificate { reason } => {
            format!("Pigeon couldn't verify {part}'s security certificate because {reason}.")
        }
        ProbeFailure::NoSecureConnection => {
            format!("Pigeon couldn't start a secure connection to {part}.")
        }
        ProbeFailure::UnexpectedReply(reply) if !reply.is_empty() => {
            let lowercase = reply.to_lowercase();
            if matches!(http_status(&lowercase), Some(500..=599)) {
                GOOGLE.server_problem(err.service)
            } else if REQUEST_FAILED.iter().any(|sign| lowercase.contains(sign)) {
                GOOGLE.unreachable()
            } else if let Some(answer) = server_answer(reply) {
                format!("{part} returned an unexpected response: {answer}")
            } else {
                GOOGLE.server_problem(err.service)
            }
        }
        _ => format!("{part} didn't answer. Check your internet connection, then try again."),
    }
}

/// Microsoft Graph needs no IMAP, app password or CalDAV, which the text of the check itself is
/// about.
pub(crate) fn microsoft_connection_problem(err: &ConnectionProbeError) -> String {
    match &err.failure {
        ProbeFailure::HostNotFound
        | ProbeFailure::Refused
        | ProbeFailure::Unreachable
        | ProbeFailure::TimedOut
        | ProbeFailure::Disconnected => MICROSOFT.unreachable(),
        _ => format!(
            "Couldn't open your {}. Try again, or ask your administrator to allow it.",
            MICROSOFT.part(err.service)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_of_programs_become_short_phrases_and_server_replies_stay() {
        for (raw, plain) in [
            (
                "IMAP connection failed: Connection refused (os error 61)",
                "Server unreachable",
            ),
            (
                "IMAP connection failed: Operation timed out (os error 60)",
                "Connection timed out",
            ),
            (
                "the IMAP server did not answer in time",
                "Connection timed out",
            ),
            (
                "IMAP connection failed: failed to lookup address information: nodename nor servname provided, or not known",
                "Server not found",
            ),
            (
                "CalDAV transport error: error sending request for url (https://caldav.example.com/)",
                "Server unreachable",
            ),
            (
                "IMAP connection lost: Connection reset by peer (os error 54)",
                "Connection lost",
            ),
            (
                "IMAP TLS handshake failed: invalid peer certificate: UnknownIssuer",
                "The secure connection failed",
            ),
            (
                "Google Calendar OAuth token rejected (invalid_grant: Token has been expired or revoked.)",
                "Google sign-in expired",
            ),
            (
                "Microsoft OAuth token rejected (invalid_grant: AADSTS700082)",
                "Microsoft sign-in expired",
            ),
            ("Invalid credentials (Failure)", "Invalid credentials"),
            (
                "[AUTHENTICATIONFAILED] Invalid credentials (Failure)",
                "Invalid credentials",
            ),
            ("Something odd (os error 5)", "Something odd"),
            (
                "Too many simultaneous connections.",
                "Too many simultaneous connections",
            ),
            ("[ALERT]", "[ALERT]"),
            (
                "local store error: storage error: SQLite error: UNIQUE constraint failed: messages.id",
                concat!("Pigeon couldn't save new mail on this ", host!(computer)),
            ),
            (
                "Calendar sync failed. local store error: storage error: SQLite error: database is locked",
                concat!(
                    "Pigeon couldn't save calendar changes on this ",
                    host!(computer)
                ),
            ),
            (
                "local store error: storage error: SQLite error: database or disk is full",
                concat!("This ", host!(computer), "'s disk is full"),
            ),
            (
                "Calendar sync failed. Google API HTTP 404 (notFound): Not Found",
                "A calendar wasn't found on the server",
            ),
            (
                "Google API HTTP 403 (insufficientPermissions): Insufficient Permission",
                "The server denied access",
            ),
            (
                "Google API HTTP 403 (rateLimitExceeded): Rate Limit Exceeded",
                "The server asked Pigeon to slow down",
            ),
            (
                "rate limited; retry after 3000ms",
                "The server asked Pigeon to slow down",
            ),
            ("CalDAV HTTP error 503", "The server had a problem"),
            (
                "Google API returned HTTP 503: The service is currently unavailable.",
                "The server had a problem",
            ),
            (
                "Google API request failed: error sending request for url (https://gmail.googleapis.com/gmail/v1/users/me/profile)",
                "Server unreachable",
            ),
            (
                "Google API response read failed: error decoding response body",
                "Connection lost",
            ),
            (
                "permanent protocol rejection: unexpected token `{` at line 3",
                "Sync failed",
            ),
            ("", "Sync failed"),
        ] {
            assert_eq!(plain_problem(raw), plain, "{raw}");
        }
    }

    #[test]
    fn google_connection_problem_reports_http_status_and_tls_truthfully() {
        let probe = |service, failure| ConnectionProbeError {
            service,
            endpoint: "https://apidata.googleusercontent.com/caldav/v2/me%40example.com/user"
                .to_string(),
            failure,
        };

        let forbidden =
            google_connection_problem(&probe(ProbeService::CalDav, ProbeFailure::HttpStatus(403)));
        assert_eq!(
            forbidden,
            "Google Calendar denied access. Ask your administrator to allow it."
        );
        let refused = google_connection_problem(&probe(
            ProbeService::Imap,
            ProbeFailure::SignInRejected { server_reply: None },
        ));
        assert_eq!(
            refused,
            "Gmail refused access. Sign in again, or ask your administrator to allow it."
        );

        let not_found =
            google_connection_problem(&probe(ProbeService::CalDav, ProbeFailure::HttpStatus(404)));
        assert!(not_found.contains("HTTP 404"), "{not_found}");
        assert!(!not_found.contains("internet connection"), "{not_found}");

        let no_cal = google_connection_problem(&probe(
            ProbeService::CalDav,
            ProbeFailure::NoCalendarService,
        ));
        assert!(no_cal.contains("calendars"), "{no_cal}");
        assert!(!no_cal.contains("internet connection"), "{no_cal}");

        let tls = google_connection_problem(&probe(
            ProbeService::CalDav,
            ProbeFailure::UntrustedCertificate {
                reason: "it has expired",
            },
        ));
        assert!(tls.contains("certificate"), "{tls}");
        assert!(!tls.contains("internet connection"), "{tls}");

        let network =
            google_connection_problem(&probe(ProbeService::CalDav, ProbeFailure::TimedOut));
        assert!(network.contains("didn't answer"), "{network}");
        assert!(network.contains("internet connection"), "{network}");
    }

    #[test]
    fn a_google_check_shows_no_addresses_or_codes_when_google_fails() {
        let gmail_problem = "Gmail had a problem. Try again later.";
        let calendar_problem = "Google Calendar had a problem. Try again later.";
        let unreachable =
            "Pigeon couldn't reach Google. Check your internet connection, then try again.";
        let reply = |text: &str| ProbeFailure::UnexpectedReply(text.to_string());
        for (service, failure, expected) in [
            (
                ProbeService::Imap,
                reply("Google API returned HTTP 503: The service is currently unavailable."),
                gmail_problem,
            ),
            (
                ProbeService::CalDav,
                reply("Google API returned HTTP 503: upstream request failed"),
                calendar_problem,
            ),
            (
                ProbeService::CalDav,
                ProbeFailure::HttpStatus(502),
                calendar_problem,
            ),
            (
                ProbeService::Imap,
                reply("invalid Google API JSON response: expected value at line 1 column 1"),
                gmail_problem,
            ),
            (
                ProbeService::Imap,
                reply(
                    "Google API request failed: error sending request for url (https://gmail.googleapis.com/gmail/v1/users/me/profile)",
                ),
                unreachable,
            ),
            (
                ProbeService::CalDav,
                reply("Google API response read failed: error decoding response body"),
                unreachable,
            ),
            (
                ProbeService::Imap,
                reply("Mail service not enabled"),
                "Gmail returned an unexpected response: Mail service not enabled",
            ),
        ] {
            let problem = google_connection_problem(&ConnectionProbeError {
                service,
                endpoint: "https://gmail.googleapis.com/gmail/v1/users/me/profile".to_string(),
                failure: failure.clone(),
            });
            assert_eq!(problem, expected, "{failure:?}");
        }
    }

    #[test]
    fn a_microsoft_check_never_talks_about_passwords_and_servers() {
        let problem = |service, failure| {
            microsoft_connection_problem(&ConnectionProbeError {
                service,
                endpoint: "https://graph.microsoft.com/v1.0".to_string(),
                failure,
            })
        };
        for failure in [
            ProbeFailure::HttpStatus(403),
            ProbeFailure::SignInRejected { server_reply: None },
            ProbeFailure::UnexpectedReply("MailboxNotEnabledForRESTAPI".to_string()),
        ] {
            assert_eq!(
                problem(ProbeService::Imap, failure.clone()),
                "Couldn't open your Outlook mail. Try again, or ask your administrator to allow it."
            );
            assert_eq!(
                problem(ProbeService::CalDav, failure),
                "Couldn't open your Outlook calendar. Try again, or ask your administrator to allow it."
            );
        }
        assert_eq!(
            problem(ProbeService::Imap, ProbeFailure::TimedOut),
            "Pigeon couldn't reach Microsoft. Check your internet connection, then try again."
        );
    }

    #[test]
    fn a_failed_sign_in_says_what_to_do_and_names_no_program_error() {
        let revoked = |reason: &str| ConnectorError::AuthRevoked(reason.to_string());
        let broken = || ConnectorError::Permanent("invalid OAuth token response JSON".to_string());
        for (problem, expected) in [
            (
                google_sign_in_problem(&revoked(
                    "Google sign-in did not grant Gmail access. Check the Gmail permission and try again.",
                )),
                "Pigeon didn't get access to Gmail. Sign in again and allow every permission.",
            ),
            (
                google_sign_in_problem(&revoked(
                    "Google sign-in did not grant Google Calendar access. Check the Google Calendar permission and try again.",
                )),
                "Pigeon didn't get access to Google Calendar. Sign in again and allow every permission.",
            ),
            (
                google_sign_in_problem(&revoked(
                    "Google sign-in did not grant Gmail or Google Calendar access. Check both permissions and try again.",
                )),
                "Pigeon didn't get access to Gmail and Google Calendar. Sign in again and allow every permission.",
            ),
            (
                microsoft_sign_in_problem(&revoked(
                    "Microsoft sign-in did not grant Calendar access. Allow Calendar permissions and try again.",
                )),
                "Pigeon didn't get access to Outlook calendar. Sign in again and allow every permission.",
            ),
            (
                google_sign_in_problem(&broken()),
                "Couldn't sign in to Google. Try again.",
            ),
            (
                microsoft_sign_in_problem(&broken()),
                "Couldn't sign in to Microsoft. Try again.",
            ),
            (
                microsoft_sign_in_problem(&ConnectorError::Transient(
                    "connection reset".to_string(),
                )),
                "Pigeon couldn't reach Microsoft. Check your internet connection, then try again.",
            ),
        ] {
            assert_eq!(problem, expected);
        }
    }
}

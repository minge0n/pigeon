//! Short phrases for what connectors, macOS, Google and Microsoft report when a connection fails.

use std::sync::LazyLock;

use pigeon_connector::driver::ConnectorError;
use pigeon_connector::{ConnectionProbeError, ProbeFailure, ProbeService};
use regex::Regex;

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
        "This Mac's disk is full"
    } else if says(&KEYCHAIN) {
        "Pigeon couldn't use the Keychain"
    } else if says(&LOCAL_STORE) && is_calendar {
        "Pigeon couldn't save calendar changes on this Mac"
    } else if says(&LOCAL_STORE) {
        "Pigeon couldn't save new mail on this Mac"
    } else if says(&SLOW_DOWN) {
        "The server asked Pigeon to slow down"
    } else {
        match http_status(&lowercase) {
            Some(403) => "The server denied access",
            Some(404 | 410) if is_calendar => "A calendar was not found on the server",
            Some(404 | 410) => "Some mail was not found on the server",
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

/// Why the browser part of a Google sign-in did not finish, and what to do next.
pub(crate) fn google_sign_in_problem(err: &ConnectorError) -> String {
    let detail = err.detail();
    let lowercase = detail.to_lowercase();
    let says = |sign: &str| lowercase.contains(sign);
    if says("cancelled") {
        "Google sign-in was cancelled".to_string()
    } else if says("denied") {
        "Pigeon did not get access. Sign in again and allow access in the browser.".to_string()
    } else if says("sign-in timed out") {
        "The sign-in in the browser took too long. Try again.".to_string()
    } else if says("invalid_client") || says("unauthorized_client") {
        "Google does not know this OAuth client. Check its client ID and secret.".to_string()
    } else if err.is_transient() {
        "Pigeon could not reach Google. Check your internet connection, then try again.".to_string()
    } else {
        format!(
            "Google did not complete the sign-in: {}. Try again.",
            plain_problem(&detail)
        )
    }
}

pub(crate) fn google_connection_problem(err: &ConnectionProbeError) -> String {
    let service_name = match err.service {
        ProbeService::CalDav => "Google Calendar",
        ProbeService::Imap | ProbeService::Smtp => "Gmail",
    };

    match (err.service, &err.failure) {
        (ProbeService::CalDav, ProbeFailure::SignInRejected { .. } | ProbeFailure::HttpStatus(401)) => {
            "Google Calendar refused access. Sign in again, or ask your administrator to allow it."
                .to_string()
        }
        (ProbeService::CalDav, ProbeFailure::HttpStatus(403)) => {
            "Google Calendar denied access (HTTP 403). Check that Google Calendar and CalDAV are enabled for this account."
                .to_string()
        }
        (ProbeService::Imap | ProbeService::Smtp, ProbeFailure::SignInRejected { .. } | ProbeFailure::HttpStatus(401)) => {
            "Gmail refused access. Turn on IMAP in Gmail settings, or ask your administrator to allow it."
                .to_string()
        }
        (ProbeService::Imap | ProbeService::Smtp, ProbeFailure::HttpStatus(403)) => {
            "Gmail denied access (HTTP 403). Ask your administrator to allow it.".to_string()
        }
        (_, ProbeFailure::HttpStatus(code)) => {
            format!("{service_name} returned an unexpected response (HTTP {code}). Try again in a moment.")
        }
        (_, ProbeFailure::NoCalendarService) => {
            "Google Calendar did not return any calendars for this account.".to_string()
        }
        (_, ProbeFailure::UntrustedCertificate { reason }) => {
            format!("Pigeon could not verify {service_name}'s security certificate because {reason}.")
        }
        (_, ProbeFailure::NoSecureConnection) => {
            format!("Pigeon could not start a secure connection to {service_name}.")
        }
        (_, ProbeFailure::UnexpectedReply(reply)) if !reply.is_empty() => {
            format!("{service_name} returned an unexpected response: {reply}")
        }
        (_, _) => {
            format!("{service_name} did not answer. Check your internet connection, then try again.")
        }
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
                "Pigeon couldn't save new mail on this Mac",
            ),
            (
                "Calendar sync failed. local store error: storage error: SQLite error: database is locked",
                "Pigeon couldn't save calendar changes on this Mac",
            ),
            (
                "local store error: storage error: SQLite error: database or disk is full",
                "This Mac's disk is full",
            ),
            (
                "Calendar sync failed. Google API HTTP 404 (notFound): Not Found",
                "A calendar was not found on the server",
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
        assert!(forbidden.contains("HTTP 403"), "{forbidden}");
        assert!(!forbidden.contains("internet connection"), "{forbidden}");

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
        assert!(network.contains("did not answer"), "{network}");
        assert!(network.contains("internet connection"), "{network}");
    }
}

//! Short phrases for what connectors, macOS, Google and Microsoft report when a connection fails.

use pigeon_connector::driver::ConnectorError;
use pigeon_connector::{ConnectionProbeError, ProbeFailure, ProbeService};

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

/// Says in a few words what went wrong. What a server said itself stays, without its codes.
pub(crate) fn plain_problem(raw: &str) -> String {
    let lowercase = raw.to_lowercase();
    if EXPIRED_SIGN_IN.iter().any(|sign| lowercase.contains(sign)) {
        let provider = if lowercase.contains("microsoft") {
            "Microsoft"
        } else {
            "Google"
        };
        return format!("{provider} sign-in expired");
    }
    let known = PHRASES
        .iter()
        .find(|(signs, _)| signs.iter().any(|sign| lowercase.contains(sign)));
    if let Some((_, phrase)) = known {
        return phrase.to_string();
    }
    let text = raw.trim();
    let text = match text.split_once(']') {
        Some((code, reply)) if code.starts_with('[') && !reply.trim().is_empty() => reply.trim(),
        _ => text,
    };
    let text = text.split(" (os error ").next().unwrap_or(text);
    let text = text.trim_end_matches('.').trim_end_matches("(Failure)");
    text.trim_end().trim_end_matches('.').to_string()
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
    fn system_errors_become_short_phrases_and_server_replies_stay() {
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

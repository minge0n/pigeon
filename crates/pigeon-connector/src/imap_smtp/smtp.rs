use lettre::Address;
use lettre::address::Envelope;
use pigeon_core::mime::parse_mime_message;

use crate::driver::ConnectorError;
use crate::imap_smtp::config::{ImapAuth, ImapSmtpConfig};
use crate::imap_smtp::smtp_transport::{
    SmtpAuthOpenError, is_smtp_sign_in_rejection, open_authenticated_smtp_connection,
};

/// Drops the Bcc header from what goes over the wire. The envelope already carries those
/// recipients, and leaving the header in would show them to everyone else.
fn without_bcc_header(raw_rfc5322: &[u8]) -> Vec<u8> {
    let mut stripped = Vec::with_capacity(raw_rfc5322.len());
    let mut rest = raw_rfc5322;
    let mut is_in_bcc = false;
    while !rest.is_empty() {
        let line_len = rest
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(rest.len(), |index| index + 1);
        let (line, following) = rest.split_at(line_len);
        if matches!(line, b"\r\n" | b"\n") {
            break;
        }
        let is_continuation = matches!(line.first(), Some(b' ' | b'\t'));
        if !is_continuation {
            is_in_bcc = line
                .get(..4)
                .is_some_and(|name| name.eq_ignore_ascii_case(b"bcc:"));
        }
        if !is_in_bcc {
            stripped.extend_from_slice(line);
        }
        rest = following;
    }
    stripped.extend_from_slice(rest);
    stripped
}

pub async fn send_raw_smtp(
    config: &ImapSmtpConfig,
    auth: &ImapAuth,
    raw_rfc5322: &[u8],
) -> Result<(), ConnectorError> {
    let parsed = parse_mime_message(raw_rfc5322)
        .map_err(|err| ConnectorError::Permanent(format!("invalid RFC 5322 payload: {err}")))?;

    let from_str = parsed
        .from
        .first()
        .map(|a| a.email.as_str())
        .unwrap_or(config.account_email.as_str());
    let from_addr: Address = from_str.parse().map_err(|err| {
        ConnectorError::Permanent(format!("invalid SMTP sender '{from_str}': {err}"))
    })?;

    let mut recipients: Vec<Address> = Vec::new();
    for addr in parsed.to.iter().chain(&parsed.cc).chain(&parsed.bcc) {
        let parsed_addr: Address = addr.email.parse().map_err(|err| {
            ConnectorError::Permanent(format!("invalid SMTP recipient '{}': {err}", addr.email))
        })?;
        if !recipients.contains(&parsed_addr) {
            recipients.push(parsed_addr);
        }
    }
    if recipients.is_empty() {
        return Err(ConnectorError::Permanent(
            "SMTP send requires at least one recipient".to_string(),
        ));
    }

    let envelope = Envelope::new(Some(from_addr), recipients)
        .map_err(|err| ConnectorError::Permanent(format!("invalid SMTP envelope: {err}")))?;

    let stripped = without_bcc_header(raw_rfc5322);
    let mut conn = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        open_authenticated_smtp_connection(config, auth),
    )
    .await
    .map_err(|_| ConnectorError::Transient("SMTP connection timed out".to_string()))?
    .map_err(map_smtp_open_error)?;
    let send_res = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        conn.send(&envelope, &stripped),
    )
    .await
    .map_err(|_| ConnectorError::Transient("SMTP send timed out".to_string()))?;
    if send_res.is_ok() {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), conn.quit()).await;
        return Ok(());
    }
    conn.abort().await;
    send_res.map(|_| ()).map_err(map_smtp_error)
}

fn map_smtp_open_error(err: SmtpAuthOpenError) -> ConnectorError {
    match err {
        SmtpAuthOpenError::Smtp(err) => map_smtp_error(err),
        SmtpAuthOpenError::XOAuth2Rejected(detail) => ConnectorError::AuthRevoked(detail),
        SmtpAuthOpenError::Setup(err) => err,
    }
}

fn map_smtp_error(err: lettre::transport::smtp::Error) -> ConnectorError {
    let msg = err.to_string();
    if is_smtp_sign_in_rejection(&err) {
        ConnectorError::AuthRevoked(msg)
    } else if err.is_permanent() {
        ConnectorError::Permanent(msg)
    } else if err.is_client() {
        ConnectorError::Refused(msg)
    } else {
        ConnectorError::Transient(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bcc_recipients_stay_out_of_the_transmitted_headers() {
        let raw = b"From: a@x.co\r\nBCC: hidden@x.co,\r\n secret@x.co\r\nTo: b@x.co\r\n\r\nBcc: stays in the body\r\n";
        assert_eq!(
            without_bcc_header(raw),
            b"From: a@x.co\r\nTo: b@x.co\r\n\r\nBcc: stays in the body\r\n"
        );
        let plain = b"Subject: hi\r\n\r\nbody";
        assert_eq!(without_bcc_header(plain), plain);
    }
}

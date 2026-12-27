use super::{EmailBlock, InlineSpan};

pub(crate) fn is_reply_attribution_line(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();

    if (lower.starts_with("on ") && lower.ends_with("wrote:"))
        || lower.starts_with("-----original message-----")
        || lower.starts_with("---------- forwarded message ----------")
        || trimmed.starts_with("-----원본 메시지-----")
        || trimmed.ends_with("작성:")
        || trimmed.ends_with("님이 작성:")
    {
        return true;
    }

    let has_from = lower.contains("from:") || trimmed.contains("보낸 사람:");
    let has_sent_or_date =
        lower.contains("sent:") || lower.contains("date:") || trimmed.contains("보낸 날짜:");
    has_from && has_sent_or_date
}

pub(crate) fn is_signature_start_line(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed == "--"
        || text == "-- "
        || trimmed.starts_with("-- \n")
        || trimmed.starts_with("--\n")
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("sent from my iphone")
        || lower.starts_with("sent from my ipad")
        || lower.starts_with("sent from my mac")
        || lower.starts_with("get outlook for ")
        || trimmed.starts_with("나의 iPhone에서 보냄")
}

pub(crate) fn split_trailing_quotes_and_signatures(blocks: Vec<EmailBlock>) -> Vec<EmailBlock> {
    let mut result = Vec::with_capacity(blocks.len());
    let mut iter = blocks.into_iter().peekable();

    while let Some(block) = iter.next() {
        match block {
            EmailBlock::CollapsedQuote { .. } | EmailBlock::Signature { .. } => {
                result.push(block);
            }
            EmailBlock::Divider => {
                if iter.peek().is_some_and(block_looks_like_reply_header) {
                    let mut quoted: Vec<EmailBlock> = iter.collect();
                    let attribution = extract_leading_attribution(&mut quoted);
                    if !quoted.is_empty() || attribution.is_some() {
                        result.push(EmailBlock::CollapsedQuote {
                            attribution,
                            blocks: quoted,
                        });
                    }
                    break;
                }
                result.push(EmailBlock::Divider);
            }
            EmailBlock::Paragraph { ref spans } => {
                let text = spans_plain_text(spans);
                if is_reply_attribution_line(&text) && iter.peek().is_some() {
                    let quoted: Vec<EmailBlock> = iter.collect();
                    result.push(EmailBlock::CollapsedQuote {
                        attribution: Some(text.trim().to_string()),
                        blocks: quoted,
                    });
                    break;
                }
                if is_signature_start_line(&text) {
                    let mut sig_blocks = vec![block];
                    while let Some(next_block) = iter.peek() {
                        if matches!(next_block, EmailBlock::CollapsedQuote { .. })
                            || block_looks_like_reply_header(next_block)
                        {
                            break;
                        }
                        if let Some(b) = iter.next() {
                            sig_blocks.push(b);
                        }
                    }
                    result.push(EmailBlock::Signature { blocks: sig_blocks });
                    continue;
                }
                result.push(block);
            }
            other => result.push(other),
        }
    }

    result
}

pub(crate) fn extract_leading_attribution(blocks: &mut Vec<EmailBlock>) -> Option<String> {
    let first_text = match blocks.first()? {
        EmailBlock::Paragraph { spans } => spans_plain_text(spans),
        _ => return None,
    };
    if is_reply_attribution_line(&first_text) {
        blocks.remove(0);
        Some(first_text.trim().to_string())
    } else {
        None
    }
}

fn block_looks_like_reply_header(block: &EmailBlock) -> bool {
    match block {
        EmailBlock::Paragraph { spans } => is_reply_attribution_line(&spans_plain_text(spans)),
        EmailBlock::Blockquote { .. } | EmailBlock::CollapsedQuote { .. } => true,
        _ => false,
    }
}

pub(crate) fn spans_plain_text(spans: &[InlineSpan]) -> String {
    let mut out = String::new();
    for span in spans {
        match span {
            InlineSpan::Text { text, .. }
            | InlineSpan::Link { text, .. }
            | InlineSpan::Code { text } => out.push_str(text),
        }
    }
    out
}

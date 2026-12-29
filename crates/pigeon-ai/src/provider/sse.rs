#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

#[derive(Default)]
pub struct SseParser {
    buffer: Vec<u8>,
    current_event: Option<String>,
    current_data: Vec<String>,
}

impl SseParser {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        self.buffer.extend_from_slice(bytes);
        self.drain_complete_lines()
    }

    pub fn finish(&mut self) -> Option<SseEvent> {
        if !self.buffer.is_empty() {
            let mut raw = std::mem::take(&mut self.buffer);
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
            let line = String::from_utf8_lossy(&raw);
            self.process_line(&line);
        }
        self.flush_event()
    }

    fn drain_complete_lines(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        while let Some(newline_pos) = self.buffer.iter().position(|&b| b == b'\n') {
            let mut raw_line: Vec<u8> = self.buffer.drain(..=newline_pos).collect();
            raw_line.pop();
            if raw_line.last() == Some(&b'\r') {
                raw_line.pop();
            }
            if raw_line.is_empty() {
                if let Some(event) = self.flush_event() {
                    events.push(event);
                }
            } else {
                let line = String::from_utf8_lossy(&raw_line);
                self.process_line(&line);
            }
        }
        events
    }

    fn process_line(&mut self, line: &str) {
        if line.starts_with(':') {
            return;
        }
        let (field, raw_value) = match line.split_once(':') {
            Some((k, v)) => (k, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.current_event = Some(raw_value.to_owned()),
            "data" => self.current_data.push(raw_value.to_owned()),
            _ => {}
        }
    }

    fn flush_event(&mut self) -> Option<SseEvent> {
        if self.current_data.is_empty() && self.current_event.is_none() {
            return None;
        }
        let event = self.current_event.take();
        let data = std::mem::take(&mut self.current_data).join("\n");
        if data.is_empty() {
            return None;
        }
        Some(SseEvent { event, data })
    }
}

#[cfg(test)]
mod tests {
    use super::{SseEvent, SseParser};

    #[test]
    fn reassembles_events_split_across_tcp_chunks_and_crlf() {
        let mut parser = SseParser::default();
        assert!(parser.push(b": keep-alive\r\n").is_empty());
        assert!(
            parser
                .push(b"event: content_block_delta\r\ndata: {\"a\":")
                .is_empty()
        );
        let events = parser.push(b"1}\r\n\r\ndata: line1\ndata: line2\n\n");
        assert_eq!(
            events,
            vec![
                SseEvent {
                    event: Some("content_block_delta".to_owned()),
                    data: "{\"a\":1}".to_owned(),
                },
                SseEvent {
                    event: None,
                    data: "line1\nline2".to_owned(),
                },
            ]
        );
    }
}

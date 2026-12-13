//! SSE 帧解析。按行累积，空行派发一个事件。

use agent_core::{ModelError, ModelErrorKind};

#[derive(Debug, PartialEq)]
pub(crate) struct SseEvent {
    pub event: String,
    pub data: String,
}

#[derive(Default)]
pub(crate) struct SseParser {
    buffer: Vec<u8>,
    event: String,
    data: String,
    has_data: bool,
}

impl SseParser {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 追加一段字节。返回本次完整的帧。UTF-8 字符跨块时，只有整行到齐才解码。
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, ModelError> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some(index) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let mut line: Vec<u8> = self.buffer.drain(..=index).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let line = String::from_utf8(line).map_err(|_| {
                ModelError::new(
                    ModelErrorKind::Protocol,
                    "the provider stream is not valid UTF-8",
                )
            })?;
            self.line(&line, &mut events);
        }
        Ok(events)
    }

    fn line(&mut self, line: &str, events: &mut Vec<SseEvent>) {
        if line.is_empty() {
            if let Some(event) = self.dispatch() {
                events.push(event);
            }
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = value.to_owned(),
            "data" => {
                if self.has_data {
                    self.data.push('\n');
                }
                self.data.push_str(value);
                self.has_data = true;
            }
            _ => {}
        }
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        let has_data = std::mem::replace(&mut self.has_data, false);
        let data = std::mem::take(&mut self.data);
        let event = std::mem::take(&mut self.event);
        has_data.then_some(SseEvent { event, data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_assemble_across_chunks() {
        let mut parser = SseParser::new();
        assert!(parser.push(b"data: {\"a\":").unwrap().is_empty());
        let events = parser.push(b"1}\n\ndata: [DONE]\n\n").unwrap();

        assert_eq!(
            events,
            vec![
                SseEvent {
                    event: String::new(),
                    data: "{\"a\":1}".to_owned(),
                },
                SseEvent {
                    event: String::new(),
                    data: "[DONE]".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn multiline_data_comments_and_crlf_are_handled() {
        let mut parser = SseParser::new();
        let events = parser
            .push(b": keep-alive\r\nevent: message\r\ndata: one\r\ndata: two\r\n\r\n")
            .unwrap();

        assert_eq!(
            events,
            vec![SseEvent {
                event: "message".to_owned(),
                data: "one\ntwo".to_owned(),
            }]
        );
    }
}

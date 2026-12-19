//! Server-Sent Events (SSE) support for Cello.
//!
//! Provides streaming event support for real-time updates.

use bytes::Bytes;
use futures_util::stream::{self, Stream};
use pyo3::prelude::*;

/// Remove CR and LF characters from a single-line SSE field value to prevent
/// event/stream injection via attacker-controlled `id`/`event` fields.
#[inline]
fn strip_newlines(value: &str) -> String {
    value.replace(['\r', '\n'], "")
}

/// SSE Event structure.
#[pyclass]
#[derive(Clone, Debug)]
pub struct SseEvent {
    /// Event type (optional)
    #[pyo3(get)]
    pub event: Option<String>,

    /// Event data (required)
    #[pyo3(get)]
    pub data: String,

    /// Event ID (optional)
    #[pyo3(get)]
    pub id: Option<String>,

    /// Retry interval in milliseconds (optional)
    #[pyo3(get)]
    pub retry: Option<u32>,
}

#[pymethods]
impl SseEvent {
    /// Create a new SSE event with data.
    #[new]
    #[pyo3(signature = (data, event=None, id=None, retry=None))]
    pub fn new(data: &str, event: Option<&str>, id: Option<&str>, retry: Option<u32>) -> Self {
        SseEvent {
            event: event.map(|s| s.to_string()),
            data: data.to_string(),
            id: id.map(|s| s.to_string()),
            retry,
        }
    }

    /// Create a simple data-only event (alias for new constructor).
    #[staticmethod]
    #[pyo3(name = "data")]
    pub fn from_data(content: &str) -> Self {
        SseEvent {
            event: None,
            data: content.to_string(),
            id: None,
            retry: None,
        }
    }

    /// Create an event with type and data.
    #[staticmethod]
    #[pyo3(name = "with_event")]
    pub fn from_event(event_type: &str, content: &str) -> Self {
        SseEvent {
            event: Some(event_type.to_string()),
            data: content.to_string(),
            id: None,
            retry: None,
        }
    }

    /// Format the event as SSE text.
    pub fn to_sse_string(&self) -> String {
        let mut result = String::new();

        // SECURITY: `id` and `event` are single-line SSE fields. Strip CR/LF so an
        // attacker-controlled value cannot inject additional SSE directives/events
        // (e.g. an `id` containing "\ndata: ...") into the stream.
        if let Some(ref id) = self.id {
            result.push_str(&format!("id: {}\n", strip_newlines(id)));
        }

        if let Some(ref event) = self.event {
            result.push_str(&format!("event: {}\n", strip_newlines(event)));
        }

        if let Some(retry) = self.retry {
            result.push_str(&format!("retry: {retry}\n"));
        }

        // Data can be multi-line, each line prefixed with "data: ". EventSource
        // ends a line at \r\n, \n *or a bare \r*; `str::lines` keeps a bare
        // \r inside the line, which would let data inject `event:`/`id:` fields.
        // An event with no data (but an id/event/retry) still gets one empty
        // `data:` line so the browser dispatches it; a fully empty event (the
        // keep-alive) stays a lone blank line.
        let has_fields = self.id.is_some() || self.event.is_some() || self.retry.is_some();
        if !self.data.is_empty() || has_fields {
            for line in sse_data_lines(&self.data) {
                result.push_str("data: ");
                result.push_str(line);
                result.push('\n');
            }
        }

        // Empty line to end the event
        result.push('\n');

        result
    }
}

impl SseEvent {
    /// Convert to bytes for streaming.
    pub fn to_bytes(&self) -> Bytes {
        Bytes::from(self.to_sse_string())
    }
}

/// SSE stream builder for creating event streams.
#[pyclass]
pub struct SseStream {
    /// Events to stream
    events: Vec<SseEvent>,
}

#[pymethods]
impl SseStream {
    /// Create a new empty SSE stream.
    #[new]
    pub fn new() -> Self {
        SseStream { events: Vec::new() }
    }

    /// Add an event to the stream.
    pub fn add(&mut self, event: SseEvent) {
        self.events.push(event);
    }

    /// Add a data-only event.
    pub fn add_data(&mut self, data: &str) {
        self.events.push(SseEvent::from_data(data));
    }

    /// Add an event with type and data.
    pub fn add_event(&mut self, event_type: &str, data: &str) {
        self.events.push(SseEvent::from_event(event_type, data));
    }

    /// Get the number of events.
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Check if the stream is empty.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

impl Default for SseStream {
    fn default() -> Self {
        Self::new()
    }
}

impl SseStream {
    /// Get all events.
    pub fn events(&self) -> &[SseEvent] {
        &self.events
    }

    /// Convert to a stream of bytes for HTTP response.
    pub fn into_byte_stream(self) -> impl Stream<Item = Result<Bytes, std::io::Error>> {
        let events: Vec<_> = self.events.into_iter().map(|e| Ok(e.to_bytes())).collect();
        stream::iter(events)
    }
}

/// Split SSE data on every line terminator EventSource recognises
/// (`\r\n`, `\n`, bare `\r`). Empty data yields one empty line.
pub(crate) fn sse_data_lines(data: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = data;
    loop {
        match rest.find(['\r', '\n']) {
            Some(i) => {
                out.push(&rest[..i]);
                let skip = if rest[i..].starts_with("\r\n") { 2 } else { 1 };
                rest = &rest[i + skip..];
            }
            None => {
                out.push(rest);
                break;
            }
        }
    }
    out
}

/// Keep-alive event for SSE connections.
pub fn sse_keepalive() -> SseEvent {
    SseEvent {
        event: None,
        data: "".to_string(),
        id: None,
        retry: None,
    }
}

/// Create SSE headers for HTTP response.
pub fn sse_headers() -> Vec<(&'static str, &'static str)> {
    vec![
        ("Content-Type", "text/event-stream"),
        ("Cache-Control", "no-cache"),
        ("Connection", "keep-alive"),
        ("X-Accel-Buffering", "no"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sse_event_simple() {
        let event = SseEvent::from_data("Hello, World!");
        let sse_str = event.to_sse_string();
        assert!(sse_str.contains("data: Hello, World!"));
        assert!(sse_str.ends_with("\n\n"));
    }

    #[test]
    fn test_sse_event_with_type() {
        let event = SseEvent::from_event("message", "Test data");
        let sse_str = event.to_sse_string();
        assert!(sse_str.contains("event: message"));
        assert!(sse_str.contains("data: Test data"));
    }

    #[test]
    fn test_sse_event_full() {
        let event = SseEvent::new("data", Some("update"), Some("123"), Some(3000));
        let sse_str = event.to_sse_string();
        assert!(sse_str.contains("id: 123"));
        assert!(sse_str.contains("event: update"));
        assert!(sse_str.contains("retry: 3000"));
        assert!(sse_str.contains("data: data"));
    }

    #[test]
    fn test_sse_event_multiline() {
        let event = SseEvent::from_data("Line 1\nLine 2\nLine 3");
        let sse_str = event.to_sse_string();
        assert!(sse_str.contains("data: Line 1\n"));
        assert!(sse_str.contains("data: Line 2\n"));
        assert!(sse_str.contains("data: Line 3\n"));
    }

    #[test]
    fn test_sse_stream() {
        let mut stream = SseStream::new();
        stream.add_data("event1");
        stream.add_event("update", "event2");

        assert_eq!(stream.len(), 2);
        assert!(!stream.is_empty());
    }

    #[test]
    fn test_sse_field_injection_is_stripped() {
        // Regression: an attacker-controlled `id`/`event` containing newlines must
        // not be able to inject additional SSE directives into the stream.
        let event = SseEvent::new(
            "payload",
            Some("evt\ndata: injected"),
            Some("1\nevent: x"),
            None,
        );
        let sse_str = event.to_sse_string();
        assert!(sse_str.contains("id: 1event: x\n"));
        assert!(sse_str.contains("event: evtdata: injected\n"));
        // The injected "data:" is now part of the single-line event field, so no
        // extra data line was created: exactly one line actually starts with "data:".
        assert!(sse_str.contains("data: payload\n"));
        assert_eq!(
            sse_str.lines().filter(|l| l.starts_with("data:")).count(),
            1
        );
    }

    #[test]
    fn test_sse_bare_cr_in_data_cannot_inject() {
        let sse_str = SseEvent::from_data("ok\r\revent: admin\rdata: forged").to_sse_string();
        assert_eq!(
            sse_str,
            "data: ok\ndata: \ndata: event: admin\ndata: data: forged\n\n"
        );
        assert_eq!(sse_keepalive().to_sse_string(), "\n");
        let empty = SseEvent::new("", Some("ping"), None, None).to_sse_string();
        assert_eq!(empty, "event: ping\ndata: \n\n");
    }

    #[test]
    fn test_strip_newlines() {
        assert_eq!(strip_newlines("a\r\nb"), "ab");
        assert_eq!(strip_newlines("clean"), "clean");
    }
}

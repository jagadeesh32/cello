//! Streaming multipart parser for Cello.
//!
//! Provides:
//! - Memory-efficient multipart parsing
//! - Streaming file uploads
//! - Part-by-part iteration

use bytes::{Buf, Bytes, BytesMut};
use std::collections::HashMap;
use tokio::io::AsyncRead;

// ============================================================================
// Multipart Part
// ============================================================================

/// A single part of a multipart request.
#[derive(Debug, Clone)]
pub struct MultipartPart {
    /// Content-Disposition name
    pub name: String,
    /// Filename (if file upload)
    pub filename: Option<String>,
    /// Content-Type
    pub content_type: Option<String>,
    /// Headers for this part
    pub headers: HashMap<String, String>,
    /// Part data (for buffered parsing)
    pub data: Vec<u8>,
}

impl MultipartPart {
    /// Create new part.
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            filename: None,
            content_type: None,
            headers: HashMap::new(),
            data: Vec::new(),
        }
    }

    /// Check if this is a file upload.
    pub fn is_file(&self) -> bool {
        self.filename.is_some()
    }

    /// Get data as string.
    pub fn as_str(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.data)
    }

    /// Get data as bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    /// Get extension from filename.
    pub fn extension(&self) -> Option<String> {
        self.filename
            .as_ref()
            .and_then(|f| f.rsplit('.').next())
            .map(|e| e.to_lowercase())
    }

    /// Get the size of the data.
    pub fn size(&self) -> usize {
        self.data.len()
    }
}

// ============================================================================
// Streaming Multipart Parser
// ============================================================================

/// State of the multipart parser.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ParserState {
    /// Looking for first boundary
    Preamble,
    /// Reading part headers
    Headers,
    /// Reading part body
    Body,
    /// Finished parsing
    Done,
}

/// Streaming multipart parser.
pub struct StreamingMultipart {
    /// `--boundary`
    boundary: Vec<u8>,
    /// `\r\n--boundary`: what ends a part body (the CRLF belongs to the
    /// delimiter, so `--boundary` text inside a body does not end it).
    delimiter: Vec<u8>,
    state: ParserState,
    buffer: BytesMut,
    current_part: Option<MultipartPart>,
    parts: Vec<MultipartPart>,
}

impl StreamingMultipart {
    /// Create new streaming multipart parser.
    pub fn new(boundary: &str) -> Self {
        Self {
            boundary: format!("--{boundary}").into_bytes(),
            delimiter: format!("\r\n--{boundary}").into_bytes(),
            state: ParserState::Preamble,
            buffer: BytesMut::new(),
            current_part: None,
            parts: Vec::new(),
        }
    }

    /// Create from Content-Type header.
    /// Parses the `boundary` parameter properly (`; charset=..` after it is
    /// not part of it); a missing or empty boundary gives `None`.
    pub fn from_content_type(content_type: &str) -> Option<Self> {
        let (_, params) = content_type.split_once(';')?;
        let boundary = extract_param(params, "boundary")?;
        if boundary.is_empty() || boundary.len() > 200 {
            return None;
        }
        Some(Self::new(&boundary))
    }

    /// Feed data to the parser.
    pub fn feed(&mut self, data: &[u8]) {
        self.buffer.extend_from_slice(data);
        self.parse();
    }

    /// Parse buffered data.
    fn parse(&mut self) {
        loop {
            match self.state {
                ParserState::Preamble => {
                    if !self.skip_to_boundary() {
                        break;
                    }
                    self.state = ParserState::Headers;
                }
                ParserState::Headers => {
                    if !self.parse_headers() {
                        break;
                    }
                    self.state = ParserState::Body;
                }
                ParserState::Body => match self.parse_body() {
                    None => break,
                    // The closing delimiter (`--boundary--`) ends the body.
                    Some(true) => {
                        self.state = ParserState::Done;
                        break;
                    }
                    Some(false) => self.state = ParserState::Headers,
                },
                ParserState::Done => break,
            }
        }
    }

    /// Skip to first boundary.
    fn skip_to_boundary(&mut self) -> bool {
        if let Some(pos) = self.find_boundary() {
            // Skip boundary and CRLF
            let skip_len = pos + self.boundary.len();
            if self.buffer.len() > skip_len + 2 {
                self.buffer.advance(skip_len);
                // Skip CRLF after boundary
                if self.buffer.starts_with(b"\r\n") {
                    self.buffer.advance(2);
                }
                return true;
            }
        }
        false
    }

    /// Parse headers for current part.
    fn parse_headers(&mut self) -> bool {
        // Find end of headers (blank line)
        let header_end = match self.find_header_end() {
            Some(pos) => pos,
            None => return false,
        };

        let header_bytes = self.buffer.split_to(header_end);
        // Skip CRLF CRLF
        self.buffer.advance(4);

        let header_str = String::from_utf8_lossy(&header_bytes);
        let mut part = MultipartPart::new("");

        for line in header_str.lines() {
            if let Some(colon_pos) = line.find(':') {
                let name = line[..colon_pos].trim().to_lowercase();
                let value = line[colon_pos + 1..].trim();

                if name == "content-disposition" {
                    // Parse Content-Disposition
                    if let Some(n) = extract_param(value, "name") {
                        part.name = n;
                    }
                    if let Some(f) = extract_param(value, "filename") {
                        part.filename = Some(f);
                    }
                } else if name == "content-type" {
                    part.content_type = Some(value.to_string());
                }

                part.headers.insert(name, value.to_string());
            }
        }

        self.current_part = Some(part);
        true
    }

    /// Parse body for current part. `None` until the next delimiter has
    /// arrived; otherwise `Some(final)`, where `final` marks the closing
    /// delimiter (`--boundary--`).
    fn parse_body(&mut self) -> Option<bool> {
        let pos = find(&self.buffer, &self.delimiter)?;
        let after = pos + self.delimiter.len();
        // Need the two bytes after the delimiter (`--` or CRLF) to decide.
        if self.buffer.len() < after + 2 {
            return None;
        }
        if let Some(mut part) = self.current_part.take() {
            part.data = self.buffer[..pos].to_vec();
            self.parts.push(part);
        }
        let is_final = &self.buffer[after..after + 2] == b"--";
        self.buffer.advance(after);
        if is_final {
            // Leave `--` in place for check_final_boundary(); the epilogue
            // after it is ignored.
            return Some(true);
        }
        // Transport padding then CRLF before the next part's headers.
        while self
            .buffer
            .first()
            .is_some_and(|b| *b == b' ' || *b == b'\t')
        {
            self.buffer.advance(1);
        }
        if self.buffer.starts_with(b"\r\n") {
            self.buffer.advance(2);
        }
        Some(false)
    }

    /// Find boundary position in buffer.
    fn find_boundary(&self) -> Option<usize> {
        find(&self.buffer, &self.boundary)
    }

    /// Find end of headers (CRLF CRLF).
    fn find_header_end(&self) -> Option<usize> {
        self.buffer.windows(4).position(|w| w == b"\r\n\r\n")
    }

    /// Check for final boundary.
    #[allow(dead_code)]
    fn check_final_boundary(&self) -> bool {
        self.buffer.starts_with(b"--")
    }

    /// Get all parsed parts.
    pub fn parts(&self) -> &[MultipartPart] {
        &self.parts
    }

    /// Take all parsed parts.
    pub fn into_parts(self) -> Vec<MultipartPart> {
        self.parts
    }

    /// Check if parsing is complete.
    pub fn is_complete(&self) -> bool {
        self.state == ParserState::Done
    }

    /// Get part by name.
    pub fn get(&self, name: &str) -> Option<&MultipartPart> {
        self.parts.iter().find(|p| p.name == name)
    }

    /// Get all file parts.
    pub fn files(&self) -> Vec<&MultipartPart> {
        self.parts.iter().filter(|p| p.is_file()).collect()
    }

    /// Get all non-file parts.
    pub fn fields(&self) -> Vec<&MultipartPart> {
        self.parts.iter().filter(|p| !p.is_file()).collect()
    }
}

/// Position of `needle` in `haystack` (`None` for an empty needle, which
/// `slice::windows(0)` would panic on).
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Extract a parameter from a header value such as
/// `form-data; name="a"; filename="b.txt"`. Parameters are split on `;`
/// outside quotes and matched by their exact (case-insensitive) name, so
/// `name` never matches inside `filename=`. Quoted values may contain `;` and
/// backslash-escaped characters.
fn extract_param(value: &str, param: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Parameter name up to `=` or `;`.
        let start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b';' {
            i += 1;
        }
        let key = value[start..i].trim();
        if i >= bytes.len() || bytes[i] == b';' {
            i += 1;
            continue;
        }
        i += 1; // '='
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        let val = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut out = String::new();
            let mut chars = value[i..].char_indices();
            let mut end = value.len();
            while let Some((off, c)) = chars.next() {
                match c {
                    '\\' => {
                        if let Some((_, n)) = chars.next() {
                            out.push(n);
                        }
                    }
                    '"' => {
                        end = i + off + 1;
                        break;
                    }
                    c => out.push(c),
                }
            }
            i = end;
            // Skip to the next ';'.
            while i < bytes.len() && bytes[i] != b';' {
                i += 1;
            }
            out
        } else {
            let vstart = i;
            while i < bytes.len() && bytes[i] != b';' {
                i += 1;
            }
            value[vstart..i].trim().to_string()
        };
        i += 1; // ';'
        if key.eq_ignore_ascii_case(param) {
            return Some(val);
        }
    }
    None
}

// ============================================================================
// Streaming Part Reader
// ============================================================================

/// A streaming reader for a single multipart part.
pub struct StreamingPartReader {
    boundary: Vec<u8>,
    buffer: BytesMut,
    done: bool,
}

impl StreamingPartReader {
    /// Create new streaming part reader.
    pub fn new(boundary: &[u8]) -> Self {
        Self {
            boundary: boundary.to_vec(),
            buffer: BytesMut::new(),
            done: false,
        }
    }

    /// Feed data and get available chunk.
    pub fn feed(&mut self, data: &[u8]) -> Option<Bytes> {
        if self.done {
            return None;
        }

        self.buffer.extend_from_slice(data);

        // Look for boundary
        if let Some(pos) = self.find_boundary() {
            // Found boundary - return data before it
            self.done = true;
            let body_len = if pos >= 2 { pos - 2 } else { pos };
            Some(self.buffer.split_to(body_len).freeze())
        } else {
            // No boundary found - return buffered data minus potential boundary
            let safe_len = self.buffer.len().saturating_sub(self.boundary.len() + 2);
            if safe_len > 0 {
                Some(self.buffer.split_to(safe_len).freeze())
            } else {
                None
            }
        }
    }

    fn find_boundary(&self) -> Option<usize> {
        find(&self.buffer, &self.boundary)
    }

    /// Check if reading is complete.
    pub fn is_done(&self) -> bool {
        self.done
    }
}

// ============================================================================
// Async Multipart Parser
// ============================================================================

/// Async multipart stream.
#[allow(dead_code)]
pub struct AsyncMultipart<R> {
    reader: R,
    boundary: Vec<u8>,
    buffer: BytesMut,
}

impl<R: AsyncRead + Unpin> AsyncMultipart<R> {
    /// Create new async multipart parser.
    pub fn new(reader: R, boundary: &str) -> Self {
        Self {
            reader,
            boundary: format!("--{boundary}").into_bytes(),
            buffer: BytesMut::with_capacity(8192),
        }
    }

    /// Read next part headers.
    pub async fn next_part(&mut self) -> Option<MultipartPart> {
        // Implementation would read from async reader
        // This is a simplified placeholder
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_param() {
        let value = r#"form-data; name="file"; filename="test.txt""#;
        assert_eq!(extract_param(value, "name"), Some("file".to_string()));
        assert_eq!(
            extract_param(value, "filename"),
            Some("test.txt".to_string())
        );
    }

    #[test]
    fn test_multipart_part() {
        let mut part = MultipartPart::new("test");
        part.filename = Some("image.png".to_string());
        part.content_type = Some("image/png".to_string());
        part.data = vec![1, 2, 3];

        assert!(part.is_file());
        assert_eq!(part.extension(), Some("png".to_string()));
        assert_eq!(part.size(), 3);
    }

    #[test]
    fn test_streaming_multipart() {
        let boundary = "----WebKitFormBoundary7MA4YWxkTrZu0gW";
        let body = format!(
            "------WebKitFormBoundary7MA4YWxkTrZu0gW\r\n\
             Content-Disposition: form-data; name=\"field1\"\r\n\r\n\
             value1\r\n\
             ------WebKitFormBoundary7MA4YWxkTrZu0gW\r\n\
             Content-Disposition: form-data; name=\"file1\"; filename=\"test.txt\"\r\n\
             Content-Type: text/plain\r\n\r\n\
             file content\r\n\
             ------WebKitFormBoundary7MA4YWxkTrZu0gW--\r\n"
        );

        let mut parser = StreamingMultipart::new(boundary);
        parser.feed(body.as_bytes());

        assert!(parser.is_complete());
        assert_eq!(parser.parts().len(), 2);

        let field = parser.get("field1").unwrap();
        assert_eq!(field.as_str().unwrap(), "value1");

        let file = parser.get("file1").unwrap();
        assert!(file.is_file());
        assert_eq!(file.filename, Some("test.txt".to_string()));
        assert_eq!(file.as_str().unwrap(), "file content");
    }

    #[test]
    fn test_extract_param_exact_names() {
        let value = r#"form-data; filename="a.txt"; name="real""#;
        assert_eq!(extract_param(value, "name"), Some("real".to_string()));
        let value = r#"form-data; filename="x;name=evil.txt""#;
        assert_eq!(extract_param(value, "name"), None);
        assert_eq!(
            extract_param(value, "filename"),
            Some("x;name=evil.txt".to_string())
        );
        assert_eq!(
            extract_param(r#"a; NAME="q\"x""#, "name"),
            Some("q\"x".to_string())
        );
    }

    #[test]
    fn test_boundary_param_and_empty() {
        let p = StreamingMultipart::from_content_type(
            "multipart/form-data; boundary=abc; charset=utf-8",
        )
        .unwrap();
        assert_eq!(p.boundary, b"--abc");
        assert!(StreamingMultipart::from_content_type("multipart/form-data; boundary=").is_none());
        assert!(StreamingMultipart::from_content_type("multipart/form-data").is_none());
        // An empty boundary must not panic in `windows(0)`.
        let mut r = StreamingPartReader::new(b"");
        assert!(r.feed(b"data").is_some() || !r.is_done());
    }

    #[test]
    fn test_streaming_multipart_split_feed_and_body_dashes() {
        let body = "--b\r\nContent-Disposition: form-data; name=\"f\"\r\n\r\nx --b y\r\n--b--\r\n";
        let mut parser = StreamingMultipart::new("b");
        for chunk in body.as_bytes().chunks(3) {
            parser.feed(chunk);
        }
        assert!(parser.is_complete());
        assert_eq!(parser.parts().len(), 1);
        assert_eq!(parser.get("f").unwrap().as_str().unwrap(), "x --b y");
    }

    #[test]
    fn test_from_content_type() {
        let ct = "multipart/form-data; boundary=----WebKitFormBoundary123";
        let parser = StreamingMultipart::from_content_type(ct).unwrap();
        assert_eq!(parser.boundary, b"------WebKitFormBoundary123");
    }
}

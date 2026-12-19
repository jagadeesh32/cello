//! HTTP Response types and builders for Cello.
//!
//! This module provides:
//! - Standard HTTP responses (JSON, HTML, text, binary)
//! - Streaming responses with backpressure
//! - File responses with zero-copy sendfile
//! - XML serialization
//! - Content negotiation helpers

pub mod channel;
pub mod streaming;
pub mod xml;

use pyo3::prelude::*;
use std::collections::HashMap;
use std::path::Path;

use crate::json::python_to_json;

pub use streaming::{ChunkedBody, FileBody, StreamItem, StreamingResponse};
pub use xml::{XmlResponse, XmlSerializer};

// ============================================================================
// Response Body Types
// ============================================================================

/// Response body variants for different content types.
#[derive(Clone, Debug, Default)]
pub enum ResponseBody {
    /// Standard bytes body
    Bytes(Vec<u8>),
    /// Empty body
    #[default]
    Empty,
    /// Marker for streaming (actual stream handled separately)
    Streaming,
    /// Marker for file body (path stored in headers)
    File(String),
    /// Marker for chunked transfer
    Chunked,
    /// Body fed by a `StreamWriter` (`Response.stream_channel`)
    Channel(channel::ChannelSlot),
}

// ============================================================================
// HTTP Response
// ============================================================================

/// HTTP Response class exposed to Python.
#[pyclass]
#[derive(Clone, Debug)]
pub struct Response {
    /// HTTP status code
    #[pyo3(get, set)]
    pub status: u16,

    /// Response headers
    #[pyo3(get)]
    pub headers: HashMap<String, String>,

    /// Response body
    body: Vec<u8>,

    /// Content type
    content_type: String,

    /// Body type marker
    body_type: ResponseBody,

    /// Headers that may legitimately repeat (`Set-Cookie`). `headers` is a map,
    /// so a second `set_header("Set-Cookie", ..)` would overwrite the first;
    /// `append_header` adds here instead and every entry is sent.
    extra_headers: Vec<(String, String)>,
}

#[pymethods]
impl Response {
    /// Create a new Response.
    #[new]
    #[pyo3(signature = (body=None, status=None, headers=None, content_type=None))]
    pub fn py_new(
        body: Option<&str>,
        status: Option<u16>,
        headers: Option<HashMap<String, String>>,
        content_type: Option<&str>,
    ) -> Self {
        let ct = clean_header_value(content_type.unwrap_or("text/plain")).into_owned();
        let mut h = HashMap::with_capacity(headers.as_ref().map_or(0, |m| m.len()) + 1);
        for (k, v) in headers.unwrap_or_default() {
            let k = clean_header_name(&k);
            if !k.is_empty() {
                insert_header_ci(&mut h, &k, clean_header_value(&v).into_owned());
            }
        }
        insert_header_ci(&mut h, "Content-Type", ct.clone());

        Response {
            status: status.unwrap_or(200),
            headers: h,
            body: body.map(|s| s.as_bytes().to_vec()).unwrap_or_default(),
            content_type: ct,
            body_type: if body.is_some() {
                ResponseBody::Bytes(Vec::new())
            } else {
                ResponseBody::Empty
            },
            extra_headers: Vec::new(),
        }
    }

    /// Create a streaming response and the writer that feeds it.
    ///
    /// Returns `(response, writer)`. Return the response from the handler and
    /// keep writing with `await writer.send(chunk)` from a task on the event
    /// loop; call `writer.close()` to end it. For `text/event-stream` the SSE
    /// headers (`Cache-Control: no-cache`, `X-Accel-Buffering: no`) are set.
    #[staticmethod]
    #[pyo3(signature = (content_type="text/event-stream", status=200, buffer=64))]
    pub fn stream_channel(
        py: Python<'_>,
        content_type: &str,
        status: u16,
        buffer: usize,
    ) -> PyResult<(Self, Py<channel::StreamWriter>)> {
        let content_type = &*clean_header_value(content_type);
        let (writer, slot) = channel::channel(buffer);
        let mut headers = HashMap::new();
        headers.insert("Content-Type".to_string(), content_type.to_string());
        if content_type.starts_with("text/event-stream") {
            headers.insert("Cache-Control".to_string(), "no-cache".to_string());
            headers.insert("X-Accel-Buffering".to_string(), "no".to_string());
        }
        let response = Response {
            status,
            headers,
            body: Vec::new(),
            content_type: content_type.to_string(),
            body_type: ResponseBody::Channel(slot),
            extra_headers: Vec::new(),
        };
        Ok((response, Py::new(py, writer)?))
    }

    /// Create a JSON response.
    #[staticmethod]
    #[pyo3(signature = (data, status=None))]
    pub fn json(py: Python<'_>, data: &PyAny, status: Option<u16>) -> PyResult<Self> {
        let json_value =
            python_to_json(py, data).map_err(pyo3::exceptions::PyValueError::new_err)?;
        let body = serde_json::to_vec(&json_value)
            .map_err(|e| pyo3::exceptions::PyValueError::new_err(e.to_string()))?;

        let mut headers = HashMap::new();
        headers.insert("Content-Type".to_string(), "application/json".to_string());

        Ok(Response {
            status: status.unwrap_or(200),
            headers,
            body,
            content_type: "application/json".to_string(),
            body_type: ResponseBody::Bytes(Vec::new()),
            extra_headers: Vec::new(),
        })
    }

    /// Create a plain text response.
    #[staticmethod]
    #[pyo3(signature = (content, status=None))]
    pub fn text(content: &str, status: Option<u16>) -> Self {
        let mut headers = HashMap::new();
        headers.insert(
            "Content-Type".to_string(),
            "text/plain; charset=utf-8".to_string(),
        );

        Response {
            status: status.unwrap_or(200),
            headers,
            body: content.as_bytes().to_vec(),
            content_type: "text/plain".to_string(),
            body_type: ResponseBody::Bytes(Vec::new()),
            extra_headers: Vec::new(),
        }
    }

    /// Create an HTML response.
    #[staticmethod]
    #[pyo3(signature = (content, status=None))]
    pub fn html(content: &str, status: Option<u16>) -> Self {
        let mut headers = HashMap::new();
        headers.insert(
            "Content-Type".to_string(),
            "text/html; charset=utf-8".to_string(),
        );

        Response {
            status: status.unwrap_or(200),
            headers,
            body: content.as_bytes().to_vec(),
            content_type: "text/html".to_string(),
            body_type: ResponseBody::Bytes(Vec::new()),
            extra_headers: Vec::new(),
        }
    }

    /// Create a binary response.
    #[staticmethod]
    #[pyo3(signature = (data, content_type=None, status=None))]
    pub fn binary(data: Vec<u8>, content_type: Option<&str>, status: Option<u16>) -> Self {
        let ct =
            clean_header_value(content_type.unwrap_or("application/octet-stream")).into_owned();
        let mut headers = HashMap::new();
        headers.insert("Content-Type".to_string(), ct.clone());

        Response {
            status: status.unwrap_or(200),
            headers,
            body: data,
            content_type: ct,
            body_type: ResponseBody::Bytes(Vec::new()),
            extra_headers: Vec::new(),
        }
    }

    /// Create a file download response.
    #[staticmethod]
    #[pyo3(signature = (path, filename=None, content_type=None))]
    pub fn file(path: &str, filename: Option<&str>, content_type: Option<&str>) -> PyResult<Self> {
        let data =
            std::fs::read(path).map_err(|e| pyo3::exceptions::PyIOError::new_err(e.to_string()))?;

        let ct = content_type
            .map(|s| clean_header_value(s).into_owned())
            .unwrap_or_else(|| {
                mime_guess::from_path(path)
                    .first_or_octet_stream()
                    .to_string()
            });

        let download_name = filename.map(|s| s.to_string()).unwrap_or_else(|| {
            Path::new(path)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "download".to_string())
        });

        let mut headers = HashMap::new();
        headers.insert("Content-Type".to_string(), ct.clone());
        headers.insert(
            "Content-Disposition".to_string(),
            content_disposition_attachment(&download_name),
        );
        headers.insert("Content-Length".to_string(), data.len().to_string());

        Ok(Response {
            status: 200,
            headers,
            body: data,
            content_type: ct,
            body_type: ResponseBody::Bytes(Vec::new()),
            extra_headers: Vec::new(),
        })
    }

    /// Create a sendfile response (zero-copy).
    #[staticmethod]
    #[pyo3(signature = (path, content_type=None))]
    pub fn sendfile(path: &str, content_type: Option<&str>) -> PyResult<Self> {
        // Verify file exists
        let metadata = std::fs::metadata(path)
            .map_err(|e| pyo3::exceptions::PyIOError::new_err(e.to_string()))?;

        let ct = content_type
            .map(|s| clean_header_value(s).into_owned())
            .unwrap_or_else(|| {
                mime_guess::from_path(path)
                    .first_or_octet_stream()
                    .to_string()
            });

        let mut headers = HashMap::new();
        headers.insert("Content-Type".to_string(), ct.clone());
        headers.insert("Content-Length".to_string(), metadata.len().to_string());
        headers.insert("X-Sendfile-Path".to_string(), path.to_string());

        Ok(Response {
            status: 200,
            headers,
            body: Vec::new(),
            content_type: ct,
            body_type: ResponseBody::File(path.to_string()),
            extra_headers: Vec::new(),
        })
    }

    /// Create a file range response (partial content).
    #[staticmethod]
    #[pyo3(signature = (path, range_header, content_type=None))]
    pub fn file_range(
        path: &str,
        range_header: &str,
        content_type: Option<&str>,
    ) -> PyResult<Self> {
        let metadata = std::fs::metadata(path)
            .map_err(|e| pyo3::exceptions::PyIOError::new_err(e.to_string()))?;

        let file_size = metadata.len();
        let ct = content_type
            .map(|s| clean_header_value(s).into_owned())
            .unwrap_or_else(|| {
                mime_guess::from_path(path)
                    .first_or_octet_stream()
                    .to_string()
            });

        // Parse range header (bytes=start-end)
        let (start, end) = parse_range_header(range_header, file_size)
            .map_err(pyo3::exceptions::PyValueError::new_err)?;

        let content_length = end - start + 1;

        let mut headers = HashMap::new();
        headers.insert("Content-Type".to_string(), ct.clone());
        headers.insert("Content-Length".to_string(), content_length.to_string());
        headers.insert(
            "Content-Range".to_string(),
            format!("bytes {start}-{end}/{file_size}"),
        );
        headers.insert("Accept-Ranges".to_string(), "bytes".to_string());
        headers.insert("X-Sendfile-Path".to_string(), path.to_string());
        headers.insert("X-Sendfile-Offset".to_string(), start.to_string());
        headers.insert("X-Sendfile-Length".to_string(), content_length.to_string());

        Ok(Response {
            status: 206,
            headers,
            body: Vec::new(),
            content_type: ct,
            body_type: ResponseBody::File(path.to_string()),
            extra_headers: Vec::new(),
        })
    }

    /// Create a redirect response.
    #[staticmethod]
    #[pyo3(signature = (url, permanent=None))]
    pub fn redirect(url: &str, permanent: Option<bool>) -> Self {
        let status = if permanent.unwrap_or(false) { 301 } else { 302 };
        let mut headers = HashMap::new();
        headers.insert("Location".to_string(), clean_header_value(url).into_owned());

        Response {
            status,
            headers,
            body: Vec::new(),
            content_type: "text/plain".to_string(),
            body_type: ResponseBody::Empty,
            extra_headers: Vec::new(),
        }
    }

    /// Create a "204 No Content" response.
    #[staticmethod]
    pub fn no_content() -> Self {
        Response {
            status: 204,
            headers: HashMap::new(),
            body: Vec::new(),
            content_type: "text/plain".to_string(),
            body_type: ResponseBody::Empty,
            extra_headers: Vec::new(),
        }
    }

    /// Create a "201 Created" response.
    #[staticmethod]
    #[pyo3(signature = (data=None, location=None))]
    pub fn created(py: Python<'_>, data: Option<&PyAny>, location: Option<&str>) -> PyResult<Self> {
        let mut resp = if let Some(d) = data {
            Self::json(py, d, Some(201))?
        } else {
            Self::no_content()
        };
        resp.status = 201;

        if let Some(loc) = location {
            resp.set_header("Location", loc);
        }

        Ok(resp)
    }

    /// Create an XML response.
    #[staticmethod]
    #[pyo3(signature = (data, status=None, root_name=None))]
    pub fn xml(
        py: Python<'_>,
        data: &PyAny,
        status: Option<u16>,
        root_name: Option<&str>,
    ) -> PyResult<Self> {
        let xml_content = xml::python_to_xml(py, data, root_name.unwrap_or("root"))
            .map_err(pyo3::exceptions::PyValueError::new_err)?;

        let mut headers = HashMap::new();
        headers.insert(
            "Content-Type".to_string(),
            "application/xml; charset=utf-8".to_string(),
        );

        Ok(Response {
            status: status.unwrap_or(200),
            headers,
            body: xml_content.into_bytes(),
            content_type: "application/xml".to_string(),
            body_type: ResponseBody::Bytes(Vec::new()),
            extra_headers: Vec::new(),
        })
    }

    /// Set a response header.
    /// Strips CR and LF characters from values to prevent CRLF injection / HTTP response splitting.
    #[inline]
    pub fn set_header(&mut self, key: &str, value: &str) {
        // Strip control characters (CR, LF, null) from the value and anything
        // that is not a token character from the name (header injection).
        let key = clean_header_name(key);
        if key.is_empty() {
            return;
        }
        let sanitized = clean_header_value(value).into_owned();
        insert_header_ci(&mut self.headers, &key, sanitized);
    }

    /// Append a header without replacing an existing one of the same name
    /// (needed for multiple `Set-Cookie` headers). Same CR/LF/NUL stripping as
    /// `set_header`.
    pub fn append_header(&mut self, key: &str, value: &str) {
        let key = clean_header_name(key);
        if key.is_empty() {
            return;
        }
        let sanitized = clean_header_value(value).into_owned();
        self.extra_headers.push((key.into_owned(), sanitized));
    }

    /// Get the response body as bytes.
    pub fn body(&self) -> Vec<u8> {
        self.body.clone()
    }

    /// Get the content type.
    pub fn content_type(&self) -> String {
        self.content_type.clone()
    }

    /// Get the content length.
    #[inline]
    pub fn content_length(&self) -> usize {
        self.body.len()
    }
}

impl Response {
    /// Create a new response with status code (Rust API).
    #[inline]
    pub fn new(status: u16) -> Self {
        Response {
            status,
            headers: HashMap::new(),
            body: Vec::new(),
            content_type: "text/plain".to_string(),
            body_type: ResponseBody::Empty,
            extra_headers: Vec::new(),
        }
    }

    /// Mark the body as the contents of `path`, to be read asynchronously by
    /// the server just before the response is finished (see
    /// `server::load_deferred_body`). Keeps file I/O off the server thread.
    pub fn defer_file_body(&mut self, path: String) {
        self.body.clear();
        self.body_type = ResponseBody::File(path);
    }

    /// Path of a deferred file body, if any.
    pub fn deferred_file(&self) -> Option<&str> {
        match &self.body_type {
            ResponseBody::File(p) => Some(p.as_str()),
            _ => None,
        }
    }

    /// Appended (repeatable) headers, in insertion order.
    #[inline]
    pub fn extra_headers(&self) -> &[(String, String)] {
        &self.extra_headers
    }

    /// Remove a header by name (case-insensitive), from both the map and the
    /// appended list.
    pub fn remove_header(&mut self, key: &str) {
        self.headers.retain(|k, _| !k.eq_ignore_ascii_case(key));
        self.extra_headers
            .retain(|(k, _)| !k.eq_ignore_ascii_case(key));
    }

    /// Get a header value by name (case-insensitive).
    pub fn header(&self, key: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    /// The channel feeding a streaming body, if this response has one.
    pub fn stream_slot(&self) -> Option<&channel::ChannelSlot> {
        match &self.body_type {
            ResponseBody::Channel(slot) => Some(slot),
            _ => None,
        }
    }

    /// `True` when the body is not in `body_bytes()` but streamed by the
    /// server (a deferred file or a channel). Middleware that rewrites or
    /// stores bodies (compression, ETag, cache) must leave these alone.
    #[inline]
    pub fn has_streamed_body(&self) -> bool {
        matches!(
            self.body_type,
            ResponseBody::File(_) | ResponseBody::Channel(_)
        )
    }

    /// Get the body bytes (internal use).
    #[inline]
    pub fn body_bytes(&self) -> &[u8] {
        &self.body
    }

    /// Set the body (internal use).
    #[inline]
    pub fn set_body(&mut self, body: Vec<u8>) {
        self.body = body;
        self.body_type = ResponseBody::Bytes(Vec::new());
    }

    /// Get body type.
    #[inline]
    pub fn body_type(&self) -> &ResponseBody {
        &self.body_type
    }

    /// Check if this is a streaming response.
    #[inline]
    pub fn is_streaming(&self) -> bool {
        matches!(
            self.body_type,
            ResponseBody::Streaming | ResponseBody::Channel(_)
        )
    }

    /// Check if this is a file response.
    #[inline]
    pub fn is_file(&self) -> bool {
        matches!(self.body_type, ResponseBody::File(_))
    }

    /// Check if this is a chunked response.
    #[inline]
    pub fn is_chunked(&self) -> bool {
        matches!(self.body_type, ResponseBody::Chunked)
    }

    /// Mark as streaming response.
    pub fn set_streaming(&mut self) {
        self.body_type = ResponseBody::Streaming;
        self.headers
            .insert("Transfer-Encoding".to_string(), "chunked".to_string());
    }

    /// Mark as chunked response.
    pub fn set_chunked(&mut self) {
        self.body_type = ResponseBody::Chunked;
        self.headers
            .insert("Transfer-Encoding".to_string(), "chunked".to_string());
    }

    /// Create a response from JSON value (internal use).
    #[inline]
    pub fn from_json_value(value: serde_json::Value, status: u16) -> Self {
        let body = match serde_json::to_vec(&value) {
            Ok(b) => b,
            // Never answer 200 with an empty body when serialization failed.
            Err(_) => return Response::error(500, "Internal Server Error"),
        };
        // PERF: Pre-allocate with known capacity (1 Content-Type header)
        let mut headers = HashMap::with_capacity(1);
        headers.insert("Content-Type".to_string(), "application/json".to_string());

        Response {
            status,
            headers,
            body,
            content_type: "application/json".to_string(),
            body_type: ResponseBody::Bytes(Vec::new()),
            extra_headers: Vec::new(),
        }
    }

    /// PERF: Create a response from pre-serialized JSON bytes (skips serde_json::to_vec).
    #[inline]
    pub fn from_json_bytes(body: Vec<u8>, status: u16) -> Self {
        let mut headers = HashMap::with_capacity(1);
        headers.insert("Content-Type".to_string(), "application/json".to_string());

        Response {
            status,
            headers,
            body,
            content_type: "application/json".to_string(),
            body_type: ResponseBody::Bytes(Vec::new()),
            extra_headers: Vec::new(),
        }
    }

    /// Create an error response (internal use).
    #[inline]
    pub fn error(status: u16, message: &str) -> Self {
        let body = serde_json::json!({
            "error": message,
            "status": status
        });
        Self::from_json_value(body, status)
    }

    /// Create a 400 Bad Request response.
    pub fn bad_request(message: &str) -> Self {
        Self::error(400, message)
    }

    /// Create a 401 Unauthorized response.
    pub fn unauthorized(message: &str) -> Self {
        Self::error(401, message)
    }

    /// Create a 403 Forbidden response.
    pub fn forbidden(message: &str) -> Self {
        Self::error(403, message)
    }

    /// Create a 404 Not Found response.
    pub fn not_found(message: &str) -> Self {
        Self::error(404, message)
    }

    /// Create a 500 Internal Server Error response.
    pub fn internal_error(message: &str) -> Self {
        Self::error(500, message)
    }
}

// ============================================================================
// Helper Functions
// ============================================================================

/// A header value with CR, LF and NUL removed (response splitting / header
/// injection). Borrows when there is nothing to strip.
#[inline]
pub(crate) fn clean_header_value(value: &str) -> std::borrow::Cow<'_, str> {
    if value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        std::borrow::Cow::Owned(
            value
                .chars()
                .filter(|c| *c != '\r' && *c != '\n' && *c != '\0')
                .collect(),
        )
    } else {
        std::borrow::Cow::Borrowed(value)
    }
}

/// A header name reduced to RFC 9110 token characters (anything else —
/// spaces, colons, CR/LF — is dropped). Borrows when already valid.
#[inline]
pub(crate) fn clean_header_name(name: &str) -> std::borrow::Cow<'_, str> {
    fn tchar(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
    }
    if name.bytes().all(tchar) {
        std::borrow::Cow::Borrowed(name)
    } else {
        std::borrow::Cow::Owned(
            name.chars()
                .filter(|c| c.is_ascii() && tchar(*c as u8))
                .collect(),
        )
    }
}

/// `Content-Disposition: attachment` for `name`: a quoted ASCII fallback with
/// `"` and `\` escaped (non-ASCII and control characters become `_`), plus an
/// RFC 5987 `filename*` carrying the exact UTF-8 name when it is not plain ASCII.
pub(crate) fn content_disposition_attachment(name: &str) -> String {
    let mut fallback = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            '"' | '\\' => {
                fallback.push('\\');
                fallback.push(c);
            }
            c if c.is_ascii() && !c.is_ascii_control() => fallback.push(c),
            _ => fallback.push('_'),
        }
    }
    let mut value = format!("attachment; filename=\"{fallback}\"");
    if name.chars().any(|c| !c.is_ascii() || c.is_ascii_control()) {
        let clean: String = name.chars().filter(|c| !c.is_control()).collect();
        value.push_str("; filename*=UTF-8''");
        value.push_str(&urlencoding::encode(&clean));
    }
    value
}

/// Insert into a header map replacing any entry whose name differs only in
/// case, so `set_header("content-type", ..)` cannot leave a second
/// `Content-Type` behind.
#[inline]
pub(crate) fn insert_header_ci(headers: &mut HashMap<String, String>, key: &str, value: String) {
    if let Some(slot) = headers.get_mut(key) {
        *slot = value;
        return;
    }
    if headers.keys().any(|k| k.eq_ignore_ascii_case(key)) {
        headers.retain(|k, _| !k.eq_ignore_ascii_case(key));
    }
    headers.insert(key.to_string(), value);
}

/// Parse HTTP Range header.
fn parse_range_header(header: &str, file_size: u64) -> Result<(u64, u64), String> {
    // Format: bytes=start-end or bytes=start- or bytes=-suffix
    let header = header.trim();
    if !header.starts_with("bytes=") {
        return Err("Invalid range header format".to_string());
    }

    // A zero-length resource has no satisfiable byte range. Guard here so the
    // `file_size - 1` below cannot underflow (which panics in debug and wraps to
    // u64::MAX in release).
    if file_size == 0 {
        return Err("Range not satisfiable".to_string());
    }

    let range = &header[6..];
    let parts: Vec<&str> = range.split('-').collect();

    if parts.len() != 2 {
        return Err("Invalid range format".to_string());
    }

    if parts[0].is_empty() {
        // Suffix range: -500 means the last 500 bytes (the whole file if it is
        // shorter). `parts[1]` is the length, not an end offset.
        let suffix: u64 = parts[1].parse().map_err(|_| "Invalid suffix range")?;
        if suffix == 0 {
            return Err("Range not satisfiable".to_string());
        }
        return Ok((file_size.saturating_sub(suffix), file_size - 1));
    }
    let start: u64 = parts[0].parse().map_err(|_| "Invalid start range")?;

    let end = if parts[1].is_empty() {
        file_size - 1
    } else {
        parts[1].parse().map_err(|_| "Invalid end range")?
    };

    if start > end || end >= file_size {
        return Err("Range not satisfiable".to_string());
    }

    Ok((start, end))
}

/// Get content type for Accept header negotiation.
///
/// `q=0` marks a type as not acceptable (RFC 9110 §12.4.2): it is never
/// chosen, not even through a wildcard. `type/*` matches only that top-level
/// type (`text/*` does not match `textfoo/bar`).
pub fn negotiate_content_type(accept: &str, available: &[&str]) -> Option<String> {
    let parsed: Vec<(&str, f32)> = accept
        .split(',')
        .filter_map(|part| {
            let mut iter = part.trim().split(';');
            let media_type = iter.next()?.trim();
            if media_type.is_empty() {
                return None;
            }
            let quality: f32 = iter
                .find_map(|p| {
                    let p = p.trim();
                    p.strip_prefix("q=").map(|q| q.parse().unwrap_or(0.0))
                })
                .unwrap_or(1.0);
            Some((media_type, quality))
        })
        .collect();
    let rejected = |avail: &str| {
        parsed
            .iter()
            .any(|(t, q)| *q <= 0.0 && t.eq_ignore_ascii_case(avail))
    };
    let mut accepted: Vec<(&str, f32)> = parsed.iter().copied().filter(|(_, q)| *q > 0.0).collect();

    // Sort by quality (highest first); the sort is stable, so ties keep order.
    accepted.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    for (media_type, _) in accepted {
        if media_type == "*/*" {
            return available
                .iter()
                .find(|a| !rejected(a))
                .map(|s| s.to_string());
        }
        if let Some(avail) = available
            .iter()
            .find(|a| a.eq_ignore_ascii_case(media_type))
        {
            return Some(avail.to_string());
        }
        if let Some(type_part) = media_type.strip_suffix("/*") {
            for avail in available {
                let same_type = avail
                    .split_once('/')
                    .is_some_and(|(t, _)| t.eq_ignore_ascii_case(type_part));
                if same_type && !rejected(avail) {
                    return Some(avail.to_string());
                }
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_range_header() {
        assert_eq!(parse_range_header("bytes=0-499", 1000), Ok((0, 499)));
        assert_eq!(parse_range_header("bytes=500-", 1000), Ok((500, 999)));
        assert_eq!(parse_range_header("bytes=-100", 1000), Ok((900, 999)));
        assert_eq!(parse_range_header("bytes=-600", 1000), Ok((400, 999)));
        assert_eq!(parse_range_header("bytes=-5000", 1000), Ok((0, 999)));
        assert!(parse_range_header("bytes=-0", 1000).is_err());
        assert!(parse_range_header("bytes=500-400", 1000).is_err());
        assert!(parse_range_header("invalid", 1000).is_err());
    }

    #[test]
    fn test_parse_range_header_zero_length_file() {
        // Regression: a 0-byte file must not underflow `file_size - 1` (panic in
        // debug / wrap to u64::MAX in release); every range is unsatisfiable.
        assert!(parse_range_header("bytes=0-", 0).is_err());
        assert!(parse_range_header("bytes=-100", 0).is_err());
        assert!(parse_range_header("bytes=0-0", 0).is_err());
    }

    #[test]
    fn test_parse_range_header_out_of_bounds() {
        assert!(parse_range_header("bytes=0-1000", 1000).is_err());
        assert!(parse_range_header("bytes=1000-1001", 1000).is_err());
    }

    #[test]
    fn test_negotiate_content_type() {
        let available = &["application/json", "text/html", "text/plain"];

        assert_eq!(
            negotiate_content_type("application/json", available),
            Some("application/json".to_string())
        );

        assert_eq!(
            negotiate_content_type("text/html, application/json;q=0.9", available),
            Some("text/html".to_string())
        );

        assert_eq!(
            negotiate_content_type("*/*", available),
            Some("application/json".to_string())
        );

        assert_eq!(
            negotiate_content_type("text/*", available),
            Some("text/html".to_string())
        );
    }

    #[test]
    fn test_negotiate_q_zero_and_type_boundary() {
        let available = &["application/json", "text/html"];
        assert_eq!(
            negotiate_content_type("application/json;q=0", available),
            None
        );
        assert_eq!(
            negotiate_content_type("application/json;q=0, */*", available),
            Some("text/html".to_string())
        );
        assert_eq!(negotiate_content_type("text/*", &["textfoo/bar"]), None);
        assert_eq!(
            negotiate_content_type("text/*;q=0.5", &["textfoo/bar", "text/csv"]),
            Some("text/csv".to_string())
        );
    }

    #[test]
    fn test_header_sanitizing() {
        let mut r = Response::redirect("/a\r\nSet-Cookie: x=1", None);
        assert_eq!(r.header("Location"), Some("/aSet-Cookie: x=1"));
        r.set_header("X-Bad\r\nName", "v");
        assert_eq!(r.header("X-BadName"), Some("v"));
        r.set_header(": \r\n", "v");
        assert!(r.headers.keys().all(|k| !k.is_empty()));
        let b = Response::binary(vec![], Some("text/plain\r\nX: y"), None);
        assert_eq!(b.header("content-type"), Some("text/plainX: y"));
        let p = Response::py_new(
            None,
            None,
            Some([("X-A\n".to_string(), "1\r\n2".to_string())].into()),
            Some("a\nb"),
        );
        assert_eq!(p.header("X-A"), Some("12"));
        assert_eq!(p.header("Content-Type"), Some("ab"));
    }

    #[test]
    fn test_set_header_is_case_insensitive() {
        let mut r = Response::text("x", None);
        r.set_header("content-type", "application/json");
        let n = r
            .headers
            .keys()
            .filter(|k| k.eq_ignore_ascii_case("content-type"))
            .count();
        assert_eq!(n, 1);
        assert_eq!(r.header("Content-Type"), Some("application/json"));
    }

    #[test]
    fn test_content_disposition_escaping() {
        assert_eq!(
            content_disposition_attachment("a\"b\\c.txt"),
            "attachment; filename=\"a\\\"b\\\\c.txt\""
        );
        let v = content_disposition_attachment("r\u{e9}sum\u{e9}\r\n.pdf");
        assert!(
            v.starts_with(
                "attachment; filename=\"r_sum___.pdf\"; filename*=UTF-8''r%C3%A9sum%C3%A9.pdf"
            ),
            "{v}"
        );
        assert!(!v.contains('\r') && !v.contains('\n'));
    }

    #[test]
    fn test_channel_is_streaming() {
        pyo3::prepare_freethreaded_python();
        Python::with_gil(|py| {
            let (r, _w) = Response::stream_channel(py, "text/plain\r\nX: y", 200, 4).unwrap();
            assert!(r.is_streaming());
            assert_eq!(r.header("Content-Type"), Some("text/plainX: y"));
        });
    }

    #[test]
    fn test_response_body_types() {
        let mut resp = Response::new(200);
        assert!(matches!(resp.body_type(), ResponseBody::Empty));

        resp.set_body(b"hello".to_vec());
        assert!(matches!(resp.body_type(), ResponseBody::Bytes(_)));

        resp.set_streaming();
        assert!(resp.is_streaming());

        let mut resp2 = Response::new(200);
        resp2.set_chunked();
        assert!(resp2.is_chunked());
    }
}

//! LLM provider clients: request building, streaming, retries and stream
//! parsing, all in Rust with no GIL held.
//!
//! Every provider speaks one neutral format, so agent code does not change
//! when the provider does.
//!
//! **Request** (from Python):
//! `{model, max_tokens, system?, temperature?, messages, tools?, tool_choice?, extra?}`
//! where each message is `{role: "user"|"assistant", content: str | [block]}`
//! and a block is one of
//! `{"type":"text","text"}`,
//! `{"type":"tool_call","id","name","input"}` (assistant),
//! `{"type":"tool_result","tool_call_id","content","is_error"}` (user).
//! Any other block is passed through to providers that understand it.
//!
//! **Message** (the final result):
//! `{id, model, content: [block], stop_reason, usage: {input_tokens, output_tokens, ...}}`
//! with `stop_reason` one of `end_turn`, `tool_use`, `max_tokens`,
//! `stop_sequence`, `refusal`, `pause_turn`.
//!
//! **Stream events**: `{"type":"text_delta","text"}`,
//! `{"type":"tool_call_start","id","name"}`, and finally
//! `{"type":"message_end","message": <Message>}`.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

/// Which wire protocol a provider speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Anthropic Messages API (`POST /v1/messages`).
    Anthropic,
    /// OpenAI Chat Completions, and the many servers compatible with it
    /// (vLLM, Ollama, LM Studio, OpenRouter, ...): `POST {base}/chat/completions`.
    OpenAI,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Kind> {
        match s.to_ascii_lowercase().as_str() {
            "anthropic" | "claude" => Some(Kind::Anthropic),
            "openai" | "openai-compatible" | "openai_compatible" => Some(Kind::OpenAI),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Anthropic => "anthropic",
            Kind::OpenAI => "openai",
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Kind::Anthropic => "https://api.anthropic.com",
            Kind::OpenAI => "https://api.openai.com/v1",
        }
    }
}

/// A provider failure. Never contains the API key.
#[derive(Debug, Clone)]
pub struct ProviderError {
    pub message: String,
    pub status: Option<u16>,
    pub retryable: bool,
}

impl ProviderError {
    fn new(message: impl Into<String>) -> Self {
        ProviderError {
            message: message.into(),
            status: None,
            retryable: false,
        }
    }
}

/// One configured provider endpoint.
pub struct Provider {
    pub kind: Kind,
    pub base_url: String,
    api_key: String,
    pub max_retries: u32,
    headers: Vec<(String, String)>,
    client: reqwest::Client,
}

impl Provider {
    pub fn new(
        kind: Kind,
        api_key: String,
        base_url: Option<String>,
        timeout: Duration,
        max_retries: u32,
        headers: Vec<(String, String)>,
    ) -> Result<Self, ProviderError> {
        // No redirects: reqwest strips only `Authorization`/`Cookie` on a
        // cross-host redirect, so `x-api-key` and custom credential headers
        // would be forwarded to wherever a 3xx points.
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| ProviderError::new(format!("could not build HTTP client: {e}")))?;
        let base_url = base_url
            .unwrap_or_else(|| kind.default_base_url().to_string())
            .trim_end_matches('/')
            .to_string();
        Ok(Provider {
            kind,
            base_url,
            api_key,
            max_retries,
            headers,
            client,
        })
    }

    fn endpoint(&self) -> String {
        match self.kind {
            Kind::Anthropic => {
                if self.base_url.ends_with("/v1") {
                    format!("{}/messages", self.base_url)
                } else {
                    format!("{}/v1/messages", self.base_url)
                }
            }
            Kind::OpenAI => format!("{}/chat/completions", self.base_url),
        }
    }

    /// Send the request (retrying transient failures before any output was
    /// received) and parse the stream. Deltas go to `events` when given; the
    /// final neutral message is returned.
    pub async fn run(
        &self,
        request: &Value,
        events: Option<&mpsc::Sender<Value>>,
    ) -> Result<Value, ProviderError> {
        let body = match self.kind {
            Kind::Anthropic => anthropic_body(request)?,
            Kind::OpenAI => openai_body(request)?,
        };
        let body = serde_json::to_vec(&body).map_err(|e| ProviderError::new(e.to_string()))?;
        let mut resp = self.send_with_retries(body).await?;

        let mut acc = Accumulator::new(self.kind);
        let mut parser = SseParser::default();
        loop {
            let chunk = resp.chunk().await.map_err(|e| ProviderError {
                message: format!("stream interrupted: {e}"),
                status: None,
                retryable: false,
            })?;
            let Some(chunk) = chunk else {
                // A last event without the closing blank line still counts.
                for (event, data) in parser.finish() {
                    for out in acc.handle(&event, &data)? {
                        if let Some(tx) = events {
                            if tx.send(out).await.is_err() {
                                return Err(ProviderError::new("stream consumer closed"));
                            }
                        }
                    }
                }
                break;
            };
            let events_in_chunk = parser.feed(&chunk);
            if parser.pending_len() > MAX_SSE_EVENT {
                return Err(ProviderError::new("stream event exceeds the size limit"));
            }
            for (event, data) in events_in_chunk {
                for out in acc.handle(&event, &data)? {
                    if let Some(tx) = events {
                        // The consumer went away: stop reading the stream.
                        if tx.send(out).await.is_err() {
                            return Err(ProviderError::new("stream consumer closed"));
                        }
                    }
                }
                if acc.done {
                    break;
                }
            }
            if acc.done {
                break;
            }
        }
        acc.finish()
    }

    async fn send_with_retries(&self, body: Vec<u8>) -> Result<reqwest::Response, ProviderError> {
        let mut attempt: u32 = 0;
        loop {
            let mut req = self
                .client
                .post(self.endpoint())
                .header("content-type", "application/json")
                .header("accept", "text/event-stream");
            req = match self.kind {
                Kind::Anthropic => req
                    .header("x-api-key", &self.api_key)
                    .header("anthropic-version", "2023-06-01"),
                Kind::OpenAI => {
                    if self.api_key.is_empty() {
                        req
                    } else {
                        req.header("authorization", format!("Bearer {}", self.api_key))
                    }
                }
            };
            // Custom headers replace the defaults of the same name instead of
            // adding a second value.
            let mut custom = reqwest::header::HeaderMap::new();
            for (k, v) in &self.headers {
                let name = reqwest::header::HeaderName::from_bytes(k.as_bytes())
                    .map_err(|e| ProviderError::new(format!("invalid header name {k:?}: {e}")))?;
                let value = reqwest::header::HeaderValue::from_str(v).map_err(|e| {
                    ProviderError::new(format!("invalid value for header {k:?}: {e}"))
                })?;
                custom.insert(name, value);
            }
            req = req.headers(custom);
            let result = req.body(body.clone()).send().await;
            let err = match result {
                Ok(resp) if resp.status().is_success() => return Ok(resp),
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let wait = retry_after(resp.headers());
                    let text = read_capped(resp, MAX_ERROR_BODY).await;
                    let err = ProviderError {
                        message: format!(
                            "{} API error {status}: {}",
                            self.kind.name(),
                            error_message(&text)
                        ),
                        status: Some(status),
                        retryable: matches!(status, 408 | 409 | 429 | 500 | 502 | 503 | 504 | 529),
                    };
                    (err, wait)
                }
                Err(e) => {
                    // A request that could not be built (bad URL, ...) fails
                    // the same way every time: do not retry it.
                    let retryable = !e.is_builder();
                    let msg = if e.is_timeout() {
                        "request timed out"
                    } else if e.is_connect() {
                        "could not connect"
                    } else if e.is_builder() {
                        "invalid request (check base_url)"
                    } else {
                        "request failed"
                    };
                    (
                        ProviderError {
                            message: format!("{} {msg} ({})", self.kind.name(), self.base_url),
                            status: None,
                            retryable,
                        },
                        None,
                    )
                }
            };
            let (err, wait) = err;
            if !err.retryable || attempt >= self.max_retries {
                return Err(err);
            }
            let backoff = wait.unwrap_or_else(|| backoff(attempt));
            tokio::time::sleep(backoff).await;
            attempt += 1;
        }
    }
}

/// Exponential backoff with jitter: ~0.5 s, 1 s, 2 s ... capped at 8 s.
fn backoff(attempt: u32) -> Duration {
    let base = 0.5_f64 * 2f64.powi(attempt.min(4) as i32);
    let jitter = rand::random::<f64>() * 0.25 * base;
    Duration::from_secs_f64((base + jitter).min(8.0))
}

/// `retry-after-ms` / `retry-after` (seconds), capped at 60 s.
///
/// Non-finite values (`NaN`, `inf`) are ignored: `Duration::from_secs_f64`
/// panics on them, and with `panic = "abort"` a hostile or buggy upstream
/// could otherwise kill the worker process.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    fn secs(v: f64) -> Option<Duration> {
        v.is_finite()
            .then(|| Duration::from_secs_f64(v.clamp(0.0, 60.0)))
    }
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
    {
        if let Some(d) = secs(ms / 1000.0) {
            return Some(d);
        }
    }
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .and_then(secs)
}

/// The provider's error message from an error body, or a trimmed copy of it.
fn error_message(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        let err = v.get("error").unwrap_or(&v);
        let msg = err.get("message").and_then(|m| m.as_str());
        let kind = err.get("type").and_then(|m| m.as_str());
        match (kind, msg) {
            (Some(k), Some(m)) => return format!("{k}: {m}"),
            (None, Some(m)) => return m.to_string(),
            _ => {}
        }
    }
    let trimmed: String = body.chars().take(300).collect();
    if trimmed.is_empty() {
        "no details".into()
    } else {
        trimmed
    }
}

// ── Request bodies ───────────────────────────────────────────────────────────

fn messages_of(request: &Value) -> Result<&Vec<Value>, ProviderError> {
    request
        .get("messages")
        .and_then(|m| m.as_array())
        .ok_or_else(|| ProviderError::new("request.messages must be a list"))
}

fn blocks(content: &Value) -> Vec<Value> {
    match content {
        Value::String(s) => vec![json!({"type": "text", "text": s})],
        Value::Array(a) => a.clone(),
        Value::Null => vec![],
        other => vec![json!({"type": "text", "text": other.to_string()})],
    }
}

fn copy_common(request: &Value, out: &mut Map<String, Value>) {
    for key in ["model", "temperature", "top_p"] {
        if let Some(v) = request.get(key) {
            if !v.is_null() {
                out.insert(key.into(), v.clone());
            }
        }
    }
}

/// Merge `extra` into the provider body. A `null` value removes a default
/// field (e.g. `{"stream_options": None}` for an OpenAI-compatible server that
/// rejects it). `stream` cannot be changed: the client always parses a stream.
fn merge_extra(request: &Value, out: &mut Map<String, Value>) {
    if let Some(Value::Object(extra)) = request.get("extra") {
        for (k, v) in extra {
            if k == "stream" {
                continue;
            }
            if v.is_null() {
                out.remove(k);
            } else {
                out.insert(k.clone(), v.clone());
            }
        }
    }
}

/// Neutral request → Anthropic Messages API body.
pub fn anthropic_body(request: &Value) -> Result<Value, ProviderError> {
    let mut out = Map::new();
    copy_common(request, &mut out);
    out.insert(
        "max_tokens".into(),
        request
            .get("max_tokens")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(json!(4096)),
    );
    if let Some(system) = request.get("system").filter(|s| !s.is_null()) {
        out.insert("system".into(), system.clone());
    }
    if let Some(stop) = request.get("stop").filter(|s| !s.is_null()) {
        out.insert("stop_sequences".into(), stop.clone());
    }
    let mut messages = Vec::new();
    for m in messages_of(request)? {
        let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("user");
        let content: Vec<Value> = blocks(m.get("content").unwrap_or(&Value::Null))
            .into_iter()
            .map(|b| match b.get("type").and_then(|t| t.as_str()) {
                Some("tool_call") => json!({
                    "type": "tool_use",
                    "id": b.get("id").cloned().unwrap_or(Value::Null),
                    "name": b.get("name").cloned().unwrap_or(Value::Null),
                    "input": b.get("input").cloned().filter(|v| v.is_object()).unwrap_or(json!({})),
                }),
                Some("tool_result") => json!({
                    "type": "tool_result",
                    "tool_use_id": b.get("tool_call_id").cloned().unwrap_or(Value::Null),
                    "content": b.get("content").cloned().unwrap_or(json!("")),
                    "is_error": b.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false),
                }),
                _ => b,
            })
            .collect();
        messages.push(json!({"role": role, "content": content}));
    }
    out.insert("messages".into(), Value::Array(messages));
    if let Some(Value::Array(tools)) = request.get("tools") {
        if !tools.is_empty() {
            let tools: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.get("name").cloned().unwrap_or(Value::Null),
                        "description": t.get("description").cloned().unwrap_or(json!("")),
                        "input_schema": t.get("input_schema").cloned().unwrap_or(json!({"type": "object"})),
                    })
                })
                .collect();
            out.insert("tools".into(), Value::Array(tools));
            if let Some(choice) = request.get("tool_choice").filter(|c| !c.is_null()) {
                let choice = match choice {
                    Value::String(s) if s == "any" || s == "required" => json!({"type": "any"}),
                    Value::String(s) if s == "none" => json!({"type": "none"}),
                    Value::String(_) => json!({"type": "auto"}),
                    Value::Object(o) if o.contains_key("name") => {
                        json!({"type": "tool", "name": o["name"]})
                    }
                    other => other.clone(),
                };
                out.insert("tool_choice".into(), choice);
            }
        }
    }
    out.insert("stream".into(), json!(true));
    merge_extra(request, &mut out);
    Ok(Value::Object(out))
}

/// Neutral request → OpenAI Chat Completions body.
pub fn openai_body(request: &Value) -> Result<Value, ProviderError> {
    let mut out = Map::new();
    copy_common(request, &mut out);
    if let Some(mt) = request.get("max_tokens").filter(|v| !v.is_null()) {
        out.insert("max_tokens".into(), mt.clone());
    }
    if let Some(stop) = request.get("stop").filter(|s| !s.is_null()) {
        out.insert("stop".into(), stop.clone());
    }
    let mut messages = Vec::new();
    match request.get("system") {
        Some(Value::String(s)) => messages.push(json!({"role": "system", "content": s})),
        Some(Value::Array(parts)) => {
            let text: Vec<&str> = parts
                .iter()
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect();
            messages.push(json!({"role": "system", "content": text.join("\n")}));
        }
        _ => {}
    }
    for m in messages_of(request)? {
        let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("user");
        let mut text = Vec::new();
        let mut calls = Vec::new();
        let mut parts = Vec::new();
        for b in blocks(m.get("content").unwrap_or(&Value::Null)) {
            match b.get("type").and_then(|t| t.as_str()) {
                Some("text") => {
                    let t = b.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
                    parts.push(json!({"type": "text", "text": t}));
                    text.push(t);
                }
                Some("tool_call") => calls.push(json!({
                    "id": b.get("id").cloned().unwrap_or(Value::Null),
                    "type": "function",
                    "function": {
                        "name": b.get("name").cloned().unwrap_or(Value::Null),
                        // A call whose arguments were not valid JSON has
                        // `input: null`; OpenAI wants an object here.
                        "arguments": b.get("input").filter(|v| v.is_object()).map(|v| v.to_string()).unwrap_or_else(|| "{}".into()),
                    }
                })),
                Some("tool_result") => {
                    let content = match b.get("content") {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) => other.to_string(),
                        None => String::new(),
                    };
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": b.get("tool_call_id").cloned().unwrap_or(Value::Null),
                        "content": content,
                    }));
                }
                Some("image_url") => parts.push(b.clone()),
                _ => {} // provider-specific blocks (e.g. Anthropic thinking) are dropped
            }
        }
        if role == "assistant" {
            if text.is_empty() && calls.is_empty() {
                continue;
            }
            let mut msg = json!({"role": "assistant", "content": if text.is_empty() { Value::Null } else { json!(text.join("")) }});
            if !calls.is_empty() {
                msg["tool_calls"] = Value::Array(calls);
            }
            messages.push(msg);
        } else if !parts.is_empty() {
            let only_text = parts
                .iter()
                .all(|p| p.get("type").and_then(|t| t.as_str()) == Some("text"));
            let content = if only_text {
                json!(text.join("\n"))
            } else {
                Value::Array(parts)
            };
            messages.push(json!({"role": role, "content": content}));
        }
    }
    out.insert("messages".into(), Value::Array(messages));
    if let Some(Value::Array(tools)) = request.get("tools") {
        if !tools.is_empty() {
            let tools: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({"type": "function", "function": {
                        "name": t.get("name").cloned().unwrap_or(Value::Null),
                        "description": t.get("description").cloned().unwrap_or(json!("")),
                        "parameters": t.get("input_schema").cloned().unwrap_or(json!({"type": "object"})),
                    }})
                })
                .collect();
            out.insert("tools".into(), Value::Array(tools));
            if let Some(choice) = request.get("tool_choice").filter(|c| !c.is_null()) {
                let choice = match choice {
                    Value::String(s) if s == "any" || s == "required" => json!("required"),
                    Value::String(s) if s == "none" => json!("none"),
                    Value::String(_) => json!("auto"),
                    Value::Object(o) if o.contains_key("name") => {
                        json!({"type": "function", "function": {"name": o["name"]}})
                    }
                    other => other.clone(),
                };
                out.insert("tool_choice".into(), choice);
            }
        }
    }
    out.insert("stream".into(), json!(true));
    out.insert("stream_options".into(), json!({"include_usage": true}));
    merge_extra(request, &mut out);
    Ok(Value::Object(out))
}

// ── Server-sent events ───────────────────────────────────────────────────────

/// Incremental SSE parser: feed bytes, get `(event, data)` pairs.
#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
    /// Where the next blank-line search starts: bytes before it were already
    /// scanned, so a long event is not rescanned from the start per chunk.
    scan: usize,
}

/// Largest single SSE event (bytes) the provider stream will buffer.
const MAX_SSE_EVENT: usize = 16 * 1024 * 1024;
/// Largest error body read from a failed provider response.
const MAX_ERROR_BODY: usize = 64 * 1024;

/// Read at most `cap` bytes of a response body as (lossy) UTF-8.
async fn read_capped(mut resp: reqwest::Response, cap: usize) -> String {
    let mut out = Vec::new();
    while out.len() < cap {
        match resp.chunk().await {
            Ok(Some(c)) => out.extend_from_slice(&c[..c.len().min(cap - out.len())]),
            _ => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl SseParser {
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<(String, String)> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        loop {
            // An event ends at a blank line (\n\n or \r\n\r\n).
            let Some((pos, len)) = find_blank_line(&self.buf, self.scan.saturating_sub(3)) else {
                self.scan = self.buf.len();
                break;
            };
            let raw: Vec<u8> = self.buf.drain(..pos + len).collect();
            self.scan = 0;
            Self::parse_event(&raw[..pos], &mut out);
        }
        out
    }

    /// Bytes buffered for an event that has not ended yet.
    pub fn pending_len(&self) -> usize {
        self.buf.len()
    }

    /// End of stream: whatever is buffered is the last event.
    pub fn finish(&mut self) -> Vec<(String, String)> {
        let raw = std::mem::take(&mut self.buf);
        self.scan = 0;
        let mut out = Vec::new();
        if !raw.iter().all(|b| b.is_ascii_whitespace()) {
            Self::parse_event(&raw, &mut out);
        }
        out
    }

    fn parse_event(raw: &[u8], out: &mut Vec<(String, String)>) {
        let text = String::from_utf8_lossy(raw);
        let mut event = String::new();
        let mut data: Vec<&str> = Vec::new();
        for line in text.split('\n') {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if let Some(v) = line.strip_prefix("event:") {
                event = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("data:") {
                data.push(v.strip_prefix(' ').unwrap_or(v));
            }
        }
        if !data.is_empty() || !event.is_empty() {
            out.push((event, data.join("\n")));
        }
    }
}

fn find_blank_line(buf: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 1 < buf.len() {
        if buf[i] == b'\n' && buf[i + 1] == b'\n' {
            return Some((i, 2));
        }
        if i + 3 < buf.len() && &buf[i..i + 4] == b"\r\n\r\n" {
            return Some((i, 4));
        }
        i += 1;
    }
    None
}

// ── Stream accumulation ──────────────────────────────────────────────────────

enum Block {
    Text(String),
    ToolCall {
        id: String,
        name: String,
        json: String,
        /// `input` sent whole in `content_block_start` (used when no
        /// `input_json_delta` follows).
        initial: Value,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    Raw(Value),
}

/// Builds the final neutral message from stream events, and turns provider
/// events into neutral deltas.
pub struct Accumulator {
    kind: Kind,
    id: String,
    model: String,
    blocks: BTreeMap<usize, Block>,
    /// OpenAI tool calls by their stream index → our block index.
    oa_tools: BTreeMap<u64, usize>,
    oa_text: Option<usize>,
    oa_last_key: Option<u64>,
    stop_reason: Option<String>,
    usage: Map<String, Value>,
    pub done: bool,
}

impl Accumulator {
    pub fn new(kind: Kind) -> Self {
        Accumulator {
            kind,
            id: String::new(),
            model: String::new(),
            blocks: BTreeMap::new(),
            oa_tools: BTreeMap::new(),
            oa_text: None,
            oa_last_key: None,
            stop_reason: None,
            usage: Map::new(),
            done: false,
        }
    }

    pub fn handle(&mut self, event: &str, data: &str) -> Result<Vec<Value>, ProviderError> {
        match self.kind {
            Kind::Anthropic => self.anthropic(event, data),
            Kind::OpenAI => self.openai(data),
        }
    }

    fn anthropic(&mut self, event: &str, data: &str) -> Result<Vec<Value>, ProviderError> {
        if data.is_empty() {
            return Ok(vec![]);
        }
        let v: Value = serde_json::from_str(data)
            .map_err(|e| ProviderError::new(format!("bad stream event: {e}")))?;
        let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or(event);
        let mut out = Vec::new();
        match kind {
            "message_start" => {
                let m = &v["message"];
                self.id = m["id"].as_str().unwrap_or("").to_string();
                self.model = m["model"].as_str().unwrap_or("").to_string();
                if let Some(u) = m.get("usage").and_then(|u| u.as_object()) {
                    self.merge_usage(u);
                }
            }
            "content_block_start" => {
                let idx = v["index"].as_u64().unwrap_or(0) as usize;
                let b = &v["content_block"];
                let block = match b["type"].as_str() {
                    Some("text") => {
                        let text = b["text"].as_str().unwrap_or("").to_string();
                        if !text.is_empty() {
                            out.push(json!({"type": "text_delta", "text": text}));
                        }
                        Block::Text(text)
                    }
                    Some("tool_use") => {
                        let id = b["id"].as_str().unwrap_or("").to_string();
                        let name = b["name"].as_str().unwrap_or("").to_string();
                        out.push(json!({"type": "tool_call_start", "id": id, "name": name}));
                        Block::ToolCall {
                            id,
                            name,
                            json: String::new(),
                            initial: b.get("input").cloned().unwrap_or(Value::Null),
                        }
                    }
                    Some("thinking") => Block::Thinking {
                        thinking: b["thinking"].as_str().unwrap_or("").to_string(),
                        signature: b["signature"].as_str().unwrap_or("").to_string(),
                    },
                    _ => Block::Raw(b.clone()),
                };
                self.blocks.insert(idx, block);
            }
            "content_block_delta" => {
                let idx = v["index"].as_u64().unwrap_or(0) as usize;
                let d = &v["delta"];
                match (self.blocks.get_mut(&idx), d["type"].as_str()) {
                    (Some(Block::Text(t)), Some("text_delta")) => {
                        let s = d["text"].as_str().unwrap_or("");
                        t.push_str(s);
                        out.push(json!({"type": "text_delta", "text": s}));
                    }
                    (Some(Block::ToolCall { json, .. }), Some("input_json_delta")) => {
                        json.push_str(d["partial_json"].as_str().unwrap_or(""));
                    }
                    (Some(Block::Thinking { thinking, .. }), Some("thinking_delta")) => {
                        thinking.push_str(d["thinking"].as_str().unwrap_or(""));
                    }
                    (Some(Block::Thinking { signature, .. }), Some("signature_delta")) => {
                        signature.push_str(d["signature"].as_str().unwrap_or(""));
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(r) = v["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(r.to_string());
                }
                if let Some(u) = v.get("usage").and_then(|u| u.as_object()) {
                    self.merge_usage(u);
                }
            }
            "message_stop" => self.done = true,
            "error" => {
                let msg = error_message(data);
                let retryable = msg.contains("overloaded");
                return Err(ProviderError {
                    message: format!("anthropic stream error: {msg}"),
                    status: None,
                    retryable,
                });
            }
            _ => {} // ping, content_block_stop
        }
        Ok(out)
    }

    fn openai(&mut self, data: &str) -> Result<Vec<Value>, ProviderError> {
        let data = data.trim();
        if data.is_empty() {
            return Ok(vec![]);
        }
        if data == "[DONE]" {
            self.done = true;
            return Ok(vec![]);
        }
        let v: Value = serde_json::from_str(data)
            .map_err(|e| ProviderError::new(format!("bad stream chunk: {e}")))?;
        if v.get("error").is_some_and(|e| !e.is_null()) {
            return Err(ProviderError::new(format!(
                "openai stream error: {}",
                error_message(data)
            )));
        }
        if self.id.is_empty() {
            self.id = v["id"].as_str().unwrap_or("").to_string();
        }
        if self.model.is_empty() {
            self.model = v["model"].as_str().unwrap_or("").to_string();
        }
        if let Some(u) = v.get("usage").and_then(|u| u.as_object()) {
            if let Some(p) = u.get("prompt_tokens") {
                self.usage.insert("input_tokens".into(), p.clone());
            }
            if let Some(c) = u.get("completion_tokens") {
                self.usage.insert("output_tokens".into(), c.clone());
            }
            if let Some(c) = u
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
            {
                self.usage
                    .insert("cache_read_input_tokens".into(), c.clone());
            }
        }
        let mut out = Vec::new();
        let Some(choice) = v["choices"].as_array().and_then(|c| c.first()) else {
            return Ok(out);
        };
        let d = &choice["delta"];
        if let Some(text) = d["content"].as_str() {
            if !text.is_empty() {
                let idx = match self.oa_text {
                    Some(i) => i,
                    None => {
                        let i = self.blocks.len();
                        self.blocks.insert(i, Block::Text(String::new()));
                        self.oa_text = Some(i);
                        i
                    }
                };
                if let Some(Block::Text(t)) = self.blocks.get_mut(&idx) {
                    t.push_str(text);
                }
                out.push(json!({"type": "text_delta", "text": text}));
            }
        }
        if let Some(calls) = d["tool_calls"].as_array() {
            for c in calls {
                let si = self.openai_call_key(c);
                let idx = match self.oa_tools.get(&si) {
                    Some(i) => *i,
                    None => {
                        let i = self.blocks.len();
                        let id = c["id"].as_str().unwrap_or("").to_string();
                        let name = c["function"]["name"].as_str().unwrap_or("").to_string();
                        out.push(json!({"type": "tool_call_start", "id": id, "name": name}));
                        self.blocks.insert(
                            i,
                            Block::ToolCall {
                                id,
                                name,
                                json: String::new(),
                                initial: Value::Null,
                            },
                        );
                        self.oa_tools.insert(si, i);
                        i
                    }
                };
                self.oa_last_key = Some(si);
                if let Some(Block::ToolCall { json, name, id, .. }) = self.blocks.get_mut(&idx) {
                    if id.is_empty() {
                        *id = c["id"].as_str().unwrap_or("").to_string();
                    }
                    if name.is_empty() {
                        *name = c["function"]["name"].as_str().unwrap_or("").to_string();
                    }
                    json.push_str(c["function"]["arguments"].as_str().unwrap_or(""));
                }
            }
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.stop_reason = Some(
                match reason {
                    "stop" => "end_turn",
                    "tool_calls" | "function_call" => "tool_use",
                    "length" => "max_tokens",
                    "content_filter" => "refusal",
                    other => other,
                }
                .to_string(),
            );
        }
        Ok(out)
    }

    /// Which tool call an OpenAI `tool_calls[]` delta belongs to. Streams
    /// carry an `index`; some compatible servers omit it and send each call
    /// whole, so without one a new `id` starts a new call and a delta with
    /// no id continues the previous one.
    fn openai_call_key(&self, c: &Value) -> u64 {
        if let Some(i) = c["index"].as_u64() {
            // Keep explicit indexes clear of the synthetic keys below.
            return i.min(u64::MAX / 2);
        }
        let id = c["id"].as_str().unwrap_or("");
        if id.is_empty() {
            if let Some(k) = self.oa_last_key {
                return k;
            }
        } else if let Some(k) = self
            .oa_tools
            .iter()
            .find_map(|(k, i)| match self.blocks.get(i) {
                Some(Block::ToolCall { id: bid, .. }) if bid == id => Some(*k),
                _ => None,
            })
        {
            return k;
        }
        u64::MAX / 2 + 1 + self.oa_tools.len() as u64
    }

    fn merge_usage(&mut self, u: &Map<String, Value>) {
        for (k, v) in u {
            if v.is_number() {
                self.usage.insert(k.clone(), v.clone());
            }
        }
    }

    /// The final neutral message.
    pub fn finish(self) -> Result<Value, ProviderError> {
        if self.stop_reason.is_none() && self.blocks.is_empty() {
            return Err(ProviderError {
                message: "stream ended without a response".into(),
                status: None,
                retryable: true,
            });
        }
        let mut content = Vec::new();
        let mut has_tool = false;
        for (_, b) in self.blocks {
            match b {
                Block::Text(t) => {
                    if !t.is_empty() {
                        content.push(json!({"type": "text", "text": t}));
                    }
                }
                Block::ToolCall {
                    id,
                    name,
                    json: raw,
                    initial,
                } => {
                    has_tool = true;
                    let mut block = json!({"type": "tool_call", "id": id, "name": name});
                    let raw = if raw.trim().is_empty() {
                        if initial.is_object() {
                            initial.to_string()
                        } else {
                            "{}".to_string()
                        }
                    } else {
                        raw
                    };
                    match serde_json::from_str::<Value>(&raw) {
                        Ok(v) => block["input"] = v,
                        Err(e) => {
                            block["input"] = Value::Null;
                            block["input_error"] =
                                json!(format!("arguments were not valid JSON: {e}"));
                        }
                    }
                    content.push(block);
                }
                Block::Thinking {
                    thinking,
                    signature,
                } => {
                    content.push(
                        json!({"type": "thinking", "thinking": thinking, "signature": signature}),
                    );
                }
                Block::Raw(v) => content.push(v),
            }
        }
        let mut usage = self.usage;
        usage.entry("input_tokens").or_insert(json!(0));
        usage.entry("output_tokens").or_insert(json!(0));
        let stop_reason = self.stop_reason.unwrap_or_else(|| {
            if has_tool {
                "tool_use".into()
            } else {
                "end_turn".into()
            }
        });
        Ok(json!({
            "id": self.id,
            "model": self.model,
            "content": content,
            "stop_reason": stop_reason,
            "usage": usage,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_ignores_non_finite() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("retry-after", "NaN".parse().unwrap());
        assert_eq!(retry_after(&h), None);
        h.insert("retry-after-ms", "inf".parse().unwrap());
        assert_eq!(retry_after(&h), None);
        h.insert("retry-after", "2".parse().unwrap());
        assert_eq!(retry_after(&h), Some(Duration::from_secs(2)));
        h.insert("retry-after-ms", "1500".parse().unwrap());
        assert_eq!(retry_after(&h), Some(Duration::from_millis(1500)));
    }

    fn run(kind: Kind, stream: &str) -> (Vec<Value>, Value) {
        let mut acc = Accumulator::new(kind);
        let mut p = SseParser::default();
        let mut events = Vec::new();
        // Feed in small pieces to exercise the incremental parser.
        for piece in stream.as_bytes().chunks(7) {
            for (e, d) in p.feed(piece) {
                events.extend(acc.handle(&e, &d).unwrap());
            }
        }
        (events, acc.finish().unwrap())
    }

    #[test]
    fn anthropic_text_and_tool_stream() {
        let s = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-x\",\"usage\":{\"input_tokens\":12,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Let me \"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"check.\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"get_order\",\"input\":{}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"order_\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"id\\\": 42}\"}}\n\n",
            "event: ping\ndata: {\"type\":\"ping\"}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":30}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let (events, msg) = run(Kind::Anthropic, s);
        let text: String = events.iter().filter_map(|e| e["text"].as_str()).collect();
        assert_eq!(text, "Let me check.");
        assert!(events
            .iter()
            .any(|e| e["type"] == "tool_call_start" && e["name"] == "get_order"));
        assert_eq!(msg["stop_reason"], "tool_use");
        assert_eq!(msg["usage"]["input_tokens"], 12);
        assert_eq!(msg["usage"]["output_tokens"], 30);
        assert_eq!(msg["content"][1]["input"]["order_id"], 42);
        assert_eq!(msg["content"][1]["id"], "tu_1");
    }

    #[test]
    fn openai_text_and_tool_stream() {
        let s = concat!(
            "data: {\"id\":\"c1\",\"model\":\"gpt-x\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"}}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"get_order\",\"arguments\":\"{\\\"order\"}}]}}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"_id\\\":7}\"}}]}}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":4}}\n\n",
            "data: [DONE]\n\n",
        );
        let (events, msg) = run(Kind::OpenAI, s);
        assert_eq!(events[0]["text"], "Hi");
        assert_eq!(msg["stop_reason"], "tool_use");
        assert_eq!(msg["content"][0]["text"], "Hi");
        assert_eq!(msg["content"][1]["input"]["order_id"], 7);
        assert_eq!(msg["usage"]["input_tokens"], 9);
    }

    #[test]
    fn invalid_tool_json_is_reported_not_fatal() {
        let s = concat!(
            "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"x\",\"function\":{\"name\":\"t\",\"arguments\":\"{oops\"}}]}}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (_, msg) = run(Kind::OpenAI, s);
        assert!(msg["content"][0]["input"].is_null());
        assert!(msg["content"][0]["input_error"]
            .as_str()
            .unwrap()
            .contains("not valid JSON"));
    }

    #[test]
    fn anthropic_error_event_is_an_error() {
        let mut acc = Accumulator::new(Kind::Anthropic);
        let r = acc.handle("error", "{\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}");
        let e = r.unwrap_err();
        assert!(e.message.contains("overloaded_error"));
    }

    fn sample_request() -> Value {
        json!({
            "model": "m", "system": "be nice", "max_tokens": 100,
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "checking"},
                    {"type": "tool_call", "id": "c1", "name": "lookup", "input": {"q": 1}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_call_id": "c1", "content": "found", "is_error": false}
                ]}
            ],
            "tools": [{"name": "lookup", "description": "d", "input_schema": {"type": "object"}}],
            "tool_choice": "auto"
        })
    }

    #[test]
    fn anthropic_body_maps_blocks() {
        let b = anthropic_body(&sample_request()).unwrap();
        assert_eq!(b["system"], "be nice");
        assert_eq!(b["messages"][1]["content"][1]["type"], "tool_use");
        assert_eq!(b["messages"][2]["content"][0]["tool_use_id"], "c1");
        assert_eq!(b["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(b["tool_choice"]["type"], "auto");
        assert_eq!(b["stream"], true);
    }

    #[test]
    fn openai_body_maps_blocks() {
        let b = openai_body(&sample_request()).unwrap();
        let m = b["messages"].as_array().unwrap();
        assert_eq!(m[0]["role"], "system");
        assert_eq!(m[1]["content"], "hi");
        assert_eq!(m[2]["tool_calls"][0]["function"]["arguments"], "{\"q\":1}");
        assert_eq!(m[3]["role"], "tool");
        assert_eq!(m[3]["tool_call_id"], "c1");
        assert_eq!(b["tools"][0]["function"]["name"], "lookup");
        assert_eq!(b["tool_choice"], "auto");
    }

    #[test]
    fn request_body_edge_cases() {
        let mut r = sample_request();
        r["max_tokens"] = Value::Null;
        r["extra"] = json!({"stream": false, "stream_options": null, "top_k": 3});
        r["messages"][1]["content"][1]["input"] = Value::Null; // input_error call
        let a = anthropic_body(&r).unwrap();
        assert_eq!(a["max_tokens"], 4096);
        assert_eq!(a["stream"], true);
        assert_eq!(a["top_k"], 3);
        assert_eq!(a["messages"][1]["content"][1]["input"], json!({}));
        let o = openai_body(&r).unwrap();
        assert_eq!(o["stream"], true);
        assert!(o.get("stream_options").is_none());
        assert!(o.get("max_tokens").is_none());
        assert_eq!(
            o["messages"][2]["tool_calls"][0]["function"]["arguments"],
            "{}"
        );
        // The default is still sent.
        assert!(openai_body(&sample_request()).unwrap()["stream_options"].is_object());
    }

    #[test]
    fn openai_null_error_and_missing_index() {
        let s = concat!(
            "data: {\"id\":\"c\",\"error\":null,\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[",
            "{\"id\":\"a\",\"function\":{\"name\":\"t1\",\"arguments\":\"{\\\"x\\\":1}\"}},",
            "{\"id\":\"b\",\"function\":{\"name\":\"t2\",\"arguments\":\"{\\\"y\\\"\"}}]}}]}\n\n",
            "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\":2}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (_, msg) = run(Kind::OpenAI, s);
        let c = msg["content"].as_array().unwrap();
        assert_eq!(c.len(), 2, "{msg}");
        assert_eq!(c[0]["name"], "t1");
        assert_eq!(c[0]["input"]["x"], 1);
        assert_eq!(c[1]["name"], "t2");
        assert_eq!(c[1]["input"]["y"], 2);
    }

    #[test]
    fn anthropic_initial_text_and_input_are_kept() {
        let s = concat!(
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"Hello\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"n\",\"input\":{\"a\":1}}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let (events, msg) = run(Kind::Anthropic, s);
        assert_eq!(events[0]["text"], "Hello");
        assert_eq!(msg["content"][0]["text"], "Hello");
        assert_eq!(msg["content"][1]["input"]["a"], 1);
    }

    #[tokio::test]
    async fn builder_errors_are_not_retried() {
        let p = Provider::new(
            Kind::OpenAI,
            String::new(),
            Some("not a url".into()),
            Duration::from_secs(5),
            5,
            vec![],
        )
        .unwrap();
        let started = std::time::Instant::now();
        let e = p.run(&sample_request(), None).await.unwrap_err();
        assert!(!e.retryable, "{}", e.message);
        assert!(started.elapsed() < Duration::from_millis(400));
    }

    #[test]
    fn sse_parser_handles_crlf_and_split_chunks() {
        let mut p = SseParser::default();
        assert!(p.feed(b"event: a\r\nda").is_empty());
        let out = p.feed(b"ta: 1\r\n\r\ndata: 2\n\n");
        assert_eq!(
            out,
            vec![
                ("a".to_string(), "1".to_string()),
                (String::new(), "2".to_string())
            ]
        );
    }

    #[test]
    fn error_message_extracts_provider_text() {
        assert_eq!(
            error_message("{\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"invalid x-api-key\"}}"),
            "authentication_error: invalid x-api-key"
        );
        assert_eq!(error_message("{\"error\":{\"message\":\"bad\"}}"), "bad");
    }
}

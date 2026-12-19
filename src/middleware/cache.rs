//! Advanced Caching middleware for Cello.
//!
//! Provides:
//! - Response caching with custom cache keys
//! - Cache invalidation strategies
//! - ETag-based caching
//! - Vary header support
//! - TTL/max-age control
//! - Conditional requests (If-None-Match, If-Modified-Since)
//! - Cache bypassing for certain routes
//! - Redis/Valkey backend support

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use std::future::Future;
use std::pin::Pin;

use super::{path_matches_skip, AsyncMiddleware, MiddlewareAction, MiddlewareResult};
use crate::request::Request;
use crate::response::Response;

// ============================================================================
// Cache Types
// ============================================================================

/// Cache entry with metadata.
#[derive(Clone, Debug)]
pub struct CachedResponse {
    /// The cached response body
    pub body: Vec<u8>,
    /// Response status code
    pub status: u16,
    /// Response headers
    pub headers: HashMap<String, String>,
    /// When this entry was cached
    pub cached_at: SystemTime,
    /// Time-to-live in seconds
    pub ttl: u64,
    /// ETag for conditional requests
    pub etag: Option<String>,
    /// Last modified timestamp
    pub last_modified: Option<String>,
    /// Cache tags for invalidation
    pub tags: Vec<String>,
}

impl CachedResponse {
    /// Check if the cache entry is expired.
    pub fn is_expired(&self) -> bool {
        let now = SystemTime::now();
        let expiry = self.cached_at + Duration::from_secs(self.ttl);
        now >= expiry
    }

    /// Get remaining TTL in seconds, rounded up: a live entry never reports
    /// 0 (that would read as "expired"; truncation did so for its last second).
    pub fn remaining_ttl(&self) -> u64 {
        if self.is_expired() {
            0
        } else {
            let now = SystemTime::now();
            let expiry = self.cached_at + Duration::from_secs(self.ttl);
            let left = expiry.duration_since(now).unwrap_or_default();
            left.as_secs() + u64::from(left.subsec_nanos() > 0)
        }
    }
}

/// Cache store trait for different backends.
#[async_trait::async_trait]
pub trait CacheStore: Send + Sync {
    /// Get a cached response by key.
    async fn get(&self, key: &str) -> Result<Option<CachedResponse>, CacheError>;

    /// Store a response in cache.
    async fn set(&self, key: &str, response: CachedResponse) -> Result<(), CacheError>;

    /// Delete a cache entry.
    async fn delete(&self, key: &str) -> Result<(), CacheError>;

    /// Clear all cache entries.
    async fn clear(&self) -> Result<(), CacheError>;

    /// Invalidate entries by tags.
    async fn invalidate_tags(&self, tags: &[String]) -> Result<(), CacheError>;

    /// Check if cache store is available.
    async fn is_available(&self) -> bool {
        true
    }
}

/// Cache error types.
#[derive(Debug, Clone)]
pub enum CacheError {
    BackendError(String),
    SerializationError(String),
    ConnectionError(String),
    TimeoutError(String),
}

impl std::fmt::Display for CacheError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CacheError::BackendError(msg) => write!(f, "Cache backend error: {msg}"),
            CacheError::SerializationError(msg) => write!(f, "Serialization error: {msg}"),
            CacheError::ConnectionError(msg) => write!(f, "Connection error: {msg}"),
            CacheError::TimeoutError(msg) => write!(f, "Timeout error: {msg}"),
        }
    }
}

impl std::error::Error for CacheError {}

// ============================================================================
// Cache Key Builder
// ============================================================================

/// Trait for building cache keys.
pub trait CacheKeyBuilder: Send + Sync {
    /// Build a cache key from request.
    fn build_key(&self, request: &Request) -> String;

    /// The builder as a `DefaultCacheKeyBuilder`, so `CacheConfig`'s
    /// `include_query` / `include_header` / `include_user` options can be
    /// merged into it. Custom builders return `None` and own their keys.
    fn as_default(&self) -> Option<&DefaultCacheKeyBuilder> {
        None
    }
}

/// Escape the key separators (`|`, `&`, `=`, `:`) and the escape character
/// in one key component, so different requests can never produce the same
/// key by embedding a separator in a value.
fn escape_key_part(part: &str) -> std::borrow::Cow<'_, str> {
    if !part.contains(['\\', '|', '&', '=', ':']) {
        return std::borrow::Cow::Borrowed(part);
    }
    let mut out = String::with_capacity(part.len() + 4);
    for c in part.chars() {
        if matches!(c, '\\' | '|' | '&' | '=' | ':') {
            out.push('\\');
        }
        out.push(c);
    }
    std::borrow::Cow::Owned(out)
}

/// Sorted, escaped `k=v&k=v` form of the query parameters.
fn query_key_part(request: &Request) -> String {
    let mut sorted: Vec<_> = request.query_params.iter().collect();
    sorted.sort();
    sorted
        .iter()
        .map(|(k, v)| format!("{}={}", escape_key_part(k), escape_key_part(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Default cache key builder.
pub struct DefaultCacheKeyBuilder {
    include_query: bool,
    include_headers: Vec<String>,
    include_user: bool,
}

impl DefaultCacheKeyBuilder {
    pub fn new() -> Self {
        Self {
            include_query: true,
            include_headers: Vec::new(),
            include_user: false,
        }
    }

    pub fn include_query(mut self, include: bool) -> Self {
        self.include_query = include;
        self
    }

    pub fn include_headers(mut self, headers: Vec<&str>) -> Self {
        // Request header names are stored lower-cased.
        self.include_headers = headers.iter().map(|s| s.to_ascii_lowercase()).collect();
        self
    }

    pub fn include_user(mut self, include: bool) -> Self {
        self.include_user = include;
        self
    }
}

impl CacheKeyBuilder for DefaultCacheKeyBuilder {
    fn build_key(&self, request: &Request) -> String {
        let mut key_parts = vec![
            escape_key_part(&request.method).into_owned(),
            escape_key_part(&request.path).into_owned(),
        ];

        // Include query parameters if enabled
        if self.include_query && !request.query_params.is_empty() {
            key_parts.push(query_key_part(request));
        }

        // Include specified headers (a missing header is recorded too, so it
        // never shares an entry with an empty one).
        for header_name in &self.include_headers {
            match request
                .headers
                .get(header_name.to_ascii_lowercase().as_str())
            {
                Some(value) => key_parts.push(format!("{header_name}:{}", escape_key_part(value))),
                None => key_parts.push(format!("{header_name}!")),
            }
        }

        // Include user context if enabled
        if self.include_user {
            match user_identity(request) {
                Some(id) => key_parts.push(format!("user:{}", escape_key_part(&id))),
                None => key_parts.push("user!".to_string()),
            }
        }

        key_parts.join("|")
    }

    fn as_default(&self) -> Option<&DefaultCacheKeyBuilder> {
        Some(self)
    }
}

/// The authenticated caller's identity, from what the auth middleware put in
/// the request context: `user.id`, JWT `sub`, Basic user, API-key client.
fn user_identity(request: &Request) -> Option<String> {
    let ctx = &request.context;
    let as_text = |v: &serde_json::Value| match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    if let Some(id) = ctx.get("user").and_then(|u| u.get("id")) {
        return Some(format!("u={}", as_text(id)));
    }
    if let Some(sub) = ctx.get("jwt_claims").and_then(|c| c.get("sub")) {
        return Some(format!("jwt={}", as_text(sub)));
    }
    if let Some(u) = ctx.get("basic_auth_user") {
        return Some(format!("basic={}", as_text(u)));
    }
    ctx.get("api_key_client")
        .map(|c| format!("key={}", as_text(c)))
}

impl Default for DefaultCacheKeyBuilder {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// In-Memory Cache Store
// ============================================================================

/// In-memory cache store implementation.
pub struct InMemoryCacheStore {
    store: Arc<parking_lot::RwLock<HashMap<String, CachedResponse>>>,
    max_size: usize,
}

impl Default for InMemoryCacheStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryCacheStore {
    pub fn new() -> Self {
        Self {
            store: Arc::new(parking_lot::RwLock::new(HashMap::new())),
            max_size: 10000, // Default max size
        }
    }

    pub fn with_max_size(mut self, max_size: usize) -> Self {
        self.max_size = max_size;
        self
    }

    /// Clean expired entries.
    #[allow(dead_code)]
    fn cleanup_expired(&self) {
        let mut store = self.store.write();
        store.retain(|_, entry| !entry.is_expired());

        // If still over max size, remove oldest entries
        if store.len() > self.max_size {
            let mut entries: Vec<_> = store.iter().collect();
            entries.sort_by_key(|(_, entry)| entry.cached_at);
            let to_remove: Vec<String> = entries
                .iter()
                .take(store.len() - self.max_size)
                .map(|(key, _)| (*key).clone())
                .collect();

            for key in to_remove {
                store.remove(&key);
            }
        }
    }
}

#[async_trait::async_trait]
impl CacheStore for InMemoryCacheStore {
    async fn get(&self, key: &str) -> Result<Option<CachedResponse>, CacheError> {
        let store = self.store.read();
        match store.get(key) {
            Some(entry) if !entry.is_expired() => Ok(Some(entry.clone())),
            Some(_) => {
                // Entry exists but is expired, remove it
                drop(store);
                let mut store = self.store.write();
                store.remove(key);
                Ok(None)
            }
            None => Ok(None),
        }
    }

    async fn set(&self, key: &str, response: CachedResponse) -> Result<(), CacheError> {
        let mut store = self.store.write();
        // Keys are partly client-controlled (query string), so the map must be
        // bounded. Evict in place under the lock we already hold: expired
        // entries first, then the oldest tenth, so eviction cost is amortised.
        if store.len() >= self.max_size && !store.contains_key(key) {
            store.retain(|_, entry| !entry.is_expired());
            if store.len() >= self.max_size {
                let mut by_age: Vec<(SystemTime, String)> = store
                    .iter()
                    .map(|(k, v)| (v.cached_at, k.clone()))
                    .collect();
                let evict =
                    ((self.max_size / 10).max(1) + store.len() - self.max_size).min(by_age.len());
                // Partition around the cut instead of sorting: O(n), not
                // O(n log n), under the write lock.
                if evict > 0 && evict < by_age.len() {
                    by_age.select_nth_unstable_by_key(evict - 1, |(t, _)| *t);
                }
                for (_, k) in by_age.into_iter().take(evict) {
                    store.remove(&k);
                }
            }
        }
        store.insert(key.to_string(), response);
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<(), CacheError> {
        self.store.write().remove(key);
        Ok(())
    }

    async fn clear(&self) -> Result<(), CacheError> {
        self.store.write().clear();
        Ok(())
    }

    async fn invalidate_tags(&self, tags: &[String]) -> Result<(), CacheError> {
        let mut store = self.store.write();
        store.retain(|_, entry| {
            // Keep entry only if it DOES NOT contain any of the invalidation tags
            !entry.tags.iter().any(|t| tags.contains(t))
        });
        Ok(())
    }
}

// ============================================================================
// Cache Configuration
// ============================================================================

/// Cache middleware configuration.
#[derive(Clone)]
pub struct CacheConfig {
    /// Cache store backend
    pub store: Arc<dyn CacheStore>,
    /// Cache key builder
    pub key_builder: Arc<dyn CacheKeyBuilder>,
    /// Default TTL in seconds
    pub default_ttl: u64,
    /// Cache only these HTTP methods
    pub methods: Vec<String>,
    /// Cache only responses with these status codes
    pub status_codes: Vec<u16>,
    /// Exclude these paths from caching
    pub exclude_paths: Vec<String>,
    /// Include these paths (if empty, cache all except excluded)
    pub include_paths: Vec<String>,
    /// Include query parameters in cache key
    pub include_query: bool,
    /// Include headers in cache key
    pub include_headers: Vec<String>,
    /// Include user context in cache key
    pub include_user: bool,
    /// Enable ETag generation
    pub enable_etag: bool,
    /// Enable Last-Modified header
    pub enable_last_modified: bool,
    /// Enable conditional requests
    pub enable_conditional: bool,
    /// Vary headers to include in cache key
    pub vary_headers: Vec<String>,
    /// Gzip a cache HIT inline when the client sends `Accept-Encoding: gzip`.
    /// A HIT short-circuits the pipeline, so the compression middleware never
    /// runs on it; this makes cached large responses compressed anyway.
    pub compress: bool,
    /// Minimum identity-body size (bytes) before a HIT is gzipped.
    pub compress_min_size: usize,
    /// Cache requests that carry `Authorization` or `Cookie`. Off by default:
    /// such responses are usually per-user, and a shared entry would serve one
    /// user's data to another. When on, those headers become part of the key.
    pub cache_authenticated: bool,
    /// Largest response body (bytes) that is stored; bigger ones are not cached.
    pub max_entry_size: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            store: Arc::new(InMemoryCacheStore::new()),
            key_builder: Arc::new(DefaultCacheKeyBuilder::new()),
            default_ttl: 300, // 5 minutes
            methods: vec!["GET".to_string(), "HEAD".to_string()],
            // Only complete, reusable representations. 206 depends on `Range`
            // (not in the key) and 201/202/205 describe one-off actions.
            status_codes: vec![200, 203, 204],
            exclude_paths: vec!["/health".to_string(), "/metrics".to_string()],
            include_paths: Vec::new(),
            include_query: true,
            include_headers: Vec::new(),
            include_user: false,
            enable_etag: true,
            enable_last_modified: true,
            enable_conditional: true,
            vary_headers: Vec::new(),
            compress: true,
            compress_min_size: 1024,
            cache_authenticated: false,
            max_entry_size: 1024 * 1024,
        }
    }
}

impl CacheConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn store<S: CacheStore + 'static>(mut self, store: S) -> Self {
        self.store = Arc::new(store);
        self
    }

    pub fn key_builder<K: CacheKeyBuilder + 'static>(mut self, builder: K) -> Self {
        self.key_builder = Arc::new(builder);
        self
    }

    pub fn ttl(mut self, ttl: u64) -> Self {
        self.default_ttl = ttl;
        self
    }

    pub fn methods(mut self, methods: Vec<&str>) -> Self {
        self.methods = methods.iter().map(|s| s.to_string()).collect();
        self
    }

    pub fn exclude_path(mut self, path: &str) -> Self {
        self.exclude_paths.push(path.to_string());
        self
    }

    pub fn include_path(mut self, path: &str) -> Self {
        self.include_paths.push(path.to_string());
        self
    }

    pub fn include_query(mut self, include: bool) -> Self {
        self.include_query = include;
        self
    }

    pub fn include_header(mut self, header: &str) -> Self {
        self.include_headers.push(header.to_string());
        self
    }

    pub fn include_user(mut self, include: bool) -> Self {
        self.include_user = include;
        self
    }

    pub fn enable_etag(mut self, enable: bool) -> Self {
        self.enable_etag = enable;
        self
    }

    pub fn enable_conditional(mut self, enable: bool) -> Self {
        self.enable_conditional = enable;
        self
    }

    pub fn cache_authenticated(mut self, enable: bool) -> Self {
        self.cache_authenticated = enable;
        self
    }
}

// ============================================================================
// Cache Middleware
// ============================================================================

/// Advanced caching middleware.
pub struct CacheMiddleware {
    config: CacheConfig,
}

impl CacheMiddleware {
    /// Create new cache middleware with default config.
    pub fn new() -> Self {
        Self {
            config: CacheConfig::default(),
        }
    }

    /// Create with custom config.
    ///
    /// The config's `include_query`, `include_headers`, `vary_headers` and
    /// `include_user` are merged into the default key builder (a custom
    /// `key_builder` owns its keys and is used as is).
    pub fn with_config(mut config: CacheConfig) -> Self {
        if let Some(b) = config.key_builder.as_default() {
            let mut headers: Vec<String> = b.include_headers.clone();
            for h in config.include_headers.iter().chain(&config.vary_headers) {
                let h = h.to_ascii_lowercase();
                if !headers.contains(&h) {
                    headers.push(h);
                }
            }
            config.key_builder = Arc::new(DefaultCacheKeyBuilder {
                include_query: b.include_query && config.include_query,
                include_headers: headers,
                include_user: b.include_user || config.include_user,
            });
        }
        Self { config }
    }

    /// Check if request should be cached.
    fn should_cache_request(&self, request: &Request) -> bool {
        // Check HTTP method
        if !self.config.methods.contains(&request.method) {
            return false;
        }

        // Check excluded paths
        if self
            .config
            .exclude_paths
            .iter()
            .any(|p| path_matches_skip(&request.path, p))
        {
            return false;
        }

        // Credentialed requests are per-user unless explicitly opted in.
        if !self.config.cache_authenticated && carries_credentials(request) {
            return false;
        }

        // If include_paths is specified, only cache those
        if !self.config.include_paths.is_empty() {
            return self
                .config
                .include_paths
                .iter()
                .any(|p| path_matches_skip(&request.path, p));
        }

        true
    }

    /// Check if response should be cached.
    fn should_cache_response(&self, response: &Response) -> bool {
        if !self.config.status_codes.contains(&response.status)
            || response.has_streamed_body()
            || response.body_bytes().len() > self.config.max_entry_size
        {
            return false;
        }
        // A response that sets a cookie is specific to its recipient.
        if response.header("Set-Cookie").is_some()
            || response
                .extra_headers()
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
        {
            return false;
        }
        // Honour the handler's own caching instructions.
        if let Some(cc) = response.header("Cache-Control") {
            let cc = cc.to_ascii_lowercase();
            if cc.contains("no-store") || cc.contains("private") || cc.contains("no-cache") {
                return false;
            }
        }
        // `Vary: *` (anywhere in the list): the response depends on things
        // outside the request headers and can never be reused.
        if response
            .header("Vary")
            .is_some_and(|v| v.split(',').any(|t| t.trim() == "*"))
        {
            return false;
        }
        true
    }

    /// The cache key, extended with the caller's credentials when
    /// authenticated caching is enabled so entries are never shared across users.
    fn cache_key(&self, request: &Request) -> String {
        let mut key = self.config.key_builder.build_key(request);
        if self.config.cache_authenticated && carries_credentials(request) {
            // A cryptographic digest: two users' credentials must never share
            // an entry, which a 64-bit non-cryptographic hash cannot promise.
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            for h in CREDENTIAL_HEADERS {
                let v = request.headers.get(h).map(String::as_str).unwrap_or("");
                hasher.update((v.len() as u64).to_le_bytes());
                hasher.update(v.as_bytes());
            }
            // Credentials the auth middleware accepted from elsewhere (a
            // custom API-key header, a query parameter).
            for k in AUTH_CONTEXT_KEYS {
                let v = request
                    .context
                    .get(k)
                    .map(|v| v.to_string())
                    .unwrap_or_default();
                hasher.update((v.len() as u64).to_le_bytes());
                hasher.update(v.as_bytes());
            }
            key.push_str("|cred:");
            for b in hasher.finalize() {
                key.push_str(&format!("{b:02x}"));
            }
        }
        key
    }

    /// Generate ETag for response.
    fn generate_etag(&self, response: &Response) -> String {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        response.status.hash(&mut hasher);
        response.body_bytes().hash(&mut hasher);
        // HashMap order is random: hash the headers in a fixed order, or the
        // same representation gets a different tag on every MISS.
        let mut headers: Vec<(String, &String)> = response
            .headers
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .collect();
        headers.sort();
        for (k, v) in headers {
            k.hash(&mut hasher);
            v.hash(&mut hasher);
        }

        format!("\"{:x}\"", hasher.finish())
    }

    /// Generate Last-Modified header.
    fn generate_last_modified(&self) -> String {
        let now = SystemTime::now();
        let datetime = chrono::DateTime::<chrono::Utc>::from(now);
        datetime.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
    }

    /// Answer a conditional request on a cache HIT with 304 when the client's
    /// copy is current (If-None-Match, weak comparison, `*` and lists; else
    /// If-Modified-Since). Only 200 entries qualify.
    fn check_conditional_request(
        &self,
        request: &Request,
        cached: &CachedResponse,
    ) -> Option<Response> {
        if cached.status != 200 {
            return None;
        }
        let fresh = match request.headers.get("if-none-match") {
            Some(inm) => cached
                .etag
                .as_deref()
                .is_some_and(|tag| super::if_none_match_matches(inm, tag)),
            None => match (
                request.headers.get("if-modified-since"),
                &cached.last_modified,
            ) {
                (Some(ims), Some(lm)) => super::not_modified_since_str(ims, lm),
                _ => false,
            },
        };
        if !fresh {
            return None;
        }
        let mut response = Response::new(304);
        // Headers a 304 must repeat (RFC 9110 §15.4.5).
        for (k, v) in &cached.headers {
            if ["cache-control", "vary", "expires", "content-location"]
                .iter()
                .any(|h| k.eq_ignore_ascii_case(h))
            {
                response.set_header(k, v);
            }
        }
        if let Some(etag) = &cached.etag {
            response.set_header("ETag", etag);
        }
        if let Some(last_modified) = &cached.last_modified {
            response.set_header("Last-Modified", last_modified);
        }
        response.set_header("X-Cache", "HIT");
        Some(response)
    }

    /// Create cached response from Response.
    fn create_cached_response(&self, response: &Response, ttl: u64) -> CachedResponse {
        let etag = if self.config.enable_etag {
            Some(self.generate_etag(response))
        } else {
            None
        };

        let last_modified = if self.config.enable_last_modified {
            Some(self.generate_last_modified())
        } else {
            None
        };

        // Extract tags from X-Cache-Tags header
        let tags_str = response
            .headers
            .get("x-cache-tags")
            .or_else(|| response.headers.get("X-Cache-Tags"));

        let tags = if let Some(tags_str) = tags_str {
            tags_str.split(',').map(|s| s.trim().to_string()).collect()
        } else {
            Vec::new()
        };

        CachedResponse {
            body: response.body_bytes().to_vec(),
            status: response.status,
            headers: response.headers.clone(),
            cached_at: SystemTime::now(),
            ttl,
            etag,
            last_modified,
            tags,
        }
    }

    /// Restore Response from cached response.
    fn restore_response(&self, cached: &CachedResponse, accept_gzip: bool) -> Response {
        let mut response = Response::new(cached.status);

        // Copy headers first so we can honour/override Content-Encoding below.
        for (key, value) in &cached.headers {
            response.set_header(key, value);
        }

        // The cached body is stored identity (cache `after_async` runs before the
        // compression middleware). A HIT short-circuits the pipeline, so gzip it
        // here for gzip-capable clients instead of shipping it uncompressed.
        let already_encoded = cached
            .headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("content-encoding"));

        let compressible = cached
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .is_some_and(|(_, v)| crate::middleware::is_compressible_type(v));
        let mut gzipped = false;

        if self.config.compress
            && accept_gzip
            && !already_encoded
            && compressible
            && cached.status != 204
            && cached.body.len() >= self.config.compress_min_size
        {
            match crate::middleware::compress_gzip(&cached.body, 6) {
                Ok(gz) => {
                    response.set_body(gz);
                    gzipped = true;
                    // The stored length describes the identity body.
                    response.remove_header("Content-Length");
                    response.set_header("Content-Encoding", "gzip");
                    // Cached under a key that ignores Accept-Encoding, so signal
                    // that the representation varies by it.
                    crate::middleware::add_vary(&mut response, "Accept-Encoding");
                }
                Err(_) => response.set_body(cached.body.clone()),
            }
        } else {
            response.set_body(cached.body.clone());
        }

        // Add cache headers. `Cache-Control` is whatever the handler sent (it is
        // part of the stored headers); the server-side TTL is not advertised to
        // browsers or shared caches.
        response.set_header("X-Cache", "HIT");

        // Add ETag and Last-Modified if available
        if let Some(etag) = &cached.etag {
            response.set_header("ETag", etag);
        }
        if gzipped {
            // The strong tag names the identity bytes.
            crate::middleware::weaken_etag(&mut response);
        }
        if let Some(last_modified) = &cached.last_modified {
            response.set_header("Last-Modified", last_modified);
        }

        response
    }
}

impl Default for CacheMiddleware {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncMiddleware for CacheMiddleware {
    fn before_async<'a>(
        &'a self,
        request: &'a mut Request,
    ) -> Pin<Box<dyn Future<Output = MiddlewareResult> + Send + 'a>> {
        Box::pin(async move {
            // Check if this request should be cached
            if !self.should_cache_request(request) {
                return Ok(MiddlewareAction::Continue);
            }

            // Build cache key
            let cache_key = self.cache_key(request);

            // Store cache key in request context for after() method
            request.context.insert(
                "__cache_key".to_string(),
                serde_json::Value::String(cache_key.clone()),
            );

            // Check cache
            match self.config.store.get(&cache_key).await {
                Ok(Some(cached)) => {
                    // Check if expired
                    if cached.is_expired() {
                        return Ok(MiddlewareAction::Continue);
                    }

                    // Does the client accept gzip? (headers are lowercased)
                    let accept_gzip = request
                        .headers
                        .get("accept-encoding")
                        .is_some_and(|v| crate::middleware::accepts_gzip(v));

                    if self.config.enable_conditional {
                        if let Some(not_modified) = self.check_conditional_request(request, &cached)
                        {
                            return Ok(MiddlewareAction::Stop(not_modified));
                        }
                    }

                    // Return cached response
                    let response = self.restore_response(&cached, accept_gzip);
                    return Ok(MiddlewareAction::Stop(response));
                }
                Ok(None) => {}
                Err(e) => {
                    // Log error but continue
                    eprintln!("Cache error: {e}");
                }
            }

            Ok(MiddlewareAction::Continue)
        })
    }

    fn after_async<'a>(
        &'a self,
        request: &'a Request,
        response: &'a mut Response,
    ) -> Pin<Box<dyn Future<Output = MiddlewareResult> + Send + 'a>> {
        Box::pin(async move {
            // Check if this request should be cached (skip if already handled or ignored)
            if !self.should_cache_request(request) {
                return Ok(MiddlewareAction::Continue);
            }
            // The session / CSRF cookies are added by sync `after` hooks, which
            // run after this one, so `Set-Cookie` is not visible yet. A response
            // that wrote the session or rendered a freshly issued CSRF token is
            // specific to this visitor and must not become a shared entry.
            let wrote_session = request.session.as_ref().is_some_and(|h| {
                let st = h.lock();
                st.modified || st.regenerate || st.destroyed
            });
            if wrote_session
                || request
                    .context
                    .contains_key(crate::middleware::csrf::FRESH_TOKEN_KEY)
            {
                response.set_header("X-Cache", "BYPASS");
                return Ok(MiddlewareAction::Continue);
            }

            // Get cache key from context
            if let Some(serde_json::Value::String(cache_key)) = request.context.get("__cache_key") {
                // Check if response should be cached
                if self.should_cache_response(response) {
                    // Check for per-response TTL
                    let ttl_str = response
                        .headers
                        .get("x-cache-ttl")
                        .or_else(|| response.headers.get("X-Cache-TTL"));

                    let ttl = if let Some(s) = ttl_str {
                        s.parse::<u64>().unwrap_or(self.config.default_ttl)
                    } else {
                        self.config.default_ttl
                    };

                    // Create cached response
                    let cached_response = self.create_cached_response(response, ttl);

                    // Store in cache (fire and forget - but inside async we can await if we want, or spawn)
                    // Spawning is better for latency
                    let store = self.config.store.clone();
                    let key = cache_key.clone();
                    let cached = cached_response.clone();
                    tokio::spawn(async move {
                        let _ = store.set(&key, cached).await;
                    });

                    // Server-side cache only: no `Cache-Control` is added, so
                    // browsers and shared caches follow the handler's headers.
                    response.set_header("X-Cache", "MISS");
                } else {
                    response.set_header("X-Cache", "BYPASS");
                }
            }

            Ok(MiddlewareAction::Continue)
        })
    }

    fn priority(&self) -> i32 {
        -50 // Run after auth but before other processing
    }

    fn name(&self) -> &str {
        "cache"
    }
}

// ============================================================================
// Helper Functions
// ============================================================================

/// Whether the request carries credentials (`Authorization` or `Cookie`).
/// Request headers that carry a caller's credentials (lowercased, as stored).
const CREDENTIAL_HEADERS: [&str; 4] = [
    "authorization",
    "cookie",
    "x-api-key",
    "proxy-authorization",
];

/// Request-context keys the auth middleware set for an authenticated caller
/// (JWT claims, Basic user, API-key client — the key may come from a custom
/// header or the query string, which `CREDENTIAL_HEADERS` cannot see).
const AUTH_CONTEXT_KEYS: [&str; 4] = ["jwt_claims", "basic_auth_user", "api_key_client", "user"];

fn carries_credentials(request: &Request) -> bool {
    CREDENTIAL_HEADERS
        .iter()
        .any(|h| request.headers.contains_key(*h))
        || AUTH_CONTEXT_KEYS
            .iter()
            .any(|k| request.context.contains_key(*k))
}

/// Create a standard cache key from request.
pub fn create_cache_key(request: &Request) -> String {
    DefaultCacheKeyBuilder::new().build_key(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_cache_key_builder() {
        let builder = DefaultCacheKeyBuilder::new();
        let mut request = Request::default();

        request.method = "GET".to_string();
        request.path = "/api/users".to_string();

        let key = builder.build_key(&request);
        assert_eq!(key, "GET|/api/users");

        // With query params
        request
            .query_params
            .insert("limit".to_string(), "10".to_string());
        request
            .query_params
            .insert("offset".to_string(), "0".to_string());

        let key = builder.build_key(&request);
        assert!(key.contains("GET|/api/users"));
        assert!(key.contains("limit=10"));
        assert!(key.contains("offset=0"));
    }

    #[test]
    fn test_cache_config() {
        let config = CacheConfig::new()
            .ttl(600)
            .exclude_path("/admin")
            .include_path("/api")
            .include_query(false);

        assert_eq!(config.default_ttl, 600);
        assert!(config.exclude_paths.contains(&"/admin".to_string()));
        assert!(config.include_paths.contains(&"/api".to_string()));
        assert!(!config.include_query);
    }

    #[test]
    fn test_cached_response_expiry() {
        let response = CachedResponse {
            body: b"Hello World".to_vec(),
            status: 200,
            headers: HashMap::new(),
            cached_at: SystemTime::now(),
            ttl: 1, // 1 second
            etag: None,
            last_modified: None,
            tags: Vec::new(),
        };

        assert!(!response.is_expired());
        assert!(response.remaining_ttl() > 0);

        // Wait for expiry
        std::thread::sleep(std::time::Duration::from_secs(2));

        assert!(response.is_expired());
        assert_eq!(response.remaining_ttl(), 0);
    }

    #[test]
    fn test_cache_middleware_should_cache() {
        let middleware = CacheMiddleware::new();

        let mut request = Request::default();
        request.method = "GET".to_string();
        request.path = "/api/data".to_string();

        assert!(middleware.should_cache_request(&request));

        // Test excluded path
        request.path = "/health".to_string();
        assert!(!middleware.should_cache_request(&request));

        // Test wrong method
        request.path = "/api/data".to_string();
        request.method = "POST".to_string();
        assert!(!middleware.should_cache_request(&request));
    }

    #[test]
    fn config_key_options_reach_the_key() {
        let mw = CacheMiddleware::with_config(
            CacheConfig::new()
                .include_header("Accept-Language")
                .include_user(true)
                .include_query(false),
        );
        let mut a = Request::new("GET", "/p");
        a.query_params.insert("q".into(), "1".into());
        a.headers.insert("accept-language".into(), "de".into());
        a.context
            .insert("jwt_claims".into(), serde_json::json!({"sub": "alice"}));
        let mut b = a.clone_without_body();
        b.headers.insert("accept-language".into(), "fr".into());
        let mut c = a.clone_without_body();
        c.context
            .insert("jwt_claims".into(), serde_json::json!({"sub": "bob"}));
        let mut d = a.clone_without_body();
        d.query_params.insert("q".into(), "2".into());
        let ka = mw.cache_key(&a);
        assert_ne!(ka, mw.cache_key(&b));
        assert_ne!(ka, mw.cache_key(&c));
        assert_eq!(ka, mw.cache_key(&d), "query excluded");
    }

    #[test]
    fn key_separators_are_escaped() {
        let b = DefaultCacheKeyBuilder::new();
        let mut one = Request::new("GET", "/p");
        one.query_params.insert("a".into(), "1&b=2".into());
        let mut two = Request::new("GET", "/p");
        two.query_params.insert("a".into(), "1".into());
        two.query_params.insert("b".into(), "2".into());
        assert_ne!(b.build_key(&one), b.build_key(&two));
        let three = Request::new("GET", "/p|a=1");
        assert_ne!(b.build_key(&three), b.build_key(&two));
    }

    #[test]
    fn auth_context_counts_as_credentials() {
        let mw = CacheMiddleware::new();
        let mut r = Request::new("GET", "/p");
        assert!(mw.should_cache_request(&r));
        r.context
            .insert("api_key_client".into(), serde_json::json!("svc"));
        assert!(!mw.should_cache_request(&r));
    }

    #[test]
    fn etag_is_stable_and_vary_star_detected() {
        let mw = CacheMiddleware::new();
        let mut resp = Response::new(200);
        for i in 0..20 {
            resp.set_header(&format!("X-H{i}"), "v");
        }
        resp.set_body(b"body".to_vec());
        let tag = mw.generate_etag(&resp);
        let mut copy = Response::new(200);
        for i in (0..20).rev() {
            copy.set_header(&format!("X-H{i}"), "v");
        }
        copy.set_body(b"body".to_vec());
        assert_eq!(tag, mw.generate_etag(&copy));

        resp.set_header("Vary", "Origin, *");
        assert!(!mw.should_cache_response(&resp));
    }

    fn cached(content_type: &str, body: Vec<u8>) -> CachedResponse {
        let mut headers = HashMap::new();
        headers.insert("Content-Type".to_string(), content_type.to_string());
        headers.insert("Content-Length".to_string(), body.len().to_string());
        CachedResponse {
            body,
            status: 200,
            headers,
            cached_at: SystemTime::now(),
            ttl: 60,
            etag: Some("\"abc\"".into()),
            last_modified: Some("Thu, 01 Jan 2026 00:00:00 GMT".into()),
            tags: Vec::new(),
        }
    }

    #[test]
    fn restore_gzips_text_only_and_fixes_headers() {
        let mw = CacheMiddleware::new();
        let text = mw.restore_response(&cached("application/json", vec![b'a'; 4096]), true);
        assert_eq!(text.header("Content-Encoding"), Some("gzip"));
        assert!(text.header("Content-Length").is_none());
        assert_eq!(text.header("ETag"), Some("W/\"abc\""));

        let png = mw.restore_response(&cached("image/png", vec![7u8; 4096]), true);
        assert!(png.header("Content-Encoding").is_none());
        assert_eq!(png.header("ETag"), Some("\"abc\""));
    }

    #[test]
    fn conditional_hit_returns_304() {
        let mw = CacheMiddleware::new();
        let entry = cached("text/plain", b"x".to_vec());
        let mut r = Request::new("GET", "/p");
        r.headers.insert("if-none-match".into(), "W/\"abc\"".into());
        assert_eq!(
            mw.check_conditional_request(&r, &entry).unwrap().status,
            304
        );
        let mut r = Request::new("GET", "/p");
        r.headers.insert("if-none-match".into(), "\"zz\"".into());
        assert!(mw.check_conditional_request(&r, &entry).is_none());
        let mut r = Request::new("GET", "/p");
        r.headers.insert(
            "if-modified-since".into(),
            "Fri, 02 Jan 2026 00:00:00 GMT".into(),
        );
        assert!(mw.check_conditional_request(&r, &entry).is_some());
    }

    #[test]
    fn test_create_cache_key() {
        let mut request = Request::default();
        request.method = "GET".to_string();
        request.path = "/users".to_string();
        request
            .query_params
            .insert("sort".to_string(), "name".to_string());
        request
            .query_params
            .insert("limit".to_string(), "10".to_string());

        let key = create_cache_key(&request);
        assert!(key.contains("GET|/users"));
        assert!(key.contains("limit=10"));
        assert!(key.contains("sort=name"));
    }
}

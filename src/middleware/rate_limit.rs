//! Rate limiting middleware for Cello.
//!
//! Provides:
//! - Token bucket algorithm
//! - Sliding window algorithm
//! - Per-client rate limiting
//! - Custom key extraction

use dashmap::DashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{path_matches_skip, Middleware, MiddlewareAction, MiddlewareResult};
use crate::request::Request;
use crate::response::Response;

// ============================================================================
// Health Monitoring (For Adaptive Limiting)
// ============================================================================

/// Tracks service health for adaptive rate limiting.
#[derive(Debug)]
pub struct HealthMonitor {
    /// Total requests in current window
    total: AtomicU64,
    /// Error requests in current window (5xx)
    errors: AtomicU64,
    /// Window start time (unix sec)
    start: AtomicU64,
    /// Window size in seconds
    window: u64,
}

impl HealthMonitor {
    pub fn new(window_seconds: u64) -> Self {
        Self {
            total: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            start: AtomicU64::new(Self::now()),
            window: window_seconds,
        }
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    /// Record a request outcome.
    pub fn record(&self, is_error: bool) {
        let now = Self::now();
        let start = self.start.load(Ordering::Relaxed);

        if now >= start + self.window {
            // Reset window if needed
            // Use compare_exchange to ensure only one thread resets
            if self
                .start
                .compare_exchange(start, now, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                self.total.store(0, Ordering::SeqCst);
                self.errors.store(0, Ordering::SeqCst);
            }
        }

        self.total.fetch_add(1, Ordering::Relaxed);
        if is_error {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Get current error rate (0.0 - 1.0).
    pub fn error_rate(&self) -> f64 {
        let total = self.total.load(Ordering::Relaxed) as f64;
        if total == 0.0 {
            return 0.0;
        }
        let errors = self.errors.load(Ordering::Relaxed) as f64;
        errors / total
    }
}

// ============================================================================
// Rate Limit Store Trait
// ============================================================================

/// Rate limit state for a single key.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct RateLimitState {
    /// Remaining requests allowed
    pub remaining: u64,
    /// Total limit
    pub limit: u64,
    /// Reset time (Unix timestamp)
    pub reset: u64,
    /// Whether the limit was exceeded
    #[serde(default)]
    pub exceeded: bool,
}

/// Trait for rate limit storage backends.
pub trait RateLimitStore: Send + Sync {
    /// Check and consume a request for the given key.
    /// Returns the current state after the operation.
    fn check(&self, key: &str, config: &RateLimitConfig) -> RateLimitState;

    /// Get current state without consuming.
    fn peek(&self, key: &str, config: &RateLimitConfig) -> RateLimitState;

    /// Reset the rate limit for a key.
    fn reset(&self, key: &str);

    /// Cleanup expired entries.
    fn cleanup(&self);

    /// Number of keys held (0 when the store cannot tell).
    fn key_count(&self) -> usize {
        0
    }
}

/// Keys a store may hold before new keys fall back to the client IP (see
/// `RateLimitMiddleware::before`).
pub const MAX_KEYS: usize = 100_000;

// ============================================================================
// Token Bucket Algorithm
// ============================================================================

/// Token bucket configuration.
#[derive(Clone, Debug)]
pub struct TokenBucketConfig {
    /// Maximum tokens in bucket
    pub capacity: u64,
    /// Tokens added per second
    pub refill_rate: f64,
}

impl TokenBucketConfig {
    /// Create new token bucket config.
    pub fn new(capacity: u64, refill_rate: f64) -> Self {
        Self {
            capacity,
            refill_rate,
        }
    }

    /// Create config with requests per minute.
    pub fn per_minute(requests: u64) -> Self {
        Self {
            capacity: requests,
            refill_rate: requests as f64 / 60.0,
        }
    }

    /// Create config with requests per second.
    pub fn per_second(requests: u64) -> Self {
        Self {
            capacity: requests,
            refill_rate: requests as f64,
        }
    }

    /// Create config with requests per hour.
    pub fn per_hour(requests: u64) -> Self {
        Self {
            capacity: requests,
            refill_rate: requests as f64 / 3600.0,
        }
    }
}

impl Default for TokenBucketConfig {
    fn default() -> Self {
        Self::per_minute(60)
    }
}

/// Adaptive Rate Limiting Configuration.
#[derive(Clone, Debug)]
pub struct AdaptiveConfig {
    /// Base configuration (standard limit)
    pub base: TokenBucketConfig,
    /// Minimum limit when system is unhealthy
    pub min_capacity: u64,
    /// Error rate threshold (0.0 - 1.0) to start throttling
    pub error_threshold: f64,
}

impl AdaptiveConfig {
    pub fn new(base: TokenBucketConfig, min_capacity: u64, error_threshold: f64) -> Self {
        Self {
            base,
            min_capacity,
            error_threshold,
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Unix time at which `tokens` more tokens will have been refilled (rounded
/// up to whole seconds). Without refill the bucket never recovers: report a
/// minute, as before.
fn bucket_reset(tokens: f64, refill_rate: f64) -> u64 {
    let wait = if refill_rate > 0.0 {
        (tokens.max(0.0) / refill_rate).ceil()
    } else {
        60.0
    };
    unix_now().saturating_add(wait.min(u32::MAX as f64) as u64)
}

/// Token bucket state.
struct TokenBucketState {
    tokens: f64,
    last_refill: Instant,
}

/// In-memory token bucket store.
pub struct TokenBucketStore {
    buckets: DashMap<String, TokenBucketState>,
    health: Arc<HealthMonitor>,
    /// Seconds an idle bucket needs to refill completely (from the last config
    /// seen). A bucket idle that long is indistinguishable from a new one.
    full_refill_secs: AtomicU64,
}

impl TokenBucketStore {
    pub fn new() -> Self {
        Self {
            buckets: DashMap::new(),
            health: Arc::new(HealthMonitor::new(10)), // 10s window for health
            full_refill_secs: AtomicU64::new(3600),
        }
    }
}

impl Default for TokenBucketStore {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimitStore for TokenBucketStore {
    fn key_count(&self) -> usize {
        self.buckets.len()
    }

    fn check(&self, key: &str, config: &RateLimitConfig) -> RateLimitState {
        let (bucket_config, is_adaptive) = match config {
            RateLimitConfig::TokenBucket(c) => (c, false),
            RateLimitConfig::Adaptive(c) => (&c.base, true),
            _ => return self.peek(key, config),
        };

        // If adaptive, check health and adjust capacity
        let capacity = if is_adaptive {
            if let RateLimitConfig::Adaptive(c) = config {
                let error_rate = self.health.error_rate();
                if error_rate > c.error_threshold {
                    // Linearly interpolate between base.capacity and min_capacity
                    // Or just clamp to min_capacity for simplicity/safety
                    c.min_capacity
                } else {
                    bucket_config.capacity
                }
            } else {
                bucket_config.capacity
            }
        } else {
            bucket_config.capacity
        };

        let now = Instant::now();

        if bucket_config.refill_rate > 0.0 {
            let secs = (capacity as f64 / bucket_config.refill_rate).ceil() as u64;
            self.full_refill_secs.store(secs.max(1), Ordering::Relaxed);
        }

        let mut entry = self
            .buckets
            .entry(key.to_string())
            .or_insert_with(|| TokenBucketState {
                tokens: capacity as f64,
                last_refill: now,
            });

        // Refill tokens
        let elapsed = now.duration_since(entry.last_refill).as_secs_f64();
        let refill = elapsed * bucket_config.refill_rate;
        entry.tokens = (entry.tokens + refill).min(capacity as f64);
        entry.last_refill = now;

        // Try to consume a token
        if entry.tokens >= 1.0 {
            entry.tokens -= 1.0;
            RateLimitState {
                remaining: entry.tokens as u64,
                limit: capacity,
                // When the bucket is full again.
                reset: bucket_reset(capacity as f64 - entry.tokens, bucket_config.refill_rate),
                exceeded: false,
            }
        } else {
            RateLimitState {
                remaining: 0,
                limit: capacity,
                // When the next token arrives (drives `Retry-After`).
                reset: bucket_reset(1.0 - entry.tokens, bucket_config.refill_rate),
                exceeded: true,
            }
        }
    }

    fn peek(&self, key: &str, config: &RateLimitConfig) -> RateLimitState {
        let bucket_config = match config {
            RateLimitConfig::TokenBucket(c) => c,
            RateLimitConfig::Adaptive(c) => &c.base,
            _ => {
                return RateLimitState {
                    remaining: 0,
                    limit: 0,
                    reset: 0,
                    exceeded: false,
                }
            }
        };

        if let Some(entry) = self.buckets.get(key) {
            let exceeded = entry.tokens < 1.0;
            let missing = if exceeded {
                1.0 - entry.tokens
            } else {
                bucket_config.capacity as f64 - entry.tokens
            };
            RateLimitState {
                remaining: entry.tokens as u64,
                limit: bucket_config.capacity,
                reset: bucket_reset(missing, bucket_config.refill_rate),
                exceeded,
            }
        } else {
            RateLimitState {
                remaining: bucket_config.capacity,
                limit: bucket_config.capacity,
                reset: unix_now(),
                exceeded: false,
            }
        }
    }

    fn reset(&self, key: &str) {
        self.buckets.remove(key);
    }

    fn cleanup(&self) {
        // A bucket idle long enough to be full again carries no state.
        let idle = Duration::from_secs(self.full_refill_secs.load(Ordering::Relaxed));
        let now = Instant::now();
        self.buckets
            .retain(|_, state| now.duration_since(state.last_refill) < idle);
    }
}

// ============================================================================
// Sliding Window Algorithm
// ============================================================================

/// Sliding window configuration.
#[derive(Clone, Debug)]
pub struct SlidingWindowConfig {
    /// Maximum requests in window
    pub max_requests: u64,
    /// Window duration
    pub window: Duration,
}

impl SlidingWindowConfig {
    /// Create new sliding window config.
    pub fn new(max_requests: u64, window: Duration) -> Self {
        Self {
            max_requests,
            window,
        }
    }

    /// Create config with requests per minute.
    pub fn per_minute(requests: u64) -> Self {
        Self {
            max_requests: requests,
            window: Duration::from_secs(60),
        }
    }

    /// Create config with requests per second.
    pub fn per_second(requests: u64) -> Self {
        Self {
            max_requests: requests,
            window: Duration::from_secs(1),
        }
    }

    /// Create config with requests per hour.
    pub fn per_hour(requests: u64) -> Self {
        Self {
            max_requests: requests,
            window: Duration::from_secs(3600),
        }
    }
}

impl Default for SlidingWindowConfig {
    fn default() -> Self {
        Self::per_minute(60)
    }
}

/// Sliding window state.
struct SlidingWindowState {
    /// Request timestamps within the window
    timestamps: Vec<u64>,
    /// Window start time
    window_start: u64,
}

/// In-memory sliding window store.
pub struct SlidingWindowStore {
    windows: DashMap<String, SlidingWindowState>,
    /// Window length (seconds) from the last config seen, for cleanup.
    window_secs: AtomicU64,
}

impl SlidingWindowStore {
    pub fn new() -> Self {
        Self {
            windows: DashMap::new(),
            window_secs: AtomicU64::new(3600),
        }
    }
}

impl Default for SlidingWindowStore {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimitStore for SlidingWindowStore {
    fn key_count(&self) -> usize {
        self.windows.len()
    }

    fn check(&self, key: &str, config: &RateLimitConfig) -> RateLimitState {
        let window_config = match config {
            RateLimitConfig::SlidingWindow(c) => c,
            _ => return self.peek(key, config),
        };

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        // A request at second `ts` is inside the window while
        // `now - ts < window`: keeping `ts == now - window` held each request
        // for window + 1 seconds.
        let window_secs = window_config.window.as_secs();
        let window_start = now.saturating_sub(window_secs);
        self.window_secs
            .store(window_secs.max(1), Ordering::Relaxed);

        let mut entry = self
            .windows
            .entry(key.to_string())
            .or_insert_with(|| SlidingWindowState {
                timestamps: Vec::new(),
                window_start,
            });

        // Remove old timestamps
        entry.timestamps.retain(|&ts| ts > window_start);
        entry.window_start = window_start;
        // The oldest request leaves the window at `oldest + window`.
        let reset_time = entry
            .timestamps
            .first()
            .map_or(now + window_secs, |&oldest| oldest + window_secs);

        // Check if limit exceeded
        if entry.timestamps.len() as u64 >= window_config.max_requests {
            RateLimitState {
                remaining: 0,
                limit: window_config.max_requests,
                reset: reset_time,
                exceeded: true,
            }
        } else {
            // Add new timestamp
            entry.timestamps.push(now);
            RateLimitState {
                remaining: window_config.max_requests - entry.timestamps.len() as u64,
                limit: window_config.max_requests,
                reset: reset_time,
                exceeded: false,
            }
        }
    }

    fn peek(&self, key: &str, config: &RateLimitConfig) -> RateLimitState {
        let window_config = match config {
            RateLimitConfig::SlidingWindow(c) => c,
            _ => {
                return RateLimitState {
                    remaining: 0,
                    limit: 0,
                    reset: 0,
                    exceeded: false,
                }
            }
        };

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let window_start = now.saturating_sub(window_config.window.as_secs());
        let reset_time = now + window_config.window.as_secs();

        if let Some(entry) = self.windows.get(key) {
            let count = entry
                .timestamps
                .iter()
                .filter(|&&ts| ts > window_start)
                .count() as u64;

            RateLimitState {
                remaining: window_config.max_requests.saturating_sub(count),
                limit: window_config.max_requests,
                reset: reset_time,
                exceeded: count >= window_config.max_requests,
            }
        } else {
            RateLimitState {
                remaining: window_config.max_requests,
                limit: window_config.max_requests,
                reset: reset_time,
                exceeded: false,
            }
        }
    }

    fn reset(&self, key: &str) {
        self.windows.remove(key);
    }

    fn cleanup(&self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        // Remove entries with nothing left inside the window.
        let horizon = now.saturating_sub(self.window_secs.load(Ordering::Relaxed));
        self.windows
            .retain(|_, state| state.timestamps.iter().any(|&ts| ts > horizon));
    }
}

// ============================================================================
// Fixed Window Counter (Simpler Alternative)
// ============================================================================

/// Fixed window state.
struct FixedWindowState {
    count: AtomicU64,
    window_start: u64,
}

/// In-memory fixed window store (simpler but less accurate).
pub struct FixedWindowStore {
    windows: DashMap<String, FixedWindowState>,
    window_seconds: u64,
}

impl FixedWindowStore {
    pub fn new(window_seconds: u64) -> Self {
        Self {
            windows: DashMap::new(),
            // A zero-length window would divide by zero on every check.
            window_seconds: window_seconds.max(1),
        }
    }

    fn current_window(&self) -> u64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        now / self.window_seconds
    }
}

impl RateLimitStore for FixedWindowStore {
    fn key_count(&self) -> usize {
        self.windows.len()
    }

    fn check(&self, key: &str, config: &RateLimitConfig) -> RateLimitState {
        let limit = match config {
            RateLimitConfig::TokenBucket(c) => c.capacity,
            RateLimitConfig::SlidingWindow(c) => c.max_requests,
            RateLimitConfig::Adaptive(c) => c.base.capacity,
        };

        let current_window = self.current_window();
        let reset_time = (current_window + 1) * self.window_seconds;

        let mut entry = self
            .windows
            .entry(key.to_string())
            .or_insert_with(|| FixedWindowState {
                count: AtomicU64::new(0),
                window_start: current_window,
            });

        // Reset counter when window rolls over
        if entry.window_start != current_window {
            entry.count.store(0, Ordering::SeqCst);
            entry.window_start = current_window;
        }

        let count = entry.count.fetch_add(1, Ordering::SeqCst);

        if count >= limit {
            entry.count.fetch_sub(1, Ordering::SeqCst); // Undo increment
            RateLimitState {
                remaining: 0,
                limit,
                reset: reset_time,
                exceeded: true,
            }
        } else {
            RateLimitState {
                remaining: limit - count - 1,
                limit,
                reset: reset_time,
                exceeded: false,
            }
        }
    }

    fn peek(&self, key: &str, config: &RateLimitConfig) -> RateLimitState {
        let limit = match config {
            RateLimitConfig::TokenBucket(c) => c.capacity,
            RateLimitConfig::SlidingWindow(c) => c.max_requests,
            RateLimitConfig::Adaptive(c) => c.base.capacity,
        };

        let current_window = self.current_window();
        let reset_time = (current_window + 1) * self.window_seconds;

        if let Some(entry) = self.windows.get(key) {
            if entry.window_start == current_window {
                let count = entry.count.load(Ordering::SeqCst);
                return RateLimitState {
                    remaining: limit.saturating_sub(count),
                    limit,
                    reset: reset_time,
                    exceeded: count >= limit,
                };
            }
        }

        RateLimitState {
            remaining: limit,
            limit,
            reset: reset_time,
            exceeded: false,
        }
    }

    fn reset(&self, key: &str) {
        self.windows.remove(key);
    }

    fn cleanup(&self) {
        let current_window = self.current_window();
        self.windows
            .retain(|_, state| state.window_start + 1 >= current_window);
    }
}

// ============================================================================
// Rate Limit Configuration
// ============================================================================

/// Rate limit algorithm configuration.
#[derive(Clone, Debug)]
pub enum RateLimitConfig {
    TokenBucket(TokenBucketConfig),
    SlidingWindow(SlidingWindowConfig),
    Adaptive(AdaptiveConfig),
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        RateLimitConfig::TokenBucket(TokenBucketConfig::default())
    }
}

// ============================================================================
// Key Extraction
// ============================================================================

/// First 128 bits of SHA-256, hex.
fn short_digest(value: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(&Sha256::digest(value.as_bytes())[..16])
}

/// Key extractor function type.
pub type KeyExtractor = Arc<dyn Fn(&Request) -> String + Send + Sync>;

/// Built-in key extractors.
pub struct KeyExtractors;

impl KeyExtractors {
    /// Extract the client IP address.
    ///
    /// This is the address the server resolved for the request: the TCP peer,
    /// or — only when the peer is a trusted proxy (`App.set_trusted_proxies`) —
    /// the client named in `X-Forwarded-For`. Forwarding headers sent by an
    /// untrusted client are ignored, so a client cannot pick a fresh bucket per
    /// request or push everyone else into a shared one.
    pub fn client_ip() -> KeyExtractor {
        Arc::new(|request: &Request| {
            request
                .client_addr
                .or(request.remote_addr)
                .map(|ip| ip.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        })
    }

    /// Key by authenticated user (`context["user"]["id"]`, or the JWT `sub`
    /// claim in `context["jwt_claims"]`), else by client IP.
    pub fn user_or_ip() -> KeyExtractor {
        let ip = Self::client_ip();
        Arc::new(move |request: &Request| {
            let user = request
                .context
                .get("user")
                .and_then(|u| u.get("id").or_else(|| u.get("sub")))
                .or_else(|| request.context.get("jwt_claims").and_then(|c| c.get("sub")));
            match user {
                Some(serde_json::Value::String(s)) => format!("user:{s}"),
                Some(v) if !v.is_null() => format!("user:{v}"),
                _ => format!("ip:{}", ip(request)),
            }
        })
    }

    /// Key by a request header (e.g. an API key), else by client IP.
    pub fn header_or_ip(header_name: &str) -> KeyExtractor {
        let header = header_name.to_lowercase();
        let ip = Self::client_ip();
        Arc::new(
            move |request: &Request| match request.headers.get(&header) {
                // Hashed: a key costs a fixed 32 bytes however long the
                // header is, and the raw value (often a credential) is not
                // kept in memory.
                Some(v) if !v.is_empty() => format!("h:{}", short_digest(v)),
                _ => format!("ip:{}", ip(request)),
            },
        )
    }

    /// Extract user ID from context.
    pub fn user_id(context_key: &str) -> KeyExtractor {
        let key = context_key.to_string();
        Arc::new(move |request: &Request| {
            request
                .context
                .get(&key)
                .and_then(|v| v.as_str())
                .unwrap_or("anonymous")
                .to_string()
        })
    }

    /// Extract API key from header.
    ///
    /// The key is stored as a digest (the raw value is a credential and must
    /// not sit in the limiter's memory); requests without a key are limited
    /// per client IP instead of sharing one "unknown" bucket that a single
    /// client could exhaust for everyone.
    pub fn api_key(header_name: &str) -> KeyExtractor {
        let header = header_name.to_lowercase();
        let ip = Self::client_ip();
        Arc::new(
            move |request: &Request| match request.headers.get(&header) {
                Some(v) if !v.is_empty() => format!("key:{}", short_digest(v)),
                _ => format!("ip:{}", ip(request)),
            },
        )
    }

    /// Combine multiple keys (e.g., IP + user ID).
    pub fn composite(extractors: Vec<KeyExtractor>) -> KeyExtractor {
        Arc::new(move |request: &Request| {
            extractors
                .iter()
                .map(|e| e(request))
                .collect::<Vec<_>>()
                .join(":")
        })
    }
}

// ============================================================================
// Rate Limit Middleware
// ============================================================================

/// Rate limiting middleware.
pub struct RateLimitMiddleware {
    /// Requests since the last store cleanup.
    checks: AtomicU64,
    /// The store is over `MAX_KEYS`: new requests use the overflow key.
    overflow: AtomicBool,
    store: Arc<dyn RateLimitStore>,
    config: RateLimitConfig,
    key_extractor: KeyExtractor,
    skip_paths: Vec<String>,
    headers_enabled: bool,
    custom_exceeded_response: Option<Arc<dyn Fn() -> Response + Send + Sync>>,
    health: Option<Arc<HealthMonitor>>,
}

impl RateLimitMiddleware {
    /// Create new rate limit middleware with token bucket.
    pub fn token_bucket(config: TokenBucketConfig) -> Self {
        Self {
            checks: AtomicU64::new(0),
            overflow: AtomicBool::new(false),
            store: Arc::new(TokenBucketStore::new()),
            config: RateLimitConfig::TokenBucket(config),
            key_extractor: KeyExtractors::client_ip(),
            skip_paths: Vec::new(),
            headers_enabled: true,
            custom_exceeded_response: None,
            health: None,
        }
    }

    /// Create new rate limit middleware with sliding window.
    pub fn sliding_window(config: SlidingWindowConfig) -> Self {
        Self {
            checks: AtomicU64::new(0),
            overflow: AtomicBool::new(false),
            store: Arc::new(SlidingWindowStore::new()),
            config: RateLimitConfig::SlidingWindow(config),
            key_extractor: KeyExtractors::client_ip(),
            skip_paths: Vec::new(),
            headers_enabled: true,
            custom_exceeded_response: None,
            health: None,
        }
    }

    /// Create new adaptive rate limit middleware.
    pub fn adaptive(config: AdaptiveConfig) -> Self {
        let store = TokenBucketStore::new();
        let health = store.health.clone();

        Self {
            checks: AtomicU64::new(0),
            overflow: AtomicBool::new(false),
            store: Arc::new(store),
            config: RateLimitConfig::Adaptive(config),
            key_extractor: KeyExtractors::client_ip(),
            skip_paths: Vec::new(),
            headers_enabled: true,
            custom_exceeded_response: None,
            health: Some(health),
        }
    }

    /// Create rate limiter with custom store.
    pub fn with_store<S: RateLimitStore + 'static>(store: S, config: RateLimitConfig) -> Self {
        Self {
            checks: AtomicU64::new(0),
            overflow: AtomicBool::new(false),
            store: Arc::new(store),
            config,
            key_extractor: KeyExtractors::client_ip(),
            skip_paths: Vec::new(),
            headers_enabled: true,
            custom_exceeded_response: None,
            health: None,
        }
    }

    /// Set key extractor.
    pub fn key<F>(mut self, extractor: F) -> Self
    where
        F: Fn(&Request) -> String + Send + Sync + 'static,
    {
        self.key_extractor = Arc::new(extractor);
        self
    }

    /// Set key extractor from built-in.
    pub fn key_extractor(mut self, extractor: KeyExtractor) -> Self {
        self.key_extractor = extractor;
        self
    }

    /// Skip rate limiting for specific paths.
    pub fn skip_path(mut self, path: &str) -> Self {
        self.skip_paths.push(path.to_string());
        self
    }

    /// Disable rate limit headers.
    pub fn without_headers(mut self) -> Self {
        self.headers_enabled = false;
        self
    }

    /// Set custom response for exceeded limits.
    pub fn exceeded_response<F>(mut self, response_fn: F) -> Self
    where
        F: Fn() -> Response + Send + Sync + 'static,
    {
        self.custom_exceeded_response = Some(Arc::new(response_fn));
        self
    }

    /// Add rate limit headers to response.
    fn add_headers(&self, response: &mut Response, state: &RateLimitState) {
        if self.headers_enabled {
            response.set_header("X-RateLimit-Limit", &state.limit.to_string());
            response.set_header("X-RateLimit-Remaining", &state.remaining.to_string());
            response.set_header("X-RateLimit-Reset", &state.reset.to_string());
        }
    }
}

impl Middleware for RateLimitMiddleware {
    fn before(&self, request: &mut Request) -> MiddlewareResult {
        // Check if path should be skipped
        for skip_path in &self.skip_paths {
            if path_matches_skip(&request.path, skip_path) {
                return Ok(MiddlewareAction::Continue);
            }
        }

        // Keys are per client, so the store grows with distinct clients; sweep
        // entries that no longer carry state every few thousand requests.
        let n = self.checks.fetch_add(1, Ordering::Relaxed);
        if n % 4096 == 4095 {
            self.store.cleanup();
        }
        // A client that sends a fresh key on every request (a new header
        // value) would grow the store for the whole window. The size is
        // sampled every 256 checks; past `MAX_KEYS` (after a sweep), keys
        // share their client's IP bucket instead of adding one.
        if n % 256 == 255 {
            let mut over = self.store.key_count() >= MAX_KEYS;
            if over {
                self.store.cleanup();
                over = self.store.key_count() >= MAX_KEYS;
            }
            self.overflow.store(over, Ordering::Relaxed);
        }

        // Extract key
        let key = if self.overflow.load(Ordering::Relaxed) {
            let ip = request
                .client_addr
                .or(request.remote_addr)
                .map(|ip| ip.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            format!("overflow:{ip}")
        } else {
            (self.key_extractor)(request)
        };

        // Check rate limit
        let state = self.store.check(&key, &self.config);

        // Store state for after middleware
        request.context.insert(
            "rate_limit_state".to_string(),
            serde_json::json!({
                "remaining": state.remaining,
                "limit": state.limit,
                "reset": state.reset,
            }),
        );

        if state.exceeded {
            if let Some(ref response_fn) = self.custom_exceeded_response {
                let mut response = response_fn();
                self.add_headers(&mut response, &state);
                return Ok(MiddlewareAction::Stop(response));
            }

            let retry_after = state.reset.saturating_sub(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
            );

            let mut response = Response::new(429);
            response.set_header("Content-Type", "application/json");
            response.set_header("Retry-After", &retry_after.to_string());
            self.add_headers(&mut response, &state);
            response.set_body(
                serde_json::json!({
                    "error": "Too Many Requests",
                    "message": "Rate limit exceeded. Please try again later.",
                    "retry_after": retry_after,
                })
                .to_string()
                .into_bytes(),
            );

            return Ok(MiddlewareAction::Stop(response));
        }

        Ok(MiddlewareAction::Continue)
    }

    fn after(&self, request: &Request, response: &mut Response) -> MiddlewareResult {
        // Add rate limit headers to successful responses
        if let Some(state_value) = request.context.get("rate_limit_state") {
            if let Ok(state) = serde_json::from_value::<RateLimitState>(state_value.clone()) {
                self.add_headers(response, &state);
            }
        }

        // Update health monitor if adaptive. Early responses (our own 429s, auth
        // rejections, cache HITs) say nothing about backend health; counting
        // them as successes would dilute the error rate during an outage.
        if request.context.contains_key(super::EARLY_RESPONSE_KEY) {
            return Ok(MiddlewareAction::Continue);
        }
        if let Some(ref health) = self.health {
            let is_error = response.status >= 500;
            health.record(is_error);
        }

        Ok(MiddlewareAction::Continue)
    }

    fn priority(&self) -> i32 {
        -40 // Run after auth but early
    }

    fn name(&self) -> &str {
        "rate_limit"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_window_zero_does_not_panic() {
        let store = FixedWindowStore::new(0);
        let cfg = RateLimitConfig::SlidingWindow(SlidingWindowConfig::per_second(1));
        assert!(!store.check("k", &cfg).exceeded);
        assert!(store.check("k", &cfg).exceeded);
    }

    #[test]
    fn token_bucket_reset_follows_refill_rate() {
        let store = TokenBucketStore::new();
        // One token per 10 s.
        let cfg = RateLimitConfig::TokenBucket(TokenBucketConfig::new(1, 0.1));
        assert!(!store.check("k", &cfg).exceeded);
        let st = store.check("k", &cfg);
        assert!(st.exceeded);
        let wait = st.reset - unix_now();
        assert!((9..=10).contains(&wait), "{wait}");
        // Fast refill: reset within a second, not 60.
        let fast = RateLimitConfig::TokenBucket(TokenBucketConfig::new(1, 100.0));
        store.check("f", &fast);
        let st = store.check("f", &fast);
        assert!(st.reset - unix_now() <= 1);
    }

    #[test]
    fn sliding_window_holds_requests_for_window_only() {
        let store = SlidingWindowStore::new();
        let now = unix_now();
        store.windows.insert(
            "k".into(),
            SlidingWindowState {
                timestamps: vec![now - 60],
                window_start: 0,
            },
        );
        let cfg =
            RateLimitConfig::SlidingWindow(SlidingWindowConfig::new(1, Duration::from_secs(60)));
        // The request 60 s ago is outside a 60 s window.
        assert!(!store.check("k", &cfg).exceeded);
    }

    #[test]
    fn api_key_extractor_hashes_and_falls_back_to_ip() {
        let ex = KeyExtractors::api_key("X-API-Key");
        let mut r = Request::new("GET", "/");
        r.headers.insert("x-api-key".into(), "secret-key".into());
        let k = ex(&r);
        assert!(!k.contains("secret-key"));
        let mut a = Request::new("GET", "/");
        a.remote_addr = Some("10.0.0.1".parse().unwrap());
        let mut b = Request::new("GET", "/");
        b.remote_addr = Some("10.0.0.2".parse().unwrap());
        assert_ne!(ex(&a), ex(&b));
    }

    #[test]
    fn test_token_bucket_config() {
        let config = TokenBucketConfig::per_minute(60);
        assert_eq!(config.capacity, 60);
        assert!((config.refill_rate - 1.0).abs() < 0.01);
    }

    #[test]
    fn test_sliding_window_config() {
        let config = SlidingWindowConfig::per_hour(100);
        assert_eq!(config.max_requests, 100);
        assert_eq!(config.window, Duration::from_secs(3600));
    }

    #[test]
    fn test_token_bucket_store() {
        let store = TokenBucketStore::new();
        let config = RateLimitConfig::TokenBucket(TokenBucketConfig::new(10, 1.0));

        // First request should succeed
        let state = store.check("test_key", &config);
        assert!(!state.exceeded);
        assert_eq!(state.remaining, 9);

        // Consume all tokens
        for _ in 0..9 {
            store.check("test_key", &config);
        }

        // Next request should be rate limited
        let state = store.check("test_key", &config);
        assert!(state.exceeded);
    }

    #[test]
    fn test_client_ip_ignores_untrusted_forwarded_for() {
        let extract = KeyExtractors::client_ip();
        let mut req = Request::new("GET", "/");
        req.remote_addr = Some("203.0.113.9".parse().unwrap());
        req.client_addr = Some("203.0.113.9".parse().unwrap());
        req.headers
            .insert("x-forwarded-for".into(), "1.2.3.4".into());
        assert_eq!(extract(&req), "203.0.113.9");
    }

    #[test]
    fn test_token_bucket_cleanup_drops_refilled() {
        let store = TokenBucketStore::new();
        let config = RateLimitConfig::TokenBucket(TokenBucketConfig::new(10, 1000.0));
        store.check("a", &config);
        std::thread::sleep(Duration::from_millis(1100));
        store.cleanup();
        assert_eq!(store.buckets.len(), 0);
    }

    #[test]
    fn test_sliding_window_store() {
        let store = SlidingWindowStore::new();
        let config =
            RateLimitConfig::SlidingWindow(SlidingWindowConfig::new(5, Duration::from_secs(60)));

        // First 5 requests should succeed
        for i in 0..5 {
            let state = store.check("test_key", &config);
            assert!(!state.exceeded, "Request {} should not be rate limited", i);
        }

        // 6th request should be rate limited
        let state = store.check("test_key", &config);
        assert!(state.exceeded);
    }
}

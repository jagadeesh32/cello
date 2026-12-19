//! Advanced middleware system for Cello.
//!
//! This module provides:
//! - Core middleware trait and chain
//! - Authentication (JWT, Basic, API Key)
//! - Rate limiting (Token bucket, Sliding window)
//! - Session management (Cookie, Redis)
//! - Static file serving
//! - Security headers (CSP, HSTS, etc.)
//! - Request validation (Body limit, CSRF)
//! - Request tracking (Request ID, ETag)
//! - OpenTelemetry distributed tracing (Enterprise)
//! - Health checks (Enterprise)
//! - Database connection pooling (Enterprise)
//! - GraphQL support (Enterprise)
//! - Message queue adapters (Enterprise)

pub mod auth;
pub mod body_limit;
pub mod cache;
pub mod circuit_breaker;
pub mod cors;
pub mod csrf;
pub mod etag;
pub mod exception_handler;
pub mod guards;
pub mod prometheus;
pub mod rate_limit;
pub mod request_id;
pub mod security;
pub mod session;
pub mod static_files;

// Enterprise modules
pub mod database;
pub mod graphql;
pub mod graphql_plan;
pub mod health;
pub mod messaging;
pub mod redis;
pub mod telemetry;

// v0.9.0 - API Protocol modules
pub mod grpc;

// v0.10.0 - Advanced Pattern modules
pub mod cqrs;
pub mod eventsourcing;
pub mod saga;

// Re-export DTO types from the dto module
pub use crate::dto::*;

use parking_lot::RwLock;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::request::Request;
use crate::response::Response;

// Re-export all middleware types
pub use auth::{ApiKeyAuth, BasicAuth, JwtAuth};
pub use body_limit::BodyLimitMiddleware;
pub use cache::{
    create_cache_key, CacheConfig, CacheError, CacheKeyBuilder, CacheMiddleware, CacheStore,
    CachedResponse, DefaultCacheKeyBuilder, InMemoryCacheStore,
};
pub use circuit_breaker::{CircuitBreakerConfig, CircuitBreakerMiddleware};
pub use cors::CorsMiddleware;
pub use csrf::CsrfMiddleware;
pub use etag::EtagMiddleware;
pub use exception_handler::{
    AuthenticationErrorHandler, AuthorizationErrorHandler, CustomExceptionHandler,
    ExceptionContext, ExceptionHandler, ExceptionHandlerConfig, ExceptionHandlerMiddleware,
    InternalServerErrorHandler, NotFoundErrorHandler, ValidationErrorHandler,
};
pub use guards::{
    AndGuard, AuthenticatedGuard, CustomGuard, Guard, GuardsMiddleware, NotGuard, OrGuard,
    PermissionGuard, RoleGuard,
};
pub use prometheus::{PrometheusConfig, PrometheusMetrics, PrometheusMiddleware};
pub use rate_limit::{RateLimitMiddleware, RateLimitStore, SlidingWindowConfig, TokenBucketConfig};
pub use request_id::RequestIdMiddleware;
pub use security::{ContentSecurityPolicy, HstsConfig, SecurityHeadersMiddleware};
pub use session::{InMemorySessionStore, SessionMiddleware, SessionStore};
pub use static_files::StaticFilesMiddleware;

// Enterprise module re-exports
pub use database::{
    DatabaseConfig, DatabaseConnection, DatabaseError, DatabasePool, DatabaseStats, FromSql,
    MockDatabasePool, Row, SqlValue, ToSql,
};
pub use graphql::{
    GraphQLConfig, GraphQLError, GraphQLMiddleware, GraphQLRequest, GraphQLResponse, GraphQLSchema,
    ResolverContext, ResolverFn,
};
pub use health::{
    HealthCheckConfig, HealthCheckMiddleware, HealthCheckResult, HealthReport, HealthStatus,
    SystemInfo,
};
pub use messaging::{
    KafkaConfig, Message, MessageConsumer, MessageProducer, MessageQueueConfig, MessageResult,
    MessagingError, MessagingStats, MockConsumer, MockProducer, ProducerConfig, RabbitMQConfig,
    SqsConfig,
};
pub use redis::{
    MockRedisClient, RedisClient, RedisConfig, RedisError, RedisPoolMetrics, RedisStats, RedisValue,
};
pub use telemetry::{
    OpenTelemetryConfig, OpenTelemetryMiddleware, TelemetryMetrics, TelemetryStats, TraceContext,
};

// v0.9.0 - API Protocol re-exports
pub use grpc::{
    GrpcConfig, GrpcError, GrpcMethodDef, GrpcMethodType, GrpcRequest, GrpcResponse, GrpcServer,
    GrpcServiceDef, GrpcStats, GrpcStatus,
};

// v0.10.0 - Advanced Pattern re-exports
pub use cqrs::{
    Command, CommandBus, CommandResult, CqrsConfig, CqrsError, CqrsStats, QueryBus, QueryDef,
    QueryResult,
};
pub use eventsourcing::{
    AggregateState, Event, EventSourcingConfig, EventSourcingError, EventSourcingStats, EventStore,
    InMemoryEventStore, Snapshot,
};
pub use saga::{
    SagaConfig, SagaDefinition, SagaError, SagaExecution, SagaOrchestrator, SagaStats, SagaStatus,
    SagaStep, SagaStepDef, StepStatus,
};

// ============================================================================
// Core Middleware Types
// ============================================================================

/// Result type for middleware operations.
pub type MiddlewareResult = Result<MiddlewareAction, MiddlewareError>;

/// Async middleware result.
pub type AsyncMiddlewareResult = Pin<Box<dyn Future<Output = MiddlewareResult> + Send>>;

/// Action to take after middleware execution.
#[derive(Debug, Clone)]
pub enum MiddlewareAction {
    /// Continue to next middleware/handler
    Continue,
    /// Stop processing and return response immediately
    Stop(Response),
}

/// Middleware error type.
#[derive(Debug, Clone)]
pub struct MiddlewareError {
    pub message: String,
    pub status: u16,
    pub code: Option<String>,
}

impl MiddlewareError {
    #[inline]
    pub fn new(message: &str, status: u16) -> Self {
        MiddlewareError {
            message: message.to_string(),
            status,
            code: None,
        }
    }

    pub fn with_code(mut self, code: &str) -> Self {
        self.code = Some(code.to_string());
        self
    }

    pub fn internal(message: &str) -> Self {
        Self::new(message, 500).with_code("INTERNAL_ERROR")
    }

    pub fn bad_request(message: &str) -> Self {
        Self::new(message, 400).with_code("BAD_REQUEST")
    }

    pub fn unauthorized(message: &str) -> Self {
        Self::new(message, 401).with_code("UNAUTHORIZED")
    }

    pub fn forbidden(message: &str) -> Self {
        Self::new(message, 403).with_code("FORBIDDEN")
    }

    pub fn not_found(message: &str) -> Self {
        Self::new(message, 404).with_code("NOT_FOUND")
    }

    pub fn too_many_requests(message: &str) -> Self {
        Self::new(message, 429).with_code("TOO_MANY_REQUESTS")
    }

    pub fn payload_too_large(message: &str) -> Self {
        Self::new(message, 413).with_code("PAYLOAD_TOO_LARGE")
    }
}

/// Request-context key set on responses produced before the handler ran (a
/// middleware `Stop`/error, guard rejection, cache HIT, unrouted endpoint).
pub const EARLY_RESPONSE_KEY: &str = "__cello_early_response";

/// Check if a request path matches a skip pattern.
///
/// Matches when:
/// - `path == pattern` (exact match), or
/// - `path` starts with `pattern/` (sub-path match)
///
/// Without the trailing-slash check, a pattern like `/health` would also
/// skip `/healthz`, allowing an auth bypass.
#[inline]
pub(super) fn path_matches_skip(path: &str, pattern: &str) -> bool {
    // A trailing slash on the pattern means the same subtree (`/api/` ==
    // `/api`). The bare root `/` matches only `/` itself: treating it as
    // "everything" would silently disable e.g. auth for the whole app when a
    // user meant to make the home page public (fail closed).
    let pattern = pattern.trim_end_matches('/');
    if pattern.is_empty() {
        return path == "/";
    }
    match path.strip_prefix(pattern) {
        Some(rest) => rest.is_empty() || rest.starts_with('/'),
        None => false,
    }
}

impl std::fmt::Display for MiddlewareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(code) = &self.code {
            write!(f, "[{}] {}", code, self.message)
        } else {
            write!(f, "{}", self.message)
        }
    }
}

impl std::error::Error for MiddlewareError {}

/// Trait for implementing synchronous middleware.
pub trait Middleware: Send + Sync {
    /// Called before the request is handled.
    #[inline]
    fn before(&self, _request: &mut Request) -> MiddlewareResult {
        Ok(MiddlewareAction::Continue)
    }

    /// Called after the response is generated.
    #[inline]
    fn after(&self, _request: &Request, _response: &mut Response) -> MiddlewareResult {
        Ok(MiddlewareAction::Continue)
    }

    /// Middleware priority (lower = runs first).
    #[inline]
    fn priority(&self) -> i32 {
        0
    }

    /// Middleware name for debugging.
    #[inline]
    fn name(&self) -> &str {
        "unnamed"
    }

    /// Whether this middleware should run for a given path.
    #[inline]
    fn should_run(&self, _path: &str) -> bool {
        true
    }

    /// Get route patterns to skip (if any).
    #[inline]
    fn skip_paths(&self) -> &[String] {
        &[]
    }

    /// Whether this middleware directly serves the given path even when no
    /// route matched (e.g. health checks, metrics). When `true`, the router's
    /// fast-404 path gives this middleware's `before` hook a chance to respond
    /// instead of returning 404. Such a request still runs the full chain first
    /// (auth, rate limits), with path owners deferred to the end — see
    /// `MiddlewareChain::execute_before_deferring_owners`.
    #[inline]
    fn serves_unrouted(&self, _method: &str, _path: &str) -> bool {
        false
    }
}

/// Trait for implementing asynchronous middleware.
pub trait AsyncMiddleware: Send + Sync {
    /// Called before the request is handled (async).
    fn before_async<'a>(
        &'a self,
        request: &'a mut Request,
    ) -> Pin<Box<dyn Future<Output = MiddlewareResult> + Send + 'a>> {
        Box::pin(async move {
            let _ = request;
            Ok(MiddlewareAction::Continue)
        })
    }

    /// Called after the response is generated (async).
    fn after_async<'a>(
        &'a self,
        request: &'a Request,
        response: &'a mut Response,
    ) -> Pin<Box<dyn Future<Output = MiddlewareResult> + Send + 'a>> {
        Box::pin(async move {
            let _ = (request, response);
            Ok(MiddlewareAction::Continue)
        })
    }

    /// Middleware priority (lower = runs first).
    #[inline]
    fn priority(&self) -> i32 {
        0
    }

    /// Middleware name for debugging.
    #[inline]
    fn name(&self) -> &str {
        "unnamed_async"
    }

    /// Whether this async middleware directly serves the given path even when
    /// no route matched (e.g. a GraphQL endpoint/playground). When `true`, the
    /// router's fast-404 path gives this middleware's `before_async` hook a
    /// chance to respond, after every other async middleware.
    #[inline]
    fn serves_unrouted(&self, _method: &str, _path: &str) -> bool {
        false
    }
}

/// A wrapper for middleware with priority.
struct MiddlewareEntry {
    middleware: Arc<dyn Middleware>,
    priority: i32,
}

/// A wrapper for async middleware with priority.
#[derive(Clone)]
struct AsyncMiddlewareEntry {
    middleware: Arc<dyn AsyncMiddleware>,
    priority: i32,
}

/// Middleware chain that manages multiple middleware in order.
#[derive(Clone)]
pub struct MiddlewareChain {
    sync_middlewares: Arc<RwLock<Vec<MiddlewareEntry>>>,
    async_middlewares: Arc<RwLock<Vec<AsyncMiddlewareEntry>>>,
}

impl MiddlewareChain {
    /// Create a new empty middleware chain.
    pub fn new() -> Self {
        MiddlewareChain {
            sync_middlewares: Arc::new(RwLock::new(Vec::new())),
            async_middlewares: Arc::new(RwLock::new(Vec::new())),
        }
    }

    /// Add a synchronous middleware to the chain.
    pub fn add<M: Middleware + 'static>(&self, middleware: M) {
        let priority = middleware.priority();
        let entry = MiddlewareEntry {
            middleware: Arc::new(middleware),
            priority,
        };

        let mut middlewares = self.sync_middlewares.write();
        middlewares.push(entry);
        middlewares.sort_by_key(|e| e.priority);
    }

    /// Add an asynchronous middleware to the chain.
    pub fn add_async<M: AsyncMiddleware + 'static>(&self, middleware: M) {
        let priority = middleware.priority();
        let entry = AsyncMiddlewareEntry {
            middleware: Arc::new(middleware),
            priority,
        };

        let mut middlewares = self.async_middlewares.write();
        middlewares.push(entry);
        middlewares.sort_by_key(|e| e.priority);
    }

    /// Execute all sync middleware before handlers.
    #[inline]
    pub fn execute_before(&self, request: &mut Request) -> MiddlewareResult {
        let middlewares = self.sync_middlewares.read();
        for entry in middlewares.iter() {
            if !entry.middleware.should_run(&request.path) {
                continue;
            }
            match entry.middleware.before(request)? {
                MiddlewareAction::Continue => continue,
                action @ MiddlewareAction::Stop(_) => return Ok(action),
            }
        }
        Ok(MiddlewareAction::Continue)
    }

    /// Execute all sync middleware before handlers, with path owners deferred.
    ///
    /// Middleware that claim the path via `serves_unrouted` run last instead of
    /// in priority order: an unrouted endpoint such as `/health` must not answer
    /// before authentication and rate limiting ran.
    pub fn execute_before_deferring_owners(&self, request: &mut Request) -> MiddlewareResult {
        let middlewares = self.sync_middlewares.read();
        for owners_pass in [false, true] {
            for entry in middlewares.iter() {
                let owns = entry
                    .middleware
                    .serves_unrouted(&request.method, &request.path);
                if owns != owners_pass || !entry.middleware.should_run(&request.path) {
                    continue;
                }
                match entry.middleware.before(request)? {
                    MiddlewareAction::Continue => continue,
                    action @ MiddlewareAction::Stop(_) => return Ok(action),
                }
            }
        }
        Ok(MiddlewareAction::Continue)
    }

    /// Run every sync `after` hook (reverse order) on a response that was
    /// decided early — a middleware `Stop` or error, a guard rejection, a cache
    /// HIT, an unrouted endpoint — so a 401, 429 or static file still gets
    /// security headers, CORS headers, compression and cookies. Hooks whose
    /// `before` did not run see no state of their own and leave the response
    /// alone. Errors are ignored; a `Stop` replaces the response.
    pub fn execute_after_lenient(&self, request: &Request, response: &mut Response) {
        let middlewares = self.sync_middlewares.read();
        for entry in middlewares.iter().rev() {
            if !entry.middleware.should_run(&request.path) {
                continue;
            }
            if let Ok(MiddlewareAction::Stop(replacement)) =
                entry.middleware.after(request, response)
            {
                *response = replacement;
            }
        }
    }

    /// Async counterpart of `execute_before_deferring_owners`:
    /// path-owning async middleware (GraphQL) run after all the others.
    pub async fn execute_before_async_deferring_owners(
        &self,
        request: &mut Request,
    ) -> MiddlewareResult {
        type Entries = Vec<Arc<dyn AsyncMiddleware>>;
        let (others, owners): (Entries, Entries) = {
            let middlewares = self.async_middlewares.read();
            middlewares
                .iter()
                .map(|e| e.middleware.clone())
                .partition(|m| !m.serves_unrouted(&request.method, &request.path))
        };
        for middleware in others.iter().chain(owners.iter()) {
            match middleware.before_async(request).await? {
                MiddlewareAction::Continue => continue,
                action @ MiddlewareAction::Stop(_) => return Ok(action),
            }
        }
        Ok(MiddlewareAction::Continue)
    }

    /// Execute all sync middleware after handlers (in reverse order).
    #[inline]
    pub fn execute_after(&self, request: &Request, response: &mut Response) -> MiddlewareResult {
        let middlewares = self.sync_middlewares.read();
        for entry in middlewares.iter().rev() {
            if !entry.middleware.should_run(&request.path) {
                continue;
            }
            match entry.middleware.after(request, response)? {
                MiddlewareAction::Continue => continue,
                action @ MiddlewareAction::Stop(_) => return Ok(action),
            }
        }
        Ok(MiddlewareAction::Continue)
    }

    /// Whether any registered middleware (sync or async) claims the given
    /// unrouted path. Lets the server skip building a request on a genuine 404.
    #[inline]
    pub fn has_unrouted(&self, method: &str, path: &str) -> bool {
        self.sync_middlewares
            .read()
            .iter()
            .any(|e| e.middleware.serves_unrouted(method, path))
            || self
                .async_middlewares
                .read()
                .iter()
                .any(|e| e.middleware.serves_unrouted(method, path))
    }

    /// Execute all async middleware before handlers.
    /// PERF: Avoid cloning the entire vec - hold read lock only to get Arc refs.
    pub async fn execute_before_async(&self, request: &mut Request) -> MiddlewareResult {
        // PERF: Collect Arc references under lock, then release lock before await
        let entries: Vec<Arc<dyn AsyncMiddleware>> = {
            let middlewares = self.async_middlewares.read();
            middlewares.iter().map(|e| e.middleware.clone()).collect()
        };
        for middleware in &entries {
            match middleware.before_async(request).await? {
                MiddlewareAction::Continue => continue,
                action @ MiddlewareAction::Stop(_) => return Ok(action),
            }
        }
        Ok(MiddlewareAction::Continue)
    }

    /// Execute all async middleware after handlers (in reverse order).
    /// PERF: Avoid cloning the entire vec - hold read lock only to get Arc refs.
    pub async fn execute_after_async(
        &self,
        request: &Request,
        response: &mut Response,
    ) -> MiddlewareResult {
        let entries: Vec<Arc<dyn AsyncMiddleware>> = {
            let middlewares = self.async_middlewares.read();
            middlewares
                .iter()
                .rev()
                .map(|e| e.middleware.clone())
                .collect()
        };
        for middleware in &entries {
            match middleware.after_async(request, response).await? {
                MiddlewareAction::Continue => continue,
                action @ MiddlewareAction::Stop(_) => return Ok(action),
            }
        }
        Ok(MiddlewareAction::Continue)
    }

    /// Get the number of registered sync middleware.
    #[inline]
    pub fn len(&self) -> usize {
        self.sync_middlewares.read().len()
    }

    /// Get the number of registered async middleware.
    #[inline]
    pub fn async_len(&self) -> usize {
        self.async_middlewares.read().len()
    }

    /// Check if the chain has no sync middleware.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.sync_middlewares.read().is_empty()
    }

    /// Check if the chain has no async middleware.
    #[inline]
    pub fn is_async_empty(&self) -> bool {
        self.async_middlewares.read().is_empty()
    }

    /// Get names of all registered middleware.
    pub fn middleware_names(&self) -> Vec<String> {
        let sync_names: Vec<String> = self
            .sync_middlewares
            .read()
            .iter()
            .map(|e| e.middleware.name().to_string())
            .collect();
        let async_names: Vec<String> = self
            .async_middlewares
            .read()
            .iter()
            .map(|e| e.middleware.name().to_string())
            .collect();
        [sync_names, async_names].concat()
    }
}

impl Default for MiddlewareChain {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Logging Middleware
// ============================================================================

/// Logging middleware for request/response logging.
pub struct LoggingMiddleware {
    pub log_body: bool,
    pub log_headers: bool,
    pub skip_paths: Vec<String>,
}

impl LoggingMiddleware {
    pub fn new() -> Self {
        LoggingMiddleware {
            log_body: false,
            log_headers: false,
            skip_paths: vec!["/health".to_string(), "/metrics".to_string()],
        }
    }

    pub fn with_body(mut self) -> Self {
        self.log_body = true;
        self
    }

    pub fn with_headers(mut self) -> Self {
        self.log_headers = true;
        self
    }

    pub fn skip_path(mut self, path: &str) -> Self {
        self.skip_paths.push(path.to_string());
        self
    }
}

impl Default for LoggingMiddleware {
    fn default() -> Self {
        Self::new()
    }
}

impl Middleware for LoggingMiddleware {
    fn before(&self, request: &mut Request) -> MiddlewareResult {
        println!("--> {} {}", request.method, request.path);
        if self.log_headers {
            for (key, value) in &request.headers {
                // Credentials must not end up in log files.
                let sensitive = matches!(
                    key.to_ascii_lowercase().as_str(),
                    "authorization"
                        | "proxy-authorization"
                        | "cookie"
                        | "x-api-key"
                        | "x-csrf-token"
                );
                if sensitive {
                    println!("    {key}: [redacted]");
                } else {
                    println!("    {key}: {value}");
                }
            }
        }
        Ok(MiddlewareAction::Continue)
    }

    fn after(&self, request: &Request, response: &mut Response) -> MiddlewareResult {
        println!(
            "<-- {} {} {} {}",
            request.method,
            request.path,
            response.status,
            status_text(response.status)
        );
        Ok(MiddlewareAction::Continue)
    }

    fn priority(&self) -> i32 {
        -200 // Run very early
    }

    fn name(&self) -> &str {
        "logging"
    }

    fn should_run(&self, path: &str) -> bool {
        !self.skip_paths.iter().any(|p| path_matches_skip(path, p))
    }
}

/// Get status text for HTTP status code.
#[inline]
pub fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

// ============================================================================
// Compression Middleware
// ============================================================================

/// Compression middleware for gzip response compression.
pub struct CompressionMiddleware {
    pub min_size: usize,
    pub compression_level: u32,
    pub content_types: Vec<String>,
}

impl CompressionMiddleware {
    pub fn new() -> Self {
        CompressionMiddleware {
            min_size: 1024,
            compression_level: 6,
            content_types: vec![
                "text/html".to_string(),
                "text/css".to_string(),
                "text/javascript".to_string(),
                "application/javascript".to_string(),
                "application/json".to_string(),
                "application/xml".to_string(),
                "text/xml".to_string(),
                "text/plain".to_string(),
            ],
        }
    }

    pub fn min_size(mut self, size: usize) -> Self {
        self.min_size = size;
        self
    }

    pub fn compression_level(mut self, level: u32) -> Self {
        self.compression_level = level.min(9);
        self
    }

    pub fn add_content_type(mut self, content_type: &str) -> Self {
        self.content_types.push(content_type.to_string());
        self
    }

    fn should_compress(&self, response: &Response) -> bool {
        // A file streamed from disk is sent as stored.
        if response.has_streamed_body() || response.body_bytes().len() < self.min_size {
            return false;
        }

        // Check if content type is compressible (media types are
        // case-insensitive).
        if let Some(content_type) = response.header("Content-Type") {
            let media = content_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            return self
                .content_types
                .iter()
                .any(|ct| media.starts_with(&ct.to_ascii_lowercase()));
        }

        false
    }
}

impl Default for CompressionMiddleware {
    fn default() -> Self {
        Self::new()
    }
}

impl Middleware for CompressionMiddleware {
    fn after(&self, request: &Request, response: &mut Response) -> MiddlewareResult {
        let accepts = request
            .headers
            .get("accept-encoding")
            .is_some_and(|v| accepts_gzip(v));
        // Never double-encode (a compressed cache HIT, a precompressed file),
        // and never give a body to a response that has none on the wire.
        if accepts
            && !request.method.eq_ignore_ascii_case("HEAD")
            && !matches!(response.status, 100..=199 | 204 | 304)
            && response.header("Content-Encoding").is_none()
            && self.should_compress(response)
        {
            if let Ok(compressed) = compress_gzip(response.body_bytes(), self.compression_level) {
                response.set_body(compressed);
                // The old length described the uncompressed body.
                response.remove_header("Content-Length");
                response.set_header("Content-Encoding", "gzip");
                add_vary(response, "Accept-Encoding");
                weaken_etag(response);
            }
        }
        Ok(MiddlewareAction::Continue)
    }

    fn priority(&self) -> i32 {
        100 // Run late
    }

    fn name(&self) -> &str {
        "compression"
    }
}

/// Whether an `Accept-Encoding` value allows gzip. Parses the q-values, so
/// `gzip;q=0` (an explicit refusal) is honoured; `*` with a non-zero q counts.
pub(crate) fn accepts_gzip(accept_encoding: &str) -> bool {
    accepts_encoding(accept_encoding, "gzip")
}

/// Whether an `Accept-Encoding` value allows `coding` (q-value aware).
pub(crate) fn accepts_encoding(accept_encoding: &str, coding: &str) -> bool {
    let mut star = None;
    for part in accept_encoding.split(',') {
        let mut pieces = part.split(';');
        let name = pieces.next().unwrap_or("").trim().to_ascii_lowercase();
        let q = pieces
            .find_map(|p| {
                let p = p.trim();
                p.strip_prefix("q=")
                    .or_else(|| p.strip_prefix("Q="))
                    .and_then(|v| v.trim().parse::<f32>().ok())
            })
            .unwrap_or(1.0);
        if name == coding || (coding == "gzip" && name == "x-gzip") {
            return q > 0.0;
        }
        if name == "*" {
            star = Some(q > 0.0);
        }
    }
    star.unwrap_or(false)
}

/// Add `token` to the response's `Vary` header without dropping existing values.
pub(crate) fn add_vary(response: &mut Response, token: &str) {
    let merged = match response.header("Vary") {
        Some(existing)
            if existing
                .split(',')
                .any(|v| v.trim().eq_ignore_ascii_case(token) || v.trim() == "*") =>
        {
            return
        }
        Some(existing) if !existing.trim().is_empty() => format!("{existing}, {token}"),
        _ => token.to_string(),
    };
    response.remove_header("Vary");
    response.set_header("Vary", &merged);
}

/// A strong ETag names exact bytes; after re-encoding the body it must become
/// weak (`W/"..."`) so it is not confused with the identity representation.
pub(crate) fn weaken_etag(response: &mut Response) {
    if let Some(tag) = response.header("ETag") {
        if !tag.starts_with("W/") {
            let weak = format!("W/{tag}");
            response.remove_header("ETag");
            response.set_header("ETag", &weak);
        }
    }
}

/// Whether an `If-None-Match` value matches `etag` (weak comparison, as
/// RFC 9110 requires for If-None-Match): `*`, or any listed tag with the
/// `W/` prefix ignored.
pub(crate) fn if_none_match_matches(header: &str, etag: &str) -> bool {
    let opaque = |t: &str| -> String { t.trim().trim_start_matches("W/").to_string() };
    let ours = opaque(etag);
    header.split(',').any(|t| {
        let t = t.trim();
        t == "*" || (!t.is_empty() && opaque(t) == ours)
    })
}

/// Whether the file (last modified `modified`) is unchanged since the
/// `If-Modified-Since` date. Unparseable dates mean "modified".
pub(crate) fn not_modified_since(ims: &str, modified: std::time::SystemTime) -> bool {
    let Ok(since) = chrono::DateTime::parse_from_rfc2822(ims.trim()) else {
        return false;
    };
    let modified = chrono::DateTime::<chrono::Utc>::from(modified).timestamp();
    modified <= since.timestamp()
}

/// `not_modified_since` for a stored `Last-Modified` string.
pub(crate) fn not_modified_since_str(ims: &str, last_modified: &str) -> bool {
    match chrono::DateTime::parse_from_rfc2822(last_modified.trim()) {
        Ok(lm) => {
            let t = std::time::UNIX_EPOCH
                + std::time::Duration::from_secs(lm.timestamp().max(0) as u64);
            not_modified_since(ims, t)
        }
        Err(_) => false,
    }
}

/// Whether a (lower-cased) media type is one of the usual compressible text
/// types. Already-compressed formats (images, archives, fonts) gain nothing.
pub(crate) fn is_compressible_type(content_type: &str) -> bool {
    let media = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    media.starts_with("text/")
        || media.ends_with("+json")
        || media.ends_with("+xml")
        || matches!(
            media.as_str(),
            "application/json"
                | "application/javascript"
                | "application/xml"
                | "application/x-www-form-urlencoded"
                | "image/svg+xml"
        )
}

/// Compress bytes using gzip.
pub(crate) fn compress_gzip(data: &[u8], level: u32) -> Result<Vec<u8>, std::io::Error> {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(level));
    encoder.write_all(data)?;
    encoder.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestMiddleware {
        name: String,
        priority: i32,
    }

    impl Middleware for TestMiddleware {
        fn priority(&self) -> i32 {
            self.priority
        }

        fn name(&self) -> &str {
            &self.name
        }
    }

    #[test]
    fn test_middleware_chain_ordering() {
        let chain = MiddlewareChain::new();

        chain.add(TestMiddleware {
            name: "second".to_string(),
            priority: 10,
        });
        chain.add(TestMiddleware {
            name: "first".to_string(),
            priority: 5,
        });
        chain.add(TestMiddleware {
            name: "third".to_string(),
            priority: 15,
        });

        assert_eq!(chain.len(), 3);
    }

    #[test]
    fn test_middleware_error() {
        let err = MiddlewareError::unauthorized("Invalid token");
        assert_eq!(err.status, 401);
        assert_eq!(err.code, Some("UNAUTHORIZED".to_string()));
    }

    #[test]
    fn test_middleware_names() {
        let chain = MiddlewareChain::new();
        chain.add(TestMiddleware {
            name: "test1".to_string(),
            priority: 0,
        });
        chain.add(TestMiddleware {
            name: "test2".to_string(),
            priority: 1,
        });

        let names = chain.middleware_names();
        assert!(names.contains(&"test1".to_string()));
        assert!(names.contains(&"test2".to_string()));
    }

    #[test]
    fn test_accepts_gzip() {
        assert!(accepts_gzip("gzip"));
        assert!(accepts_gzip("br, gzip;q=0.5"));
        assert!(!accepts_gzip("gzip;q=0"));
        assert!(!accepts_gzip("gzip; q=0.0, br"));
        assert!(!accepts_gzip("br, deflate"));
        assert!(accepts_gzip("*"));
        assert!(!accepts_gzip("*;q=0"));
        assert!(!accepts_gzip("identity"));
    }

    #[test]
    fn test_compression_drops_content_length() {
        let mw = CompressionMiddleware::new().min_size(10);
        let mut req = Request::new("GET", "/");
        req.headers.insert("accept-encoding".into(), "gzip".into());
        let mut resp = Response::new(200);
        resp.set_header("Content-Type", "text/plain");
        resp.set_header("Content-Length", "2000");
        resp.set_header("Vary", "Origin");
        resp.set_body(vec![b'a'; 2000]);
        mw.after(&req, &mut resp).unwrap();
        assert_eq!(resp.header("Content-Encoding"), Some("gzip"));
        assert!(resp.header("Content-Length").is_none());
        assert_eq!(resp.header("Vary"), Some("Origin, Accept-Encoding"));
        // A second pass must not double-encode.
        let len = resp.body_bytes().len();
        mw.after(&req, &mut resp).unwrap();
        assert_eq!(resp.body_bytes().len(), len);
    }

    #[test]
    fn test_path_matches_skip() {
        // Exact and sub-path matches succeed.
        assert!(path_matches_skip("/health", "/health"));
        assert!(path_matches_skip("/health/live", "/health"));
        assert!(path_matches_skip("/api/v1/users", "/api"));

        // Regression: a sibling prefix must NOT match (the raw `starts_with` bug that
        // let `/healthz` and `/api-internal` bypass auth/skip rules).
        assert!(!path_matches_skip("/healthz", "/health"));
        assert!(!path_matches_skip("/api-internal", "/api"));
        assert!(!path_matches_skip("/", "/health"));
    }

    #[test]
    fn test_path_matches_skip_trailing_slash() {
        assert!(path_matches_skip("/api/x", "/api/"));
        assert!(path_matches_skip("/api", "/api/"));
        assert!(!path_matches_skip("/apix", "/api/"));
        assert!(path_matches_skip("/", "/"));
        assert!(!path_matches_skip("/anything", "/"));
        assert!(path_matches_skip("/api/", "/api"));
    }

    #[test]
    fn test_compression_case_head_status_etag() {
        let mw = CompressionMiddleware::new().min_size(0);
        let mut req = Request::new("GET", "/");
        req.headers
            .insert("accept-encoding".to_string(), "gzip".to_string());

        // Upper-case media type still compresses; strong ETag is weakened.
        let mut resp = Response::new(200);
        resp.set_header("content-type", "Application/JSON; charset=utf-8");
        resp.set_header("ETag", "\"abc\"");
        resp.set_body(b"{\"a\":1}".to_vec());
        mw.after(&req, &mut resp).unwrap();
        assert_eq!(resp.header("Content-Encoding"), Some("gzip"));
        assert_eq!(resp.header("ETag"), Some("W/\"abc\""));

        // 204/304 and HEAD are never compressed, even with min_size 0.
        for status in [204u16, 304] {
            let mut r = Response::new(status);
            r.set_header("Content-Type", "text/plain");
            mw.after(&req, &mut r).unwrap();
            assert!(r.header("Content-Encoding").is_none());
        }
        let mut head = Request::new("HEAD", "/");
        head.headers
            .insert("accept-encoding".to_string(), "gzip".to_string());
        let mut r = Response::new(200);
        r.set_header("Content-Type", "text/plain");
        mw.after(&head, &mut r).unwrap();
        assert!(r.header("Content-Encoding").is_none());
    }
}

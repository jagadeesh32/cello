//! Authentication middleware for Cello.
//!
//! Provides:
//! - JWT authentication
//! - Basic authentication
//! - API Key authentication

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;

use super::{path_matches_skip, Middleware, MiddlewareAction, MiddlewareError, MiddlewareResult};
use crate::request::Request;
use crate::response::Response;

/// Constant-time equality that also hides the lengths: both sides are hashed
/// to fixed-size SHA-256 digests first, then compared with `subtle`.
#[inline]
fn digest_eq(a: &str, b: &str) -> bool {
    use sha2::{Digest, Sha256};
    let da = Sha256::digest(a.as_bytes());
    let db = Sha256::digest(b.as_bytes());
    da.as_slice().ct_eq(db.as_slice()).into()
}

/// Check `(username, password)` against every entry of `credentials` without
/// short-circuiting: the time taken does not reveal whether the username exists
/// or how much of either value matched.
pub fn credentials_match(
    credentials: &HashMap<String, String>,
    username: &str,
    password: &str,
) -> bool {
    let mut found = subtle::Choice::from(0u8);
    for (u, p) in credentials {
        let user_ok = subtle::Choice::from(digest_eq(u, username) as u8);
        let pass_ok = subtle::Choice::from(digest_eq(p, password) as u8);
        found |= user_ok & pass_ok;
    }
    found.into()
}

// ============================================================================
// JWT Authentication
// ============================================================================

/// The JWT `aud` claim: a single audience or a list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Audience {
    One(String),
    Many(Vec<String>),
}

impl Audience {
    /// Whether `audience` is (one of) the token's audience(s).
    pub fn contains(&self, audience: &str) -> bool {
        match self {
            Audience::One(a) => a == audience,
            Audience::Many(list) => list.iter().any(|a| a == audience),
        }
    }
}

/// JWT claims structure.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JwtClaims {
    /// Subject (user ID)
    pub sub: String,
    /// Expiration time (Unix timestamp). Required: Cello rejects tokens without
    /// an expiry (a security-positive default; `jsonwebtoken` validates `exp`).
    pub exp: u64,
    /// Issued at time (Unix timestamp). Optional — defaults to 0 when the token
    /// omits `iat`, so standard `sub`+`exp` tokens decode without error.
    #[serde(default)]
    pub iat: u64,
    /// Issuer
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iss: Option<String>,
    /// Audience: one string or an array (RFC 7519 §4.1.3 allows both).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aud: Option<Audience>,
    /// Custom claims
    #[serde(flatten)]
    pub custom: HashMap<String, serde_json::Value>,
}

impl JwtClaims {
    /// Create new JWT claims with subject and expiration duration.
    pub fn new(subject: &str, expires_in: Duration) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        Self {
            sub: subject.to_string(),
            exp: now + expires_in.as_secs(),
            iat: now,
            iss: None,
            aud: None,
            custom: HashMap::new(),
        }
    }

    /// Add issuer claim.
    pub fn with_issuer(mut self, issuer: &str) -> Self {
        self.iss = Some(issuer.to_string());
        self
    }

    /// Add audience claim.
    pub fn with_audience(mut self, audience: &str) -> Self {
        self.aud = Some(Audience::One(audience.to_string()));
        self
    }

    /// Add custom claim.
    pub fn with_claim(mut self, key: &str, value: serde_json::Value) -> Self {
        self.custom.insert(key.to_string(), value);
        self
    }

    /// Check if token is expired.
    pub fn is_expired(&self) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.exp < now
    }
}

/// JWT configuration.
#[derive(Clone)]
pub struct JwtConfig {
    /// Secret key for HMAC algorithms
    pub secret: Vec<u8>,
    /// Algorithm to use
    pub algorithm: Algorithm,
    /// Token issuer (optional)
    pub issuer: Option<String>,
    /// Token audience (optional)
    pub audience: Option<String>,
    /// Leeway for expiration validation (seconds)
    pub leeway: u64,
}

impl JwtConfig {
    /// Create new JWT config with secret.
    pub fn new(secret: &[u8]) -> Self {
        Self {
            secret: secret.to_vec(),
            algorithm: Algorithm::HS256,
            issuer: None,
            audience: None,
            leeway: 60,
        }
    }

    /// Set algorithm.
    pub fn algorithm(mut self, alg: Algorithm) -> Self {
        self.algorithm = alg;
        self
    }

    /// Set issuer.
    pub fn issuer(mut self, issuer: &str) -> Self {
        self.issuer = Some(issuer.to_string());
        self
    }

    /// Set audience.
    pub fn audience(mut self, audience: &str) -> Self {
        self.audience = Some(audience.to_string());
        self
    }

    /// Set expiration leeway.
    pub fn leeway(mut self, seconds: u64) -> Self {
        self.leeway = seconds;
        self
    }

    /// Create JWT token from claims.
    ///
    /// For HMAC algorithms `secret` is the shared secret; for RSA / ECDSA /
    /// EdDSA it must be the PEM-encoded *private* key.
    pub fn encode(&self, claims: &JwtClaims) -> Result<String, JwtError> {
        let header = Header::new(self.algorithm);
        let key = match self.algorithm {
            Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => {
                Ok(EncodingKey::from_secret(&self.secret))
            }
            Algorithm::RS256
            | Algorithm::RS384
            | Algorithm::RS512
            | Algorithm::PS256
            | Algorithm::PS384
            | Algorithm::PS512 => EncodingKey::from_rsa_pem(&self.secret),
            Algorithm::ES256 | Algorithm::ES384 => EncodingKey::from_ec_pem(&self.secret),
            Algorithm::EdDSA => EncodingKey::from_ed_pem(&self.secret),
        }
        .map_err(|e| JwtError::EncodingFailed(e.to_string()))?;
        encode(&header, claims, &key).map_err(|e| JwtError::EncodingFailed(e.to_string()))
    }

    /// The verification key: the shared secret (HMAC) or the PEM-encoded
    /// *public* key (RSA / ECDSA / EdDSA). `from_secret` for an asymmetric
    /// algorithm fails every verification.
    fn decoding_key(&self) -> Result<DecodingKey, JwtError> {
        match self.algorithm {
            Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => {
                Ok(DecodingKey::from_secret(&self.secret))
            }
            Algorithm::RS256
            | Algorithm::RS384
            | Algorithm::RS512
            | Algorithm::PS256
            | Algorithm::PS384
            | Algorithm::PS512 => DecodingKey::from_rsa_pem(&self.secret),
            Algorithm::ES256 | Algorithm::ES384 => DecodingKey::from_ec_pem(&self.secret),
            Algorithm::EdDSA => DecodingKey::from_ed_pem(&self.secret),
        }
        .map_err(|e| JwtError::ValidationFailed(e.to_string()))
    }

    /// Decode and validate JWT token.
    pub fn decode(&self, token: &str) -> Result<JwtClaims, JwtError> {
        let mut validation = Validation::new(self.algorithm);
        validation.leeway = self.leeway;

        if let Some(ref iss) = self.issuer {
            validation.set_issuer(&[iss]);
        }
        match self.audience {
            Some(ref aud) => validation.set_audience(&[aud]),
            // jsonwebtoken rejects any token carrying `aud` unless an
            // expected audience is set; with none configured, `aud` is not
            // checked (as for `iss`).
            None => validation.validate_aud = false,
        }

        let key = self.decoding_key()?;
        let data = decode::<JwtClaims>(token, &key, &validation)
            .map_err(|e| JwtError::ValidationFailed(e.to_string()))?;

        Ok(data.claims)
    }
}

/// JWT authentication errors.
#[derive(Debug, Clone)]
pub enum JwtError {
    MissingToken,
    InvalidFormat,
    EncodingFailed(String),
    ValidationFailed(String),
    Expired,
}

impl std::fmt::Display for JwtError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JwtError::MissingToken => write!(f, "Missing authorization token"),
            JwtError::InvalidFormat => write!(f, "Invalid token format"),
            JwtError::EncodingFailed(e) => write!(f, "Token encoding failed: {e}"),
            JwtError::ValidationFailed(e) => write!(f, "Token validation failed: {e}"),
            JwtError::Expired => write!(f, "Token has expired"),
        }
    }
}

impl std::error::Error for JwtError {}

/// JWT authentication middleware.
pub struct JwtAuth {
    config: JwtConfig,
    header_name: String,
    token_prefix: String,
    query_param: Option<String>,
    cookie_name: Option<String>,
    skip_paths: Vec<String>,
    claims_key: String,
}

impl JwtAuth {
    /// Create new JWT auth middleware.
    pub fn new(config: JwtConfig) -> Self {
        Self {
            config,
            header_name: "Authorization".to_string(),
            token_prefix: "Bearer ".to_string(),
            query_param: None,
            cookie_name: None,
            skip_paths: Vec::new(),
            claims_key: "jwt_claims".to_string(),
        }
    }

    /// Set custom header name.
    pub fn header_name(mut self, name: &str) -> Self {
        self.header_name = name.to_string();
        self
    }

    /// Set token prefix (e.g., "Bearer ").
    pub fn token_prefix(mut self, prefix: &str) -> Self {
        self.token_prefix = prefix.to_string();
        self
    }

    /// Enable query parameter token extraction.
    pub fn query_param(mut self, param: &str) -> Self {
        self.query_param = Some(param.to_string());
        self
    }

    /// Enable cookie token extraction.
    pub fn cookie(mut self, name: &str) -> Self {
        self.cookie_name = Some(name.to_string());
        self
    }

    /// Skip authentication for specific paths.
    pub fn skip_path(mut self, path: &str) -> Self {
        self.skip_paths.push(path.to_string());
        self
    }

    /// Set key for storing claims in request context.
    pub fn claims_key(mut self, key: &str) -> Self {
        self.claims_key = key.to_string();
        self
    }

    /// Extract token from request.
    fn extract_token(&self, request: &Request) -> Option<String> {
        // Try header first
        if let Some(header_value) = request.headers.get(&self.header_name.to_lowercase()) {
            if header_value.starts_with(&self.token_prefix) {
                return Some(header_value[self.token_prefix.len()..].to_string());
            }
        }

        // Try query parameter
        if let Some(ref param) = self.query_param {
            if let Some(value) = request.query_params.get(param) {
                return Some(value.clone());
            }
        }

        // Try cookie
        if let Some(ref cookie_name) = self.cookie_name {
            if let Some(cookie_header) = request.headers.get("cookie") {
                for cookie in cookie_header.split(';') {
                    let parts: Vec<&str> = cookie.trim().splitn(2, '=').collect();
                    if parts.len() == 2 && parts[0] == cookie_name {
                        return Some(parts[1].to_string());
                    }
                }
            }
        }

        None
    }
}

impl Middleware for JwtAuth {
    fn before(&self, request: &mut Request) -> MiddlewareResult {
        // Check if path should be skipped
        for skip_path in &self.skip_paths {
            if path_matches_skip(&request.path, skip_path) {
                return Ok(MiddlewareAction::Continue);
            }
        }

        // Extract token
        let token = self
            .extract_token(request)
            .ok_or_else(|| MiddlewareError::unauthorized("Missing authentication token"))?;

        // Validate token
        // The library's error text (expired, bad signature, wrong audience, …)
        // helps an attacker probe the configuration; the client gets one message.
        let claims = self.config.decode(&token).map_err(|_| {
            MiddlewareError::unauthorized("Invalid or expired authentication token")
        })?;

        // Store claims in request context
        request.context.insert(
            self.claims_key.clone(),
            serde_json::to_value(&claims).unwrap(),
        );

        Ok(MiddlewareAction::Continue)
    }

    fn priority(&self) -> i32 {
        -50 // Run early, after logging
    }

    fn name(&self) -> &str {
        "jwt_auth"
    }
}

// ============================================================================
// Basic Authentication
// ============================================================================

/// Credential validator function type.
pub type CredentialValidator = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// Basic authentication middleware.
pub struct BasicAuth {
    realm: String,
    validator: CredentialValidator,
    skip_paths: Vec<String>,
    user_key: String,
}

impl BasicAuth {
    /// Create new Basic auth with static credentials.
    /// Uses constant-time comparison to prevent timing attacks.
    pub fn new(username: &str, password: &str) -> Self {
        let expected_user = username.to_string();
        let expected_pass = password.to_string();

        Self {
            realm: "Restricted".to_string(),
            // Digest comparison hides both the content and the lengths.
            // Evaluate BOTH comparisons (bitwise `&`, not short-circuiting `&&`) so the
            // response time does not reveal whether only the username was wrong.
            validator: Arc::new(move |u, p| {
                let user_ok = digest_eq(u, &expected_user);
                let pass_ok = digest_eq(p, &expected_pass);
                user_ok & pass_ok
            }),
            skip_paths: Vec::new(),
            user_key: "basic_auth_user".to_string(),
        }
    }

    /// Create new Basic auth with custom validator.
    pub fn with_validator<F>(validator: F) -> Self
    where
        F: Fn(&str, &str) -> bool + Send + Sync + 'static,
    {
        Self {
            realm: "Restricted".to_string(),
            validator: Arc::new(validator),
            skip_paths: Vec::new(),
            user_key: "basic_auth_user".to_string(),
        }
    }

    /// Set realm name.
    pub fn realm(mut self, realm: &str) -> Self {
        self.realm = realm.to_string();
        self
    }

    /// Skip authentication for specific paths.
    pub fn skip_path(mut self, path: &str) -> Self {
        self.skip_paths.push(path.to_string());
        self
    }

    /// Set key for storing username in request context.
    pub fn user_key(mut self, key: &str) -> Self {
        self.user_key = key.to_string();
        self
    }

    /// Extract and decode Basic auth credentials.
    fn extract_credentials(&self, request: &Request) -> Option<(String, String)> {
        let header = request.headers.get("authorization")?;
        if !header.starts_with("Basic ") {
            return None;
        }

        let encoded = &header[6..];
        let decoded = BASE64.decode(encoded).ok()?;
        let credentials = String::from_utf8(decoded).ok()?;

        let parts: Vec<&str> = credentials.splitn(2, ':').collect();
        if parts.len() != 2 {
            return None;
        }

        Some((parts[0].to_string(), parts[1].to_string()))
    }
}

impl BasicAuth {
    /// Build a 401 challenge carrying the `WWW-Authenticate: Basic` header so
    /// browsers prompt for credentials (RFC 7617). Returned via `Stop` from
    /// `before` because an `Err` short-circuits the pipeline and skips `after`,
    /// which would otherwise drop the header.
    fn challenge(&self, detail: &str) -> Response {
        let mut response = Response::error(401, detail);
        response.set_header(
            "WWW-Authenticate",
            &format!("Basic realm=\"{}\"", self.realm),
        );
        response
    }
}

impl Middleware for BasicAuth {
    fn before(&self, request: &mut Request) -> MiddlewareResult {
        // Check if path should be skipped
        for skip_path in &self.skip_paths {
            if path_matches_skip(&request.path, skip_path) {
                return Ok(MiddlewareAction::Continue);
            }
        }

        // Extract credentials
        let (username, password) = match self.extract_credentials(request) {
            Some(creds) => creds,
            None => {
                return Ok(MiddlewareAction::Stop(
                    self.challenge("Invalid or missing Basic authentication"),
                ))
            }
        };

        // Validate credentials
        if !(self.validator)(&username, &password) {
            return Ok(MiddlewareAction::Stop(
                self.challenge("Invalid credentials"),
            ));
        }

        // Store username in context
        request
            .context
            .insert(self.user_key.clone(), serde_json::Value::String(username));

        Ok(MiddlewareAction::Continue)
    }

    fn after(&self, request: &Request, response: &mut Response) -> MiddlewareResult {
        // Defense-in-depth: ensure the challenge header is present on any 401
        // produced downstream (e.g. by a handler) as well. `set_header` inserts
        // idempotently, so re-setting a value already present is harmless.
        // Skipped paths are not Basic-protected: a 401 there (e.g. from a
        // bearer-token handler) must not make browsers show a login prompt.
        let skipped = self
            .skip_paths
            .iter()
            .any(|p| path_matches_skip(&request.path, p));
        if response.status == 401 && !skipped {
            response.set_header(
                "WWW-Authenticate",
                &format!("Basic realm=\"{}\"", self.realm),
            );
        }
        Ok(MiddlewareAction::Continue)
    }

    fn priority(&self) -> i32 {
        -50
    }

    fn name(&self) -> &str {
        "basic_auth"
    }
}

// ============================================================================
// API Key Authentication
// ============================================================================

/// API key location.
#[derive(Clone, Debug)]
pub enum ApiKeyLocation {
    Header(String),
    Query(String),
    Cookie(String),
}

impl Default for ApiKeyLocation {
    fn default() -> Self {
        ApiKeyLocation::Header("X-API-Key".to_string())
    }
}

/// API key validator.
pub type ApiKeyValidator = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// API key authentication middleware.
pub struct ApiKeyAuth {
    location: ApiKeyLocation,
    validator: ApiKeyValidator,
    skip_paths: Vec<String>,
    client_key: String,
}

impl ApiKeyAuth {
    /// Create new API key auth with static key.
    /// Uses constant-time comparison to prevent timing attacks.
    pub fn new(api_key: &str) -> Self {
        let expected_key = api_key.to_string();
        Self {
            location: ApiKeyLocation::default(),
            // Digest comparison: constant time, and the key length is not leaked.
            validator: Arc::new(move |key| {
                if digest_eq(key, &expected_key) {
                    Some("default".to_string())
                } else {
                    None
                }
            }),
            skip_paths: Vec::new(),
            client_key: "api_key_client".to_string(),
        }
    }

    /// Create new API key auth with validator (returns client ID if valid).
    pub fn with_validator<F>(validator: F) -> Self
    where
        F: Fn(&str) -> Option<String> + Send + Sync + 'static,
    {
        Self {
            location: ApiKeyLocation::default(),
            validator: Arc::new(validator),
            skip_paths: Vec::new(),
            client_key: "api_key_client".to_string(),
        }
    }

    /// Create API key auth from HashMap of keys (key → client id).
    ///
    /// Every stored key is compared in constant time (no hash-map lookup,
    /// which would leak through timing which prefix matched).
    pub fn from_keys(keys: HashMap<String, String>) -> Self {
        let keys: Arc<Vec<(String, String)>> = Arc::new(keys.into_iter().collect());
        Self {
            location: ApiKeyLocation::default(),
            validator: Arc::new(move |key| {
                let mut matched: Option<&String> = None;
                for (k, client) in keys.iter() {
                    if digest_eq(k, key) && matched.is_none() {
                        matched = Some(client);
                    }
                }
                matched.cloned()
            }),
            skip_paths: Vec::new(),
            client_key: "api_key_client".to_string(),
        }
    }

    /// Set key location.
    pub fn location(mut self, location: ApiKeyLocation) -> Self {
        self.location = location;
        self
    }

    /// Set header name for key.
    pub fn header(mut self, name: &str) -> Self {
        self.location = ApiKeyLocation::Header(name.to_string());
        self
    }

    /// Set query param for key.
    pub fn query(mut self, name: &str) -> Self {
        self.location = ApiKeyLocation::Query(name.to_string());
        self
    }

    /// Skip authentication for specific paths.
    pub fn skip_path(mut self, path: &str) -> Self {
        self.skip_paths.push(path.to_string());
        self
    }

    /// Set key for storing client ID in request context.
    pub fn client_key(mut self, key: &str) -> Self {
        self.client_key = key.to_string();
        self
    }

    /// Extract API key from request.
    fn extract_key(&self, request: &Request) -> Option<String> {
        match &self.location {
            ApiKeyLocation::Header(name) => request.headers.get(&name.to_lowercase()).cloned(),
            ApiKeyLocation::Query(name) => request.query_params.get(name).cloned(),
            ApiKeyLocation::Cookie(name) => {
                if let Some(cookie_header) = request.headers.get("cookie") {
                    for cookie in cookie_header.split(';') {
                        let parts: Vec<&str> = cookie.trim().splitn(2, '=').collect();
                        if parts.len() == 2 && parts[0] == name {
                            return Some(parts[1].to_string());
                        }
                    }
                }
                None
            }
        }
    }
}

impl Middleware for ApiKeyAuth {
    fn before(&self, request: &mut Request) -> MiddlewareResult {
        // Check if path should be skipped
        for skip_path in &self.skip_paths {
            if path_matches_skip(&request.path, skip_path) {
                return Ok(MiddlewareAction::Continue);
            }
        }

        // Extract key
        let key = self
            .extract_key(request)
            .ok_or_else(|| MiddlewareError::unauthorized("Missing API key"))?;

        // Validate key
        let client_id = (self.validator)(&key)
            .ok_or_else(|| MiddlewareError::unauthorized("Invalid API key"))?;

        // Store client ID in context
        request.context.insert(
            self.client_key.clone(),
            serde_json::Value::String(client_id),
        );

        Ok(MiddlewareAction::Continue)
    }

    fn priority(&self) -> i32 {
        -50
    }

    fn name(&self) -> &str {
        "api_key_auth"
    }
}

// ============================================================================
// Token Blacklist (for logout/revocation)
// ============================================================================

/// Token blacklist for JWT revocation.
pub struct TokenBlacklist {
    tokens: Arc<RwLock<HashMap<String, u64>>>,
}

impl TokenBlacklist {
    /// Create new token blacklist.
    pub fn new() -> Self {
        Self {
            tokens: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Add token to blacklist with expiration.
    pub fn add(&self, token: &str, expires_at: u64) {
        self.tokens.write().insert(token.to_string(), expires_at);
    }

    /// Check if token is blacklisted.
    pub fn is_blacklisted(&self, token: &str) -> bool {
        self.tokens.read().contains_key(token)
    }

    /// Remove expired tokens.
    pub fn cleanup(&self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        self.tokens.write().retain(|_, exp| *exp > now);
    }
}

impl Default for TokenBlacklist {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jwt_claims() {
        let claims = JwtClaims::new("user123", Duration::from_secs(3600))
            .with_issuer("test-app")
            .with_claim("role", serde_json::json!("admin"));

        assert_eq!(claims.sub, "user123");
        assert_eq!(claims.iss, Some("test-app".to_string()));
        assert!(!claims.is_expired());
    }

    #[test]
    fn test_jwt_encode_decode() {
        let config = JwtConfig::new(b"secret-key-for-testing");
        let claims = JwtClaims::new("user123", Duration::from_secs(3600));

        let token = config.encode(&claims).unwrap();
        let decoded = config.decode(&token).unwrap();

        assert_eq!(decoded.sub, "user123");
    }

    #[test]
    fn audience_array_and_unconfigured_audience() {
        let signer = JwtConfig::new(b"k");
        let mut claims = JwtClaims::new("u", Duration::from_secs(60));
        claims.aud = Some(Audience::Many(vec!["api".into(), "web".into()]));
        let token = signer.encode(&claims).unwrap();

        // No audience configured: `aud` is not checked (was rejected).
        assert!(JwtConfig::new(b"k").decode(&token).is_ok());
        // Configured audience must be one of the array entries.
        let decoded = JwtConfig::new(b"k").audience("web").decode(&token).unwrap();
        assert!(decoded.aud.unwrap().contains("web"));
        assert!(JwtConfig::new(b"k")
            .audience("other")
            .decode(&token)
            .is_err());
    }

    #[test]
    fn asymmetric_keys_use_pem() {
        const PRIVATE: &str = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIDVdsJ+u9ZfihrEnC5pDXF9V87uYobH99mHCUcqes7Pu\n-----END PRIVATE KEY-----\n";
        const PUBLIC: &str = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAlY6OTE4WymxqhwtanoRlzDEPcMldWF8gQY5Yd3aTewI=\n-----END PUBLIC KEY-----\n";
        let signer = JwtConfig::new(PRIVATE.as_bytes()).algorithm(Algorithm::EdDSA);
        let verifier = JwtConfig::new(PUBLIC.as_bytes()).algorithm(Algorithm::EdDSA);
        let token = signer
            .encode(&JwtClaims::new("u", Duration::from_secs(60)))
            .unwrap();
        assert_eq!(verifier.decode(&token).unwrap().sub, "u");
    }

    #[test]
    fn static_credentials_and_skip_paths() {
        let auth = BasicAuth::new("admin", "pw").skip_path("/public");
        assert!((auth.validator)("admin", "pw"));
        assert!(!(auth.validator)("admin", "pwx"));
        assert!(!(auth.validator)("admi", "pw"));
        let mut resp = Response::new(401);
        auth.after(&Request::new("GET", "/public/x"), &mut resp)
            .unwrap();
        assert!(resp.header("WWW-Authenticate").is_none());
        auth.after(&Request::new("GET", "/private"), &mut resp)
            .unwrap();
        assert!(resp.header("WWW-Authenticate").is_some());

        let key = ApiKeyAuth::new("sekrit");
        assert_eq!((key.validator)("sekrit").as_deref(), Some("default"));
        assert!((key.validator)("sekri").is_none());
    }

    #[test]
    fn test_api_key_from_keys() {
        let mut keys = HashMap::new();
        keys.insert("key1".to_string(), "client1".to_string());
        keys.insert("key2".to_string(), "client2".to_string());

        let auth = ApiKeyAuth::from_keys(keys);
        // Test would need actual request handling
        assert_eq!(auth.name(), "api_key_auth");
    }

    #[test]
    fn test_token_blacklist() {
        let blacklist = TokenBlacklist::new();

        let future_exp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;

        blacklist.add("token1", future_exp);
        assert!(blacklist.is_blacklisted("token1"));
        assert!(!blacklist.is_blacklisted("token2"));
    }
}

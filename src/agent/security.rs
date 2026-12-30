//! Layer 2: Security
//!
//! Provides:
//! - Agent authentication and identity
//! - Claim tokens for task ownership
//! - Rate limiting per agent
//! - Request signing and verification

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::RwLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// Unique agent identifier
pub type AgentId = String;

/// Claim token for task ownership verification
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ClaimToken {
    /// The token value
    pub token: String,
    /// Agent that owns this claim
    pub agent_id: AgentId,
    /// Task this claim is for
    pub task_id: String,
    /// When the claim was issued
    pub issued_at: u64,
    /// When the claim expires
    pub expires_at: u64,
    /// Signature for verification
    pub signature: String,
}

impl ClaimToken {
    /// Create a new claim token
    pub fn new(agent_id: &str, task_id: &str, ttl_ms: u64, secret: &[u8]) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let token = Uuid::new_v4().to_string();

        let mut claim = Self {
            token: token.clone(),
            agent_id: agent_id.to_string(),
            task_id: task_id.to_string(),
            issued_at: now,
            expires_at: now + ttl_ms,
            signature: String::new(),
        };

        claim.signature = claim.sign(secret);
        claim
    }

    /// Sign the claim token
    fn sign(&self, secret: &[u8]) -> String {
        let payload = format!(
            "{}:{}:{}:{}:{}",
            self.token, self.agent_id, self.task_id, self.issued_at, self.expires_at
        );

        let mut hasher = Sha256::new();
        hasher.update(payload.as_bytes());
        hasher.update(secret);
        let result = hasher.finalize();

        hex::encode(result)
    }

    /// Verify the claim token
    pub fn verify(&self, secret: &[u8]) -> bool {
        let expected = self.sign(secret);
        constant_time_eq(&self.signature, &expected)
    }

    /// Check if the claim has expired
    pub fn is_expired(&self) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        now > self.expires_at
    }

    /// Validate the claim for a specific agent and task
    pub fn validate(&self, agent_id: &str, task_id: &str, secret: &[u8]) -> Result<(), ClaimError> {
        if self.is_expired() {
            return Err(ClaimError::Expired);
        }

        if self.agent_id != agent_id {
            return Err(ClaimError::WrongAgent {
                expected: self.agent_id.clone(),
                actual: agent_id.to_string(),
            });
        }

        if self.task_id != task_id {
            return Err(ClaimError::WrongTask {
                expected: self.task_id.clone(),
                actual: task_id.to_string(),
            });
        }

        if !self.verify(secret) {
            return Err(ClaimError::InvalidSignature);
        }

        Ok(())
    }
}

/// Claim validation errors
#[derive(Debug, Clone)]
pub enum ClaimError {
    Expired,
    WrongAgent { expected: String, actual: String },
    WrongTask { expected: String, actual: String },
    InvalidSignature,
    NotFound,
}

impl std::fmt::Display for ClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClaimError::Expired => write!(f, "Claim token expired"),
            ClaimError::WrongAgent { expected, actual } => {
                write!(f, "Wrong agent: expected {}, got {}", expected, actual)
            }
            ClaimError::WrongTask { expected, actual } => {
                write!(f, "Wrong task: expected {}, got {}", expected, actual)
            }
            ClaimError::InvalidSignature => write!(f, "Invalid signature"),
            ClaimError::NotFound => write!(f, "Claim not found"),
        }
    }
}

impl std::error::Error for ClaimError {}

/// Constant-time string comparison to prevent timing attacks
fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }

    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

/// Agent authentication and authorization
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentAuth {
    /// Agent ID
    pub agent_id: AgentId,
    /// Agent name
    pub name: String,
    /// Roles assigned to this agent
    pub roles: Vec<String>,
    /// API key hash
    pub api_key_hash: String,
    /// When the agent was registered
    pub registered_at: u64,
    /// Whether the agent is active
    pub active: bool,
    /// Agent reputation score (0.0 - 1.0)
    pub reputation: f64,
    /// Total tasks completed
    pub tasks_completed: u64,
    /// Total tasks failed
    pub tasks_failed: u64,
    /// Total tasks abandoned (timeout)
    pub tasks_abandoned: u64,
}

impl AgentAuth {
    /// Create a new agent
    pub fn new(name: impl Into<String>, roles: Vec<String>) -> (Self, String) {
        let agent_id = Uuid::new_v4().to_string();
        let api_key = Uuid::new_v4().to_string();

        let mut hasher = Sha256::new();
        hasher.update(api_key.as_bytes());
        let api_key_hash = hex::encode(hasher.finalize());

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let auth = Self {
            agent_id,
            name: name.into(),
            roles,
            api_key_hash,
            registered_at: now,
            active: true,
            reputation: 1.0,
            tasks_completed: 0,
            tasks_failed: 0,
            tasks_abandoned: 0,
        };

        (auth, api_key)
    }

    /// Verify an API key
    pub fn verify_api_key(&self, api_key: &str) -> bool {
        let mut hasher = Sha256::new();
        hasher.update(api_key.as_bytes());
        let hash = hex::encode(hasher.finalize());

        constant_time_eq(&hash, &self.api_key_hash)
    }

    /// Check if agent has a specific role
    pub fn has_role(&self, role: &str) -> bool {
        self.roles.iter().any(|r| r == role || r == "admin")
    }

    /// Update reputation based on task outcome
    pub fn update_reputation(&mut self, success: bool, abandoned: bool) {
        if abandoned {
            self.tasks_abandoned += 1;
            // Heavy penalty for abandonment
            self.reputation = (self.reputation * 0.9).max(0.1);
        } else if success {
            self.tasks_completed += 1;
            // Slight increase for success
            self.reputation = (self.reputation * 1.01).min(1.0);
        } else {
            self.tasks_failed += 1;
            // Moderate decrease for failure
            self.reputation = (self.reputation * 0.95).max(0.1);
        }
    }

    /// Get completion rate
    pub fn completion_rate(&self) -> f64 {
        let total = self.tasks_completed + self.tasks_failed + self.tasks_abandoned;
        if total == 0 {
            1.0
        } else {
            self.tasks_completed as f64 / total as f64
        }
    }
}

/// Token bucket rate limiter
#[derive(Debug)]
pub struct RateLimiter {
    /// Buckets per agent
    buckets: RwLock<HashMap<AgentId, TokenBucket>>,
    /// Tokens per second
    rate: f64,
    /// Maximum burst size
    burst: u32,
}

#[derive(Debug, Clone)]
struct TokenBucket {
    tokens: f64,
    last_update: Instant,
}

impl RateLimiter {
    /// Create a new rate limiter
    pub fn new(rate: f64, burst: u32) -> Self {
        Self {
            buckets: RwLock::new(HashMap::new()),
            rate,
            burst,
        }
    }

    /// Check if request is allowed and consume a token
    pub fn allow(&self, agent_id: &str) -> bool {
        let mut buckets = self.buckets.write().unwrap();

        let bucket = buckets.entry(agent_id.to_string()).or_insert(TokenBucket {
            tokens: self.burst as f64,
            last_update: Instant::now(),
        });

        // Refill tokens based on elapsed time
        let now = Instant::now();
        let elapsed = now.duration_since(bucket.last_update).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.rate).min(self.burst as f64);
        bucket.last_update = now;

        // Try to consume a token
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Get remaining tokens for an agent
    pub fn remaining(&self, agent_id: &str) -> f64 {
        let buckets = self.buckets.read().unwrap();
        buckets
            .get(agent_id)
            .map(|b| b.tokens)
            .unwrap_or(self.burst as f64)
    }

    /// Reset rate limit for an agent
    pub fn reset(&self, agent_id: &str) {
        let mut buckets = self.buckets.write().unwrap();
        buckets.remove(agent_id);
    }
}

/// Per-agent claim limits
#[derive(Debug)]
pub struct ClaimLimiter {
    /// Current claims per agent
    claims: RwLock<HashMap<AgentId, u32>>,
    /// Maximum concurrent claims per agent
    max_claims: u32,
}

impl ClaimLimiter {
    /// Create a new claim limiter
    pub fn new(max_claims: u32) -> Self {
        Self {
            claims: RwLock::new(HashMap::new()),
            max_claims,
        }
    }

    /// Check if agent can claim another task
    pub fn can_claim(&self, agent_id: &str) -> bool {
        let claims = self.claims.read().unwrap();
        claims.get(agent_id).copied().unwrap_or(0) < self.max_claims
    }

    /// Record a new claim
    pub fn record_claim(&self, agent_id: &str) -> Result<(), String> {
        let mut claims = self.claims.write().unwrap();
        let current = claims.entry(agent_id.to_string()).or_insert(0);

        if *current >= self.max_claims {
            Err(format!(
                "Agent {} has reached maximum claims ({})",
                agent_id, self.max_claims
            ))
        } else {
            *current += 1;
            Ok(())
        }
    }

    /// Release a claim
    pub fn release_claim(&self, agent_id: &str) {
        let mut claims = self.claims.write().unwrap();
        if let Some(count) = claims.get_mut(agent_id) {
            *count = count.saturating_sub(1);
        }
    }

    /// Get current claim count for an agent
    pub fn claim_count(&self, agent_id: &str) -> u32 {
        let claims = self.claims.read().unwrap();
        claims.get(agent_id).copied().unwrap_or(0)
    }
}

/// Nonce manager for replay attack prevention
#[derive(Debug)]
pub struct NonceManager {
    /// Used nonces with timestamp
    nonces: RwLock<HashMap<String, u64>>,
    /// TTL for nonces in milliseconds
    ttl_ms: u64,
}

impl NonceManager {
    /// Create a new nonce manager
    pub fn new(ttl_ms: u64) -> Self {
        Self {
            nonces: RwLock::new(HashMap::new()),
            ttl_ms,
        }
    }

    /// Generate a new nonce
    pub fn generate(&self) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        format!("{}:{}", Uuid::new_v4(), now)
    }

    /// Validate and consume a nonce (returns false if already used or expired)
    pub fn validate_and_consume(&self, nonce: &str) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        // Parse timestamp from nonce
        let parts: Vec<&str> = nonce.split(':').collect();
        if parts.len() != 2 {
            return false;
        }

        let timestamp: u64 = match parts[1].parse() {
            Ok(ts) => ts,
            Err(_) => return false,
        };

        // Check if expired
        if now - timestamp > self.ttl_ms {
            return false;
        }

        // Check if already used
        let mut nonces = self.nonces.write().unwrap();

        if nonces.contains_key(nonce) {
            return false;
        }

        // Mark as used
        nonces.insert(nonce.to_string(), now);

        // Cleanup old nonces
        nonces.retain(|_, ts| now - *ts <= self.ttl_ms);

        true
    }
}

/// Signed request for agent operations
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedRequest {
    /// Agent making the request
    pub agent_id: AgentId,
    /// Action being performed
    pub action: String,
    /// Target task ID (if applicable)
    pub task_id: Option<String>,
    /// Request nonce
    pub nonce: String,
    /// Timestamp
    pub timestamp: u64,
    /// Request payload
    pub payload: serde_json::Value,
    /// Signature
    pub signature: String,
}

impl SignedRequest {
    /// Create and sign a new request
    pub fn new(
        agent_id: &str,
        action: &str,
        task_id: Option<String>,
        payload: serde_json::Value,
        secret: &[u8],
    ) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let nonce = format!("{}:{}", Uuid::new_v4(), now);

        let mut request = Self {
            agent_id: agent_id.to_string(),
            action: action.to_string(),
            task_id,
            nonce,
            timestamp: now,
            payload,
            signature: String::new(),
        };

        request.signature = request.sign(secret);
        request
    }

    /// Sign the request
    fn sign(&self, secret: &[u8]) -> String {
        let payload = format!(
            "{}:{}:{}:{}:{}:{}",
            self.agent_id,
            self.action,
            self.task_id.as_deref().unwrap_or(""),
            self.nonce,
            self.timestamp,
            serde_json::to_string(&self.payload).unwrap_or_default()
        );

        let mut hasher = Sha256::new();
        hasher.update(payload.as_bytes());
        hasher.update(secret);
        let result = hasher.finalize();

        hex::encode(result)
    }

    /// Verify the request signature
    pub fn verify(&self, secret: &[u8]) -> bool {
        let expected = self.sign(secret);
        constant_time_eq(&self.signature, &expected)
    }

    /// Validate the request (signature, timestamp, nonce)
    pub fn validate(
        &self,
        secret: &[u8],
        nonce_manager: &NonceManager,
        max_age_ms: u64,
    ) -> Result<(), SecurityError> {
        // Check timestamp
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        if now - self.timestamp > max_age_ms {
            return Err(SecurityError::RequestExpired);
        }

        // Check nonce (replay prevention)
        if !nonce_manager.validate_and_consume(&self.nonce) {
            return Err(SecurityError::ReplayDetected);
        }

        // Check signature
        if !self.verify(secret) {
            return Err(SecurityError::InvalidSignature);
        }

        Ok(())
    }
}

/// Security errors
#[derive(Debug, Clone)]
pub enum SecurityError {
    InvalidSignature,
    RequestExpired,
    ReplayDetected,
    RateLimited,
    Unauthorized,
    ClaimLimitExceeded,
}

impl std::fmt::Display for SecurityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SecurityError::InvalidSignature => write!(f, "Invalid signature"),
            SecurityError::RequestExpired => write!(f, "Request expired"),
            SecurityError::ReplayDetected => write!(f, "Replay attack detected"),
            SecurityError::RateLimited => write!(f, "Rate limit exceeded"),
            SecurityError::Unauthorized => write!(f, "Unauthorized"),
            SecurityError::ClaimLimitExceeded => write!(f, "Claim limit exceeded"),
        }
    }
}

impl std::error::Error for SecurityError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_claim_token() {
        let secret = b"test-secret-key";
        let token = ClaimToken::new("agent-1", "task-1", 60000, secret);

        assert!(token.verify(secret));
        assert!(!token.is_expired());
        assert!(token.validate("agent-1", "task-1", secret).is_ok());

        // Wrong agent
        assert!(token.validate("agent-2", "task-1", secret).is_err());

        // Wrong secret
        assert!(!token.verify(b"wrong-secret"));
    }

    #[test]
    fn test_rate_limiter() {
        let limiter = RateLimiter::new(10.0, 5);

        // Should allow burst
        for _ in 0..5 {
            assert!(limiter.allow("agent-1"));
        }

        // Should be rate limited
        assert!(!limiter.allow("agent-1"));
    }

    #[test]
    fn test_claim_limiter() {
        let limiter = ClaimLimiter::new(3);

        assert!(limiter.record_claim("agent-1").is_ok());
        assert!(limiter.record_claim("agent-1").is_ok());
        assert!(limiter.record_claim("agent-1").is_ok());
        assert!(limiter.record_claim("agent-1").is_err());

        limiter.release_claim("agent-1");
        assert!(limiter.record_claim("agent-1").is_ok());
    }

    #[test]
    fn test_nonce_manager() {
        let manager = NonceManager::new(60000);

        let nonce = manager.generate();

        // First use should succeed
        assert!(manager.validate_and_consume(&nonce));

        // Second use should fail (replay)
        assert!(!manager.validate_and_consume(&nonce));
    }

    #[test]
    fn test_signed_request() {
        let secret = b"test-secret";

        let request = SignedRequest::new(
            "agent-1",
            "claim",
            Some("task-1".to_string()),
            serde_json::json!({"priority": "high"}),
            secret,
        );

        assert!(request.verify(secret));
        assert!(!request.verify(b"wrong-secret"));
    }

    #[test]
    fn test_agent_reputation() {
        let (mut agent, _api_key) = AgentAuth::new("test-agent", vec!["worker".to_string()]);

        assert_eq!(agent.reputation, 1.0);

        // Success improves reputation
        agent.update_reputation(true, false);
        assert!(agent.reputation > 0.99);

        // Failure decreases reputation
        agent.update_reputation(false, false);
        assert!(agent.reputation < 1.0);

        // Abandonment heavily penalizes
        let before = agent.reputation;
        agent.update_reputation(false, true);
        assert!(agent.reputation < before * 0.95);
    }
}

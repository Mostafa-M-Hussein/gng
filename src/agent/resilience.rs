//! Layer 4: Resilience
//!
//! Provides:
//! - Circuit breakers for failure isolation
//! - Exponential backoff with jitter
//! - Bulkhead pattern for resource isolation
//! - Retry policies
//! - Timeout management

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

/// Circuit breaker states
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CircuitState {
    /// Circuit is closed, requests flow through
    Closed,
    /// Circuit is open, requests are rejected
    Open,
    /// Circuit is half-open, limited requests allowed to test recovery
    HalfOpen,
}

impl std::fmt::Display for CircuitState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CircuitState::Closed => write!(f, "CLOSED"),
            CircuitState::Open => write!(f, "OPEN"),
            CircuitState::HalfOpen => write!(f, "HALF_OPEN"),
        }
    }
}

/// Circuit breaker configuration
#[derive(Debug, Clone)]
pub struct CircuitBreakerConfig {
    /// Number of failures before opening circuit
    pub failure_threshold: u32,
    /// Number of successes in half-open to close
    pub success_threshold: u32,
    /// Time to wait before half-open
    pub reset_timeout: Duration,
    /// Time window for counting failures
    pub failure_window: Duration,
    /// Number of requests allowed in half-open state
    pub half_open_requests: u32,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 5,
            success_threshold: 3,
            reset_timeout: Duration::from_secs(30),
            failure_window: Duration::from_secs(60),
            half_open_requests: 3,
        }
    }
}

/// Circuit breaker for failure isolation
#[derive(Debug)]
pub struct CircuitBreaker {
    /// Configuration
    config: CircuitBreakerConfig,
    /// Current state
    state: RwLock<CircuitState>,
    /// Failure count in current window
    failure_count: AtomicUsize,
    /// Success count (for half-open)
    success_count: AtomicUsize,
    /// Last failure time
    last_failure: RwLock<Option<Instant>>,
    /// Time circuit was opened
    opened_at: RwLock<Option<Instant>>,
    /// Requests in half-open state
    half_open_requests: AtomicUsize,
    /// Name for logging
    name: String,
}

impl CircuitBreaker {
    /// Create a new circuit breaker with default config
    pub fn new(name: impl Into<String>) -> Self {
        Self::with_config(name, CircuitBreakerConfig::default())
    }

    /// Create with custom config
    pub fn with_config(name: impl Into<String>, config: CircuitBreakerConfig) -> Self {
        Self {
            config,
            state: RwLock::new(CircuitState::Closed),
            failure_count: AtomicUsize::new(0),
            success_count: AtomicUsize::new(0),
            last_failure: RwLock::new(None),
            opened_at: RwLock::new(None),
            half_open_requests: AtomicUsize::new(0),
            name: name.into(),
        }
    }

    /// Get current state
    pub fn state(&self) -> CircuitState {
        self.maybe_transition();
        *self.state.read().unwrap()
    }

    /// Check if request is allowed
    pub fn allow(&self) -> bool {
        self.maybe_transition();

        let state = *self.state.read().unwrap();
        match state {
            CircuitState::Closed => true,
            CircuitState::Open => false,
            CircuitState::HalfOpen => {
                let current = self.half_open_requests.fetch_add(1, Ordering::SeqCst);
                current < self.config.half_open_requests as usize
            }
        }
    }

    /// Record a successful operation
    pub fn record_success(&self) {
        let state = *self.state.read().unwrap();

        match state {
            CircuitState::HalfOpen => {
                let count = self.success_count.fetch_add(1, Ordering::SeqCst) + 1;
                if count >= self.config.success_threshold as usize {
                    self.close();
                }
            }
            CircuitState::Closed => {
                // Reset failure count on success
                self.failure_count.store(0, Ordering::SeqCst);
            }
            CircuitState::Open => {
                // Shouldn't happen, but handle gracefully
            }
        }
    }

    /// Record a failed operation
    pub fn record_failure(&self) {
        let count = self.failure_count.fetch_add(1, Ordering::SeqCst) + 1;
        *self.last_failure.write().unwrap() = Some(Instant::now());

        let state = *self.state.read().unwrap();

        match state {
            CircuitState::Closed => {
                if count >= self.config.failure_threshold as usize {
                    self.open();
                }
            }
            CircuitState::HalfOpen => {
                // Any failure in half-open reopens the circuit
                self.open();
            }
            CircuitState::Open => {
                // Already open
            }
        }
    }

    /// Transition to open state
    fn open(&self) {
        let mut state = self.state.write().unwrap();
        *state = CircuitState::Open;
        *self.opened_at.write().unwrap() = Some(Instant::now());
        self.failure_count.store(0, Ordering::SeqCst);
        self.success_count.store(0, Ordering::SeqCst);
        self.half_open_requests.store(0, Ordering::SeqCst);
        tracing::warn!("Circuit breaker '{}' OPENED", self.name);
    }

    /// Transition to closed state
    fn close(&self) {
        let mut state = self.state.write().unwrap();
        *state = CircuitState::Closed;
        *self.opened_at.write().unwrap() = None;
        self.failure_count.store(0, Ordering::SeqCst);
        self.success_count.store(0, Ordering::SeqCst);
        self.half_open_requests.store(0, Ordering::SeqCst);
        tracing::info!("Circuit breaker '{}' CLOSED", self.name);
    }

    /// Check for automatic state transitions
    fn maybe_transition(&self) {
        let state = *self.state.read().unwrap();

        if state == CircuitState::Open
            && let Some(opened_at) = *self.opened_at.read().unwrap()
            && opened_at.elapsed() >= self.config.reset_timeout
        {
            let mut state = self.state.write().unwrap();
            *state = CircuitState::HalfOpen;
            self.half_open_requests.store(0, Ordering::SeqCst);
            self.success_count.store(0, Ordering::SeqCst);
            tracing::info!("Circuit breaker '{}' HALF_OPEN", self.name);
        }
    }

    /// Reset the circuit breaker
    pub fn reset(&self) {
        self.close();
    }

    /// Get metrics
    pub fn metrics(&self) -> CircuitBreakerMetrics {
        CircuitBreakerMetrics {
            state: self.state(),
            failure_count: self.failure_count.load(Ordering::SeqCst),
            success_count: self.success_count.load(Ordering::SeqCst),
        }
    }
}

/// Circuit breaker metrics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CircuitBreakerMetrics {
    pub state: CircuitState,
    pub failure_count: usize,
    pub success_count: usize,
}

/// Exponential backoff with jitter
#[derive(Debug, Clone)]
pub struct ExponentialBackoff {
    /// Base delay in milliseconds
    base_ms: u64,
    /// Maximum delay in milliseconds
    max_ms: u64,
    /// Multiplier per retry
    multiplier: f64,
    /// Current attempt
    attempt: u32,
    /// Add jitter
    jitter: bool,
}

impl ExponentialBackoff {
    /// Create a new backoff with defaults
    pub fn new() -> Self {
        Self {
            base_ms: 100,
            max_ms: 30000,
            multiplier: 2.0,
            attempt: 0,
            jitter: true,
        }
    }

    /// Create with custom parameters
    pub fn with_params(base_ms: u64, max_ms: u64, multiplier: f64, jitter: bool) -> Self {
        Self {
            base_ms,
            max_ms,
            multiplier,
            attempt: 0,
            jitter,
        }
    }

    /// Get the next delay duration
    pub fn next_delay(&mut self) -> Duration {
        let delay = self.base_ms as f64 * self.multiplier.powi(self.attempt as i32);
        let delay = (delay as u64).min(self.max_ms);

        self.attempt += 1;

        let final_delay = if self.jitter {
            // Add up to 30% jitter
            let jitter_factor = 1.0 + (rand_simple() * 0.3);
            (delay as f64 * jitter_factor) as u64
        } else {
            delay
        };

        Duration::from_millis(final_delay)
    }

    /// Reset the backoff
    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    /// Get current attempt number
    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    /// Calculate delay without advancing
    pub fn peek_delay(&self) -> Duration {
        let delay = self.base_ms as f64 * self.multiplier.powi(self.attempt as i32);
        Duration::from_millis((delay as u64).min(self.max_ms))
    }
}

impl Default for ExponentialBackoff {
    fn default() -> Self {
        Self::new()
    }
}

/// Simple random number generator (avoid dependency)
fn rand_simple() -> f64 {
    use std::time::SystemTime;
    let seed = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    // Simple LCG - good enough for jitter
    let x = seed.wrapping_mul(1103515245).wrapping_add(12345);
    (x as f64) / (u32::MAX as f64)
}

/// Retry policy configuration
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Maximum number of retries
    pub max_retries: u32,
    /// Backoff configuration
    pub backoff: ExponentialBackoff,
    /// Retry on these errors
    pub retry_on: Vec<String>,
    /// Don't retry on these errors
    pub no_retry_on: Vec<String>,
}

impl RetryPolicy {
    /// Create a new retry policy
    pub fn new(max_retries: u32) -> Self {
        Self {
            max_retries,
            backoff: ExponentialBackoff::new(),
            retry_on: vec![],
            no_retry_on: vec![],
        }
    }

    /// Check if we should retry this error
    pub fn should_retry(&self, error: &str) -> bool {
        // Check exclusion list first
        if self.no_retry_on.iter().any(|e| error.contains(e)) {
            return false;
        }

        // If retry_on is empty, retry all (except excluded)
        if self.retry_on.is_empty() {
            return true;
        }

        // Check inclusion list
        self.retry_on.iter().any(|e| error.contains(e))
    }

    /// Check if we have retries remaining
    pub fn has_retries_remaining(&self) -> bool {
        self.backoff.attempt() < self.max_retries
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self::new(3)
    }
}

/// Bulkhead for resource isolation
#[derive(Debug)]
pub struct Bulkhead {
    /// Name for logging
    name: String,
    /// Maximum concurrent executions
    max_concurrent: usize,
    /// Current concurrent executions
    current: AtomicUsize,
    /// Maximum queue size
    max_queue: usize,
    /// Current queue size
    queue_size: AtomicUsize,
    /// Total rejected count
    rejected: AtomicU64,
}

impl Bulkhead {
    /// Create a new bulkhead
    pub fn new(name: impl Into<String>, max_concurrent: usize, max_queue: usize) -> Self {
        Self {
            name: name.into(),
            max_concurrent,
            current: AtomicUsize::new(0),
            max_queue,
            queue_size: AtomicUsize::new(0),
            rejected: AtomicU64::new(0),
        }
    }

    /// Try to acquire a slot
    pub fn try_acquire(&self) -> Option<BulkheadPermit<'_>> {
        loop {
            let current = self.current.load(Ordering::SeqCst);
            if current >= self.max_concurrent {
                // Check queue
                let queue = self.queue_size.load(Ordering::SeqCst);
                if queue >= self.max_queue {
                    self.rejected.fetch_add(1, Ordering::SeqCst);
                    return None;
                }
                // Queue is available but no slot - caller should wait
                return None;
            }

            if self
                .current
                .compare_exchange(current, current + 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Some(BulkheadPermit { bulkhead: self });
            }
        }
    }

    /// Release a slot
    fn release(&self) {
        self.current.fetch_sub(1, Ordering::SeqCst);
    }

    /// Get current utilization
    pub fn utilization(&self) -> f64 {
        let current = self.current.load(Ordering::SeqCst);
        current as f64 / self.max_concurrent as f64
    }

    /// Get metrics
    pub fn metrics(&self) -> BulkheadMetrics {
        BulkheadMetrics {
            name: self.name.clone(),
            current: self.current.load(Ordering::SeqCst),
            max_concurrent: self.max_concurrent,
            queue_size: self.queue_size.load(Ordering::SeqCst),
            max_queue: self.max_queue,
            rejected: self.rejected.load(Ordering::SeqCst),
        }
    }
}

/// RAII permit for bulkhead
pub struct BulkheadPermit<'a> {
    bulkhead: &'a Bulkhead,
}

impl<'a> Drop for BulkheadPermit<'a> {
    fn drop(&mut self) {
        self.bulkhead.release();
    }
}

/// Bulkhead metrics
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkheadMetrics {
    pub name: String,
    pub current: usize,
    pub max_concurrent: usize,
    pub queue_size: usize,
    pub max_queue: usize,
    pub rejected: u64,
}

/// Timeout manager for operations
#[derive(Debug)]
pub struct TimeoutManager {
    /// Default timeout
    default_timeout: Duration,
    /// Per-operation timeouts
    operation_timeouts: RwLock<HashMap<String, Duration>>,
}

impl TimeoutManager {
    /// Create a new timeout manager
    pub fn new(default_timeout: Duration) -> Self {
        Self {
            default_timeout,
            operation_timeouts: RwLock::new(HashMap::new()),
        }
    }

    /// Set timeout for a specific operation
    pub fn set_timeout(&self, operation: impl Into<String>, timeout: Duration) {
        let mut timeouts = self.operation_timeouts.write().unwrap();
        timeouts.insert(operation.into(), timeout);
    }

    /// Get timeout for an operation
    pub fn get_timeout(&self, operation: &str) -> Duration {
        let timeouts = self.operation_timeouts.read().unwrap();
        timeouts
            .get(operation)
            .copied()
            .unwrap_or(self.default_timeout)
    }

    /// Check if operation has timed out
    pub fn is_timed_out(&self, operation: &str, started_at: Instant) -> bool {
        started_at.elapsed() > self.get_timeout(operation)
    }
}

impl Default for TimeoutManager {
    fn default() -> Self {
        Self::new(Duration::from_secs(30))
    }
}

/// Failure domain for isolating different types of failures
#[derive(Debug)]
pub struct FailureDomain {
    /// Name of the domain
    pub name: String,
    /// Circuit breaker for this domain
    pub circuit_breaker: CircuitBreaker,
    /// Bulkhead for this domain
    pub bulkhead: Bulkhead,
    /// Retry policy for this domain
    pub retry_policy: RetryPolicy,
}

impl FailureDomain {
    /// Create a new failure domain
    pub fn new(
        name: impl Into<String>,
        cb_config: CircuitBreakerConfig,
        max_concurrent: usize,
        max_retries: u32,
    ) -> Self {
        let name = name.into();
        Self {
            circuit_breaker: CircuitBreaker::with_config(&name, cb_config),
            bulkhead: Bulkhead::new(&name, max_concurrent, max_concurrent * 2),
            retry_policy: RetryPolicy::new(max_retries),
            name,
        }
    }

    /// Check if operation is allowed
    pub fn allow(&self) -> bool {
        self.circuit_breaker.allow() && self.bulkhead.try_acquire().is_some()
    }

    /// Record success
    pub fn record_success(&self) {
        self.circuit_breaker.record_success();
    }

    /// Record failure
    pub fn record_failure(&self) {
        self.circuit_breaker.record_failure();
    }
}

/// Collection of failure domains
#[derive(Debug, Default)]
pub struct FailureDomains {
    domains: RwLock<HashMap<String, Arc<FailureDomain>>>,
}

impl FailureDomains {
    /// Create a new collection
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a failure domain
    pub fn register(&self, domain: FailureDomain) {
        let mut domains = self.domains.write().unwrap();
        domains.insert(domain.name.clone(), Arc::new(domain));
    }

    /// Get a failure domain
    pub fn get(&self, name: &str) -> Option<Arc<FailureDomain>> {
        let domains = self.domains.read().unwrap();
        domains.get(name).cloned()
    }

    /// Create default domains for common failure modes
    pub fn with_defaults() -> Self {
        let fd = Self::new();

        // Database operations
        fd.register(FailureDomain::new(
            "database",
            CircuitBreakerConfig {
                failure_threshold: 5,
                success_threshold: 2,
                reset_timeout: Duration::from_secs(30),
                ..Default::default()
            },
            100, // max concurrent
            3,   // max retries
        ));

        // External API calls
        fd.register(FailureDomain::new(
            "external_api",
            CircuitBreakerConfig {
                failure_threshold: 3,
                success_threshold: 2,
                reset_timeout: Duration::from_secs(60),
                ..Default::default()
            },
            50,
            5,
        ));

        // File I/O
        fd.register(FailureDomain::new(
            "file_io",
            CircuitBreakerConfig {
                failure_threshold: 10,
                success_threshold: 3,
                reset_timeout: Duration::from_secs(10),
                ..Default::default()
            },
            200,
            2,
        ));

        fd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_circuit_breaker_opens_on_failures() {
        let cb = CircuitBreaker::with_config(
            "test",
            CircuitBreakerConfig {
                failure_threshold: 3,
                ..Default::default()
            },
        );

        assert_eq!(cb.state(), CircuitState::Closed);

        cb.record_failure();
        cb.record_failure();
        assert_eq!(cb.state(), CircuitState::Closed);

        cb.record_failure();
        assert_eq!(cb.state(), CircuitState::Open);
    }

    #[test]
    fn test_circuit_breaker_closes_on_success() {
        // reset_timeout was 1ms which is racy on loaded CI runners — the
        // state ticks to HalfOpen between record_failure() and the assert.
        // 100ms is still fast enough to keep the test snappy.
        let cb = CircuitBreaker::with_config(
            "test",
            CircuitBreakerConfig {
                failure_threshold: 2,
                success_threshold: 2,
                reset_timeout: Duration::from_millis(100),
                ..Default::default()
            },
        );

        // Open the circuit
        cb.record_failure();
        cb.record_failure();
        assert_eq!(cb.state(), CircuitState::Open);

        // Wait past reset_timeout for half-open
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(cb.state(), CircuitState::HalfOpen);

        // Successes close it
        cb.record_success();
        cb.record_success();
        assert_eq!(cb.state(), CircuitState::Closed);
    }

    #[test]
    fn test_exponential_backoff() {
        let mut backoff = ExponentialBackoff::with_params(100, 10000, 2.0, false);

        let d1 = backoff.next_delay();
        let d2 = backoff.next_delay();
        let d3 = backoff.next_delay();

        assert_eq!(d1, Duration::from_millis(100));
        assert_eq!(d2, Duration::from_millis(200));
        assert_eq!(d3, Duration::from_millis(400));

        // Test max
        for _ in 0..20 {
            backoff.next_delay();
        }
        let max = backoff.next_delay();
        assert_eq!(max, Duration::from_millis(10000));
    }

    #[test]
    fn test_bulkhead() {
        let bulkhead = Bulkhead::new("test", 2, 4);

        let p1 = bulkhead.try_acquire();
        let p2 = bulkhead.try_acquire();

        assert!(p1.is_some());
        assert!(p2.is_some());

        // Third should fail
        let p3 = bulkhead.try_acquire();
        assert!(p3.is_none());

        // Drop one, should allow another
        drop(p1);
        let p4 = bulkhead.try_acquire();
        assert!(p4.is_some());
    }

    #[test]
    fn test_retry_policy() {
        let policy = RetryPolicy {
            max_retries: 3,
            backoff: ExponentialBackoff::new(),
            retry_on: vec!["timeout".to_string(), "connection".to_string()],
            no_retry_on: vec!["auth".to_string()],
        };

        assert!(policy.should_retry("connection timeout"));
        assert!(policy.should_retry("timeout error"));
        assert!(!policy.should_retry("auth failed"));
    }
}

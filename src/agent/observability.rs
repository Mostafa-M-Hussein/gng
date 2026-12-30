//! Layer 5: Observability
//!
//! Provides:
//! - Invariant checking for state consistency
//! - Cascade failure detection
//! - Livelock detection
//! - Clock skew monitoring
//! - Zombie task detection
//! - Metrics collection

use super::fsm::TaskState;
use super::task::{Task, TaskId};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// Invariant violation types
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum InvariantViolation {
    /// Task in IN_PROGRESS but no owner
    OrphanedInProgress { task_id: TaskId },
    /// Task claimed but claim_token missing
    MissingClaimToken { task_id: TaskId },
    /// Task completed but no result
    CompletedWithoutResult { task_id: TaskId },
    /// Dependency points to non-existent task
    PhantomDependency { task_id: TaskId, depends_on: TaskId },
    /// Circular dependency detected
    CircularDependency { cycle: Vec<TaskId> },
    /// Task stuck in PENDING beyond threshold
    StalePending { task_id: TaskId, pending_since: u64 },
    /// State timestamp went backwards
    TimeTravel {
        task_id: TaskId,
        expected: u64,
        actual: u64,
    },
    /// Invalid state transition in history
    InvalidTransition {
        task_id: TaskId,
        from: String,
        to: String,
    },
}

impl std::fmt::Display for InvariantViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InvariantViolation::OrphanedInProgress { task_id } => {
                write!(f, "Task {} is IN_PROGRESS but has no owner", task_id)
            }
            InvariantViolation::MissingClaimToken { task_id } => {
                write!(f, "Task {} is CLAIMED but has no claim_token", task_id)
            }
            InvariantViolation::CompletedWithoutResult { task_id } => {
                write!(f, "Task {} is COMPLETED but has no result", task_id)
            }
            InvariantViolation::PhantomDependency {
                task_id,
                depends_on,
            } => {
                write!(
                    f,
                    "Task {} depends on {} which doesn't exist",
                    task_id, depends_on
                )
            }
            InvariantViolation::CircularDependency { cycle } => {
                write!(f, "Circular dependency: {:?}", cycle)
            }
            InvariantViolation::StalePending {
                task_id,
                pending_since,
            } => {
                write!(
                    f,
                    "Task {} stuck in PENDING since {}",
                    task_id, pending_since
                )
            }
            InvariantViolation::TimeTravel {
                task_id,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "Task {} timestamp went backwards: expected >= {}, got {}",
                    task_id, expected, actual
                )
            }
            InvariantViolation::InvalidTransition { task_id, from, to } => {
                write!(
                    f,
                    "Task {} had invalid transition: {} -> {}",
                    task_id, from, to
                )
            }
        }
    }
}

/// Invariant checker for task graph consistency
#[derive(Debug)]
pub struct InvariantChecker {
    /// Valid state transitions
    valid_transitions: HashMap<String, HashSet<String>>,
    /// Maximum time a task can be PENDING (ms)
    max_pending_time_ms: u64,
}

impl InvariantChecker {
    /// Create a new invariant checker
    pub fn new() -> Self {
        let mut valid_transitions: HashMap<String, HashSet<String>> = HashMap::new();

        // Define valid transitions
        let transitions = vec![
            ("CREATED", vec!["PENDING", "CANCELLED"]),
            ("PENDING", vec!["READY", "CANCELLED"]),
            ("READY", vec!["CLAIMED", "CANCELLED"]),
            ("CLAIMED", vec!["IN_PROGRESS", "READY", "CANCELLED"]),
            (
                "IN_PROGRESS",
                vec!["COMPLETED", "FAILED", "CRASHED", "READY", "CANCELLED"],
            ),
            ("CRASHED", vec!["READY", "FAILED"]),
            ("FAILED", vec!["PENDING", "CANCELLED"]), // Allow retry
        ];

        for (from, to_states) in transitions {
            valid_transitions.insert(
                from.to_string(),
                to_states.into_iter().map(String::from).collect(),
            );
        }

        Self {
            valid_transitions,
            max_pending_time_ms: 3600000, // 1 hour default
        }
    }

    /// Check all invariants for a single task
    pub fn check_task(
        &self,
        task: &Task,
        all_task_ids: &HashSet<TaskId>,
    ) -> Vec<InvariantViolation> {
        let mut violations = Vec::new();

        // Check 1: IN_PROGRESS must have owner
        if task.state() == TaskState::InProgress && task.owner().is_none() {
            violations.push(InvariantViolation::OrphanedInProgress {
                task_id: task.id.clone(),
            });
        }

        // Check 2: CLAIMED must have claim_token
        if task.state() == TaskState::Claimed && task.fsm.claim_token.is_none() {
            violations.push(InvariantViolation::MissingClaimToken {
                task_id: task.id.clone(),
            });
        }

        // Check 3: COMPLETED must have result
        if task.state() == TaskState::Completed && task.result.is_none() {
            violations.push(InvariantViolation::CompletedWithoutResult {
                task_id: task.id.clone(),
            });
        }

        // Check 4: Dependencies must exist
        for dep in &task.dependencies {
            if !all_task_ids.contains(&dep.task_id) {
                violations.push(InvariantViolation::PhantomDependency {
                    task_id: task.id.clone(),
                    depends_on: dep.task_id.clone(),
                });
            }
        }

        // Check 5: Stale PENDING
        if task.state() == TaskState::Pending {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            if now - task.created_at > self.max_pending_time_ms {
                violations.push(InvariantViolation::StalePending {
                    task_id: task.id.clone(),
                    pending_since: task.created_at,
                });
            }
        }

        // Check 6: Valid transitions in history
        for i in 1..task.fsm.history.len() {
            let from = &task.fsm.history[i - 1].to.to_string();
            let to = &task.fsm.history[i].to.to_string();

            if let Some(valid) = self.valid_transitions.get(from)
                && !valid.contains(to)
            {
                violations.push(InvariantViolation::InvalidTransition {
                    task_id: task.id.clone(),
                    from: from.clone(),
                    to: to.clone(),
                });
            }
        }

        violations
    }

    /// Detect circular dependencies in task graph
    pub fn detect_cycles(&self, tasks: &HashMap<TaskId, Task>) -> Vec<Vec<TaskId>> {
        let mut cycles = Vec::new();
        let mut visited = HashSet::new();
        let mut rec_stack = HashSet::new();

        for task_id in tasks.keys() {
            if !visited.contains(task_id) {
                let mut path = Vec::new();
                if self.dfs_cycle(task_id, tasks, &mut visited, &mut rec_stack, &mut path) {
                    cycles.push(path);
                }
            }
        }

        cycles
    }

    fn dfs_cycle(
        &self,
        task_id: &TaskId,
        tasks: &HashMap<TaskId, Task>,
        visited: &mut HashSet<TaskId>,
        rec_stack: &mut HashSet<TaskId>,
        path: &mut Vec<TaskId>,
    ) -> bool {
        visited.insert(task_id.clone());
        rec_stack.insert(task_id.clone());
        path.push(task_id.clone());

        if let Some(task) = tasks.get(task_id) {
            for dep in &task.dependencies {
                if !visited.contains(&dep.task_id) {
                    if self.dfs_cycle(&dep.task_id, tasks, visited, rec_stack, path) {
                        return true;
                    }
                } else if rec_stack.contains(&dep.task_id) {
                    // Found cycle
                    return true;
                }
            }
        }

        rec_stack.remove(task_id);
        path.pop();
        false
    }
}

impl Default for InvariantChecker {
    fn default() -> Self {
        Self::new()
    }
}

/// Cascade failure detection
#[derive(Debug)]
pub struct CascadeDetector {
    /// Recent failures with timestamps
    failures: RwLock<VecDeque<FailureRecord>>,
    /// Time window for cascade detection (ms)
    window_ms: u64,
    /// Threshold for cascade alert
    threshold: usize,
    /// Maximum failures to track
    max_failures: usize,
}

#[derive(Debug, Clone)]
struct FailureRecord {
    task_id: TaskId,
    error_type: String,
    timestamp: u64,
    dependencies: Vec<TaskId>,
}

impl CascadeDetector {
    /// Create a new cascade detector
    pub fn new(window_ms: u64, threshold: usize) -> Self {
        Self {
            failures: RwLock::new(VecDeque::new()),
            window_ms,
            threshold,
            max_failures: 10000,
        }
    }

    /// Record a task failure
    pub fn record_failure(&self, task_id: TaskId, error_type: String, dependencies: Vec<TaskId>) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let mut failures = self.failures.write().unwrap();

        failures.push_back(FailureRecord {
            task_id,
            error_type,
            timestamp: now,
            dependencies,
        });

        // Trim old failures
        while failures.len() > self.max_failures {
            failures.pop_front();
        }
    }

    /// Check for cascade pattern
    pub fn detect_cascade(&self) -> Option<CascadeAlert> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let failures = self.failures.read().unwrap();

        // Get recent failures
        let recent: Vec<_> = failures
            .iter()
            .filter(|f| now - f.timestamp <= self.window_ms)
            .collect();

        if recent.len() < self.threshold {
            return None;
        }

        // Find common ancestor in failures
        let mut dependency_counts: HashMap<TaskId, usize> = HashMap::new();
        for failure in &recent {
            for dep in &failure.dependencies {
                *dependency_counts.entry(dep.clone()).or_insert(0) += 1;
            }
        }

        // Find most common error type
        let mut error_counts: HashMap<String, usize> = HashMap::new();
        for failure in &recent {
            *error_counts.entry(failure.error_type.clone()).or_insert(0) += 1;
        }

        let (most_common_error, _) = error_counts.iter().max_by_key(|(_, c)| *c)?;
        let root_cause = dependency_counts
            .iter()
            .max_by_key(|(_, c)| *c)
            .map(|(id, _)| id.clone());

        Some(CascadeAlert {
            affected_tasks: recent.iter().map(|f| f.task_id.clone()).collect(),
            common_error: most_common_error.clone(),
            suspected_root_cause: root_cause,
            failure_rate: recent.len() as f64 / (self.window_ms as f64 / 1000.0),
            detected_at: now,
        })
    }

    /// Clear old failures
    pub fn cleanup(&self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let mut failures = self.failures.write().unwrap();
        failures.retain(|f| now - f.timestamp <= self.window_ms * 2);
    }
}

/// Cascade failure alert
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CascadeAlert {
    pub affected_tasks: Vec<TaskId>,
    pub common_error: String,
    pub suspected_root_cause: Option<TaskId>,
    pub failure_rate: f64,
    pub detected_at: u64,
}

/// Livelock detection
#[derive(Debug)]
pub struct LivelockDetector {
    /// Claim history per task
    claim_history: RwLock<HashMap<TaskId, VecDeque<ClaimRecord>>>,
    /// Time window for detection (ms)
    window_ms: u64,
    /// Maximum claims before alert
    max_claims: usize,
}

#[derive(Debug, Clone)]
struct ClaimRecord {
    agent_id: String,
    timestamp: u64,
    released: bool,
}

impl LivelockDetector {
    /// Create a new livelock detector
    pub fn new(window_ms: u64, max_claims: usize) -> Self {
        Self {
            claim_history: RwLock::new(HashMap::new()),
            window_ms,
            max_claims,
        }
    }

    /// Record a task claim
    pub fn record_claim(&self, task_id: TaskId, agent_id: String) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let mut history = self.claim_history.write().unwrap();
        let claims = history.entry(task_id).or_default();

        claims.push_back(ClaimRecord {
            agent_id,
            timestamp: now,
            released: false,
        });

        // Trim old records
        while claims.len() > self.max_claims * 2 {
            claims.pop_front();
        }
    }

    /// Record a task release
    pub fn record_release(&self, task_id: &TaskId, agent_id: &str) {
        let mut history = self.claim_history.write().unwrap();
        if let Some(claims) = history.get_mut(task_id) {
            for claim in claims.iter_mut().rev() {
                if claim.agent_id == agent_id && !claim.released {
                    claim.released = true;
                    break;
                }
            }
        }
    }

    /// Detect livelock patterns
    pub fn detect(&self) -> Vec<LivelockAlert> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let history = self.claim_history.read().unwrap();
        let mut alerts = Vec::new();

        for (task_id, claims) in history.iter() {
            let recent: Vec<_> = claims
                .iter()
                .filter(|c| now - c.timestamp <= self.window_ms)
                .collect();

            if recent.len() >= self.max_claims {
                let unique_agents: HashSet<_> = recent.iter().map(|c| &c.agent_id).collect();

                let pattern = if unique_agents.len() == 1 {
                    LivelockPattern::RetryLoop
                } else {
                    LivelockPattern::OwnershipBounce
                };

                alerts.push(LivelockAlert {
                    task_id: task_id.clone(),
                    claim_count: recent.len(),
                    unique_agents: unique_agents.len(),
                    pattern,
                    detected_at: now,
                });
            }
        }

        alerts
    }

    /// Clear history for completed tasks
    pub fn clear_task(&self, task_id: &TaskId) {
        let mut history = self.claim_history.write().unwrap();
        history.remove(task_id);
    }
}

/// Livelock pattern types
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LivelockPattern {
    /// Same agent claiming and releasing repeatedly
    RetryLoop,
    /// Multiple agents bouncing ownership
    OwnershipBounce,
}

/// Livelock alert
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LivelockAlert {
    pub task_id: TaskId,
    pub claim_count: usize,
    pub unique_agents: usize,
    pub pattern: LivelockPattern,
    pub detected_at: u64,
}

/// Clock skew monitoring
#[derive(Debug)]
pub struct ClockSkewMonitor {
    /// Observed timestamps per node
    observations: RwLock<HashMap<u32, VecDeque<ClockObservation>>>,
    /// Maximum acceptable skew (ms)
    max_skew_ms: i64,
    /// Observation window
    max_observations: usize,
}

#[derive(Debug, Clone)]
struct ClockObservation {
    reported_time: u64,
    local_time: u64,
    skew_ms: i64,
}

impl ClockSkewMonitor {
    /// Create a new clock skew monitor
    pub fn new(max_skew_ms: i64) -> Self {
        Self {
            observations: RwLock::new(HashMap::new()),
            max_skew_ms,
            max_observations: 100,
        }
    }

    /// Record a timestamp observation from a node
    pub fn observe(&self, node_id: u32, reported_time: u64) -> Option<ClockSkewAlert> {
        let local_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let skew_ms = reported_time as i64 - local_time as i64;

        let mut observations = self.observations.write().unwrap();
        let node_obs = observations.entry(node_id).or_default();

        node_obs.push_back(ClockObservation {
            reported_time,
            local_time,
            skew_ms,
        });

        while node_obs.len() > self.max_observations {
            node_obs.pop_front();
        }

        // Check if skew exceeds threshold
        if skew_ms.abs() > self.max_skew_ms {
            // Calculate average skew
            let avg_skew: i64 =
                node_obs.iter().map(|o| o.skew_ms).sum::<i64>() / node_obs.len() as i64;

            return Some(ClockSkewAlert {
                node_id,
                current_skew_ms: skew_ms,
                average_skew_ms: avg_skew,
                local_time,
                reported_time,
            });
        }

        None
    }

    /// Get current skew for a node
    pub fn get_skew(&self, node_id: u32) -> Option<i64> {
        let observations = self.observations.read().unwrap();
        observations.get(&node_id).and_then(|obs| {
            if obs.is_empty() {
                None
            } else {
                Some(obs.iter().map(|o| o.skew_ms).sum::<i64>() / obs.len() as i64)
            }
        })
    }
}

/// Clock skew alert
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClockSkewAlert {
    pub node_id: u32,
    pub current_skew_ms: i64,
    pub average_skew_ms: i64,
    pub local_time: u64,
    pub reported_time: u64,
}

/// Zombie task detector
#[derive(Debug)]
pub struct ZombieDetector {
    /// Progress hashes per task
    progress_history: RwLock<HashMap<TaskId, VecDeque<String>>>,
    /// Minimum same-hash count to detect zombie
    stale_threshold: usize,
}

impl ZombieDetector {
    /// Create a new zombie detector
    pub fn new(stale_threshold: usize) -> Self {
        Self {
            progress_history: RwLock::new(HashMap::new()),
            stale_threshold,
        }
    }

    /// Record a progress hash
    pub fn record_progress(&self, task_id: TaskId, progress_hash: String) {
        let mut history = self.progress_history.write().unwrap();
        let hashes = history.entry(task_id).or_default();

        hashes.push_back(progress_hash);

        while hashes.len() > self.stale_threshold * 2 {
            hashes.pop_front();
        }
    }

    /// Check if task is a zombie
    pub fn is_zombie(&self, task_id: &TaskId) -> bool {
        let history = self.progress_history.read().unwrap();

        if let Some(hashes) = history.get(task_id) {
            if hashes.len() < self.stale_threshold {
                return false;
            }

            // Check if all recent hashes are the same
            let recent: Vec<_> = hashes.iter().rev().take(self.stale_threshold).collect();
            recent.windows(2).all(|w| w[0] == w[1])
        } else {
            false
        }
    }

    /// Get all detected zombies
    pub fn detect_zombies(&self) -> Vec<TaskId> {
        let history = self.progress_history.read().unwrap();
        history
            .keys()
            .filter(|task_id| {
                if let Some(hashes) = history.get(*task_id)
                    && hashes.len() >= self.stale_threshold
                {
                    let recent: Vec<_> = hashes.iter().rev().take(self.stale_threshold).collect();
                    return recent.windows(2).all(|w| w[0] == w[1]);
                }
                false
            })
            .cloned()
            .collect()
    }

    /// Clear history for a task
    pub fn clear_task(&self, task_id: &TaskId) {
        let mut history = self.progress_history.write().unwrap();
        history.remove(task_id);
    }
}

/// Combined observability system
#[derive(Debug)]
pub struct ObservabilitySystem {
    pub invariant_checker: InvariantChecker,
    pub cascade_detector: CascadeDetector,
    pub livelock_detector: LivelockDetector,
    pub clock_skew_monitor: ClockSkewMonitor,
    pub zombie_detector: ZombieDetector,
}

impl ObservabilitySystem {
    /// Create a new observability system with default settings
    pub fn new() -> Self {
        Self {
            invariant_checker: InvariantChecker::new(),
            cascade_detector: CascadeDetector::new(60000, 10), // 1 minute window, 10 failures
            livelock_detector: LivelockDetector::new(300000, 5), // 5 minute window, 5 claims
            clock_skew_monitor: ClockSkewMonitor::new(5000),   // 5 second max skew
            zombie_detector: ZombieDetector::new(5),           // 5 same-hash heartbeats
        }
    }

    /// Run all checks and return alerts
    pub fn check_all(&self, tasks: &HashMap<TaskId, Task>) -> ObservabilityReport {
        let task_ids: HashSet<TaskId> = tasks.keys().cloned().collect();

        // Check invariants
        let mut invariant_violations = Vec::new();
        for task in tasks.values() {
            invariant_violations.extend(self.invariant_checker.check_task(task, &task_ids));
        }

        // Detect cycles
        let cycles = self.invariant_checker.detect_cycles(tasks);
        for cycle in cycles {
            invariant_violations.push(InvariantViolation::CircularDependency { cycle });
        }

        // Detect cascades
        let cascade_alert = self.cascade_detector.detect_cascade();

        // Detect livelocks
        let livelock_alerts = self.livelock_detector.detect();

        // Detect zombies
        let zombie_tasks = self.zombie_detector.detect_zombies();

        ObservabilityReport {
            invariant_violations,
            cascade_alert,
            livelock_alerts,
            zombie_tasks,
            checked_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
        }
    }
}

impl Default for ObservabilitySystem {
    fn default() -> Self {
        Self::new()
    }
}

/// Combined observability report
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservabilityReport {
    pub invariant_violations: Vec<InvariantViolation>,
    pub cascade_alert: Option<CascadeAlert>,
    pub livelock_alerts: Vec<LivelockAlert>,
    pub zombie_tasks: Vec<TaskId>,
    pub checked_at: u64,
}

impl ObservabilityReport {
    /// Check if any issues were detected
    pub fn has_issues(&self) -> bool {
        !self.invariant_violations.is_empty()
            || self.cascade_alert.is_some()
            || !self.livelock_alerts.is_empty()
            || !self.zombie_tasks.is_empty()
    }

    /// Get total issue count
    pub fn issue_count(&self) -> usize {
        self.invariant_violations.len()
            + if self.cascade_alert.is_some() { 1 } else { 0 }
            + self.livelock_alerts.len()
            + self.zombie_tasks.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cascade_detection() {
        let detector = CascadeDetector::new(60000, 3);

        // Record some failures
        detector.record_failure(
            "task-1".to_string(),
            "timeout".to_string(),
            vec!["root-task".to_string()],
        );
        detector.record_failure(
            "task-2".to_string(),
            "timeout".to_string(),
            vec!["root-task".to_string()],
        );
        detector.record_failure(
            "task-3".to_string(),
            "timeout".to_string(),
            vec!["root-task".to_string()],
        );

        let alert = detector.detect_cascade();
        assert!(alert.is_some());

        let alert = alert.unwrap();
        assert_eq!(alert.affected_tasks.len(), 3);
        assert_eq!(alert.suspected_root_cause, Some("root-task".to_string()));
    }

    #[test]
    fn test_livelock_detection() {
        let detector = LivelockDetector::new(60000, 3);

        // Same agent claiming repeatedly
        detector.record_claim("task-1".to_string(), "agent-1".to_string());
        detector.record_release(&"task-1".to_string(), "agent-1");
        detector.record_claim("task-1".to_string(), "agent-1".to_string());
        detector.record_release(&"task-1".to_string(), "agent-1");
        detector.record_claim("task-1".to_string(), "agent-1".to_string());

        let alerts = detector.detect();
        assert!(!alerts.is_empty());
        assert!(matches!(alerts[0].pattern, LivelockPattern::RetryLoop));
    }

    #[test]
    fn test_zombie_detection() {
        let detector = ZombieDetector::new(3);

        // Same progress hash repeatedly
        detector.record_progress("task-1".to_string(), "hash-abc".to_string());
        detector.record_progress("task-1".to_string(), "hash-abc".to_string());
        detector.record_progress("task-1".to_string(), "hash-abc".to_string());

        assert!(detector.is_zombie(&"task-1".to_string()));

        // Different hashes - not a zombie
        detector.record_progress("task-2".to_string(), "hash-1".to_string());
        detector.record_progress("task-2".to_string(), "hash-2".to_string());
        detector.record_progress("task-2".to_string(), "hash-3".to_string());

        assert!(!detector.is_zombie(&"task-2".to_string()));
    }

    #[test]
    fn test_clock_skew_detection() {
        let monitor = ClockSkewMonitor::new(1000); // 1 second max skew

        // Normal timestamp (should not alert)
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let alert = monitor.observe(1, now);
        assert!(alert.is_none());

        // Skewed timestamp (should alert)
        let future = now + 10000; // 10 seconds in future
        let alert = monitor.observe(2, future);
        assert!(alert.is_some());
    }
}

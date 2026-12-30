//! Task Scheduler
//!
//! Handles task scheduling, prioritization, and work distribution.

use super::fsm::{TaskEvent, TaskState};
use super::security::{AgentId, ClaimLimiter, ClaimToken, RateLimiter};
use super::task::{Task, TaskId, TaskPriority};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// Schedulable task wrapper for priority queue
#[derive(Debug, Clone)]
struct SchedulableTask {
    task_id: TaskId,
    priority: TaskPriority,
    created_at: u64,
    deadline: Option<u64>,
    retry_count: u32,
}

impl PartialEq for SchedulableTask {
    fn eq(&self, other: &Self) -> bool {
        self.task_id == other.task_id
    }
}

impl Eq for SchedulableTask {}

impl PartialOrd for SchedulableTask {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SchedulableTask {
    fn cmp(&self, other: &Self) -> Ordering {
        // Higher priority first
        let priority_cmp = self.priority.cmp(&other.priority);
        if priority_cmp != Ordering::Equal {
            return priority_cmp;
        }

        // Deadline urgency (closer deadline = higher priority)
        match (self.deadline, other.deadline) {
            (Some(a), Some(b)) => {
                // Earlier deadline = higher priority (reversed for min-heap behavior)
                let deadline_cmp = b.cmp(&a);
                if deadline_cmp != Ordering::Equal {
                    return deadline_cmp;
                }
            }
            (Some(_), None) => return Ordering::Greater, // Has deadline = higher priority
            (None, Some(_)) => return Ordering::Less,
            (None, None) => {}
        }

        // Lower retry count first (fresh tasks preferred)
        let retry_cmp = other.retry_count.cmp(&self.retry_count);
        if retry_cmp != Ordering::Equal {
            return retry_cmp;
        }

        // FIFO for same priority (older tasks first)
        other.created_at.cmp(&self.created_at)
    }
}

/// Scheduler configuration
#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    /// Maximum claims per agent
    pub max_claims_per_agent: u32,
    /// Rate limit (requests per second)
    pub rate_limit: f64,
    /// Rate limit burst
    pub rate_limit_burst: u32,
    /// Claim TTL in milliseconds
    pub claim_ttl_ms: u64,
    /// Heartbeat timeout in milliseconds
    pub heartbeat_timeout_ms: u64,
    /// Enable fair scheduling (round-robin across agents)
    pub fair_scheduling: bool,
    /// Priority aging (increase priority over time)
    pub priority_aging: bool,
    /// Aging interval in milliseconds
    pub aging_interval_ms: u64,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            max_claims_per_agent: 5,
            rate_limit: 100.0,
            rate_limit_burst: 20,
            claim_ttl_ms: 300000,        // 5 minutes
            heartbeat_timeout_ms: 90000, // 90 seconds
            fair_scheduling: true,
            priority_aging: true,
            aging_interval_ms: 60000, // 1 minute
        }
    }
}

/// Task scheduler
#[derive(Debug)]
pub struct Scheduler {
    /// Configuration
    config: SchedulerConfig,
    /// Ready tasks queue (priority queue)
    ready_queue: RwLock<BinaryHeap<SchedulableTask>>,
    /// All tasks by ID
    tasks: RwLock<HashMap<TaskId, Task>>,
    /// Tasks by state
    tasks_by_state: RwLock<HashMap<TaskState, HashSet<TaskId>>>,
    /// Rate limiter
    rate_limiter: RateLimiter,
    /// Claim limiter
    claim_limiter: ClaimLimiter,
    /// Secret for claim tokens
    claim_secret: Vec<u8>,
    /// Last agent served (for round-robin)
    last_served: RwLock<HashMap<AgentId, u64>>,
}

impl Scheduler {
    /// Create a new scheduler
    pub fn new(config: SchedulerConfig) -> Self {
        let rate_limiter = RateLimiter::new(config.rate_limit, config.rate_limit_burst);
        let claim_limiter = ClaimLimiter::new(config.max_claims_per_agent);

        // Generate random secret
        let claim_secret: Vec<u8> = (0..32)
            .map(|_| {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .subsec_nanos();
                (now % 256) as u8
            })
            .collect();

        Self {
            config,
            ready_queue: RwLock::new(BinaryHeap::new()),
            tasks: RwLock::new(HashMap::new()),
            tasks_by_state: RwLock::new(HashMap::new()),
            rate_limiter,
            claim_limiter,
            claim_secret,
            last_served: RwLock::new(HashMap::new()),
        }
    }

    /// Add a task to the scheduler
    pub fn add_task(&self, task: Task) -> Result<TaskId, SchedulerError> {
        let task_id = task.id.clone();

        // Check for duplicate
        {
            let tasks = self.tasks.read().unwrap();
            if tasks.contains_key(&task_id) {
                return Err(SchedulerError::TaskExists(task_id));
            }
        }

        let state = task.state();

        // Add to tasks map
        {
            let mut tasks = self.tasks.write().unwrap();
            tasks.insert(task_id.clone(), task.clone());
        }

        // Add to state index
        {
            let mut by_state = self.tasks_by_state.write().unwrap();
            by_state.entry(state).or_default().insert(task_id.clone());
        }

        // If ready, add to queue
        if state == TaskState::Ready {
            self.enqueue_task(&task);
        }

        Ok(task_id)
    }

    /// Enqueue a task in the ready queue
    fn enqueue_task(&self, task: &Task) {
        let mut queue = self.ready_queue.write().unwrap();
        queue.push(SchedulableTask {
            task_id: task.id.clone(),
            priority: task.priority,
            created_at: task.created_at,
            deadline: task.deadline,
            retry_count: task.fsm.retry_count,
        });
    }

    /// Get the next task for an agent to claim
    pub fn get_next_task(&self, agent_id: &str) -> Result<Option<TaskId>, SchedulerError> {
        // Check rate limit
        if !self.rate_limiter.allow(agent_id) {
            return Err(SchedulerError::RateLimited);
        }

        // Check claim limit
        if !self.claim_limiter.can_claim(agent_id) {
            return Err(SchedulerError::ClaimLimitExceeded);
        }

        // Fair scheduling: check if this agent was served recently
        if self.config.fair_scheduling {
            let last_served = self.last_served.read().unwrap();
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;

            if let Some(&last) = last_served.get(agent_id) {
                // Allow at least 100ms between serves for same agent
                if now - last < 100 {
                    return Ok(None);
                }
            }
        }

        // Get from queue
        let mut queue = self.ready_queue.write().unwrap();

        while let Some(schedulable) = queue.pop() {
            // Verify task is still ready
            let tasks = self.tasks.read().unwrap();
            if let Some(task) = tasks.get(&schedulable.task_id)
                && task.state() == TaskState::Ready
            {
                // Update last served
                if self.config.fair_scheduling {
                    let mut last_served = self.last_served.write().unwrap();
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as u64;
                    last_served.insert(agent_id.to_string(), now);
                }

                return Ok(Some(schedulable.task_id));
            }
            // Task no longer ready, try next
        }

        Ok(None)
    }

    /// Claim a task
    pub fn claim_task(&self, task_id: &str, agent_id: &str) -> Result<ClaimToken, SchedulerError> {
        // Check rate limit
        if !self.rate_limiter.allow(agent_id) {
            return Err(SchedulerError::RateLimited);
        }

        // Check claim limit
        self.claim_limiter
            .record_claim(agent_id)
            .map_err(|_| SchedulerError::ClaimLimitExceeded)?;

        // Get and update task
        let claim_token = {
            let mut tasks = self.tasks.write().unwrap();
            let task = tasks
                .get_mut(task_id)
                .ok_or_else(|| SchedulerError::TaskNotFound(task_id.to_string()))?;

            // Verify state
            if task.state() != TaskState::Ready {
                self.claim_limiter.release_claim(agent_id);
                return Err(SchedulerError::InvalidState {
                    task_id: task_id.to_string(),
                    expected: TaskState::Ready,
                    actual: task.state(),
                });
            }

            // Create claim token
            let token = ClaimToken::new(
                agent_id,
                task_id,
                self.config.claim_ttl_ms,
                &self.claim_secret,
            );

            // Transition state
            task.fsm
                .transition(TaskEvent::Claim {
                    agent_id: agent_id.to_string(),
                    claim_token: token.token.clone(),
                })
                .map_err(|e| SchedulerError::TransitionFailed(e.to_string()))?;

            task.touch();
            token
        };

        // Update state index
        self.update_state_index(task_id, TaskState::Ready, TaskState::Claimed);

        Ok(claim_token)
    }

    /// Release a task claim
    pub fn release_task(&self, task_id: &str, agent_id: &str) -> Result<(), SchedulerError> {
        let task = {
            let mut tasks = self.tasks.write().unwrap();
            let task = tasks
                .get_mut(task_id)
                .ok_or_else(|| SchedulerError::TaskNotFound(task_id.to_string()))?;

            // Verify ownership
            if task.owner() != Some(agent_id) {
                return Err(SchedulerError::NotOwner {
                    task_id: task_id.to_string(),
                    expected: task.owner().unwrap_or("none").to_string(),
                    actual: agent_id.to_string(),
                });
            }

            let old_state = task.state();

            // Transition state
            task.fsm
                .transition(TaskEvent::Release {
                    agent_id: agent_id.to_string(),
                })
                .map_err(|e| SchedulerError::TransitionFailed(e.to_string()))?;

            task.touch();

            // Update state index
            self.update_state_index(task_id, old_state, TaskState::Ready);

            task.clone()
        };

        // Release claim limit
        self.claim_limiter.release_claim(agent_id);

        // Re-enqueue
        self.enqueue_task(&task);

        Ok(())
    }

    /// Start task execution
    pub fn start_task(&self, task_id: &str, agent_id: &str) -> Result<(), SchedulerError> {
        let mut tasks = self.tasks.write().unwrap();
        let task = tasks
            .get_mut(task_id)
            .ok_or_else(|| SchedulerError::TaskNotFound(task_id.to_string()))?;

        // Verify ownership
        if task.owner() != Some(agent_id) {
            return Err(SchedulerError::NotOwner {
                task_id: task_id.to_string(),
                expected: task.owner().unwrap_or("none").to_string(),
                actual: agent_id.to_string(),
            });
        }

        let old_state = task.state();

        // Transition state
        task.fsm
            .transition(TaskEvent::Start {
                agent_id: agent_id.to_string(),
            })
            .map_err(|e| SchedulerError::TransitionFailed(e.to_string()))?;

        task.touch();

        // Update state index
        self.update_state_index(task_id, old_state, TaskState::InProgress);

        Ok(())
    }

    /// Complete a task
    pub fn complete_task(
        &self,
        task_id: &str,
        agent_id: &str,
        result: serde_json::Value,
    ) -> Result<(), SchedulerError> {
        {
            let mut tasks = self.tasks.write().unwrap();
            let task = tasks
                .get_mut(task_id)
                .ok_or_else(|| SchedulerError::TaskNotFound(task_id.to_string()))?;

            // Verify ownership
            if task.owner() != Some(agent_id) {
                return Err(SchedulerError::NotOwner {
                    task_id: task_id.to_string(),
                    expected: task.owner().unwrap_or("none").to_string(),
                    actual: agent_id.to_string(),
                });
            }

            let old_state = task.state();

            // Transition state
            task.fsm
                .transition(TaskEvent::Complete {
                    agent_id: agent_id.to_string(),
                    result: result.clone(),
                })
                .map_err(|e| SchedulerError::TransitionFailed(e.to_string()))?;

            // Store result
            task.result = Some(super::task::TaskResult {
                success: true,
                output: result,
                error: None,
                metrics: super::task::TaskMetrics::default(),
            });

            task.touch();

            // Update state index
            self.update_state_index(task_id, old_state, TaskState::Completed);
        }

        // Release claim limit
        self.claim_limiter.release_claim(agent_id);

        // Notify dependents
        self.notify_dependents(task_id);

        Ok(())
    }

    /// Fail a task
    pub fn fail_task(
        &self,
        task_id: &str,
        agent_id: &str,
        error: &str,
        can_retry: bool,
    ) -> Result<TaskState, SchedulerError> {
        let (new_state, task) = {
            let mut tasks = self.tasks.write().unwrap();
            let task = tasks
                .get_mut(task_id)
                .ok_or_else(|| SchedulerError::TaskNotFound(task_id.to_string()))?;

            // Verify ownership
            if task.owner() != Some(agent_id) {
                return Err(SchedulerError::NotOwner {
                    task_id: task_id.to_string(),
                    expected: task.owner().unwrap_or("none").to_string(),
                    actual: agent_id.to_string(),
                });
            }

            let old_state = task.state();

            // Transition state
            task.fsm
                .transition(TaskEvent::Fail {
                    agent_id: agent_id.to_string(),
                    error: error.to_string(),
                    can_retry,
                })
                .map_err(|e| SchedulerError::TransitionFailed(e.to_string()))?;

            let new_state = task.state();
            task.touch();

            // Update state index
            self.update_state_index(task_id, old_state, new_state);

            (new_state, task.clone())
        };

        // Release claim limit
        self.claim_limiter.release_claim(agent_id);

        // If went back to ready, re-enqueue
        if new_state == TaskState::Ready {
            self.enqueue_task(&task);
        }

        Ok(new_state)
    }

    /// Record heartbeat
    pub fn heartbeat(
        &self,
        task_id: &str,
        agent_id: &str,
        progress_hash: Option<String>,
    ) -> Result<(), SchedulerError> {
        let mut tasks = self.tasks.write().unwrap();
        let task = tasks
            .get_mut(task_id)
            .ok_or_else(|| SchedulerError::TaskNotFound(task_id.to_string()))?;

        // Verify ownership
        if task.owner() != Some(agent_id) {
            return Err(SchedulerError::NotOwner {
                task_id: task_id.to_string(),
                expected: task.owner().unwrap_or("none").to_string(),
                actual: agent_id.to_string(),
            });
        }

        // Update heartbeat
        task.fsm
            .transition(TaskEvent::Heartbeat {
                agent_id: agent_id.to_string(),
                progress_hash,
            })
            .map_err(|e| SchedulerError::TransitionFailed(e.to_string()))?;

        Ok(())
    }

    /// Check for timed out tasks
    pub fn check_timeouts(&self) -> Vec<TaskId> {
        let mut timed_out = Vec::new();
        let mut to_process: Vec<(TaskId, TaskState)> = Vec::new();

        // First pass: identify tasks that need timeout
        {
            let tasks = self.tasks.read().unwrap();
            for (task_id, task) in tasks.iter() {
                if task.fsm.should_timeout(self.config.heartbeat_timeout_ms) {
                    to_process.push((task_id.clone(), task.state()));
                }
            }
        }

        // Second pass: process timeouts
        for (task_id, old_state) in to_process {
            let mut tasks = self.tasks.write().unwrap();
            if let Some(task) = tasks.get_mut(&task_id) {
                let owner = task.owner().map(|s| s.to_string());

                if task.fsm.transition(TaskEvent::Timeout).is_ok() {
                    timed_out.push(task_id.clone());
                    let new_state = task.state();

                    // Release lock before updating state index
                    drop(tasks);

                    // Update state index
                    self.update_state_index(&task_id, old_state, new_state);

                    // Release claim
                    if let Some(owner_id) = owner {
                        self.claim_limiter.release_claim(&owner_id);
                    }
                }
            }
        }

        timed_out
    }

    /// Check dependencies and promote to ready
    pub fn check_dependencies(&self) -> Vec<TaskId> {
        let mut promoted = Vec::new();

        let mut tasks = self.tasks.write().unwrap();
        let task_ids: Vec<_> = tasks.keys().cloned().collect();

        for task_id in task_ids {
            let task = tasks.get(&task_id).unwrap();

            if task.state() != TaskState::Pending {
                continue;
            }

            // Check if all dependencies are satisfied
            let deps_satisfied = task.dependencies.iter().all(|dep| {
                tasks
                    .get(&dep.task_id)
                    .map(|t| t.state() == TaskState::Completed)
                    .unwrap_or(false)
            });

            if deps_satisfied {
                let task = tasks.get_mut(&task_id).unwrap();
                if task.fsm.transition(TaskEvent::DependenciesComplete).is_ok() {
                    promoted.push(task_id.clone());

                    // Update state index
                    drop(tasks);
                    self.update_state_index(&task_id, TaskState::Pending, TaskState::Ready);
                    tasks = self.tasks.write().unwrap();

                    // Enqueue
                    let task = tasks.get(&task_id).unwrap();
                    let mut queue = self.ready_queue.write().unwrap();
                    queue.push(SchedulableTask {
                        task_id: task_id.clone(),
                        priority: task.priority,
                        created_at: task.created_at,
                        deadline: task.deadline,
                        retry_count: task.fsm.retry_count,
                    });
                }
            }
        }

        promoted
    }

    /// Notify dependents when a task completes
    fn notify_dependents(&self, completed_task_id: &str) {
        let mut tasks = self.tasks.write().unwrap();

        // Find tasks that depend on this one
        let dependents: Vec<TaskId> = tasks
            .iter()
            .filter(|(_, task)| {
                task.dependencies
                    .iter()
                    .any(|d| d.task_id == completed_task_id)
            })
            .map(|(id, _)| id.clone())
            .collect();

        // Mark dependency as satisfied
        for dep_id in &dependents {
            if let Some(task) = tasks.get_mut(dep_id) {
                task.satisfy_dependency(completed_task_id);
            }
        }
    }

    /// Update state index
    fn update_state_index(&self, task_id: &str, old_state: TaskState, new_state: TaskState) {
        let mut by_state = self.tasks_by_state.write().unwrap();

        // Remove from old state
        if let Some(set) = by_state.get_mut(&old_state) {
            set.remove(task_id);
        }

        // Add to new state
        by_state
            .entry(new_state)
            .or_default()
            .insert(task_id.to_string());
    }

    /// Get tasks by state
    pub fn get_tasks_by_state(&self, state: TaskState) -> Vec<TaskId> {
        let by_state = self.tasks_by_state.read().unwrap();
        by_state
            .get(&state)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Get task by ID
    pub fn get_task(&self, task_id: &str) -> Option<Task> {
        let tasks = self.tasks.read().unwrap();
        tasks.get(task_id).cloned()
    }

    /// Get all tasks
    pub fn get_all_tasks(&self) -> HashMap<TaskId, Task> {
        let tasks = self.tasks.read().unwrap();
        tasks.clone()
    }

    /// Get scheduler statistics
    pub fn stats(&self) -> SchedulerStats {
        let tasks = self.tasks.read().unwrap();
        let by_state = self.tasks_by_state.read().unwrap();
        let queue = self.ready_queue.read().unwrap();

        SchedulerStats {
            total_tasks: tasks.len(),
            ready_queue_size: queue.len(),
            pending: by_state
                .get(&TaskState::Pending)
                .map(|s| s.len())
                .unwrap_or(0),
            ready: by_state
                .get(&TaskState::Ready)
                .map(|s| s.len())
                .unwrap_or(0),
            claimed: by_state
                .get(&TaskState::Claimed)
                .map(|s| s.len())
                .unwrap_or(0),
            in_progress: by_state
                .get(&TaskState::InProgress)
                .map(|s| s.len())
                .unwrap_or(0),
            completed: by_state
                .get(&TaskState::Completed)
                .map(|s| s.len())
                .unwrap_or(0),
            failed: by_state
                .get(&TaskState::Failed)
                .map(|s| s.len())
                .unwrap_or(0),
        }
    }
}

/// Scheduler statistics
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SchedulerStats {
    pub total_tasks: usize,
    pub ready_queue_size: usize,
    pub pending: usize,
    pub ready: usize,
    pub claimed: usize,
    pub in_progress: usize,
    pub completed: usize,
    pub failed: usize,
}

/// Scheduler errors
#[derive(Debug, Clone)]
pub enum SchedulerError {
    TaskNotFound(String),
    TaskExists(String),
    InvalidState {
        task_id: String,
        expected: TaskState,
        actual: TaskState,
    },
    NotOwner {
        task_id: String,
        expected: String,
        actual: String,
    },
    RateLimited,
    ClaimLimitExceeded,
    TransitionFailed(String),
}

impl std::fmt::Display for SchedulerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SchedulerError::TaskNotFound(id) => write!(f, "Task not found: {}", id),
            SchedulerError::TaskExists(id) => write!(f, "Task already exists: {}", id),
            SchedulerError::InvalidState {
                task_id,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "Invalid state for task {}: expected {}, got {}",
                    task_id, expected, actual
                )
            }
            SchedulerError::NotOwner {
                task_id,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "Not owner of task {}: expected {}, got {}",
                    task_id, expected, actual
                )
            }
            SchedulerError::RateLimited => write!(f, "Rate limited"),
            SchedulerError::ClaimLimitExceeded => write!(f, "Claim limit exceeded"),
            SchedulerError::TransitionFailed(msg) => write!(f, "Transition failed: {}", msg),
        }
    }
}

impl std::error::Error for SchedulerError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::task::TaskBuilder;

    #[test]
    fn test_scheduler_basic_flow() {
        let scheduler = Scheduler::new(SchedulerConfig::default());

        // Create and add task
        let mut task = TaskBuilder::new("Test Task")
            .description("A test task")
            .build();

        // Register and move to ready
        task.fsm.transition(TaskEvent::Register).unwrap();
        task.fsm
            .transition(TaskEvent::DependenciesComplete)
            .unwrap();

        let task_id = scheduler.add_task(task).unwrap();

        // Get next task
        let next = scheduler.get_next_task("agent-1").unwrap();
        assert_eq!(next, Some(task_id.clone()));

        // Claim
        let token = scheduler.claim_task(&task_id, "agent-1").unwrap();
        assert_eq!(token.agent_id, "agent-1");

        // Start
        scheduler.start_task(&task_id, "agent-1").unwrap();

        // Complete
        scheduler
            .complete_task(
                &task_id,
                "agent-1",
                serde_json::json!({"result": "success"}),
            )
            .unwrap();

        // Verify completed
        let task = scheduler.get_task(&task_id).unwrap();
        assert_eq!(task.state(), TaskState::Completed);
    }

    #[test]
    fn test_priority_scheduling() {
        let scheduler = Scheduler::new(SchedulerConfig::default());

        // Add low priority task
        let mut low = TaskBuilder::new("Low Priority")
            .priority(TaskPriority::Low)
            .build();
        low.fsm.transition(TaskEvent::Register).unwrap();
        low.fsm.transition(TaskEvent::DependenciesComplete).unwrap();
        let _low_id = scheduler.add_task(low).unwrap();

        // Add high priority task
        let mut high = TaskBuilder::new("High Priority")
            .priority(TaskPriority::High)
            .build();
        high.fsm.transition(TaskEvent::Register).unwrap();
        high.fsm
            .transition(TaskEvent::DependenciesComplete)
            .unwrap();
        let high_id = scheduler.add_task(high).unwrap();

        // Should get high priority first
        let next = scheduler.get_next_task("agent-1").unwrap();
        assert_eq!(next, Some(high_id));
    }
}

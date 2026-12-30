//! Layer 1: Finite State Machine for Task State Management
//!
//! Provides explicit state transitions with guards and actions.
//! Invalid transitions are rejected at compile time or runtime.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// All valid task states
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TaskState {
    /// Task created, dependencies not yet checked
    Created,
    /// Waiting for dependencies to complete
    Pending,
    /// All dependencies met, ready to be claimed
    Ready,
    /// Claimed by an agent, not yet started
    Claimed,
    /// Agent actively working on task
    InProgress,
    /// Task completed successfully
    Completed,
    /// Task failed after max retries
    Failed,
    /// Agent crashed mid-execution
    Crashed,
    /// Task cancelled by user/system
    Cancelled,
    /// Task timed out
    TimedOut,
}

impl fmt::Display for TaskState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TaskState::Created => write!(f, "CREATED"),
            TaskState::Pending => write!(f, "PENDING"),
            TaskState::Ready => write!(f, "READY"),
            TaskState::Claimed => write!(f, "CLAIMED"),
            TaskState::InProgress => write!(f, "IN_PROGRESS"),
            TaskState::Completed => write!(f, "COMPLETED"),
            TaskState::Failed => write!(f, "FAILED"),
            TaskState::Crashed => write!(f, "CRASHED"),
            TaskState::Cancelled => write!(f, "CANCELLED"),
            TaskState::TimedOut => write!(f, "TIMED_OUT"),
        }
    }
}

impl TaskState {
    /// Check if this is a terminal state (no further transitions possible)
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            TaskState::Completed | TaskState::Failed | TaskState::Cancelled
        )
    }

    /// Check if task is in an active/running state
    pub fn is_active(&self) -> bool {
        matches!(self, TaskState::Claimed | TaskState::InProgress)
    }

    /// Check if task can be claimed
    pub fn is_claimable(&self) -> bool {
        matches!(self, TaskState::Ready)
    }
}

/// Events that trigger state transitions
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TaskEvent {
    /// Task registered in the system
    Register,
    /// All dependencies completed
    DependenciesComplete,
    /// Agent claims the task
    Claim {
        agent_id: String,
        claim_token: String,
    },
    /// Agent starts working
    Start { agent_id: String },
    /// Heartbeat received
    Heartbeat {
        agent_id: String,
        progress_hash: Option<String>,
    },
    /// Task completed successfully
    Complete {
        agent_id: String,
        result: serde_json::Value,
    },
    /// Task failed
    Fail {
        agent_id: String,
        error: String,
        can_retry: bool,
    },
    /// Agent timed out (no heartbeat)
    Timeout,
    /// Agent crashed
    Crash { reason: String },
    /// Task cancelled
    Cancel { reason: String },
    /// Retry after failure
    Retry,
    /// Recover from crash
    Recover,
    /// Release claim (return to ready)
    Release { agent_id: String },
}

/// Transition error types
#[derive(Debug, Clone)]
pub enum TransitionError {
    /// Transition not allowed from current state
    InvalidTransition { from: TaskState, event: String },
    /// Guard condition not met
    GuardFailed { guard: String, reason: String },
    /// Agent doesn't own this task
    NotOwner { expected: String, actual: String },
    /// Task is in terminal state
    TerminalState { state: TaskState },
    /// Fencing token mismatch
    StaleFencingToken { expected: u64, actual: u64 },
}

impl fmt::Display for TransitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransitionError::InvalidTransition { from, event } => {
                write!(f, "Invalid transition: {} -> {}", from, event)
            }
            TransitionError::GuardFailed { guard, reason } => {
                write!(f, "Guard '{}' failed: {}", guard, reason)
            }
            TransitionError::NotOwner { expected, actual } => {
                write!(f, "Not owner: expected {}, got {}", expected, actual)
            }
            TransitionError::TerminalState { state } => {
                write!(f, "Task in terminal state: {}", state)
            }
            TransitionError::StaleFencingToken { expected, actual } => {
                write!(
                    f,
                    "Stale fencing token: expected {}, got {}",
                    expected, actual
                )
            }
        }
    }
}

impl std::error::Error for TransitionError {}

/// State transition record for audit trail
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateTransition {
    pub from: TaskState,
    pub to: TaskState,
    pub event: String,
    pub timestamp: u64,
    pub agent_id: Option<String>,
    pub metadata: serde_json::Value,
}

/// The Finite State Machine for task state management
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskFSM {
    /// Current state
    pub state: TaskState,
    /// Agent that owns this task (if claimed)
    pub owner: Option<String>,
    /// Current fencing token
    pub fencing_token: u64,
    /// Retry count
    pub retry_count: u32,
    /// Max retries allowed
    pub max_retries: u32,
    /// State transition history
    pub history: Vec<StateTransition>,
    /// Last heartbeat timestamp
    pub last_heartbeat: Option<u64>,
    /// Last progress hash (for zombie detection)
    pub last_progress_hash: Option<String>,
    /// Claim token for current owner
    pub claim_token: Option<String>,
}

impl Default for TaskFSM {
    fn default() -> Self {
        Self::new(3) // Default 3 retries
    }
}

impl TaskFSM {
    /// Create a new FSM with specified max retries
    pub fn new(max_retries: u32) -> Self {
        Self {
            state: TaskState::Created,
            owner: None,
            fencing_token: 0,
            retry_count: 0,
            max_retries,
            history: Vec::new(),
            last_heartbeat: None,
            last_progress_hash: None,
            claim_token: None,
        }
    }

    /// Get current timestamp in milliseconds
    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    /// Record a state transition
    fn record_transition(
        &mut self,
        from: TaskState,
        to: TaskState,
        event: &str,
        agent_id: Option<String>,
        metadata: serde_json::Value,
    ) {
        self.history.push(StateTransition {
            from,
            to,
            event: event.to_string(),
            timestamp: Self::now(),
            agent_id,
            metadata,
        });
    }

    /// Attempt a state transition
    pub fn transition(&mut self, event: TaskEvent) -> Result<TaskState, TransitionError> {
        // Check if already terminal
        if self.state.is_terminal() {
            return Err(TransitionError::TerminalState { state: self.state });
        }

        let from = self.state;
        let (new_state, agent_id, metadata) = self.apply_transition(event.clone())?;

        // Record the transition
        self.record_transition(from, new_state, &format!("{:?}", event), agent_id, metadata);

        self.state = new_state;
        Ok(new_state)
    }

    /// Apply the transition logic
    fn apply_transition(
        &mut self,
        event: TaskEvent,
    ) -> Result<(TaskState, Option<String>, serde_json::Value), TransitionError> {
        match (&self.state, event) {
            // CREATED -> PENDING (on Register)
            (TaskState::Created, TaskEvent::Register) => {
                Ok((TaskState::Pending, None, serde_json::json!({})))
            }

            // PENDING -> READY (on DependenciesComplete)
            (TaskState::Pending, TaskEvent::DependenciesComplete) => {
                Ok((TaskState::Ready, None, serde_json::json!({})))
            }

            // READY -> CLAIMED (on Claim)
            (
                TaskState::Ready,
                TaskEvent::Claim {
                    agent_id,
                    claim_token,
                },
            ) => {
                self.owner = Some(agent_id.clone());
                self.claim_token = Some(claim_token.clone());
                self.fencing_token += 1;
                self.last_heartbeat = Some(Self::now());
                Ok((
                    TaskState::Claimed,
                    Some(agent_id),
                    serde_json::json!({
                        "claim_token": claim_token,
                        "fencing_token": self.fencing_token
                    }),
                ))
            }

            // CLAIMED -> IN_PROGRESS (on Start)
            (TaskState::Claimed, TaskEvent::Start { agent_id }) => {
                self.verify_owner(&agent_id)?;
                self.last_heartbeat = Some(Self::now());
                Ok((TaskState::InProgress, Some(agent_id), serde_json::json!({})))
            }

            // CLAIMED -> READY (on Release or Timeout)
            (TaskState::Claimed, TaskEvent::Release { agent_id }) => {
                self.verify_owner(&agent_id)?;
                self.release_claim();
                Ok((
                    TaskState::Ready,
                    Some(agent_id),
                    serde_json::json!({"reason": "released"}),
                ))
            }
            (TaskState::Claimed, TaskEvent::Timeout) => {
                let old_owner = self.owner.clone();
                self.release_claim();
                Ok((
                    TaskState::Ready,
                    old_owner,
                    serde_json::json!({"reason": "timeout"}),
                ))
            }

            // IN_PROGRESS -> COMPLETED (on Complete)
            (TaskState::InProgress, TaskEvent::Complete { agent_id, result }) => {
                self.verify_owner(&agent_id)?;
                self.release_claim();
                Ok((TaskState::Completed, Some(agent_id), result))
            }

            // IN_PROGRESS -> FAILED or READY (on Fail, depending on retry)
            (
                TaskState::InProgress,
                TaskEvent::Fail {
                    agent_id,
                    error,
                    can_retry,
                },
            ) => {
                self.verify_owner(&agent_id)?;

                if can_retry && self.retry_count < self.max_retries {
                    self.retry_count += 1;
                    self.release_claim();
                    Ok((
                        TaskState::Ready,
                        Some(agent_id),
                        serde_json::json!({
                            "error": error,
                            "retry_count": self.retry_count
                        }),
                    ))
                } else {
                    self.release_claim();
                    Ok((
                        TaskState::Failed,
                        Some(agent_id),
                        serde_json::json!({
                            "error": error,
                            "retry_count": self.retry_count,
                            "max_retries_exceeded": self.retry_count >= self.max_retries
                        }),
                    ))
                }
            }

            // IN_PROGRESS -> CRASHED (on Crash or Timeout)
            (TaskState::InProgress, TaskEvent::Crash { reason }) => {
                let old_owner = self.owner.clone();
                // Don't release claim yet - keep for recovery
                Ok((
                    TaskState::Crashed,
                    old_owner,
                    serde_json::json!({"reason": reason}),
                ))
            }
            (TaskState::InProgress, TaskEvent::Timeout) => {
                let old_owner = self.owner.clone();
                Ok((
                    TaskState::Crashed,
                    old_owner,
                    serde_json::json!({"reason": "heartbeat_timeout"}),
                ))
            }

            // CRASHED -> READY (on Recover)
            (TaskState::Crashed, TaskEvent::Recover) => {
                self.retry_count += 1;
                if self.retry_count > self.max_retries {
                    self.release_claim();
                    Ok((
                        TaskState::Failed,
                        None,
                        serde_json::json!({
                            "reason": "max_retries_after_crash"
                        }),
                    ))
                } else {
                    self.release_claim();
                    Ok((
                        TaskState::Ready,
                        None,
                        serde_json::json!({
                            "recovered_from_crash": true,
                            "retry_count": self.retry_count
                        }),
                    ))
                }
            }

            // Any state -> CANCELLED (on Cancel, if not terminal)
            (state, TaskEvent::Cancel { reason }) if !state.is_terminal() => {
                self.release_claim();
                Ok((
                    TaskState::Cancelled,
                    None,
                    serde_json::json!({"reason": reason}),
                ))
            }

            // Heartbeat (doesn't change state, but updates tracking)
            (
                TaskState::InProgress,
                TaskEvent::Heartbeat {
                    agent_id,
                    progress_hash,
                },
            ) => {
                self.verify_owner(&agent_id)?;
                self.last_heartbeat = Some(Self::now());
                if let Some(hash) = progress_hash {
                    self.last_progress_hash = Some(hash);
                }
                Ok((
                    TaskState::InProgress,
                    Some(agent_id),
                    serde_json::json!({"heartbeat": true}),
                ))
            }

            // Invalid transition
            (from, event) => Err(TransitionError::InvalidTransition {
                from: *from,
                event: format!("{:?}", event),
            }),
        }
    }

    /// Verify the agent is the current owner
    fn verify_owner(&self, agent_id: &str) -> Result<(), TransitionError> {
        match &self.owner {
            Some(owner) if owner == agent_id => Ok(()),
            Some(owner) => Err(TransitionError::NotOwner {
                expected: owner.clone(),
                actual: agent_id.to_string(),
            }),
            None => Err(TransitionError::NotOwner {
                expected: "none".to_string(),
                actual: agent_id.to_string(),
            }),
        }
    }

    /// Release the current claim
    fn release_claim(&mut self) {
        self.owner = None;
        self.claim_token = None;
        self.last_heartbeat = None;
        self.last_progress_hash = None;
    }

    /// Check if task should be timed out
    pub fn should_timeout(&self, timeout_ms: u64) -> bool {
        if !self.state.is_active() {
            return false;
        }

        match self.last_heartbeat {
            Some(last) => Self::now() - last > timeout_ms,
            None => true, // No heartbeat ever received
        }
    }

    /// Check if task is a zombie (heartbeats but no progress)
    pub fn is_zombie(&self, stale_threshold: usize) -> bool {
        if self.state != TaskState::InProgress {
            return false;
        }

        // Check if same progress hash repeated
        let recent_hashes: Vec<_> = self
            .history
            .iter()
            .rev()
            .take(stale_threshold)
            .filter_map(|t| t.metadata.get("progress_hash").and_then(|h| h.as_str()))
            .collect();

        if recent_hashes.len() < stale_threshold {
            return false;
        }

        // All same hash = zombie
        recent_hashes.windows(2).all(|w| w[0] == w[1])
    }

    /// Validate fencing token before write operation
    pub fn validate_fencing_token(&self, token: u64) -> Result<(), TransitionError> {
        if token != self.fencing_token {
            Err(TransitionError::StaleFencingToken {
                expected: self.fencing_token,
                actual: token,
            })
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_happy_path() {
        let mut fsm = TaskFSM::new(3);

        // Created -> Pending
        assert!(fsm.transition(TaskEvent::Register).is_ok());
        assert_eq!(fsm.state, TaskState::Pending);

        // Pending -> Ready
        assert!(fsm.transition(TaskEvent::DependenciesComplete).is_ok());
        assert_eq!(fsm.state, TaskState::Ready);

        // Ready -> Claimed
        assert!(
            fsm.transition(TaskEvent::Claim {
                agent_id: "agent-1".to_string(),
                claim_token: "token-1".to_string(),
            })
            .is_ok()
        );
        assert_eq!(fsm.state, TaskState::Claimed);
        assert_eq!(fsm.owner, Some("agent-1".to_string()));

        // Claimed -> InProgress
        assert!(
            fsm.transition(TaskEvent::Start {
                agent_id: "agent-1".to_string(),
            })
            .is_ok()
        );
        assert_eq!(fsm.state, TaskState::InProgress);

        // InProgress -> Completed
        assert!(
            fsm.transition(TaskEvent::Complete {
                agent_id: "agent-1".to_string(),
                result: serde_json::json!({"output": "success"}),
            })
            .is_ok()
        );
        assert_eq!(fsm.state, TaskState::Completed);
    }

    #[test]
    fn test_invalid_transition() {
        let mut fsm = TaskFSM::new(3);

        // Can't go from Created to Claimed
        let result = fsm.transition(TaskEvent::Claim {
            agent_id: "agent-1".to_string(),
            claim_token: "token-1".to_string(),
        });
        assert!(result.is_err());
    }

    #[test]
    fn test_retry_on_failure() {
        let mut fsm = TaskFSM::new(3);

        fsm.transition(TaskEvent::Register).unwrap();
        fsm.transition(TaskEvent::DependenciesComplete).unwrap();
        fsm.transition(TaskEvent::Claim {
            agent_id: "agent-1".to_string(),
            claim_token: "token-1".to_string(),
        })
        .unwrap();
        fsm.transition(TaskEvent::Start {
            agent_id: "agent-1".to_string(),
        })
        .unwrap();

        // Fail with retry
        fsm.transition(TaskEvent::Fail {
            agent_id: "agent-1".to_string(),
            error: "transient error".to_string(),
            can_retry: true,
        })
        .unwrap();

        // Should go back to Ready, not Failed
        assert_eq!(fsm.state, TaskState::Ready);
        assert_eq!(fsm.retry_count, 1);
    }

    #[test]
    fn test_wrong_owner_rejected() {
        let mut fsm = TaskFSM::new(3);

        fsm.transition(TaskEvent::Register).unwrap();
        fsm.transition(TaskEvent::DependenciesComplete).unwrap();
        fsm.transition(TaskEvent::Claim {
            agent_id: "agent-1".to_string(),
            claim_token: "token-1".to_string(),
        })
        .unwrap();

        // Wrong agent tries to start
        let result = fsm.transition(TaskEvent::Start {
            agent_id: "agent-2".to_string(),
        });

        assert!(matches!(result, Err(TransitionError::NotOwner { .. })));
    }
}

//! Main Orchestrator
//!
//! Ties all layers together into a complete task orchestration system.

use super::consistency::{HybridLogicalClock, WALOperation, WriteAheadLog};
use super::deliberation::{
    ConsensusStatus, DeliberationRouter, DeliberationSession, ExpertOpinion, ExpertType,
    SynthesizedUnderstanding,
};
use super::fsm::{TaskEvent, TaskState};
use super::observability::{ObservabilityReport, ObservabilitySystem};
use super::resilience::FailureDomains;
use super::scheduler::{Scheduler, SchedulerConfig, SchedulerStats};
use super::security::{AgentAuth, AgentId, ClaimToken};
use super::task::{Task, TaskBuilder, TaskId, TaskPriority, TaskType};

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::interval;

/// Orchestrator configuration
#[derive(Debug, Clone)]
pub struct OrchestratorConfig {
    /// Scheduler configuration
    pub scheduler: SchedulerConfig,
    /// WAL directory
    pub wal_dir: PathBuf,
    /// Node ID for HLC
    pub node_id: u32,
    /// Observability check interval
    pub observability_interval: Duration,
    /// Timeout check interval
    pub timeout_check_interval: Duration,
    /// Dependency check interval
    pub dependency_check_interval: Duration,
    /// Enable WAL
    pub enable_wal: bool,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            scheduler: SchedulerConfig::default(),
            wal_dir: PathBuf::from(".gng/wal"),
            node_id: 1,
            observability_interval: Duration::from_secs(30),
            timeout_check_interval: Duration::from_secs(10),
            dependency_check_interval: Duration::from_secs(5),
            enable_wal: true,
        }
    }
}

/// Events emitted by the orchestrator
#[derive(Debug, Clone)]
pub enum OrchestratorEvent {
    /// Task state changed
    TaskStateChanged {
        task_id: TaskId,
        old_state: TaskState,
        new_state: TaskState,
    },
    /// Task completed
    TaskCompleted {
        task_id: TaskId,
        result: serde_json::Value,
    },
    /// Task failed
    TaskFailed { task_id: TaskId, error: String },
    /// Observability issue detected
    ObservabilityIssue { report: ObservabilityReport },
    /// Task timed out
    TaskTimedOut { task_id: TaskId },
    /// Tasks promoted to ready
    TasksPromoted { task_ids: Vec<TaskId> },
    /// Deliberation session started
    DeliberationStarted {
        session_id: String,
        task_id: TaskId,
        experts: Vec<ExpertType>,
    },
    /// Expert opinion submitted
    ExpertOpinionSubmitted {
        session_id: String,
        expert: ExpertType,
        confidence: f32,
    },
    /// Consensus reached
    ConsensusReached {
        session_id: String,
        confidence: f32,
        expert_count: usize,
    },
    /// Consensus failed
    ConsensusFailed { session_id: String, reason: String },
}

/// The main orchestrator
pub struct Orchestrator {
    /// Scheduler
    scheduler: Arc<Scheduler>,
    /// Hybrid logical clock
    hlc: Arc<HybridLogicalClock>,
    /// Write-ahead log
    wal: Option<Arc<WriteAheadLog>>,
    /// Observability system
    observability: Arc<ObservabilitySystem>,
    /// Failure domains
    failure_domains: Arc<FailureDomains>,
    /// Deliberation router for multi-agent consensus
    deliberation: RwLock<DeliberationRouter>,
    /// Registered agents
    agents: RwLock<HashMap<AgentId, AgentAuth>>,
    /// Running flag
    running: Arc<RwLock<bool>>,
    /// Event sender
    event_tx: Option<mpsc::UnboundedSender<OrchestratorEvent>>,
    /// Public access to config
    pub config: OrchestratorConfig,
}

impl Orchestrator {
    /// Create a new orchestrator
    pub fn new(config: OrchestratorConfig) -> Result<Self, OrchestratorError> {
        let hlc = Arc::new(HybridLogicalClock::new(config.node_id));

        let wal = if config.enable_wal {
            Some(Arc::new(
                WriteAheadLog::new(config.wal_dir.join("tasks.wal"), hlc.clone())
                    .map_err(|e| OrchestratorError::WALError(e.to_string()))?,
            ))
        } else {
            None
        };

        Ok(Self {
            scheduler: Arc::new(Scheduler::new(config.scheduler.clone())),
            hlc,
            wal,
            observability: Arc::new(ObservabilitySystem::new()),
            failure_domains: Arc::new(FailureDomains::with_defaults()),
            deliberation: RwLock::new(DeliberationRouter::new()),
            agents: RwLock::new(HashMap::new()),
            running: Arc::new(RwLock::new(false)),
            event_tx: None,
            config,
        })
    }

    /// Set event channel for notifications
    pub fn with_event_channel(mut self, tx: mpsc::UnboundedSender<OrchestratorEvent>) -> Self {
        self.event_tx = Some(tx);
        self
    }

    /// Register an agent
    pub fn register_agent(&self, name: &str, roles: Vec<String>) -> (AgentAuth, String) {
        let (auth, api_key) = AgentAuth::new(name, roles);
        let agent_id = auth.agent_id.clone();

        let mut agents = self.agents.write().unwrap();
        agents.insert(agent_id, auth.clone());

        (auth, api_key)
    }

    /// Get agent by ID
    pub fn get_agent(&self, agent_id: &str) -> Option<AgentAuth> {
        let agents = self.agents.read().unwrap();
        agents.get(agent_id).cloned()
    }

    /// Create a new task
    pub fn create_task(&self, builder: TaskBuilder) -> Result<TaskId, OrchestratorError> {
        let mut task = builder.build();

        // Register task
        task.fsm
            .transition(TaskEvent::Register)
            .map_err(|e| OrchestratorError::TransitionError(e.to_string()))?;

        // Log to WAL
        if let Some(wal) = &self.wal {
            wal.append(WALOperation::TaskCreate {
                task_id: task.id.clone(),
                task_data: serde_json::to_value(&task).unwrap_or_default(),
            })
            .map_err(|e| OrchestratorError::WALError(e.to_string()))?;
        }

        // Check if dependencies are already satisfied
        if task.dependencies.is_empty() {
            task.fsm
                .transition(TaskEvent::DependenciesComplete)
                .map_err(|e| OrchestratorError::TransitionError(e.to_string()))?;
        }

        let task_id = task.id.clone();
        self.scheduler
            .add_task(task)
            .map_err(|e| OrchestratorError::SchedulerError(e.to_string()))?;

        Ok(task_id)
    }

    /// Create a plan (task with subtasks)
    pub fn create_plan(
        &self,
        name: &str,
        description: &str,
        subtasks: Vec<TaskBuilder>,
    ) -> Result<TaskId, OrchestratorError> {
        // Create parent plan task
        let plan_task = TaskBuilder::new(name)
            .description(description)
            .task_type(TaskType::Plan)
            .priority(TaskPriority::High);

        let plan_id = self.create_task(plan_task)?;

        // Create subtasks with dependencies
        let mut prev_task_id: Option<TaskId> = None;

        for mut builder in subtasks.into_iter() {
            // Set parent
            builder = builder.parent(plan_id.clone());

            // Chain dependencies (each task depends on previous)
            if let Some(prev_id) = &prev_task_id {
                builder = builder.depends_on(prev_id.clone());
            }

            let task_id = self.create_task(builder)?;
            prev_task_id = Some(task_id);
        }

        Ok(plan_id)
    }

    /// Claim a task
    pub fn claim_task(
        &self,
        task_id: &str,
        agent_id: &str,
    ) -> Result<ClaimToken, OrchestratorError> {
        // Check circuit breaker
        if let Some(domain) = self.failure_domains.get("task_claiming")
            && !domain.circuit_breaker.allow()
        {
            return Err(OrchestratorError::CircuitOpen("task_claiming".to_string()));
        }

        let result = self
            .scheduler
            .claim_task(task_id, agent_id)
            .map_err(|e| OrchestratorError::SchedulerError(e.to_string()));

        // Record success/failure for circuit breaker
        if let Some(domain) = self.failure_domains.get("task_claiming") {
            match &result {
                Ok(_) => domain.circuit_breaker.record_success(),
                Err(_) => domain.circuit_breaker.record_failure(),
            }
        }

        // Log to WAL
        if let (Ok(token), Some(wal)) = (&result, &self.wal) {
            let _ = wal.append(WALOperation::TaskClaim {
                task_id: task_id.to_string(),
                agent_id: agent_id.to_string(),
                claim_token: token.token.clone(),
                fencing_token: self
                    .scheduler
                    .get_task(task_id)
                    .map(|t| t.fencing_token())
                    .unwrap_or(0),
            });
        }

        // Emit event
        if result.is_ok() {
            self.emit_event(OrchestratorEvent::TaskStateChanged {
                task_id: task_id.to_string(),
                old_state: TaskState::Ready,
                new_state: TaskState::Claimed,
            });
        }

        result
    }

    /// Start task execution
    pub fn start_task(&self, task_id: &str, agent_id: &str) -> Result<(), OrchestratorError> {
        self.scheduler
            .start_task(task_id, agent_id)
            .map_err(|e| OrchestratorError::SchedulerError(e.to_string()))?;

        // Log to WAL
        if let Some(wal) = &self.wal {
            let _ = wal.append(WALOperation::TaskStateChange {
                task_id: task_id.to_string(),
                from_state: "CLAIMED".to_string(),
                to_state: "IN_PROGRESS".to_string(),
                fencing_token: self
                    .scheduler
                    .get_task(task_id)
                    .map(|t| t.fencing_token())
                    .unwrap_or(0),
            });
        }

        self.emit_event(OrchestratorEvent::TaskStateChanged {
            task_id: task_id.to_string(),
            old_state: TaskState::Claimed,
            new_state: TaskState::InProgress,
        });

        Ok(())
    }

    /// Complete a task
    pub fn complete_task(
        &self,
        task_id: &str,
        agent_id: &str,
        result: serde_json::Value,
    ) -> Result<(), OrchestratorError> {
        self.scheduler
            .complete_task(task_id, agent_id, result.clone())
            .map_err(|e| OrchestratorError::SchedulerError(e.to_string()))?;

        // Update agent reputation
        if let Some(mut agent) = self.get_agent(agent_id) {
            agent.update_reputation(true, false);
            let mut agents = self.agents.write().unwrap();
            agents.insert(agent_id.to_string(), agent);
        }

        // Log to WAL
        if let Some(wal) = &self.wal {
            let _ = wal.append(WALOperation::TaskComplete {
                task_id: task_id.to_string(),
                agent_id: agent_id.to_string(),
                result: result.clone(),
            });
        }

        // Clear observability tracking
        self.observability
            .livelock_detector
            .clear_task(&task_id.to_string());
        self.observability
            .zombie_detector
            .clear_task(&task_id.to_string());

        self.emit_event(OrchestratorEvent::TaskCompleted {
            task_id: task_id.to_string(),
            result,
        });

        Ok(())
    }

    /// Fail a task
    pub fn fail_task(
        &self,
        task_id: &str,
        agent_id: &str,
        error: &str,
        can_retry: bool,
    ) -> Result<TaskState, OrchestratorError> {
        let new_state = self
            .scheduler
            .fail_task(task_id, agent_id, error, can_retry)
            .map_err(|e| OrchestratorError::SchedulerError(e.to_string()))?;

        // Update agent reputation
        if let Some(mut agent) = self.get_agent(agent_id) {
            agent.update_reputation(false, false);
            let mut agents = self.agents.write().unwrap();
            agents.insert(agent_id.to_string(), agent);
        }

        // Record for cascade detection
        if let Some(task) = self.scheduler.get_task(task_id) {
            let deps: Vec<_> = task
                .dependencies
                .iter()
                .map(|d| d.task_id.clone())
                .collect();
            self.observability.cascade_detector.record_failure(
                task_id.to_string(),
                error.to_string(),
                deps,
            );
        }

        // Log to WAL
        if let Some(wal) = &self.wal {
            let _ = wal.append(WALOperation::TaskFail {
                task_id: task_id.to_string(),
                agent_id: agent_id.to_string(),
                error: error.to_string(),
            });
        }

        self.emit_event(OrchestratorEvent::TaskFailed {
            task_id: task_id.to_string(),
            error: error.to_string(),
        });

        Ok(new_state)
    }

    /// Record heartbeat
    pub fn heartbeat(
        &self,
        task_id: &str,
        agent_id: &str,
        progress_hash: Option<String>,
    ) -> Result<(), OrchestratorError> {
        self.scheduler
            .heartbeat(task_id, agent_id, progress_hash.clone())
            .map_err(|e| OrchestratorError::SchedulerError(e.to_string()))?;

        // Track for zombie detection
        if let Some(hash) = progress_hash {
            self.observability
                .zombie_detector
                .record_progress(task_id.to_string(), hash);
        }

        Ok(())
    }

    /// Get next task for an agent
    pub fn get_next_task(&self, agent_id: &str) -> Result<Option<TaskId>, OrchestratorError> {
        self.scheduler
            .get_next_task(agent_id)
            .map_err(|e| OrchestratorError::SchedulerError(e.to_string()))
    }

    /// Get task by ID
    pub fn get_task(&self, task_id: &str) -> Option<Task> {
        self.scheduler.get_task(task_id)
    }

    /// Get all tasks
    pub fn get_all_tasks(&self) -> HashMap<TaskId, Task> {
        self.scheduler.get_all_tasks()
    }

    /// Get scheduler statistics
    pub fn stats(&self) -> SchedulerStats {
        self.scheduler.stats()
    }

    /// Run observability checks
    pub fn run_observability_check(&self) -> ObservabilityReport {
        let tasks = self.scheduler.get_all_tasks();
        let report = self.observability.check_all(&tasks);

        if report.has_issues() {
            self.emit_event(OrchestratorEvent::ObservabilityIssue {
                report: report.clone(),
            });
        }

        report
    }

    /// Run timeout checks
    pub fn run_timeout_check(&self) -> Vec<TaskId> {
        let timed_out = self.scheduler.check_timeouts();

        for task_id in &timed_out {
            // Update agent reputation for abandonment
            if let Some(task) = self.scheduler.get_task(task_id)
                && let Some(owner) = task.owner()
                && let Some(mut agent) = self.get_agent(owner)
            {
                agent.update_reputation(false, true);
                let mut agents = self.agents.write().unwrap();
                agents.insert(owner.to_string(), agent);
            }

            self.emit_event(OrchestratorEvent::TaskTimedOut {
                task_id: task_id.clone(),
            });
        }

        timed_out
    }

    /// Run dependency checks
    pub fn run_dependency_check(&self) -> Vec<TaskId> {
        let promoted = self.scheduler.check_dependencies();

        if !promoted.is_empty() {
            self.emit_event(OrchestratorEvent::TasksPromoted {
                task_ids: promoted.clone(),
            });
        }

        promoted
    }

    /// Emit an event
    fn emit_event(&self, event: OrchestratorEvent) {
        if let Some(tx) = &self.event_tx {
            let _ = tx.send(event);
        }
    }

    // ==================== Deliberation Methods ====================

    /// Start a deliberation session for a task
    ///
    /// This is called automatically when a Deliberation task is claimed,
    /// or can be called manually to deliberate on any task.
    pub fn start_deliberation(&self, task_id: &str) -> Result<String, OrchestratorError> {
        let task = self.scheduler.get_task(task_id).ok_or_else(|| {
            OrchestratorError::SchedulerError(format!("Task {} not found", task_id))
        })?;

        let mut deliberation = self.deliberation.write().unwrap();
        let session_id = deliberation
            .start_session(&task)
            .map_err(|e| OrchestratorError::DeliberationError(e.to_string()))?;

        // Get the session to emit event
        if let Some(session) = deliberation.get_session(&session_id) {
            let experts: Vec<_> = session.experts.iter().map(|(e, _)| *e).collect();

            self.emit_event(OrchestratorEvent::DeliberationStarted {
                session_id: session_id.clone(),
                task_id: task_id.to_string(),
                experts,
            });
        }

        Ok(session_id)
    }

    /// Submit an expert opinion to a deliberation session
    pub fn submit_expert_opinion(
        &self,
        session_id: &str,
        opinion: ExpertOpinion,
    ) -> Result<ConsensusStatus, OrchestratorError> {
        let expert = opinion.expert;
        let confidence = opinion.confidence;

        let mut deliberation = self.deliberation.write().unwrap();
        let status = deliberation
            .submit_opinion(session_id, opinion)
            .map_err(|e| OrchestratorError::DeliberationError(e.to_string()))?;

        self.emit_event(OrchestratorEvent::ExpertOpinionSubmitted {
            session_id: session_id.to_string(),
            expert,
            confidence,
        });

        // Handle consensus outcomes
        match status {
            ConsensusStatus::Reached => {
                if let Some(session) = deliberation.get_session(session_id)
                    && let Some(result) = &session.result
                {
                    self.emit_event(OrchestratorEvent::ConsensusReached {
                        session_id: session_id.to_string(),
                        confidence: result.confidence,
                        expert_count: result.expert_count,
                    });
                }
            }
            ConsensusStatus::Deadlock | ConsensusStatus::Timeout => {
                self.emit_event(OrchestratorEvent::ConsensusFailed {
                    session_id: session_id.to_string(),
                    reason: format!("{:?}", status),
                });
            }
            _ => {}
        }

        Ok(status)
    }

    /// Get deliberation session
    pub fn get_deliberation_session(&self, session_id: &str) -> Option<DeliberationSession> {
        let deliberation = self.deliberation.read().unwrap();
        deliberation.get_session(session_id).cloned()
    }

    /// Get pending experts for a deliberation session
    pub fn get_pending_experts(&self, session_id: &str) -> Vec<ExpertType> {
        let deliberation = self.deliberation.read().unwrap();
        deliberation.get_pending_experts(session_id)
    }

    /// Force conclude a deliberation session
    pub fn force_conclude_deliberation(
        &self,
        session_id: &str,
    ) -> Result<SynthesizedUnderstanding, OrchestratorError> {
        let mut deliberation = self.deliberation.write().unwrap();
        deliberation
            .force_conclude(session_id)
            .map_err(|e| OrchestratorError::DeliberationError(e.to_string()))
    }

    /// Create execution tasks from deliberation result
    pub fn create_tasks_from_deliberation(
        &self,
        session_id: &str,
    ) -> Result<Vec<TaskId>, OrchestratorError> {
        let deliberation = self.deliberation.read().unwrap();
        let task_builders = deliberation
            .create_execution_plan(session_id)
            .map_err(|e| OrchestratorError::DeliberationError(e.to_string()))?;
        drop(deliberation);

        let mut task_ids = Vec::new();
        for builder in task_builders {
            let task_id = self.create_task(builder)?;
            task_ids.push(task_id);
        }

        Ok(task_ids)
    }

    /// Convenience method: Run full deliberation flow
    ///
    /// This simulates the deliberation process with auto-generated opinions.
    /// In production, this would be replaced with actual LLM calls.
    pub async fn run_deliberation(&self, task_id: &str) -> Result<Vec<TaskId>, OrchestratorError> {
        // Start session
        let session_id = self.start_deliberation(task_id)?;

        // Get pending experts
        let experts = self.get_pending_experts(&session_id);

        // Simulate expert opinions (in production, these would come from LLM calls)
        for expert in experts {
            let opinion = ExpertOpinion::new(expert)
                .with_understanding(format!("Expert {:?} understands the task", expert))
                .with_approach(format!("Recommended approach from {:?}", expert))
                .with_confidence(0.85);

            let status = self.submit_expert_opinion(&session_id, opinion)?;

            if status == ConsensusStatus::Reached {
                break;
            }
        }

        // Create execution tasks
        self.create_tasks_from_deliberation(&session_id)
    }

    // ==================== End Deliberation Methods ====================

    /// Start the background loops
    pub async fn start(&self) {
        *self.running.write().unwrap() = true;

        let scheduler = self.scheduler.clone();
        let observability = self.observability.clone();
        let config = self.config.clone();

        // Spawn timeout checker
        let running = self.running.clone();
        let scheduler_clone = scheduler.clone();
        tokio::spawn(async move {
            let mut interval = interval(config.timeout_check_interval);
            loop {
                interval.tick().await;
                if !*running.read().unwrap() {
                    break;
                }
                scheduler_clone.check_timeouts();
            }
        });

        // Spawn dependency checker
        let running = self.running.clone();
        let scheduler_clone = scheduler.clone();
        tokio::spawn(async move {
            let mut interval = interval(config.dependency_check_interval);
            loop {
                interval.tick().await;
                if !*running.read().unwrap() {
                    break;
                }
                scheduler_clone.check_dependencies();
            }
        });

        // Spawn observability checker
        let running = self.running.clone();
        tokio::spawn(async move {
            let mut interval = interval(config.observability_interval);
            loop {
                interval.tick().await;
                if !*running.read().unwrap() {
                    break;
                }
                let tasks = scheduler.get_all_tasks();
                let report = observability.check_all(&tasks);
                if report.has_issues() {
                    tracing::warn!("Observability issues detected: {:?}", report);
                }
            }
        });
    }

    /// Stop the background loops
    pub fn stop(&self) {
        *self.running.write().unwrap() = false;
    }

    /// Check if running
    pub fn is_running(&self) -> bool {
        *self.running.read().unwrap()
    }

    /// Recover from write-ahead log
    pub async fn recover_from_wal(&self) -> Result<(), OrchestratorError> {
        let Some(wal) = &self.wal else {
            return Ok(());
        };

        // Read all entries from WAL
        // In a real implementation, we'd replay the operations
        tracing::info!("Recovering from WAL...");

        // For now, just sync and return
        wal.sync()
            .map_err(|e| OrchestratorError::WALError(e.to_string()))?;

        tracing::info!("WAL recovery complete");
        Ok(())
    }

    /// Run the orchestrator main loop
    pub async fn run(&self) {
        // Start background loops
        self.start().await;

        tracing::info!("Orchestrator running. Press Ctrl+C to stop.");

        // Wait for shutdown signal
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to listen for ctrl+c");

        tracing::info!("Shutting down orchestrator...");
        self.stop();
    }
}

/// Orchestrator errors
#[derive(Debug, Clone)]
pub enum OrchestratorError {
    SchedulerError(String),
    TransitionError(String),
    WALError(String),
    CircuitOpen(String),
    AgentNotFound(String),
    Unauthorized(String),
    DeliberationError(String),
}

impl std::fmt::Display for OrchestratorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OrchestratorError::SchedulerError(msg) => write!(f, "Scheduler error: {}", msg),
            OrchestratorError::TransitionError(msg) => write!(f, "Transition error: {}", msg),
            OrchestratorError::WALError(msg) => write!(f, "WAL error: {}", msg),
            OrchestratorError::CircuitOpen(name) => write!(f, "Circuit breaker open: {}", name),
            OrchestratorError::AgentNotFound(id) => write!(f, "Agent not found: {}", id),
            OrchestratorError::Unauthorized(msg) => write!(f, "Unauthorized: {}", msg),
            OrchestratorError::DeliberationError(msg) => write!(f, "Deliberation error: {}", msg),
        }
    }
}

impl std::error::Error for OrchestratorError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_orchestrator_basic() {
        let config = OrchestratorConfig {
            enable_wal: false, // Disable for tests
            ..Default::default()
        };

        let orchestrator = Orchestrator::new(config).unwrap();

        // Register agent
        let (agent, _api_key) =
            orchestrator.register_agent("test-agent", vec!["worker".to_string()]);

        // Create task
        let task_id = orchestrator
            .create_task(TaskBuilder::new("Test Task").description("A test"))
            .unwrap();

        // Claim
        let token = orchestrator.claim_task(&task_id, &agent.agent_id).unwrap();
        assert_eq!(token.agent_id, agent.agent_id);

        // Start
        orchestrator.start_task(&task_id, &agent.agent_id).unwrap();

        // Complete
        orchestrator
            .complete_task(&task_id, &agent.agent_id, serde_json::json!({"done": true}))
            .unwrap();

        // Verify
        let task = orchestrator.get_task(&task_id).unwrap();
        assert_eq!(task.state(), TaskState::Completed);
    }

    #[test]
    fn test_plan_with_subtasks() {
        let config = OrchestratorConfig {
            enable_wal: false,
            ..Default::default()
        };

        let orchestrator = Orchestrator::new(config).unwrap();

        let _plan_id = orchestrator
            .create_plan(
                "Implementation Plan",
                "Plan to implement feature",
                vec![
                    TaskBuilder::new("Design").task_type(TaskType::Plan),
                    TaskBuilder::new("Implement").task_type(TaskType::Implement),
                    TaskBuilder::new("Test").task_type(TaskType::Test),
                    TaskBuilder::new("Review").task_type(TaskType::Review),
                ],
            )
            .unwrap();

        let stats = orchestrator.stats();
        assert_eq!(stats.total_tasks, 5); // 1 plan + 4 subtasks
    }
}

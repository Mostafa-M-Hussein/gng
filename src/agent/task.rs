//! Task Node Definition
//!
//! Defines the Task structure stored in the graph database.

#![allow(dead_code)]

use super::fsm::{TaskFSM, TaskState};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// Unique task identifier
pub type TaskId = String;

/// Task priority levels
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
pub enum TaskPriority {
    Low = 0,
    #[default]
    Normal = 1,
    High = 2,
    Critical = 3,
}

/// Task type categorization
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskType {
    /// Planning/decomposition task
    Plan,
    /// Code implementation task
    Implement,
    /// Testing task
    Test,
    /// Code review task
    Review,
    /// Debugging task
    Debug,
    /// Research/exploration task
    Research,
    /// Data transformation task
    Transform,
    /// Multi-agent consensus/deliberation task
    /// Spawns multiple expert agents to validate understanding before execution
    Deliberation,
    /// Validation task - verify output correctness
    Validate,
    /// Generic/custom task
    Custom(String),
}

impl Default for TaskType {
    fn default() -> Self {
        TaskType::Custom("generic".to_string())
    }
}

/// Task execution result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskResult {
    /// Whether the task succeeded
    pub success: bool,
    /// Output data
    pub output: serde_json::Value,
    /// Error message if failed
    pub error: Option<String>,
    /// Execution metrics
    pub metrics: TaskMetrics,
}

/// Task execution metrics
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskMetrics {
    /// Total execution time in milliseconds
    pub duration_ms: u64,
    /// Number of retries
    pub retries: u32,
    /// Tokens consumed (for LLM tasks)
    pub tokens_used: Option<u64>,
    /// Custom metrics
    pub custom: HashMap<String, f64>,
}

/// Dependency relationship between tasks
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskDependency {
    /// ID of the task this depends on
    pub task_id: TaskId,
    /// Type of dependency
    pub dependency_type: DependencyType,
    /// Whether this dependency is satisfied
    pub satisfied: bool,
}

/// Types of dependencies
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DependencyType {
    /// Must complete before this task can start
    BlockedBy,
    /// This task's output is input to the dependent
    DataFlow,
    /// Soft dependency - preferred but not required
    Preferred,
}

/// A task in the task graph
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    /// Unique identifier
    pub id: TaskId,
    /// Human-readable name
    pub name: String,
    /// Detailed description
    pub description: String,
    /// Task type
    pub task_type: TaskType,
    /// Priority level
    pub priority: TaskPriority,
    /// Finite state machine
    pub fsm: TaskFSM,
    /// Input payload
    pub input: serde_json::Value,
    /// Output result (when completed)
    pub result: Option<TaskResult>,
    /// Dependencies on other tasks
    pub dependencies: Vec<TaskDependency>,
    /// Tasks that depend on this one
    pub dependents: Vec<TaskId>,
    /// Tags for filtering/grouping
    pub tags: Vec<String>,
    /// Custom metadata
    pub metadata: HashMap<String, serde_json::Value>,
    /// Creation timestamp
    pub created_at: u64,
    /// Last update timestamp
    pub updated_at: u64,
    /// Deadline (optional)
    pub deadline: Option<u64>,
    /// Parent task ID (for subtasks)
    pub parent_id: Option<TaskId>,
    /// Child task IDs
    pub children: Vec<TaskId>,
    /// Checkpoint data for recovery
    pub checkpoint: Option<serde_json::Value>,
    /// Version for optimistic locking
    pub version: u64,
}

impl Task {
    /// Create a new task
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        Self {
            id: Uuid::new_v4().to_string(),
            name: name.into(),
            description: description.into(),
            task_type: TaskType::default(),
            priority: TaskPriority::default(),
            fsm: TaskFSM::default(),
            input: serde_json::Value::Null,
            result: None,
            dependencies: Vec::new(),
            dependents: Vec::new(),
            tags: Vec::new(),
            metadata: HashMap::new(),
            created_at: now,
            updated_at: now,
            deadline: None,
            parent_id: None,
            children: Vec::new(),
            checkpoint: None,
            version: 1,
        }
    }

    /// Builder pattern: set task type
    pub fn with_type(mut self, task_type: TaskType) -> Self {
        self.task_type = task_type;
        self
    }

    /// Builder pattern: set priority
    pub fn with_priority(mut self, priority: TaskPriority) -> Self {
        self.priority = priority;
        self
    }

    /// Builder pattern: set input payload
    pub fn with_input(mut self, input: serde_json::Value) -> Self {
        self.input = input;
        self
    }

    /// Builder pattern: add dependency
    pub fn with_dependency(mut self, task_id: TaskId, dep_type: DependencyType) -> Self {
        self.dependencies.push(TaskDependency {
            task_id,
            dependency_type: dep_type,
            satisfied: false,
        });
        self
    }

    /// Builder pattern: add tag
    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    /// Builder pattern: set deadline
    pub fn with_deadline(mut self, deadline: u64) -> Self {
        self.deadline = Some(deadline);
        self
    }

    /// Builder pattern: set parent
    pub fn with_parent(mut self, parent_id: TaskId) -> Self {
        self.parent_id = Some(parent_id);
        self
    }

    /// Builder pattern: set max retries
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.fsm = TaskFSM::new(max_retries);
        self
    }

    /// Builder pattern: add metadata
    pub fn with_metadata(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.metadata.insert(key.into(), value);
        self
    }

    /// Get current state
    pub fn state(&self) -> TaskState {
        self.fsm.state
    }

    /// Get current owner
    pub fn owner(&self) -> Option<&str> {
        self.fsm.owner.as_deref()
    }

    /// Get fencing token
    pub fn fencing_token(&self) -> u64 {
        self.fsm.fencing_token
    }

    /// Check if all dependencies are satisfied
    pub fn dependencies_satisfied(&self) -> bool {
        self.dependencies.iter().all(|d| d.satisfied)
    }

    /// Mark a dependency as satisfied
    pub fn satisfy_dependency(&mut self, task_id: &str) -> bool {
        for dep in &mut self.dependencies {
            if dep.task_id == task_id {
                dep.satisfied = true;
                self.updated_at = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64;
                return true;
            }
        }
        false
    }

    /// Update the timestamp
    pub fn touch(&mut self) {
        self.updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        self.version += 1;
    }

    /// Save checkpoint data
    pub fn save_checkpoint(&mut self, data: serde_json::Value) {
        self.checkpoint = Some(data);
        self.touch();
    }

    /// Check if task is overdue
    pub fn is_overdue(&self) -> bool {
        match self.deadline {
            Some(deadline) => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64;
                now > deadline
            }
            None => false,
        }
    }

    /// Get time remaining until deadline (in ms)
    pub fn time_remaining(&self) -> Option<i64> {
        self.deadline.map(|deadline| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            deadline as i64 - now as i64
        })
    }

    /// Convert to Cypher properties map for FalkorDB
    pub fn to_cypher_properties(&self) -> String {
        format!(
            r#"{{
                id: '{}',
                name: '{}',
                description: '{}',
                task_type: '{}',
                priority: {},
                state: '{}',
                created_at: {},
                updated_at: {},
                version: {},
                fencing_token: {},
                retry_count: {}
            }}"#,
            self.id,
            self.name.replace('\'', "\\'"),
            self.description.replace('\'', "\\'"),
            serde_json::to_string(&self.task_type).unwrap_or_default(),
            self.priority as i32,
            self.state(),
            self.created_at,
            self.updated_at,
            self.version,
            self.fencing_token(),
            self.fsm.retry_count,
        )
    }
}

/// Builder for creating tasks with fluent API
pub struct TaskBuilder {
    task: Task,
}

impl TaskBuilder {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            task: Task::new(name, ""),
        }
    }

    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.task.description = desc.into();
        self
    }

    pub fn task_type(mut self, t: TaskType) -> Self {
        self.task.task_type = t;
        self
    }

    pub fn priority(mut self, p: TaskPriority) -> Self {
        self.task.priority = p;
        self
    }

    pub fn input(mut self, input: serde_json::Value) -> Self {
        self.task.input = input;
        self
    }

    pub fn depends_on(mut self, task_id: TaskId) -> Self {
        self.task.dependencies.push(TaskDependency {
            task_id,
            dependency_type: DependencyType::BlockedBy,
            satisfied: false,
        });
        self
    }

    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.task.tags.push(tag.into());
        self
    }

    pub fn deadline_ms(mut self, deadline: u64) -> Self {
        self.task.deadline = Some(deadline);
        self
    }

    pub fn parent(mut self, parent_id: TaskId) -> Self {
        self.task.parent_id = Some(parent_id);
        self
    }

    pub fn max_retries(mut self, n: u32) -> Self {
        self.task.fsm = TaskFSM::new(n);
        self
    }

    pub fn metadata(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.task.metadata.insert(key.into(), value);
        self
    }

    pub fn build(self) -> Task {
        self.task
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_task_creation() {
        let task = Task::new("Test Task", "A test task description")
            .with_type(TaskType::Implement)
            .with_priority(TaskPriority::High)
            .with_tag("test");

        assert_eq!(task.name, "Test Task");
        assert_eq!(task.task_type, TaskType::Implement);
        assert_eq!(task.priority, TaskPriority::High);
        assert!(task.tags.contains(&"test".to_string()));
        assert_eq!(task.state(), TaskState::Created);
    }

    #[test]
    fn test_task_builder() {
        let task = TaskBuilder::new("Builder Task")
            .description("Built with builder")
            .task_type(TaskType::Test)
            .priority(TaskPriority::Critical)
            .max_retries(5)
            .build();

        assert_eq!(task.name, "Builder Task");
        assert_eq!(task.fsm.max_retries, 5);
    }

    #[test]
    fn test_dependency_satisfaction() {
        let mut task = Task::new("Dependent Task", "Has dependencies")
            .with_dependency("task-1".to_string(), DependencyType::BlockedBy)
            .with_dependency("task-2".to_string(), DependencyType::BlockedBy);

        assert!(!task.dependencies_satisfied());

        task.satisfy_dependency("task-1");
        assert!(!task.dependencies_satisfied());

        task.satisfy_dependency("task-2");
        assert!(task.dependencies_satisfied());
    }
}

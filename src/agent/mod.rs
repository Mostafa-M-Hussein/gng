//! Agent Orchestration System
//!
//! A complete task graph orchestration system with:
//! - Layer 1: FSM-based state management
//! - Layer 2: Security (auth, claims, rate limiting)
//! - Layer 3: Consistency (fencing tokens, HLC, WAL)
//! - Layer 4: Resilience (circuit breakers, backoff, bulkheads)
//! - Layer 5: Observability (invariant checks, detectors)
//! - Deliberation: Multi-agent consensus routing

#[allow(dead_code)]
pub mod consistency;
pub mod deliberation;
#[allow(dead_code)]
pub mod fsm;
#[allow(dead_code)]
pub mod observability;
#[allow(dead_code)]
pub mod orchestrator;
#[allow(dead_code)]
pub mod resilience;
#[allow(dead_code)]
pub mod scheduler;
#[allow(dead_code)]
pub mod security;
pub mod task;

pub use deliberation::{
    ConsensusStatus, DeliberationRouter, DomainDetector, ExpertOpinion, ExpertSelector,
};
pub use observability::{CascadeDetector, InvariantChecker, LivelockDetector};
pub use orchestrator::Orchestrator;
pub use task::{Task, TaskPriority, TaskType};

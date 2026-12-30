//! Deliberation Routing System
//!
//! Multi-agent consensus pattern for validating understanding before execution.
//! Flow: Command → Router → Expert(s) → Critic → Consensus Check → Execute

#![allow(dead_code)]

use super::task::{Task, TaskBuilder, TaskId, TaskPriority, TaskType};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

/// Expert agent types available for deliberation
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpertType {
    /// Software architecture expert
    Architect,
    /// Security specialist
    Security,
    /// Database expert
    Database,
    /// API design expert
    Api,
    /// Performance optimization expert
    Performance,
    /// Testing specialist
    Testing,
    /// DevOps/Infrastructure expert
    DevOps,
    /// UI/UX expert
    UiUx,
    /// Code review expert
    CodeReview,
    /// Documentation expert
    Documentation,
    /// Domain-specific expert (custom)
    Domain(u32), // ID for custom domains
    /// Critic - challenges all proposals
    Critic,
    /// Synthesizer - combines expert opinions
    Synthesizer,
}

impl ExpertType {
    /// Get human-readable name
    pub fn name(&self) -> &'static str {
        match self {
            ExpertType::Architect => "Software Architect",
            ExpertType::Security => "Security Expert",
            ExpertType::Database => "Database Expert",
            ExpertType::Api => "API Designer",
            ExpertType::Performance => "Performance Engineer",
            ExpertType::Testing => "Testing Specialist",
            ExpertType::DevOps => "DevOps Engineer",
            ExpertType::UiUx => "UI/UX Designer",
            ExpertType::CodeReview => "Code Reviewer",
            ExpertType::Documentation => "Documentation Expert",
            ExpertType::Domain(_) => "Domain Expert",
            ExpertType::Critic => "Critic",
            ExpertType::Synthesizer => "Synthesizer",
        }
    }

    /// Get the expertise domains this expert covers
    pub fn domains(&self) -> Vec<&'static str> {
        match self {
            ExpertType::Architect => vec![
                "architecture",
                "design",
                "patterns",
                "scalability",
                "structure",
            ],
            ExpertType::Security => vec![
                "security",
                "auth",
                "encryption",
                "vulnerabilities",
                "access",
            ],
            ExpertType::Database => {
                vec!["database", "sql", "queries", "schema", "migration", "orm"]
            }
            ExpertType::Api => vec!["api", "rest", "graphql", "endpoints", "http", "grpc"],
            ExpertType::Performance => {
                vec!["performance", "optimization", "speed", "memory", "cache"]
            }
            ExpertType::Testing => {
                vec!["test", "testing", "unit", "integration", "e2e", "coverage"]
            }
            ExpertType::DevOps => vec![
                "deploy",
                "ci",
                "cd",
                "docker",
                "kubernetes",
                "infrastructure",
            ],
            ExpertType::UiUx => vec![
                "ui",
                "ux",
                "frontend",
                "design",
                "accessibility",
                "component",
            ],
            ExpertType::CodeReview => {
                vec!["review", "quality", "refactor", "clean", "maintainability"]
            }
            ExpertType::Documentation => {
                vec!["docs", "documentation", "readme", "api-docs", "comments"]
            }
            ExpertType::Domain(_) => vec![],
            ExpertType::Critic => vec![], // Critic reviews everything
            ExpertType::Synthesizer => vec![], // Synthesizer combines everything
        }
    }
}

/// Knowledge domain detected from task content
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Domain {
    /// Domain name
    pub name: String,
    /// Confidence score (0.0 - 1.0)
    pub confidence: f32,
    /// Keywords that triggered this domain
    pub keywords: Vec<String>,
}

impl PartialEq for Domain {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Eq for Domain {}

impl std::hash::Hash for Domain {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

/// Domain detector - analyzes task to identify relevant domains
pub struct DomainDetector {
    /// Keyword to domain mappings
    keyword_map: HashMap<String, Vec<String>>,
    /// Minimum confidence threshold
    min_confidence: f32,
}

impl Default for DomainDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl DomainDetector {
    pub fn new() -> Self {
        let mut keyword_map = HashMap::new();

        // Architecture keywords
        for kw in [
            "architect",
            "design",
            "pattern",
            "structure",
            "module",
            "layer",
            "component",
            "system",
            "microservice",
            "monolith",
        ] {
            keyword_map
                .entry(kw.to_string())
                .or_insert_with(Vec::new)
                .push("architecture".to_string());
        }

        // Security keywords
        for kw in [
            "security",
            "auth",
            "authentication",
            "authorization",
            "encrypt",
            "password",
            "token",
            "jwt",
            "oauth",
            "vulnerability",
            "attack",
            "injection",
            "xss",
            "csrf",
        ] {
            keyword_map
                .entry(kw.to_string())
                .or_insert_with(Vec::new)
                .push("security".to_string());
        }

        // Database keywords
        for kw in [
            "database",
            "db",
            "sql",
            "query",
            "table",
            "schema",
            "migration",
            "index",
            "orm",
            "postgres",
            "mysql",
            "mongo",
            "redis",
            "join",
            "transaction",
        ] {
            keyword_map
                .entry(kw.to_string())
                .or_insert_with(Vec::new)
                .push("database".to_string());
        }

        // API keywords
        for kw in [
            "api",
            "rest",
            "graphql",
            "endpoint",
            "route",
            "http",
            "request",
            "response",
            "grpc",
            "websocket",
            "swagger",
            "openapi",
        ] {
            keyword_map
                .entry(kw.to_string())
                .or_insert_with(Vec::new)
                .push("api".to_string());
        }

        // Performance keywords
        for kw in [
            "performance",
            "optimize",
            "speed",
            "slow",
            "fast",
            "cache",
            "memory",
            "cpu",
            "latency",
            "throughput",
            "benchmark",
            "profile",
        ] {
            keyword_map
                .entry(kw.to_string())
                .or_insert_with(Vec::new)
                .push("performance".to_string());
        }

        // Testing keywords
        for kw in [
            "test",
            "testing",
            "unit",
            "integration",
            "e2e",
            "mock",
            "stub",
            "coverage",
            "assert",
            "spec",
            "fixture",
        ] {
            keyword_map
                .entry(kw.to_string())
                .or_insert_with(Vec::new)
                .push("testing".to_string());
        }

        // DevOps keywords
        for kw in [
            "deploy",
            "deployment",
            "ci",
            "cd",
            "pipeline",
            "docker",
            "kubernetes",
            "k8s",
            "container",
            "infrastructure",
            "terraform",
            "ansible",
        ] {
            keyword_map
                .entry(kw.to_string())
                .or_insert_with(Vec::new)
                .push("devops".to_string());
        }

        // UI/UX keywords
        for kw in [
            "ui",
            "ux",
            "frontend",
            "component",
            "button",
            "form",
            "style",
            "css",
            "layout",
            "responsive",
            "accessibility",
            "a11y",
        ] {
            keyword_map
                .entry(kw.to_string())
                .or_insert_with(Vec::new)
                .push("uiux".to_string());
        }

        Self {
            keyword_map,
            min_confidence: 0.1,
        }
    }

    /// Detect domains from task content
    pub fn detect(&self, task: &Task) -> Vec<Domain> {
        let text = format!(
            "{} {} {}",
            task.name.to_lowercase(),
            task.description.to_lowercase(),
            task.input.to_string().to_lowercase()
        );

        let mut domain_scores: HashMap<String, (f32, Vec<String>)> = HashMap::new();
        let words: Vec<&str> = text.split_whitespace().collect();
        let _total_words = words.len().max(1) as f32;

        for word in words {
            // Check exact match
            if let Some(domains) = self.keyword_map.get(word) {
                for domain in domains {
                    let entry = domain_scores
                        .entry(domain.clone())
                        .or_insert((0.0, Vec::new()));
                    entry.0 += 1.0;
                    if !entry.1.contains(&word.to_string()) {
                        entry.1.push(word.to_string());
                    }
                }
            }

            // Check partial match (for compound words)
            for (keyword, domains) in &self.keyword_map {
                if word.contains(keyword) && word != keyword {
                    for domain in domains {
                        let entry = domain_scores
                            .entry(domain.clone())
                            .or_insert((0.0, Vec::new()));
                        entry.0 += 0.5; // Partial match gets half score
                        if !entry.1.contains(&word.to_string()) {
                            entry.1.push(word.to_string());
                        }
                    }
                }
            }
        }

        // Convert to domains with normalized confidence
        let max_score = domain_scores
            .values()
            .map(|(s, _)| *s)
            .fold(0.0f32, f32::max);

        domain_scores
            .into_iter()
            .filter_map(|(name, (score, keywords))| {
                let confidence = if max_score > 0.0 {
                    score / max_score
                } else {
                    0.0
                };

                if confidence >= self.min_confidence {
                    Some(Domain {
                        name,
                        confidence,
                        keywords,
                    })
                } else {
                    None
                }
            })
            .collect()
    }
}

/// Expert selection strategy
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionStrategy {
    /// Select all matching experts
    All,
    /// Select top N experts by relevance
    TopN(usize),
    /// Select at least one expert, plus critic
    MinimumWithCritic,
    /// Custom threshold-based selection
    Threshold(u8), // Minimum confidence percentage (0-100)
}

/// Expert selector - chooses which experts to involve in deliberation
pub struct ExpertSelector {
    /// Available experts
    available_experts: Vec<ExpertType>,
    /// Selection strategy
    strategy: SelectionStrategy,
    /// Always include critic
    always_include_critic: bool,
    /// Always include synthesizer for multi-expert deliberations
    include_synthesizer_threshold: usize,
}

impl Default for ExpertSelector {
    fn default() -> Self {
        Self {
            available_experts: vec![
                ExpertType::Architect,
                ExpertType::Security,
                ExpertType::Database,
                ExpertType::Api,
                ExpertType::Performance,
                ExpertType::Testing,
                ExpertType::DevOps,
                ExpertType::UiUx,
                ExpertType::CodeReview,
                ExpertType::Documentation,
            ],
            strategy: SelectionStrategy::MinimumWithCritic,
            always_include_critic: true,
            include_synthesizer_threshold: 2,
        }
    }
}

impl ExpertSelector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_strategy(mut self, strategy: SelectionStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    pub fn with_critic(mut self, include: bool) -> Self {
        self.always_include_critic = include;
        self
    }

    /// Select experts based on detected domains
    pub fn select(&self, domains: &[Domain]) -> Vec<(ExpertType, f32)> {
        let mut selected: Vec<(ExpertType, f32)> = Vec::new();

        // Score each expert based on domain overlap
        for expert in &self.available_experts {
            let expert_domains: HashSet<_> = expert.domains().into_iter().collect();

            let mut total_score = 0.0;
            let mut match_count = 0;

            for domain in domains {
                if expert_domains.contains(domain.name.as_str()) {
                    total_score += domain.confidence;
                    match_count += 1;
                }
            }

            if match_count > 0 {
                // Average confidence across matching domains
                let avg_score = total_score / match_count as f32;
                selected.push((*expert, avg_score));
            }
        }

        // Sort by score descending
        selected.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        // Apply selection strategy
        let mut result = match self.strategy {
            SelectionStrategy::All => selected,
            SelectionStrategy::TopN(n) => selected.into_iter().take(n).collect(),
            SelectionStrategy::MinimumWithCritic => {
                if selected.is_empty() {
                    // Default to architect if no domain matches
                    vec![(ExpertType::Architect, 0.5)]
                } else {
                    selected.into_iter().take(3).collect()
                }
            }
            SelectionStrategy::Threshold(min_pct) => {
                let threshold = min_pct as f32 / 100.0;
                selected
                    .into_iter()
                    .filter(|(_, score)| *score >= threshold)
                    .collect()
            }
        };

        // Add critic if configured
        if self.always_include_critic && !result.iter().any(|(e, _)| *e == ExpertType::Critic) {
            result.push((ExpertType::Critic, 1.0));
        }

        // Add synthesizer for multi-expert deliberations
        if result.len() >= self.include_synthesizer_threshold
            && !result.iter().any(|(e, _)| *e == ExpertType::Synthesizer)
        {
            result.push((ExpertType::Synthesizer, 1.0));
        }

        result
    }
}

/// Expert opinion/response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpertOpinion {
    /// Expert type
    pub expert: ExpertType,
    /// Understanding of the task (what they think needs to be done)
    pub understanding: String,
    /// Proposed approach
    pub approach: String,
    /// Concerns or risks identified
    pub concerns: Vec<String>,
    /// Confidence level (0.0 - 1.0)
    pub confidence: f32,
    /// Questions for clarification
    pub questions: Vec<String>,
    /// Agreement with previous opinions
    pub agreements: HashMap<String, bool>,
    /// Timestamp
    pub timestamp: u64,
}

impl ExpertOpinion {
    pub fn new(expert: ExpertType) -> Self {
        Self {
            expert,
            understanding: String::new(),
            approach: String::new(),
            concerns: Vec::new(),
            confidence: 0.0,
            questions: Vec::new(),
            agreements: HashMap::new(),
            timestamp: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
        }
    }

    pub fn with_understanding(mut self, understanding: impl Into<String>) -> Self {
        self.understanding = understanding.into();
        self
    }

    pub fn with_approach(mut self, approach: impl Into<String>) -> Self {
        self.approach = approach.into();
        self
    }

    pub fn with_concern(mut self, concern: impl Into<String>) -> Self {
        self.concerns.push(concern.into());
        self
    }

    pub fn with_confidence(mut self, confidence: f32) -> Self {
        self.confidence = confidence.clamp(0.0, 1.0);
        self
    }

    pub fn with_question(mut self, question: impl Into<String>) -> Self {
        self.questions.push(question.into());
        self
    }

    pub fn agree_with(mut self, expert_id: impl Into<String>, agrees: bool) -> Self {
        self.agreements.insert(expert_id.into(), agrees);
        self
    }
}

/// Consensus status
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConsensusStatus {
    /// Still gathering opinions
    InProgress,
    /// Consensus reached
    Reached,
    /// Disagreement - needs more deliberation
    Disagreement,
    /// Deadlock - experts can't agree
    Deadlock,
    /// Timeout - took too long
    Timeout,
}

/// Consensus tracker - monitors agreement across experts
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsensusTracker {
    /// Required confidence threshold (0.0 - 1.0)
    pub confidence_threshold: f32,
    /// Required agreement percentage (0.0 - 1.0)
    pub agreement_threshold: f32,
    /// Maximum deliberation rounds
    pub max_rounds: u32,
    /// Current round
    pub current_round: u32,
    /// Opinions collected per round
    pub opinions: Vec<Vec<ExpertOpinion>>,
    /// Overall confidence score
    pub overall_confidence: f32,
    /// Agreement matrix (expert pairs). Skipped for serialisation —
    /// HashMap with tuple key isn't JSON-friendly; rebuilt lazily as needed.
    #[serde(skip)]
    pub agreement_matrix: HashMap<(String, String), bool>,
}

impl Default for ConsensusTracker {
    fn default() -> Self {
        Self {
            confidence_threshold: 0.8,
            agreement_threshold: 0.75,
            max_rounds: 3,
            current_round: 0,
            opinions: Vec::new(),
            overall_confidence: 0.0,
            agreement_matrix: HashMap::new(),
        }
    }
}

impl ConsensusTracker {
    pub fn new(confidence_threshold: f32, agreement_threshold: f32) -> Self {
        Self {
            confidence_threshold,
            agreement_threshold,
            ..Default::default()
        }
    }

    /// Start a new deliberation round
    pub fn start_round(&mut self) {
        self.current_round += 1;
        self.opinions.push(Vec::new());
    }

    /// Add an opinion to the current round
    pub fn add_opinion(&mut self, opinion: ExpertOpinion) {
        if let Some(round) = self.opinions.last_mut() {
            // Update agreement matrix
            for (expert_id, agrees) in &opinion.agreements {
                let key = (format!("{:?}", opinion.expert), expert_id.clone());
                self.agreement_matrix.insert(key, *agrees);
            }
            round.push(opinion);
        }
    }

    /// Calculate current consensus status
    pub fn check_consensus(&mut self) -> ConsensusStatus {
        if self.current_round > self.max_rounds {
            return ConsensusStatus::Timeout;
        }

        let Some(current_opinions) = self.opinions.last() else {
            return ConsensusStatus::InProgress;
        };

        if current_opinions.is_empty() {
            return ConsensusStatus::InProgress;
        }

        // Calculate average confidence
        let total_confidence: f32 = current_opinions.iter().map(|o| o.confidence).sum();
        self.overall_confidence = total_confidence / current_opinions.len() as f32;

        // Calculate agreement rate
        let total_agreements = self.agreement_matrix.values().filter(|&&v| v).count();
        let total_pairs = self.agreement_matrix.len();
        let agreement_rate = if total_pairs > 0 {
            total_agreements as f32 / total_pairs as f32
        } else {
            1.0 // If no explicit agreements tracked, assume consensus
        };

        // Check for unresolved questions
        let has_questions = current_opinions.iter().any(|o| !o.questions.is_empty());

        // Check for major concerns
        let major_concerns: Vec<_> = current_opinions
            .iter()
            .flat_map(|o| o.concerns.iter())
            .collect();

        // Decision logic
        if self.overall_confidence >= self.confidence_threshold
            && agreement_rate >= self.agreement_threshold
            && !has_questions
        {
            ConsensusStatus::Reached
        } else if agreement_rate < 0.3 && self.current_round >= 2 {
            ConsensusStatus::Deadlock
        } else if has_questions
            || !major_concerns.is_empty()
            || agreement_rate < self.agreement_threshold
        {
            ConsensusStatus::Disagreement
        } else {
            ConsensusStatus::InProgress
        }
    }

    /// Get synthesized understanding from all experts
    pub fn synthesize(&self) -> Option<SynthesizedUnderstanding> {
        let all_opinions: Vec<_> = self.opinions.iter().flatten().collect();

        if all_opinions.is_empty() {
            return None;
        }

        // Find the most confident understanding
        let best_understanding = all_opinions
            .iter()
            .max_by(|a, b| a.confidence.partial_cmp(&b.confidence).unwrap())
            .map(|o| o.understanding.clone())
            .unwrap_or_default();

        // Collect all unique approaches
        let approaches: Vec<_> = all_opinions
            .iter()
            .map(|o| o.approach.clone())
            .filter(|a| !a.is_empty())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        // Collect all concerns
        let concerns: Vec<_> = all_opinions
            .iter()
            .flat_map(|o| o.concerns.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        // Collect unresolved questions
        let questions: Vec<_> = all_opinions
            .iter()
            .flat_map(|o| o.questions.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        Some(SynthesizedUnderstanding {
            understanding: best_understanding,
            approaches,
            concerns,
            unresolved_questions: questions,
            confidence: self.overall_confidence,
            expert_count: all_opinions
                .iter()
                .map(|o| o.expert)
                .collect::<HashSet<_>>()
                .len(),
            rounds: self.current_round,
        })
    }
}

/// Synthesized understanding from all experts
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SynthesizedUnderstanding {
    /// Combined understanding of the task
    pub understanding: String,
    /// Proposed approaches (may be multiple)
    pub approaches: Vec<String>,
    /// All identified concerns
    pub concerns: Vec<String>,
    /// Unresolved questions
    pub unresolved_questions: Vec<String>,
    /// Overall confidence
    pub confidence: f32,
    /// Number of experts consulted
    pub expert_count: usize,
    /// Number of deliberation rounds
    pub rounds: u32,
}

/// Deliberation session state
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionState {
    /// Initial state
    Created,
    /// Detecting domains
    AnalyzingDomains,
    /// Selecting experts
    SelectingExperts,
    /// Gathering expert opinions
    Deliberating,
    /// Checking consensus
    CheckingConsensus,
    /// Consensus reached, ready to execute
    Ready,
    /// Requesting user clarification
    AwaitingClarification,
    /// Failed to reach consensus
    Failed,
    /// Completed
    Completed,
}

/// A deliberation session
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeliberationSession {
    /// Session ID
    pub id: String,
    /// Original task
    pub task_id: TaskId,
    /// Current state
    pub state: SessionState,
    /// Detected domains
    pub domains: Vec<Domain>,
    /// Selected experts
    pub experts: Vec<(ExpertType, f32)>,
    /// Consensus tracker
    pub consensus: ConsensusTracker,
    /// Created timestamp
    pub created_at: u64,
    /// Last update timestamp
    pub updated_at: u64,
    /// Synthesized result
    pub result: Option<SynthesizedUnderstanding>,
    /// Error message if failed
    pub error: Option<String>,
}

impl DeliberationSession {
    pub fn new(task_id: TaskId) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        Self {
            id: uuid::Uuid::new_v4().to_string(),
            task_id,
            state: SessionState::Created,
            domains: Vec::new(),
            experts: Vec::new(),
            consensus: ConsensusTracker::default(),
            created_at: now,
            updated_at: now,
            result: None,
            error: None,
        }
    }

    fn touch(&mut self) {
        self.updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
    }

    pub fn transition(&mut self, new_state: SessionState) {
        self.state = new_state;
        self.touch();
    }
}

/// Main deliberation router
pub struct DeliberationRouter {
    /// Domain detector
    domain_detector: DomainDetector,
    /// Expert selector
    expert_selector: ExpertSelector,
    /// Active sessions
    sessions: HashMap<String, DeliberationSession>,
    /// Consensus configuration
    confidence_threshold: f32,
    agreement_threshold: f32,
    max_rounds: u32,
}

impl Default for DeliberationRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl DeliberationRouter {
    pub fn new() -> Self {
        Self {
            domain_detector: DomainDetector::new(),
            expert_selector: ExpertSelector::new(),
            sessions: HashMap::new(),
            confidence_threshold: 0.8,
            agreement_threshold: 0.75,
            max_rounds: 3,
        }
    }

    pub fn with_thresholds(mut self, confidence: f32, agreement: f32) -> Self {
        self.confidence_threshold = confidence;
        self.agreement_threshold = agreement;
        self
    }

    pub fn with_max_rounds(mut self, rounds: u32) -> Self {
        self.max_rounds = rounds;
        self
    }

    /// Start a new deliberation session for a task
    pub fn start_session(&mut self, task: &Task) -> Result<String, DeliberationError> {
        if task.task_type != TaskType::Deliberation {
            return Err(DeliberationError::InvalidTaskType);
        }

        let mut session = DeliberationSession::new(task.id.clone());
        session.consensus =
            ConsensusTracker::new(self.confidence_threshold, self.agreement_threshold);
        session.consensus.max_rounds = self.max_rounds;

        // Step 1: Analyze domains
        session.transition(SessionState::AnalyzingDomains);
        session.domains = self.domain_detector.detect(task);

        // Step 2: Select experts
        session.transition(SessionState::SelectingExperts);
        session.experts = self.expert_selector.select(&session.domains);

        if session.experts.is_empty() {
            session.transition(SessionState::Failed);
            session.error = Some("No experts available for this task".to_string());
            return Err(DeliberationError::NoExpertsAvailable);
        }

        // Step 3: Ready for deliberation
        session.transition(SessionState::Deliberating);
        session.consensus.start_round();

        let session_id = session.id.clone();
        self.sessions.insert(session_id.clone(), session);

        Ok(session_id)
    }

    /// Submit an expert opinion
    pub fn submit_opinion(
        &mut self,
        session_id: &str,
        opinion: ExpertOpinion,
    ) -> Result<ConsensusStatus, DeliberationError> {
        let session = self
            .sessions
            .get_mut(session_id)
            .ok_or(DeliberationError::SessionNotFound)?;

        if session.state != SessionState::Deliberating {
            return Err(DeliberationError::InvalidState(session.state));
        }

        // Verify this expert is part of the session
        if !session.experts.iter().any(|(e, _)| *e == opinion.expert) {
            return Err(DeliberationError::UnauthorizedExpert(opinion.expert));
        }

        session.consensus.add_opinion(opinion);
        session.touch();

        // Check if all experts have submitted for this round
        let current_round = session
            .consensus
            .opinions
            .last()
            .map(|r| r.len())
            .unwrap_or(0);
        let expected = session.experts.len();

        if current_round >= expected {
            // All experts have submitted, check consensus
            session.transition(SessionState::CheckingConsensus);
            let status = session.consensus.check_consensus();

            match status {
                ConsensusStatus::Reached => {
                    session.result = session.consensus.synthesize();
                    session.transition(SessionState::Ready);
                }
                ConsensusStatus::Disagreement => {
                    // Start another round
                    session.consensus.start_round();
                    session.transition(SessionState::Deliberating);
                }
                ConsensusStatus::Deadlock | ConsensusStatus::Timeout => {
                    session.result = session.consensus.synthesize();
                    session.transition(SessionState::Failed);
                    session.error = Some(format!("Deliberation ended with {:?}", status));
                }
                ConsensusStatus::InProgress => {
                    session.transition(SessionState::Deliberating);
                }
            }

            Ok(status)
        } else {
            Ok(ConsensusStatus::InProgress)
        }
    }

    /// Get session status
    pub fn get_session(&self, session_id: &str) -> Option<&DeliberationSession> {
        self.sessions.get(session_id)
    }

    /// Reinsert a session loaded from disk (for cross-process resume).
    /// The session keeps its existing id; if one is already in memory under
    /// that id, it is replaced.
    pub fn restore_session(&mut self, session: DeliberationSession) {
        self.sessions.insert(session.id.clone(), session);
    }

    /// Snapshot a session for persistence.
    pub fn snapshot_session(&self, session_id: &str) -> Option<DeliberationSession> {
        self.sessions.get(session_id).cloned()
    }

    /// Get pending experts for current round
    pub fn get_pending_experts(&self, session_id: &str) -> Vec<ExpertType> {
        let Some(session) = self.sessions.get(session_id) else {
            return Vec::new();
        };

        let submitted: HashSet<_> = session
            .consensus
            .opinions
            .last()
            .map(|r| r.iter().map(|o| o.expert).collect())
            .unwrap_or_default();

        session
            .experts
            .iter()
            .filter(|(e, _)| !submitted.contains(e))
            .map(|(e, _)| *e)
            .collect()
    }

    /// Force consensus (for timeout or manual override)
    pub fn force_conclude(
        &mut self,
        session_id: &str,
    ) -> Result<SynthesizedUnderstanding, DeliberationError> {
        let session = self
            .sessions
            .get_mut(session_id)
            .ok_or(DeliberationError::SessionNotFound)?;

        let result = session
            .consensus
            .synthesize()
            .ok_or(DeliberationError::NoOpinions)?;
        session.result = Some(result.clone());
        session.transition(SessionState::Completed);

        Ok(result)
    }

    /// Create execution tasks from deliberation result
    pub fn create_execution_plan(
        &self,
        session_id: &str,
    ) -> Result<Vec<TaskBuilder>, DeliberationError> {
        let session = self
            .sessions
            .get(session_id)
            .ok_or(DeliberationError::SessionNotFound)?;

        if session.state != SessionState::Ready && session.state != SessionState::Completed {
            return Err(DeliberationError::NotReady);
        }

        let result = session.result.as_ref().ok_or(DeliberationError::NoResult)?;

        let mut tasks = Vec::new();

        // Create a task for each proposed approach
        for (i, approach) in result.approaches.iter().enumerate() {
            let task = TaskBuilder::new(format!("Execute approach {}", i + 1))
                .description(approach)
                .task_type(TaskType::Implement)
                .priority(TaskPriority::High)
                .metadata(
                    "deliberation_session".to_string(),
                    serde_json::Value::String(session_id.to_string()),
                )
                .metadata(
                    "confidence".to_string(),
                    serde_json::Value::Number(
                        serde_json::Number::from_f64(result.confidence as f64).unwrap(),
                    ),
                );

            tasks.push(task);
        }

        // If there are concerns, create a validation task
        if !result.concerns.is_empty() {
            let validation_task = TaskBuilder::new("Validate against concerns")
                .description(format!(
                    "Concerns to address: {}",
                    result.concerns.join("; ")
                ))
                .task_type(TaskType::Validate)
                .priority(TaskPriority::High);

            tasks.push(validation_task);
        }

        Ok(tasks)
    }

    /// Clean up completed sessions
    pub fn cleanup_sessions(&mut self, max_age_ms: u64) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        self.sessions.retain(|_, session| {
            let age = now - session.updated_at;
            let is_active = matches!(
                session.state,
                SessionState::Deliberating
                    | SessionState::CheckingConsensus
                    | SessionState::AwaitingClarification
            );

            is_active || age < max_age_ms
        });
    }
}

/// Deliberation errors
#[derive(Debug, Clone)]
pub enum DeliberationError {
    /// Task type is not Deliberation
    InvalidTaskType,
    /// No experts available for the detected domains
    NoExpertsAvailable,
    /// Session not found
    SessionNotFound,
    /// Invalid session state for this operation
    InvalidState(SessionState),
    /// Expert not part of this session
    UnauthorizedExpert(ExpertType),
    /// No opinions submitted yet
    NoOpinions,
    /// Deliberation not ready for execution
    NotReady,
    /// No result available
    NoResult,
}

impl std::fmt::Display for DeliberationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeliberationError::InvalidTaskType => write!(f, "Task must have type Deliberation"),
            DeliberationError::NoExpertsAvailable => {
                write!(f, "No experts available for this task")
            }
            DeliberationError::SessionNotFound => write!(
                f,
                "Deliberation session not found — it may have expired, or the \
                 MCP process restarted between calls. Call deliberation_start \
                 to begin a new session."
            ),
            DeliberationError::InvalidState(s) => write!(f, "Invalid state for operation: {:?}", s),
            DeliberationError::UnauthorizedExpert(e) => {
                write!(f, "Expert {:?} not part of session", e)
            }
            DeliberationError::NoOpinions => write!(f, "No opinions submitted"),
            DeliberationError::NotReady => write!(f, "Deliberation not ready for execution"),
            DeliberationError::NoResult => write!(f, "No result available"),
        }
    }
}

impl std::error::Error for DeliberationError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_domain_detection() {
        let detector = DomainDetector::new();

        let task = Task::new(
            "Add user authentication",
            "Implement JWT-based authentication with password hashing and OAuth support",
        );

        let domains = detector.detect(&task);

        // Should detect security domain
        assert!(domains.iter().any(|d| d.name == "security"));
    }

    #[test]
    fn test_expert_selection() {
        let selector = ExpertSelector::new();

        let domains = vec![
            Domain {
                name: "security".to_string(),
                confidence: 0.9,
                keywords: vec!["auth".to_string()],
            },
            Domain {
                name: "database".to_string(),
                confidence: 0.5,
                keywords: vec!["schema".to_string()],
            },
        ];

        let experts = selector.select(&domains);

        // Should include security expert
        assert!(experts.iter().any(|(e, _)| *e == ExpertType::Security));
        // Should include critic
        assert!(experts.iter().any(|(e, _)| *e == ExpertType::Critic));
    }

    #[test]
    fn test_consensus_tracking() {
        let mut tracker = ConsensusTracker::new(0.8, 0.75);
        tracker.start_round();

        // Add agreeing opinions
        let opinion1 = ExpertOpinion::new(ExpertType::Architect)
            .with_understanding("Build REST API")
            .with_confidence(0.9);

        let opinion2 = ExpertOpinion::new(ExpertType::Security)
            .with_understanding("Build secure REST API")
            .with_confidence(0.85)
            .agree_with("Architect", true);

        let opinion3 = ExpertOpinion::new(ExpertType::Critic)
            .with_understanding("REST API approach is valid")
            .with_confidence(0.8)
            .agree_with("Architect", true)
            .agree_with("Security", true);

        tracker.add_opinion(opinion1);
        tracker.add_opinion(opinion2);
        tracker.add_opinion(opinion3);

        let status = tracker.check_consensus();
        assert_eq!(status, ConsensusStatus::Reached);
    }

    #[test]
    fn test_deliberation_router() {
        let mut router = DeliberationRouter::new();

        let task = Task::new(
            "Implement caching layer",
            "Add Redis-based caching for API responses with TTL and invalidation",
        )
        .with_type(TaskType::Deliberation);

        let session_id = router.start_session(&task).unwrap();

        // Check session was created
        let session = router.get_session(&session_id).unwrap();
        assert_eq!(session.state, SessionState::Deliberating);
        assert!(!session.experts.is_empty());

        // Should have detected performance and database domains
        assert!(
            session
                .domains
                .iter()
                .any(|d| d.name == "performance" || d.name == "database")
        );
    }
}

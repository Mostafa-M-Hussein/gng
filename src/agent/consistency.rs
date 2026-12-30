//! Layer 3: Consistency
//!
//! Provides:
//! - Fencing tokens for preventing split-brain scenarios
//! - Hybrid Logical Clocks for distributed ordering
//! - Write-Ahead Log for crash recovery

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write as IoWrite};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Fencing token for preventing stale writes
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FencingToken(pub u64);

impl FencingToken {
    /// Create a new fencing token with value 0
    pub fn new() -> Self {
        Self(0)
    }

    /// Increment and return new token
    pub fn increment(&mut self) -> Self {
        self.0 += 1;
        *self
    }

    /// Check if this token is valid (not stale)
    pub fn is_valid(&self, current: FencingToken) -> bool {
        self.0 >= current.0
    }
}

impl Default for FencingToken {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for FencingToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FT({})", self.0)
    }
}

/// Thread-safe fencing token generator
#[derive(Debug)]
pub struct FencingTokenGenerator {
    current: AtomicU64,
}

impl FencingTokenGenerator {
    pub fn new() -> Self {
        Self {
            current: AtomicU64::new(0),
        }
    }

    /// Generate the next fencing token
    pub fn next(&self) -> FencingToken {
        FencingToken(self.current.fetch_add(1, Ordering::SeqCst) + 1)
    }

    /// Get current token value without incrementing
    pub fn current(&self) -> FencingToken {
        FencingToken(self.current.load(Ordering::SeqCst))
    }

    /// Set the current value (for recovery)
    pub fn set(&self, value: u64) {
        self.current.store(value, Ordering::SeqCst);
    }
}

impl Default for FencingTokenGenerator {
    fn default() -> Self {
        Self::new()
    }
}

/// Hybrid Logical Clock timestamp
///
/// Combines physical time with logical counter to handle clock skew
/// while maintaining causal ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HLCTimestamp {
    /// Physical time component (milliseconds since epoch)
    pub physical: u64,
    /// Logical counter for same physical time
    pub logical: u32,
    /// Node ID that created this timestamp
    pub node_id: u32,
}

impl HLCTimestamp {
    /// Create a new HLC timestamp
    pub fn new(node_id: u32) -> Self {
        let physical = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        Self {
            physical,
            logical: 0,
            node_id,
        }
    }

    /// Convert to a comparable u128 value
    pub fn to_u128(&self) -> u128 {
        ((self.physical as u128) << 64) | ((self.logical as u128) << 32) | (self.node_id as u128)
    }
}

impl PartialOrd for HLCTimestamp {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HLCTimestamp {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.to_u128().cmp(&other.to_u128())
    }
}

impl std::fmt::Display for HLCTimestamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "HLC({}.{}.{})",
            self.physical, self.logical, self.node_id
        )
    }
}

/// Hybrid Logical Clock
///
/// Provides timestamps that:
/// 1. Are monotonically increasing
/// 2. Respect causality (if A happens-before B, ts(A) < ts(B))
/// 3. Stay close to physical time
#[derive(Debug)]
pub struct HybridLogicalClock {
    /// Node ID for this clock instance
    node_id: u32,
    /// Current timestamp state
    state: RwLock<HLCState>,
}

#[derive(Debug)]
struct HLCState {
    physical: u64,
    logical: u32,
}

impl HybridLogicalClock {
    /// Create a new HLC with the given node ID
    pub fn new(node_id: u32) -> Self {
        let physical = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        Self {
            node_id,
            state: RwLock::new(HLCState {
                physical,
                logical: 0,
            }),
        }
    }

    /// Get current physical time
    fn physical_now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    /// Generate a new timestamp for a local event
    pub fn now(&self) -> HLCTimestamp {
        let mut state = self.state.write().unwrap();
        let pt = Self::physical_now();

        if pt > state.physical {
            state.physical = pt;
            state.logical = 0;
        } else {
            state.logical += 1;
        }

        HLCTimestamp {
            physical: state.physical,
            logical: state.logical,
            node_id: self.node_id,
        }
    }

    /// Update clock based on received timestamp and generate new timestamp
    pub fn update(&self, received: HLCTimestamp) -> HLCTimestamp {
        let mut state = self.state.write().unwrap();
        let pt = Self::physical_now();

        if pt > state.physical && pt > received.physical {
            // Our physical time is ahead
            state.physical = pt;
            state.logical = 0;
        } else if received.physical > state.physical {
            // Received time is ahead
            state.physical = received.physical;
            state.logical = received.logical + 1;
        } else if state.physical == received.physical {
            // Same physical time
            state.logical = state.logical.max(received.logical) + 1;
        } else {
            // Our time is ahead but not physical
            state.logical += 1;
        }

        HLCTimestamp {
            physical: state.physical,
            logical: state.logical,
            node_id: self.node_id,
        }
    }

    /// Get current timestamp without advancing the clock
    pub fn peek(&self) -> HLCTimestamp {
        let state = self.state.read().unwrap();
        HLCTimestamp {
            physical: state.physical,
            logical: state.logical,
            node_id: self.node_id,
        }
    }
}

/// Write-Ahead Log entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WALEntry {
    /// Sequence number
    pub sequence: u64,
    /// HLC timestamp
    pub timestamp: HLCTimestamp,
    /// Operation type
    pub operation: WALOperation,
    /// Checksum for integrity
    pub checksum: u32,
}

/// Operations logged in the WAL
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WALOperation {
    /// Task created
    TaskCreate {
        task_id: String,
        task_data: serde_json::Value,
    },
    /// Task state changed
    TaskStateChange {
        task_id: String,
        from_state: String,
        to_state: String,
        fencing_token: u64,
    },
    /// Task claimed
    TaskClaim {
        task_id: String,
        agent_id: String,
        claim_token: String,
        fencing_token: u64,
    },
    /// Task released
    TaskRelease { task_id: String, agent_id: String },
    /// Task completed
    TaskComplete {
        task_id: String,
        agent_id: String,
        result: serde_json::Value,
    },
    /// Task failed
    TaskFail {
        task_id: String,
        agent_id: String,
        error: String,
    },
    /// Checkpoint saved
    Checkpoint {
        task_id: String,
        checkpoint_data: serde_json::Value,
    },
    /// Dependency added
    DependencyAdd { task_id: String, depends_on: String },
    /// Dependency satisfied
    DependencySatisfied {
        task_id: String,
        dependency_id: String,
    },
}

impl WALEntry {
    /// Create a new WAL entry
    pub fn new(sequence: u64, timestamp: HLCTimestamp, operation: WALOperation) -> Self {
        let mut entry = Self {
            sequence,
            timestamp,
            operation,
            checksum: 0,
        };
        entry.checksum = entry.calculate_checksum();
        entry
    }

    /// Calculate checksum for the entry
    fn calculate_checksum(&self) -> u32 {
        let data = format!(
            "{}:{}:{}",
            self.sequence,
            self.timestamp,
            serde_json::to_string(&self.operation).unwrap_or_default()
        );
        crc32fast::hash(data.as_bytes())
    }

    /// Verify the entry's checksum
    pub fn verify(&self) -> bool {
        self.checksum == self.calculate_checksum()
    }
}

/// Write-Ahead Log for crash recovery
#[derive(Debug)]
pub struct WriteAheadLog {
    /// Path to the log file
    path: PathBuf,
    /// Current sequence number
    sequence: AtomicU64,
    /// HLC for timestamps
    hlc: Arc<HybridLogicalClock>,
    /// In-memory buffer of recent entries
    buffer: RwLock<VecDeque<WALEntry>>,
    /// Maximum buffer size
    max_buffer_size: usize,
    /// File handle
    file: RwLock<Option<File>>,
}

impl WriteAheadLog {
    /// Create or open a WAL
    pub fn new(path: impl AsRef<Path>, hlc: Arc<HybridLogicalClock>) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();

        // Create parent directory if needed
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let file = OpenOptions::new().create(true).append(true).open(&path)?;

        let wal = Self {
            path: path.clone(),
            sequence: AtomicU64::new(0),
            hlc,
            buffer: RwLock::new(VecDeque::new()),
            max_buffer_size: 10000,
            file: RwLock::new(Some(file)),
        };

        // Recover sequence number from existing log
        wal.recover_sequence()?;

        Ok(wal)
    }

    /// Recover the sequence number from existing log
    fn recover_sequence(&self) -> std::io::Result<()> {
        let file = File::open(&self.path)?;
        let reader = BufReader::new(file);

        let mut max_seq = 0u64;
        for line in reader.lines() {
            if let Ok(line) = line
                && let Ok(entry) = serde_json::from_str::<WALEntry>(&line)
            {
                max_seq = max_seq.max(entry.sequence);
            }
        }

        self.sequence.store(max_seq, Ordering::SeqCst);
        Ok(())
    }

    /// Append an operation to the log
    pub fn append(&self, operation: WALOperation) -> std::io::Result<WALEntry> {
        let sequence = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
        let timestamp = self.hlc.now();
        let entry = WALEntry::new(sequence, timestamp, operation);

        // Write to file
        {
            let mut file_guard = self.file.write().unwrap();
            if let Some(file) = file_guard.as_mut() {
                let line = serde_json::to_string(&entry)?;
                writeln!(file, "{}", line)?;
                file.flush()?;
            }
        }

        // Add to buffer
        {
            let mut buffer = self.buffer.write().unwrap();
            buffer.push_back(entry.clone());

            // Trim buffer if too large
            while buffer.len() > self.max_buffer_size {
                buffer.pop_front();
            }
        }

        Ok(entry)
    }

    /// Get entries since a sequence number
    pub fn entries_since(&self, sequence: u64) -> Vec<WALEntry> {
        let buffer = self.buffer.read().unwrap();
        buffer
            .iter()
            .filter(|e| e.sequence > sequence)
            .cloned()
            .collect()
    }

    /// Replay all entries from the log file
    pub fn replay<F>(&self, mut callback: F) -> std::io::Result<u64>
    where
        F: FnMut(&WALEntry),
    {
        let file = File::open(&self.path)?;
        let reader = BufReader::new(file);

        let mut count = 0u64;
        for line in reader.lines() {
            if let Ok(line) = line
                && let Ok(entry) = serde_json::from_str::<WALEntry>(&line)
                && entry.verify()
            {
                callback(&entry);
                count += 1;
            }
        }

        Ok(count)
    }

    /// Truncate the log (for compaction)
    pub fn truncate(&self) -> std::io::Result<()> {
        // Close current file
        {
            let mut file_guard = self.file.write().unwrap();
            *file_guard = None;
        }

        // Truncate file
        File::create(&self.path)?;

        // Reopen for appending
        {
            let mut file_guard = self.file.write().unwrap();
            *file_guard = Some(OpenOptions::new().append(true).open(&self.path)?);
        }

        // Clear buffer
        {
            let mut buffer = self.buffer.write().unwrap();
            buffer.clear();
        }

        // Reset sequence
        self.sequence.store(0, Ordering::SeqCst);

        Ok(())
    }

    /// Get current sequence number
    pub fn current_sequence(&self) -> u64 {
        self.sequence.load(Ordering::SeqCst)
    }

    /// Sync the log to disk
    pub fn sync(&self) -> std::io::Result<()> {
        let file_guard = self.file.read().unwrap();
        if let Some(file) = file_guard.as_ref() {
            file.sync_all()?;
        }
        Ok(())
    }
}

/// Version vector for tracking causality across nodes
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VersionVector {
    /// Version per node
    versions: std::collections::HashMap<u32, u64>,
}

impl VersionVector {
    /// Create a new empty version vector
    pub fn new() -> Self {
        Self::default()
    }

    /// Increment version for a node
    pub fn increment(&mut self, node_id: u32) -> u64 {
        let version = self.versions.entry(node_id).or_insert(0);
        *version += 1;
        *version
    }

    /// Get version for a node
    pub fn get(&self, node_id: u32) -> u64 {
        self.versions.get(&node_id).copied().unwrap_or(0)
    }

    /// Merge with another version vector (take max of each)
    pub fn merge(&mut self, other: &VersionVector) {
        for (&node_id, &version) in &other.versions {
            let current = self.versions.entry(node_id).or_insert(0);
            *current = (*current).max(version);
        }
    }

    /// Check if this version vector dominates another
    /// (all versions >= other's versions)
    pub fn dominates(&self, other: &VersionVector) -> bool {
        for (&node_id, &version) in &other.versions {
            if self.get(node_id) < version {
                return false;
            }
        }
        true
    }

    /// Check if concurrent (neither dominates)
    pub fn is_concurrent_with(&self, other: &VersionVector) -> bool {
        !self.dominates(other) && !other.dominates(self)
    }
}

/// Optimistic lock for preventing lost updates
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptimisticLock {
    /// Current version
    pub version: u64,
    /// Last modifier
    pub last_modified_by: Option<String>,
    /// Last modification timestamp
    pub last_modified_at: u64,
}

impl OptimisticLock {
    /// Create a new lock
    pub fn new() -> Self {
        Self {
            version: 1,
            last_modified_by: None,
            last_modified_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
        }
    }

    /// Check and update version (returns error if version mismatch)
    pub fn check_and_update(
        &mut self,
        expected_version: u64,
        modifier: impl Into<String>,
    ) -> Result<u64, ConsistencyError> {
        if self.version != expected_version {
            return Err(ConsistencyError::VersionMismatch {
                expected: expected_version,
                actual: self.version,
            });
        }

        self.version += 1;
        self.last_modified_by = Some(modifier.into());
        self.last_modified_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        Ok(self.version)
    }
}

impl Default for OptimisticLock {
    fn default() -> Self {
        Self::new()
    }
}

/// Consistency errors
#[derive(Debug, Clone)]
pub enum ConsistencyError {
    /// Version mismatch (concurrent modification)
    VersionMismatch { expected: u64, actual: u64 },
    /// Fencing token is stale
    StaleFencingToken { expected: u64, actual: u64 },
    /// WAL write failed
    WALWriteFailed(String),
    /// Checksum mismatch
    ChecksumMismatch,
}

impl std::fmt::Display for ConsistencyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConsistencyError::VersionMismatch { expected, actual } => {
                write!(f, "Version mismatch: expected {}, got {}", expected, actual)
            }
            ConsistencyError::StaleFencingToken { expected, actual } => {
                write!(
                    f,
                    "Stale fencing token: expected {}, got {}",
                    expected, actual
                )
            }
            ConsistencyError::WALWriteFailed(msg) => {
                write!(f, "WAL write failed: {}", msg)
            }
            ConsistencyError::ChecksumMismatch => {
                write!(f, "Checksum mismatch")
            }
        }
    }
}

impl std::error::Error for ConsistencyError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fencing_token() {
        let mut ft = FencingToken::new();
        assert_eq!(ft.0, 0);

        let ft1 = ft.increment();
        assert_eq!(ft1.0, 1);

        let ft2 = ft.increment();
        assert_eq!(ft2.0, 2);

        assert!(ft2.is_valid(ft1));
        assert!(!ft1.is_valid(ft2));
    }

    #[test]
    fn test_hlc_ordering() {
        let hlc1 = HybridLogicalClock::new(1);
        let hlc2 = HybridLogicalClock::new(2);

        let ts1 = hlc1.now();
        let ts2 = hlc1.now();

        // Same node, should be ordered
        assert!(ts2 > ts1);

        // Update from received timestamp
        let ts3 = hlc2.update(ts2);
        assert!(ts3 > ts2);
    }

    #[test]
    fn test_version_vector() {
        let mut vv1 = VersionVector::new();
        let mut vv2 = VersionVector::new();

        vv1.increment(1);
        vv1.increment(1);
        vv2.increment(2);

        // Neither dominates (concurrent)
        assert!(vv1.is_concurrent_with(&vv2));

        // After merge, vv1 dominates vv2
        vv1.merge(&vv2);
        assert!(vv1.dominates(&vv2));
    }

    #[test]
    fn test_optimistic_lock() {
        let mut lock = OptimisticLock::new();

        // First update succeeds
        assert!(lock.check_and_update(1, "agent-1").is_ok());
        assert_eq!(lock.version, 2);

        // Wrong version fails
        assert!(lock.check_and_update(1, "agent-2").is_err());

        // Correct version succeeds
        assert!(lock.check_and_update(2, "agent-2").is_ok());
    }

    #[test]
    fn test_wal_entry_checksum() {
        let hlc = HybridLogicalClock::new(1);
        let entry = WALEntry::new(
            1,
            hlc.now(),
            WALOperation::TaskCreate {
                task_id: "task-1".to_string(),
                task_data: serde_json::json!({"name": "test"}),
            },
        );

        assert!(entry.verify());

        // Tampered entry should fail verification
        let mut tampered = entry.clone();
        tampered.sequence = 999;
        assert!(!tampered.verify());
    }
}

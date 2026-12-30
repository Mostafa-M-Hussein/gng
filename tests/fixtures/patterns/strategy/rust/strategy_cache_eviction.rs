//! TRUE STRATEGY: a cache that holds a single `Arc<dyn EvictionPolicy>` and delegates eviction.

use std::collections::HashMap;
use std::sync::Arc;

pub trait EvictionPolicy: Send + Sync {
    /// Choose which key to evict given current keys.
    fn victim(&self, keys: &[String]) -> Option<String>;
    fn name(&self) -> &'static str;
}

pub struct LruPolicy;
impl EvictionPolicy for LruPolicy {
    fn victim(&self, keys: &[String]) -> Option<String> {
        keys.first().cloned()
    }
    fn name(&self) -> &'static str {
        "lru"
    }
}

pub struct RandomPolicy {
    pub seed: u64,
}
impl EvictionPolicy for RandomPolicy {
    fn victim(&self, keys: &[String]) -> Option<String> {
        let idx = (self.seed as usize) % keys.len().max(1);
        keys.get(idx).cloned()
    }
    fn name(&self) -> &'static str {
        "random"
    }
}

/// Context: a SINGLE shared eviction policy behind a trait object, delegated to.
pub struct Cache {
    capacity: usize,
    store: HashMap<String, Vec<u8>>,
    policy: Arc<dyn EvictionPolicy>,
}

impl Cache {
    pub fn new(capacity: usize, policy: Arc<dyn EvictionPolicy>) -> Self {
        Self {
            capacity,
            store: HashMap::new(),
            policy,
        }
    }

    pub fn insert(&mut self, key: String, value: Vec<u8>) {
        if self.store.len() >= self.capacity {
            let keys: Vec<String> = self.store.keys().cloned().collect();
            if let Some(victim) = self.policy.victim(&keys) {
                self.store.remove(&victim);
            }
        }
        self.store.insert(key, value);
    }

    pub fn policy_name(&self) -> &'static str {
        self.policy.name()
    }
}

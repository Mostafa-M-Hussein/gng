//! Singleton via lazy_static! macro holding a single instance of Self.

use std::collections::HashMap;
use std::sync::Mutex;

lazy_static::lazy_static! {
    static ref REGISTRY: MetricsRegistry = MetricsRegistry::create();
}

pub struct MetricsRegistry {
    counters: Mutex<HashMap<String, u64>>,
}

impl MetricsRegistry {
    // No public `new`; construction is private to the module.
    fn create() -> Self {
        MetricsRegistry {
            counters: Mutex::new(HashMap::new()),
        }
    }

    /// Static accessor returning the global instance.
    pub fn global() -> &'static MetricsRegistry {
        &REGISTRY
    }

    pub fn incr(&self, key: &str) {
        let mut g = self.counters.lock().unwrap();
        *g.entry(key.to_string()).or_insert(0) += 1;
    }
}

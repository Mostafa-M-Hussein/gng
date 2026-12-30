//! Singleton: a single shared instance behind OnceLock<Arc<Self>>.

use std::sync::{Arc, Mutex, OnceLock};

static POOL: OnceLock<Arc<ConnectionPool>> = OnceLock::new();

pub struct ConnectionPool {
    inner: Mutex<Vec<u32>>,
}

impl ConnectionPool {
    // Private constructor — only `shared()` can create the one instance.
    fn new_internal() -> Arc<Self> {
        Arc::new(ConnectionPool {
            inner: Mutex::new(Vec::new()),
        })
    }

    /// Static accessor returning a clone of the single shared Arc.
    pub fn shared() -> Arc<ConnectionPool> {
        POOL.get_or_init(ConnectionPool::new_internal).clone()
    }

    pub fn checkout(&self) -> Option<u32> {
        self.inner.lock().unwrap().pop()
    }
}

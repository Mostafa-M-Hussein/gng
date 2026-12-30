//! TRUE FACTORY: `ServiceFactory::from_config` builds an `Arc<dyn Service>`,
//! choosing a concrete backend from the configuration.

use std::sync::Arc;

pub trait Service: Send + Sync {
    fn handle(&self, req: u32) -> u32;
}

struct CacheService {
    capacity: usize,
}
impl Service for CacheService {
    fn handle(&self, req: u32) -> u32 {
        req % self.capacity as u32
    }
}

struct PassthroughService;
impl Service for PassthroughService {
    fn handle(&self, req: u32) -> u32 {
        req
    }
}

pub struct Config {
    pub backend: String,
    pub capacity: usize,
}

pub struct ServiceFactory;

impl ServiceFactory {
    /// Factory method returning the `Service` abstraction wrapped in `Arc`.
    pub fn from_config(cfg: &Config) -> Arc<dyn Service> {
        match cfg.backend.as_str() {
            "cache" => Arc::new(CacheService {
                capacity: cfg.capacity,
            }),
            _ => Arc::new(PassthroughService),
        }
    }
}

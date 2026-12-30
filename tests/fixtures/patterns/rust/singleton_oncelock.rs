//! Singleton via std::sync::OnceLock<Self>.
//! Single global instance, no public constructor, static accessor.

use std::sync::OnceLock;

static INSTANCE: OnceLock<Config> = OnceLock::new();

pub struct Config {
    pub database_url: String,
    pub max_connections: u32,
    pub feature_flags: Vec<String>,
}

impl Config {
    // Private constructor — cannot be called from outside the module.
    fn init() -> Self {
        Config {
            database_url: std::env::var("DATABASE_URL").unwrap_or_default(),
            max_connections: 32,
            feature_flags: Vec::new(),
        }
    }

    /// Static accessor returning a reference to the single instance.
    pub fn instance() -> &'static Config {
        INSTANCE.get_or_init(Config::init)
    }

    pub fn max_connections(&self) -> u32 {
        self.max_connections
    }
}

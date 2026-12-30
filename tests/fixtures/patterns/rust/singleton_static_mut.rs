//! Singleton via `static mut` of Self with an unsafe-initialized accessor.

use std::sync::Once;

static INIT: Once = Once::new();
static mut LOGGER: Option<Logger> = None;

pub struct Logger {
    level: u8,
    sink: String,
}

impl Logger {
    // Private constructor.
    fn build() -> Self {
        Logger { level: 3, sink: "stderr".to_string() }
    }

    /// Static accessor returning the single instance.
    pub fn instance() -> &'static Logger {
        unsafe {
            INIT.call_once(|| {
                LOGGER = Some(Logger::build());
            });
            LOGGER.as_ref().unwrap()
        }
    }

    pub fn level(&self) -> u8 {
        self.level
    }
}

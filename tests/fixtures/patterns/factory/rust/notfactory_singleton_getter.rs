//! NEGATIVE: returns `Box<dyn Trait>`/`&dyn Trait` but DOES NOT construct —
//! it hands back a pre-built, stored singleton. An accessor/getter, not a factory.

use std::sync::OnceLock;

pub trait Clock {
    fn now_millis(&self) -> u64;
}

struct SystemClock;
impl Clock for SystemClock {
    fn now_millis(&self) -> u64 {
        0
    }
}

static INSTANCE: OnceLock<SystemClock> = OnceLock::new();

pub struct ClockProvider;

impl ClockProvider {
    /// Looks like a factory (returns the `Clock` abstraction) but only returns
    /// a reference to the already-initialized singleton — no construction choice.
    pub fn get(&self) -> &'static dyn Clock {
        INSTANCE.get_or_init(|| SystemClock)
    }
}

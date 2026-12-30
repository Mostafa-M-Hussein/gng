//! NEGATIVE (singleton near-miss): has a static default holder AND a `static`
//! field, but the constructor is PUBLIC — callers can freely make many instances.
//! This is just a config holder, not a singleton.

pub struct Settings {
    pub host: String,
    pub port: u16,
    pub verbose: bool,
}

// A plain `static` const that is NOT a single mutable instance of Self —
// it is an immutable default, and Settings can still be constructed freely.
pub static DEFAULT_PORT: u16 = 8080;

impl Settings {
    /// PUBLIC constructor — returns a brand new instance every call.
    pub fn new(host: String, port: u16) -> Self {
        Settings { host, port, verbose: false }
    }

    pub fn with_verbose(mut self, v: bool) -> Self {
        self.verbose = v;
        self
    }
}

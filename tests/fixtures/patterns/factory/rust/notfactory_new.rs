//! NEGATIVE: a normal `new()` constructor returning the concrete struct.
//! No abstraction in the return type, no variant selection. Not a factory.

pub struct Connection {
    host: String,
    port: u16,
    timeout_ms: u32,
}

impl Connection {
    pub fn new(host: impl Into<String>, port: u16) -> Connection {
        Connection {
            host: host.into(),
            port,
            timeout_ms: 5000,
        }
    }

    pub fn with_timeout(mut self, timeout_ms: u32) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

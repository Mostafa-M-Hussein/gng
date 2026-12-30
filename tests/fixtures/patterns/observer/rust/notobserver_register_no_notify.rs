// NEGATIVE: has a register/subscribe-named method but NO collection of
// observers and NO notify method. It only stores a flag/handle. Not Observer.

pub struct FeatureGate {
    enabled: bool,
    last_token: Option<String>,
}

impl FeatureGate {
    pub fn new() -> Self {
        FeatureGate {
            enabled: false,
            last_token: None,
        }
    }

    // "register" by name, but registers a single token, not an observer,
    // and nothing is ever notified
    pub fn register(&mut self, token: String) {
        self.last_token = Some(token);
        self.enabled = true;
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }
}

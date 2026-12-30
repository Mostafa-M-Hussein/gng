// NEGATIVE: has a notify() method but NO observer collection and NO register.
// It just sends a single message to a fixed sink. Not Observer.

pub struct Mailer {
    smtp_host: String,
    from: String,
}

impl Mailer {
    pub fn new(smtp_host: impl Into<String>, from: impl Into<String>) -> Self {
        Mailer {
            smtp_host: smtp_host.into(),
            from: from.into(),
        }
    }

    // notify by name, but there is no collection of observers to iterate —
    // it delivers one message to one recipient
    pub fn notify(&self, to: &str, body: &str) -> bool {
        let _ = (&self.smtp_host, &self.from, to, body);
        true
    }
}

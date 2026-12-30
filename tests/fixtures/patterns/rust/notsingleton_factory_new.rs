//! NEGATIVE (singleton near-miss): a builder/factory. `new()` is public and each
//! call returns a fresh, independent instance. No shared static storage at all.

pub struct RequestBuilder {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
}

impl RequestBuilder {
    /// Public constructor — fresh instance every time. Classic builder, not a singleton.
    pub fn new(method: &str, url: &str) -> Self {
        RequestBuilder {
            method: method.to_string(),
            url: url.to_string(),
            headers: Vec::new(),
        }
    }

    pub fn header(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.to_string(), v.to_string()));
        self
    }

    pub fn build(self) -> String {
        format!("{} {}", self.method, self.url)
    }
}

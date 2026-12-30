//! NEGATIVE (composition, not strategy): the field is a CONCRETE type (`Box<HttpClient>`),
//! not a `dyn Trait`. No abstraction is swapped — this is plain composition/has-a.

pub struct HttpClient {
    pub base_url: String,
    pub timeout_ms: u64,
}

impl HttpClient {
    pub fn get(&self, path: &str) -> String {
        format!("GET {}{}", self.base_url, path)
    }
}

/// NOT a strategy: the field is a concrete `Box<HttpClient>`, not a trait object.
pub struct ApiGateway {
    client: Box<HttpClient>,
    retries: u8,
}

impl ApiGateway {
    pub fn new(client: Box<HttpClient>) -> Self {
        Self { client, retries: 3 }
    }

    pub fn fetch(&self, path: &str) -> String {
        self.client.get(path)
    }
}

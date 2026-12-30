//! NEGATIVE: fluent in-place API. Chained methods return `Self`, but there is
//! NO terminal `build`/`finish`/`done` and no distinct product type — it just
//! mutates and stays a `Query`. Fluent != Builder.

#[derive(Debug, Clone, Default)]
pub struct Query {
    filters: Vec<String>,
    sort: Option<String>,
    page: u32,
}

impl Query {
    pub fn new() -> Self {
        Query::default()
    }

    pub fn filter(mut self, f: impl Into<String>) -> Self {
        self.filters.push(f.into());
        self
    }

    pub fn sort_by(mut self, field: impl Into<String>) -> Self {
        self.sort = Some(field.into());
        self
    }

    pub fn page(mut self, page: u32) -> Self {
        self.page = page;
        self
    }

    // Executes against itself; no separate product is built.
    pub fn run(&self) -> Vec<String> {
        self.filters.clone()
    }
}

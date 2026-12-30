//! NEGATIVE (DTO): a plain data struct with only concrete-typed fields. No behavior, no
//! trait field, no delegation. Pure data — not a strategy context.

pub struct UserProfile {
    pub id: u64,
    pub email: String,
    pub display_name: String,
    pub age: u8,
    pub is_active: bool,
    pub tags: Vec<String>,
}

impl UserProfile {
    pub fn new(id: u64, email: String, display_name: String) -> Self {
        Self {
            id,
            email,
            display_name,
            age: 0,
            is_active: true,
            tags: Vec::new(),
        }
    }
}

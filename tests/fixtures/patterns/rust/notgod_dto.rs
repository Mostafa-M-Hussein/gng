//! NEGATIVE (god-object near-miss): a DTO with MANY fields but ZERO methods and
//! no behavior/coupling. High field count alone does not make a god object.

#[derive(Clone, Default)]
pub struct UserProfileDto {
    pub id: u64,
    pub username: String,
    pub email: String,
    pub first_name: String,
    pub last_name: String,
    pub phone: String,
    pub address_line1: String,
    pub address_line2: String,
    pub city: String,
    pub state: String,
    pub postal_code: String,
    pub country: String,
    pub avatar_url: String,
    pub bio: String,
    pub timezone: String,
    pub locale: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_login_at: i64,
    pub is_verified: bool,
    pub is_active: bool,
}

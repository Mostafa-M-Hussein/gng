pub struct SessionCache {
    entries: u32,
    ttl: u32,
}
impl SessionCache {
    pub fn new() -> Self { SessionCache { entries: 0, ttl: 0 } }
}
pub fn only() { let _ = SessionCache::new(); }

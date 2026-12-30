pub struct DbContext {
    url: String,
}
impl DbContext {
    pub fn new() -> Self { DbContext { url: String::new() } }
}
pub fn a() { let _ = DbContext::new(); }
pub fn b() { let _ = DbContext::new(); }
pub fn c() { let _ = DbContext::new(); }

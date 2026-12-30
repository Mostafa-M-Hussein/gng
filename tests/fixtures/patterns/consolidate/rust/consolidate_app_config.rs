pub struct AppConfig {
    host: String,
    port: u16,
}
impl AppConfig {
    pub fn new() -> Self { AppConfig { host: String::new(), port: 0 } }
}
pub fn a() { let _ = AppConfig::new(); }
pub fn b() { let _ = AppConfig::new(); }
pub fn c() { let _ = AppConfig::new(); }

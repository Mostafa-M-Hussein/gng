pub struct ConnectionPool {
    max: u32,
    idle: u32,
}
impl ConnectionPool {
    pub fn new() -> Self { ConnectionPool { max: 0, idle: 0 } }
}
pub fn p() { let _ = ConnectionPool::new(); }
pub fn q() { let _ = ConnectionPool::new(); }
pub fn r() { let _ = ConnectionPool::new(); }

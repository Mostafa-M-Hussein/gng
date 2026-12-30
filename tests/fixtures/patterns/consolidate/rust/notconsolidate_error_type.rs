pub struct RequestError {
    code: i32,
    message: String,
}
impl RequestError {
    pub fn new() -> Self { RequestError { code: 0, message: String::new() } }
}
pub fn a() { let _ = RequestError::new(); }
pub fn b() { let _ = RequestError::new(); }
pub fn c() { let _ = RequestError::new(); }

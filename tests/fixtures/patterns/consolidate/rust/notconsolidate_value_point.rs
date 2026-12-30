pub struct Point {
    x: i32,
    y: i32,
}
impl Point {
    pub fn new() -> Self { Point { x: 0, y: 0 } }
}
pub fn a() { let _ = Point::new(); }
pub fn b() { let _ = Point::new(); }
pub fn c() { let _ = Point::new(); }

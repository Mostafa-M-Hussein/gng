//! NEGATIVE: `create` here is an ordinary named constructor — it returns `Self`
//! (a single concrete type), not an abstraction, and there is no choice among
//! several implementations. Not a factory.

pub struct Vector3 {
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

impl Vector3 {
    /// Returns Self — a plain constructor, despite the `create` name.
    pub fn create(x: f64, y: f64, z: f64) -> Self {
        Vector3 { x, y, z }
    }

    /// Another constructor-style helper that still returns the concrete type.
    pub fn make_unit_x() -> Vector3 {
        Vector3 {
            x: 1.0,
            y: 0.0,
            z: 0.0,
        }
    }
}

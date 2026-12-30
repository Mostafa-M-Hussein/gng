//! TRUE FACTORY: classic shape factory.
//! `ShapeFactory::create` returns `Box<dyn Shape>`, picking one of several
//! concrete implementations based on the `kind` argument.

pub trait Shape {
    fn area(&self) -> f64;
    fn name(&self) -> &'static str;
}

struct Circle {
    radius: f64,
}
impl Shape for Circle {
    fn area(&self) -> f64 {
        std::f64::consts::PI * self.radius * self.radius
    }
    fn name(&self) -> &'static str {
        "circle"
    }
}

struct Square {
    side: f64,
}
impl Shape for Square {
    fn area(&self) -> f64 {
        self.side * self.side
    }
    fn name(&self) -> &'static str {
        "square"
    }
}

struct Triangle {
    base: f64,
    height: f64,
}
impl Shape for Triangle {
    fn area(&self) -> f64 {
        0.5 * self.base * self.height
    }
    fn name(&self) -> &'static str {
        "triangle"
    }
}

pub enum ShapeKind {
    Circle,
    Square,
    Triangle,
}

pub struct ShapeFactory;

impl ShapeFactory {
    /// Construct a concrete shape behind the `Shape` abstraction.
    pub fn create(&self, kind: ShapeKind, dim: f64) -> Box<dyn Shape> {
        match kind {
            ShapeKind::Circle => Box::new(Circle { radius: dim }),
            ShapeKind::Square => Box::new(Square { side: dim }),
            ShapeKind::Triangle => Box::new(Triangle {
                base: dim,
                height: dim,
            }),
        }
    }
}

//! NEGATIVE (enum dispatch): behavior is selected via match/switch over an enum, with NO
//! trait-object field. There is no injected strategy object — dispatch is hardcoded in a match.

pub enum Operation {
    Add,
    Subtract,
    Multiply,
}

/// NOT a strategy: `op` is a plain enum; behavior is chosen by `match`, not delegated to an
/// injected trait object.
pub struct Calculator {
    op: Operation,
    accumulator: i64,
}

impl Calculator {
    pub fn new(op: Operation) -> Self {
        Self {
            op,
            accumulator: 0,
        }
    }

    pub fn apply(&mut self, lhs: i64, rhs: i64) -> i64 {
        let result = match self.op {
            Operation::Add => lhs + rhs,
            Operation::Subtract => lhs - rhs,
            Operation::Multiply => lhs * rhs,
        };
        self.accumulator = result;
        result
    }
}

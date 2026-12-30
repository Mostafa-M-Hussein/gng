//! NEGATIVE: named `StringBuilder` but it is a plain accumulator struct with
//! NO chained setters returning Self and NO terminal that yields a distinct
//! product. The name is a decoy — it is not a Builder by structure.

pub struct StringBuilder {
    pub buffer: String,
    pub capacity: usize,
}

impl StringBuilder {
    pub fn with_capacity(capacity: usize) -> Self {
        StringBuilder {
            buffer: String::with_capacity(capacity),
            capacity,
        }
    }

    // void-returning mutator, not chainable
    pub fn append(&mut self, s: &str) {
        self.buffer.push_str(s);
    }

    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }
}

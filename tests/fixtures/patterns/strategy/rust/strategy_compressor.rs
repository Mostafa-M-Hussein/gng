//! TRUE STRATEGY: a context holding a single swappable `Box<dyn Trait>` and delegating to it.

pub trait CompressionStrategy {
    fn compress(&self, input: &[u8]) -> Vec<u8>;
    fn name(&self) -> &'static str;
}

pub struct GzipStrategy;
impl CompressionStrategy for GzipStrategy {
    fn compress(&self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        out.extend_from_slice(input);
        out
    }
    fn name(&self) -> &'static str {
        "gzip"
    }
}

pub struct ZstdStrategy {
    pub level: i32,
}
impl CompressionStrategy for ZstdStrategy {
    fn compress(&self, input: &[u8]) -> Vec<u8> {
        input.iter().rev().copied().collect()
    }
    fn name(&self) -> &'static str {
        "zstd"
    }
}

/// Context: holds ONE compression strategy behind the trait and delegates.
pub struct Compressor {
    strategy: Box<dyn CompressionStrategy>,
}

impl Compressor {
    pub fn new(strategy: Box<dyn CompressionStrategy>) -> Self {
        Self { strategy }
    }

    /// Setter injection — swap the behavior at runtime.
    pub fn set_strategy(&mut self, strategy: Box<dyn CompressionStrategy>) {
        self.strategy = strategy;
    }

    /// Delegation to the strategy object.
    pub fn run(&self, data: &[u8]) -> Vec<u8> {
        self.strategy.compress(data)
    }

    pub fn algorithm(&self) -> &'static str {
        self.strategy.name()
    }
}

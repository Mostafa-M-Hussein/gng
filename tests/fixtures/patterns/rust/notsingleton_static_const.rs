//! NEGATIVE (singleton near-miss): the module has `static` items, but NONE of them
//! is an instance of Self. They are plain constants. `Palette` has a public ctor.

pub struct Palette {
    pub colors: Vec<u32>,
}

// static items that are NOT Self — just data tables.
static MAX_COLORS: usize = 256;
static DEFAULT_BG: u32 = 0x00_00_00;

impl Palette {
    pub fn new() -> Self {
        Palette { colors: Vec::with_capacity(MAX_COLORS) }
    }

    pub fn add(&mut self, c: u32) {
        if self.colors.len() < MAX_COLORS {
            self.colors.push(c);
        }
    }

    pub fn background() -> u32 {
        DEFAULT_BG
    }
}

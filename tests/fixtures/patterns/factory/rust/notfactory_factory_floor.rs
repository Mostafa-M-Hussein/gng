//! NEGATIVE (name-only false positive): the type name `FactoryFloor` contains
//! the substring "Factory", but it is a plain data record with fields only —
//! no method creates objects through an abstraction. Must NOT be flagged.

pub struct FactoryFloor {
    pub building_id: u32,
    pub floor_number: u8,
    pub area_sqm: f64,
    pub machine_count: u32,
    pub is_climate_controlled: bool,
}

impl FactoryFloor {
    /// Plain field accessor — not object creation.
    pub fn machines_per_sqm(&self) -> f64 {
        if self.area_sqm == 0.0 {
            0.0
        } else {
            self.machine_count as f64 / self.area_sqm
        }
    }
}

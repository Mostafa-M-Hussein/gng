// NEGATIVE (plain collection): a Vec of CONCRETE structs (not trait-objects or
// callbacks) that is iterated. This is ordinary data aggregation, not Observer.

pub struct LineItem {
    pub sku: String,
    pub price_cents: u64,
    pub qty: u32,
}

pub struct Invoice {
    // Vec of concrete items — not observers/listeners/callbacks
    items: Vec<LineItem>,
    customer: String,
}

impl Invoice {
    pub fn new(customer: impl Into<String>) -> Self {
        Invoice {
            items: Vec::new(),
            customer: customer.into(),
        }
    }

    // not a register-for-notification API; just appends data
    pub fn add_item(&mut self, item: LineItem) {
        self.items.push(item);
    }

    // iterates, but only to SUM data — does not notify anyone
    pub fn total_cents(&self) -> u64 {
        let mut total = 0;
        for item in &self.items {
            total += item.price_cents * item.qty as u64;
        }
        total
    }
}

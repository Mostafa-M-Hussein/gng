//! TRUE STRATEGY: PaymentProcessor delegates to a single injected `Box<dyn PaymentStrategy>`.

pub struct Charge {
    pub amount_cents: u64,
    pub currency: String,
}

pub struct Receipt {
    pub reference: String,
    pub captured: bool,
}

pub trait PaymentStrategy {
    fn pay(&self, charge: &Charge) -> Receipt;
}

pub struct CreditCard {
    pub pan_last4: String,
}
impl PaymentStrategy for CreditCard {
    fn pay(&self, charge: &Charge) -> Receipt {
        Receipt {
            reference: format!("cc-{}-{}", self.pan_last4, charge.amount_cents),
            captured: true,
        }
    }
}

pub struct Paypal {
    pub email: String,
}
impl PaymentStrategy for Paypal {
    fn pay(&self, charge: &Charge) -> Receipt {
        Receipt {
            reference: format!("pp-{}-{}", self.email, charge.currency),
            captured: true,
        }
    }
}

/// Context: a SINGLE payment strategy field, injected via constructor, delegated to.
pub struct PaymentProcessor {
    method: Box<dyn PaymentStrategy>,
    audit_log: Vec<String>,
}

impl PaymentProcessor {
    pub fn new(method: Box<dyn PaymentStrategy>) -> Self {
        Self {
            method,
            audit_log: Vec::new(),
        }
    }

    pub fn checkout(&mut self, charge: &Charge) -> Receipt {
        let receipt = self.method.pay(charge);
        self.audit_log.push(receipt.reference.clone());
        receipt
    }
}

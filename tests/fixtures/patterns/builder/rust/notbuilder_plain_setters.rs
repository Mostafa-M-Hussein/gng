//! NEGATIVE: a normal struct with simple setters that return `&mut self` for
//! convenience, but there is NO terminal `build()` and no distinct product
//! type. The setters configure the object itself in place.

#[derive(Debug, Default)]
pub struct Account {
    pub name: String,
    pub email: String,
    pub active: bool,
}

impl Account {
    pub fn new() -> Self {
        Account::default()
    }

    pub fn set_name(&mut self, name: impl Into<String>) -> &mut Self {
        self.name = name.into();
        self
    }

    pub fn set_email(&mut self, email: impl Into<String>) -> &mut Self {
        self.email = email.into();
        self
    }

    pub fn set_active(&mut self, active: bool) -> &mut Self {
        self.active = active;
        self
    }
}

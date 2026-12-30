//! True Builder: classic step-by-step product assembly.

#[derive(Debug, Clone)]
pub struct Pizza {
    pub size: String,
    pub crust: String,
    pub toppings: Vec<String>,
    pub extra_cheese: bool,
}

pub struct PizzaBuilder {
    size: String,
    crust: String,
    toppings: Vec<String>,
    extra_cheese: bool,
}

impl PizzaBuilder {
    pub fn new() -> Self {
        PizzaBuilder {
            size: "medium".to_string(),
            crust: "thin".to_string(),
            toppings: Vec::new(),
            extra_cheese: false,
        }
    }

    pub fn size(mut self, size: impl Into<String>) -> Self {
        self.size = size.into();
        self
    }

    pub fn crust(mut self, crust: impl Into<String>) -> Self {
        self.crust = crust.into();
        self
    }

    pub fn topping(mut self, topping: impl Into<String>) -> Self {
        self.toppings.push(topping.into());
        self
    }

    pub fn extra_cheese(mut self, yes: bool) -> Self {
        self.extra_cheese = yes;
        self
    }

    /// Terminal method returning the distinct `Pizza` product.
    pub fn build(self) -> Pizza {
        Pizza {
            size: self.size,
            crust: self.crust,
            toppings: self.toppings,
            extra_cheese: self.extra_cheese,
        }
    }
}

impl Default for PizzaBuilder {
    fn default() -> Self {
        Self::new()
    }
}

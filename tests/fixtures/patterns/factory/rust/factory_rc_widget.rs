//! TRUE FACTORY: `WidgetFactory::new_widget` returns `Rc<dyn Widget>`,
//! constructing one of several concrete widgets keyed by a `&str` tag.

use std::rc::Rc;

pub trait Widget {
    fn render(&self) -> String;
}

struct Button {
    label: String,
}
impl Widget for Button {
    fn render(&self) -> String {
        format!("<button>{}</button>", self.label)
    }
}

struct Slider {
    min: i32,
    max: i32,
}
impl Widget for Slider {
    fn render(&self) -> String {
        format!("<slider min={} max={}>", self.min, self.max)
    }
}

struct Label {
    text: String,
}
impl Widget for Label {
    fn render(&self) -> String {
        format!("<label>{}</label>", self.text)
    }
}

pub struct WidgetFactory {
    theme: String,
}

impl WidgetFactory {
    pub fn new(theme: impl Into<String>) -> Self {
        WidgetFactory {
            theme: theme.into(),
        }
    }

    /// Factory method: concrete widget behind the `Widget` trait object.
    pub fn new_widget(&self, tag: &str, value: &str) -> Rc<dyn Widget> {
        let _ = &self.theme;
        match tag {
            "button" => Rc::new(Button {
                label: value.to_string(),
            }),
            "slider" => Rc::new(Slider { min: 0, max: 100 }),
            _ => Rc::new(Label {
                text: value.to_string(),
            }),
        }
    }
}

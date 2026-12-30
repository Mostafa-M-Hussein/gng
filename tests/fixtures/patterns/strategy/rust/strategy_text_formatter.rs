//! TRUE STRATEGY: a report writer holding a single borrowed `&dyn Formatter` and delegating.

pub trait Formatter {
    fn format_line(&self, key: &str, value: &str) -> String;
}

pub struct PlainFormatter;
impl Formatter for PlainFormatter {
    fn format_line(&self, key: &str, value: &str) -> String {
        format!("{key}: {value}")
    }
}

pub struct JsonFormatter;
impl Formatter for JsonFormatter {
    fn format_line(&self, key: &str, value: &str) -> String {
        format!("{{\"{key}\":\"{value}\"}}")
    }
}

/// Context: holds a SINGLE formatting strategy by reference and delegates each line to it.
pub struct ReportWriter<'a> {
    formatter: &'a dyn Formatter,
    lines: Vec<String>,
}

impl<'a> ReportWriter<'a> {
    pub fn new(formatter: &'a dyn Formatter) -> Self {
        Self {
            formatter,
            lines: Vec::new(),
        }
    }

    pub fn write(&mut self, key: &str, value: &str) {
        let line = self.formatter.format_line(key, value);
        self.lines.push(line);
    }

    pub fn render(&self) -> String {
        self.lines.join("\n")
    }
}

//! TRUE FACTORY: factory METHOD named `make_logger` whose return type is the
//! `Logger` abstraction; the concrete sink is chosen by a string argument.

pub trait Logger {
    fn log(&self, msg: &str);
}

struct StdoutLogger;
impl Logger for StdoutLogger {
    fn log(&self, msg: &str) {
        println!("[stdout] {msg}");
    }
}

struct FileLogger {
    path: String,
}
impl Logger for FileLogger {
    fn log(&self, msg: &str) {
        let _ = (&self.path, msg);
    }
}

struct NullLogger;
impl Logger for NullLogger {
    fn log(&self, _msg: &str) {}
}

pub struct LoggerRegistry {
    default_path: String,
}

impl LoggerRegistry {
    pub fn new(default_path: impl Into<String>) -> Self {
        LoggerRegistry {
            default_path: default_path.into(),
        }
    }

    /// Factory method: returns a `Box<dyn Logger>` of one of several concretes.
    pub fn make_logger(&self, target: &str) -> Box<dyn Logger> {
        match target {
            "stdout" => Box::new(StdoutLogger),
            "file" => Box::new(FileLogger {
                path: self.default_path.clone(),
            }),
            _ => Box::new(NullLogger),
        }
    }
}

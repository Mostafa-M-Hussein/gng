//! TRUE FACTORY: free function `create_parser` returns `impl Parser`
//! (the abstraction, not a named concrete type) selected at runtime by format.

pub trait Parser {
    fn parse(&self, input: &str) -> Vec<String>;
}

struct CsvParser {
    delimiter: char,
}
impl Parser for CsvParser {
    fn parse(&self, input: &str) -> Vec<String> {
        input.split(self.delimiter).map(|s| s.to_string()).collect()
    }
}

struct WhitespaceParser;
impl Parser for WhitespaceParser {
    fn parse(&self, input: &str) -> Vec<String> {
        input.split_whitespace().map(|s| s.to_string()).collect()
    }
}

/// Factory: hides the concrete parser behind `impl Parser`.
/// (Boxed internally so two concrete types share one return type — inert test data.)
pub fn create_parser(format: &str) -> impl Parser {
    let inner: Box<dyn Parser> = match format {
        "csv" => Box::new(CsvParser { delimiter: ',' }),
        "tsv" => Box::new(CsvParser { delimiter: '\t' }),
        _ => Box::new(WhitespaceParser),
    };
    BoxedParser { inner }
}

struct BoxedParser {
    inner: Box<dyn Parser>,
}
impl Parser for BoxedParser {
    fn parse(&self, input: &str) -> Vec<String> {
        self.inner.parse(input)
    }
}

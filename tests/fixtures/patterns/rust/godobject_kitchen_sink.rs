//! God-Object: KitchenSink — a deliberately unfocused blob with unrelated
//! responsibilities (parsing, http, math, storage, UI state, i18n).

use std::collections::HashMap;

pub struct KitchenSink {
    pub parser_state: Vec<String>,
    pub tokens: Vec<String>,
    pub http_headers: HashMap<String, String>,
    pub http_body: Vec<u8>,
    pub response_codes: Vec<u16>,
    pub math_cache: HashMap<u64, f64>,
    pub matrix: Vec<Vec<f64>>,
    pub kv_store: HashMap<String, String>,
    pub blob_store: HashMap<String, Vec<u8>>,
    pub ui_widgets: Vec<String>,
    pub ui_focus: usize,
    pub translations: HashMap<String, String>,
    pub locale: String,
    pub clipboard: String,
    pub undo_stack: Vec<String>,
    pub redo_stack: Vec<String>,
    pub timers: Vec<u64>,
    pub random_seed: u64,
}

impl KitchenSink {
    pub fn new() -> Self { unimplemented!() }
    pub fn tokenize(&mut self, _src: &str) {}
    pub fn parse(&mut self) {}
    pub fn fetch(&mut self, _url: &str) {}
    pub fn post(&mut self, _url: &str, _body: &[u8]) {}
    pub fn set_header(&mut self, _k: &str, _v: &str) {}
    pub fn factorial(&mut self, _n: u64) -> f64 { 0.0 }
    pub fn matmul(&self, _other: &[Vec<f64>]) -> Vec<Vec<f64>> { Vec::new() }
    pub fn kv_get(&self, _k: &str) -> Option<&String> { None }
    pub fn kv_set(&mut self, _k: &str, _v: &str) {}
    pub fn blob_put(&mut self, _k: &str, _v: Vec<u8>) {}
    pub fn add_widget(&mut self, _w: &str) {}
    pub fn focus_next(&mut self) {}
    pub fn translate(&self, _key: &str) -> String { String::new() }
    pub fn set_locale(&mut self, _l: &str) {}
    pub fn copy(&mut self, _text: &str) {}
    pub fn paste(&self) -> String { String::new() }
    pub fn undo(&mut self) {}
    pub fn redo(&mut self) {}
    pub fn start_timer(&mut self) -> u64 { 0 }
    pub fn next_random(&mut self) -> u64 { 0 }
    pub fn reset(&mut self) {}
}

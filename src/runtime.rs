//! Runtime graph layer: ingest runtime signal (test/coverage or a hit-count
//! export) and produce per-function execution weights, so the code graph can
//! flag functions that are hot in production or tests.
//!
//! This module is **pure**: it parses file *contents* (strings) into weights.
//! It performs no filesystem walking, no async work, and touches no graph. The
//! only dependencies are `std` and `serde_json`.
//!
//! Two input shapes are supported:
//!   * LCOV coverage text (`FN:`/`FNDA:` records) — see [`parse_lcov`].
//!   * A simple hit-count JSON, object or array form — see [`parse_hits_json`].
//!
//! [`detect_and_parse`] dispatches by file name / extension, and
//! [`RUNTIME_FILES`] lists the conventional files to look for at a repo root.

use std::collections::HashMap;

/// A per-function execution weight derived from a runtime signal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeWeight {
    /// The function (symbol) name.
    pub symbol: String,
    /// The number of times the function was executed / hit.
    pub hits: u64,
    /// Where the signal came from: `"lcov"` or `"hits-json"`.
    pub source: &'static str,
}

/// The conventional runtime-signal files to look for at a repo root, in
/// priority order. Callers should probe these in order and use the first that
/// exists.
pub const RUNTIME_FILES: &[&str] = &[
    "gng-runtime.json",
    "coverage/lcov.info",
    "lcov.info",
    "coverage.json",
];

/// Collapse a name -> hit-count map into a sorted `Vec<RuntimeWeight>`.
///
/// Sort order is hits descending, then name ascending.
fn finalize(counts: HashMap<String, u64>, source: &'static str) -> Vec<RuntimeWeight> {
    let mut out: Vec<RuntimeWeight> = counts
        .into_iter()
        .map(|(symbol, hits)| RuntimeWeight {
            symbol,
            hits,
            source,
        })
        .collect();
    out.sort_by(|a, b| b.hits.cmp(&a.hits).then_with(|| a.symbol.cmp(&b.symbol)));
    out
}

/// Parse LCOV coverage text.
///
/// Uses the `FN:<line>,<name>` declarations and `FNDA:<count>,<name>` hit
/// records; emits one [`RuntimeWeight`] per function with its `FNDA` count
/// (`0` if only `FN` is present). Counts are summed if a name repeats (across
/// records or files). Newer `FNL`/`FNA` records are ignored. Lines that cannot
/// be parsed are skipped rather than guessed at.
pub fn parse_lcov(content: &str) -> Vec<RuntimeWeight> {
    let mut counts: HashMap<String, u64> = HashMap::new();

    for line in content.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("FN:") {
            // FN:<line>,<name> — split on the first comma; the name is after it.
            if let Some((_line_no, name)) = rest.split_once(',') {
                let name = name.trim();
                if !name.is_empty() {
                    counts.entry(name.to_string()).or_insert(0);
                }
            }
        } else if let Some(rest) = line.strip_prefix("FNDA:") {
            // FNDA:<count>,<name> — count before the comma, name after.
            if let Some((count_str, name)) = rest.split_once(',') {
                let name = name.trim();
                if name.is_empty() {
                    continue;
                }
                match count_str.trim().parse::<u64>() {
                    Ok(count) => {
                        let entry = counts.entry(name.to_string()).or_insert(0);
                        *entry = entry.saturating_add(count);
                    }
                    // Unparseable count (e.g. a malformed `FNDA:,name`): skip the
                    // record entirely rather than invent a 0-hit entry.
                    Err(_) => continue,
                }
            }
        }
        // Everything else (SF, DA, FNL, FNA, end_of_record, ...) is ignored.
    }

    finalize(counts, "lcov")
}

/// Extract a non-negative hit count from a JSON value, if it is a number.
///
/// Floating-point values are truncated toward zero; negatives and non-numbers
/// yield `None`.
fn count_from_value(value: &serde_json::Value) -> Option<u64> {
    if let Some(u) = value.as_u64() {
        Some(u)
    } else if let Some(i) = value.as_i64() {
        if i >= 0 { Some(i as u64) } else { None }
    } else if let Some(f) = value.as_f64() {
        if f.is_finite() && f >= 0.0 {
            Some(f as u64)
        } else {
            None
        }
    } else {
        None
    }
}

/// Parse a simple hit-count JSON. Accepts either:
///
/// * an object mapping name -> count: `{"funcA": 12, "funcB": 3}`
/// * an array of records: `[{"name":"funcA","count":12}, ...]` where the count
///   key may be `"count"`, `"hits"`, or `"calls"`.
///
/// Non-number values, negative counts, and malformed entries are skipped.
/// Counts are summed if a name repeats. Invalid JSON yields an empty vector.
pub fn parse_hits_json(content: &str) -> Vec<RuntimeWeight> {
    let value: serde_json::Value = match serde_json::from_str(content) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };

    let mut counts: HashMap<String, u64> = HashMap::new();

    match value {
        serde_json::Value::Object(map) => {
            for (name, v) in map {
                if name.is_empty() {
                    continue;
                }
                if let Some(count) = count_from_value(&v) {
                    let entry = counts.entry(name).or_insert(0);
                    *entry = entry.saturating_add(count);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                let obj = match item.as_object() {
                    Some(o) => o,
                    None => continue,
                };
                let name = match obj.get("name").and_then(|n| n.as_str()) {
                    Some(n) if !n.is_empty() => n.to_string(),
                    _ => continue,
                };
                let count = obj
                    .get("count")
                    .or_else(|| obj.get("hits"))
                    .or_else(|| obj.get("calls"))
                    .and_then(count_from_value);
                if let Some(count) = count {
                    let entry = counts.entry(name).or_insert(0);
                    *entry = entry.saturating_add(count);
                }
            }
        }
        _ => {}
    }

    finalize(counts, "hits-json")
}

/// Dispatch by file name / extension: `*.info` or `*.lcov` -> LCOV;
/// `*.json` -> hits JSON. Unknown extensions yield an empty vector.
pub fn detect_and_parse(filename: &str, content: &str) -> Vec<RuntimeWeight> {
    let lower = filename.to_ascii_lowercase();
    if lower.ends_with(".info") || lower.ends_with(".lcov") {
        parse_lcov(content)
    } else if lower.ends_with(".json") {
        parse_hits_json(content)
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_realistic_lcov_block() {
        let content = "\
TN:
SF:src/lib.rs
FN:12,foo
FN:30,bar
FN:48,baz
FNDA:5,foo
FNDA:0,bar
FNDA:9,baz
DA:12,5
end_of_record
";
        let weights = parse_lcov(content);
        assert_eq!(
            weights,
            vec![
                RuntimeWeight {
                    symbol: "baz".into(),
                    hits: 9,
                    source: "lcov"
                },
                RuntimeWeight {
                    symbol: "foo".into(),
                    hits: 5,
                    source: "lcov"
                },
                RuntimeWeight {
                    symbol: "bar".into(),
                    hits: 0,
                    source: "lcov"
                },
            ]
        );
    }

    #[test]
    fn fn_without_fnda_is_zero() {
        let content = "\
SF:a.rs
FN:1,lonely
end_of_record
";
        let weights = parse_lcov(content);
        assert_eq!(
            weights,
            vec![RuntimeWeight {
                symbol: "lonely".into(),
                hits: 0,
                source: "lcov"
            }]
        );
    }

    #[test]
    fn lcov_sums_repeated_names_across_records() {
        let content = "\
SF:a.rs
FN:1,shared
FNDA:3,shared
end_of_record
SF:b.rs
FN:1,shared
FNDA:4,shared
end_of_record
";
        let weights = parse_lcov(content);
        assert_eq!(
            weights,
            vec![RuntimeWeight {
                symbol: "shared".into(),
                hits: 7,
                source: "lcov"
            }]
        );
    }

    #[test]
    fn lcov_ignores_fnl_fna_and_junk() {
        let content = "\
FNL:0,1,10
FNA:0,3,foo
FN:1,foo
FNDA:3,foo
garbage line
FN:
FNDA:,noname
end_of_record
";
        let weights = parse_lcov(content);
        assert_eq!(
            weights,
            vec![RuntimeWeight {
                symbol: "foo".into(),
                hits: 3,
                source: "lcov"
            }]
        );
    }

    #[test]
    fn hits_json_object_form() {
        let content = r#"{"funcA": 12, "funcB": 3, "funcC": "nope", "funcD": -1}"#;
        let weights = parse_hits_json(content);
        assert_eq!(
            weights,
            vec![
                RuntimeWeight {
                    symbol: "funcA".into(),
                    hits: 12,
                    source: "hits-json"
                },
                RuntimeWeight {
                    symbol: "funcB".into(),
                    hits: 3,
                    source: "hits-json"
                },
            ]
        );
    }

    #[test]
    fn hits_json_array_form_with_hits_key() {
        let content = r#"[
            {"name":"alpha","hits":10},
            {"name":"beta","count":25},
            {"name":"gamma","calls":5},
            {"name":"delta"},
            {"count":99},
            {"name":"alpha","hits":5}
        ]"#;
        let weights = parse_hits_json(content);
        assert_eq!(
            weights,
            vec![
                RuntimeWeight {
                    symbol: "beta".into(),
                    hits: 25,
                    source: "hits-json"
                },
                RuntimeWeight {
                    symbol: "alpha".into(),
                    hits: 15,
                    source: "hits-json"
                },
                RuntimeWeight {
                    symbol: "gamma".into(),
                    hits: 5,
                    source: "hits-json"
                },
            ]
        );
    }

    #[test]
    fn detect_and_parse_routes_by_extension() {
        let lcov = "FN:1,foo\nFNDA:2,foo\nend_of_record\n";
        let json = r#"{"foo": 2}"#;

        let from_info = detect_and_parse("coverage/lcov.info", lcov);
        let from_lcov = detect_and_parse("out.lcov", lcov);
        let from_json = detect_and_parse("gng-runtime.json", json);
        let unknown = detect_and_parse("README.md", lcov);

        assert_eq!(from_info[0].source, "lcov");
        assert_eq!(from_lcov[0].source, "lcov");
        assert_eq!(from_json[0].source, "hits-json");
        assert_eq!(from_json[0].symbol, "foo");
        assert!(unknown.is_empty());
    }

    #[test]
    fn malformed_json_returns_empty() {
        assert!(parse_hits_json("not json at all").is_empty());
        assert!(parse_hits_json("{unterminated").is_empty());
        // A JSON scalar/other type is valid JSON but not a supported shape.
        assert!(parse_hits_json("42").is_empty());
        assert!(parse_hits_json("\"a string\"").is_empty());
    }

    #[test]
    fn results_are_sorted_hits_desc_then_name_asc() {
        // Two entries share a hit count -> name breaks the tie ascending.
        let content = r#"{"zebra": 5, "apple": 5, "mango": 9}"#;
        let weights = parse_hits_json(content);
        assert_eq!(
            weights,
            vec![
                RuntimeWeight {
                    symbol: "mango".into(),
                    hits: 9,
                    source: "hits-json"
                },
                RuntimeWeight {
                    symbol: "apple".into(),
                    hits: 5,
                    source: "hits-json"
                },
                RuntimeWeight {
                    symbol: "zebra".into(),
                    hits: 5,
                    source: "hits-json"
                },
            ]
        );
    }

    #[test]
    fn runtime_files_priority_order() {
        assert_eq!(RUNTIME_FILES[0], "gng-runtime.json");
        assert!(RUNTIME_FILES.contains(&"lcov.info"));
    }
}

//! M3 — opt-in LLM verification of structural pattern candidates.
//!
//! Runs after the M2 `derive_*` pass when `GL_PATTERNS_VERIFY` is on. It
//! REFUTES borderline detections and CONFIRMS near-miss recall candidates via
//! an injected `TextProvider`. Fail-safe: any LLM/parse error or the flag off
//! leaves the M2 result unchanged.

use crate::cozo_store::CozoStore;
use crate::llm::TextProvider;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Confirm,
    Refute,
    Unknown,
}

#[derive(Debug, Clone, Copy)]
pub struct LlmVerdict {
    pub verdict: Verdict,
    pub confidence: f64,
}

#[derive(Debug, Default, Clone)]
pub struct VerifyReport {
    pub refuted: usize,
    pub confirmed: usize,
    pub kept: usize,
    pub skipped_cap: usize,
    pub llm_errors: usize,
}

#[derive(Debug, Clone)]
pub struct VerifyConfig {
    pub max_calls: usize,
    pub refute_max_conf: f64,
}

impl VerifyConfig {
    pub fn from_env() -> Self {
        let max_calls = std::env::var("GL_PATTERNS_VERIFY_MAX")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(50);
        let refute_max_conf = std::env::var("GL_PATTERNS_VERIFY_REFUTE_MAX_CONF")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0.8);
        Self {
            max_calls,
            refute_max_conf,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateKind {
    Refute,
    Confirm,
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub pattern: String,
    pub anchor: String,
    pub kind: CandidateKind,
    /// near signals (confirm) — recorded into evidence.
    pub near: Vec<String>,
    // enriched in verify(): type name + source snippet for the prompt.
    pub type_name: String,
    pub snippet: String,
    /// refute-only: the existing instance fields needed to rewrite/remove it.
    pub inst_id: String,
    pub span: String,
    pub source: String,
    pub evidence_json: String,
}

/// Parse an LLM reply leniently into a verdict + confidence. Never errors —
/// an unrecognised reply is `Verdict::Unknown` (a no-op for the caller).
/// Does `s` (already lowercased) begin with the whole word `w`? Catches a bare
/// "no"/"yes" answer without matching mid-prose ("no terminal", "none").
fn starts_with_word(s: &str, w: &str) -> bool {
    let t = s.trim_start();
    t.strip_prefix(w)
        .map(|rest| {
            rest.chars()
                .next()
                .map(|c| !c.is_alphanumeric())
                .unwrap_or(true)
        })
        .unwrap_or(false)
}

pub fn parse_verdict(resp: &str) -> LlmVerdict {
    let lower = resp.to_lowercase();
    let has_refute = lower.contains("refute")
        || lower.contains("\"no\"")
        || lower.contains("not a ")
        || starts_with_word(&lower, "no");
    let has_confirm =
        lower.contains("confirm") || lower.contains("\"yes\"") || starts_with_word(&lower, "yes");
    // Ambiguous (both tokens) or neither => Unknown — the caller treats Unknown as a
    // fail-safe NO-OP, so an ambiguous reply never deletes or adds an instance.
    let verdict = match (has_confirm, has_refute) {
        (true, false) => Verdict::Confirm,
        (false, true) => Verdict::Refute,
        _ => Verdict::Unknown,
    };
    // confidence: float in 0..=1 after the LAST "confidence" token (the structured
    // `CONFIDENCE:` line, past any prose use of the word); default 0.6 if absent.
    let confidence = if lower.contains("confidence") {
        lower
            .rsplit("confidence")
            .next()
            .and_then(|tail| {
                tail.split(|c: char| !(c.is_ascii_digit() || c == '.'))
                    .find(|t| !t.is_empty())
                    .and_then(|t| t.parse::<f64>().ok())
            })
            .filter(|f| (0.0..=1.0).contains(f))
            .unwrap_or(0.6)
    } else {
        0.6
    };
    LlmVerdict {
        verdict,
        confidence,
    }
}

/// One-line definition per pattern, used in the verification prompt.
pub fn pattern_blurb(pattern: &str) -> &'static str {
    match pattern {
        "Builder" => {
            "constructs an object step-by-step via chained setters and a terminal build()/finish()."
        }
        "Factory" => {
            "creates objects through an abstraction (returns an interface/trait object), choosing a concrete impl."
        }
        "Strategy" => "holds a single swappable behaviour behind an interface and delegates to it.",
        "Observer" => {
            "maintains a collection of listeners and notifies them on events (subscribe + notify)."
        }
        "Singleton" => "guarantees a single shared instance with global access.",
        "GodObject" => "an anti-pattern: one type with too many responsibilities/dependencies.",
        _ => "a software design pattern.",
    }
}

/// Build (system, user) messages for one candidate.
pub fn build_messages(pattern: &str, type_name: &str, snippet: &str) -> (String, String) {
    let system = "You verify whether a single code type implements a specific software design \
                  pattern. Decide strictly from the code provided. Reply with exactly:\n\
                  VERDICT: confirm|refute\nCONFIDENCE: <0.0-1.0>\nREASON: <one sentence>"
        .to_string();
    let user = format!(
        "Pattern: {pattern} — {blurb}\nType: {type_name}\n\nSource:\n```\n{snippet}\n```\n\n\
         Does `{type_name}` implement the {pattern} pattern?",
        blurb = pattern_blurb(pattern),
    );
    (system, user)
}

/// Strip characters that would break a single-quoted Cozo literal and truncate.
pub fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c == '\'' || c == '"' || c == '\n' || c == '\r' || c == '\\' {
                ' '
            } else {
                c
            }
        })
        .take(200)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Confirm-pass candidates: anchors that ALMOST match a pattern by signals but
/// produced no instance. Reuses M2 signals only (no Strategy — its misses need
/// a field-shape signal M2 doesn't emit; see the spec).
pub fn near_miss_anchors(
    signals: &HashMap<String, HashSet<String>>,
    detected: &HashSet<(String, String)>,
) -> Vec<(String, String, Vec<String>)> {
    let mut out = Vec::new();
    let has = |a: &str, s: &str| signals.get(a).map(|set| set.contains(s)).unwrap_or(false);
    for anchor in signals.keys() {
        // Observer: exactly 2 of 3 signals.
        let obs = [
            "holds_observer_collection",
            "has_register_method",
            "has_notify_method",
        ];
        let present: Vec<String> = obs
            .iter()
            .filter(|s| has(anchor, s))
            .map(|s| s.to_string())
            .collect();
        if present.len() == 2 && !detected.contains(&("Observer".to_string(), anchor.clone())) {
            out.push(("Observer".to_string(), anchor.clone(), present));
        }
        // Builder: a builder-named type without the terminal (keyed on the name
        // signal so the always-present `self_returning_method_count` count signal
        // doesn't flood the net).
        if has(anchor, "name_ends_builder")
            && !has(anchor, "has_build_terminal")
            && !detected.contains(&("Builder".to_string(), anchor.clone()))
        {
            out.push((
                "Builder".to_string(),
                anchor.clone(),
                vec!["name_ends_builder".into()],
            ));
        }
        // Factory: factory-named but no abstract-returning method.
        if has(anchor, "name_contains_factory")
            && !detected.contains(&("Factory".to_string(), anchor.clone()))
        {
            out.push((
                "Factory".to_string(),
                anchor.clone(),
                vec!["name_contains_factory".into()],
            ));
        }
    }
    out.sort();
    out
}

/// Read anchor -> set of signal names.
fn read_signals(cozo: &CozoStore) -> HashMap<String, HashSet<String>> {
    let mut map: HashMap<String, HashSet<String>> = HashMap::new();
    if let Ok(rows) = cozo.run_query("?[a, s] := *cg_signal{node_id: a, signal: s}") {
        for r in rows.rows {
            if let (Some(a), Some(s)) = (
                CozoStore::as_str(r[0].clone()),
                CozoStore::as_str(r[1].clone()),
            ) {
                map.entry(a).or_default().insert(s);
            }
        }
    }
    map
}

/// anchor -> (name, file_path, start_line, end_line)
fn read_node_meta(cozo: &CozoStore) -> HashMap<String, (String, String, i64, i64)> {
    let mut map = HashMap::new();
    if let Ok(rows) = cozo.run_query(
        "?[id, name, fp, sl, el] := *code_node{id, name, file_path: fp, start_line: sl, end_line: el}",
    ) {
        for r in rows.rows {
            let id = CozoStore::as_str(r[0].clone()).unwrap_or_default();
            let name = CozoStore::as_str(r[1].clone()).unwrap_or_default();
            let fp = CozoStore::as_str(r[2].clone()).unwrap_or_default();
            let sl = CozoStore::as_int(r[3].clone()).unwrap_or(0);
            let el = CozoStore::as_int(r[4].clone()).unwrap_or(0);
            if !id.is_empty() {
                map.insert(id, (name, fp, sl, el));
            }
        }
    }
    map
}

fn snippet_for(
    meta: Option<&(String, String, i64, i64)>,
    sources: &HashMap<String, String>,
) -> (String, String) {
    let Some((name, fp, sl, el)) = meta else {
        return (String::new(), String::new());
    };
    let snippet = sources
        .get(fp)
        .map(|src| {
            let lines: Vec<&str> = src.lines().collect();
            let lo = (*sl as usize).min(lines.len());
            let hi = ((*el as usize) + 1).min(lines.len());
            if lo < hi {
                lines[lo..hi].join("\n")
            } else {
                String::new()
            }
        })
        .unwrap_or_default()
        .chars()
        .take(2000)
        .collect::<String>();
    (name.clone(), snippet)
}

/// Append an `llm` (and optional `near`) object to an evidence JSON array.
fn merge_llm_evidence(existing: &str, v: &LlmVerdict, near: &[String], reason: &str) -> String {
    let mut arr: Vec<serde_json::Value> = serde_json::from_str(existing).unwrap_or_default();
    if !near.is_empty() {
        arr.push(serde_json::json!({ "near": near }));
    }
    let verdict = if v.verdict == Verdict::Confirm {
        "confirm"
    } else {
        "refute"
    };
    arr.push(
        serde_json::json!({ "llm": { "verdict": verdict, "confidence": v.confidence, "reason": reason } }),
    );
    sanitize_json(&serde_json::Value::Array(arr).to_string())
}

/// Neutralise single quotes/newlines for a single-quoted Cozo literal (keep JSON `"`).
fn sanitize_json(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c == '\'' || c == '\n' || c == '\r' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// M3 verification pass. Reads M2 instances + signals, makes <= cfg.max_calls LLM
/// calls via `provider`, and refutes/confirms candidates. Fail-safe: any LLM or
/// parse error is a no-op for that candidate, so a provider outage yields the M2
/// result unchanged.
pub fn verify(
    cozo: &CozoStore,
    sources: &HashMap<String, String>,
    provider: &dyn TextProvider,
    cfg: &VerifyConfig,
) -> anyhow::Result<VerifyReport> {
    let mut report = VerifyReport::default();
    let signals = read_signals(cozo);
    let meta = read_node_meta(cozo);

    let mut detected: HashSet<(String, String)> = HashSet::new();
    if let Ok(rows) = cozo.run_query("?[p, a] := *cg_pattern_instance{pattern: p, anchor_node: a}")
    {
        for r in rows.rows {
            if let (Some(p), Some(a)) = (
                CozoStore::as_str(r[0].clone()),
                CozoStore::as_str(r[1].clone()),
            ) {
                detected.insert((p, a));
            }
        }
    }

    let mut candidates: Vec<Candidate> = Vec::new();

    // Refute: borderline detected instances (threshold filtered in Datalog).
    let refute_q = format!(
        "?[id, p, a, ev, span, src] := *cg_pattern_instance{{id, pattern: p, anchor_node: a, \
         confidence: c, evidence_json: ev, span, source: src}}, c <= {:.4}",
        cfg.refute_max_conf
    );
    if let Ok(rows) = cozo.run_query(&refute_q) {
        for r in rows.rows {
            let id = CozoStore::as_str(r[0].clone()).unwrap_or_default();
            let pattern = CozoStore::as_str(r[1].clone()).unwrap_or_default();
            let anchor = CozoStore::as_str(r[2].clone()).unwrap_or_default();
            let ev = CozoStore::as_str(r[3].clone()).unwrap_or_else(|| "[]".into());
            let span = CozoStore::as_str(r[4].clone()).unwrap_or_default();
            let src = CozoStore::as_str(r[5].clone()).unwrap_or_default();
            let (tn, snip) = snippet_for(meta.get(&anchor), sources);
            candidates.push(Candidate {
                pattern,
                anchor,
                kind: CandidateKind::Refute,
                near: vec![],
                type_name: tn,
                snippet: snip,
                inst_id: id,
                span,
                source: src,
                evidence_json: ev,
            });
        }
    }

    // Confirm: near-miss anchors.
    for (pattern, anchor, near) in near_miss_anchors(&signals, &detected) {
        let (tn, snip) = snippet_for(meta.get(&anchor), sources);
        candidates.push(Candidate {
            pattern,
            anchor,
            kind: CandidateKind::Confirm,
            near,
            type_name: tn,
            snippet: snip,
            inst_id: String::new(),
            span: String::new(),
            source: String::new(),
            evidence_json: String::new(),
        });
    }

    for (i, c) in candidates.iter().enumerate() {
        if i >= cfg.max_calls {
            report.skipped_cap = candidates.len() - cfg.max_calls;
            eprintln!(
                "[patterns] verify: {} candidate(s) skipped (cap={})",
                report.skipped_cap, cfg.max_calls
            );
            break;
        }
        let (sys, user) = build_messages(&c.pattern, &c.type_name, &c.snippet);
        let resp = match provider.generate(&sys, &user, 200) {
            Ok(r) => r,
            Err(_) => {
                report.llm_errors += 1;
                continue;
            }
        };
        let verdict = parse_verdict(&resp);
        let reason = sanitize(&resp);
        match (c.kind, verdict.verdict) {
            (CandidateKind::Refute, Verdict::Refute) => {
                cozo.run_mutable(&format!(
                    "{{ ?[id] <- [['{}']] :rm cg_pattern_instance {{id}} }}",
                    c.inst_id
                ))?;
                report.refuted += 1;
            }
            (CandidateKind::Refute, Verdict::Confirm) => {
                let evidence = merge_llm_evidence(&c.evidence_json, &verdict, &c.near, &reason);
                cozo.run_mutable(&format!(
                    "{{ ?[id, pattern, anchor_node, confidence, evidence_json, span, source] <- \
                     [['{}','{}','{}',0.9000,'{}','{}','{}']] \
                     :put cg_pattern_instance {{id => pattern, anchor_node, confidence, evidence_json, span, source}} }}",
                    c.inst_id, c.pattern, c.anchor, evidence, c.span, c.source
                ))?;
                report.kept += 1;
            }
            (CandidateKind::Confirm, Verdict::Confirm) => {
                let conf = verdict.confidence.min(0.85);
                let evidence = merge_llm_evidence("[]", &verdict, &c.near, &reason);
                cozo.run_mutable(&format!(
                    "{{ ?[id, pattern, anchor_node, confidence, evidence_json, span, source] <- \
                     [['LlmVerify::{}::{}','{}','{}',{:.4},'{}','','llm/verify']] \
                     :put cg_pattern_instance {{id => pattern, anchor_node, confidence, evidence_json, span, source}} }}",
                    c.pattern, c.anchor, c.pattern, c.anchor, conf, evidence
                ))?;
                report.confirmed += 1;
            }
            (_, Verdict::Unknown) => {
                report.llm_errors += 1;
            }
            (CandidateKind::Confirm, Verdict::Refute) => {}
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    fn sigset(items: &[(&str, &[&str])]) -> HashMap<String, HashSet<String>> {
        items
            .iter()
            .map(|(a, sigs)| (a.to_string(), sigs.iter().map(|s| s.to_string()).collect()))
            .collect()
    }

    #[test]
    fn observer_near_miss_is_two_of_three() {
        let signals = sigset(&[
            ("a", &["holds_observer_collection", "has_register_method"]),
            (
                "b",
                &[
                    "holds_observer_collection",
                    "has_register_method",
                    "has_notify_method",
                ],
            ),
            ("c", &["holds_observer_collection"]),
        ]);
        let detected: HashSet<(String, String)> = [("Observer".to_string(), "b".to_string())]
            .into_iter()
            .collect();
        let got = near_miss_anchors(&signals, &detected);
        let observers: Vec<&String> = got
            .iter()
            .filter(|(p, _, _)| p == "Observer")
            .map(|(_, a, _)| a)
            .collect();
        assert_eq!(observers, vec!["a"]);
    }

    #[test]
    fn builder_and_factory_near_miss() {
        let signals = sigset(&[
            ("bld", &["name_ends_builder"]),
            ("fac", &["name_contains_factory"]),
        ]);
        let detected = HashSet::new();
        let got = near_miss_anchors(&signals, &detected);
        assert!(got.iter().any(|(p, a, _)| p == "Builder" && a == "bld"));
        assert!(got.iter().any(|(p, a, _)| p == "Factory" && a == "fac"));
    }

    #[test]
    fn already_detected_is_not_a_near_miss() {
        let signals = sigset(&[("bld", &["name_ends_builder"])]);
        let detected: HashSet<(String, String)> = [("Builder".to_string(), "bld".to_string())]
            .into_iter()
            .collect();
        assert!(near_miss_anchors(&signals, &detected).is_empty());
    }

    // ---- parser robustness (T1 review gaps) ----
    #[test]
    fn ambiguous_both_tokens_is_unknown() {
        let v = parse_verdict("I confirm some aspects but ultimately refute it.");
        assert_eq!(v.verdict, Verdict::Unknown);
    }

    #[test]
    fn empty_input_is_unknown_with_default_conf() {
        let v = parse_verdict("");
        assert_eq!(v.verdict, Verdict::Unknown);
        assert!((v.confidence - 0.6).abs() < 1e-6);
    }

    #[test]
    fn confidence_without_number_defaults() {
        let v = parse_verdict("VERDICT: refute\nCONFIDENCE: high");
        assert_eq!(v.verdict, Verdict::Refute);
        assert!((v.confidence - 0.6).abs() < 1e-6);
    }

    #[test]
    fn bare_no_answer_is_refute() {
        let v = parse_verdict("No, it does not implement the pattern.");
        assert_eq!(v.verdict, Verdict::Refute);
    }

    #[test]
    fn last_confidence_token_wins() {
        let v = parse_verdict("my confidence is hard to state. CONFIDENCE: 0.82");
        assert!((v.confidence - 0.82).abs() < 1e-6);
    }

    #[test]
    fn sanitize_strips_backslash() {
        assert!(!sanitize("a\\b'c").contains('\\'));
    }

    // ---- verify() integration (mock + scripted providers) ----
    use crate::cozo_store::CozoStore;
    use crate::llm::mock::MockTextProvider;

    /// Test provider: picks a response by the first matching substring in `user`.
    struct Scripted {
        rules: Vec<(String, String)>,
        default: String,
    }
    impl crate::llm::TextProvider for Scripted {
        fn generate(&self, _sys: &str, user: &str, _mt: usize) -> anyhow::Result<String> {
            for (needle, resp) in &self.rules {
                if user.contains(needle.as_str()) {
                    return Ok(resp.clone());
                }
            }
            Ok(self.default.clone())
        }
        fn model_id(&self) -> &str {
            "scripted"
        }
    }

    fn seed_instance(cozo: &CozoStore, id: &str, pattern: &str, anchor: &str, conf: f64) {
        cozo.run_mutable(&format!(
            "{{ ?[id, pattern, anchor_node, confidence, evidence_json, span, source] <- \
             [['{id}','{pattern}','{anchor}',{conf:.4},'[]','','rust/thresholds']] \
             :put cg_pattern_instance {{id => pattern, anchor_node, confidence, evidence_json, span, source}} }}"
        )).unwrap();
        cozo.run_mutable(&format!(
            "{{ ?[id, name, node_type, file_path, start_line, end_line] <- \
             [['{anchor}','{anchor}','struct','src/x.rs',0,0]] \
             :put code_node {{id => name, node_type, file_path, start_line, end_line}} }}"
        ))
        .ok();
    }

    fn count_instances(cozo: &CozoStore, pattern: &str) -> usize {
        cozo.run_query(&format!(
            "?[anchor] := *cg_pattern_instance{{anchor_node: anchor, pattern: p}}, p = \"{pattern}\""
        )).unwrap().rows.len()
    }

    #[test]
    fn refute_deletes_borderline() {
        let cozo = CozoStore::new_in_memory().unwrap();
        seed_instance(&cozo, "Strategy::s1", "Strategy", "s1", 0.75);
        let mock = MockTextProvider::new("VERDICT: refute\nCONFIDENCE: 0.9");
        let cfg = VerifyConfig {
            max_calls: 50,
            refute_max_conf: 0.8,
        };
        let report = verify(&cozo, &HashMap::new(), &mock, &cfg).unwrap();
        assert_eq!(report.refuted, 1);
        assert_eq!(count_instances(&cozo, "Strategy"), 0);
    }

    #[test]
    fn refute_keeps_and_bumps_on_confirm() {
        let cozo = CozoStore::new_in_memory().unwrap();
        seed_instance(&cozo, "Strategy::s1", "Strategy", "s1", 0.75);
        let mock = MockTextProvider::new("VERDICT: confirm\nCONFIDENCE: 0.95");
        let cfg = VerifyConfig {
            max_calls: 50,
            refute_max_conf: 0.8,
        };
        let report = verify(&cozo, &HashMap::new(), &mock, &cfg).unwrap();
        assert_eq!(report.kept, 1);
        assert_eq!(count_instances(&cozo, "Strategy"), 1);
    }

    #[test]
    fn provider_down_is_noop() {
        let cozo = CozoStore::new_in_memory().unwrap();
        seed_instance(&cozo, "Strategy::s1", "Strategy", "s1", 0.75);
        let mock = MockTextProvider::failing("network down");
        let cfg = VerifyConfig {
            max_calls: 50,
            refute_max_conf: 0.8,
        };
        let report = verify(&cozo, &HashMap::new(), &mock, &cfg).unwrap();
        assert!(report.llm_errors >= 1);
        assert_eq!(count_instances(&cozo, "Strategy"), 1);
    }

    #[test]
    fn high_confidence_is_not_refuted() {
        let cozo = CozoStore::new_in_memory().unwrap();
        seed_instance(&cozo, "Observer::o1", "Observer", "o1", 0.85);
        let mock = MockTextProvider::new("VERDICT: refute");
        let cfg = VerifyConfig {
            max_calls: 50,
            refute_max_conf: 0.8,
        };
        let report = verify(&cozo, &HashMap::new(), &mock, &cfg).unwrap();
        assert_eq!(report.refuted, 0);
        assert_eq!(count_instances(&cozo, "Observer"), 1);
    }

    #[test]
    fn cap_limits_calls_and_logs_skips() {
        let cozo = CozoStore::new_in_memory().unwrap();
        seed_instance(&cozo, "Strategy::s1", "Strategy", "s1", 0.75);
        seed_instance(&cozo, "Strategy::s2", "Strategy", "s2", 0.75);
        let mock = MockTextProvider::new("VERDICT: refute");
        let cfg = VerifyConfig {
            max_calls: 1,
            refute_max_conf: 0.8,
        };
        let report = verify(&cozo, &HashMap::new(), &mock, &cfg).unwrap();
        assert_eq!(report.refuted, 1);
        assert_eq!(report.skipped_cap, 1);
        assert_eq!(count_instances(&cozo, "Strategy"), 1);
    }

    #[test]
    fn confirm_recovers_known_observer_miss() {
        use crate::graph::GraphBuilder;
        use crate::parser::CodeParser;
        let cozo = CozoStore::new_in_memory().unwrap();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let labels: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("tests/fixtures/patterns/observer/labels.json"))
                .unwrap(),
        )
        .unwrap();
        let mut parser = CodeParser::new();
        let builder = GraphBuilder::new();
        let mut sources = HashMap::new();
        for (path, _) in labels.as_object().unwrap() {
            let src = std::fs::read_to_string(root.join(path)).unwrap_or_default();
            if src.is_empty() {
                continue;
            }
            let result = parser.parse(std::path::Path::new(path), &src).unwrap();
            cozo.apply_changes_insert_only(&builder.build(&result))
                .unwrap();
            sources.insert(path.clone(), src);
        }
        crate::pattern_reasoning::run(&cozo, root).unwrap();
        let before = count_instances(&cozo, "Observer");
        let provider = Scripted {
            rules: vec![(
                "Store".to_string(),
                "VERDICT: confirm\nCONFIDENCE: 0.8".to_string(),
            )],
            default: "VERDICT: refute".to_string(),
        };
        let cfg = VerifyConfig {
            max_calls: 50,
            refute_max_conf: 0.0,
        };
        let report = verify(&cozo, &sources, &provider, &cfg).unwrap();
        assert!(
            report.confirmed >= 1,
            "should confirm at least the Store near-miss"
        );
        assert!(count_instances(&cozo, "Observer") > before);
    }

    #[test]
    fn parses_structured_verdict() {
        let v =
            parse_verdict("VERDICT: confirm\nCONFIDENCE: 0.91\nREASON: chained setters + build()");
        assert_eq!(v.verdict, Verdict::Confirm);
        assert!((v.confidence - 0.91).abs() < 1e-6);
    }

    #[test]
    fn parses_prose_refute_case_insensitive() {
        let v = parse_verdict("I would REFUTE this — it just stores the trait object.");
        assert_eq!(v.verdict, Verdict::Refute);
    }

    #[test]
    fn missing_confidence_defaults() {
        let v = parse_verdict("verdict: confirm");
        assert_eq!(v.verdict, Verdict::Confirm);
        assert!((v.confidence - 0.6).abs() < 1e-6);
    }

    #[test]
    fn no_verdict_token_is_unknown() {
        let v = parse_verdict("the weather is nice today");
        assert_eq!(v.verdict, Verdict::Unknown);
    }

    #[test]
    fn build_messages_includes_pattern_and_snippet() {
        let (sys, user) = build_messages("Builder", "FooBuilder", "struct FooBuilder { }");
        assert!(sys.to_lowercase().contains("design pattern"));
        assert!(user.contains("Builder"));
        assert!(user.contains("FooBuilder"));
        assert!(user.contains("struct FooBuilder"));
    }

    #[test]
    fn sanitize_strips_quotes_and_newlines() {
        let s = sanitize("it's a \"weird\"\nmulti-line reason");
        assert!(!s.contains('\''));
        assert!(!s.contains('\n'));
    }
}

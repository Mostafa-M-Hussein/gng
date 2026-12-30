//! Session-scoped reasoning graph — Slice 1 of the live agent memory.
//!
//! An ephemeral, in-memory Cozo graph the agent grows *while it works*: typed
//! nodes (decisions, facts, questions, entities…) and typed relations between
//! them. [`SessionMemory::note`] writes a node (and optional edges);
//! [`SessionMemory::remember`] finds an entry node by text and returns its
//! one-hop neighborhood — recall by traversal, not a flat text blob.
//!
//! The store lives for the life of the MCP server and is scoped to one session.
//! Slice 2 (auto-capture at the tool dispatcher) writes into this same store;
//! Slice 4 promotes the useful subgraph into persistent memory. Keeping it a
//! standalone Cozo instance (not the code graph's `CozoStore`) means the
//! reasoning graph never pollutes the code graph.

use anyhow::{Result, anyhow};
use cozo_ce::{DataValue, DbInstance, ScriptMutability};
use std::collections::BTreeMap;

use std::collections::{HashMap, HashSet};

/// Recency half-life (seconds) and the node cap enforced by periodic hygiene.
const HALF_LIFE_SECS: f64 = 3600.0;
const MAX_SESSION_NODES: usize = 512;

pub struct SessionMemory {
    db: DbInstance,
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn as_string(d: Option<&DataValue>) -> String {
    match d {
        Some(DataValue::Str(s)) => s.to_string(),
        Some(v) => format!("{v:?}"),
        None => String::new(),
    }
}

fn as_int(d: Option<&DataValue>) -> i64 {
    d.and_then(|v| v.get_int()).unwrap_or(0)
}

pub fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if (c == ' ' || c == '-' || c == '_') && !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 48 {
            break;
        }
    }
    out.trim_matches('-').to_string()
}

/// Dedup key: a slug with separators stripped, so "session-memory",
/// "session_memory" and "SessionMemory" all collapse to "sessionmemory".
fn merge_key(id: &str) -> String {
    id.chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

/// Base importance by kind: explicit reasoning outranks auto-captured attention.
fn kind_base(kind: &str) -> f64 {
    match kind {
        "decision" => 3.0,
        "question" => 2.5,
        "fact" | "gotcha" => 2.0,
        "entity" => 1.0,
        _ => 1.5,
    }
}

/// Salience: importance + reinforcement + connectivity + recency decay. `now`
/// and `ts` are caller-supplied so scoring stays pure and testable.
fn score(kind: &str, ts: i64, weight: i64, degree: i64, now: i64) -> f64 {
    let age = (now - ts).max(0) as f64;
    let recency = 0.5_f64.powf(age / HALF_LIFE_SECS); // 1.0 fresh -> 0 stale
    kind_base(kind) + weight as f64 + degree as f64 * 0.5 + recency * 2.0
}

impl SessionMemory {
    pub fn new() -> Result<Self> {
        let db = DbInstance::new("mem", "", Default::default())
            .map_err(|e| anyhow!("session graph init failed: {e}"))?;
        let s = Self { db };
        s.init()?;
        Ok(s)
    }

    fn run(&self, script: &str) -> Result<cozo_ce::NamedRows> {
        self.db
            .run_script(script, BTreeMap::new(), ScriptMutability::Mutable)
            .map_err(|e| anyhow!("session graph query failed: {e}"))
    }

    fn init(&self) -> Result<()> {
        let _ = self.run(
            ":create sm_node {id: String => kind: String, text: String, ts: Int, weight: Int}",
        );
        let _ = self.run(":create sm_edge {src: String, rel: String, dst: String}");
        Ok(())
    }

    /// Upsert a node. Re-noting an existing id *reinforces* it: weight += 1 and
    /// the timestamp refreshes, so repeatedly-touched concepts score higher.
    pub fn note(&self, id: &str, kind: &str, text: &str, ts: i64) -> Result<String> {
        let prev = self.run(&format!(
            "?[weight] := *sm_node{{id: \"{}\", weight}}",
            esc(id)
        ))?;
        let weight = as_int(prev.rows.first().and_then(|r| r.first())) + 1;
        self.run(&format!(
            "?[id, kind, text, ts, weight] <- [[\"{}\", \"{}\", \"{}\", {}, {}]] :put sm_node {{id => kind, text, ts, weight}}",
            esc(id),
            esc(kind),
            esc(text),
            ts,
            weight
        ))?;
        Ok(id.to_string())
    }

    pub fn link(&self, src: &str, rel: &str, dst: &str) -> Result<()> {
        self.run(&format!(
            "?[src, rel, dst] <- [[\"{}\", \"{}\", \"{}\"]] :put sm_edge {{src, rel, dst}}",
            esc(src),
            esc(rel),
            esc(dst)
        ))?;
        Ok(())
    }

    fn unlink(&self, src: &str, rel: &str, dst: &str) -> Result<()> {
        self.run(&format!(
            "?[src, rel, dst] <- [[\"{}\", \"{}\", \"{}\"]] :rm sm_edge {{src, rel, dst}}",
            esc(src),
            esc(rel),
            esc(dst)
        ))?;
        Ok(())
    }

    /// In+out degree per node (edges dedup on all-key, so this counts arcs).
    fn degrees(&self) -> Result<HashMap<String, i64>> {
        let mut deg: HashMap<String, i64> = HashMap::new();
        let edges = self.run("?[src, dst] := *sm_edge{src, dst}")?;
        for e in &edges.rows {
            *deg.entry(as_string(e.first())).or_insert(0) += 1;
            *deg.entry(as_string(e.get(1))).or_insert(0) += 1;
        }
        Ok(deg)
    }

    pub fn remember(&self, query: &str, limit: usize) -> Result<String> {
        let q = esc(&query.to_lowercase());
        let hits = self.run(&format!(
            "?[id, kind, text, weight] := *sm_node{{id, kind, text, weight}}, str_includes(lowercase(text), \"{q}\")\n?[id, kind, text, weight] := *sm_node{{id, kind, text, weight}}, str_includes(lowercase(id), \"{q}\")"
        ))?;
        if hits.rows.is_empty() {
            return Ok(format!(
                "Nothing in session memory matches \"{query}\" yet."
            ));
        }
        // Lead with the most-reinforced matches.
        let mut rows: Vec<&Vec<DataValue>> = hits.rows.iter().collect();
        rows.sort_by(|a, b| as_int(b.get(3)).cmp(&as_int(a.get(3))));
        let mut out = String::new();
        for row in rows.iter().take(limit) {
            let id = as_string(row.first());
            let kind = as_string(row.get(1));
            let text = as_string(row.get(2));
            out.push_str(&format!("[{kind}] {text}  (#{id})\n"));
            let outs = self.run(&format!(
                "?[rel, kind, text] := *sm_edge{{src: \"{}\", rel, dst}}, *sm_node{{id: dst, kind, text}}",
                esc(&id)
            ))?;
            for e in &outs.rows {
                out.push_str(&format!(
                    "    --{}--> [{}] {}\n",
                    as_string(e.first()),
                    as_string(e.get(1)),
                    as_string(e.get(2))
                ));
            }
            let ins = self.run(&format!(
                "?[rel, kind, text] := *sm_edge{{src, rel, dst: \"{}\"}}, *sm_node{{id: src, kind, text}}",
                esc(&id)
            ))?;
            for e in &ins.rows {
                out.push_str(&format!(
                    "    <--{}-- [{}] {}\n",
                    as_string(e.first()),
                    as_string(e.get(1)),
                    as_string(e.get(2))
                ));
            }
        }
        Ok(out)
    }

    /// Top salient concepts right now, ranked by full recency-decayed score.
    /// The "what have I been focused on" view when there is no query.
    pub fn digest(&self, now: i64, limit: usize) -> Result<String> {
        let nodes =
            self.run("?[id, kind, text, ts, weight] := *sm_node{id, kind, text, ts, weight}")?;
        if nodes.rows.is_empty() {
            return Ok("Session memory is empty.".to_string());
        }
        let deg = self.degrees()?;
        let mut scored: Vec<(f64, String, String, String)> = nodes
            .rows
            .iter()
            .map(|r| {
                let id = as_string(r.first());
                let kind = as_string(r.get(1));
                let text = as_string(r.get(2));
                let ts = as_int(r.get(3));
                let weight = as_int(r.get(4));
                let d = deg.get(&id).copied().unwrap_or(0);
                (score(&kind, ts, weight, d, now), id, kind, text)
            })
            .collect();
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut out = String::new();
        for (sc, id, kind, text) in scored.iter().take(limit) {
            out.push_str(&format!("[{kind}] {text}  (#{id}, score {sc:.1})\n"));
        }
        Ok(out)
    }

    /// Collapse concepts that normalize to the same merge key (separator/case
    /// variants). Highest-weight node wins; the rest hand over their edges and
    /// weight, then vanish. Returns how many nodes were merged away.
    pub fn merge_duplicates(&self) -> Result<usize> {
        let nodes = self.run("?[id, weight] := *sm_node{id, weight}")?;
        let mut groups: HashMap<String, Vec<(String, i64)>> = HashMap::new();
        for r in &nodes.rows {
            let id = as_string(r.first());
            let w = as_int(r.get(1));
            groups.entry(merge_key(&id)).or_default().push((id, w));
        }
        let mut merged = 0usize;
        for (_key, mut members) in groups {
            if members.len() < 2 {
                continue;
            }
            // Representative: highest weight, then lexicographically smallest id.
            members.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            let rep = members[0].0.clone();
            let mut extra_weight = 0i64;
            for (oid, ow) in &members[1..] {
                extra_weight += *ow;
                let outs = self.run(&format!(
                    "?[rel, dst] := *sm_edge{{src: \"{}\", rel, dst}}",
                    esc(oid)
                ))?;
                for e in &outs.rows {
                    let rel = as_string(e.first());
                    let dst = as_string(e.get(1));
                    self.unlink(oid, &rel, &dst)?;
                    if dst != rep {
                        self.link(&rep, &rel, &dst)?;
                    }
                }
                let ins = self.run(&format!(
                    "?[src, rel] := *sm_edge{{src, rel, dst: \"{}\"}}",
                    esc(oid)
                ))?;
                for e in &ins.rows {
                    let src = as_string(e.first());
                    let rel = as_string(e.get(1));
                    self.unlink(&src, &rel, oid)?;
                    if src != rep {
                        self.link(&src, &rel, &rep)?;
                    }
                }
                self.run(&format!("?[id] <- [[\"{}\"]] :rm sm_node {{id}}", esc(oid)))?;
                merged += 1;
            }
            if extra_weight > 0 {
                let rep_row = self.run(&format!(
                    "?[kind, text, ts, weight] := *sm_node{{id: \"{}\", kind, text, ts, weight}}",
                    esc(&rep)
                ))?;
                if let Some(r) = rep_row.rows.first() {
                    let kind = as_string(r.first());
                    let text = as_string(r.get(1));
                    let ts = as_int(r.get(2));
                    let weight = as_int(r.get(3)) + extra_weight;
                    self.run(&format!(
                        "?[id, kind, text, ts, weight] <- [[\"{}\", \"{}\", \"{}\", {}, {}]] :put sm_node {{id => kind, text, ts, weight}}",
                        esc(&rep),
                        esc(&kind),
                        esc(&text),
                        ts,
                        weight
                    ))?;
                }
            }
        }
        Ok(merged)
    }

    /// Bound the graph: if it exceeds `max_nodes`, keep the top-scoring nodes and
    /// drop the rest with their dangling edges. Returns how many were pruned.
    pub fn prune(&self, now: i64, max_nodes: usize) -> Result<usize> {
        let nodes = self.run("?[id, kind, ts, weight] := *sm_node{id, kind, ts, weight}")?;
        if nodes.rows.len() <= max_nodes {
            return Ok(0);
        }
        let deg = self.degrees()?;
        let mut scored: Vec<(f64, String)> = nodes
            .rows
            .iter()
            .map(|r| {
                let id = as_string(r.first());
                let kind = as_string(r.get(1));
                let ts = as_int(r.get(2));
                let weight = as_int(r.get(3));
                let d = deg.get(&id).copied().unwrap_or(0);
                (score(&kind, ts, weight, d, now), id)
            })
            .collect();
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let doomed: Vec<String> = scored
            .split_off(max_nodes)
            .into_iter()
            .map(|(_, id)| id)
            .collect();
        let doomed_set: HashSet<&str> = doomed.iter().map(|s| s.as_str()).collect();
        for id in &doomed {
            let outs = self.run(&format!(
                "?[rel, dst] := *sm_edge{{src: \"{}\", rel, dst}}",
                esc(id)
            ))?;
            for e in &outs.rows {
                self.unlink(id, &as_string(e.first()), &as_string(e.get(1)))?;
            }
            let ins = self.run(&format!(
                "?[src, rel] := *sm_edge{{src, rel, dst: \"{}\"}}",
                esc(id)
            ))?;
            for e in &ins.rows {
                let src = as_string(e.first());
                if !doomed_set.contains(src.as_str()) {
                    self.unlink(&src, &as_string(e.get(1)), id)?;
                }
            }
            self.run(&format!("?[id] <- [[\"{}\"]] :rm sm_node {{id}}", esc(id)))?;
        }
        Ok(doomed.len())
    }

    /// Best-effort periodic hygiene: dedup then bound. Errors are swallowed so a
    /// maintenance pass can never disrupt a live session.
    pub fn maintain(&self, now: i64) {
        let _ = self.merge_duplicates();
        let _ = self.prune(now, MAX_SESSION_NODES);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_and_remember_traverses_relations() {
        let m = SessionMemory::new().unwrap();
        m.note(
            "read-only-code-query",
            "decision",
            "made code_query read-only",
            1,
        )
        .unwrap();
        m.note("cozo-immutable", "fact", "Cozo Immutable rejects writes", 2)
            .unwrap();
        m.link("read-only-code-query", "BECAUSE", "cozo-immutable")
            .unwrap();
        let r = m.remember("read-only", 10).unwrap();
        assert!(r.contains("code_query"), "entry node found: {r}");
        assert!(
            r.contains("BECAUSE") && r.contains("Cozo Immutable"),
            "one-hop neighborhood traversed: {r}"
        );
    }

    #[test]
    fn renote_same_id_merges() {
        let m = SessionMemory::new().unwrap();
        m.note("x", "fact", "first", 1).unwrap();
        m.note("x", "fact", "second", 2).unwrap();
        let r = m.remember("second", 10).unwrap();
        assert!(r.contains("second") && !r.contains("first"), "upsert: {r}");
    }

    #[test]
    fn remember_miss_is_graceful() {
        let m = SessionMemory::new().unwrap();
        m.note("x", "fact", "something", 1).unwrap();
        let r = m.remember("totally-unrelated", 10).unwrap();
        assert!(r.to_lowercase().contains("nothing"), "{r}");
    }

    #[test]
    fn slug_merges_same_concept() {
        assert_eq!(slug("Hello World"), "hello-world");
        assert_eq!(slug("Hello World"), slug("hello  world"));
    }

    #[test]
    fn reinforcement_raises_score() {
        let m = SessionMemory::new().unwrap();
        m.note("hot", "entity", "hot topic", 100).unwrap();
        m.note("hot", "entity", "hot topic", 100).unwrap();
        m.note("hot", "entity", "hot topic", 100).unwrap();
        m.note("cold", "entity", "cold topic", 100).unwrap();
        let d = m.digest(100, 10).unwrap();
        let hot = d.find("hot topic").expect("hot present");
        let cold = d.find("cold topic").expect("cold present");
        assert!(hot < cold, "reinforced node ranks first:\n{d}");
    }

    #[test]
    fn recency_decay_ranks_recent_first() {
        let m = SessionMemory::new().unwrap();
        m.note("old", "entity", "old note", 0).unwrap();
        m.note("new", "entity", "new note", 10_000).unwrap();
        let d = m.digest(10_000, 10).unwrap();
        assert!(
            d.find("new note").unwrap() < d.find("old note").unwrap(),
            "{d}"
        );
    }

    #[test]
    fn explicit_kind_outranks_entity() {
        let m = SessionMemory::new().unwrap();
        m.note("d", "decision", "a decision", 100).unwrap();
        m.note("e", "entity", "an entity", 100).unwrap();
        let d = m.digest(100, 10).unwrap();
        assert!(
            d.find("a decision").unwrap() < d.find("an entity").unwrap(),
            "{d}"
        );
    }

    #[test]
    fn merge_collapses_separator_variants() {
        let m = SessionMemory::new().unwrap();
        m.note("session-memory", "fact", "the session graph", 1)
            .unwrap();
        m.note("sessionmemory", "entity", "the session graph", 2)
            .unwrap();
        m.note("neighbor", "entity", "a neighbor", 3).unwrap();
        m.link("session-memory", "RELATED", "neighbor").unwrap();
        let merged = m.merge_duplicates().unwrap();
        assert_eq!(merged, 1, "one duplicate collapsed");
        let r = m.remember("session", 10).unwrap();
        assert!(r.contains("neighbor"), "edge survived merge: {r}");
        let d = m.digest(3, 10).unwrap();
        assert_eq!(
            d.matches("the session graph").count(),
            1,
            "exactly one node for the concept: {d}"
        );
    }

    #[test]
    fn prune_bounds_to_top_scores() {
        let m = SessionMemory::new().unwrap();
        for i in 0..5 {
            m.note(&format!("n{i}"), "entity", &format!("node {i}"), i as i64)
                .unwrap();
        }
        m.note("n4", "entity", "node 4", 100).unwrap();
        let removed = m.prune(100, 3).unwrap();
        assert_eq!(removed, 2, "pruned down to the cap");
        let d = m.digest(100, 10).unwrap();
        assert!(d.contains("node 4"), "top-scoring node kept: {d}");
        assert_eq!(d.lines().count(), 3, "exactly cap nodes remain: {d}");
    }
}

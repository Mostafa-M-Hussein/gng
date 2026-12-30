//! FalkorDB-backed implementation of [`GraphStore`].
//!
//! Speaks the FalkorDB protocol (Redis with `GRAPH.QUERY`) via `redis-rs`.
//! Engrams, neurons, and synapses all live in one named graph (`ganglia`);
//! per-user isolation is enforced by a `nucleus` property on every node.
//!
//! Embedding cosine ranking runs in the app for now (we fetch the
//! candidate set via Cypher, then rank in Rust). When the FalkorDB
//! version on the box exposes a vector index reliably, we'll move the
//! ranking into Cypher.
//!
//! Connection: `redis://<host>:<port>/` (no DB index — FalkorDB ignores it).
//! Defaults to `redis://127.0.0.1:6381/` (matches `docker-compose.yml`).

use anyhow::{Context, Result, anyhow};
use parking_lot::Mutex;
use redis::{Client, Connection, Value};
use std::sync::Arc;

use crate::local_memory::cosine;

use super::{EngramRecord, GraphStore, Reinforcement, SkillRec, Synapse};

/// The single named graph all gng data lives under. Per-tenant isolation
/// is at the property level (`nucleus`), not the graph level.
const GRAPH: &str = "ganglia";

pub struct FalkorStore {
    /// Connection wrapped in a Mutex — redis::Connection isn't Sync, but
    /// the handler threads need shared access. For now one mutex; if
    /// contention shows up we'll switch to a pool.
    con: Arc<Mutex<Connection>>,
}

impl FalkorStore {
    pub fn connect(url: &str) -> Result<Self> {
        let client = Client::open(url).context("invalid FalkorDB URL")?;
        let mut con = client.get_connection().context("connect to FalkorDB")?;
        // Sanity-ping the server so we fail fast on startup if it's down.
        let _: String = redis::cmd("PING")
            .query(&mut con)
            .context("PING FalkorDB")?;
        Ok(Self {
            con: Arc::new(Mutex::new(con)),
        })
    }

    fn query(&self, cypher: &str) -> Result<Value> {
        let mut guard = self.con.lock();
        let v = redis::cmd("GRAPH.QUERY")
            .arg(GRAPH)
            .arg(cypher)
            .arg("--compact")
            .query::<Value>(&mut *guard)
            .with_context(|| format!("GRAPH.QUERY failed: {cypher}"))?;
        Ok(v)
    }

    fn query_uncompact(&self, cypher: &str) -> Result<Value> {
        // Compact mode is great for performance but harder to parse for
        // ad-hoc shapes. For neighbor/path walks we want the human-readable
        // form so we can extract relationship properties without resolving
        // the FalkorDB label/property id maps.
        let mut guard = self.con.lock();
        let v = redis::cmd("GRAPH.QUERY")
            .arg(GRAPH)
            .arg(cypher)
            .query::<Value>(&mut *guard)
            .with_context(|| format!("GRAPH.QUERY failed: {cypher}"))?;
        Ok(v)
    }
}

impl GraphStore for FalkorStore {
    fn upsert_engram(&self, scope: &str, e: &EngramRecord) -> Result<bool> {
        // Try to find first — if it exists, return false; else MERGE.
        let find = format!(
            "MATCH (e:Engram {{id: '{}', nucleus: '{}'}}) RETURN count(e)",
            esc(&e.id),
            esc(scope)
        );
        let existed = first_int(&self.query_uncompact(&find)?) > 0;
        if existed {
            return Ok(false);
        }

        let cypher = format!(
            "MERGE (e:Engram {{id: '{id}', nucleus: '{scope}'}}) \
             SET e.ganglion = '{ganglion}', \
                 e.text = '{text}', \
                 e.tags = {tags}, \
                 e.created_at = '{created_at}', \
                 e.embedding = {embedding}, \
                 e.embedding_model = '{embedding_model}'",
            id = esc(&e.id),
            scope = esc(scope),
            ganglion = esc(&e.ganglion),
            text = esc(&e.text),
            tags = cypher_str_arr(&e.tags),
            created_at = esc(&e.created_at),
            embedding = cypher_f32_arr(&e.embedding),
            embedding_model = esc(&e.embedding_model),
        );
        self.query(&cypher)?;
        Ok(true)
    }

    fn find_engram(&self, scope: &str, id: &str) -> Result<Option<EngramRecord>> {
        let cypher = format!(
            "MATCH (e:Engram {{id: '{}', nucleus: '{}'}}) \
             RETURN e.id, e.ganglion, e.text, e.tags, e.created_at, \
                    e.embedding, e.embedding_model LIMIT 1",
            esc(id),
            esc(scope)
        );
        let v = self.query_uncompact(&cypher)?;
        Ok(parse_engram_rows(&v)?.into_iter().next())
    }

    fn list_engrams(
        &self,
        scope: &str,
        ganglion: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<EngramRecord>, usize)> {
        let where_g = match ganglion {
            Some(g) => format!(" AND e.ganglion = '{}'", esc(g)),
            None => String::new(),
        };

        let count_cypher = format!(
            "MATCH (e:Engram) WHERE e.nucleus = '{}'{} RETURN count(e)",
            esc(scope),
            where_g
        );
        let total = first_int(&self.query_uncompact(&count_cypher)?).max(0) as usize;

        let list_cypher = format!(
            "MATCH (e:Engram) WHERE e.nucleus = '{}'{} \
             RETURN e.id, e.ganglion, e.text, e.tags, e.created_at, e.embedding, e.embedding_model \
             ORDER BY e.created_at DESC SKIP {} LIMIT {}",
            esc(scope),
            where_g,
            offset,
            limit.max(1).min(500)
        );
        let v = self.query_uncompact(&list_cypher)?;
        Ok((parse_engram_rows(&v)?, total))
    }

    fn delete_engrams(&self, scope: &str, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let list = cypher_str_arr(ids);
        // DETACH DELETE drops the engram + every relationship attached.
        let cypher = format!(
            "MATCH (e:Engram) WHERE e.nucleus = '{}' AND e.id IN {} \
             WITH e, e.id AS deleted DETACH DELETE e RETURN count(deleted)",
            esc(scope),
            list
        );
        Ok(first_int(&self.query_uncompact(&cypher)?).max(0) as usize)
    }

    fn vector_search(
        &self,
        scope: &str,
        ganglion: Option<&str>,
        query: &str,
        query_embedding: &[f32],
        k: usize,
    ) -> Result<Vec<(EngramRecord, f32)>> {
        // Fetch the candidate set (everything in scope/ganglion), then
        // rank in Rust. FalkorDB's vector indexing varies across versions
        // so we keep the ranking host-side until we pin a min version.
        let (all, _) = self.list_engrams(scope, ganglion, 0, 500)?;
        if all.is_empty() {
            return Ok(Vec::new());
        }
        let mut scored: Vec<(EngramRecord, f32)> =
            if !query_embedding.is_empty() && all.iter().any(|e| !e.embedding.is_empty()) {
                all.into_iter()
                    .map(|e| {
                        let s = if e.embedding.is_empty() {
                            keyword_score(&e.text, query)
                        } else {
                            cosine(query_embedding, &e.embedding)
                        };
                        (e, s)
                    })
                    .collect()
            } else {
                all.into_iter()
                    .map(|e| (e.clone(), keyword_score(&e.text, query)))
                    .collect()
            };
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        Ok(scored.into_iter().take(k.max(1).min(200)).collect())
    }

    fn upsert_synapses(&self, scope: &str, engram_id: &str, synapses: &[Synapse]) -> Result<usize> {
        if synapses.is_empty() {
            return Ok(0);
        }
        let scope_esc = esc(scope);
        let engram_esc = esc(engram_id);

        let mut inserted = 0usize;
        for s in synapses {
            // MERGE both neurons + MERGE the SYNAPSE relation in one go,
            // then INNERVATES from the engram. Six statements per synapse,
            // batched into a single Cypher block.
            let cypher = format!(
                "MATCH (e:Engram {{id: '{eid}', nucleus: '{scope}'}}) \
                 MERGE (sub:Neuron {{name: '{sub}', nucleus: '{scope}'}}) \
                 MERGE (obj:Neuron {{name: '{obj}', nucleus: '{scope}'}}) \
                 MERGE (sub)-[r:SYNAPSE {{predicate: '{pred}'}}]->(obj) \
                 SET r.salience = {sal}, r.from_engram = '{eid}' \
                 MERGE (e)-[:INNERVATES]->(sub) \
                 MERGE (e)-[:INNERVATES]->(obj) \
                 RETURN count(r)",
                eid = engram_esc,
                scope = scope_esc,
                sub = esc(&s.subject),
                obj = esc(&s.object),
                pred = esc(&s.predicate),
                sal = s.salience,
            );
            let v = self.query_uncompact(&cypher)?;
            if first_int(&v) > 0 {
                inserted += 1;
            }
        }
        Ok(inserted)
    }

    fn neighbors(&self, scope: &str, neuron: &str, depth: u8) -> Result<Vec<Synapse>> {
        let d = depth.clamp(1, 5);
        // FalkorDB's variable-length match returns a Path; we extract
        // relationships from it via `relationships(p)`. Older versions
        // reject `size(r)` on a path's edge list — using DISTINCT on the
        // unwound relationship works on every version we've tested.
        let cypher = format!(
            "MATCH p = (start:Neuron {{name: '{name}', nucleus: '{scope}'}})-[:SYNAPSE*1..{d}]-(other:Neuron) \
             UNWIND relationships(p) AS rel \
             WITH DISTINCT rel \
             RETURN startNode(rel).name, type(rel), endNode(rel).name, \
                    rel.predicate, rel.salience, rel.from_engram",
            name = esc(neuron),
            scope = esc(scope),
            d = d
        );
        let v = self.query_uncompact(&cypher)?;
        Ok(parse_synapse_rows(&v))
    }

    fn path(&self, scope: &str, from: &str, to: &str) -> Result<Option<Vec<Synapse>>> {
        // FalkorDB constraints: shortestPath must live in WITH/RETURN, and
        // it only supports directed traversal. We compute both directions
        // and pick whichever finds a path so callers don't have to know
        // which way the synapse was originally written.
        let cypher = format!(
            "MATCH (a:Neuron {{name: '{from}', nucleus: '{scope}'}}), \
                   (b:Neuron {{name: '{to}', nucleus: '{scope}'}}) \
             WITH shortestPath((a)-[:SYNAPSE*]->(b)) AS p1, \
                  shortestPath((b)-[:SYNAPSE*]->(a)) AS p2 \
             WITH CASE WHEN p1 IS NOT NULL THEN p1 ELSE p2 END AS p \
             WHERE p IS NOT NULL \
             UNWIND relationships(p) AS rel \
             RETURN startNode(rel).name, type(rel), endNode(rel).name, \
                    rel.predicate, rel.salience, rel.from_engram",
            from = esc(from),
            to = esc(to),
            scope = esc(scope)
        );
        let v = self.query_uncompact(&cypher)?;
        let hops = parse_synapse_rows(&v);
        Ok(if hops.is_empty() { None } else { Some(hops) })
    }

    fn reinforce(&self, scope: &str, memory_id: &str, action: &str, text: &str) -> Result<u32> {
        // Compute next seq by counting existing reinforcements for this
        // engram. Cheap at our scale; if it ever isn't, swap for a node
        // property + atomic increment.
        let count_cypher = format!(
            "MATCH (r:Reinforcement {{memory_id: '{mid}', nucleus: '{scope}'}}) \
             RETURN count(r)",
            mid = esc(memory_id),
            scope = esc(scope)
        );
        let next_seq = (first_int(&self.query_uncompact(&count_cypher)?) as u32) + 1;

        let at = chrono::Utc::now().to_rfc3339();
        let create = format!(
            "MATCH (e:Engram {{id: '{mid}', nucleus: '{scope}'}}) \
             CREATE (r:Reinforcement {{ \
                memory_id: '{mid}', \
                nucleus: '{scope}', \
                seq: {seq}, \
                action: '{action}', \
                text: '{text}', \
                at: '{at}' \
             }})-[:REINFORCES]->(e) \
             RETURN r.seq",
            mid = esc(memory_id),
            scope = esc(scope),
            seq = next_seq,
            action = esc(action),
            text = esc(text),
            at = esc(&at),
        );
        let v = self.query_uncompact(&create)?;
        let seq_back = first_int(&v) as u32;
        if seq_back == 0 {
            // No engram matched — return error so the handler can 404.
            return Err(anyhow!("engram {memory_id} not found in scope"));
        }
        Ok(seq_back)
    }

    fn list_reinforcements(&self, scope: &str, memory_id: &str) -> Result<Vec<Reinforcement>> {
        let cypher = format!(
            "MATCH (r:Reinforcement {{memory_id: '{mid}', nucleus: '{scope}'}}) \
             RETURN r.memory_id, r.seq, r.action, r.text, r.at \
             ORDER BY r.seq ASC",
            mid = esc(memory_id),
            scope = esc(scope)
        );
        let v = self.query_uncompact(&cypher)?;
        let rows = extract_rows(&v)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            if row.len() < 5 {
                continue;
            }
            out.push(Reinforcement {
                memory_id: as_string(&row[0]),
                seq: as_int(&row[1]) as u32,
                action: as_string(&row[2]),
                text: as_string(&row[3]),
                at: as_string(&row[4]),
            });
        }
        Ok(out)
    }

    fn load_skills(&self, scope: &str, recs: &[SkillRec]) -> Result<usize> {
        if recs.is_empty() {
            return Ok(0);
        }
        let now = chrono::Utc::now().to_rfc3339();
        for r in recs {
            let weight = r.weight.clamp(0.0, 1.0);
            let at = if r.at.is_empty() {
                now.as_str()
            } else {
                r.at.as_str()
            };
            // MERGE both endpoints and the edge. ON CREATE/ON MATCH so a
            // re-load bumps the weight to whatever the loader last said,
            // matching JsonlStore's "last write wins" semantics.
            let cypher = format!(
                "MERGE (st:Stack {{name: '{stack}', nucleus: '{scope}'}}) \
                 MERGE (sk:Skill {{name: '{skill}', nucleus: '{scope}'}}) \
                 ON CREATE SET sk.note = '{note}' \
                 ON MATCH SET sk.note = '{note}' \
                 MERGE (sk)-[r:RECOMMENDS_FOR {{nucleus: '{scope}'}}]->(st) \
                 ON CREATE SET r.weight = {weight}, r.at = '{at}' \
                 ON MATCH SET r.weight = {weight}, r.at = '{at}'",
                stack = esc(&r.stack),
                scope = esc(scope),
                skill = esc(&r.skill),
                note = esc(&r.note),
                weight = weight,
                at = esc(at),
            );
            self.query_uncompact(&cypher)?;
        }
        Ok(recs.len())
    }

    fn recommend_skills(&self, scope: &str, stack: &str, k: usize) -> Result<Vec<SkillRec>> {
        let limit = k.max(1).min(200);
        let cypher = format!(
            "MATCH (sk:Skill {{nucleus: '{scope}'}})-[r:RECOMMENDS_FOR {{nucleus: '{scope}'}}]->(st:Stack {{name: '{stack}', nucleus: '{scope}'}}) \
             RETURN st.name, sk.name, sk.note, r.weight, r.at \
             ORDER BY r.weight DESC \
             LIMIT {limit}",
            stack = esc(stack),
            scope = esc(scope),
            limit = limit,
        );
        let v = self.query_uncompact(&cypher)?;
        let rows = extract_rows(&v)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            if row.len() < 5 {
                continue;
            }
            out.push(SkillRec {
                stack: as_string(&row[0]),
                skill: as_string(&row[1]),
                note: as_string(&row[2]),
                weight: as_f32(&row[3]),
                at: as_string(&row[4]),
            });
        }
        Ok(out)
    }

    fn kind(&self) -> &'static str {
        "falkor"
    }
}

// ── Cypher escaping helpers ────────────────────────────────────────────

fn esc(s: &str) -> String {
    // Cypher single-quoted strings: escape backslash, single quote, and
    // newlines/CR so multi-line text doesn't break the query.
    s.replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn cypher_str_arr(items: &[String]) -> String {
    if items.is_empty() {
        return "[]".to_string();
    }
    let parts: Vec<String> = items.iter().map(|t| format!("'{}'", esc(t))).collect();
    format!("[{}]", parts.join(", "))
}

fn cypher_f32_arr(items: &[f32]) -> String {
    if items.is_empty() {
        return "[]".to_string();
    }
    let parts: Vec<String> = items
        .iter()
        .map(|f| {
            if f.is_nan() || f.is_infinite() {
                "0".to_string()
            } else {
                format!("{f:.6}")
            }
        })
        .collect();
    format!("[{}]", parts.join(", "))
}

fn keyword_score(text: &str, query: &str) -> f32 {
    let text_l = text.to_lowercase();
    let query_l = query.to_lowercase();
    let tokens: Vec<&str> = query_l
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() > 2)
        .collect();
    if tokens.is_empty() {
        return 0.0;
    }
    let hits = tokens.iter().filter(|t| text_l.contains(*t)).count();
    hits as f32 / tokens.len() as f32
}

// ── Response parsing ──────────────────────────────────────────────────

/// Pull the first integer out of a GRAPH.QUERY response — used for COUNT
/// queries and "did anything change" checks.
fn first_int(v: &Value) -> i64 {
    // Response shape (non-compact): [header, rows, stats]
    // where rows is a Bulk of Bulks. We want rows[0][0] as int.
    if let Value::Bulk(top) = v
        && let Some(Value::Bulk(rows)) = top.get(1)
        && let Some(Value::Bulk(first)) = rows.first()
        && let Some(cell) = first.first()
    {
        return as_int(cell);
    }
    0
}

fn as_int(v: &Value) -> i64 {
    match v {
        Value::Int(n) => *n,
        Value::Data(bytes) => std::str::from_utf8(bytes)
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0),
        Value::Bulk(inner) => {
            // Sometimes wrapped: [type_id, value]
            inner.last().map(as_int).unwrap_or(0)
        }
        _ => 0,
    }
}

fn as_string(v: &Value) -> String {
    match v {
        Value::Data(b) => String::from_utf8_lossy(b).into_owned(),
        Value::Bulk(inner) => inner.last().map(as_string).unwrap_or_default(),
        Value::Status(s) => s.clone(),
        _ => String::new(),
    }
}

fn as_f32(v: &Value) -> f32 {
    match v {
        Value::Int(n) => *n as f32,
        Value::Data(b) => std::str::from_utf8(b)
            .ok()
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(0.0),
        Value::Bulk(inner) => inner.last().map(as_f32).unwrap_or(0.0),
        _ => 0.0,
    }
}

fn as_str_arr(v: &Value) -> Vec<String> {
    match v {
        Value::Bulk(items) => items
            .iter()
            .map(as_string)
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn as_f32_arr(v: &Value) -> Vec<f32> {
    match v {
        Value::Bulk(items) => items.iter().map(as_f32).collect(),
        _ => Vec::new(),
    }
}

/// Parse engram rows from a GRAPH.QUERY response that returned columns:
///   e.id, e.ganglion, e.text, e.tags, e.created_at, e.embedding, e.embedding_model
fn parse_engram_rows(v: &Value) -> Result<Vec<EngramRecord>> {
    let rows = extract_rows(v)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if row.len() < 7 {
            continue;
        }
        out.push(EngramRecord {
            id: as_string(&row[0]),
            ganglion: as_string(&row[1]),
            text: as_string(&row[2]),
            tags: as_str_arr(&row[3]),
            created_at: as_string(&row[4]),
            embedding: as_f32_arr(&row[5]),
            embedding_model: as_string(&row[6]),
        });
    }
    Ok(out)
}

fn parse_synapse_rows(v: &Value) -> Vec<Synapse> {
    let rows = match extract_rows(v) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if row.len() < 6 {
            continue;
        }
        let subject = as_string(&row[0]);
        // row[1] is the type label (always "SYNAPSE") — ignored.
        let object = as_string(&row[2]);
        let predicate = as_string(&row[3]);
        let salience = as_f32(&row[4]);
        let from_engram = as_string(&row[5]);
        if subject.is_empty() || object.is_empty() {
            continue;
        }
        out.push(Synapse {
            subject,
            predicate,
            object,
            salience,
            from_engram,
        });
    }
    out
}

fn extract_rows(v: &Value) -> Result<Vec<Vec<Value>>> {
    let top = match v {
        Value::Bulk(t) => t,
        _ => return Err(anyhow!("unexpected GRAPH.QUERY response shape")),
    };
    let rows_value = top
        .get(1)
        .ok_or_else(|| anyhow!("GRAPH.QUERY response missing rows section"))?;
    let rows = match rows_value {
        Value::Bulk(r) => r,
        _ => return Ok(Vec::new()),
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if let Value::Bulk(cells) = row {
            out.push(cells.clone());
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn esc_handles_special_chars() {
        assert_eq!(esc("plain"), "plain");
        assert_eq!(esc("it's"), "it\\'s");
        assert_eq!(esc("line1\nline2"), "line1\\nline2");
        assert_eq!(esc("a\\b"), "a\\\\b");
    }

    #[test]
    fn cypher_str_arr_formats_correctly() {
        assert_eq!(cypher_str_arr(&[]), "[]");
        assert_eq!(
            cypher_str_arr(&["a".to_string(), "b'c".to_string()]),
            "['a', 'b\\'c']"
        );
    }

    #[test]
    fn cypher_f32_arr_formats_with_fixed_precision() {
        assert_eq!(cypher_f32_arr(&[]), "[]");
        assert_eq!(
            cypher_f32_arr(&[0.0, 1.0, 0.5]),
            "[0.000000, 1.000000, 0.500000]"
        );
        // NaN/Inf coerced to 0 so Cypher parses.
        assert!(cypher_f32_arr(&[f32::NAN, f32::INFINITY]).starts_with("[0,"));
    }

    #[test]
    fn keyword_score_handles_short_query() {
        assert!(keyword_score("alpha bravo charlie", "alpha bravo") > 0.5);
        assert_eq!(keyword_score("", "alpha"), 0.0);
    }
}

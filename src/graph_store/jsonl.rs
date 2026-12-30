//! JSONL-backed implementation of [`GraphStore`]. Wraps the same
//! primitives `local_memory` and `memory_server` have used since v0.9.80.
//! No graph ops — `neighbors` and `path` return empty results so JSONL
//! deployments degrade gracefully.
//!
//! Storage path: `~/.gng/memory/server__<scope>__<ganglion>.jsonl`,
//! same naming used elsewhere in the codebase.

use anyhow::{Result, anyhow};
use std::path::PathBuf;

use crate::local_memory::{self, LocalMemoryEntry, cosine};

use super::{EngramRecord, GraphStore, Reinforcement, SkillRec, Synapse};

pub struct JsonlStore;

impl JsonlStore {
    pub fn new() -> Self {
        Self
    }

    fn project_key(scope: &str, ganglion: &str) -> String {
        format!("server__{}__{}", sanitize(scope), sanitize(ganglion))
    }

    /// Load every engram across every ganglion this scope owns. Used by
    /// list/delete/search when the caller doesn't pin a ganglion.
    fn load_all_for_scope(scope: &str) -> Result<Vec<LocalMemoryEntry>> {
        let mut out = Vec::new();
        for project in list_scope_projects(scope)? {
            if let Ok(entries) = local_memory::load_all(&project) {
                out.extend(entries);
            }
        }
        Ok(out)
    }
}

impl Default for JsonlStore {
    fn default() -> Self {
        Self::new()
    }
}

impl GraphStore for JsonlStore {
    fn upsert_engram(&self, scope: &str, engram: &EngramRecord) -> Result<bool> {
        let project = Self::project_key(scope, &engram.ganglion);
        let existing = local_memory::load_all(&project).unwrap_or_default();
        if existing.iter().any(|e| e.id == engram.id) {
            return Ok(false);
        }
        let entry = engram_to_entry(engram, &project);
        local_memory::append(&project, &entry)?;
        Ok(true)
    }

    fn find_engram(&self, scope: &str, id: &str) -> Result<Option<EngramRecord>> {
        for project in list_scope_projects(scope)? {
            if let Ok(entries) = local_memory::load_all(&project)
                && let Some(found) = entries.into_iter().find(|e| e.id == id)
            {
                return Ok(Some(entry_to_engram(found)));
            }
        }
        Ok(None)
    }

    fn list_engrams(
        &self,
        scope: &str,
        ganglion: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<EngramRecord>, usize)> {
        let mut entries = match ganglion {
            Some(g) => local_memory::load_all(&Self::project_key(scope, g)).unwrap_or_default(),
            None => Self::load_all_for_scope(scope)?,
        };
        entries.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        let total = entries.len();
        let end = (offset + limit).min(total);
        let start = offset.min(total);
        let page: Vec<EngramRecord> = entries[start..end]
            .iter()
            .map(|e| entry_to_engram(e.clone()))
            .collect();
        Ok((page, total))
    }

    fn delete_engrams(&self, scope: &str, ids: &[String]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let id_set: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
        let mut deleted = 0usize;
        for project in list_scope_projects(scope)? {
            let mut entries = local_memory::load_all(&project).unwrap_or_default();
            let before = entries.len();
            entries.retain(|e| !id_set.contains(e.id.as_str()));
            if entries.len() != before {
                local_memory::rewrite(&project, &entries)?;
                deleted += before - entries.len();
            }
        }
        Ok(deleted)
    }

    fn vector_search(
        &self,
        scope: &str,
        ganglion: Option<&str>,
        query: &str,
        query_embedding: &[f32],
        k: usize,
    ) -> Result<Vec<(EngramRecord, f32)>> {
        let entries = match ganglion {
            Some(g) => local_memory::load_all(&Self::project_key(scope, g)).unwrap_or_default(),
            None => Self::load_all_for_scope(scope)?,
        };
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let mut scored: Vec<(LocalMemoryEntry, f32)> =
            if !query_embedding.is_empty() && entries.iter().any(|e| !e.embedding.is_empty()) {
                entries
                    .into_iter()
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
                entries
                    .into_iter()
                    .map(|e| {
                        let s = keyword_score(&e.text, query);
                        (e, s)
                    })
                    .collect()
            };
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let out: Vec<(EngramRecord, f32)> = scored
            .into_iter()
            .take(k.max(1).min(200))
            .map(|(e, s)| (entry_to_engram(e), s))
            .collect();
        Ok(out)
    }

    fn upsert_synapses(
        &self,
        _scope: &str,
        _engram_id: &str,
        _synapses: &[Synapse],
    ) -> Result<usize> {
        // JSONL has no graph layer. Accept the call as a no-op so callers
        // don't have to branch — the synapses just don't get persisted.
        Ok(0)
    }

    fn neighbors(&self, _scope: &str, _neuron: &str, _depth: u8) -> Result<Vec<Synapse>> {
        Ok(Vec::new())
    }

    fn path(&self, _scope: &str, _from: &str, _to: &str) -> Result<Option<Vec<Synapse>>> {
        Ok(None)
    }

    fn reinforce(&self, scope: &str, memory_id: &str, action: &str, text: &str) -> Result<u32> {
        let path = reinforcement_path(scope)?;
        // Load existing to compute next seq for this memory_id.
        let existing = load_reinforcements_file(&path)?;
        let next_seq = existing
            .iter()
            .filter(|r| r.memory_id == memory_id)
            .map(|r| r.seq)
            .max()
            .map(|s| s + 1)
            .unwrap_or(1);
        let r = Reinforcement {
            memory_id: memory_id.to_string(),
            seq: next_seq,
            action: action.to_string(),
            text: text.to_string(),
            at: chrono::Utc::now().to_rfc3339(),
        };
        append_reinforcement(&path, &r)?;
        Ok(next_seq)
    }

    fn list_reinforcements(&self, scope: &str, memory_id: &str) -> Result<Vec<Reinforcement>> {
        let path = reinforcement_path(scope)?;
        let all = load_reinforcements_file(&path)?;
        let mut filtered: Vec<Reinforcement> = all
            .into_iter()
            .filter(|r| r.memory_id == memory_id)
            .collect();
        filtered.sort_by_key(|r| r.seq);
        Ok(filtered)
    }

    fn load_skills(&self, scope: &str, recs: &[SkillRec]) -> Result<usize> {
        if recs.is_empty() {
            return Ok(0);
        }
        let path = skills_path(scope)?;
        // Idempotent merge: load existing, replace any (stack, skill) tuple
        // that the new batch covers, then rewrite. Last write wins so users
        // can re-load to bump weights.
        let mut existing = load_skills_file(&path)?;
        let new_keys: std::collections::HashSet<(String, String)> = recs
            .iter()
            .map(|r| (r.stack.clone(), r.skill.clone()))
            .collect();
        existing.retain(|r| !new_keys.contains(&(r.stack.clone(), r.skill.clone())));
        let now = chrono::Utc::now().to_rfc3339();
        for r in recs {
            existing.push(SkillRec {
                stack: r.stack.clone(),
                skill: r.skill.clone(),
                note: r.note.clone(),
                weight: r.weight.clamp(0.0, 1.0),
                at: if r.at.is_empty() {
                    now.clone()
                } else {
                    r.at.clone()
                },
            });
        }
        rewrite_skills_file(&path, &existing)?;
        Ok(recs.len())
    }

    fn recommend_skills(&self, scope: &str, stack: &str, k: usize) -> Result<Vec<SkillRec>> {
        let path = skills_path(scope)?;
        let mut all = load_skills_file(&path)?;
        all.retain(|r| r.stack == stack);
        all.sort_by(|a, b| {
            b.weight
                .partial_cmp(&a.weight)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        all.truncate(k.max(1).min(200));
        Ok(all)
    }

    fn kind(&self) -> &'static str {
        "jsonl"
    }
}

// ── Conversions + helpers ─────────────────────────────────────────────

fn engram_to_entry(e: &EngramRecord, project: &str) -> LocalMemoryEntry {
    LocalMemoryEntry {
        id: e.id.clone(),
        text: e.text.clone(),
        tags: e.tags.clone(),
        created_at: e.created_at.clone(),
        project: project.to_string(),
        embedding: e.embedding.clone(),
        embedding_model: e.embedding_model.clone(),
        category: String::new(),
        status: String::new(),
    }
}

fn entry_to_engram(e: LocalMemoryEntry) -> EngramRecord {
    // The `project` field on disk is the `server__<scope>__<ganglion>`
    // prefix; carve the ganglion back out.
    let ganglion = e
        .project
        .splitn(3, "__")
        .nth(2)
        .unwrap_or(&e.project)
        .to_string();
    EngramRecord {
        id: e.id,
        ganglion,
        text: e.text,
        tags: e.tags,
        created_at: e.created_at,
        embedding: e.embedding,
        embedding_model: e.embedding_model,
    }
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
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

fn list_scope_projects(scope: &str) -> Result<Vec<String>> {
    let dir = memory_dir()?;
    let prefix = format!("server__{}__", sanitize(scope));
    let mut out = Vec::new();
    if !dir.exists() {
        return Ok(out);
    }
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(stem) = name.strip_suffix(".jsonl")
            && stem.starts_with(&prefix)
        {
            out.push(stem.to_string());
        }
    }
    Ok(out)
}

fn memory_dir() -> Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("HOME not set"))?;
    Ok(home.join(".gng").join("memory"))
}

fn reinforcement_path(scope: &str) -> Result<PathBuf> {
    let dir = memory_dir()?;
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("reinforcements__{}.jsonl", sanitize(scope))))
}

fn load_reinforcements_file(path: &std::path::Path) -> Result<Vec<Reinforcement>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(path)?;
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(r) = serde_json::from_str::<Reinforcement>(line) {
            out.push(r);
        }
    }
    Ok(out)
}

fn append_reinforcement(path: &std::path::Path, r: &Reinforcement) -> Result<()> {
    use std::io::Write;
    let line = serde_json::to_string(r)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{}", line)?;
    Ok(())
}

fn skills_path(scope: &str) -> Result<PathBuf> {
    let dir = memory_dir()?;
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("skills__{}.jsonl", sanitize(scope))))
}

fn load_skills_file(path: &std::path::Path) -> Result<Vec<SkillRec>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(path)?;
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(r) = serde_json::from_str::<SkillRec>(line) {
            out.push(r);
        }
    }
    Ok(out)
}

fn rewrite_skills_file(path: &std::path::Path, recs: &[SkillRec]) -> Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)?;
    for r in recs {
        let line = serde_json::to_string(r)?;
        writeln!(f, "{}", line)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::MutexGuard;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Bundles the shared HOME mutex guard together with a HOME-restoring
    /// guard. Field order matters: `_home` drops first (restoring HOME),
    /// then `_lock` drops (releasing the mutex) — so the next test to
    /// acquire the lock always sees a correctly-restored HOME.
    #[allow(dead_code)]
    struct HomeTestGuard(crate::local_memory::HomeGuard, MutexGuard<'static, ()>);

    fn fresh_home() -> (HomeTestGuard, tempfile::TempDir) {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let guard = crate::local_memory::home_lock();
        let home_guard = crate::local_memory::guard_home();
        let dir = tempfile::Builder::new()
            .prefix(&format!("gng_jsonl_store_test_{}_", seq))
            .tempdir()
            .unwrap();
        unsafe {
            std::env::set_var("HOME", dir.path());
        }
        (HomeTestGuard(home_guard, guard), dir)
    }

    fn make_engram(id: &str, g: &str, text: &str, ts: &str, emb: Vec<f32>) -> EngramRecord {
        EngramRecord {
            id: id.to_string(),
            ganglion: g.to_string(),
            text: text.to_string(),
            tags: vec![],
            created_at: ts.to_string(),
            embedding: emb,
            embedding_model: "test".to_string(),
        }
    }

    #[test]
    fn upsert_then_find() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        let s = JsonlStore::new();
        let e = make_engram("e1", "alpha", "hello", "2026-05-16T10:00:00Z", vec![]);
        assert!(s.upsert_engram("alice", &e).unwrap());
        // duplicate insert returns false
        assert!(!s.upsert_engram("alice", &e).unwrap());

        let got = s.find_engram("alice", "e1").unwrap().unwrap();
        assert_eq!(got.id, "e1");
        assert_eq!(got.ganglion, "alpha");
    }

    #[test]
    fn isolation_between_scopes() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        let s = JsonlStore::new();
        s.upsert_engram(
            "alice",
            &make_engram("e1", "alpha", "alice-data", "2026-05-16T10:00:00Z", vec![]),
        )
        .unwrap();
        s.upsert_engram(
            "bob",
            &make_engram("e2", "alpha", "bob-data", "2026-05-16T10:00:00Z", vec![]),
        )
        .unwrap();
        let (alice, total_a) = s.list_engrams("alice", None, 0, 50).unwrap();
        let (bob, total_b) = s.list_engrams("bob", None, 0, 50).unwrap();
        assert_eq!(total_a, 1);
        assert_eq!(total_b, 1);
        assert_eq!(alice[0].id, "e1");
        assert_eq!(bob[0].id, "e2");
    }

    #[test]
    fn list_pagination() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        let s = JsonlStore::new();
        for i in 0..5 {
            let ts = format!("2026-05-16T10:0{}:00Z", i);
            s.upsert_engram(
                "alice",
                &make_engram(&format!("e{i}"), "alpha", &format!("t{i}"), &ts, vec![]),
            )
            .unwrap();
        }
        let (page, total) = s.list_engrams("alice", None, 0, 2).unwrap();
        assert_eq!(total, 5);
        assert_eq!(page.len(), 2);
        // newest first
        assert_eq!(page[0].id, "e4");
        assert_eq!(page[1].id, "e3");

        let (page2, _) = s.list_engrams("alice", None, 2, 2).unwrap();
        assert_eq!(page2[0].id, "e2");
        assert_eq!(page2[1].id, "e1");
    }

    #[test]
    fn delete_removes_only_in_scope() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        let s = JsonlStore::new();
        s.upsert_engram(
            "alice",
            &make_engram("e1", "alpha", "x", "2026-05-16T10:00:00Z", vec![]),
        )
        .unwrap();
        s.upsert_engram(
            "bob",
            &make_engram("e2", "alpha", "y", "2026-05-16T10:00:00Z", vec![]),
        )
        .unwrap();
        // Alice tries to delete bob's id — should no-op.
        let n = s.delete_engrams("alice", &["e2".to_string()]).unwrap();
        assert_eq!(n, 0);
        // Bob's data intact.
        assert!(s.find_engram("bob", "e2").unwrap().is_some());
        // Alice deletes her own.
        let n = s.delete_engrams("alice", &["e1".to_string()]).unwrap();
        assert_eq!(n, 1);
        assert!(s.find_engram("alice", "e1").unwrap().is_none());
    }

    #[test]
    fn vector_search_ranks_by_cosine() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        let s = JsonlStore::new();
        s.upsert_engram(
            "alice",
            &make_engram(
                "e1",
                "alpha",
                "first",
                "2026-05-16T10:00:00Z",
                vec![1.0, 0.0, 0.0],
            ),
        )
        .unwrap();
        s.upsert_engram(
            "alice",
            &make_engram(
                "e2",
                "alpha",
                "second",
                "2026-05-16T10:00:00Z",
                vec![0.0, 1.0, 0.0],
            ),
        )
        .unwrap();
        s.upsert_engram(
            "alice",
            &make_engram(
                "e3",
                "alpha",
                "third",
                "2026-05-16T10:00:00Z",
                vec![0.9, 0.1, 0.0],
            ),
        )
        .unwrap();
        // Query close to e1/e3 (same x-axis direction).
        let hits = s
            .vector_search("alice", None, "irrelevant query text", &[1.0, 0.0, 0.0], 3)
            .unwrap();
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].0.id, "e1"); // perfect cosine
        assert_eq!(hits[1].0.id, "e3"); // close
        assert_eq!(hits[2].0.id, "e2"); // orthogonal
    }

    #[test]
    fn vector_search_falls_back_to_keyword() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        let s = JsonlStore::new();
        // No embeddings — falls back to keyword overlap.
        s.upsert_engram(
            "alice",
            &make_engram(
                "e1",
                "alpha",
                "nothing here",
                "2026-05-16T10:00:00Z",
                vec![],
            ),
        )
        .unwrap();
        s.upsert_engram(
            "alice",
            &make_engram(
                "e2",
                "alpha",
                "alpha bravo charlie",
                "2026-05-16T10:00:00Z",
                vec![],
            ),
        )
        .unwrap();
        let hits = s
            .vector_search("alice", None, "alpha bravo", &[], 2)
            .unwrap();
        assert_eq!(hits[0].0.id, "e2");
    }

    #[test]
    fn synapses_and_graph_ops_are_noops() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        let s = JsonlStore::new();
        assert_eq!(s.upsert_synapses("alice", "e1", &[]).unwrap(), 0);
        assert!(s.neighbors("alice", "x", 2).unwrap().is_empty());
        assert!(s.path("alice", "x", "y").unwrap().is_none());
    }

    #[test]
    fn kind_is_jsonl() {
        assert_eq!(JsonlStore::new().kind(), "jsonl");
    }

    #[test]
    fn skills_load_then_recommend_orders_by_weight() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        let s = JsonlStore::new();
        let recs = vec![
            SkillRec {
                stack: "astro".into(),
                skill: "use-content-collections".into(),
                note: "n1".into(),
                weight: 0.9,
                at: "".into(),
            },
            SkillRec {
                stack: "astro".into(),
                skill: "use-island-architecture".into(),
                note: "n2".into(),
                weight: 0.7,
                at: "".into(),
            },
            SkillRec {
                stack: "next".into(),
                skill: "use-app-router".into(),
                note: "n3".into(),
                weight: 0.85,
                at: "".into(),
            },
        ];
        assert_eq!(s.load_skills("alice", &recs).unwrap(), 3);

        // Recommend filters to the requested stack and orders by weight desc.
        let got = s.recommend_skills("alice", "astro", 10).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].skill, "use-content-collections");
        assert_eq!(got[1].skill, "use-island-architecture");
        assert!(got.iter().all(|r| r.stack == "astro"));

        // Reload with bumped weight — last write wins, no duplicates.
        let bumped = vec![SkillRec {
            stack: "astro".into(),
            skill: "use-island-architecture".into(),
            note: "n2'".into(),
            weight: 0.95,
            at: "".into(),
        }];
        assert_eq!(s.load_skills("alice", &bumped).unwrap(), 1);
        let after = s.recommend_skills("alice", "astro", 10).unwrap();
        assert_eq!(after.len(), 2);
        assert_eq!(after[0].skill, "use-island-architecture");
        assert!((after[0].weight - 0.95).abs() < 0.001);

        // Cross-scope isolation: bob sees none of alice's recs.
        assert!(s.recommend_skills("bob", "astro", 10).unwrap().is_empty());
    }

    #[test]
    fn reinforce_assigns_monotonic_seq_per_memory() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        let _home = fresh_home();
        let s = JsonlStore::new();
        // Two distinct engrams in the same scope.
        s.upsert_engram(
            "alice",
            &make_engram("m1", "g", "first memory", "2026-05-16T10:00:00Z", vec![]),
        )
        .unwrap();
        s.upsert_engram(
            "alice",
            &make_engram("m2", "g", "second memory", "2026-05-16T10:00:00Z", vec![]),
        )
        .unwrap();

        // m1 gets two corrections, m2 gets one — seq counters must be
        // independent and monotonic per memory_id.
        assert_eq!(s.reinforce("alice", "m1", "correct", "fix one").unwrap(), 1);
        assert_eq!(s.reinforce("alice", "m1", "supplement", "more").unwrap(), 2);
        assert_eq!(s.reinforce("alice", "m2", "correct", "fix two").unwrap(), 1);

        let m1 = s.list_reinforcements("alice", "m1").unwrap();
        assert_eq!(m1.len(), 2);
        assert_eq!(m1[0].seq, 1);
        assert_eq!(m1[0].text, "fix one");
        assert_eq!(m1[1].seq, 2);
        assert_eq!(m1[1].action, "supplement");

        let m2 = s.list_reinforcements("alice", "m2").unwrap();
        assert_eq!(m2.len(), 1);
        assert_eq!(m2[0].seq, 1);

        // Cross-scope isolation: bob sees nothing.
        let empty = s.list_reinforcements("bob", "m1").unwrap();
        assert!(empty.is_empty());
    }
}

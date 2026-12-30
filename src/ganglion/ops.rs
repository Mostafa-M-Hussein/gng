//! `gg` orchestration: open the graph, assemble the impact report, and perform
//! rollback / pull / push. This task provides the store-access foundation; the
//! rollback/pull/push operations are added in the ops task.

use crate::cozo_store::CozoStore;
use anyhow::{Result, anyhow};
use std::path::Path;

/// Open the project's Cozo graph read-only (Ganglion only reads it; code files are
/// edited directly). Async because `backend::open_store_read_only` is async.
pub async fn open_store(repo: &Path) -> Result<crate::backend::Store> {
    let pc = crate::project::ProjectConfig::load_or_create(repo).await?;
    let cfg = crate::config::Config {
        watch_path: repo.to_path_buf(),
        redis_host: pc.redis_host.clone(),
        redis_port: pc.redis_port,
        graph_name: pc.graph_name.clone(),
        flush_interval_ms: 100,
        exclude_patterns: pc.exclude_paths.clone(),
    };
    crate::backend::open_store_read_only(&pc.backend, repo, &cfg)
        .await
        .map_err(|e| anyhow!("cannot open code graph for {}: {e}", repo.display()))
}

/// Borrow the CozoStore from an opened Store (Ganglion requires the cozo backend).
pub(crate) fn cozo_of(store: &crate::backend::Store) -> Result<&CozoStore> {
    store
        .cozo()
        .ok_or_else(|| anyhow!("Ganglion requires the cozo backend"))
}

/// Symbol ids defined in `file`, from the code graph.
pub fn symbol_ids_in_file(store: &CozoStore, file: &str) -> Vec<String> {
    store
        .run_query(&format!(
            "?[id] := *code_node{{id, file_path}}, file_path = \"{}\"",
            CozoStore::esc(file)
        ))
        .map(|r| {
            r.rows
                .into_iter()
                .filter_map(|row| CozoStore::as_str(row[0].clone()))
                .collect()
        })
        .unwrap_or_default()
}

use super::impact::{Callsite, ImpactReport, classify};
use super::{Ganglion, State, read_all};
use std::collections::HashMap;
use std::process::Command;

fn git(repo: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(repo);
    c
}

/// The trailing symbol name from an id like `src/a.rs_function_login` -> `login`.
pub(crate) fn symbol_leaf_name(id: &str) -> String {
    for marker in ["_function_", "_method_", "_struct_", "_class_", "_enum_"] {
        if let Some(idx) = id.rfind(marker) {
            return id[idx + marker.len()..].to_string();
        }
    }
    id.rsplit('/').next().unwrap_or(id).to_string()
}

/// Pure-ish assembly over an open store: gather external callers of each member,
/// tag each caller with the Ganglion that owns it, classify. Testable with an
/// in-memory seeded store.
pub fn assemble_impact(store: &CozoStore, g: &Ganglion, all: &[Ganglion]) -> ImpactReport {
    // symbol -> owning ganglion id
    let mut owner: HashMap<String, String> = HashMap::new();
    for other in all {
        for sym in &other.symbols {
            owner.insert(sym.clone(), other.id.clone());
        }
    }
    // callers of each member (get_callers is name-based → resolve to leaf name)
    let mut callers: HashMap<String, Vec<Callsite>> = HashMap::new();
    for m in &g.symbols {
        let name = symbol_leaf_name(m);
        let locs = store.get_callers_with_locations(&name).unwrap_or_default();
        // (caller_name, caller_file, caller_start_line, call_site_line)
        let sites: Vec<Callsite> = locs
            .into_iter()
            .map(|(sym, file, _start, call_line)| Callsite {
                symbol: caller_symbol_id(store, &sym, &file),
                file,
                line: call_line,
            })
            .collect();
        callers.insert(m.clone(), sites);
    }
    classify(&g.symbols, &callers, &owner, &g.id)
}

/// Resolve a caller's (name, file) back to its symbol id so it can be matched
/// against Ganglion `symbols` (which are ids). Falls back to the bare name.
fn caller_symbol_id(store: &CozoStore, name: &str, file: &str) -> String {
    store
        .run_query(&format!(
            "?[id] := *code_node{{id, name, file_path}}, name = \"{}\", file_path = \"{}\"",
            CozoStore::esc(name),
            CozoStore::esc(file)
        ))
        .ok()
        .and_then(|r| r.rows.into_iter().next())
        .and_then(|row| CozoStore::as_str(row[0].clone()))
        .unwrap_or_else(|| name.to_string())
}

/// Open the store and assemble the rollback impact for `g`.
pub async fn build_impact(repo: &Path, g: &Ganglion, all: &[Ganglion]) -> Result<ImpactReport> {
    let store = open_store(repo).await?;
    let s = cozo_of(&store)?;
    Ok(assemble_impact(s, g, all))
}

pub fn render_report(name: &str, r: &ImpactReport) -> String {
    let mut out = format!("Rollback impact for `{name}`:\n");
    out.push_str(&format!("  safe to remove: {} symbol(s)\n", r.safe.len()));
    if !r.breaks.is_empty() {
        out.push_str(&format!(
            "  ! breaks {} caller-site group(s):\n",
            r.breaks.len()
        ));
        for (m, sites) in &r.breaks {
            out.push_str(&format!("    {m}: {} callsite(s)\n", sites.len()));
        }
    }
    if !r.cascade.is_empty() {
        out.push_str(
            "  ! cascade — these features depend on it (roll them back too, or keep this):\n",
        );
        for (gg, sites) in &r.cascade {
            out.push_str(&format!("    {gg}: {} callsite(s)\n", sites.len()));
        }
    }
    out
}

pub async fn rollback(repo: &Path, name: &str, apply: bool) -> Result<String> {
    let all = read_all(repo)?;
    let g = all
        .iter()
        .find(|x| x.name == name || x.id == name)
        .ok_or_else(|| anyhow!("no Ganglion named `{name}` (see: gng gg log)"))?
        .clone();
    let report = build_impact(repo, &g, &all).await?;
    let mut out = render_report(&g.name, &report);
    if !apply {
        out.push_str("\nDry run — nothing changed. Re-run with --apply to remove the safe set.\n");
        if !report.breaks.is_empty() || !report.cascade.is_empty() {
            out.push_str(
                "Conflicts present: --apply removes only the safe symbols and leaves the rest.\n",
            );
        }
        return Ok(out);
    }
    let removed = remove_symbols(repo, &report.safe).await?;
    let mut updated = g.clone();
    updated.state = State::RolledBack;
    super::write_descriptor(repo, &updated)?;
    out.push_str(&format!(
        "\nApplied — removed {removed} safe symbol(s); {} caller-break(s) + {} cascade left in place (see above).\nRun code_build / code_test to verify.\n",
        report.breaks.len(),
        report.cascade.len()
    ));
    Ok(out)
}

/// Delete each symbol's source span (all-or-nothing per file with snapshot+restore,
/// mirroring the hardened code_pattern_fix write). Returns the count removed.
async fn remove_symbols(repo: &Path, symbols: &[String]) -> Result<usize> {
    if symbols.is_empty() {
        return Ok(0);
    }
    let store = open_store(repo).await?;
    let s = cozo_of(&store)?;
    let mut spans: Vec<(String, i64, i64)> = Vec::new();
    for id in symbols {
        if let Ok(r) = s.run_query(&format!(
            "?[fp, sl, el] := *code_node{{id, file_path: fp, start_line: sl, end_line: el}}, id = \"{}\"",
            CozoStore::esc(id)
        )) {
            if let Some(row) = r.rows.first() {
                let fp = CozoStore::as_str(row[0].clone()).unwrap_or_default();
                let sl = CozoStore::as_int(row[1].clone()).unwrap_or(0);
                let el = CozoStore::as_int(row[2].clone()).unwrap_or(0);
                if !fp.is_empty() && el >= sl {
                    spans.push((fp, sl, el));
                }
            }
        }
    }
    use std::collections::BTreeMap;
    let mut by_file: BTreeMap<String, Vec<(i64, i64)>> = BTreeMap::new();
    for (fp, sl, el) in spans {
        by_file.entry(fp).or_default().push((sl, el));
    }
    // snapshot for all-or-nothing restore
    let mut snapshots: Vec<(std::path::PathBuf, String)> = Vec::new();
    for f in by_file.keys() {
        let abs = repo.join(f);
        let content = std::fs::read_to_string(&abs)
            .map_err(|e| anyhow!("cannot read {f} for rollback safety: {e}"))?;
        snapshots.push((abs, content));
    }
    let mut removed = 0usize;
    let mut failed: Option<anyhow::Error> = None;
    for (f, mut ranges) in by_file {
        let abs = repo.join(&f);
        let Ok(src) = std::fs::read_to_string(&abs) else {
            continue;
        };
        let mut lines: Vec<String> = src.lines().map(String::from).collect();
        ranges.sort_by(|a, b| b.0.cmp(&a.0)); // bottom-up
        let mut last_lo: Option<i64> = None;
        for (sl, el) in ranges {
            // skip a range contained within an already-drained (lower-starting) one
            if let Some(prev_lo) = last_lo {
                if el >= prev_lo {
                    continue;
                }
            }
            let lo = sl as usize;
            let hi = ((el + 1) as usize).min(lines.len());
            if lo < hi {
                lines.drain(lo..hi);
                removed += 1;
                last_lo = Some(sl);
            }
        }
        if let Err(e) = std::fs::write(&abs, lines.join("\n") + "\n") {
            failed = Some(anyhow!("write {f}: {e}"));
            break;
        }
    }
    if failed.is_some() {
        for (path, content) in &snapshots {
            let _ = std::fs::write(path, content);
        }
        return Err(anyhow!("rollback write failed — restored, nothing changed"));
    }
    Ok(removed)
}

pub async fn pull(repo: &Path, target: &str, apply: bool) -> Result<String> {
    let path = Path::new(target);
    if path.is_file() {
        return pull_bundle(repo, path, apply).await;
    }
    let all = read_all(repo)?;
    let g = all
        .iter()
        .find(|x| x.name == target || x.id == target)
        .ok_or_else(|| anyhow!("no Ganglion `{target}` and no such bundle file"))?
        .clone();
    let missing = missing_dependencies(repo, &g).await?;
    let mut out = format!("Pull `{}` (branch {}):\n", g.name, g.branch);
    if !missing.is_empty() {
        out.push_str(&format!(
            "  ! {} missing dependency symbol(s) not present here:\n",
            missing.len()
        ));
        for m in &missing {
            out.push_str(&format!("    {m}\n"));
        }
    }
    if !apply {
        out.push_str(
            "\nDry run — nothing changed. Re-run with --apply to merge the feature branch.\n",
        );
        return Ok(out);
    }
    if !missing.is_empty() {
        return Err(anyhow!(
            "cannot apply `{}` — missing dependencies (see report); flag, not force",
            g.name
        ));
    }
    let st = git(repo).args(["merge", "--no-edit", &g.branch]).status()?;
    if !st.success() {
        return Err(anyhow!("git merge {} failed", g.branch));
    }
    let mut updated = g.clone();
    updated.state = State::Present;
    super::write_descriptor(repo, &updated)?;
    out.push_str(&format!(
        "\nApplied — merged {}. Run code_build / code_test.\n",
        g.branch
    ));
    Ok(out)
}

/// Members whose leaf name resolves to no symbol in the current graph.
async fn missing_dependencies(repo: &Path, g: &Ganglion) -> Result<Vec<String>> {
    let store = open_store(repo).await?;
    let s = cozo_of(&store)?;
    let mut missing = Vec::new();
    for sym in &g.symbols {
        let name = symbol_leaf_name(sym);
        let known = s
            .run_query(&format!(
                "?[id] := *code_node{{id, name}}, name = \"{}\"",
                CozoStore::esc(&name)
            ))
            .map(|r| !r.rows.is_empty())
            .unwrap_or(false);
        if !known {
            missing.push(sym.clone());
        }
    }
    Ok(missing)
}

async fn pull_bundle(repo: &Path, file: &Path, apply: bool) -> Result<String> {
    let (g, bundle_path) = read_bundle(file)?;
    let bundle_str = bundle_path.to_str().unwrap_or("").to_string();
    if !apply {
        // Dry run must write NOTHING: inspect the bundle without persisting the
        // descriptor or creating a named ref.
        let ok = git(repo)
            .args(["bundle", "verify", &bundle_str])
            .status()
            .map(|st| st.success())
            .unwrap_or(false);
        return Ok(format!(
            "Bundle `{}` (branch {}): {}\nDry run — nothing changed. Re-run with --apply to import + merge.\n",
            g.name,
            g.branch,
            if ok {
                "verified"
            } else {
                "WARNING: git bundle verify failed"
            }
        ));
    }
    // --apply: persist the descriptor, fetch the branch, then merge.
    super::write_descriptor(repo, &g)?;
    let st = git(repo)
        .args(["fetch", &bundle_str, &format!("{}:{}", g.branch, g.branch)])
        .status()?;
    if !st.success() {
        return Err(anyhow!("git fetch from bundle failed"));
    }
    let mut out = format!("Imported `{}`.\n", g.name);
    out.push_str(&Box::pin(pull(repo, &g.name, apply)).await?);
    Ok(out)
}

pub async fn push(repo: &Path, name: &str, file: Option<String>) -> Result<String> {
    let all = read_all(repo)?;
    let g = all
        .iter()
        .find(|x| x.name == name || x.id == name)
        .ok_or_else(|| anyhow!("no Ganglion `{name}`"))?
        .clone();
    let out_file = file.unwrap_or_else(|| format!("{}.ganglion", g.name));
    let bundle = format!("{out_file}.bundle");
    let st = git(repo)
        .args(["bundle", "create", &bundle, &g.branch])
        .status()?;
    if !st.success() {
        return Err(anyhow!("git bundle create failed"));
    }
    write_bundle_descriptor(Path::new(&out_file), &g, Path::new(&bundle))?;
    Ok(format!(
        "Pushed `{}` → {out_file} (+ {bundle}). Share both; import with: gng gg pull {out_file}\n",
        g.name
    ))
}

fn write_bundle_descriptor(file: &Path, g: &Ganglion, bundle: &Path) -> Result<()> {
    let env = serde_json::json!({
        "ganglion": g,
        "bundle": bundle.file_name().and_then(|n| n.to_str()).unwrap_or(""),
    });
    std::fs::write(file, serde_json::to_string_pretty(&env)?)?;
    Ok(())
}

fn read_bundle(file: &Path) -> Result<(Ganglion, std::path::PathBuf)> {
    let raw = std::fs::read_to_string(file)?;
    let env: serde_json::Value = serde_json::from_str(&raw)?;
    let g: Ganglion = serde_json::from_value(env["ganglion"].clone())
        .map_err(|e| anyhow!("bad ganglion envelope: {e}"))?;
    let bundle_name = env["bundle"].as_str().unwrap_or("");
    let bundle_path = file.parent().unwrap_or(Path::new(".")).join(bundle_name);
    Ok((g, bundle_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::GraphBuilder;
    use crate::parser::CodeParser;

    #[test]
    fn notes_survive_push_pull_round_trip() {
        let src_dir = tempfile::tempdir().unwrap();
        let g = Ganglion {
            id: "gg_notes_test".into(),
            name: "notes-feature".into(),
            summary: "test".into(),
            created_at: "2026-07-02T00:00:00Z".into(),
            base_ref: String::new(),
            branch: "ganglion/notes-feature".into(),
            head_ref: "abc123".into(),
            symbols: vec![],
            parent: None,
            intent: Some("why this feature".into()),
            state: State::Present,
            include_files: vec!["src/notes.rs".into()],
            exclude_symbols: vec!["helper".into()],
            notes: Some("## Design\nThis is the full conversation export.\n".into()),
        };
        let out_file = src_dir.path().join("notes-feature.ganglion");
        let bundle_file = src_dir.path().join("notes-feature.ganglion.bundle");
        std::fs::write(&bundle_file, b"stub").unwrap();
        write_bundle_descriptor(&out_file, &g, &bundle_file).unwrap();
        let (back, _) = read_bundle(&out_file).unwrap();
        assert_eq!(
            back.notes.as_deref(),
            Some("## Design\nThis is the full conversation export.\n")
        );
        assert_eq!(back.intent.as_deref(), Some("why this feature"));
        assert_eq!(back.include_files, vec!["src/notes.rs"]);
        assert_eq!(back.exclude_symbols, vec!["helper"]);
    }

    #[test]
    fn assemble_impact_flags_cross_ganglion_synapse() {
        // Seed an in-memory graph: a.rs defines a_core; b.rs defines b_uses which
        // CALLS a_core. Rolling back A (owns a_core) must surface B as a cascade.
        let cozo = CozoStore::new_in_memory().unwrap();
        let mut parser = CodeParser::new();
        let builder = GraphBuilder::new();
        // Both functions in ONE file so the CALLS edge b_uses->a_core resolves
        // intra-file (cross-file resolution needs a pass this test doesn't run). The
        // synapse is about symbol OWNERSHIP (which ganglion owns each), not file.
        let src = "pub fn a_core() -> i32 { 1 }\npub fn b_uses() -> i32 { a_core() + 1 }\n";
        let result = parser.parse(std::path::Path::new("src/m.rs"), src).unwrap();
        cozo.apply_changes_insert_only(&builder.build(&result))
            .unwrap();
        let all_ids = symbol_ids_in_file(&cozo, "src/m.rs");
        let a_ids: Vec<String> = all_ids
            .iter()
            .filter(|i| i.contains("a_core"))
            .cloned()
            .collect();
        let b_ids: Vec<String> = all_ids
            .iter()
            .filter(|i| i.contains("b_uses"))
            .cloned()
            .collect();
        assert!(
            !a_ids.is_empty() && !b_ids.is_empty(),
            "seeded ids: {all_ids:?}"
        );
        let ga = Ganglion {
            id: "gg_A".into(),
            name: "a".into(),
            summary: String::new(),
            created_at: "t".into(),
            base_ref: String::new(),
            branch: "ganglion/a".into(),
            head_ref: String::new(),
            symbols: a_ids,
            parent: None,
            intent: None,
            include_files: vec![],
            exclude_symbols: vec![],
            notes: None,
            state: State::Present,
        };
        let gb = Ganglion {
            id: "gg_B".into(),
            name: "b".into(),
            summary: String::new(),
            created_at: "t".into(),
            base_ref: String::new(),
            branch: "ganglion/b".into(),
            head_ref: String::new(),
            symbols: b_ids,
            parent: Some("gg_A".into()),
            intent: None,
            include_files: vec![],
            exclude_symbols: vec![],
            notes: None,
            state: State::Present,
        };
        let all = vec![ga.clone(), gb.clone()];
        let report = assemble_impact(&cozo, &ga, &all);
        assert!(
            report.cascade.iter().any(|(gg, _)| gg == "gg_B"),
            "B is a synapse of A; report={:?}/{:?}/{:?}",
            report.safe,
            report.breaks,
            report.cascade
        );
    }
}

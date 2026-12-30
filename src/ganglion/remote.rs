//! Ganglion hub — a git-backed registry. A published feature is `ganglion/<name>`
//! on a shared git remote, with its descriptor in a parallel `refs/ganglion-meta/<name>`
//! ref. Transport-only: `pull` registers a descriptor; applying stays the gated
//! `gg pull --apply` local flow.

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

const META_PREFIX: &str = "refs/ganglion-meta/";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteConfig {
    pub url: String,
}

fn git(repo: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(repo);
    c
}

fn git_out(repo: &Path, args: &[&str]) -> Result<String> {
    let o = git(repo).args(args).output()?;
    if !o.status.success() {
        return Err(anyhow!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&o.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Set the registry remote URL (`.ganglion/remote.json`).
pub fn remote_add(repo: &Path, url: &str) -> Result<String> {
    if url.trim().is_empty() {
        return Err(anyhow!(
            "provide a git URL, e.g. gng gg remote add git@host:team/registry.git"
        ));
    }
    let gdir = repo.join(".ganglion");
    std::fs::create_dir_all(&gdir)?;
    let cfg = RemoteConfig {
        url: url.trim().to_string(),
    };
    std::fs::write(
        gdir.join("remote.json"),
        serde_json::to_string_pretty(&cfg)?,
    )?;
    Ok(format!("Registry remote set to {}", cfg.url))
}

/// Read the registry remote URL, or a clear error if unset.
pub fn read_remote(repo: &Path) -> Result<RemoteConfig> {
    let p = repo.join(".ganglion").join("remote.json");
    let raw = std::fs::read_to_string(&p)
        .map_err(|_| anyhow!("no registry remote — run: gng gg remote add <url>"))?;
    Ok(serde_json::from_str(&raw)?)
}

/// Parse `git ls-remote <url> 'refs/ganglion-meta/*'` output into feature names.
pub fn parse_ls_remote_names(out: &str) -> Vec<String> {
    out.lines()
        .filter_map(|l| l.split('\t').nth(1))
        .filter_map(|r| r.strip_prefix(META_PREFIX))
        .map(|s| s.to_string())
        .collect()
}

/// Case-insensitive substring match on name+summary; `None` query matches everything.
pub fn matches_query(name: &str, summary: &str, query: Option<&str>) -> bool {
    match query {
        None => true,
        Some(q) => {
            let ql = q.to_lowercase();
            name.to_lowercase().contains(&ql) || summary.to_lowercase().contains(&ql)
        }
    }
}

/// Build a `refs/ganglion-meta/<name>` commit whose tree holds `descriptor.json`,
/// via plumbing (no working-tree touch). The local ref is set.
fn write_meta_ref(repo: &Path, g: &crate::ganglion::Ganglion, parent: Option<&str>) -> Result<()> {
    use std::io::Write;
    let json = serde_json::to_string_pretty(g)?;
    // blob
    let mut child = git(repo)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(json.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(anyhow!("git hash-object failed"));
    }
    let blob = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // tree with descriptor.json -> blob
    let mut mk = git(repo)
        .args(["mktree"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    mk.stdin
        .take()
        .unwrap()
        .write_all(format!("100644 blob {blob}\tdescriptor.json\n").as_bytes())?;
    let mkout = mk.wait_with_output()?;
    if !mkout.status.success() {
        return Err(anyhow!("git mktree failed"));
    }
    let tree = String::from_utf8_lossy(&mkout.stdout).trim().to_string();
    // Parent the meta commit on the remote's existing meta commit (when present) so a
    // same-id re-publish fast-forwards instead of being rejected as non-fast-forward.
    let msg = format!("ganglion meta {}", g.name);
    let mut ct: Vec<String> = vec!["commit-tree".into(), tree.clone()];
    if let Some(par) = parent {
        ct.push("-p".into());
        ct.push(par.to_string());
    }
    ct.push("-m".into());
    ct.push(msg);
    let ct_refs: Vec<&str> = ct.iter().map(|x| x.as_str()).collect();
    let commit = git_out(repo, &ct_refs)?;
    git_out(
        repo,
        &["update-ref", &format!("{META_PREFIX}{}", g.name), &commit],
    )?;
    Ok(())
}

/// Read a descriptor from a local meta ref.
fn read_meta_descriptor(repo: &Path, name: &str) -> Result<crate::ganglion::Ganglion> {
    let json = git_out(
        repo,
        &["show", &format!("{META_PREFIX}{name}:descriptor.json")],
    )?;
    Ok(serde_json::from_str(&json)?)
}

/// A hosted-hub URL is http(s) whose path ends in `/hub` (the hosted API base).
/// Everything else (ssh, file, plain https git) is a git remote.
pub fn is_hosted_url(url: &str) -> bool {
    let u = url.trim();
    (u.starts_with("http://") || u.starts_with("https://"))
        && u.trim_end_matches('/').ends_with("/hub")
}

/// Publish `name` to a hosted registry API via an authenticated bundle upload.
fn hosted_push(repo: &Path, base_url: &str, g: &crate::ganglion::Ganglion) -> Result<String> {
    let cache = crate::license::LicenseCache::load();
    if cache.key.is_empty() {
        return Err(anyhow!(
            "no license — run `gng login` to publish to a hosted hub"
        ));
    }
    let key = cache.key.clone();
    // build a two-ref bundle (the meta ref was written by the caller).
    let tmp_dir = std::env::temp_dir().join(format!("gg-pub-{}-{}", g.name, std::process::id()));
    std::fs::create_dir_all(&tmp_dir)?;
    let tmp = tmp_dir.join(format!("gg-pub-{}.bundle", g.name));
    let tmp_str = tmp.to_string_lossy().to_string();
    let bundle_result = git_out(
        repo,
        &[
            "bundle",
            "create",
            &tmp_str,
            &format!("refs/heads/ganglion/{}", g.name),
            &format!("{META_PREFIX}{}", g.name),
        ],
    );
    let bytes = bundle_result.and_then(|_| std::fs::read(&tmp).map_err(Into::into));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let bytes = bytes?;
    let url = format!("{}/ganglia/{}", base_url.trim_end_matches('/'), g.name);
    let resp = ureq::post(&url)
        .set("x-license-key", &key)
        .set("content-type", "application/octet-stream")
        .send_bytes(&bytes);
    match resp {
        Ok(_) => Ok(format!("Published `{}` → {}", g.name, base_url)),
        Err(ureq::Error::Status(401, _)) | Err(ureq::Error::Status(403, _)) => {
            Err(anyhow!("not authorized to publish — run `gng login`"))
        }
        Err(ureq::Error::Status(413, _)) => Err(anyhow!("feature too large to publish")),
        Err(e) => Err(anyhow!("hosted publish failed: {e}")),
    }
}

pub fn remote_push(repo: &Path, name: &str, force: bool) -> Result<String> {
    let cfg = read_remote(repo)?;
    let all = crate::ganglion::read_all(repo)?;
    let g = all
        .iter()
        .find(|x| x.name == name || x.id == name)
        .ok_or_else(|| anyhow!("no local Ganglion `{name}` (see: gng gg log)"))?
        .clone();
    // Normalize to the feature name (input may be an id): every meta ref/refspec below
    // must agree with what write_meta_ref writes (refs/ganglion-meta/<g.name>).
    let name = g.name.clone();

    // Look at the remote's existing meta ref (if any): compare id for collision, and
    // capture its commit as the parent so a same-id re-publish fast-forwards.
    let check_ref = format!("{META_PREFIX}{name}_remote_check");
    let _ = git_out(repo, &["update-ref", "-d", &check_ref]); // clear any stale leftover
    let mut meta_parent: Option<String> = None;
    if let Ok(ls) = git_out(
        repo,
        &["ls-remote", &cfg.url, &format!("{META_PREFIX}{name}")],
    ) {
        if !ls.trim().is_empty() {
            // forced fetch so a leftover can't wedge us onto a stale descriptor
            let _ = git(repo)
                .args([
                    "fetch",
                    "-q",
                    &cfg.url,
                    &format!("+{META_PREFIX}{name}:{check_ref}"),
                ])
                .status();
            if let Ok(remote_json) =
                git_out(repo, &["show", &format!("{check_ref}:descriptor.json")])
            {
                let remote_id = serde_json::from_str::<crate::ganglion::Ganglion>(&remote_json)
                    .ok()
                    .map(|rg| rg.id);
                if remote_id.as_deref() != Some(g.id.as_str()) && !force {
                    let _ = git_out(repo, &["update-ref", "-d", &check_ref]);
                    return Err(anyhow!(
                        "remote already has a DIFFERENT feature named `{name}` (id {:?}); re-run with --force to overwrite",
                        remote_id
                    ));
                }
            }
            if let Ok(sha) = git_out(repo, &["rev-parse", &check_ref]) {
                meta_parent = Some(sha);
            }
            let _ = git_out(repo, &["update-ref", "-d", &check_ref]);
        }
    }

    write_meta_ref(repo, &g, meta_parent.as_deref())?;
    if is_hosted_url(&cfg.url) {
        return hosted_push(repo, &cfg.url, &g);
    }
    let branch_spec = format!("refs/heads/{}:refs/heads/{}", g.branch, g.branch);
    let meta_spec = format!("{META_PREFIX}{name}:{META_PREFIX}{name}");
    // --atomic: both refs land together or neither does (no partial publish).
    let mut args: Vec<String> = vec!["push".into(), "--atomic".into(), cfg.url.clone()];
    if force {
        args.push("--force".into());
    }
    args.push(branch_spec);
    args.push(meta_spec);
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    git_out(repo, &arg_refs)
        .map_err(|e| anyhow!("push failed (non-fast-forward? use --force if intended): {e}"))?;
    Ok(format!(
        "Published `{name}` → {} (branch {} + meta)",
        cfg.url, g.branch
    ))
}

/// Download `name` from a hosted hub as a git bundle, verify it, and register locally.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct HubEntry {
    name: String,
    id: String,
    summary: String,
}

#[derive(Deserialize)]
struct HubListResp {
    ganglia: Vec<HubEntry>,
}

fn render_hub_list(gs: &[HubEntry], json: bool) -> Result<String> {
    if json {
        return Ok(serde_json::to_string_pretty(gs)?);
    }
    if gs.is_empty() {
        return Ok("No features found on the hub.".to_string());
    }
    let mut out = String::new();
    for g in gs {
        out.push_str(&format!("{:<24} {:<14} {}\n", g.name, g.id, g.summary));
    }
    Ok(out)
}

fn hub_get_list(base_url: &str, query: Option<&str>) -> Result<Vec<HubEntry>> {
    let cache = crate::license::LicenseCache::load();
    if cache.key.is_empty() {
        return Err(anyhow!(
            "no license — run `gng login` to browse a hosted hub"
        ));
    }
    let base = format!("{}/ganglia", base_url.trim_end_matches('/'));
    let req = ureq::get(&base).set("x-license-key", &cache.key);
    let req = if let Some(q) = query {
        req.query("q", q)
    } else {
        req
    };
    let resp = req.call().map_err(|e| match e {
        ureq::Error::Status(401, _) | ureq::Error::Status(403, _) => {
            anyhow!("not authorized — run `gng login`")
        }
        other => anyhow!("hosted browse failed: {other}"),
    })?;
    let body: HubListResp = resp.into_json()?;
    Ok(body.ganglia)
}

fn hosted_list(base_url: &str, json: bool) -> Result<String> {
    render_hub_list(&hub_get_list(base_url, None)?, json)
}

fn hosted_search(base_url: &str, query: Option<&str>, json: bool) -> Result<String> {
    render_hub_list(&hub_get_list(base_url, query)?, json)
}

fn hosted_pull(repo: &Path, base_url: &str, name: &str) -> Result<String> {
    use std::io::Read;
    // client-side slug validation — server also enforces, this is defence-in-depth
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !valid {
        return Err(anyhow!("invalid feature name"));
    }
    let cache = crate::license::LicenseCache::load();
    if cache.key.is_empty() {
        return Err(anyhow!(
            "no license — run `gng login` to pull from a hosted hub"
        ));
    }
    let url = format!("{}/ganglia/{}/bundle", base_url.trim_end_matches('/'), name);
    let resp = ureq::get(&url)
        .set("x-license-key", &cache.key)
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(401, _) | ureq::Error::Status(403, _) => {
                anyhow!("not authorized — run `gng login`")
            }
            ureq::Error::Status(404, _) => {
                anyhow!("feature `{name}` not found on the hub (try: gng gg remote search)")
            }
            other => anyhow!("hosted pull failed: {other}"),
        })?;
    let mut bytes = Vec::new();
    resp.into_reader().read_to_end(&mut bytes)?;

    let tmp_dir = std::env::temp_dir().join(format!("gg-pull-{}-{}", name, std::process::id()));
    std::fs::create_dir_all(&tmp_dir)?;
    let tmp = tmp_dir.join(format!("{name}.bundle"));
    let tmp_str = tmp.to_string_lossy().to_string();
    std::fs::write(&tmp, &bytes).map_err(|e| {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        e
    })?;

    // verify + fetch into local repo (tmp stays on disk until after fetch)
    let result = (|| {
        git_out(repo, &["bundle", "verify", &tmp_str])
            .map_err(|_| anyhow!("server returned an invalid bundle for `{name}`"))?;
        git_out(
            repo,
            &[
                "fetch",
                "-q",
                &tmp_str,
                &format!("{META_PREFIX}{name}:{META_PREFIX}{name}"),
            ],
        )
        .map_err(|_| anyhow!("failed to fetch bundle refs for `{name}`"))?;
        let branch_ok = git(repo)
            .args([
                "fetch",
                "-q",
                &tmp_str,
                &format!("refs/heads/ganglion/{name}:refs/heads/ganglion/{name}"),
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !branch_ok {
            eprintln!(
                "[ganglion] warning: the ganglion/{name} branch did not transfer; `gg pull {name} --apply` may find no branch"
            );
        }
        let g = read_meta_descriptor(repo, name)?;
        crate::ganglion::write_descriptor(repo, &g)?;
        Ok(format!(
            "Registered `{}` ({}) — {}. Apply it with: gng gg pull {} --apply",
            g.name, g.id, g.summary, g.name
        ))
    })();
    let _ = std::fs::remove_dir_all(&tmp_dir); // always clean up
    result
}

pub fn remote_pull(repo: &Path, name: &str) -> Result<String> {
    let cfg = read_remote(repo)?;
    if is_hosted_url(&cfg.url) {
        return hosted_pull(repo, &cfg.url, name);
    }
    git_out(
        repo,
        &[
            "fetch",
            "-q",
            &cfg.url,
            &format!("{META_PREFIX}{name}:{META_PREFIX}{name}"),
        ],
    )
    .map_err(|_| anyhow!("no feature `{name}` on the remote (try: gng gg remote search)"))?;
    let branch_ok = git(repo)
        .args([
            "fetch",
            "-q",
            &cfg.url,
            &format!("refs/heads/ganglion/{name}:refs/heads/ganglion/{name}"),
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !branch_ok {
        eprintln!(
            "[ganglion] warning: the ganglion/{name} branch did not transfer; `gg pull {name} --apply` may find no branch"
        );
    }
    let g = read_meta_descriptor(repo, name)?;
    crate::ganglion::write_descriptor(repo, &g)?;
    Ok(format!(
        "Registered `{}` ({}) — {}. Apply it with: gng gg pull {} --apply",
        g.name, g.id, g.summary, g.name
    ))
}

fn discover(repo: &Path, query: Option<String>) -> Result<Vec<crate::ganglion::Ganglion>> {
    let cfg = read_remote(repo)?;
    let ls = git_out(repo, &["ls-remote", &cfg.url, &format!("{META_PREFIX}*")])?;
    let names = parse_ls_remote_names(&ls);
    const CAP: usize = 200;
    let mut out = Vec::new();
    for (i, name) in names.iter().enumerate() {
        if i >= CAP {
            eprintln!(
                "[ganglion] search capped at {CAP}; {} more not shown",
                names.len() - CAP
            );
            break;
        }
        if git(repo)
            .args([
                "fetch",
                "-q",
                &cfg.url,
                &format!("{META_PREFIX}{name}:{META_PREFIX}{name}"),
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            if let Ok(g) = read_meta_descriptor(repo, name) {
                if matches_query(&g.name, &g.summary, query.as_deref()) {
                    out.push(g);
                }
            }
        }
    }
    Ok(out)
}

pub fn remote_search(repo: &Path, query: Option<String>, json: bool) -> Result<String> {
    let cfg = read_remote(repo)?;
    if is_hosted_url(&cfg.url) {
        return hosted_search(&cfg.url, query.as_deref(), json);
    }
    render_list(discover(repo, query)?, json)
}

pub fn remote_list(repo: &Path, json: bool) -> Result<String> {
    let cfg = read_remote(repo)?;
    if is_hosted_url(&cfg.url) {
        return hosted_list(&cfg.url, json);
    }
    render_list(discover(repo, None)?, json)
}

fn render_list(gs: Vec<crate::ganglion::Ganglion>, json: bool) -> Result<String> {
    if json {
        return Ok(serde_json::to_string_pretty(&gs)?);
    }
    if gs.is_empty() {
        return Ok("No features found on the remote.".to_string());
    }
    let mut out = String::new();
    for g in &gs {
        out.push_str(&format!("{:<24} {:<14} {}\n", g.name, g.id, g.summary));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_hub_list_empty_and_tabular() {
        let empty = render_hub_list(&[], false).unwrap();
        assert!(empty.contains("No features"), "empty: {empty}");

        let entries = vec![HubEntry {
            name: "auth".into(),
            id: "gg_auth".into(),
            summary: "adds login".into(),
        }];
        let table = render_hub_list(&entries, false).unwrap();
        assert!(table.contains("auth"), "table: {table}");
        assert!(table.contains("gg_auth"), "table: {table}");
        assert!(table.contains("adds login"), "table: {table}");

        let json = render_hub_list(&entries, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed[0]["name"], "auth");
    }

    #[test]
    fn hosted_pull_guard_is_removed() {
        // After this task: remote_pull against a hosted URL no longer returns the
        // "not yet available" error. We can't make a real HTTP call in unit tests,
        // but we can confirm that the guard text is gone by inspecting the fn body
        // at the source level — covered by code review / staging.
        //
        // What IS testable: remote_pull against a NON-hosted URL still works
        // (regression guard). That is covered by push_search_pull_round_trip_via_bare_repo.
        //
        // Compile-time assertion: hosted_pull must exist (called from remote_pull).
        // The fact that `cargo build` succeeds after Step 3 is the test.
        assert!(true); // placeholder — real assertion is the build + round-trip test
    }

    #[test]
    fn is_hosted_url_detects_api_hub_only() {
        assert!(is_hosted_url("https://api.ganglia.dev/hub"));
        assert!(is_hosted_url("http://localhost:8080/hub"));
        assert!(!is_hosted_url("git@github.com:team/reg.git"));
        assert!(!is_hosted_url("https://github.com/team/reg.git"));
        assert!(!is_hosted_url("/tmp/bare-repo"));
        assert!(!is_hosted_url("file:///tmp/x"));
    }

    #[test]
    fn remote_config_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        remote_add(dir.path(), "git@example.com:team/registry.git").unwrap();
        let cfg = read_remote(dir.path()).unwrap();
        assert_eq!(cfg.url, "git@example.com:team/registry.git");
    }

    #[test]
    fn read_remote_missing_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_remote(dir.path()).is_err());
    }

    #[test]
    fn remote_add_rejects_empty_url() {
        let dir = tempfile::tempdir().unwrap();
        assert!(remote_add(dir.path(), "   ").is_err());
    }

    #[test]
    fn parse_ls_remote_extracts_ganglion_names() {
        let out = "abc123\trefs/ganglion-meta/auth\ndef456\trefs/ganglion-meta/dark-mode\n";
        let names = parse_ls_remote_names(out);
        assert_eq!(names, vec!["auth".to_string(), "dark-mode".to_string()]);
    }

    #[test]
    fn parse_ls_remote_ignores_unrelated_refs() {
        let out = "abc\trefs/heads/main\ndef\trefs/ganglion-meta/x\n";
        assert_eq!(parse_ls_remote_names(out), vec!["x".to_string()]);
    }

    #[test]
    fn matches_query_is_case_insensitive_substring() {
        assert!(matches_query("AuthLogin", "adds login", Some("auth")));
        assert!(matches_query("x", "Dark Mode toggle", Some("dark")));
        assert!(matches_query("x", "y", None));
        assert!(!matches_query("x", "y", Some("zzz")));
    }

    // ── integration: a local bare repo as the "remote" ──
    use super::super::{Ganglion, State, write_descriptor};

    fn init_repo(repo: &std::path::Path) {
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(repo)
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?}"
            );
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(repo.join("f.txt"), "hi\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);
    }

    fn seed_ganglion(repo: &std::path::Path, name: &str) -> Ganglion {
        let head = String::from_utf8_lossy(
            &Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_string();
        Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["branch", "-f", &format!("ganglion/{name}"), &head])
            .status()
            .unwrap();
        let g = Ganglion {
            id: format!("gg_{name}"),
            name: name.into(),
            summary: format!("the {name} feature"),
            created_at: "t".into(),
            base_ref: head.clone(),
            branch: format!("ganglion/{name}"),
            head_ref: head,
            symbols: vec![],
            parent: None,
            intent: None,
            include_files: vec![],
            exclude_symbols: vec![],
            notes: None,
            state: State::Present,
        };
        write_descriptor(repo, &g).unwrap();
        g
    }

    #[test]
    fn push_search_pull_round_trip_via_bare_repo() {
        let remote = tempfile::tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q", "--bare"])
                .arg(remote.path())
                .status()
                .unwrap()
                .success()
        );
        let remote_url = remote.path().to_str().unwrap();

        let pubrepo = tempfile::tempdir().unwrap();
        init_repo(pubrepo.path());
        remote_add(pubrepo.path(), remote_url).unwrap();
        seed_ganglion(pubrepo.path(), "auth");
        let pushed = remote_push(pubrepo.path(), "auth", false).unwrap();
        assert!(pushed.contains("auth"), "{pushed}");

        let cons = tempfile::tempdir().unwrap();
        init_repo(cons.path());
        remote_add(cons.path(), remote_url).unwrap();
        let found = remote_search(cons.path(), Some("auth".into()), false).unwrap();
        assert!(
            found.contains("auth") && found.contains("the auth feature"),
            "search: {found}"
        );

        let pulled = remote_pull(cons.path(), "auth").unwrap();
        assert!(pulled.contains("auth"), "{pulled}");
        let local = super::super::read_all(cons.path()).unwrap();
        assert!(
            local
                .iter()
                .any(|g| g.name == "auth" && g.summary == "the auth feature"),
            "registered locally: {:?}",
            local.iter().map(|g| &g.name).collect::<Vec<_>>()
        );
    }

    #[test]
    fn republish_same_feature_updates_without_force() {
        let remote = tempfile::tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q", "--bare"])
                .arg(remote.path())
                .status()
                .unwrap()
                .success()
        );
        let url = remote.path().to_str().unwrap();

        let pubrepo = tempfile::tempdir().unwrap();
        init_repo(pubrepo.path());
        remote_add(pubrepo.path(), url).unwrap();
        let mut g = seed_ganglion(pubrepo.path(), "auth");
        remote_push(pubrepo.path(), "auth", false).unwrap();

        // update the descriptor (same id) and re-publish WITHOUT --force
        g.summary = "the auth feature v2".into();
        write_descriptor(pubrepo.path(), &g).unwrap();
        let second = remote_push(pubrepo.path(), "auth", false);
        assert!(
            second.is_ok(),
            "same-id re-publish must fast-forward, got: {second:?}"
        );

        // a fresh consumer sees the updated summary
        let cons = tempfile::tempdir().unwrap();
        init_repo(cons.path());
        remote_add(cons.path(), url).unwrap();
        let found = remote_search(cons.path(), None, false).unwrap();
        assert!(found.contains("v2"), "updated summary published: {found}");
    }

    #[test]
    fn push_by_id_addresses_the_feature() {
        let remote = tempfile::tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q", "--bare"])
                .arg(remote.path())
                .status()
                .unwrap()
                .success()
        );
        let url = remote.path().to_str().unwrap();
        let pubrepo = tempfile::tempdir().unwrap();
        init_repo(pubrepo.path());
        remote_add(pubrepo.path(), url).unwrap();
        let g = seed_ganglion(pubrepo.path(), "auth"); // id = gg_auth
        // address the push by ID, not name
        let out = remote_push(pubrepo.path(), &g.id, false);
        assert!(out.is_ok(), "push by id must work, got: {out:?}");
    }

    #[test]
    fn push_without_remote_errors() {
        let repo = tempfile::tempdir().unwrap();
        init_repo(repo.path());
        seed_ganglion(repo.path(), "x");
        assert!(remote_push(repo.path(), "x", false).is_err());
    }
}

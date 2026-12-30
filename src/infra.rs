//! Infrastructure-as-code layer (#15) — the "what the deploy config provides".
//!
//! The config layer ([`crate::config_resolver`]) captures the *code* side of
//! configuration: which env vars / secrets a symbol *reads*. This layer captures
//! the *infrastructure* side: which env vars, secrets, container images, commands
//! and ports the deploy config *sets*. Joining the two answers the question
//! neither half can alone — "does the code read an env var that nothing in infra
//! actually provides?" (a prod-time `None`), and its dual, dead config.
//!
//! Formats understood (best-effort, tolerant of partial input):
//!   - `Dockerfile`            — FROM / ENV / ARG / EXPOSE / CMD / ENTRYPOINT
//!   - `docker-compose.yml`    — services: image / environment / ports / command / secrets
//!   - Kubernetes manifests    — containers[].{image,env,command,ports}; ConfigMap/Secret data
//!   - GitHub Actions          — env: blocks, run:/uses: steps, `${{ secrets.X }}` refs
//!   - `.gitlab-ci.yml`        — variables: / image: / script:
//!   - Terraform (`*.tf`)      — variable "X"; environment { K = V }; image = ...
//!
//! Pure: the parsers take file contents; the MCP handler walks the repo and joins
//! with the graph. Secret *values* are never captured — only names.

use std::sync::OnceLock;

use regex::Regex;
use serde::Deserialize;

/// One thing the infrastructure provides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfraProvision {
    /// `env` | `secret` | `image` | `command` | `port`.
    pub kind: &'static str,
    /// Env var / secret / port name, image ref, or the command text.
    pub name: String,
    /// Literal value for an `env` set inline; `None` for a secret-ref or a
    /// value we deliberately don't capture.
    pub value: Option<String>,
    /// The infra file (as passed in).
    pub file: String,
    /// 1-indexed best-effort line.
    pub line: usize,
    /// `dockerfile` | `compose` | `k8s` | `github-actions` | `gitlab-ci` | `terraform`.
    pub provider: &'static str,
}

impl InfraProvision {
    fn new(
        kind: &'static str,
        name: impl Into<String>,
        value: Option<String>,
        file: &str,
        line: usize,
        provider: &'static str,
    ) -> Self {
        InfraProvision {
            kind,
            name: name.into(),
            value,
            file: file.to_string(),
            line,
            provider,
        }
    }
}

/// Route a file to the right parser by name/path; empty for non-infra files.
pub fn detect_and_parse(path: &str, content: &str) -> Vec<InfraProvision> {
    let base = path.rsplit('/').next().unwrap_or(path);
    let lower = base.to_ascii_lowercase();
    if lower == "dockerfile" || lower.starts_with("dockerfile.") || lower.ends_with(".dockerfile") {
        return parse_dockerfile(content, path);
    }
    if matches!(
        lower.as_str(),
        "docker-compose.yml" | "docker-compose.yaml" | "compose.yml" | "compose.yaml"
    ) {
        return parse_compose(content, path);
    }
    if lower == ".gitlab-ci.yml" || lower == ".gitlab-ci.yaml" {
        return parse_gitlab_ci(content, path);
    }
    if path.contains(".github/workflows/") && (lower.ends_with(".yml") || lower.ends_with(".yaml"))
    {
        return parse_github_actions(content, path);
    }
    if lower.ends_with(".tf") {
        return parse_terraform(content, path);
    }
    if lower.ends_with(".yml") || lower.ends_with(".yaml") {
        // A generic YAML — treat as K8s only if it looks like a manifest.
        if content.contains("apiVersion") && content.contains("kind:") {
            return parse_k8s(content, path);
        }
    }
    Vec::new()
}

/// Best-effort 1-indexed line of the first occurrence of `needle`.
fn line_of(content: &str, needle: &str) -> usize {
    for (i, l) in content.lines().enumerate() {
        if l.contains(needle) {
            return i + 1;
        }
    }
    0
}

// ── Dockerfile ─────────────────────────────────────────────────────────────

fn parse_dockerfile(content: &str, file: &str) -> Vec<InfraProvision> {
    let mut out = Vec::new();
    for (i, raw) in content.lines().enumerate() {
        let line = raw.trim();
        let ln = i + 1;
        let (instr, rest) = match line.split_once(char::is_whitespace) {
            Some((a, b)) => (a.to_ascii_uppercase(), b.trim()),
            None => continue,
        };
        match instr.as_str() {
            "FROM" => {
                // `FROM image[:tag] [AS name]`
                let img = rest.split_whitespace().next().unwrap_or("");
                if !img.is_empty() {
                    out.push(InfraProvision::new(
                        "image",
                        img,
                        None,
                        file,
                        ln,
                        "dockerfile",
                    ));
                }
            }
            "ENV" | "ARG" => {
                for (k, v) in parse_env_assignments(rest) {
                    out.push(InfraProvision::new("env", k, v, file, ln, "dockerfile"));
                }
            }
            "EXPOSE" => {
                for p in rest.split_whitespace() {
                    out.push(InfraProvision::new("port", p, None, file, ln, "dockerfile"));
                }
            }
            "CMD" | "ENTRYPOINT" => {
                out.push(InfraProvision::new(
                    "command",
                    rest.trim_matches(|c| c == '[' || c == ']'),
                    None,
                    file,
                    ln,
                    "dockerfile",
                ));
            }
            _ => {}
        }
    }
    out
}

/// Parse `KEY=VAL KEY2=VAL2` or a single `KEY VAL` (Docker's legacy `ENV`).
fn parse_env_assignments(rest: &str) -> Vec<(String, Option<String>)> {
    if rest.contains('=') {
        rest.split_whitespace()
            .filter_map(|tok| {
                tok.split_once('=').map(|(k, v)| {
                    (
                        k.trim().to_string(),
                        Some(v.trim().trim_matches('"').to_string()),
                    )
                })
            })
            .collect()
    } else {
        // `ENV KEY value with spaces` or `ARG KEY` (no default).
        let mut it = rest.splitn(2, char::is_whitespace);
        match it.next() {
            Some(k) if !k.is_empty() => {
                vec![(
                    k.trim().to_string(),
                    it.next().map(|v| v.trim().to_string()),
                )]
            }
            _ => Vec::new(),
        }
    }
}

// ── YAML helpers (serde_yaml) ───────────────────────────────────────────────

type Yaml = serde_yaml::Value;

/// Env facts from a YAML node that is either a sequence (`["K=V", {name,value}]`)
/// or a mapping (`{K: V}`).
fn env_from_yaml(
    node: &Yaml,
    content: &str,
    file: &str,
    provider: &'static str,
    out: &mut Vec<InfraProvision>,
) {
    if let Some(seq) = node.as_sequence() {
        for item in seq {
            if let Some(s) = item.as_str() {
                let (k, v) = match s.split_once('=') {
                    Some((k, v)) => (k.to_string(), Some(v.to_string())),
                    None => (s.to_string(), None),
                };
                out.push(InfraProvision::new(
                    "env",
                    k.clone(),
                    v,
                    file,
                    line_of(content, &k),
                    provider,
                ));
            } else if let Some(m) = item.as_mapping() {
                // Kubernetes: { name: KEY, value: VAL }  or  { name: KEY, valueFrom: {secretKeyRef: ...} }
                let name = m
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if name.is_empty() {
                    continue;
                }
                if let Some(val) = m.get("value").and_then(|v| v.as_str()) {
                    out.push(InfraProvision::new(
                        "env",
                        name.clone(),
                        Some(val.to_string()),
                        file,
                        line_of(content, &name),
                        provider,
                    ));
                } else if m.get("valueFrom").is_some() {
                    let is_secret = yaml_contains_key(m.get("valueFrom"), "secretKeyRef");
                    out.push(InfraProvision::new(
                        if is_secret { "secret" } else { "env" },
                        name.clone(),
                        None,
                        file,
                        line_of(content, &name),
                        provider,
                    ));
                } else {
                    out.push(InfraProvision::new(
                        "env",
                        name.clone(),
                        None,
                        file,
                        line_of(content, &name),
                        provider,
                    ));
                }
            }
        }
    } else if let Some(map) = node.as_mapping() {
        for (k, v) in map {
            if let Some(key) = k.as_str() {
                let val = v.as_str().map(|s| s.to_string());
                out.push(InfraProvision::new(
                    "env",
                    key.to_string(),
                    val,
                    file,
                    line_of(content, key),
                    provider,
                ));
            }
        }
    }
}

fn yaml_contains_key(node: Option<&Yaml>, key: &str) -> bool {
    node.and_then(|n| n.as_mapping())
        .map(|m| m.keys().any(|k| k.as_str() == Some(key)))
        .unwrap_or(false)
}

// ── docker-compose ──────────────────────────────────────────────────────────

fn parse_compose(content: &str, file: &str) -> Vec<InfraProvision> {
    let root: Yaml = match serde_yaml::from_str(content) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    if let Some(services) = root.get("services").and_then(|s| s.as_mapping()) {
        for (_svc, def) in services {
            if let Some(img) = def.get("image").and_then(|v| v.as_str()) {
                out.push(InfraProvision::new(
                    "image",
                    img,
                    None,
                    file,
                    line_of(content, img),
                    "compose",
                ));
            }
            if let Some(env) = def.get("environment") {
                env_from_yaml(env, content, file, "compose", &mut out);
            }
            if let Some(ports) = def.get("ports").and_then(|p| p.as_sequence()) {
                for p in ports {
                    if let Some(ps) = p.as_str() {
                        out.push(InfraProvision::new(
                            "port",
                            ps,
                            None,
                            file,
                            line_of(content, ps),
                            "compose",
                        ));
                    }
                }
            }
            if let Some(cmd) = def.get("command").and_then(|c| c.as_str()) {
                out.push(InfraProvision::new(
                    "command",
                    cmd,
                    None,
                    file,
                    line_of(content, cmd),
                    "compose",
                ));
            }
        }
    }
    // Top-level `secrets:` names.
    if let Some(secrets) = root.get("secrets").and_then(|s| s.as_mapping()) {
        for (name, _) in secrets {
            if let Some(n) = name.as_str() {
                out.push(InfraProvision::new(
                    "secret",
                    n,
                    None,
                    file,
                    line_of(content, n),
                    "compose",
                ));
            }
        }
    }
    out
}

// ── Kubernetes ──────────────────────────────────────────────────────────────

fn parse_k8s(content: &str, file: &str) -> Vec<InfraProvision> {
    let mut out = Vec::new();
    // Manifests are often multi-document (`---` separated).
    for doc in serde_yaml::Deserializer::from_str(content) {
        let value = match Yaml::deserialize(doc) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let kind = value.get("kind").and_then(|k| k.as_str()).unwrap_or("");
        match kind {
            "ConfigMap" => {
                if let Some(data) = value.get("data").and_then(|d| d.as_mapping()) {
                    for (k, _) in data {
                        if let Some(key) = k.as_str() {
                            out.push(InfraProvision::new(
                                "env",
                                key,
                                None,
                                file,
                                line_of(content, key),
                                "k8s",
                            ));
                        }
                    }
                }
            }
            "Secret" => {
                for field in ["data", "stringData"] {
                    if let Some(data) = value.get(field).and_then(|d| d.as_mapping()) {
                        for (k, _) in data {
                            if let Some(key) = k.as_str() {
                                out.push(InfraProvision::new(
                                    "secret",
                                    key,
                                    None,
                                    file,
                                    line_of(content, key),
                                    "k8s",
                                ));
                            }
                        }
                    }
                }
            }
            _ => {
                // Any workload kind: find every `containers:` sequence in the doc.
                let mut containers: Vec<&Yaml> = Vec::new();
                collect_containers(&value, &mut containers);
                for c in containers {
                    if let Some(img) = c.get("image").and_then(|v| v.as_str()) {
                        out.push(InfraProvision::new(
                            "image",
                            img,
                            None,
                            file,
                            line_of(content, img),
                            "k8s",
                        ));
                    }
                    if let Some(env) = c.get("env") {
                        env_from_yaml(env, content, file, "k8s", &mut out);
                    }
                    for cmd_field in ["command", "args"] {
                        if let Some(seq) = c.get(cmd_field).and_then(|v| v.as_sequence()) {
                            let parts: Vec<String> = seq
                                .iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                .collect();
                            if !parts.is_empty() {
                                let joined = parts.join(" ");
                                out.push(InfraProvision::new(
                                    "command",
                                    joined.clone(),
                                    None,
                                    file,
                                    line_of(content, &parts[0]),
                                    "k8s",
                                ));
                            }
                        }
                    }
                    if let Some(ports) = c.get("ports").and_then(|v| v.as_sequence()) {
                        for p in ports {
                            if let Some(cp) = p.get("containerPort") {
                                let ps = cp.as_u64().map(|n| n.to_string()).unwrap_or_default();
                                if !ps.is_empty() {
                                    out.push(InfraProvision::new("port", ps, None, file, 0, "k8s"));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// Recursively collect every element of any mapping key named `containers`.
fn collect_containers<'a>(node: &'a Yaml, out: &mut Vec<&'a Yaml>) {
    match node {
        Yaml::Mapping(m) => {
            for (k, v) in m {
                if k.as_str() == Some("containers") {
                    if let Some(seq) = v.as_sequence() {
                        out.extend(seq.iter());
                    }
                }
                collect_containers(v, out);
            }
        }
        Yaml::Sequence(s) => {
            for v in s {
                collect_containers(v, out);
            }
        }
        _ => {}
    }
}

// ── GitHub Actions ──────────────────────────────────────────────────────────

fn parse_github_actions(content: &str, file: &str) -> Vec<InfraProvision> {
    let root: Yaml = match serde_yaml::from_str(content) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    if let Some(env) = root.get("env") {
        env_from_yaml(env, content, file, "github-actions", &mut out);
    }
    if let Some(jobs) = root.get("jobs").and_then(|j| j.as_mapping()) {
        for (_job, def) in jobs {
            if let Some(env) = def.get("env") {
                env_from_yaml(env, content, file, "github-actions", &mut out);
            }
            if let Some(steps) = def.get("steps").and_then(|s| s.as_sequence()) {
                for step in steps {
                    if let Some(env) = step.get("env") {
                        env_from_yaml(env, content, file, "github-actions", &mut out);
                    }
                    if let Some(run) = step.get("run").and_then(|r| r.as_str()) {
                        let first = run.lines().next().unwrap_or(run);
                        out.push(InfraProvision::new(
                            "command",
                            first,
                            None,
                            file,
                            line_of(content, first),
                            "github-actions",
                        ));
                    }
                    if let Some(uses) = step.get("uses").and_then(|u| u.as_str()) {
                        out.push(InfraProvision::new(
                            "image",
                            uses,
                            None,
                            file,
                            line_of(content, uses),
                            "github-actions",
                        ));
                    }
                }
            }
        }
    }
    // `${{ secrets.NAME }}` references anywhere in the file.
    for cap in secret_ref_re().captures_iter(content) {
        let name = cap[1].to_string();
        out.push(InfraProvision::new(
            "secret",
            name.clone(),
            None,
            file,
            line_of(content, &name),
            "github-actions",
        ));
    }
    out
}

fn secret_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"secrets\.([A-Za-z_][A-Za-z0-9_]*)").expect("secret regex valid"))
}

// ── GitLab CI ───────────────────────────────────────────────────────────────

fn parse_gitlab_ci(content: &str, file: &str) -> Vec<InfraProvision> {
    let root: Yaml = match serde_yaml::from_str(content) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    if let Some(map) = root.as_mapping() {
        for (key, def) in map {
            match key.as_str() {
                Some("variables") => env_from_yaml(def, content, file, "gitlab-ci", &mut out),
                Some("image") => {
                    if let Some(img) = def.as_str() {
                        out.push(InfraProvision::new(
                            "image",
                            img,
                            None,
                            file,
                            line_of(content, img),
                            "gitlab-ci",
                        ));
                    }
                }
                _ => {
                    // A job: may carry its own variables / image / script.
                    if let Some(env) = def.get("variables") {
                        env_from_yaml(env, content, file, "gitlab-ci", &mut out);
                    }
                    if let Some(img) = def.get("image").and_then(|v| v.as_str()) {
                        out.push(InfraProvision::new(
                            "image",
                            img,
                            None,
                            file,
                            line_of(content, img),
                            "gitlab-ci",
                        ));
                    }
                }
            }
        }
    }
    out
}

// ── Terraform (regex over HCL) ──────────────────────────────────────────────

fn parse_terraform(content: &str, file: &str) -> Vec<InfraProvision> {
    let mut out = Vec::new();
    // `variable "NAME"` declarations.
    for cap in tf_var_re().captures_iter(content) {
        let name = cap[1].to_string();
        out.push(InfraProvision::new(
            "env",
            name.clone(),
            None,
            file,
            line_of(content, &name),
            "terraform",
        ));
    }
    // `image = "..."` references.
    for cap in tf_image_re().captures_iter(content) {
        let img = cap[1].to_string();
        out.push(InfraProvision::new(
            "image",
            img.clone(),
            None,
            file,
            line_of(content, &img),
            "terraform",
        ));
    }
    // `KEY = "VAL"` inside an `environment { ... }` / `env { ... }` block.
    let mut in_env = 0usize;
    for (i, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.starts_with("environment") && line.contains('{')
            || line.starts_with("env ") && line.contains('{')
        {
            in_env += 1;
            continue;
        }
        if in_env > 0 {
            if line.contains('}') {
                in_env = in_env.saturating_sub(1);
                continue;
            }
            if let Some(cap) = tf_kv_re().captures(line) {
                out.push(InfraProvision::new(
                    "env",
                    cap[1].to_string(),
                    Some(cap[2].to_string()),
                    file,
                    i + 1,
                    "terraform",
                ));
            }
        }
    }
    out
}

fn tf_var_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"variable\s+"([^"]+)""#).expect("tf var regex valid"))
}
fn tf_image_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"image\s*=\s*"([^"]+)""#).expect("tf image regex valid"))
}
fn tf_kv_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^([A-Za-z_][A-Za-z0-9_]*)\s*=\s*"?([^"\n]*)"?"#).expect("tf kv regex valid")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_names(p: &[InfraProvision]) -> Vec<&str> {
        p.iter()
            .filter(|x| x.kind == "env")
            .map(|x| x.name.as_str())
            .collect()
    }
    fn has(p: &[InfraProvision], kind: &str, name: &str) -> bool {
        p.iter().any(|x| x.kind == kind && x.name == name)
    }

    #[test]
    fn dockerfile_env_arg_image_expose() {
        let src = "FROM node:20-alpine AS build\nENV NODE_ENV=production PORT=3000\nARG BUILD_ID\nEXPOSE 3000\nCMD [\"node\", \"server.js\"]\n";
        let p = parse_dockerfile(src, "Dockerfile");
        assert!(has(&p, "image", "node:20-alpine"));
        assert!(has(&p, "env", "NODE_ENV"));
        assert_eq!(
            p.iter()
                .find(|x| x.name == "NODE_ENV")
                .unwrap()
                .value
                .as_deref(),
            Some("production")
        );
        assert!(has(&p, "env", "PORT"));
        assert!(has(&p, "env", "BUILD_ID"), "ARG without default");
        assert!(has(&p, "port", "3000"));
        assert!(p.iter().any(|x| x.kind == "command"));
    }

    #[test]
    fn dockerfile_legacy_env_space_form() {
        let p = parse_dockerfile("ENV MY_KEY some value here\n", "Dockerfile");
        assert_eq!(p[0].name, "MY_KEY");
        assert_eq!(p[0].value.as_deref(), Some("some value here"));
    }

    #[test]
    fn compose_environment_list_and_map() {
        let src = "services:\n  api:\n    image: myorg/api:1.2\n    environment:\n      - DATABASE_URL=postgres://x\n      - REDIS_URL\n    ports:\n      - \"8080:8080\"\n  web:\n    image: nginx\n    environment:\n      LOG_LEVEL: info\n";
        let p = parse_compose(src, "docker-compose.yml");
        assert!(has(&p, "image", "myorg/api:1.2"));
        assert!(has(&p, "image", "nginx"));
        assert!(has(&p, "env", "DATABASE_URL"));
        assert!(has(&p, "env", "REDIS_URL"));
        assert!(has(&p, "env", "LOG_LEVEL"));
        assert!(has(&p, "port", "8080:8080"));
    }

    #[test]
    fn k8s_deployment_env_value_and_secret() {
        let src = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n        - name: app\n          image: myorg/app:v3\n          env:\n            - name: LOG_LEVEL\n              value: debug\n            - name: DB_PASSWORD\n              valueFrom:\n                secretKeyRef:\n                  name: db\n                  key: password\n          ports:\n            - containerPort: 8080\n";
        let p = parse_k8s(src, "deploy.yaml");
        assert!(has(&p, "image", "myorg/app:v3"));
        assert!(has(&p, "env", "LOG_LEVEL"));
        assert!(
            has(&p, "secret", "DB_PASSWORD"),
            "secretKeyRef → secret: {p:?}"
        );
        assert!(has(&p, "port", "8080"));
    }

    #[test]
    fn k8s_configmap_and_secret() {
        let src = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: cfg\ndata:\n  FEATURE_X: \"true\"\n  API_HOST: api.example.com\n---\napiVersion: v1\nkind: Secret\nmetadata:\n  name: creds\nstringData:\n  API_TOKEN: abc\n";
        let p = parse_k8s(src, "cfg.yaml");
        assert!(has(&p, "env", "FEATURE_X"));
        assert!(has(&p, "env", "API_HOST"));
        assert!(has(&p, "secret", "API_TOKEN"));
    }

    #[test]
    fn github_actions_env_and_secrets() {
        let src = "name: ci\non: push\nenv:\n  GLOBAL_FLAG: \"1\"\njobs:\n  build:\n    runs-on: ubuntu-latest\n    env:\n      NODE_ENV: test\n    steps:\n      - uses: actions/checkout@v4\n      - run: echo hi\n        env:\n          TOKEN: ${{ secrets.NPM_TOKEN }}\n";
        let p = parse_github_actions(src, ".github/workflows/ci.yml");
        assert!(has(&p, "env", "GLOBAL_FLAG"));
        assert!(has(&p, "env", "NODE_ENV"));
        assert!(has(&p, "env", "TOKEN"));
        assert!(
            has(&p, "secret", "NPM_TOKEN"),
            "secrets.X ref: {:?}",
            env_names(&p)
        );
        assert!(has(&p, "image", "actions/checkout@v4"));
    }

    #[test]
    fn gitlab_ci_variables_and_image() {
        let src = "image: rust:1.79\nvariables:\n  CARGO_HOME: .cargo\nbuild:\n  variables:\n    RUSTFLAGS: \"-D warnings\"\n  script:\n    - cargo build\n";
        let p = parse_gitlab_ci(src, ".gitlab-ci.yml");
        assert!(has(&p, "image", "rust:1.79"));
        assert!(has(&p, "env", "CARGO_HOME"));
        assert!(has(&p, "env", "RUSTFLAGS"));
    }

    #[test]
    fn terraform_variables_env_block_and_image() {
        let src = "variable \"db_host\" {\n  type = string\n}\nresource \"aws_ecs_task_definition\" \"api\" {\n  image = \"myorg/api:latest\"\n  environment {\n    LOG_LEVEL = \"info\"\n    REGION = \"us-east-1\"\n  }\n}\n";
        let p = parse_terraform(src, "main.tf");
        assert!(has(&p, "env", "db_host"), "variable decl");
        assert!(has(&p, "image", "myorg/api:latest"));
        assert!(has(&p, "env", "LOG_LEVEL"), "env block key");
        assert!(has(&p, "env", "REGION"));
    }

    #[test]
    fn detect_routes_by_name() {
        assert!(!detect_and_parse("Dockerfile", "FROM alpine\n").is_empty());
        assert!(
            !detect_and_parse("docker-compose.yml", "services:\n  a:\n    image: x\n").is_empty()
        );
        assert!(
            detect_and_parse("random.yaml", "foo: bar\n").is_empty(),
            "non-manifest YAML ignored"
        );
        assert!(!detect_and_parse(
            "k8s/deploy.yaml",
            "apiVersion: apps/v1\nkind: Deployment\nspec:\n  template:\n    spec:\n      containers:\n        - name: a\n          image: x\n"
        )
        .is_empty());
        assert!(!detect_and_parse("infra/main.tf", "variable \"x\" {}\n").is_empty());
    }
}

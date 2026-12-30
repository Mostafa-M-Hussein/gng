//! Cross-repo / service-graph extraction + matching core.
//!
//! This module links an outbound HTTP client call in one repo to the route
//! handler that serves it in another. It is the **pure** extraction + matching
//! layer: given source text it finds outbound HTTP client calls
//! ([`extract_client_calls`]) and inbound route registrations
//! ([`extract_routes`]), and decides whether a concrete client path matches a
//! route pattern ([`route_matches`]) with compatible methods
//! ([`methods_match`]). There is no filesystem, async, or graph access here.
//!
//! The design is deliberately conservative: it only recognizes clear,
//! well-known framework shapes. Missing a call is acceptable; fabricating one
//! is not. All URL/path strings are run through [`normalize_path`] so that
//! `http://svc:8080/api/x?y=1` and `/api/x/` both reduce to `/api/x`.

use regex::Regex;
use std::collections::HashSet;
use std::sync::OnceLock;

/// An outbound HTTP client call discovered in source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientCall {
    /// HTTP method, uppercase (`"GET"`/`"POST"`/…), or `"ANY"` when the
    /// framework call does not name one.
    pub method: String,
    /// Normalized leading-slash path (see [`normalize_path`]).
    pub path: String,
    /// 1-indexed line the call was found on.
    pub line: usize,
}

/// An inbound route registration discovered in source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteDef {
    /// HTTP method, uppercase (`"GET"`/…), or `"ANY"`.
    pub method: String,
    /// Normalized leading-slash path; may contain params like `:id`, `{id}`,
    /// `<id>`.
    pub path: String,
    /// 1-indexed line the route was declared on.
    pub line: usize,
}

/// How to derive the HTTP method for a matched pattern.
enum MSrc {
    /// A constant method (e.g. `"GET"` for `http.Get`, `"ANY"` for `fetch`).
    Fixed(&'static str),
    /// Take the method from a capture group (1-indexed).
    Group(usize),
}

/// One compiled extraction rule: a regex plus how to read method/path from it.
struct Rule {
    re: Regex,
    msrc: MSrc,
    /// Capture group holding the URL/path literal.
    path_group: usize,
    /// Capture group holding a receiver name that, if it is a known route
    /// registrar (`app`, `router`, …), disqualifies the match as a client call.
    deny_group: Option<usize>,
}

/// Receiver identifiers that register routes rather than make client calls.
const ROUTE_RECEIVERS: [&str; 6] = ["app", "router", "blueprint", "e", "r", "mux"];

/// The quote-char class shared by every pattern.
const QC: &str = r#"["'`]"#;
/// A captured path literal (any run of non-quote characters).
const PC: &str = r#"([^"'`]+)"#;

/// Uppercase and canonicalize an HTTP method token. `request`/`any` collapse to
/// `"ANY"` (Guzzle `request(...)`, Laravel `Route::any`).
fn norm_method(m: &str) -> String {
    let up = m.trim().to_ascii_uppercase();
    if up == "REQUEST" || up == "ANY" {
        "ANY".to_string()
    } else {
        up
    }
}

/// Is `seg` a route path parameter? Handles Express `:id`, Spring/FastAPI
/// `{id}`, and Flask `<id>` / `<int:id>`.
fn is_param(seg: &str) -> bool {
    seg.starts_with(':')
        || (seg.starts_with('{') && seg.ends_with('}'))
        || (seg.starts_with('<') && seg.ends_with('>'))
}

/// Normalize a called URL or path to a leading-slash path.
///
/// Strips a `scheme://host` prefix (`http://svc:8080/api/x` -> `/api/x`), drops
/// any query string or fragment, ensures a leading slash (`api/x` -> `/api/x`),
/// and collapses a trailing slash except at the root. Returns `""` when there
/// is no usable path.
pub fn normalize_path(raw: &str) -> String {
    let mut s = raw.trim();

    // Strip scheme + host: everything up to the first '/' after "://".
    if let Some(idx) = s.find("://") {
        let after = &s[idx + 3..];
        match after.find('/') {
            Some(slash) => s = &after[slash..],
            None => return String::new(),
        }
    }

    // Drop query string / fragment.
    let mut cut = s.len();
    if let Some(q) = s.find('?') {
        cut = cut.min(q);
    }
    if let Some(h) = s.find('#') {
        cut = cut.min(h);
    }
    let s = s[..cut].trim();
    if s.is_empty() {
        return String::new();
    }

    // Ensure a single leading slash.
    let mut out = if s.starts_with('/') {
        s.to_string()
    } else {
        format!("/{}", s)
    };

    // Collapse trailing slash(es), keeping root "/".
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    out
}

/// Does a route pattern match a concrete (already-normalized) client path?
///
/// Path params match exactly one segment: Express `:id`, Spring/FastAPI `{id}`,
/// Flask `<id>` / `<int:id>`. A trailing `*` segment matches the remainder.
/// Otherwise segment counts must line up exactly.
pub fn route_matches(route_path: &str, client_path: &str) -> bool {
    let r: Vec<&str> = route_path.split('/').collect();
    let c: Vec<&str> = client_path.split('/').collect();

    let mut i = 0;
    loop {
        // Trailing router wildcard: matches the rest of the client path.
        if i < r.len() && r[i] == "*" {
            return true;
        }
        match (i >= r.len(), i >= c.len()) {
            (true, true) => return true,
            (true, false) | (false, true) => return false,
            (false, false) => {}
        }
        let rs = r[i];
        let cs = c[i];
        if is_param(rs) {
            // A param matches any single non-empty segment.
            if cs.is_empty() {
                return false;
            }
        } else if rs != cs {
            return false;
        }
        i += 1;
    }
}

/// Are two HTTP methods compatible? Case-insensitive equality, or either side
/// being `"ANY"` / `""` (unknown).
pub fn methods_match(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return true;
    }
    if a.eq_ignore_ascii_case("ANY") || b.eq_ignore_ascii_case("ANY") {
        return true;
    }
    a.eq_ignore_ascii_case(b)
}

/// Compile a list of `(pattern, method-source, path-group, deny-group)` specs
/// into `Rule`s, silently skipping any pattern that fails to compile.
fn compile(specs: Vec<(String, MSrc, usize, Option<usize>)>) -> Vec<Rule> {
    specs
        .into_iter()
        .filter_map(|(pat, msrc, pg, deny)| {
            Regex::new(&pat).ok().map(|re| Rule {
                re,
                msrc,
                path_group: pg,
                deny_group: deny,
            })
        })
        .collect()
}

/// Rules for outbound client calls (see module docs for coverage).
fn client_rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let (q, p) = (QC, PC);
        compile(vec![
            // <ident>.get/post/... ("path")  — axios, requests, httpx, session,
            // http, aiohttp, Go client.Get, Net::HTTP.get, HTTParty, RestClient.
            (
                format!(r"(?i)\b([A-Za-z_]\w*)\.(get|post|put|delete|patch)\s*\(\s*{q}{p}"),
                MSrc::Group(2),
                3,
                Some(1),
            ),
            // fetch("path")
            (
                format!(r"(?i)\bfetch\s*\(\s*{q}{p}"),
                MSrc::Fixed("ANY"),
                1,
                None,
            ),
            // got("path")
            (format!(r"\bgot\s*\(\s*{q}{p}"), MSrc::Fixed("ANY"), 1, None),
            // urllib.request.urlopen("path")
            (
                format!(r"urlopen\s*\(\s*{q}{p}"),
                MSrc::Fixed("ANY"),
                1,
                None,
            ),
            // Go http.NewRequest("METHOD", "path", ...)
            (
                format!(r"NewRequest\w*\s*\(\s*{q}([A-Za-z]+){q}\s*,\s*{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
            // axios({ url: "path", ... }) / $.ajax({ url: "path" })
            (
                format!(r"(?i)\burl\s*:\s*{q}{p}"),
                MSrc::Fixed("ANY"),
                1,
                None,
            ),
            // Spring restTemplate.getForObject/postForObject("path", ...)
            (
                format!(r"(?i)\.(get|post|put|delete)ForObject\s*\(\s*{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
            // webClient.get().uri("path")
            (
                format!(r"(?i)\.(get|post|put|delete)\s*\(\s*\)\s*\.uri\s*\(\s*{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
            // HttpRequest.newBuilder().uri(URI.create("path"))
            (
                format!(r"URI\.create\s*\(\s*{q}{p}"),
                MSrc::Fixed("ANY"),
                1,
                None,
            ),
            // C# httpClient.GetAsync/PostAsync/...("path")
            (
                format!(r"\.(Get|Post|Put|Delete)Async\s*\(\s*{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
            // PHP Guzzle $client->get/post/request("path")
            (
                format!(r"->\s*(get|post|put|delete|patch|request)\s*\(\s*{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
            // Laravel Http::get/post("path")
            (
                format!(r"\bHttp::(get|post|put|delete|patch)\s*\(\s*{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
        ])
    })
}

/// Rules for inbound route registrations (see module docs for coverage).
fn route_rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let (q, p) = (QC, PC);
        compile(vec![
            // FastAPI @app.get / @router.post ("path")
            (
                format!(r"@\w+\.(get|post|put|delete|patch)\s*\(\s*{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
            // Express app.get / router.post ("path", ...)
            (
                format!(r"\b(?:app|router)\.(get|post|put|delete|patch)\s*\(\s*{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
            // NestJS @Get/@Post("path")
            (
                format!(r"@(Get|Post|Put|Delete|Patch)\s*\(\s*{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
            // Spring @GetMapping/@PostMapping(value="path")
            (
                format!(r"@(Get|Post|Put|Delete|Patch)Mapping\s*\(\s*(?:value\s*=\s*)?{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
            // Spring @RequestMapping("path")
            (
                format!(r"@RequestMapping\s*\(\s*(?:value\s*=\s*)?{q}{p}"),
                MSrc::Fixed("ANY"),
                1,
                None,
            ),
            // Go gin/echo router.GET / e.POST("path")
            (
                format!(r"\b\w+\.(GET|POST|PUT|DELETE|PATCH)\s*\(\s*{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
            // Go chi r.Get/r.Post("path")
            (
                format!(r"\br\.(Get|Post|Put|Delete|Patch)\s*\(\s*{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
            // Go mux.HandleFunc("path", ...)
            (
                format!(r"\.HandleFunc\s*\(\s*{q}{p}"),
                MSrc::Fixed("ANY"),
                1,
                None,
            ),
            // Rails  get "path" / post 'path'  (line-anchored DSL)
            (
                format!(r"^\s*(get|post|put|delete|patch)\s+{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
            // Rails  match "path"
            (format!(r"^\s*match\s+{q}{p}"), MSrc::Fixed("ANY"), 1, None),
            // C# [HttpGet("path")]
            (
                format!(r"\[Http(Get|Post|Put|Delete|Patch)\s*\(\s*{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
            // C# [Route("path")]
            (
                format!(r"\[Route\s*\(\s*{q}{p}"),
                MSrc::Fixed("ANY"),
                1,
                None,
            ),
            // C# minimal API app.MapGet/MapPost("path", ...)
            (
                format!(r"\.Map(Get|Post|Put|Delete|Patch)\s*\(\s*{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
            // Laravel Route::get/post/any("path", ...)
            (
                format!(r"Route::(get|post|put|delete|patch|any)\s*\(\s*{q}{p}"),
                MSrc::Group(1),
                2,
                None,
            ),
        ])
    })
}

/// Flask/blueprint `@app.route("path", methods=[...])` — captured specially so
/// the `methods=` list can drive the HTTP method.
fn flask_route_re() -> Option<&'static Regex> {
    static C: OnceLock<Option<Regex>> = OnceLock::new();
    C.get_or_init(|| Regex::new(&format!(r"@\w+\.route\s*\(\s*{QC}{PC}{QC}([^)]*)")).ok())
        .as_ref()
}

/// The `methods=[ ... ]` kwarg matcher.
fn methods_kw_re() -> Option<&'static Regex> {
    static C: OnceLock<Option<Regex>> = OnceLock::new();
    C.get_or_init(|| Regex::new(r"methods\s*=\s*\[([^\]]*)\]").ok())
        .as_ref()
}

/// First alphabetic run inside a methods list.
fn first_alpha_re() -> Option<&'static Regex> {
    static C: OnceLock<Option<Regex>> = OnceLock::new();
    C.get_or_init(|| Regex::new(r"[A-Za-z]+").ok()).as_ref()
}

/// Derive a Flask route method from the tail args after the path literal.
fn flask_method(args: &str) -> String {
    if let (Some(kw), Some(alpha)) = (methods_kw_re(), first_alpha_re()) {
        if let Some(caps) = kw.captures(args) {
            if let Some(list) = caps.get(1) {
                if let Some(m) = alpha.find(list.as_str()) {
                    return norm_method(m.as_str());
                }
            }
        }
    }
    "ANY".to_string()
}

/// Run `rules` over `content`, yielding `(method, path, line)` tuples.
///
/// When `require_url` is set (client calls), the raw literal must start with
/// `/` or `http` — this discards non-URL string arguments such as
/// `cache.get("session-key")`.
fn scan(content: &str, rules: &[Rule], require_url: bool) -> Vec<(String, String, usize)> {
    let mut out = Vec::new();
    for (i, line) in content.lines().enumerate() {
        let ln = i + 1;
        for rule in rules {
            for caps in rule.re.captures_iter(line) {
                if let Some(g) = rule.deny_group {
                    if let Some(m) = caps.get(g) {
                        if ROUTE_RECEIVERS.contains(&m.as_str().to_ascii_lowercase().as_str()) {
                            continue;
                        }
                    }
                }
                let raw = match caps.get(rule.path_group) {
                    Some(m) => m.as_str().trim(),
                    None => continue,
                };
                if require_url && !(raw.starts_with('/') || raw.starts_with("http")) {
                    continue;
                }
                let path = normalize_path(raw);
                if path.is_empty() {
                    continue;
                }
                let method = match &rule.msrc {
                    MSrc::Fixed(m) => (*m).to_string(),
                    MSrc::Group(g) => match caps.get(*g) {
                        Some(mm) => norm_method(mm.as_str()),
                        None => "ANY".to_string(),
                    },
                };
                out.push((method, path, ln));
            }
        }
    }
    out
}

/// Drop exact-duplicate `(method, path, line)` tuples, preserving order.
fn dedup(mut items: Vec<(String, String, usize)>) -> Vec<(String, String, usize)> {
    let mut seen: HashSet<(String, String, usize)> = HashSet::new();
    items.retain(|t| seen.insert(t.clone()));
    items
}

/// Outbound HTTP calls found in `content` (any language).
pub fn extract_client_calls(content: &str) -> Vec<ClientCall> {
    dedup(scan(content, client_rules(), true))
        .into_iter()
        .map(|(method, path, line)| ClientCall { method, path, line })
        .collect()
}

/// Inbound route registrations found in `content` (any language).
pub fn extract_routes(content: &str) -> Vec<RouteDef> {
    let mut raw = scan(content, route_rules(), false);

    // Flask/blueprint routes carry their method in a `methods=[...]` kwarg.
    if let Some(re) = flask_route_re() {
        for (i, line) in content.lines().enumerate() {
            for caps in re.captures_iter(line) {
                let path = match caps.get(1) {
                    Some(m) => normalize_path(m.as_str().trim()),
                    None => continue,
                };
                if path.is_empty() {
                    continue;
                }
                let method = caps
                    .get(2)
                    .map(|m| flask_method(m.as_str()))
                    .unwrap_or_else(|| "ANY".to_string());
                raw.push((method, path, i + 1));
            }
        }
    }

    dedup(raw)
        .into_iter()
        .map(|(method, path, line)| RouteDef { method, path, line })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- normalize_path -------------------------------------------------

    #[test]
    fn normalize_strips_scheme_host() {
        assert_eq!(normalize_path("http://svc:8080/api/x"), "/api/x");
        assert_eq!(normalize_path("https://host/a/b"), "/a/b");
    }

    #[test]
    fn normalize_strips_query_and_fragment() {
        assert_eq!(normalize_path("/api/x?y=1&z=2"), "/api/x");
        assert_eq!(normalize_path("http://h/a?b#c"), "/a");
        assert_eq!(normalize_path("/p#frag"), "/p");
    }

    #[test]
    fn normalize_adds_leading_slash() {
        assert_eq!(normalize_path("api/x"), "/api/x");
    }

    #[test]
    fn normalize_collapses_trailing_slash() {
        assert_eq!(normalize_path("/api/x/"), "/api/x");
        assert_eq!(normalize_path("/api/x///"), "/api/x");
    }

    #[test]
    fn normalize_root_stays_root() {
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(normalize_path("http://svc:8080/"), "/");
    }

    #[test]
    fn normalize_empty_when_no_path() {
        assert_eq!(normalize_path("http://svc:8080"), "");
        assert_eq!(normalize_path("   "), "");
    }

    // ---- route_matches --------------------------------------------------

    #[test]
    fn route_exact_match() {
        assert!(route_matches("/api/users", "/api/users"));
        assert!(!route_matches("/api/users", "/api/orders"));
    }

    #[test]
    fn route_colon_param_matches_segment() {
        assert!(route_matches("/users/:id", "/users/42"));
        assert!(!route_matches("/users/:id", "/users"));
    }

    #[test]
    fn route_brace_and_angle_params_match() {
        assert!(route_matches("/users/{id}", "/users/42"));
        assert!(route_matches("/u/<id>", "/u/7"));
        assert!(route_matches("/u/<int:id>", "/u/7"));
    }

    #[test]
    fn route_segment_count_mismatch_fails() {
        assert!(!route_matches("/a/b", "/a"));
        assert!(!route_matches("/a", "/a/b"));
    }

    #[test]
    fn route_trailing_wildcard_matches_remainder() {
        assert!(route_matches("/files/*", "/files/a/b/c"));
        assert!(route_matches("/files/*", "/files/x"));
        assert!(!route_matches("/files/*", "/other/x"));
    }

    #[test]
    fn route_param_does_not_match_two_segments() {
        assert!(!route_matches("/a/:id", "/a/b/c"));
        assert!(!route_matches("/a/{id}", "/a/b/c"));
    }

    // ---- methods_match --------------------------------------------------

    #[test]
    fn methods_case_insensitive_equal() {
        assert!(methods_match("GET", "get"));
        assert!(methods_match("post", "POST"));
    }

    #[test]
    fn methods_any_and_unknown_are_compatible() {
        assert!(methods_match("GET", "ANY"));
        assert!(methods_match("ANY", "POST"));
        assert!(methods_match("GET", ""));
        assert!(methods_match("", "POST"));
    }

    #[test]
    fn methods_distinct_verbs_fail() {
        assert!(!methods_match("GET", "POST"));
    }

    // ---- extract_client_calls ------------------------------------------

    #[test]
    fn client_fetch_is_any() {
        let calls = extract_client_calls(r#"const r = await fetch("/api/health");"#);
        assert_eq!(
            calls,
            vec![ClientCall {
                method: "ANY".into(),
                path: "/api/health".into(),
                line: 1
            }]
        );
    }

    #[test]
    fn client_axios_post_is_post() {
        let calls = extract_client_calls(r#"axios.post("/api/users", data)"#);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, "POST");
        assert_eq!(calls[0].path, "/api/users");
    }

    #[test]
    fn client_requests_get_is_get() {
        let calls =
            extract_client_calls(r#"resp = requests.get("https://api.example.com/v1/users")"#);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, "GET");
        assert_eq!(calls[0].path, "/v1/users");
    }

    #[test]
    fn client_go_http_post_is_post() {
        let calls = extract_client_calls(
            r#"resp, err := http.Post("http://svc/api/items", "application/json", body)"#,
        );
        assert!(
            calls
                .iter()
                .any(|c| c.method == "POST" && c.path == "/api/items")
        );
    }

    #[test]
    fn client_go_newrequest_uses_first_arg_method() {
        let calls =
            extract_client_calls(r#"req, _ := http.NewRequest("PUT", "/api/things/1", nil)"#);
        assert!(
            calls
                .iter()
                .any(|c| c.method == "PUT" && c.path == "/api/things/1")
        );
    }

    #[test]
    fn client_csharp_getasync_is_get() {
        let calls = extract_client_calls(r#"var res = await httpClient.GetAsync("/api/items");"#);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, "GET");
        assert_eq!(calls[0].path, "/api/items");
    }

    #[test]
    fn client_non_url_string_arg_is_not_captured() {
        // A generic .get() over a cache key must not become a client call.
        let calls = extract_client_calls(r#"let v = cache.get("session-key");"#);
        assert!(calls.is_empty());
    }

    #[test]
    fn client_line_numbers_are_correct() {
        let src = "// header\naxios.get(\"/a\")\n\nfetch(\"/b\")\n";
        let calls = extract_client_calls(src);
        let get = calls.iter().find(|c| c.path == "/a").expect("a");
        let any = calls.iter().find(|c| c.path == "/b").expect("b");
        assert_eq!(get.line, 2);
        assert_eq!(any.line, 4);
    }

    // ---- extract_routes -------------------------------------------------

    #[test]
    fn route_fastapi_decorator() {
        let routes = extract_routes(r#"@app.get("/api/users")"#);
        assert!(
            routes
                .iter()
                .any(|r| r.method == "GET" && r.path == "/api/users" && r.line == 1)
        );
    }

    #[test]
    fn route_express_registration() {
        let routes = extract_routes(r#"app.post("/login", handler)"#);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].method, "POST");
        assert_eq!(routes[0].path, "/login");
    }

    #[test]
    fn route_spring_getmapping() {
        let routes = extract_routes(r#"@GetMapping("/api/v1/items")"#);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].method, "GET");
        assert_eq!(routes[0].path, "/api/v1/items");
    }

    #[test]
    fn route_gin_registration() {
        let routes = extract_routes(r#"router.GET("/ping", handler)"#);
        assert!(
            routes
                .iter()
                .any(|r| r.method == "GET" && r.path == "/ping")
        );
    }

    #[test]
    fn route_laravel_registration() {
        let routes = extract_routes(r#"Route::get('/users', [UserController::class, 'index']);"#);
        assert!(
            routes
                .iter()
                .any(|r| r.method == "GET" && r.path == "/users")
        );
    }

    #[test]
    fn route_flask_methods_list() {
        let routes = extract_routes(r#"@app.route("/submit", methods=["POST"])"#);
        assert!(
            routes
                .iter()
                .any(|r| r.method == "POST" && r.path == "/submit")
        );
    }

    #[test]
    fn route_line_numbers_are_correct() {
        let src = "import x\n\n@app.get(\"/a\")\napp.post(\"/b\")\n";
        let routes = extract_routes(src);
        assert_eq!(routes.iter().find(|r| r.path == "/a").expect("a").line, 3);
        assert_eq!(routes.iter().find(|r| r.path == "/b").expect("b").line, 4);
    }

    // ---- end-to-end -----------------------------------------------------

    #[test]
    fn end_to_end_client_call_matches_route() {
        let call = &extract_client_calls(r#"axios.get("/api/users/42")"#)[0];
        let route = &extract_routes(r#"@app.get("/api/users/{id}")"#)[0];

        assert_eq!(call.method, "GET");
        assert_eq!(call.path, "/api/users/42");
        assert_eq!(route.method, "GET");
        assert_eq!(route.path, "/api/users/{id}");

        assert!(route_matches(&route.path, &call.path));
        assert!(methods_match(&route.method, &call.method));
    }
}

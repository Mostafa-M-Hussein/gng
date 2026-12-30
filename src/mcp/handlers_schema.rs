use super::*;
use serde_json::Value;

impl McpServer {
    pub(super) async fn tool_schema(&self, arguments: &Value) -> Result<String, String> {
        let table_filter = arguments.get("table").and_then(|v| v.as_str());

        let mut output = String::new();
        output.push_str("📊 DATABASE SCHEMA\n");
        output.push_str("─".repeat(50).as_str());
        output.push_str("\n\n");

        // Search for schema files - patterns stored but not all used directly
        let _schema_patterns = [
            (
                "drizzle",
                r#"export const (\w+)\s*=\s*(pgTable|mysqlTable|sqliteTable)"#,
            ),
            ("prisma", r#"model\s+(\w+)\s*\{"#),
            ("typeorm", r#"@Entity"#),
        ];

        let mut tables_found: Vec<(String, String, String, Vec<String>)> = Vec::new(); // (name, file, orm, columns)

        // Find Drizzle schema files
        let drizzle_result = std::process::Command::new("rg")
            .args(["-l", "--glob", "*.ts", "pgTable|mysqlTable|sqliteTable"])
            .current_dir(&self.project_root)
            .output();

        if let Ok(result) = drizzle_result {
            let stdout = String::from_utf8_lossy(&result.stdout).to_string();
            for file in stdout.lines().filter(|l| !l.is_empty()) {
                // Read file and extract table definitions
                if let Ok(content) = std::fs::read_to_string(self.project_root.join(file)) {
                    self.parse_drizzle_schema(&content, file, &mut tables_found);
                }
            }
        }

        // Find Prisma schema
        let prisma_result = std::process::Command::new("rg")
            .args(["-l", "--glob", "*.prisma", "model"])
            .current_dir(&self.project_root)
            .output();

        if let Ok(result) = prisma_result {
            let stdout = String::from_utf8_lossy(&result.stdout).to_string();
            for file in stdout.lines().filter(|l| !l.is_empty()) {
                if let Ok(content) = std::fs::read_to_string(self.project_root.join(file)) {
                    self.parse_prisma_schema(&content, file, &mut tables_found);
                }
            }
        }

        // Python ORMs: SQLAlchemy (`__tablename__`, `Column`/`mapped_column`,
        // `Mapped[...]`) and Django (`class X(models.Model)`).
        let python_result = std::process::Command::new("rg")
            .args([
                "-l",
                "--glob",
                "*.py",
                r#"__tablename__|models\.Model|db\.Model|mapped_column|DeclarativeBase|declarative_base"#,
            ])
            .current_dir(&self.project_root)
            .output();
        if let Ok(result) = python_result {
            let stdout = String::from_utf8_lossy(&result.stdout).to_string();
            for file in stdout.lines().filter(|l| !l.is_empty()) {
                if let Ok(content) = std::fs::read_to_string(self.project_root.join(file)) {
                    self.parse_python_schema(&content, file, &mut tables_found);
                }
            }
        }

        if tables_found.is_empty() {
            output.push_str("No schema files found.\n\n");
            output.push_str("Searched for:\n");
            output.push_str("  • Drizzle: pgTable/mysqlTable/sqliteTable in *.ts\n");
            output.push_str("  • Prisma: model definitions in *.prisma\n");
            output.push_str("  • SQLAlchemy / Django: models in *.py\n");
            if let Some(warn) = self.path_mismatch_warning().await {
                output.push('\n');
                output.push_str(&warn);
                output.push('\n');
            }
            return Ok(output);
        }

        // Filter by table name if provided
        let filtered: Vec<_> = if let Some(filter) = table_filter {
            tables_found
                .iter()
                .filter(|(name, _, _, _)| name.to_lowercase().contains(&filter.to_lowercase()))
                .collect()
        } else {
            tables_found.iter().collect()
        };

        if filtered.is_empty() {
            output.push_str(&format!(
                "Table '{}' not found.\n\n",
                table_filter.unwrap_or("")
            ));
            output.push_str("Available tables:\n");
            for (name, file, orm, _) in &tables_found {
                output.push_str(&format!("  • {} ({}) in {}\n", name, orm, file));
            }
            return Ok(output);
        }

        for (name, file, orm, columns) in filtered {
            output.push_str(&format!("## {} ({})\n", name, orm));
            output.push_str(&format!("File: {}\n\n", file));
            output.push_str("| Column | Type |\n");
            output.push_str("|--------|------|\n");
            for col in columns {
                output.push_str(&format!("| {} |\n", col));
            }
            output.push('\n');
        }

        Ok(output)
    }

    pub(super) fn parse_drizzle_schema(
        &self,
        content: &str,
        file: &str,
        tables: &mut Vec<(String, String, String, Vec<String>)>,
    ) {
        // Match: export const tableName = pgTable('table_name', { ... })
        let table_re = regex::Regex::new(
            r#"export\s+const\s+(\w+)\s*=\s*(pgTable|mysqlTable|sqliteTable)\s*\(\s*["'](\w+)["']"#,
        )
        .ok();

        let col_re = regex::Regex::new(r"(\w+)\s*:\s*(varchar|text|integer|boolean|timestamp|uuid|serial|bigint|decimal|json|jsonb)\s*\(").ok();
        if let Some(re) = table_re {
            for cap in re.captures_iter(content) {
                let var_name = cap.get(1).map(|m| m.as_str()).unwrap_or("");
                let table_name = cap.get(3).map(|m| m.as_str()).unwrap_or(var_name);

                // Extract columns - find the object definition
                let start = cap.get(0).map(|m| m.end()).unwrap_or(0);
                let mut columns = Vec::new();

                // Simple column extraction - look for column_name: type(...)
                if let Some(col_re) = col_re.as_ref() {
                    let remaining = &content[start..];
                    // Only search within the table definition (until closing }).
                    // The 500-byte fallback used to be a raw byte cap — that panics on
                    // multi-byte UTF-8 chars (Arabic, CJK, emoji) sitting on the boundary.
                    // floor_char_boundary walks back to a char-aligned cut.
                    let end_pos = remaining.find("});").unwrap_or_else(|| {
                        crate::mcp::floor_char_boundary(remaining, 500.min(remaining.len()))
                    });
                    let table_def = &remaining[..end_pos];

                    for col_cap in col_re.captures_iter(table_def) {
                        let col_name = col_cap.get(1).map(|m| m.as_str()).unwrap_or("");
                        let col_type = col_cap.get(2).map(|m| m.as_str()).unwrap_or("");
                        columns.push(format!("{} | {}", col_name, col_type));
                    }
                }

                tables.push((
                    table_name.to_string(),
                    file.to_string(),
                    "drizzle".to_string(),
                    columns,
                ));
            }
        }
    }

    pub(super) fn parse_prisma_schema(
        &self,
        content: &str,
        file: &str,
        tables: &mut Vec<(String, String, String, Vec<String>)>,
    ) {
        // Match: model ModelName { ... }
        let model_re = regex::Regex::new(r"model\s+(\w+)\s*\{([^}]+)\}").ok();

        if let Some(re) = model_re {
            for cap in re.captures_iter(content) {
                let model_name = cap.get(1).map(|m| m.as_str()).unwrap_or("");
                let body = cap.get(2).map(|m| m.as_str()).unwrap_or("");

                let mut columns = Vec::new();
                for line in body.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with("@@") || trimmed.starts_with("//")
                    {
                        continue;
                    }
                    // Parse: fieldName Type modifiers
                    let parts: Vec<&str> = trimmed.split_whitespace().collect();
                    if parts.len() >= 2 {
                        let field_name = parts[0];
                        let field_type = parts[1];
                        columns.push(format!("{} | {}", field_name, field_type));
                    }
                }

                tables.push((
                    model_name.to_string(),
                    file.to_string(),
                    "prisma".to_string(),
                    columns,
                ));
            }
        }
    }

    /// Parse Python ORM models — SQLAlchemy and Django — by scanning class
    /// blocks. A class is a model when it inherits a Django/SQLAlchemy base or
    /// carries `__tablename__` / `Column` / `mapped_column` / `Mapped[...]` /
    /// `models.<Field>(...)`. Columns are recorded as `name (type)`.
    pub(super) fn parse_python_schema(
        &self,
        content: &str,
        file: &str,
        tables: &mut Vec<(String, String, String, Vec<String>)>,
    ) {
        let class_re = match regex::Regex::new(r"^(\s*)class\s+(\w+)\s*\(([^)]*)\)\s*:") {
            Ok(re) => re,
            Err(_) => return,
        };
        let tablename_re = regex::Regex::new(r#"__tablename__\s*=\s*['"](\w+)['"]"#).ok();
        let django_col_re = regex::Regex::new(r"^\s*(\w+)\s*=\s*models\.(\w+)\s*\(").ok();
        let sa_col_re =
            regex::Regex::new(r"^\s*(\w+)\s*=\s*(?:Column|mapped_column)\s*\(\s*(\w+)?").ok();
        let sa_mapped_re = regex::Regex::new(r"^\s*(\w+)\s*:\s*Mapped\[\s*([\w\.]+)").ok();

        // (class_name, table_name, orm, columns, body_indent)
        struct Cur {
            name: String,
            table: String,
            orm: Option<&'static str>,
            cols: Vec<String>,
            indent: usize,
        }
        let mut cur: Option<Cur> = None;

        let flush = |cur: Option<Cur>, tables: &mut Vec<(String, String, String, Vec<String>)>| {
            if let Some(c) = cur {
                // Only emit classes we identified as ORM models.
                if let Some(orm) = c.orm {
                    tables.push((c.table, file.to_string(), orm.to_string(), c.cols));
                }
            }
        };

        for line in content.lines() {
            if let Some(cap) = class_re.captures(line) {
                flush(cur.take(), tables);
                let indent = cap.get(1).map(|m| m.as_str().len()).unwrap_or(0);
                let name = cap.get(2).map(|m| m.as_str()).unwrap_or("").to_string();
                let parents = cap.get(3).map(|m| m.as_str()).unwrap_or("");
                let orm = if parents.contains("models.Model") || parents.contains(".Model") {
                    Some("django")
                } else if parents.contains("Base")
                    || parents.contains("DeclarativeBase")
                    || parents.contains("db.Model")
                {
                    Some("sqlalchemy")
                } else {
                    None
                };
                cur = Some(Cur {
                    table: name.clone(),
                    name,
                    orm,
                    cols: Vec::new(),
                    indent,
                });
                continue;
            }
            let Some(c) = cur.as_mut() else { continue };
            // A dedent to/below the class line ends the body.
            let line_indent = line.len() - line.trim_start().len();
            if !line.trim().is_empty() && line_indent <= c.indent {
                flush(cur.take(), tables);
                continue;
            }
            if let Some(re) = &tablename_re
                && let Some(t) = re.captures(line).and_then(|c| c.get(1))
            {
                c.table = t.as_str().to_string();
                c.orm.get_or_insert("sqlalchemy");
                continue;
            }
            if let Some(re) = &django_col_re
                && let Some(cap) = re.captures(line)
            {
                c.orm.get_or_insert("django");
                c.cols.push(format!(
                    "{} ({})",
                    &cap[1],
                    cap.get(2).map(|m| m.as_str()).unwrap_or("")
                ));
                continue;
            }
            if let Some(re) = &sa_col_re
                && let Some(cap) = re.captures(line)
            {
                c.orm.get_or_insert("sqlalchemy");
                let ty = cap.get(2).map(|m| m.as_str()).unwrap_or("");
                c.cols.push(if ty.is_empty() {
                    cap[1].to_string()
                } else {
                    format!("{} ({})", &cap[1], ty)
                });
                continue;
            }
            if let Some(re) = &sa_mapped_re
                && let Some(cap) = re.captures(line)
            {
                c.orm.get_or_insert("sqlalchemy");
                c.cols.push(format!(
                    "{} ({})",
                    &cap[1],
                    cap.get(2).map(|m| m.as_str()).unwrap_or("")
                ));
                continue;
            }
            let _ = c.name; // name retained for potential future use
        }
        flush(cur, tables);
    }

    /// code_route - Map HTTP routes to handlers

    pub(super) async fn tool_route(&self, arguments: &Value) -> Result<String, String> {
        let route_filter = arguments.get("route").and_then(|v| v.as_str());
        let method_filter = arguments.get("method").and_then(|v| v.as_str());

        let mut output = String::new();
        output.push_str("🛣️ HTTP ROUTES\n");
        output.push_str("─".repeat(50).as_str());
        output.push_str("\n\n");

        let mut routes: Vec<(String, String, String, String, u32)> = Vec::new(); // (method, path, handler, file, line)

        // NestJS decorators: @Get(), @Post(), @Put(), @Delete(), @Patch()
        let _decorator_patterns = [
            ("GET", r#"@Get\s*\(\s*['"]([^'"]*)['"]\s*\)"#),
            ("POST", r#"@Post\s*\(\s*['"]([^'"]*)['"]\s*\)"#),
            ("PUT", r#"@Put\s*\(\s*['"]([^'"]*)['"]\s*\)"#),
            ("DELETE", r#"@Delete\s*\(\s*['"]([^'"]*)['"]\s*\)"#),
            ("PATCH", r#"@Patch\s*\(\s*['"]([^'"]*)['"]\s*\)"#),
            ("GET", r#"@Get\s*\(\s*\)"#), // No path = root
            ("POST", r#"@Post\s*\(\s*\)"#),
        ];

        // Find controller files
        let controller_result = std::process::Command::new("rg")
            .args([
                "-l",
                "--glob",
                "*.ts",
                "--glob",
                "*.controller.ts",
                "@Controller|@Get|@Post|@Put|@Delete",
            ])
            .current_dir(&self.project_root)
            .output();

        if let Ok(result) = controller_result {
            let stdout = String::from_utf8_lossy(&result.stdout).to_string();
            for file in stdout.lines().filter(|l| !l.is_empty()) {
                if let Ok(content) = std::fs::read_to_string(self.project_root.join(file)) {
                    self.parse_nestjs_routes(&content, file, &mut routes);
                }
            }
        }

        // Express + Hono + Fastify: <ident>.get('/path', handler).
        // Path-starts-with-`/` and-a-quote keeps false positives down (we
        // don't catch generic `.get(0)` array access).
        let express_result = std::process::Command::new("rg")
            .args([
                "-n",
                "--glob",
                "*.ts",
                "--glob",
                "*.tsx",
                "--glob",
                "*.js",
                r#"\w+\.(get|post|put|delete|patch)\s*\(\s*['"`]/"#,
            ])
            .current_dir(&self.project_root)
            .output();

        if let Ok(result) = express_result {
            let stdout = String::from_utf8_lossy(&result.stdout).to_string();
            self.parse_express_routes(&stdout, &mut routes);
        }

        // FastAPI / Flask: @app.get('/path'), @router.post('/path'),
        // @app.route('/path', methods=[...]).
        let python_result = std::process::Command::new("rg")
            .args([
                "-n",
                "--glob",
                "*.py",
                r#"@\w+\.(get|post|put|delete|patch|route)\s*\(\s*['"]"#,
            ])
            .current_dir(&self.project_root)
            .output();
        if let Ok(result) = python_result {
            let stdout = String::from_utf8_lossy(&result.stdout).to_string();
            self.parse_python_routes(&stdout, &mut routes);
        }

        // Django URLconf: path('x/', view) / re_path(r'^x$', view) / url(...)
        // in urlpatterns. The HTTP method lives in the view, not the URL, so
        // these are reported as method ANY.
        let django_result = std::process::Command::new("rg")
            .args([
                "-n",
                "--glob",
                "*.py",
                r#"^\s*(?:path|re_path|url)\s*\(\s*r?['"]"#,
            ])
            .current_dir(&self.project_root)
            .output();
        if let Ok(result) = django_result {
            let stdout = String::from_utf8_lossy(&result.stdout).to_string();
            self.parse_django_urls(&stdout, &mut routes);
        }

        if routes.is_empty() {
            output.push_str("No routes found.\n\n");
            output.push_str("Searched for:\n");
            output.push_str("  • NestJS: @Get/@Post/@Put/@Delete decorators\n");
            output.push_str("  • Express/Hono/Fastify: <router>.get('/path', ...)\n");
            output.push_str(
                "  • FastAPI/Flask: @app.get('/path') / @app.route('/path', methods=[...])\n",
            );
            output.push_str("  • Django: path()/re_path()/url() in urls.py\n");
            if let Some(warn) = self.path_mismatch_warning().await {
                output.push('\n');
                output.push_str(&warn);
                output.push('\n');
            }
            return Ok(output);
        }

        // Apply filters
        let filtered: Vec<_> = routes
            .iter()
            .filter(|(method, path, _, _, _)| {
                let method_ok = method_filter.map(|m| method == m).unwrap_or(true);
                let route_ok = route_filter.map(|r| path.contains(r)).unwrap_or(true);
                method_ok && route_ok
            })
            .collect();

        if filtered.is_empty() {
            output.push_str("No routes match filter.\n\n");
            output.push_str("All routes:\n");
            for (method, path, handler, file, line) in &routes {
                output.push_str(&format!(
                    "  {} {} → {} ({}:{})\n",
                    method, path, handler, file, line
                ));
            }
            return Ok(output);
        }

        output.push_str(&format!("Found {} routes:\n\n", filtered.len()));
        output.push_str("| Method | Path | Handler | Location |\n");
        output.push_str("|--------|------|---------|----------|\n");

        for (method, path, handler, file, line) in filtered {
            output.push_str(&format!(
                "| {} | {} | {} | {}:{} |\n",
                method, path, handler, file, line
            ));
        }

        Ok(output)
    }

    pub(super) fn parse_nestjs_routes(
        &self,
        content: &str,
        file: &str,
        routes: &mut Vec<(String, String, String, String, u32)>,
    ) {
        // First find the @Controller base path
        let controller_re = regex::Regex::new(r#"@Controller\s*\(\s*['"]([^'"]*)['"]\s*\)"#).ok();
        let base_path = controller_re
            .as_ref()
            .and_then(|re| re.captures(content))
            .and_then(|cap| cap.get(1))
            .map(|m| m.as_str())
            .unwrap_or("");

        // Find route decorators with their methods
        let route_re = regex::Regex::new(r#"@(Get|Post|Put|Delete|Patch)\s*\(\s*['"]?([^'")]*)?['"]?\s*\)\s*\n\s*(?:async\s+)?(\w+)\s*\("#).ok();

        if let Some(re) = route_re {
            for cap in re.captures_iter(content) {
                let method = cap
                    .get(1)
                    .map(|m| m.as_str().to_uppercase())
                    .unwrap_or_default();
                let path_raw = cap.get(2).map(|m| m.as_str()).unwrap_or("");
                // Strip any query string / fragment from the decorator path
                // so `@Post('signin?origin=admin')` indexes as `/auth/signin`.
                let path = path_raw.split(['?', '#']).next().unwrap_or(path_raw);
                let handler = cap.get(3).map(|m| m.as_str()).unwrap_or("");

                let full_path = if path.is_empty() {
                    format!("/{}", base_path)
                } else {
                    format!("/{}/{}", base_path, path.trim_start_matches('/'))
                };

                // Find line number
                let pos = cap.get(0).map(|m| m.start()).unwrap_or(0);
                let line = content[..pos].matches('\n').count() as u32 + 1;

                routes.push((
                    method,
                    full_path,
                    handler.to_string(),
                    file.to_string(),
                    line,
                ));
            }
        }
    }

    pub(super) fn parse_express_routes(
        &self,
        grep_output: &str,
        routes: &mut Vec<(String, String, String, String, u32)>,
    ) {
        // Parse ripgrep output: file:line:content. Captures the router
        // identifier so a Hono `auth.post('/send-code', ...)` shows the
        // namespace ("auth") instead of a generic "handler" label.
        let route_re =
            regex::Regex::new(r#"(\w+)\.(get|post|put|delete|patch)\s*\(\s*['"`]([^'"`]+)['"`]"#)
                .ok();

        for line in grep_output.lines() {
            let parts: Vec<&str> = line.splitn(3, ':').collect();
            if parts.len() >= 3 {
                let file = parts[0];
                let line_num: u32 = parts[1].parse().unwrap_or(0);
                let content = parts[2];

                if let Some(re) = &route_re
                    && let Some(cap) = re.captures(content)
                {
                    let router = cap.get(1).map(|m| m.as_str()).unwrap_or("");
                    let method = cap
                        .get(2)
                        .map(|m| m.as_str().to_uppercase())
                        .unwrap_or_default();
                    let path_raw = cap.get(3).map(|m| m.as_str()).unwrap_or("");
                    // Drop any query string / fragment baked into the
                    // route literal (e.g. `/auth/signin?origin=admin`).
                    // The matcher keys on the path only, so a query
                    // suffix would otherwise make every lookup miss.
                    let path = path_raw.split(['?', '#']).next().unwrap_or(path_raw);
                    // Skip obvious non-router identifiers that happen to
                    // share a method name (e.g. `Map.get`, `Promise.then`).
                    let lower = router.to_ascii_lowercase();
                    if matches!(
                        lower.as_str(),
                        "map"
                            | "set"
                            | "promise"
                            | "math"
                            | "json"
                            | "object"
                            | "array"
                            | "string"
                            | "number"
                    ) {
                        continue;
                    }
                    routes.push((
                        method,
                        path.to_string(),
                        router.to_string(),
                        file.to_string(),
                        line_num,
                    ));
                }
            }
        }
    }

    /// Parse FastAPI / Flask route decorators from ripgrep output
    /// (`file:line:content`). Handles `@app.get('/x')`, `@router.post('/x')`,
    /// and Flask's `@app.route('/x', methods=['GET','POST'])` (default GET).
    /// The handler label is the decorator's app/router identifier.
    pub(super) fn parse_python_routes(
        &self,
        grep_output: &str,
        routes: &mut Vec<(String, String, String, String, u32)>,
    ) {
        let route_re = match regex::Regex::new(
            r#"@(\w+)\.(get|post|put|delete|patch|route)\s*\(\s*['"]([^'"]+)['"]([^)]*)"#,
        ) {
            Ok(re) => re,
            Err(_) => return,
        };
        let methods_re = regex::Regex::new(r#"methods\s*=\s*\[([^\]]*)\]"#).ok();

        for line in grep_output.lines() {
            let parts: Vec<&str> = line.splitn(3, ':').collect();
            if parts.len() < 3 {
                continue;
            }
            let file = parts[0];
            let line_num: u32 = parts[1].parse().unwrap_or(0);
            let content = parts[2];

            let Some(cap) = route_re.captures(content) else {
                continue;
            };
            let router = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let verb = cap.get(2).map(|m| m.as_str()).unwrap_or("");
            let path_raw = cap.get(3).map(|m| m.as_str()).unwrap_or("");
            let rest = cap.get(4).map(|m| m.as_str()).unwrap_or("");
            let path = path_raw.split(['?', '#']).next().unwrap_or(path_raw);

            // Flask `@app.route` carries its verbs in `methods=[...]`; FastAPI's
            // `.get/.post/...` name the verb directly.
            let methods: Vec<String> = if verb.eq_ignore_ascii_case("route") {
                methods_re
                    .as_ref()
                    .and_then(|re| re.captures(rest))
                    .map(|c| {
                        c.get(1)
                            .map(|m| m.as_str())
                            .unwrap_or("")
                            .split(',')
                            .map(|s| s.trim().trim_matches(['\'', '"', ' ']).to_uppercase())
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                    })
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| vec!["GET".to_string()])
            } else {
                vec![verb.to_uppercase()]
            };

            for method in methods {
                routes.push((
                    method,
                    path.to_string(),
                    router.to_string(),
                    file.to_string(),
                    line_num,
                ));
            }
        }
    }

    /// Parse Django URLconf entries from ripgrep output (`file:line:content`).
    /// Handles `path('x/', view)`, `re_path(r'^x$', view)`, and the legacy
    /// `url(r'^x$', view)`. Django dispatches HTTP methods inside the view, so
    /// the method is reported as `ANY`; the handler is the view reference.
    pub(super) fn parse_django_urls(
        &self,
        grep_output: &str,
        routes: &mut Vec<(String, String, String, String, u32)>,
    ) {
        let re = match regex::Regex::new(
            r#"^\s*(?:path|re_path|url)\s*\(\s*r?['"]([^'"]*)['"]\s*,\s*([A-Za-z_][\w\.]*)"#,
        ) {
            Ok(re) => re,
            Err(_) => return,
        };
        for line in grep_output.lines() {
            let parts: Vec<&str> = line.splitn(3, ':').collect();
            if parts.len() < 3 {
                continue;
            }
            let file = parts[0];
            let line_num: u32 = parts[1].parse().unwrap_or(0);
            let content = parts[2];
            let Some(cap) = re.captures(content) else {
                continue;
            };
            let path = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let view_raw = cap.get(2).map(|m| m.as_str()).unwrap_or("");
            // Class-based views are referenced as `MyView.as_view()`; show the
            // class, not the `.as_view` shim.
            let view = view_raw.strip_suffix(".as_view").unwrap_or(view_raw);
            // Normalise: a leading `/` for readability; strip re_path anchors.
            let clean = path.trim_start_matches('^').trim_end_matches('$');
            let shown = if clean.starts_with('/') {
                clean.to_string()
            } else {
                format!("/{}", clean)
            };
            routes.push((
                "ANY".to_string(),
                shown,
                view.to_string(),
                file.to_string(),
                line_num,
            ));
        }
    }

    /// code_env - Trace environment variable usage

    pub(super) async fn tool_env(&self, arguments: &Value) -> Result<String, String> {
        let env_filter = arguments.get("name").and_then(|v| v.as_str());

        let mut output = String::new();
        output.push_str("🔐 ENVIRONMENT VARIABLES\n");
        output.push_str("─".repeat(50).as_str());
        output.push_str("\n\n");

        let mut env_vars: HashMap<String, Vec<(String, String, u32)>> = HashMap::new(); // var_name -> [(type, file, line)]

        // 1. Find process.env.X reads in JS/TS
        let process_env_result = std::process::Command::new("rg")
            .args([
                "-n",
                "--glob",
                "*.ts",
                "--glob",
                "*.tsx",
                "--glob",
                "*.js",
                "--glob",
                "*.jsx",
                r#"process\.env\.(\w+)|process\.env\[["'](\w+)["']\]"#,
            ])
            .current_dir(&self.project_root)
            .output();

        if let Ok(result) = process_env_result {
            let stdout = String::from_utf8_lossy(&result.stdout).to_string();
            self.parse_env_reads(&stdout, &mut env_vars, "read");
        }

        // 2. Find .env file definitions
        let env_files = vec![
            ".env",
            ".env.local",
            ".env.development",
            ".env.production",
            ".env.example",
        ];
        for env_file in env_files {
            let path = self.project_root.join(env_file);
            if path.exists()
                && let Ok(content) = std::fs::read_to_string(&path)
            {
                for (line_num, line) in content.lines().enumerate() {
                    if line.trim().is_empty() || line.starts_with('#') {
                        continue;
                    }
                    if let Some(eq_pos) = line.find('=') {
                        let var_name = line[..eq_pos].trim();
                        env_vars.entry(var_name.to_string()).or_default().push((
                            "defined".to_string(),
                            env_file.to_string(),
                            line_num as u32 + 1,
                        ));
                    }
                }
            }
        }

        // 3. Find docker-compose env definitions
        let compose_result = std::process::Command::new("rg")
            .args([
                "-n",
                "--glob",
                "docker-compose*.yml",
                "--glob",
                "docker-compose*.yaml",
                r"^\s+- (\w+)=|^\s+(\w+):",
            ])
            .current_dir(&self.project_root)
            .output();

        if let Ok(result) = compose_result {
            let stdout = String::from_utf8_lossy(&result.stdout).to_string();
            for line in stdout.lines() {
                let parts: Vec<&str> = line.splitn(3, ':').collect();
                if parts.len() >= 3 {
                    let file = parts[0];
                    let line_num: u32 = parts[1].parse().unwrap_or(0);
                    let content = parts[2].trim();

                    // Extract env var name
                    if content.starts_with("- ")
                        && let Some(eq_pos) = content.find('=')
                    {
                        let var_name = content[2..eq_pos].trim();
                        env_vars.entry(var_name.to_string()).or_default().push((
                            "docker-compose".to_string(),
                            file.to_string(),
                            line_num,
                        ));
                    }
                }
            }
        }

        // 4. Find Dockerfile ARG/ENV
        let dockerfile_result = std::process::Command::new("rg")
            .args(["-n", "--glob", "Dockerfile*", r"^(ARG|ENV)\s+(\w+)"])
            .current_dir(&self.project_root)
            .output();

        let dockerfile_re = regex::Regex::new(r"^(ARG|ENV)\s+(\w+)").ok();
        if let Ok(result) = dockerfile_result {
            let stdout = String::from_utf8_lossy(&result.stdout).to_string();
            for line in stdout.lines() {
                let parts: Vec<&str> = line.splitn(3, ':').collect();
                if parts.len() >= 3 {
                    let file = parts[0];
                    let line_num: u32 = parts[1].parse().unwrap_or(0);
                    let content = parts[2].trim();

                    if let Some(re) = dockerfile_re.as_ref()
                        && let Some(cap) = re.captures(content)
                    {
                        let kind = cap
                            .get(1)
                            .map(|m| m.as_str().to_lowercase())
                            .unwrap_or_default();
                        let var_name = cap.get(2).map(|m| m.as_str()).unwrap_or("");
                        env_vars.entry(var_name.to_string()).or_default().push((
                            format!("dockerfile-{}", kind),
                            file.to_string(),
                            line_num,
                        ));
                    }
                }
            }
        }

        if env_vars.is_empty() {
            output.push_str("No environment variables found.\n");
            if let Some(warn) = self.path_mismatch_warning().await {
                output.push('\n');
                output.push_str(&warn);
                output.push('\n');
            }
            return Ok(output);
        }

        // Filter if name provided
        let filtered: Vec<_> = if let Some(filter) = env_filter {
            env_vars
                .iter()
                .filter(|(name, _)| name.to_lowercase().contains(&filter.to_lowercase()))
                .collect()
        } else {
            env_vars.iter().collect()
        };

        if filtered.is_empty() {
            output.push_str(&format!(
                "Env var '{}' not found.\n\n",
                env_filter.unwrap_or("")
            ));
            output.push_str("All env vars:\n");
            for name in env_vars.keys().take(20) {
                output.push_str(&format!("  • {}\n", name));
            }
            if env_vars.len() > 20 {
                output.push_str(&format!("  ... and {} more\n", env_vars.len() - 20));
            }
            return Ok(output);
        }

        output.push_str(&format!("Found {} env vars:\n\n", filtered.len()));

        for (name, usages) in filtered {
            output.push_str(&format!("## {}\n", name));

            let defined: Vec<_> = usages.iter().filter(|(t, _, _)| t != "read").collect();
            let reads: Vec<_> = usages.iter().filter(|(t, _, _)| t == "read").collect();

            if !defined.is_empty() {
                output.push_str("**Defined in:**\n");
                for (kind, file, line) in defined {
                    output.push_str(&format!("  • {} ({}:{})\n", kind, file, line));
                }
            }

            if !reads.is_empty() {
                output.push_str("**Read in:**\n");
                for (_, file, line) in reads.iter().take(5) {
                    output.push_str(&format!("  • {}:{}\n", file, line));
                }
                if reads.len() > 5 {
                    output.push_str(&format!("  ... and {} more reads\n", reads.len() - 5));
                }
            }

            output.push('\n');
        }

        Ok(output)
    }

    pub(super) fn parse_env_reads(
        &self,
        grep_output: &str,
        env_vars: &mut HashMap<String, Vec<(String, String, u32)>>,
        kind: &str,
    ) {
        let re = regex::Regex::new(r#"process\.env\.(\w+)|process\.env\[["'](\w+)["']\]"#).ok();

        for line in grep_output.lines() {
            let parts: Vec<&str> = line.splitn(3, ':').collect();
            if parts.len() >= 3 {
                let file = parts[0];
                let line_num: u32 = parts[1].parse().unwrap_or(0);
                let content = parts[2];

                if let Some(re) = &re {
                    for cap in re.captures_iter(content) {
                        let var_name = cap.get(1).or(cap.get(2)).map(|m| m.as_str()).unwrap_or("");
                        if !var_name.is_empty() {
                            env_vars.entry(var_name.to_string()).or_default().push((
                                kind.to_string(),
                                file.to_string(),
                                line_num,
                            ));
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::McpServer;
    use serde_json::json;
    use std::collections::HashMap;

    fn make_server() -> McpServer {
        let cozo = crate::cozo_store::CozoStore::new_in_memory().unwrap();
        let store = crate::backend::Store::Cozo(cozo);
        McpServer::new(store, std::env::temp_dir())
    }

    // ── tool_schema ───────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_schema_smoke() {
        let s = make_server();
        let out = s.tool_schema(&json!({})).await.unwrap();
        assert!(
            out.contains("SCHEMA") || out.contains("schema") || out.contains("No"),
            "{}",
            out
        );
    }

    // ── tool_route ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_route_smoke() {
        let s = make_server();
        let out = s.tool_route(&json!({})).await.unwrap();
        assert!(
            out.contains("ROUTE") || out.contains("route") || out.contains("No"),
            "{}",
            out
        );
    }

    // GANGLIA_TEST_REPORT §5b: FastAPI/Flask routes were unsupported.
    // tokio::test (not plain #[test]) because make_server() → McpServer::new()
    // can tokio::spawn a license revalidation, which panics without a runtime.
    #[tokio::test]
    async fn parse_python_routes_fastapi_and_flask() {
        let s = make_server();
        let grep = "\
app/api.py:10:@app.get(\"/items/{id}\")\n\
app/api.py:20:@router.post(\"/users\")\n\
app/views.py:5:@app.route(\"/login\", methods=[\"GET\", \"POST\"])\n\
app/views.py:8:@bp.route(\"/health\")\n";
        let mut routes = Vec::new();
        s.parse_python_routes(grep, &mut routes);
        let has = |m: &str, p: &str| routes.iter().any(|(mm, pp, _, _, _)| mm == m && pp == p);
        assert!(has("GET", "/items/{id}"), "fastapi get: {routes:?}");
        assert!(has("POST", "/users"), "router post");
        assert!(
            has("GET", "/login") && has("POST", "/login"),
            "flask methods="
        );
        assert!(has("GET", "/health"), "flask default GET");
    }

    #[tokio::test]
    async fn parse_django_urls_path_repath_url() {
        let s = make_server();
        let grep = "\
app/urls.py:5:    path(\"users/\", views.user_list),\n\
app/urls.py:6:    path(\"users/<int:pk>/\", UserDetail.as_view(), name=\"detail\"),\n\
app/urls.py:7:    re_path(r\"^archive/$\", views.archive),\n";
        let mut routes = Vec::new();
        s.parse_django_urls(grep, &mut routes);
        let has = |p: &str, v: &str| {
            routes
                .iter()
                .any(|(m, pp, vv, _, _)| m == "ANY" && pp == p && vv == v)
        };
        assert!(has("/users/", "views.user_list"), "{routes:?}");
        assert!(has("/users/<int:pk>/", "UserDetail"), "{routes:?}");
        assert!(has("/archive/", "views.archive"), "re_path: {routes:?}");
    }

    // GANGLIA_TEST_REPORT §5b: SQLAlchemy / Django schemas were unsupported.
    #[tokio::test]
    async fn parse_python_schema_sqlalchemy_and_django() {
        let s = make_server();
        // Built via join so the Python indentation is preserved (a `\`-
        // continuation string literal would strip the leading spaces).
        let src = [
            "class User(Base):",
            "    __tablename__ = \"users\"",
            "    id = Column(Integer, primary_key=True)",
            "    email = mapped_column(String)",
            "    name: Mapped[str]",
            "",
            "class Post(models.Model):",
            "    title = models.CharField(max_length=200)",
            "    body = models.TextField()",
            "",
            "class NotAModel:",
            "    x = 1",
        ]
        .join("\n");
        let mut tables = Vec::new();
        s.parse_python_schema(&src, "models.py", &mut tables);
        let user = tables.iter().find(|(n, _, _, _)| n == "users");
        assert!(
            user.is_some(),
            "sqlalchemy table via __tablename__: {tables:?}"
        );
        let (_, _, orm, cols) = user.unwrap();
        assert_eq!(orm, "sqlalchemy");
        assert!(cols.iter().any(|c| c.starts_with("id")));
        assert!(cols.iter().any(|c| c.starts_with("email")));
        assert!(cols.iter().any(|c| c.starts_with("name")));

        let post = tables
            .iter()
            .find(|(n, _, o, _)| n == "Post" && o == "django");
        assert!(post.is_some(), "django model: {tables:?}");
        assert!(post.unwrap().3.iter().any(|c| c.contains("CharField")));

        // Plain class without ORM markers must not be treated as a table.
        assert!(!tables.iter().any(|(n, _, _, _)| n == "NotAModel"));
    }

    // ── tool_env ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn tool_env_smoke() {
        let s = make_server();
        let out = s.tool_env(&json!({})).await.unwrap();
        assert!(
            out.contains("ENV") || out.contains("env") || out.contains("No") || !out.is_empty(),
            "{}",
            out
        );
    }

    // ── parse_drizzle_schema ──────────────────────────────────────────────────

    #[tokio::test]
    async fn drizzle_finds_table_name() {
        let s = make_server();
        let src = r#"export const users = pgTable('users', { id: serial("id") });"#;
        let mut tables = Vec::new();
        s.parse_drizzle_schema(src, "schema.ts", &mut tables);
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].0, "users");
    }

    #[tokio::test]
    async fn drizzle_finds_mysql_table() {
        let s = make_server();
        let src = r#"export const posts = mysqlTable('posts', { id: integer("id") });"#;
        let mut tables = Vec::new();
        s.parse_drizzle_schema(src, "schema.ts", &mut tables);
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].2, "drizzle");
    }

    #[tokio::test]
    async fn drizzle_extracts_columns() {
        let s = make_server();
        let src = "export const users = pgTable('users', {\n  name: varchar(\"name\"),\n  age: integer(\"age\"),\n});";
        let mut tables = Vec::new();
        s.parse_drizzle_schema(src, "schema.ts", &mut tables);
        assert!(!tables.is_empty());
        let cols = &tables[0].3;
        assert!(cols.iter().any(|c| c.contains("name")));
        assert!(cols.iter().any(|c| c.contains("age")));
    }

    #[tokio::test]
    async fn drizzle_empty_content_gives_no_tables() {
        let s = make_server();
        let mut tables = Vec::new();
        s.parse_drizzle_schema("", "schema.ts", &mut tables);
        assert!(tables.is_empty());
    }

    // ── parse_prisma_schema ───────────────────────────────────────────────────

    #[tokio::test]
    async fn prisma_finds_model() {
        let s = make_server();
        let src = "model User {\n  id   Int    @id\n  name String\n}";
        let mut tables = Vec::new();
        s.parse_prisma_schema(src, "schema.prisma", &mut tables);
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].0, "User");
        assert_eq!(tables[0].2, "prisma");
    }

    #[tokio::test]
    async fn prisma_extracts_field_names() {
        let s = make_server();
        let src = "model Post {\n  id    Int    @id\n  title String\n  body  String\n}";
        let mut tables = Vec::new();
        s.parse_prisma_schema(src, "schema.prisma", &mut tables);
        let cols = &tables[0].3;
        assert!(cols.iter().any(|c| c.contains("title")));
        assert!(cols.iter().any(|c| c.contains("body")));
    }

    #[tokio::test]
    async fn prisma_skips_directives() {
        let s = make_server();
        let src = "model User {\n  id Int @id\n  @@unique([email])\n}";
        let mut tables = Vec::new();
        s.parse_prisma_schema(src, "schema.prisma", &mut tables);
        // @@unique line should not become a field
        let cols = &tables[0].3;
        assert!(!cols.iter().any(|c| c.starts_with("@@")));
    }

    // ── parse_express_routes ──────────────────────────────────────────────────

    #[tokio::test]
    async fn express_parses_get_route() {
        let s = make_server();
        let grep_out = "routes/api.ts:10:  router.get('/users', listUsers)";
        let mut routes = Vec::new();
        s.parse_express_routes(grep_out, &mut routes);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].0, "GET");
        assert_eq!(routes[0].1, "/users");
        assert_eq!(routes[0].2, "router");
    }

    #[tokio::test]
    async fn express_parses_post_route() {
        let s = make_server();
        let grep_out = "src/app.ts:5:app.post('/login', authHandler)";
        let mut routes = Vec::new();
        s.parse_express_routes(grep_out, &mut routes);
        assert_eq!(routes[0].0, "POST");
        assert_eq!(routes[0].1, "/login");
    }

    #[tokio::test]
    async fn express_skips_map_and_set_identifiers() {
        let s = make_server();
        let grep_out = "src/a.ts:1:Map.get('/key', fn)";
        let mut routes = Vec::new();
        s.parse_express_routes(grep_out, &mut routes);
        assert!(routes.is_empty());
    }

    #[tokio::test]
    async fn express_empty_input_gives_no_routes() {
        let s = make_server();
        let mut routes = Vec::new();
        s.parse_express_routes("", &mut routes);
        assert!(routes.is_empty());
    }

    #[tokio::test]
    async fn express_strips_query_string_from_path() {
        // A route literal carrying a query string (e.g. the admin sign-in
        // helper `POST /auth/signin?origin=admin`) must index by path only,
        // otherwise route_trace can never match `/auth/signin`.
        let s = make_server();
        let grep_out = "src/rest/authQuery.ts:7:api.post('/auth/signin?origin=admin', signin)";
        let mut routes = Vec::new();
        s.parse_express_routes(grep_out, &mut routes);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].1, "/auth/signin");
    }

    // ── parse_nestjs_routes ───────────────────────────────────────────────────

    #[tokio::test]
    async fn nestjs_parses_get_decorator() {
        let s = make_server();
        let src = "@Controller('api')\nclass C {\n  @Get('users')\n  async getUsers() {}\n}";
        let mut routes = Vec::new();
        s.parse_nestjs_routes(src, "c.controller.ts", &mut routes);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].0, "GET");
        assert!(routes[0].1.contains("users"));
    }

    #[tokio::test]
    async fn nestjs_empty_gives_no_routes() {
        let s = make_server();
        let mut routes = Vec::new();
        s.parse_nestjs_routes("", "c.controller.ts", &mut routes);
        assert!(routes.is_empty());
    }

    #[tokio::test]
    async fn nestjs_strips_query_string_from_decorator_path() {
        let s = make_server();
        let src = "@Controller('auth')\nclass C {\n  @Post('signin?origin=admin')\n  async signin() {}\n}";
        let mut routes = Vec::new();
        s.parse_nestjs_routes(src, "auth.controller.ts", &mut routes);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].0, "POST");
        assert_eq!(routes[0].1, "/auth/signin");
    }

    // ── parse_env_reads ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn env_reads_dot_notation() {
        let s = make_server();
        let grep_out = "src/db.ts:5: const key = process.env.DATABASE_URL;";
        let mut vars: HashMap<String, Vec<(String, String, u32)>> = HashMap::new();
        s.parse_env_reads(grep_out, &mut vars, "read");
        assert!(vars.contains_key("DATABASE_URL"));
    }

    #[tokio::test]
    async fn env_reads_bracket_notation() {
        let s = make_server();
        let grep_out = r#"src/cfg.ts:3: process.env["API_KEY"]"#;
        let mut vars: HashMap<String, Vec<(String, String, u32)>> = HashMap::new();
        s.parse_env_reads(grep_out, &mut vars, "read");
        assert!(vars.contains_key("API_KEY"));
    }

    #[tokio::test]
    async fn env_reads_stores_file_and_line() {
        let s = make_server();
        let grep_out = "src/cfg.ts:42: process.env.SECRET";
        let mut vars: HashMap<String, Vec<(String, String, u32)>> = HashMap::new();
        s.parse_env_reads(grep_out, &mut vars, "read");
        let entry = &vars["SECRET"][0];
        assert_eq!(entry.1, "src/cfg.ts");
        assert_eq!(entry.2, 42);
    }

    #[tokio::test]
    async fn env_reads_empty_input_gives_empty_map() {
        let s = make_server();
        let mut vars: HashMap<String, Vec<(String, String, u32)>> = HashMap::new();
        s.parse_env_reads("", &mut vars, "read");
        assert!(vars.is_empty());
    }
}

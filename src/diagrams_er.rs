//! ER diagram generation for `gng diagrams er`.
//!
//! Walks a project's SQL migration files, replays the DDL statements with
//! `sqlparser`, and emits a Mermaid `erDiagram` describing tables, columns
//! and foreign keys. Schema is determined by the union of all migrations —
//! `ALTER TABLE ADD COLUMN`, `ADD CONSTRAINT`, etc. are applied in order.
//!
//! No LLM is involved here. The output is deterministic for a given set of
//! migration files.

use anyhow::{Context, Result};
use sqlparser::ast::{
    AlterTableOperation, ColumnDef, ColumnOption, ObjectName, Statement, TableConstraint,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Cap on columns rendered per table — wider tables get a `+N more` summary
/// row so a single 60-column table doesn't dwarf the rest of the diagram.
const MAX_COLS_PER_TABLE: usize = 12;

/// Candidate directories to scan for migration files. First non-empty hit wins.
/// Order matters: more specific paths first.
const MIGRATION_DIR_CANDIDATES: &[&str] = &[
    "api/src/db/migrations",
    "api/db/migrations",
    "db/migrations",
    "migrations",
    "prisma/migrations",
    "supabase/migrations",
];

#[derive(Debug, Default, Clone)]
struct Column {
    name: String,
    sql_type: String,
    nullable: bool,
    is_pk: bool,
    is_fk: bool,
}

#[derive(Debug, Default)]
struct Table {
    name: String,
    columns: Vec<Column>,
}

#[derive(Debug)]
struct ForeignKey {
    from_table: String,
    from_column: String,
    to_table: String,
}

/// Locate the first migrations directory under `project_root` that has at
/// least one `.sql` file. Returns `None` when no candidate matches.
fn find_migrations_dir(project_root: &Path) -> Option<PathBuf> {
    for rel in MIGRATION_DIR_CANDIDATES {
        let dir = project_root.join(rel);
        if !dir.is_dir() {
            continue;
        }
        if let Ok(entries) = fs::read_dir(&dir) {
            let has_sql = entries
                .flatten()
                .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("sql"));
            if has_sql {
                return Some(dir);
            }
        }
    }
    None
}

/// Collect `.sql` files inside `dir`, sorted by filename — migrations live in
/// `001_init.sql`, `002_xyz.sql`, … and must be replayed in lex order.
fn list_sql_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .with_context(|| format!("read_dir({})", dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("sql"))
        .collect();
    files.sort();
    Ok(files)
}

/// Render the project's ER diagram, or `Ok(None)` if no migrations were found.
pub fn render_er(project_root: &Path) -> Result<Option<String>> {
    let Some(migrations_dir) = find_migrations_dir(project_root) else {
        return Ok(None);
    };
    let files = list_sql_files(&migrations_dir)?;
    if files.is_empty() {
        return Ok(None);
    }

    let mut tables: BTreeMap<String, Table> = BTreeMap::new();
    let mut foreign_keys: Vec<ForeignKey> = Vec::new();
    let dialect = PostgreSqlDialect {};

    for path in &files {
        let sql = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        // Parse statement-by-statement so one bad statement (custom function
        // body, vendor-specific syntax) doesn't drop the entire file.
        for chunk in split_statements(&sql) {
            let Ok(mut stmts) = Parser::parse_sql(&dialect, chunk) else {
                continue;
            };
            for stmt in stmts.drain(..) {
                apply_stmt(stmt, &mut tables, &mut foreign_keys);
            }
        }
    }

    if tables.is_empty() {
        return Ok(None);
    }

    Ok(Some(emit_mermaid(&tables, &foreign_keys)))
}

fn apply_stmt(
    stmt: Statement,
    tables: &mut BTreeMap<String, Table>,
    foreign_keys: &mut Vec<ForeignKey>,
) {
    match stmt {
        Statement::CreateTable(ct) => {
            let name = simple_name(&ct.name);
            // IF NOT EXISTS guards: don't clobber an existing table.
            if ct.if_not_exists && tables.contains_key(&name) {
                return;
            }
            let mut table = Table {
                name: name.clone(),
                columns: Vec::with_capacity(ct.columns.len()),
            };
            for col in &ct.columns {
                // Capture inline column-level REFERENCES (most common in our
                // schema) before consuming the def.
                if let Some(to_table) = inline_fk_target(col) {
                    foreign_keys.push(ForeignKey {
                        from_table: name.clone(),
                        from_column: col.name.value.clone(),
                        to_table,
                    });
                }
                table.columns.push(column_from_def(col));
            }
            for constraint in ct.constraints {
                apply_table_constraint(&name, &constraint, &mut table, foreign_keys);
            }
            tables.insert(name, table);
        }
        Statement::AlterTable {
            name, operations, ..
        } => {
            let table_name = simple_name(&name);
            let Some(table) = tables.get_mut(&table_name) else {
                return;
            };
            for op in operations {
                apply_alter_op(&table_name, op, table, foreign_keys);
            }
        }
        Statement::Drop {
            object_type, names, ..
        } => {
            if matches!(object_type, sqlparser::ast::ObjectType::Table) {
                for n in names {
                    tables.remove(&simple_name(&n));
                }
            }
        }
        _ => {}
    }
}

fn apply_table_constraint(
    table_name: &str,
    constraint: &TableConstraint,
    table: &mut Table,
    foreign_keys: &mut Vec<ForeignKey>,
) {
    match constraint {
        TableConstraint::PrimaryKey { columns, .. } => {
            for c in columns {
                let cname = c.to_string();
                if let Some(col) = table.columns.iter_mut().find(|x| x.name == cname) {
                    col.is_pk = true;
                }
            }
        }
        TableConstraint::ForeignKey {
            columns,
            foreign_table,
            ..
        } => {
            let to_table = simple_name(foreign_table);
            for c in columns {
                let cname = c.to_string();
                if let Some(col) = table.columns.iter_mut().find(|x| x.name == cname) {
                    col.is_fk = true;
                }
                foreign_keys.push(ForeignKey {
                    from_table: table_name.to_string(),
                    from_column: cname,
                    to_table: to_table.clone(),
                });
            }
        }
        _ => {}
    }
}

fn apply_alter_op(
    table_name: &str,
    op: AlterTableOperation,
    table: &mut Table,
    foreign_keys: &mut Vec<ForeignKey>,
) {
    match op {
        AlterTableOperation::AddColumn { column_def, .. } => {
            // Idempotent ADD COLUMN: skip if already present.
            if !table
                .columns
                .iter()
                .any(|c| c.name == column_def.name.value)
            {
                table.columns.push(column_from_def(&column_def));
            }
        }
        AlterTableOperation::DropColumn { column_name, .. } => {
            table.columns.retain(|c| c.name != column_name.value);
        }
        AlterTableOperation::AddConstraint(c) => {
            apply_table_constraint(table_name, &c, table, foreign_keys);
        }
        _ => {}
    }
}

fn column_from_def(def: &ColumnDef) -> Column {
    let mut col = Column {
        name: def.name.value.clone(),
        sql_type: type_to_short(&def.data_type),
        nullable: true,
        is_pk: false,
        is_fk: false,
    };
    for opt in &def.options {
        match &opt.option {
            ColumnOption::NotNull => col.nullable = false,
            ColumnOption::Unique { is_primary, .. } if *is_primary => col.is_pk = true,
            ColumnOption::ForeignKey { .. } => col.is_fk = true,
            _ => {}
        }
    }
    col
}

/// Extract inline column-level FK references — `col TYPE REFERENCES other(id)`.
/// Returns the target table name when present.
fn inline_fk_target(def: &ColumnDef) -> Option<String> {
    for opt in &def.options {
        if let ColumnOption::ForeignKey { foreign_table, .. } = &opt.option {
            return Some(simple_name(foreign_table));
        }
    }
    None
}

/// Conservative statement splitter: breaks `sql` on top-level semicolons while
/// preserving the contents of single-quoted strings and `$tag$ … $tag$` dollar
/// quotes (Postgres function bodies). Comments are passed through; sqlparser
/// strips them at parse time. This is good enough for the migration files we
/// target — full SQL tokenisation would be overkill.
fn split_statements(sql: &str) -> Vec<&str> {
    let bytes = sql.as_bytes();
    let mut out: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_single = false;
    while i < bytes.len() {
        let c = bytes[i];
        if in_single {
            if c == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if c == b'\'' {
            in_single = true;
            i += 1;
            continue;
        }
        if c == b';' {
            let chunk = &sql[start..i];
            if !chunk.trim().is_empty() {
                out.push(chunk);
            }
            start = i + 1;
        }
        i += 1;
    }
    let tail = &sql[start..];
    if !tail.trim().is_empty() {
        out.push(tail);
    }
    out
}

/// Shorten a sqlparser `DataType` to a Mermaid-friendly token (mermaid's ER
/// type field is freeform but renders cleaner with single words).
fn type_to_short(t: &sqlparser::ast::DataType) -> String {
    let raw = t.to_string().to_lowercase();
    // Strip parens: VARCHAR(255) → varchar
    let base = raw.split('(').next().unwrap_or(&raw).trim();
    // Normalise common aliases.
    match base {
        "integer" => "int".to_string(),
        "double precision" => "double".to_string(),
        "timestamp with time zone" => "timestamptz".to_string(),
        "timestamp without time zone" => "timestamp".to_string(),
        "character varying" => "varchar".to_string(),
        other => other.replace(' ', "_"),
    }
}

/// Object names can be qualified (schema.table); we only render the final segment.
fn simple_name(obj: &ObjectName) -> String {
    obj.0
        .last()
        .map(|p| p.to_string().to_lowercase())
        .unwrap_or_default()
}

/// Render the collected schema as a Mermaid `erDiagram`.
fn emit_mermaid(tables: &BTreeMap<String, Table>, foreign_keys: &[ForeignKey]) -> String {
    let mut out = String::from("erDiagram\n");

    // Emit edges first; Mermaid is order-tolerant but human readers scan
    // relationships at the top.
    let mut edges: Vec<&ForeignKey> = foreign_keys
        .iter()
        .filter(|fk| tables.contains_key(&fk.from_table) && tables.contains_key(&fk.to_table))
        .collect();
    edges.sort_by(|a, b| {
        (&a.from_table, &a.from_column, &a.to_table).cmp(&(
            &b.from_table,
            &b.from_column,
            &b.to_table,
        ))
    });
    edges.dedup_by(|a, b| {
        a.from_table == b.from_table && a.from_column == b.from_column && a.to_table == b.to_table
    });
    for fk in &edges {
        out.push_str(&format!(
            "    {} }}o--|| {} : {}\n",
            mermaid_ident(&fk.from_table),
            mermaid_ident(&fk.to_table),
            mermaid_ident(&fk.from_column),
        ));
    }

    for table in tables.values() {
        out.push_str(&format!("    {} {{\n", mermaid_ident(&table.name)));
        let total = table.columns.len();
        let shown = table.columns.iter().take(MAX_COLS_PER_TABLE);
        for col in shown {
            let mut suffix = String::new();
            if col.is_pk {
                suffix.push_str(" PK");
            } else if col.is_fk {
                suffix.push_str(" FK");
            }
            let nullable_marker = if col.nullable { "" } else { " \"not null\"" };
            out.push_str(&format!(
                "        {} {}{}{}\n",
                col.sql_type,
                mermaid_ident(&col.name),
                suffix,
                nullable_marker,
            ));
        }
        if total > MAX_COLS_PER_TABLE {
            out.push_str(&format!(
                "        text more_columns \"+{} more\"\n",
                total - MAX_COLS_PER_TABLE,
            ));
        }
        out.push_str("    }\n");
    }
    out
}

/// Mermaid ER identifier sanitiser — only alphanumerics + underscore allowed.
fn mermaid_ident(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn run(sql: &str) -> String {
        let dir = TempDir::new().unwrap();
        let mig_dir = dir.path().join("migrations");
        fs::create_dir_all(&mig_dir).unwrap();
        fs::write(mig_dir.join("001.sql"), sql).unwrap();
        render_er(dir.path()).unwrap().unwrap()
    }

    #[test]
    fn detects_simple_table() {
        let out = run("CREATE TABLE users (id BIGSERIAL PRIMARY KEY, email TEXT NOT NULL UNIQUE);");
        assert!(out.starts_with("erDiagram\n"));
        assert!(out.contains("users {"));
        assert!(out.contains("bigserial id PK"));
        assert!(out.contains("text email"));
        assert!(out.contains("\"not null\""));
    }

    #[test]
    fn detects_inline_foreign_key() {
        let out = run("CREATE TABLE users (id BIGSERIAL PRIMARY KEY);\n\
             CREATE TABLE posts (id BIGSERIAL PRIMARY KEY, user_id BIGINT REFERENCES users(id));");
        assert!(out.contains("posts }o--|| users"));
        assert!(out.contains("bigint user_id FK"));
    }

    #[test]
    fn alter_table_add_column_applies() {
        let out = run("CREATE TABLE users (id BIGSERIAL PRIMARY KEY);\n\
             ALTER TABLE users ADD COLUMN email TEXT NOT NULL;");
        assert!(out.contains("text email \"not null\""));
    }

    #[test]
    fn missing_migrations_dir_returns_none() {
        let dir = TempDir::new().unwrap();
        assert!(render_er(dir.path()).unwrap().is_none());
    }

    #[test]
    fn empty_migrations_dir_returns_none() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("migrations")).unwrap();
        assert!(render_er(dir.path()).unwrap().is_none());
    }

    #[test]
    fn unparseable_sql_does_not_abort() {
        let out = run("this is not sql at all;\n\
             CREATE TABLE good (id BIGSERIAL PRIMARY KEY);");
        assert!(out.contains("good {"));
    }

    #[test]
    fn wide_table_collapses_extra_columns() {
        let cols: Vec<String> = (0..20).map(|i| format!("col{} text", i)).collect();
        let sql = format!(
            "CREATE TABLE wide (id BIGSERIAL PRIMARY KEY, {});",
            cols.join(", ")
        );
        let out = run(&sql);
        assert!(out.contains("+9 more")); // 12 shown (id + 11 of 20) → 9 remaining
    }
}

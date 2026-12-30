//! True Builder with a terminal method named `finish` (not `build`).

#[derive(Debug, Clone)]
pub struct SqlQuery {
    pub sql: String,
    pub params: Vec<String>,
}

pub struct SqlQueryBuilder {
    table: String,
    columns: Vec<String>,
    wheres: Vec<String>,
    params: Vec<String>,
    limit: Option<u64>,
}

impl SqlQueryBuilder {
    pub fn from(table: impl Into<String>) -> Self {
        SqlQueryBuilder {
            table: table.into(),
            columns: Vec::new(),
            wheres: Vec::new(),
            params: Vec::new(),
            limit: None,
        }
    }

    pub fn select(mut self, column: impl Into<String>) -> Self {
        self.columns.push(column.into());
        self
    }

    pub fn where_eq(mut self, column: &str, value: impl Into<String>) -> Self {
        self.wheres.push(format!("{} = ?", column));
        self.params.push(value.into());
        self
    }

    pub fn limit(mut self, n: u64) -> Self {
        self.limit = Some(n);
        self
    }

    /// Terminal method producing the distinct `SqlQuery` product.
    pub fn finish(self) -> SqlQuery {
        let cols = if self.columns.is_empty() {
            "*".to_string()
        } else {
            self.columns.join(", ")
        };
        let mut sql = format!("SELECT {} FROM {}", cols, self.table);
        if !self.wheres.is_empty() {
            sql.push_str(&format!(" WHERE {}", self.wheres.join(" AND ")));
        }
        if let Some(n) = self.limit {
            sql.push_str(&format!(" LIMIT {}", n));
        }
        SqlQuery {
            sql,
            params: self.params,
        }
    }
}

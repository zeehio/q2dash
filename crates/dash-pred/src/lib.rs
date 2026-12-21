//! Typed predicate IR shared by the reactive graph, the planner and the
//! runtime.
//!
//! Selection values are compiled into [`Predicate`]s here, then rendered to a
//! dialect-specific SQL string. The same IR is intended to be evaluated
//! locally (cache/browser) later, so server and client cannot drift in
//! semantics.

use serde::{Deserialize, Serialize};

/// A typed literal value. Parameters and selection values arrive as JSON from
/// the UI/frontmatter and are converted to SQL only through this type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Literal {
    Null,
    Bool(bool),
    Integer(i64),
    Float(f64),
    String(String),
}

impl Literal {
    pub fn from_json(value: &serde_json::Value) -> Result<Self, PredError> {
        match value {
            serde_json::Value::Null => Ok(Literal::Null),
            serde_json::Value::Bool(b) => Ok(Literal::Bool(*b)),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Ok(Literal::Integer(i))
                } else if let Some(f) = n.as_f64() {
                    Ok(Literal::Float(f))
                } else {
                    Err(PredError::UnsupportedJson(value.clone()))
                }
            }
            serde_json::Value::String(s) => {
                if s.contains('\0') {
                    Err(PredError::NulByte)
                } else {
                    Ok(Literal::String(s.clone()))
                }
            }
            other => Err(PredError::UnsupportedJson(other.clone())),
        }
    }

    pub fn to_sql(&self, dialect: Dialect) -> String {
        match self {
            Literal::Null => "NULL".to_string(),
            Literal::Bool(true) => "TRUE".to_string(),
            Literal::Bool(false) => "FALSE".to_string(),
            Literal::Integer(i) => i.to_string(),
            Literal::Float(f) => {
                if f.is_finite() {
                    format!("{f}")
                } else {
                    // SQL has no NaN/Inf literals; render as NULL rather than
                    // emitting invalid SQL.
                    "NULL".to_string()
                }
            }
            Literal::String(s) => dialect.string_literal(s),
        }
    }
}

/// Render a JSON parameter value as SQL. Scalars become a single literal;
/// arrays become a parenthesised tuple (e.g. `('North', 'South')`) so a
/// template can write `WHERE region IN {{params.regions}}`. An empty array
/// becomes `(NULL)` (matches no rows under `IN`).
pub fn render_json_param(value: &serde_json::Value, dialect: Dialect) -> Result<String, PredError> {
    match value {
        serde_json::Value::Array(items) => {
            if items.is_empty() {
                return Ok("(NULL)".to_string());
            }
            let mut literals = Vec::with_capacity(items.len());
            for item in items {
                if item.is_array() || item.is_object() {
                    return Err(PredError::UnsupportedJson(item.clone()));
                }
                literals.push(Literal::from_json(item)?.to_sql(dialect));
            }
            Ok(format!("({})", literals.join(", ")))
        }
        serde_json::Value::Object(_) => Err(PredError::UnsupportedJson(value.clone())),
        other => Ok(Literal::from_json(other)?.to_sql(dialect)),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PredError {
    #[error("unsupported JSON value in SQL predicate: {0}")]
    UnsupportedJson(serde_json::Value),
    #[error("string literal contains a NUL byte and cannot be rendered safely")]
    NulByte,
    #[error("a parameter cannot be rendered as a single SQL literal: {0}")]
    NonScalarParam(String),
    #[error("selection has columns {columns:?} but a row has {row_len} values")]
    RelationArity { columns: usize, row_len: usize },
}

/// SQL dialects we currently render for. Later this can be replaced by
/// ggsql's dialect layer; keeping the enum here makes `dash-pred` usable
/// without pulling in the whole ggsql stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Ansi,
    Sqlite,
    DuckDb,
    /// Databricks / Spark SQL: backtick identifiers, backslash string escapes.
    Databricks,
    MySql,
    BigQuery,
    ClickHouse,
    /// Double-quoted identifiers but backslash string escapes.
    Snowflake,
    Redshift,
    /// Bracketed identifiers, doubled single-quote escapes.
    MsSql,
}

impl Dialect {
    /// Whether the backend treats a backslash inside a string literal as an
    /// escape character (following ggsql's dialect definitions).
    pub fn uses_backslash_escapes(self) -> bool {
        matches!(
            self,
            Dialect::Databricks
                | Dialect::MySql
                | Dialect::BigQuery
                | Dialect::ClickHouse
                | Dialect::Snowflake
                | Dialect::Redshift
        )
    }

    pub fn quote_ident(self, ident: &str) -> String {
        match self {
            Dialect::Databricks | Dialect::MySql | Dialect::BigQuery | Dialect::ClickHouse => {
                format!("`{}`", ident.replace('`', "``"))
            }
            Dialect::MsSql => format!("[{}]", ident.replace(']', "]]")),
            Dialect::Ansi
            | Dialect::Sqlite
            | Dialect::DuckDb
            | Dialect::Snowflake
            | Dialect::Redshift => format!("\"{}\"", ident.replace('"', "\"\"")),
        }
    }

    /// Render a string literal using the backend's escaping rules.
    pub fn string_literal(self, value: &str) -> String {
        if self.uses_backslash_escapes() {
            format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
        } else {
            format!("'{}'", value.replace('\'', "''"))
        }
    }

    pub fn boolean_literal(self, value: bool) -> String {
        if value {
            "TRUE".to_string()
        } else {
            "FALSE".to_string()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CompareOp {
    fn as_sql(self) -> &'static str {
        match self {
            CompareOp::Eq => "=",
            CompareOp::Ne => "<>",
            CompareOp::Lt => "<",
            CompareOp::Le => "<=",
            CompareOp::Gt => ">",
            CompareOp::Ge => ">=",
        }
    }
}

/// Predicate IR. `expr` fields are already-resolved SQL expressions (a column
/// or a semantic dimension expression), never untrusted UI input.
#[derive(Debug, Clone, PartialEq)]
pub enum Predicate {
    True,
    False,
    Compare {
        expr: String,
        op: CompareOp,
        value: Literal,
    },
    In {
        expr: String,
        values: Vec<Literal>,
        negated: bool,
    },
    InTuples {
        exprs: Vec<String>,
        rows: Vec<Vec<Literal>>,
        negated: bool,
    },
    Between {
        expr: String,
        low: Literal,
        high: Literal,
        negated: bool,
    },
    IsNull {
        expr: String,
        negated: bool,
    },
    And(Vec<Predicate>),
    Or(Vec<Predicate>),
    Not(Box<Predicate>),
}

impl Predicate {
    pub fn compare(expr: impl Into<String>, op: CompareOp, value: Literal) -> Self {
        Predicate::Compare {
            expr: expr.into(),
            op,
            value,
        }
    }

    pub fn eq(expr: impl Into<String>, value: Literal) -> Self {
        Self::compare(expr, CompareOp::Eq, value)
    }

    pub fn in_list(expr: impl Into<String>, values: Vec<Literal>) -> Self {
        Predicate::In {
            expr: expr.into(),
            values,
            negated: false,
        }
    }

    /// Combine predicates with AND; empty input is `TRUE`.
    pub fn all(predicates: impl IntoIterator<Item = Predicate>) -> Self {
        let mut predicates: Vec<Predicate> = predicates.into_iter().collect();
        predicates.retain(|p| !matches!(p, Predicate::True));
        if predicates.iter().any(|p| matches!(p, Predicate::False)) {
            return Predicate::False;
        }
        match predicates.len() {
            0 => Predicate::True,
            1 => predicates.pop().unwrap(),
            _ => Predicate::And(predicates),
        }
    }

    /// Combine predicates with OR; empty input is `FALSE`.
    pub fn any(predicates: impl IntoIterator<Item = Predicate>) -> Self {
        let mut predicates: Vec<Predicate> = predicates.into_iter().collect();
        predicates.retain(|p| !matches!(p, Predicate::False));
        if predicates.iter().any(|p| matches!(p, Predicate::True)) {
            return Predicate::True;
        }
        match predicates.len() {
            0 => Predicate::False,
            1 => predicates.pop().unwrap(),
            _ => Predicate::Or(predicates),
        }
    }

    pub fn render_sql(&self, dialect: Dialect) -> String {
        match self {
            Predicate::True => "TRUE".to_string(),
            Predicate::False => "FALSE".to_string(),
            Predicate::Compare { expr, op, value } => {
                format!("({expr} {} {})", op.as_sql(), value.to_sql(dialect))
            }
            Predicate::In {
                expr,
                values,
                negated,
            } => {
                if values.is_empty() {
                    return if *negated { "TRUE" } else { "FALSE" }.to_string();
                }
                let list = values
                    .iter()
                    .map(|v| v.to_sql(dialect))
                    .collect::<Vec<_>>()
                    .join(", ");
                let not = if *negated { "NOT " } else { "" };
                format!("({expr} {not}IN ({list}))")
            }
            Predicate::InTuples {
                exprs,
                rows,
                negated,
            } => {
                if rows.is_empty() {
                    return if *negated { "TRUE" } else { "FALSE" }.to_string();
                }
                let cols = exprs.join(", ");
                let tuples = rows
                    .iter()
                    .map(|row| {
                        let vals = row
                            .iter()
                            .map(|v| v.to_sql(dialect))
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!("({vals})")
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let not = if *negated { "NOT " } else { "" };
                format!("(({cols}) {not}IN ({tuples}))")
            }
            Predicate::Between {
                expr,
                low,
                high,
                negated,
            } => {
                let not = if *negated { "NOT " } else { "" };
                format!(
                    "({expr} {not}BETWEEN {} AND {})",
                    low.to_sql(dialect),
                    high.to_sql(dialect)
                )
            }
            Predicate::IsNull { expr, negated } => {
                let not = if *negated { "NOT " } else { "" };
                format!("({expr} IS {not}NULL)")
            }
            Predicate::And(items) => {
                if items.is_empty() {
                    return "TRUE".to_string();
                }
                let inner = items
                    .iter()
                    .map(|p| p.render_sql(dialect))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                format!("({inner})")
            }
            Predicate::Or(items) => {
                if items.is_empty() {
                    return "FALSE".to_string();
                }
                let inner = items
                    .iter()
                    .map(|p| p.render_sql(dialect))
                    .collect::<Vec<_>>()
                    .join(" OR ");
                format!("({inner})")
            }
            Predicate::Not(inner) => format!("(NOT {})", inner.render_sql(dialect)),
        }
    }
}

/// A typed relation (set of tuples) produced by a selection.
#[derive(Debug, Clone, PartialEq)]
pub struct Relation {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Literal>>,
}

impl Relation {
    pub fn new(columns: Vec<String>, rows: Vec<Vec<Literal>>) -> Result<Self, PredError> {
        for row in &rows {
            if row.len() != columns.len() {
                return Err(PredError::RelationArity {
                    columns: columns.len(),
                    row_len: row.len(),
                });
            }
        }
        Ok(Self { columns, rows })
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// Value of a selection in the reactive graph.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum SelectionValue {
    /// No selection: the predicate is the identity (no filter).
    #[default]
    None,
    /// Discrete selection: a relation over dimensions (click / row_click).
    Tuples(Relation),
    /// Range selection produced by a brush on one dimension.
    Range {
        dimension: String,
        min: Option<Literal>,
        max: Option<Literal>,
    },
}

impl SelectionValue {
    /// Compile the selection to a predicate over resolved SQL expressions.
    ///
    /// `resolve` maps a dimension name to its SQL expression. An empty
    /// selection returns `None` (identity), never `FALSE`.
    pub fn to_predicate(
        &self,
        resolve: &dyn Fn(&str) -> String,
    ) -> Result<Option<Predicate>, PredError> {
        match self {
            SelectionValue::None => Ok(None),
            SelectionValue::Tuples(relation) => {
                if relation.rows.is_empty() {
                    return Ok(None);
                }
                match relation.columns.as_slice() {
                    [] => Ok(None),
                    [column] => {
                        let values = relation
                            .rows
                            .iter()
                            .map(|row| row[0].clone())
                            .collect::<Vec<_>>();
                        Ok(Some(Predicate::in_list(resolve(column), values)))
                    }
                    columns => {
                        let exprs = columns.iter().map(|c| resolve(c)).collect::<Vec<_>>();
                        Ok(Some(Predicate::InTuples {
                            exprs,
                            rows: relation.rows.clone(),
                            negated: false,
                        }))
                    }
                }
            }
            SelectionValue::Range {
                dimension,
                min,
                max,
            } => {
                let expr = resolve(dimension);
                let predicate = match (min, max) {
                    (None, None) => return Ok(None),
                    (Some(low), Some(high)) => Predicate::Between {
                        expr,
                        low: low.clone(),
                        high: high.clone(),
                        negated: false,
                    },
                    (Some(low), None) => Predicate::compare(expr, CompareOp::Ge, low.clone()),
                    (None, Some(high)) => Predicate::compare(expr, CompareOp::Le, high.clone()),
                };
                Ok(Some(predicate))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_are_escaped_per_dialect() {
        let literal = Literal::String("O'Hare".into());
        assert_eq!(literal.to_sql(Dialect::Ansi), "'O''Hare'");
        assert_eq!(literal.to_sql(Dialect::Sqlite), "'O''Hare'");
        assert_eq!(literal.to_sql(Dialect::Databricks), "'O\\'Hare'");
        assert_eq!(literal.to_sql(Dialect::BigQuery), "'O\\'Hare'");
        assert_eq!(literal.to_sql(Dialect::Snowflake), "'O\\'Hare'");

        // Backslashes must be doubled on backslash-escaping backends so they
        // cannot consume the closing quote, and are literal on ANSI backends.
        let tricky = Literal::String("a\\b'c".into());
        assert_eq!(tricky.to_sql(Dialect::Ansi), "'a\\b''c'");
        assert_eq!(tricky.to_sql(Dialect::Databricks), "'a\\\\b\\'c'");
        assert_eq!(tricky.to_sql(Dialect::MsSql), "'a\\b''c'");

        let p = Predicate::eq("region", Literal::String("O'Hare".into()));
        // Direct expressions are used verbatim; escaping is the literal's job.
        assert_eq!(p.render_sql(Dialect::Ansi), "(region = 'O''Hare')");
    }

    #[test]
    fn identifiers_are_quoted_per_dialect() {
        assert_eq!(Dialect::Ansi.quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(Dialect::Databricks.quote_ident("a`b"), "`a``b`");
        assert_eq!(Dialect::MsSql.quote_ident("a]b"), "[a]]b]");
    }

    #[test]
    fn integer_and_bool_and_null_render() {
        assert_eq!(Literal::Integer(42).to_sql(Dialect::Ansi), "42");
        assert_eq!(Literal::Bool(true).to_sql(Dialect::Ansi), "TRUE");
        assert_eq!(Literal::Null.to_sql(Dialect::Ansi), "NULL");
    }

    #[test]
    fn comparison_and_combinations() {
        let p = Predicate::all([
            Predicate::compare("revenue", CompareOp::Ge, Literal::Integer(100)),
            Predicate::compare("region", CompareOp::Ne, Literal::String("South".into())),
        ]);
        assert_eq!(
            p.render_sql(Dialect::Databricks),
            "((revenue >= 100) AND (region <> 'South'))"
        );
    }

    #[test]
    fn in_list_empty_is_false_and_not_in_is_true() {
        let p = Predicate::In {
            expr: "region".into(),
            values: vec![],
            negated: false,
        };
        assert_eq!(p.render_sql(Dialect::Ansi), "FALSE");
        let p = Predicate::In {
            expr: "region".into(),
            values: vec![],
            negated: true,
        };
        assert_eq!(p.render_sql(Dialect::Ansi), "TRUE");
    }

    #[test]
    fn tuple_in_renders_rows() {
        let relation = Relation::new(
            vec!["region".into(), "category".into()],
            vec![
                vec![Literal::String("North".into()), Literal::String("A".into())],
                vec![Literal::String("South".into()), Literal::String("B".into())],
            ],
        )
        .unwrap();
        let selection = SelectionValue::Tuples(relation);
        let p = selection
            .to_predicate(&|name| name.to_string())
            .unwrap()
            .unwrap();
        assert_eq!(
            p.render_sql(Dialect::Ansi),
            "((region, category) IN (('North', 'A'), ('South', 'B')))"
        );
    }

    #[test]
    fn single_column_selection_becomes_in_list() {
        let relation = Relation::new(
            vec!["region".into()],
            vec![
                vec![Literal::String("North".into())],
                vec![Literal::String("South".into())],
            ],
        )
        .unwrap();
        let p = SelectionValue::Tuples(relation)
            .to_predicate(&|name| name.to_string())
            .unwrap()
            .unwrap();
        assert_eq!(
            p.render_sql(Dialect::Ansi),
            "(region IN ('North', 'South'))"
        );
    }

    #[test]
    fn empty_selection_is_identity() {
        assert_eq!(
            SelectionValue::None
                .to_predicate(&|name| name.to_string())
                .unwrap(),
            None
        );
        let relation = Relation::new(vec!["region".into()], vec![]).unwrap();
        assert_eq!(
            SelectionValue::Tuples(relation)
                .to_predicate(&|name| name.to_string())
                .unwrap(),
            None
        );
    }

    #[test]
    fn range_selection_renders_between_or_one_sided() {
        let between = SelectionValue::Range {
            dimension: "week".into(),
            min: Some(Literal::String("2026-01-01".into())),
            max: Some(Literal::String("2026-03-31".into())),
        };
        assert_eq!(
            between
                .to_predicate(&|name| name.to_string())
                .unwrap()
                .unwrap()
                .render_sql(Dialect::Ansi),
            "(week BETWEEN '2026-01-01' AND '2026-03-31')"
        );
        let from_only = SelectionValue::Range {
            dimension: "week".into(),
            min: Some(Literal::String("2026-01-01".into())),
            max: None,
        };
        assert_eq!(
            from_only
                .to_predicate(&|name| name.to_string())
                .unwrap()
                .unwrap()
                .render_sql(Dialect::Ansi),
            "(week >= '2026-01-01')"
        );
    }

    #[test]
    fn relation_arity_is_checked() {
        let err = Relation::new(
            vec!["a".into(), "b".into()],
            vec![vec![Literal::Integer(1)]],
        )
        .unwrap_err();
        assert!(matches!(err, PredError::RelationArity { .. }));
    }

    #[test]
    fn literal_from_json() {
        assert_eq!(
            Literal::from_json(&serde_json::json!("O'Hare")).unwrap(),
            Literal::String("O'Hare".into())
        );
        assert_eq!(
            Literal::from_json(&serde_json::json!(3)).unwrap(),
            Literal::Integer(3)
        );
        assert!(Literal::from_json(&serde_json::json!([1, 2])).is_err());
        assert!(matches!(
            Literal::from_json(&serde_json::json!("bad\u{0}value")),
            Err(PredError::NulByte)
        ));
    }

    #[test]
    fn json_params_render_scalars_and_arrays() {
        assert_eq!(
            render_json_param(&serde_json::json!("North"), Dialect::Databricks).unwrap(),
            "'North'"
        );
        assert_eq!(
            render_json_param(&serde_json::json!(3), Dialect::Databricks).unwrap(),
            "3"
        );
        assert_eq!(
            render_json_param(&serde_json::json!(["North", "O'Hare"]), Dialect::Databricks)
                .unwrap(),
            "('North', 'O\\'Hare')"
        );
        assert_eq!(
            render_json_param(&serde_json::json!([]), Dialect::Databricks).unwrap(),
            "(NULL)"
        );
        assert!(render_json_param(&serde_json::json!({"a": 1}), Dialect::Databricks).is_err());
    }
}

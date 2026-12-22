//! Template references (`{{kind.name}}`) used in SQL, expressions and
//! component queries.

use std::collections::BTreeMap;

use dash_ir::Dashboard;
use dash_pred::{AnsiDialect, Literal, SqlDialect, render_json_param};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefKind {
    Param,
    Model,
    Dimension,
    Metric,
    Selection,
    /// Query and limit for `search_select` choice queries (`{{search.q}}`,
    /// `{{search.limit}}`).
    Search,
}

impl RefKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RefKind::Param => "params",
            RefKind::Model => "models",
            RefKind::Dimension => "dimensions",
            RefKind::Metric => "metrics",
            RefKind::Selection => "selections",
            RefKind::Search => "search",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "params" | "param" => Some(RefKind::Param),
            "models" | "model" => Some(RefKind::Model),
            "dimensions" | "dimension" => Some(RefKind::Dimension),
            "metrics" | "metric" => Some(RefKind::Metric),
            "selections" | "selection" => Some(RefKind::Selection),
            "search" => Some(RefKind::Search),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TemplateRef {
    pub kind: RefKind,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TemplateError {
    #[error("unterminated template expression at byte {0}")]
    Unterminated(usize),
    #[error("malformed template expression {0:?}; expected {{{{ kind.name }}}}")]
    Malformed(String),
    #[error(
        "unknown reference kind {0:?}; expected params, models, dimensions, metrics, selections or search"
    )]
    UnknownKind(String),
    #[error("invalid identifier {0:?} in template reference")]
    InvalidName(String),
    #[error("unresolved reference {kind:?}.{name}")]
    Unresolved { kind: RefKind, name: String },
    #[error("reference {kind:?}.{name} cannot be rendered into SQL")]
    NonRenderable { kind: RefKind, name: String },
    #[error("parameter {name:?} cannot be rendered as a SQL literal: {message}")]
    InvalidParam { name: String, message: String },
    #[error("cyclic reference while rendering: {0}")]
    Cycle(String),
}

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Scan a template for `{{kind.name}}` references.
pub fn scan_refs(template: &str) -> Result<Vec<TemplateRef>, TemplateError> {
    let mut refs = Vec::new();
    let bytes = template.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'{' && bytes[i + 1] == b'{' {
            let start = i;
            let Some(rel_end) = template[i + 2..].find("}}") else {
                return Err(TemplateError::Unterminated(start));
            };
            let inner = &template[i + 2..i + 2 + rel_end];
            refs.push(parse_ref(inner)?);
            i = i + 2 + rel_end + 2;
        } else {
            i += 1;
        }
    }
    Ok(refs)
}

fn parse_ref(inner: &str) -> Result<TemplateRef, TemplateError> {
    let trimmed = inner.trim();
    let Some((kind_raw, name_raw)) = trimmed.split_once('.') else {
        return Err(TemplateError::Malformed(inner.to_string()));
    };
    let Some(kind) = RefKind::parse(kind_raw) else {
        return Err(TemplateError::UnknownKind(kind_raw.trim().to_string()));
    };
    let name = name_raw.trim();
    if !is_identifier(name) {
        return Err(TemplateError::InvalidName(name.to_string()));
    }
    Ok(TemplateRef {
        kind,
        name: name.to_string(),
    })
}

/// Replace every `{{kind.name}}` using `resolver`.
pub fn render_template<F>(template: &str, mut resolver: F) -> Result<String, TemplateError>
where
    F: FnMut(&TemplateRef) -> Result<String, TemplateError>,
{
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    loop {
        let Some(open) = rest.find("{{") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        let Some(close) = after_open.find("}}") else {
            return Err(TemplateError::Unterminated(out.len()));
        };
        let inner = &after_open[..close];
        let reference = parse_ref(inner)?;
        out.push_str(&resolver(&reference)?);
        rest = &after_open[close + 2..];
    }
    Ok(out)
}

/// Resolve template references against a dashboard (for SQL generation).
///
/// `params` are not part of `Dashboard` at runtime (their values depend on
/// the session), so the caller supplies them.
pub struct SqlContext<'a> {
    pub dashboard: &'a Dashboard,
    pub params: &'a BTreeMap<String, serde_json::Value>,
    dialect: &'a dyn SqlDialect,
}

impl<'a> SqlContext<'a> {
    pub fn new(dashboard: &'a Dashboard, params: &'a BTreeMap<String, serde_json::Value>) -> Self {
        Self {
            dashboard,
            params,
            dialect: &AnsiDialect,
        }
    }

    /// Render parameter literals and model aliases with `dialect` (normally
    /// the dialect exposed by the active ggsql reader).
    pub fn with_dialect(mut self, dialect: &'a dyn SqlDialect) -> Self {
        self.dialect = dialect;
        self
    }

    pub fn render(&self, template: &str) -> Result<String, TemplateError> {
        let mut stack = Vec::new();
        self.render_inner(template, &mut stack, None)
    }

    /// Render a `search_select` choice query with the current search text
    /// (`{{search.q}}`, rendered as a safely escaped SQL string literal) and
    /// result limit (`{{search.limit}}`).
    pub fn render_search(
        &self,
        template: &str,
        query: &str,
        limit: usize,
    ) -> Result<String, TemplateError> {
        let mut stack = Vec::new();
        self.render_inner(template, &mut stack, Some((query, limit)))
    }

    fn render_inner(
        &self,
        template: &str,
        stack: &mut Vec<String>,
        search: Option<(&str, usize)>,
    ) -> Result<String, TemplateError> {
        render_template(template, |reference| match reference.kind {
            RefKind::Param => {
                let Some(value) = self.params.get(&reference.name) else {
                    return Err(TemplateError::Unresolved {
                        kind: reference.kind,
                        name: reference.name.clone(),
                    });
                };
                let literal = render_json_param(value, self.dialect).map_err(|err| {
                    TemplateError::InvalidParam {
                        name: reference.name.clone(),
                        message: err.to_string(),
                    }
                })?;
                Ok(literal)
            }
            RefKind::Dimension => {
                let Some(dimension) = self.dashboard.frontmatter.dimensions.get(&reference.name)
                else {
                    return Err(TemplateError::Unresolved {
                        kind: reference.kind,
                        name: reference.name.clone(),
                    });
                };
                let key = format!("dimension:{}", reference.name);
                self.guard(&key, stack, |stack| {
                    self.render_inner(&dimension.from, stack, search)
                })
            }
            RefKind::Metric => {
                let Some(metric) = self.dashboard.frontmatter.metrics.get(&reference.name) else {
                    return Err(TemplateError::Unresolved {
                        kind: reference.kind,
                        name: reference.name.clone(),
                    });
                };
                let key = format!("metric:{}", reference.name);
                self.guard(&key, stack, |stack| {
                    self.render_inner(&metric.expr, stack, search)
                })
            }
            RefKind::Model => {
                let Some(model) = self.dashboard.frontmatter.models.get(&reference.name) else {
                    return Err(TemplateError::Unresolved {
                        kind: reference.kind,
                        name: reference.name.clone(),
                    });
                };
                let key = format!("model:{}", reference.name);
                let sql = self.guard(&key, stack, |stack| {
                    self.render_inner(&model.sql, stack, search)
                })?;
                Ok(format!(
                    "({}) AS {}",
                    sql,
                    self.dialect.quote_ident(&reference.name)
                ))
            }
            RefKind::Selection => Err(TemplateError::NonRenderable {
                kind: reference.kind,
                name: reference.name.clone(),
            }),
            RefKind::Search => {
                let Some((query, limit)) = search else {
                    return Err(TemplateError::NonRenderable {
                        kind: reference.kind,
                        name: reference.name.clone(),
                    });
                };
                match reference.name.as_str() {
                    "q" => Ok(Literal::String(query.to_string()).to_sql(self.dialect)),
                    "limit" => Ok(limit.to_string()),
                    other => Err(TemplateError::InvalidName(other.to_string())),
                }
            }
        })
    }

    fn guard<F>(&self, key: &str, stack: &mut Vec<String>, f: F) -> Result<String, TemplateError>
    where
        F: FnOnce(&mut Vec<String>) -> Result<String, TemplateError>,
    {
        if stack.iter().any(|item| item == key) {
            let mut chain = stack.clone();
            chain.push(key.to_string());
            return Err(TemplateError::Cycle(chain.join(" -> ")));
        }
        stack.push(key.to_string());
        let result = f(stack);
        stack.pop();
        result
    }
}

/// Convenience re-exports used by validation/tests.
pub fn dimension_names(dashboard: &Dashboard) -> Vec<&str> {
    dashboard
        .frontmatter
        .dimensions
        .keys()
        .map(String::as_str)
        .collect()
}

#[cfg(test)]
mod tests {
    use dash_ir::Dimension;

    use super::*;

    #[test]
    fn scans_references_in_order() {
        let refs = scan_refs(
            "SELECT * FROM {{ models.sales }} WHERE region = {{params.region}} AND d = {{dimensions.week}}",
        )
        .unwrap();
        assert_eq!(
            refs,
            vec![
                TemplateRef {
                    kind: RefKind::Model,
                    name: "sales".into()
                },
                TemplateRef {
                    kind: RefKind::Param,
                    name: "region".into()
                },
                TemplateRef {
                    kind: RefKind::Dimension,
                    name: "week".into()
                },
            ]
        );
    }

    #[test]
    fn tolerates_whitespace_and_single_braces() {
        let refs =
            scan_refs("SELECT 'not a ref { x }' || x FROM t WHERE a = {{  params.x  }}").unwrap();
        assert_eq!(
            refs,
            vec![TemplateRef {
                kind: RefKind::Param,
                name: "x".into()
            }]
        );
    }

    #[test]
    fn malformed_templates_error() {
        assert!(matches!(
            scan_refs("{{params.x"),
            Err(TemplateError::Unterminated(_))
        ));
        assert!(matches!(
            scan_refs("{{params}}"),
            Err(TemplateError::Malformed(_))
        ));
        assert!(matches!(
            scan_refs("{{nope.x}}"),
            Err(TemplateError::UnknownKind(_))
        ));
        assert!(matches!(
            scan_refs("{{params.1x}}"),
            Err(TemplateError::InvalidName(_))
        ));
    }

    #[test]
    fn renders_params_escaped_and_dimensions() {
        let mut fm = dash_ir::Frontmatter::default();
        fm.dimensions.insert(
            "week".into(),
            Dimension {
                from: "date_trunc('WEEK', order_date)".into(),
            },
        );
        let dashboard = Dashboard {
            frontmatter: fm,
            layout: vec![],
        };
        let params = BTreeMap::from([
            ("region".to_string(), serde_json::json!("O'Hare")),
            ("n".to_string(), serde_json::json!(3)),
        ]);
        let ctx = SqlContext::new(&dashboard, &params);
        let sql = ctx
            .render("SELECT {{dimensions.week}} AS w FROM t WHERE region = {{params.region}} AND x > {{params.n}}")
            .unwrap();
        assert_eq!(
            sql,
            "SELECT date_trunc('WEEK', order_date) AS w FROM t WHERE region = 'O''Hare' AND x > 3"
        );
    }

    #[test]
    fn renders_array_params_as_sql_tuple() {
        let dashboard = Dashboard::default();
        let params = BTreeMap::from([(
            "regions".to_string(),
            serde_json::json!(["North", "O'Hare"]),
        )]);
        let rendered = SqlContext::new(&dashboard, &params)
            .render("WHERE region IN {{params.regions}}")
            .unwrap();
        assert_eq!(rendered, "WHERE region IN ('North', 'O''Hare')");
    }

    #[test]
    fn renders_model_as_subquery_and_detects_cycles() {
        use dash_ir::Model;
        let mut fm = dash_ir::Frontmatter::default();
        fm.models.insert(
            "base".into(),
            Model {
                sql: "SELECT * FROM main.retail.fct_orders".into(),
                filter_by: vec![],
                execution: None,
            },
        );
        fm.models.insert(
            "sales".into(),
            Model {
                sql: "SELECT * FROM {{models.base}} WHERE x > {{params.n}}".into(),
                filter_by: vec![],
                execution: None,
            },
        );
        let dashboard = Dashboard {
            frontmatter: fm,
            layout: vec![],
        };
        let params = BTreeMap::from([("n".to_string(), serde_json::json!(1))]);
        let ctx = SqlContext::new(&dashboard, &params);
        assert_eq!(
            ctx.render("SELECT * FROM {{models.sales}}").unwrap(),
            "SELECT * FROM (SELECT * FROM (SELECT * FROM main.retail.fct_orders) AS \"base\" WHERE x > 1) AS \"sales\""
        );

        let mut cyclic = dashboard.clone();
        cyclic.frontmatter.models.insert(
            "a".into(),
            Model {
                sql: "SELECT * FROM {{models.b}}".into(),
                filter_by: vec![],
                execution: None,
            },
        );
        cyclic.frontmatter.models.insert(
            "b".into(),
            Model {
                sql: "SELECT * FROM {{models.a}}".into(),
                filter_by: vec![],
                execution: None,
            },
        );
        let ctx = SqlContext::new(&cyclic, &params);
        assert!(matches!(
            ctx.render("{{models.a}}"),
            Err(TemplateError::Cycle(_))
        ));
    }

    #[test]
    fn renders_params_and_model_aliases_with_configured_dialect() {
        #[derive(Debug)]
        struct BacktickDialect;

        impl SqlDialect for BacktickDialect {
            fn quote_ident(&self, ident: &str) -> String {
                format!("`{}`", ident.replace('`', "``"))
            }

            fn sql_string_literal(&self, value: &str) -> String {
                format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
            }

            fn sql_boolean_literal(&self, value: bool) -> String {
                value.to_string()
            }
        }

        let mut fm = dash_ir::Frontmatter::default();
        fm.models.insert(
            "base".into(),
            dash_ir::Model {
                sql: "SELECT 1".into(),
                filter_by: vec![],
                execution: None,
            },
        );
        let dashboard = Dashboard {
            frontmatter: fm,
            layout: vec![],
        };
        let params = BTreeMap::from([("region".to_string(), serde_json::json!("a\\b'c"))]);
        let rendered = SqlContext::new(&dashboard, &params)
            .with_dialect(&BacktickDialect)
            .render("SELECT * FROM {{models.base}} WHERE region = {{params.region}}")
            .unwrap();
        assert_eq!(
            rendered,
            "SELECT * FROM (SELECT 1) AS `base` WHERE region = 'a\\\\b\\'c'"
        );
    }

    #[test]
    fn unresolved_and_non_renderable_refs_error() {
        let dashboard = Dashboard::default();
        let params = BTreeMap::new();
        let ctx = SqlContext::new(&dashboard, &params);
        assert!(matches!(
            ctx.render("{{params.missing}}"),
            Err(TemplateError::Unresolved { .. })
        ));
        assert!(matches!(
            ctx.render("{{selections.foo}}"),
            Err(TemplateError::NonRenderable { .. })
        ));
    }

    #[test]
    fn renders_search_query_and_limit_placeholders() {
        let dashboard = Dashboard::default();
        let params = BTreeMap::new();
        let ctx = SqlContext::new(&dashboard, &params);
        let rendered = ctx
            .render_search(
                "SELECT gene FROM genes WHERE lower(gene) LIKE '%' || lower({{search.q}}) || '%' ORDER BY gene LIMIT {{search.limit}}",
                "BRCA'1",
                25,
            )
            .unwrap();
        assert_eq!(
            rendered,
            "SELECT gene FROM genes WHERE lower(gene) LIKE '%' || lower('BRCA''1') || '%' ORDER BY gene LIMIT 25"
        );
        // Search placeholders are only renderable for choice queries.
        assert!(matches!(
            ctx.render("SELECT * FROM genes WHERE gene = {{search.q}}"),
            Err(TemplateError::NonRenderable { .. })
        ));
    }
}

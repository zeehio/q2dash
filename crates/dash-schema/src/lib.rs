//! Schema-aware validation: probes the actual database reader behind a
//! dashboard so SQL errors (missing tables/columns, bad expressions, wrong
//! selection dimensions, invalid component SQL) are reported before render.
//!
//! Probing wraps each SQL fragment in a `WHERE 1 = 0` zero-row query, so it
//! validates planning/name resolution without materializing data.

use std::collections::BTreeSet;

use dash_ir::{Component, Dashboard, LayoutNode};
use dash_runtime::Runtime;
use dash_semantics::{Diagnostic, Severity, ValidationReport};
use ggsql::reader::Reader;
use ggsql::validate::validate as validate_ggsql;

/// Run schema-aware validation only. Returns diagnostics with codes such as
/// `model_schema_error`, `metric_schema_error`, `param_choices_schema_error`,
/// `selection_dimension_schema_error`, `component_ggsql_error` and
/// `component_sql_schema_error`.
pub fn validate_with_schema<R: Reader>(dashboard: &Dashboard, reader: &R) -> ValidationReport {
    let mut validator = SchemaValidator {
        dashboard,
        reader,
        runtime: Runtime::new(dashboard.clone())
            .with_dialect(dash_exec::dialect_for_reader(reader)),
        diagnostics: Vec::new(),
    };
    validator.run();
    ValidationReport {
        diagnostics: validator.diagnostics,
    }
}

/// Run static `dash-semantics` validation and merge schema-aware diagnostics.
pub fn validate_all<R: Reader>(dashboard: &Dashboard, reader: &R) -> ValidationReport {
    let mut report = dash_semantics::validate(dashboard);
    let schema = validate_with_schema(dashboard, reader);
    report.diagnostics.extend(schema.diagnostics);
    report
}

struct SchemaValidator<'a, R: Reader> {
    dashboard: &'a Dashboard,
    reader: &'a R,
    runtime: Runtime,
    diagnostics: Vec<Diagnostic>,
}

impl<R: Reader> SchemaValidator<'_, R> {
    fn error(&mut self, code: &str, path: impl Into<String>, message: impl Into<String>) {
        let path = path.into();
        let span = dash_semantics::span_for_path(self.dashboard, &path);
        self.diagnostics.push(Diagnostic {
            severity: Severity::Error,
            code: code.to_string(),
            path,
            message: message.into(),
            span,
        });
    }

    fn warning(&mut self, code: &str, path: impl Into<String>, message: impl Into<String>) {
        let path = path.into();
        let span = dash_semantics::span_for_path(self.dashboard, &path);
        self.diagnostics.push(Diagnostic {
            severity: Severity::Warning,
            code: code.to_string(),
            path,
            message: message.into(),
            span,
        });
    }

    fn run(&mut self) {
        self.check_models();
        self.check_selection_dimensions();
        self.check_metrics();
        self.check_params();
        self.check_components();
    }

    /// Probe a SQL fragment via a zero-row derived table. Returns the result
    /// column names on success.
    fn probe(&self, sql: &str) -> Result<Vec<String>, String> {
        let base = sql.trim().trim_end_matches(';').trim();
        let alias = self.reader.dialect().quote_ident("dash_schema_probe");
        let wrapped = format!("SELECT * FROM ({base}) {alias} WHERE 1 = 0");
        let frame = self
            .reader
            .execute_sql(&wrapped)
            .map_err(|err| err.to_string())?;
        Ok(frame.get_column_names())
    }

    fn model_base_sql(&mut self, name: &str) -> Option<String> {
        match self.runtime.render_model_base_sql(name) {
            Ok(sql) if !sql.trim().is_empty() => Some(sql),
            Ok(_) => None,
            Err(err) => {
                self.error(
                    "model_schema_error",
                    format!("models.{name}.sql"),
                    format!("could not render model SQL for schema probing: {err}"),
                );
                None
            }
        }
    }

    fn check_models(&mut self) {
        let names: Vec<String> = self.dashboard.frontmatter.models.keys().cloned().collect();
        for name in names {
            let Some(sql) = self.model_base_sql(&name) else {
                continue;
            };
            if let Err(message) = self.probe(&sql) {
                self.error(
                    "model_schema_error",
                    format!("models.{name}.sql"),
                    format!("model SQL does not validate against the database: {message}"),
                );
            }
        }
    }

    fn check_selection_dimensions(&mut self) {
        let dashboard = self.dashboard;
        let mut checked: BTreeSet<(String, String, String)> = BTreeSet::new();
        for (model_name, model) in &dashboard.frontmatter.models {
            let base_sql = self.runtime.render_model_base_sql(model_name).ok();
            let Some(base_sql) = base_sql else {
                continue;
            };
            for selection_name in &model.filter_by {
                let Some(selection) = dashboard.frontmatter.selections.get(selection_name) else {
                    continue;
                };
                for dimension in &selection.dimensions {
                    let key = (
                        model_name.clone(),
                        selection_name.clone(),
                        dimension.clone(),
                    );
                    if !checked.insert(key) {
                        continue;
                    }
                    let dim_sql = match self.runtime.render_dimension(dimension) {
                        Ok(sql) => sql,
                        Err(err) => {
                            self.error(
                                "selection_dimension_schema_error",
                                format!("selections.{selection_name}.dimensions"),
                                format!(
                                    "dimension {dimension:?} cannot be rendered for model {model_name:?}: {err}"
                                ),
                            );
                            continue;
                        }
                    };
                    let alias = self.reader.dialect().quote_ident("dash_dim_probe");
                    let probe_sql = format!(
                        "SELECT {dim_sql} AS {} FROM ({}) {alias} WHERE 1 = 0",
                        self.reader.dialect().quote_ident("dash_dim_value"),
                        base_sql.trim().trim_end_matches(';').trim()
                    );
                    if let Err(message) = self
                        .reader
                        .execute_sql(&probe_sql)
                        .map(|_| ())
                        .map_err(|err| err.to_string())
                    {
                        self.error(
                            "selection_dimension_schema_error",
                            format!("models.{model_name}.filter_by"),
                            format!(
                                "selection {selection_name:?} filters model {model_name:?} by dimension {dimension:?}, but the expression `{dim_sql}` does not validate against the model: {message}"
                            ),
                        );
                    }
                }
            }
        }
    }

    fn check_metrics(&mut self) {
        let names: Vec<String> = self.dashboard.frontmatter.metrics.keys().cloned().collect();
        for name in names {
            let sql = match self.runtime.render_metric_sql(&name) {
                Ok(sql) => sql,
                Err(err) => {
                    self.error(
                        "metric_schema_error",
                        format!("metrics.{name}.expr"),
                        format!("could not render metric SQL: {err}"),
                    );
                    continue;
                }
            };
            match self.probe(&sql) {
                Ok(columns) if columns.is_empty() => self.error(
                    "metric_schema_error",
                    format!("metrics.{name}.expr"),
                    "metric query returned no columns",
                ),
                Ok(_) => {}
                Err(message) => self.error(
                    "metric_schema_error",
                    format!("metrics.{name}.expr"),
                    format!("metric expression does not validate against the model: {message}"),
                ),
            }
        }
    }

    fn check_params(&mut self) {
        let names: Vec<String> = self.dashboard.frontmatter.params.keys().cloned().collect();
        for name in names {
            let Some(param) = self.dashboard.frontmatter.params.get(&name) else {
                continue;
            };
            let Some(from) = &param.from else {
                continue;
            };
            let rendered = if param.kind == dash_ir::ParamKind::SearchSelect {
                self.runtime.render_search_choices_sql(&name, "")
            } else {
                self.runtime.render_sql(from)
            };
            let sql = match rendered {
                Ok(sql) => sql,
                Err(err) => {
                    self.error(
                        "param_choices_schema_error",
                        format!("params.{name}.from"),
                        format!("could not render parameter choice query: {err}"),
                    );
                    continue;
                }
            };
            match self.probe(&sql) {
                Ok(columns) if columns.is_empty() => self.error(
                    "param_choices_schema_error",
                    format!("params.{name}.from"),
                    "parameter choice query returned no columns",
                ),
                Ok(_) => {}
                Err(message) => self.error(
                    "param_choices_schema_error",
                    format!("params.{name}.from"),
                    format!("parameter choice query does not validate: {message}"),
                ),
            }
        }
    }

    fn check_components(&mut self) {
        let mut components = Vec::new();
        collect_query_components(&self.dashboard.layout, "layout", &mut components);
        for (component_id, path) in components {
            let query = match self.runtime.render_component_query(&component_id) {
                Ok(query) => query,
                Err(err) => {
                    self.error(
                        "component_sql_schema_error",
                        format!("{path}.query"),
                        format!("could not render component SQL: {err}"),
                    );
                    continue;
                }
            };
            let resolved = match validate_ggsql(&query) {
                Ok(resolved) => resolved,
                Err(err) => {
                    self.error(
                        "component_ggsql_error",
                        format!("{path}.query"),
                        format!("ggsql validation failed: {err}"),
                    );
                    continue;
                }
            };
            if !resolved.valid() {
                let messages = resolved
                    .errors()
                    .iter()
                    .map(|error| error.message.clone())
                    .collect::<Vec<_>>()
                    .join("; ");
                self.error(
                    "component_ggsql_error",
                    format!("{path}.query"),
                    format!("ggsql validation failed: {messages}"),
                );
                continue;
            }
            for warning in resolved.warnings() {
                self.warning(
                    "component_ggsql_warning",
                    format!("{path}.query"),
                    warning.message.clone(),
                );
            }
            let sql = resolved.sql();
            if !sql.trim().is_empty()
                && let Err(message) = self.probe(sql)
            {
                self.error(
                    "component_sql_schema_error",
                    format!("{path}.query"),
                    format!("component SQL does not validate against the database: {message}"),
                );
            }
        }
    }
}

fn collect_query_components(nodes: &[LayoutNode], prefix: &str, out: &mut Vec<(String, String)>) {
    for (index, node) in nodes.iter().enumerate() {
        let path = format!("{prefix}[{index}]");
        match node {
            LayoutNode::Section(section) => {
                collect_query_components(&section.children, &format!("{path}.children"), out);
            }
            LayoutNode::Card(card) => {
                collect_query_components(&card.children, &format!("{path}.children"), out);
            }
            LayoutNode::Group(group) => {
                collect_query_components(&group.children, &format!("{path}.children"), out);
            }
            LayoutNode::Component(Component::Plot(block) | Component::Table(block)) => {
                let id = block.id.clone().unwrap_or(path.clone());
                out.push((id, path));
            }
            LayoutNode::Component(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dash_q2_adapter::parse_dashboard_file;
    use ggsql::reader::{Reader, SqliteReader};

    use super::*;

    const INIT_SQL: &str = r#"
CREATE TABLE fct_orders (week TEXT, region TEXT, category TEXT, order_id TEXT, revenue REAL);
INSERT INTO fct_orders VALUES
  ('2026-01-05','North','A','o1',100),
  ('2026-01-05','North','B','o2',50),
  ('2026-01-12','North','A','o3',200),
  ('2026-01-12','South','A','o4',75),
  ('2026-01-19','South','B','o5',125);
"#;

    fn example_dashboard() -> Dashboard {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        parse_dashboard_file(&root.join("examples/retail_multi/dashboard.qmd"))
            .expect("multi-file example parses")
    }

    fn reader() -> SqliteReader {
        let reader = SqliteReader::from_connection_string("sqlite://:memory:").unwrap();
        for statement in INIT_SQL.split(';') {
            let statement = statement.trim();
            if !statement.is_empty() {
                reader.execute_sql(statement).unwrap();
            }
        }
        reader
    }

    #[test]
    fn valid_dashboard_passes_schema_validation() {
        let dashboard = example_dashboard();
        let reader = reader();
        let report = validate_all(&dashboard, &reader);
        assert!(
            report.is_valid(),
            "unexpected errors: {:#?}",
            report.diagnostics
        );
        assert!(
            report.diagnostics.is_empty(),
            "diagnostics: {:#?}",
            report.diagnostics
        );
    }

    #[test]
    fn missing_table_and_column_are_reported() {
        let mut dashboard = example_dashboard();
        dashboard.frontmatter.models.get_mut("sales").unwrap().sql =
            "SELECT week, region FROM missing_orders_table".into();
        let report = validate_with_schema(&dashboard, &reader());
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "model_schema_error"
                    && d.path == "models.sales.sql"
                    && d.message.contains("missing_orders_table"))
        );

        dashboard.frontmatter.models.get_mut("sales").unwrap().sql =
            "SELECT week, no_such_column FROM fct_orders".into();
        let report = validate_with_schema(&dashboard, &reader());
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "model_schema_error" && d.message.contains("no_such_column"))
        );
    }

    #[test]
    fn bad_metric_expression_is_reported() {
        let mut dashboard = example_dashboard();
        dashboard
            .frontmatter
            .metrics
            .get_mut("revenue")
            .unwrap()
            .expr = "sum(no_such_metric_column)".into();
        let report = validate_with_schema(&dashboard, &reader());
        let metric_errors = report
            .diagnostics
            .iter()
            .filter(|d| d.code == "metric_schema_error")
            .collect::<Vec<_>>();
        assert_eq!(
            metric_errors.len(),
            1,
            "diagnostics: {:#?}",
            report.diagnostics
        );
        assert_eq!(metric_errors[0].path, "metrics.revenue.expr");
        assert!(metric_errors[0].message.contains("no_such_metric_column"));
    }

    #[test]
    fn bad_selection_dimension_against_model_is_reported() {
        let mut dashboard = example_dashboard();
        dashboard
            .frontmatter
            .dimensions
            .get_mut("region")
            .unwrap()
            .from = "no_such_region_column".into();
        let report = validate_with_schema(&dashboard, &reader());
        assert!(
            report.diagnostics.iter().any(|d| {
                d.code == "selection_dimension_schema_error"
                    && d.path == "models.sales.filter_by"
                    && d.message.contains("no_such_region_column")
            }),
            "diagnostics: {:#?}",
            report.diagnostics
        );
    }

    #[test]
    fn bad_param_choice_query_is_reported() {
        let mut dashboard = example_dashboard();
        dashboard.frontmatter.params.get_mut("region").unwrap().from =
            Some("SELECT no_such_choice FROM fct_orders".into());
        let report = validate_with_schema(&dashboard, &reader());
        assert!(
            report.diagnostics.iter().any(|d| {
                d.code == "param_choices_schema_error"
                    && d.path == "params.region.from"
                    && d.message.contains("no_such_choice")
            }),
            "diagnostics: {:#?}",
            report.diagnostics
        );
    }

    #[test]
    fn invalid_component_sql_is_reported() {
        let mut dashboard = example_dashboard();
        // Corrupt the trend plot SQL: the plot component is the first Section's
        // first child under examples/retail_multi layout.
        fn corrupt(nodes: &mut [LayoutNode]) -> bool {
            for node in nodes {
                match node {
                    LayoutNode::Section(section) => {
                        if corrupt(&mut section.children) {
                            return true;
                        }
                    }
                    LayoutNode::Card(card) => {
                        if corrupt(&mut card.children) {
                            return true;
                        }
                    }
                    LayoutNode::Group(group) => {
                        if corrupt(&mut group.children) {
                            return true;
                        }
                    }
                    LayoutNode::Component(Component::Plot(block)) => {
                        block.query = block
                            .query
                            .replace("replace(week, '-', '/')", "no_plot_col");
                        return true;
                    }
                    LayoutNode::Component(_) => {}
                }
            }
            false
        }
        assert!(corrupt(&mut dashboard.layout));
        let report = validate_with_schema(&dashboard, &reader());
        assert!(
            report.diagnostics.iter().any(|d| {
                d.code == "component_sql_schema_error" && d.message.contains("no_plot_col")
            }),
            "diagnostics: {:#?}",
            report.diagnostics
        );
    }
}

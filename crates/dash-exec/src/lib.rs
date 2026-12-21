//! Execution coordinator tying `dash-plan` to `dash-runtime` and a ggsql
//! reader: evaluates the plan, materializes base models into a session cache
//! and browser extracts, and routes component/metric queries to the selected
//! engine.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::{Duration, Instant};

use dash_ir::{Dashboard, Engine};
pub use dash_plan::{ChangeKind, Placement};
use dash_plan::{
    DashboardPlan, ModelPolicy, ModelSignals, ModelStats, PlanError, PlanRequest,
    plan as build_plan,
};
use dash_runtime::{Runtime, RuntimeError};
use dash_semantics::{RefKind, scan_refs};
use ggsql::DataFrame;
use ggsql::array_util::value_to_string;
use ggsql::reader::connection::reader_from_uri;
use ggsql::reader::{DialectRef, Reader, ResolvedSpec, SqlDialect, SqliteReader};
use serde::Serialize;

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("planning error: {0}")]
    Plan(#[from] PlanError),
    #[error("runtime error: {0}")]
    Runtime(#[from] RuntimeError),
    #[error("ggsql error: {0}")]
    Ggsql(String),
    #[error("cache error: {0}")]
    Cache(String),
    #[error("reader error: {0}")]
    Reader(String),
}

impl From<ggsql::GgsqlError> for ExecError {
    fn from(error: ggsql::GgsqlError) -> Self {
        ExecError::Ggsql(error.to_string())
    }
}

#[derive(Debug, Clone)]
pub struct CacheEntry {
    pub table: String,
    pub stats: ModelStats,
    pub inserted_at: Instant,
    pub ttl: Option<Duration>,
}

impl CacheEntry {
    pub fn is_fresh(&self) -> bool {
        self.ttl
            .map(|ttl| self.inserted_at.elapsed() <= ttl)
            .unwrap_or(true)
    }
}

/// In-memory SQLite session cache. Cached model results are stored as tables
/// so filtered queries can be answered locally without hitting the warehouse.
pub struct SessionCache {
    reader: SqliteReader,
    entries: BTreeMap<String, CacheEntry>,
}

impl SessionCache {
    pub fn new() -> Result<Self, ExecError> {
        let reader = SqliteReader::from_connection_string("sqlite://:memory:")
            .map_err(|err| ExecError::Cache(err.to_string()))?;
        Ok(Self {
            reader,
            entries: BTreeMap::new(),
        })
    }

    pub fn store(
        &mut self,
        model: &str,
        frame: &DataFrame,
        ttl: Option<Duration>,
    ) -> Result<(), ExecError> {
        let table = format!("dash_cache_{}", sanitize_table_name(model));
        self.reader
            .register(&table, frame.clone(), true)
            .map_err(|err| ExecError::Cache(err.to_string()))?;
        let rows = frame.height() as u64;
        let bytes = frame.inner().get_array_memory_size() as u64;
        self.entries.insert(
            model.to_string(),
            CacheEntry {
                table,
                stats: ModelStats { rows, bytes },
                inserted_at: Instant::now(),
                ttl,
            },
        );
        Ok(())
    }

    pub fn invalidate(&mut self, model: &str) {
        self.entries.remove(model);
    }

    pub fn entry(&self, model: &str) -> Option<&CacheEntry> {
        self.entries.get(model)
    }

    pub fn has(&self, model: &str) -> bool {
        self.entries.contains_key(model)
    }

    pub fn table(&self, model: &str) -> Option<&str> {
        self.entries.get(model).map(|entry| entry.table.as_str())
    }

    pub fn stats(&self, model: &str) -> Option<ModelStats> {
        self.entries.get(model).map(|entry| entry.stats)
    }

    pub fn is_fresh(&self, model: &str) -> bool {
        self.entries.get(model).is_some_and(CacheEntry::is_fresh)
    }

    pub fn reader(&self) -> &SqliteReader {
        &self.reader
    }

    pub fn signals(&self, model: &str, extracted: bool) -> ModelSignals {
        ModelSignals {
            stats: self.stats(model),
            cached: self.has(model),
            cache_fresh: self.is_fresh(model),
            extracted,
        }
    }
}

/// A model extract published for client-side (browser) evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Extract {
    pub model: String,
    pub columns: Vec<String>,
    pub requested_columns: Vec<String>,
    pub row_count: usize,
    pub rows: Vec<Vec<String>>,
}

impl Extract {
    pub fn from_dataframe(
        model: &str,
        frame: &DataFrame,
        requested_columns: &[String],
    ) -> Result<Self, ExecError> {
        let available = frame.get_column_names();
        let columns: Vec<String> = if requested_columns.is_empty() {
            available
        } else {
            available
                .into_iter()
                .filter(|column| requested_columns.iter().any(|req| req == column))
                .collect()
        };
        if columns.is_empty() && frame.width() > 0 {
            return Err(ExecError::Cache(format!(
                "extract for model {model:?} does not contain any requested column"
            )));
        }
        let mut rows = Vec::with_capacity(frame.height());
        for row in 0..frame.height() {
            let mut values = Vec::with_capacity(columns.len());
            for column in &columns {
                let array = frame
                    .column(column)
                    .map_err(|err| ExecError::Cache(err.to_string()))?;
                values.push(value_to_string(array, row));
            }
            rows.push(values);
        }
        Ok(Self {
            model: model.to_string(),
            columns,
            requested_columns: requested_columns.to_vec(),
            row_count: rows.len(),
            rows,
        })
    }
}

fn sanitize_table_name(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// A query plus the engine it must run on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionQuery {
    pub sql: String,
    pub engine: Engine,
}

impl<'a, R: Reader> Executor<RefReader<'a, R>> {
    /// Create an executor borrowing a dashboard and reader (the common
    /// renderer/test path).
    pub fn new(dashboard: &Dashboard, warehouse: &'a R) -> Result<Self, ExecError> {
        Executor::from_owned(dashboard.clone(), RefReader(warehouse))
    }
}

/// Generic ggsql reader opened from a connection URI.
///
/// Delegates to `ggsql::reader::connection::reader_from_uri`, so every reader
/// scheme compiled into ggsql is available (SQLite, ADBC/ODBC backends such as
/// Databricks, PostgreSQL, Snowflake, BigQuery, ...; DuckDB/Parquet when the
/// optional crate features are enabled).
/// Adapter implementing `dash-pred`'s rendering trait by delegating every
/// method to a ggsql [`SqlDialect`]. All backend-specific escaping and
/// identifier quoting lives in ggsql; `q2-dash` only forwards calls.
#[derive(Clone, Copy)]
pub struct GgsqlDialect(DialectRef);

impl fmt::Debug for GgsqlDialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("GgsqlDialect")
            .field(&self.0.quote_ident("name"))
            .finish()
    }
}

impl GgsqlDialect {
    /// The underlying ggsql dialect reference.
    pub fn as_ggsql(self) -> DialectRef {
        self.0
    }
}

impl dash_pred::SqlDialect for GgsqlDialect {
    fn quote_ident(&self, ident: &str) -> String {
        self.0.quote_ident(ident)
    }

    fn sql_string_literal(&self, value: &str) -> String {
        self.0.sql_string_literal(value)
    }

    fn sql_boolean_literal(&self, value: bool) -> String {
        self.0.sql_boolean_literal(value)
    }
}

fn ansi_dialect() -> DialectRef {
    &ggsql::reader::dialects::AnsiDialect
}

/// True when two ggsql dialects render every construct `dash-pred` uses
/// identically.
fn same_rendering(a: &dyn SqlDialect, b: &dyn SqlDialect) -> bool {
    const IDENTS: [&str; 4] = ["plain", "a`b\"c]d e", "_", ""];
    const STRINGS: [&str; 5] = ["", "plain", "O'Hare", "a\\b'c", "line\nbreak"];
    IDENTS.iter().all(|s| a.quote_ident(s) == b.quote_ident(s))
        && STRINGS
            .iter()
            .all(|s| a.sql_string_literal(s) == b.sql_string_literal(s))
        && a.sql_boolean_literal(true) == b.sql_boolean_literal(true)
        && a.sql_boolean_literal(false) == b.sql_boolean_literal(false)
}

/// Pick the ggsql-owned dialect matching `dialect`.
///
/// ggsql readers expose `&dyn SqlDialect` borrowed from the reader, while
/// `Runtime` stores an owned dialect handle. Matching against ggsql's own
/// registry gives us the equivalent `'static` ggsql dialect without
/// reimplementing any escaping or quoting rules.
pub fn dialect_from_sql_dialect(dialect: &dyn SqlDialect) -> GgsqlDialect {
    let registry = ggsql::reader::registry::REGISTRY
        .iter()
        .map(|entry| entry.dialect());
    for candidate in std::iter::once(ansi_dialect()).chain(registry) {
        if same_rendering(candidate, dialect) {
            return GgsqlDialect(candidate);
        }
    }
    GgsqlDialect(ansi_dialect())
}

/// Choose the ggsql dialect for a reader.
pub fn dialect_for_reader<R: Reader + ?Sized>(reader: &R) -> GgsqlDialect {
    dialect_from_sql_dialect(reader.dialect())
}

pub struct UriReader {
    inner: Box<dyn Reader + Send>,
    dialect: GgsqlDialect,
}

impl UriReader {
    /// Open a reader from a ggsql connection string. `${VAR}` placeholders are
    /// expanded from the process environment.
    pub fn open(uri: &str) -> Result<Self, ExecError> {
        let expanded = expand_env_placeholders(uri)?;
        let inner = reader_from_uri(&expanded).map_err(|err| ExecError::Reader(err.to_string()))?;
        let dialect = dialect_from_sql_dialect(inner.dialect());
        Ok(Self { inner, dialect })
    }

    /// The ggsql dialect reported by the underlying reader.
    pub fn sql_dialect(&self) -> GgsqlDialect {
        self.dialect
    }
}

/// Open any ggsql-supported reader from `uri`.
pub fn open_uri_reader(uri: &str) -> Result<UriReader, ExecError> {
    UriReader::open(uri)
}

/// Open the first declared source of `dashboard` (defaults to an in-memory
/// SQLite database when the dashboard has no `sources`).
pub fn open_dashboard_reader(dashboard: &Dashboard) -> Result<UriReader, ExecError> {
    let uri = dashboard
        .frontmatter
        .sources
        .values()
        .next()
        .map(|source| source.reader.as_str())
        .unwrap_or("sqlite://:memory:");
    UriReader::open(uri)
}

fn expand_env_placeholders(uri: &str) -> Result<String, ExecError> {
    expand_env_with(uri, |name| std::env::var(name).ok())
}

fn expand_env_with<F>(uri: &str, lookup: F) -> Result<String, ExecError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = String::with_capacity(uri.len());
    let mut index = 0;
    while index < uri.len() {
        let rest = &uri[index..];
        if rest.starts_with("${") {
            if let Some(close) = rest[2..].find('}') {
                let name = &rest[2..2 + close];
                let value = lookup(name).ok_or_else(|| {
                    ExecError::Reader(format!(
                        "environment variable {name:?} referenced in connection URI is not set"
                    ))
                })?;
                out.push_str(&value);
                index += 2 + close + 1;
                continue;
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        index += ch.len_utf8();
    }
    Ok(out)
}

impl Reader for UriReader {
    fn execute_sql(&self, sql: &str) -> ggsql::Result<DataFrame> {
        self.inner.execute_sql(sql)
    }

    fn execute_sql_cached(&self, sql: &str) -> ggsql::Result<DataFrame> {
        self.inner.execute_sql_cached(sql)
    }

    fn register(&self, name: &str, df: DataFrame, replace: bool) -> ggsql::Result<()> {
        self.inner.register(name, df, replace)
    }

    fn unregister(&self, name: &str) -> ggsql::Result<()> {
        self.inner.unregister(name)
    }

    fn execute(&self, query: &str) -> ggsql::Result<ResolvedSpec> {
        self.inner.execute(query)
    }

    fn dialect(&self) -> &dyn SqlDialect {
        self.inner.dialect()
    }

    fn materialize_table(
        &self,
        name: &str,
        column_aliases: &[String],
        body_sql: &str,
    ) -> ggsql::Result<()> {
        self.inner.materialize_table(name, column_aliases, body_sql)
    }

    fn caches_sources(&self) -> bool {
        self.inner.caches_sources()
    }

    fn clear_cache(&self) -> ggsql::Result<()> {
        self.inner.clear_cache()
    }
}

/// Owned/dyn-friendly reference wrapper so an [`Executor`] can borrow a
/// reader (e.g. in the renderer) without making `Executor` self-referential.
pub struct RefReader<'a, R: Reader>(pub &'a R);

impl<R: Reader> Reader for RefReader<'_, R> {
    fn execute_sql(&self, sql: &str) -> ggsql::Result<DataFrame> {
        self.0.execute_sql(sql)
    }

    fn execute_sql_cached(&self, sql: &str) -> ggsql::Result<DataFrame> {
        self.0.execute_sql_cached(sql)
    }

    fn register(&self, name: &str, df: DataFrame, replace: bool) -> ggsql::Result<()> {
        self.0.register(name, df, replace)
    }

    fn unregister(&self, name: &str) -> ggsql::Result<()> {
        self.0.unregister(name)
    }

    fn execute(&self, query: &str) -> ggsql::Result<ResolvedSpec> {
        self.0.execute(query)
    }

    fn dialect(&self) -> &dyn SqlDialect {
        self.0.dialect()
    }
}

pub struct Executor<R: Reader> {
    dashboard: Dashboard,
    warehouse: R,
    cache: SessionCache,
    extracts: BTreeMap<String, Extract>,
    placements: BTreeMap<String, Placement>,
    last_plan: Option<DashboardPlan>,
}

impl<R: Reader> Executor<R> {
    /// Build an executor owning the dashboard clone and the warehouse reader.
    pub fn from_owned(dashboard: Dashboard, warehouse: R) -> Result<Self, ExecError> {
        Ok(Self {
            dashboard,
            warehouse,
            cache: SessionCache::new()?,
            extracts: BTreeMap::new(),
            placements: BTreeMap::new(),
            last_plan: None,
        })
    }

    pub fn dashboard(&self) -> &Dashboard {
        &self.dashboard
    }

    pub fn warehouse(&self) -> &R {
        &self.warehouse
    }

    pub fn cache(&self) -> &SessionCache {
        &self.cache
    }

    pub fn extracts(&self) -> &BTreeMap<String, Extract> {
        &self.extracts
    }

    pub fn placements(&self) -> &BTreeMap<String, Placement> {
        &self.placements
    }

    pub fn last_plan(&self) -> Option<&DashboardPlan> {
        self.last_plan.as_ref()
    }

    pub fn explain(&self) -> String {
        self.last_plan
            .as_ref()
            .map(DashboardPlan::explain)
            .unwrap_or_default()
    }

    fn signals(&self) -> BTreeMap<String, ModelSignals> {
        self.dashboard
            .frontmatter
            .models
            .keys()
            .map(|model| {
                let extracted = self.extracts.contains_key(model);
                (model.clone(), self.cache.signals(model, extracted))
            })
            .collect()
    }

    /// Evaluate the planner for `change`, execute warehouse refreshes needed by
    /// the plan, materialize/publish cache+extracts and record placements.
    pub fn evaluate(
        &mut self,
        runtime: &Runtime,
        change: ChangeKind,
    ) -> Result<&DashboardPlan, ExecError> {
        let request = PlanRequest {
            change,
            signals: self.signals(),
        };
        let dashboard_plan = build_plan(&self.dashboard, &request)?;

        for model_plan in &dashboard_plan.models {
            self.placements
                .insert(model_plan.model.clone(), model_plan.placement);

            if model_plan.query_warehouse {
                let wants_cache = model_plan.materialize_cache || model_plan.publish_extract;
                if wants_cache {
                    let base_sql = runtime.render_model_base_sql(&model_plan.model)?;
                    let frame = self.warehouse.execute_sql(&base_sql)?;
                    // Extracts are served from the cache table locally, so
                    // materialize the cache entry whenever either is requested.
                    self.cache
                        .store(&model_plan.model, &frame, model_plan.ttl)?;
                    let policy = ModelPolicy::from_execution(
                        self.dashboard
                            .frontmatter
                            .models
                            .get(&model_plan.model)
                            .and_then(|model| model.execution.as_ref()),
                    )?;
                    let actual_stats = ModelStats {
                        rows: frame.height() as u64,
                        bytes: frame.inner().get_array_memory_size() as u64,
                    };
                    if model_plan.publish_extract && policy.fits_extract(Some(actual_stats)) {
                        let extract = Extract::from_dataframe(
                            &model_plan.model,
                            &frame,
                            &model_plan.extract_columns,
                        )?;
                        self.extracts.insert(model_plan.model.clone(), extract);
                    } else {
                        // Refreshed data no longer matches a previous extract,
                        // or the actual result exceeds the extract budget.
                        self.extracts.remove(&model_plan.model);
                    }
                } else {
                    // Warehouse refresh without cache/extract policy: drop any
                    // stale local copy so it cannot be used later.
                    self.cache.invalidate(&model_plan.model);
                    self.extracts.remove(&model_plan.model);
                }
            }
        }

        self.last_plan = Some(dashboard_plan);
        Ok(self.last_plan.as_ref().expect("plan was just set"))
    }

    /// Render and route a Plot/Table component query according to the latest
    /// plan: if all referenced models are served from cache/browser, use
    /// cache-table overrides and the session cache; otherwise run on warehouse.
    pub fn component_query(
        &self,
        runtime: &Runtime,
        component_id: &str,
    ) -> Result<ExecutionQuery, ExecError> {
        let template = runtime.component_query_source(component_id)?;
        let referenced_models = self.referenced_models(&template);
        let use_cache = self.can_use_cache(&referenced_models);

        if use_cache {
            let overrides = self.cache_overrides(&referenced_models);
            let sql = runtime.render_component_query_with_cache(component_id, &overrides)?;
            Ok(ExecutionQuery {
                sql,
                engine: Engine::Cache,
            })
        } else {
            let sql = runtime.render_component_query(component_id)?;
            Ok(ExecutionQuery {
                sql,
                engine: Engine::Warehouse,
            })
        }
    }

    /// Render and route a KPI metric query according to the latest plan.
    pub fn metric_query(
        &self,
        runtime: &Runtime,
        metric_name: &str,
    ) -> Result<ExecutionQuery, ExecError> {
        let Some(metric) = self.dashboard.frontmatter.metrics.get(metric_name) else {
            return Err(ExecError::Runtime(RuntimeError::UnknownMetric(
                metric_name.to_string(),
            )));
        };
        let Some(model) = metric
            .model
            .as_deref()
            .filter(|model| !model.trim().is_empty())
        else {
            return Err(ExecError::Runtime(RuntimeError::MetricMissingModel(
                metric_name.to_string(),
            )));
        };
        let models = BTreeSet::from([model.to_string()]);
        if self.can_use_cache(&models) {
            let overrides = self.cache_overrides(&models);
            let sql = runtime.render_metric_sql_with_cache(metric_name, &overrides)?;
            Ok(ExecutionQuery {
                sql,
                engine: Engine::Cache,
            })
        } else {
            let sql = runtime.render_metric_sql(metric_name)?;
            Ok(ExecutionQuery {
                sql,
                engine: Engine::Warehouse,
            })
        }
    }

    pub fn execute_resolved(&self, query: &ExecutionQuery) -> Result<ResolvedSpec, ExecError> {
        match query.engine {
            Engine::Cache => self.cache.reader().execute(&query.sql).map_err(Into::into),
            _ => self.warehouse.execute(&query.sql).map_err(Into::into),
        }
    }

    pub fn execute_sql_query(&self, query: &ExecutionQuery) -> Result<DataFrame, ExecError> {
        match query.engine {
            Engine::Cache => self
                .cache
                .reader()
                .execute_sql(&query.sql)
                .map_err(Into::into),
            _ => self.warehouse.execute_sql(&query.sql).map_err(Into::into),
        }
    }

    /// Execute SQL that always targets the warehouse (e.g. input choices).
    pub fn execute_warehouse_sql(&self, sql: &str) -> Result<DataFrame, ExecError> {
        self.warehouse.execute_sql(sql).map_err(Into::into)
    }

    fn referenced_models(&self, template: &str) -> BTreeSet<String> {
        let Ok(refs) = scan_refs(template) else {
            return BTreeSet::new();
        };
        refs.into_iter()
            .filter(|reference| {
                reference.kind == RefKind::Model
                    && self
                        .dashboard
                        .frontmatter
                        .models
                        .contains_key(&reference.name)
            })
            .map(|reference| reference.name)
            .collect()
    }

    fn can_use_cache(&self, models: &BTreeSet<String>) -> bool {
        !models.is_empty()
            && models.iter().all(|model| {
                matches!(
                    self.placements.get(model),
                    Some(Placement::Cache | Placement::Browser)
                ) && self.cache.table(model).is_some()
            })
    }

    fn cache_overrides(&self, models: &BTreeSet<String>) -> BTreeMap<String, String> {
        models
            .iter()
            .filter_map(|model| {
                self.cache
                    .table(model)
                    .map(|table| (model.clone(), table.to_string()))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use dash_pred::{Literal, Relation, SelectionValue};
    use dash_q2_adapter::parse_dashboard;

    use super::*;

    const QMD: &str = r#"---
title: "Retail"
sources:
  local: { reader: "sqlite://:memory:" }
dimensions:
  week: { from: "week" }
  region: { from: "region" }
params:
  region:
    type: select
    label: Region
    from: "SELECT DISTINCT region FROM fct_orders ORDER BY region"
    default: North
selections:
  region_pick:
    from: trend
    on: click
    dimensions: [region]
models:
  sales:
    sql: |
      SELECT week, region, category, revenue, order_id
      FROM fct_orders
    filter_by: [region_pick]
    execution:
      initial: warehouse
      interactions: auto
      materialize: session_cache
      ttl: 15m
      extract:
        max_rows: 100
        max_bytes: 1MB
        allow_browser: true
        columns: [week, region, category, revenue, order_id]
metrics:
  revenue:
    model: sales
    expr: "sum(revenue)"
    format: usd
    label: Revenue
---

## Row

```{ggsql}
#| id: trend
SELECT week, region, SUM(revenue) AS revenue FROM {{models.sales}}
GROUP BY week, region
VISUALISE week AS x, revenue AS y, region AS fill
DRAW bar
```

```{ggsql}
#| id: detail
SELECT region, category, SUM(revenue) AS revenue
FROM {{models.sales}}
GROUP BY region, category
TABULATE region, category, revenue
```

::: {.kpi metric="revenue" title="Revenue"}
:::
"#;

    fn memory_reader() -> SqliteReader {
        let reader = SqliteReader::from_connection_string("sqlite://:memory:").unwrap();
        reader
            .execute_sql(
                "CREATE TABLE fct_orders (week TEXT, region TEXT, category TEXT, order_id TEXT, revenue REAL)",
            )
            .unwrap();
        reader
            .execute_sql(
                "INSERT INTO fct_orders VALUES
                 ('2026-01-05','North','A','o1',100),
                 ('2026-01-05','North','B','o2',50),
                 ('2026-01-12','North','A','o3',200),
                 ('2026-01-12','South','A','o4',75),
                 ('2026-01-19','South','B','o5',125)",
            )
            .unwrap();
        reader
    }

    fn north_selection() -> SelectionValue {
        SelectionValue::Tuples(
            Relation::new(
                vec!["region".into()],
                vec![vec![Literal::String("North".into())]],
            )
            .unwrap(),
        )
    }

    #[test]
    fn initial_plan_materializes_cache_and_publishes_extract() {
        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        let reader = memory_reader();
        let runtime = Runtime::new(dashboard.clone());
        let mut executor = Executor::new(&dashboard, &reader).unwrap();

        let plan = executor.evaluate(&runtime, ChangeKind::Initial).unwrap();
        let model_plan = plan.model("sales").unwrap();
        assert_eq!(model_plan.placement, Placement::Warehouse);
        assert!(model_plan.query_warehouse);
        assert!(model_plan.materialize_cache);
        assert!(model_plan.publish_extract);
        assert_eq!(
            model_plan.extract_columns,
            vec!["week", "region", "category", "revenue", "order_id"]
        );

        assert!(executor.cache().has("sales"));
        assert_eq!(executor.cache().stats("sales").unwrap().rows, 5);
        let extract = executor.extracts().get("sales").expect("extract published");
        assert_eq!(extract.row_count, 5);
        assert_eq!(extract.columns.len(), 5);
        assert!(executor.explain().contains("sales: warehouse"));
    }

    #[test]
    fn selection_runs_on_browser_extract_and_cache_table() {
        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        let reader = memory_reader();
        let mut runtime = Runtime::new(dashboard.clone());
        runtime
            .set_selection("region_pick", north_selection())
            .unwrap();
        let mut executor = Executor::new(&dashboard, &reader).unwrap();
        executor.evaluate(&runtime, ChangeKind::Initial).unwrap();

        let plan = executor.evaluate(&runtime, ChangeKind::Selection).unwrap();
        let model_plan = plan.model("sales").unwrap();
        assert_eq!(model_plan.placement, Placement::Browser);
        assert!(!model_plan.query_warehouse);
        assert!(!model_plan.escalated);

        // Metric is computed on the local cache table with the selection applied.
        let metric_query = executor.metric_query(&runtime, "revenue").unwrap();
        assert_eq!(metric_query.engine, Engine::Cache);
        assert!(metric_query.sql.contains("dash_cache_sales"));
        let frame = executor.execute_sql_query(&metric_query).unwrap();
        let value = value_to_string(&frame.get_columns()[0], 0);
        assert_eq!(value, "350");

        // Plot/table queries also run on the cache engine.
        let detail_query = executor.component_query(&runtime, "detail").unwrap();
        assert_eq!(detail_query.engine, Engine::Cache);
        assert!(detail_query.sql.contains("dash_cache_sales"));
        assert!(executor.execute_resolved(&detail_query).is_ok());

        // Source component keeps unfiltered context on the cache too.
        let trend_query = executor.component_query(&runtime, "trend").unwrap();
        assert_eq!(trend_query.engine, Engine::Cache);
        assert!(!trend_query.sql.contains("_dash_base"));
    }

    #[test]
    fn parameter_change_refreshes_warehouse_and_invalidates_stale_cache() {
        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        let reader = memory_reader();
        let mut runtime = Runtime::new(dashboard.clone());
        let mut executor = Executor::new(&dashboard, &reader).unwrap();
        executor.evaluate(&runtime, ChangeKind::Initial).unwrap();

        runtime
            .set_param("region", serde_json::json!("South"))
            .unwrap();
        let plan = executor.evaluate(&runtime, ChangeKind::Parameter).unwrap();
        let model_plan = plan.model("sales").unwrap();
        assert_eq!(model_plan.placement, Placement::Warehouse);
        assert!(model_plan.query_warehouse);
        assert!(!model_plan.escalated);
        // Refreshed from warehouse and re-published.
        assert!(executor.cache().has("sales"));
        assert!(executor.extracts().contains_key("sales"));
        assert!(executor.explain().contains("parameter change"));
    }

    #[test]
    fn no_policy_escalates_selection_to_warehouse() {
        let mut dashboard = parse_dashboard(QMD).expect("qmd parses");
        dashboard
            .frontmatter
            .models
            .get_mut("sales")
            .unwrap()
            .execution = None;
        let reader = memory_reader();
        let mut runtime = Runtime::new(dashboard.clone());
        runtime
            .set_selection("region_pick", north_selection())
            .unwrap();
        let mut executor = Executor::new(&dashboard, &reader).unwrap();
        executor.evaluate(&runtime, ChangeKind::Initial).unwrap();
        assert!(!executor.cache().has("sales"));

        let plan = executor.evaluate(&runtime, ChangeKind::Selection).unwrap();
        let model_plan = plan.model("sales").unwrap();
        assert_eq!(model_plan.placement, Placement::Warehouse);
        assert!(model_plan.query_warehouse);
        assert!(model_plan.escalated);

        let metric_query = executor.metric_query(&runtime, "revenue").unwrap();
        assert_eq!(metric_query.engine, Engine::Warehouse);
        let frame = executor.execute_sql_query(&metric_query).unwrap();
        assert_eq!(value_to_string(&frame.get_columns()[0], 0), "350");
    }

    #[test]
    fn environment_placeholders_expand() {
        let lookup = |name: &str| match name {
            "HOST" => Some("example.com".to_string()),
            "TOKEN" => Some("s3cr3t".to_string()),
            _ => None,
        };
        let expanded = expand_env_with(
            "databricks://token:${TOKEN}@${HOST}/sql/1.0/warehouses/abc?catalog=main",
            lookup,
        )
        .unwrap();
        assert_eq!(
            expanded,
            "databricks://token:s3cr3t@example.com/sql/1.0/warehouses/abc?catalog=main"
        );
        let err = expand_env_with("postgres://${MISSING}@host/db", lookup).unwrap_err();
        assert!(err.to_string().contains("MISSING"));
    }

    #[test]
    fn dialect_delegates_to_ggsql_dialects() {
        use dash_pred::{Literal, Predicate, SqlDialect as _};
        use ggsql::reader::dialects::{
            AnsiDialect as GgsqlAnsiDialect, DatabricksDialect, MssqlDialect, MySqlDialect,
            SnowflakeDialect, SqliteDialect as GgsqlSqliteDialect,
        };

        let dialects: [&dyn SqlDialect; 6] = [
            &GgsqlAnsiDialect,
            &DatabricksDialect,
            &MssqlDialect,
            &MySqlDialect,
            &SnowflakeDialect,
            &GgsqlSqliteDialect,
        ];
        let ident_probe = "a`b\"c]d e";
        let literal_probe = "a\\b'c\"d\ne";
        for dialect in dialects {
            let adapted = dialect_from_sql_dialect(dialect);
            assert_eq!(
                adapted.quote_ident(ident_probe),
                dialect.quote_ident(ident_probe)
            );
            assert_eq!(
                adapted.sql_string_literal(literal_probe),
                dialect.sql_string_literal(literal_probe)
            );
            assert_eq!(
                adapted.sql_boolean_literal(true),
                dialect.sql_boolean_literal(true)
            );
            assert_eq!(
                adapted.sql_boolean_literal(false),
                dialect.sql_boolean_literal(false)
            );
        }

        let databricks = dialect_from_sql_dialect(&DatabricksDialect);
        let predicate = Predicate::eq("region", Literal::String("O'Hare".into()));
        assert_eq!(
            predicate.render_sql(&databricks),
            format!(
                "(region = {})",
                DatabricksDialect.sql_string_literal("O'Hare")
            )
        );
        assert_eq!(
            databricks.quote_ident("_dash_base"),
            DatabricksDialect.quote_ident("_dash_base")
        );

        let sqlite = SqliteReader::from_connection_string("sqlite://:memory:").unwrap();
        assert_eq!(
            dialect_for_reader(&sqlite).as_ggsql().quote_ident("a"),
            GgsqlSqliteDialect.quote_ident("a")
        );

        let reader = open_uri_reader("sqlite://:memory:").unwrap();
        assert_eq!(
            reader.sql_dialect().quote_ident("a"),
            GgsqlSqliteDialect.quote_ident("a")
        );
    }

    #[test]
    fn opens_sqlite_reader_from_uri() {
        let reader = open_uri_reader("sqlite://:memory:").unwrap();
        reader.execute_sql("CREATE TABLE t (x INTEGER)").unwrap();
        reader.execute_sql("INSERT INTO t VALUES (1), (2)").unwrap();
        let frame = reader.execute_sql("SELECT SUM(x) AS total FROM t").unwrap();
        assert_eq!(
            ggsql::array_util::value_to_string(&frame.get_columns()[0], 0),
            "3"
        );
    }

    #[test]
    fn extract_projects_requested_columns() {
        let reader = memory_reader();
        let df = reader
            .execute_sql("SELECT week, region, revenue FROM fct_orders LIMIT 2")
            .unwrap();
        let extract =
            Extract::from_dataframe("sales", &df, &["week".to_string(), "revenue".to_string()])
                .unwrap();
        assert_eq!(extract.columns, vec!["week", "revenue"]);
        assert_eq!(extract.row_count, 2);
        assert_eq!(extract.rows[0][0], "2026-01-05");
    }
}

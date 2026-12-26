//! Execution coordinator tying `dash-plan` to `dash-runtime` and a ggsql
//! reader: evaluates the plan, materializes base models into a session cache
//! and browser extracts, and routes component/metric queries to the selected
//! engine.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
use ggsql::reader::{
    ColumnInfo, DialectRef, Reader, ResolvedSpec, SqlDialect, SqliteReader, TableInfo,
};
use serde::Serialize;

mod sqlite_compat;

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
    #[error("operation cancelled")]
    Cancelled,
}

impl From<ggsql::GgsqlError> for ExecError {
    fn from(error: ggsql::GgsqlError) -> Self {
        ExecError::Ggsql(error.to_string())
    }
}

/// Default byte budget for materialized model cache tables (256 MiB).
pub const DEFAULT_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct CacheEntry {
    pub table: String,
    pub stats: ModelStats,
    pub inserted_at: Instant,
    pub ttl: Option<Duration>,
    last_used: Cell<Instant>,
}

impl CacheEntry {
    pub fn is_fresh(&self) -> bool {
        self.ttl
            .map(|ttl| self.inserted_at.elapsed() <= ttl)
            .unwrap_or(true)
    }

    fn touch(&self) {
        self.last_used.set(Instant::now());
    }

    fn last_used(&self) -> Instant {
        self.last_used.get()
    }
}

fn cache_budget_from_env() -> u64 {
    std::env::var("DASH_CACHE_MAX_BYTES")
        .ok()
        .and_then(|raw| {
            let trimmed = raw.trim();
            trimmed
                .parse::<u64>()
                .ok()
                .or_else(|| dash_plan::parse_byte_size(trimmed).ok())
        })
        .filter(|bytes| *bytes > 0)
        .unwrap_or(DEFAULT_CACHE_MAX_BYTES)
}

/// In-memory SQLite session cache with TTL expiry and an LRU byte budget.
/// Cached model results are stored as tables so filtered queries can be
/// answered locally without hitting the warehouse.
pub struct SessionCache {
    reader: SqliteReader,
    entries: BTreeMap<String, CacheEntry>,
    max_bytes: u64,
    evictions: u64,
    skipped_stores: u64,
}

impl SessionCache {
    pub fn new() -> Result<Self, ExecError> {
        Self::with_budget(cache_budget_from_env())
    }

    /// Create a cache with an explicit byte budget.
    pub fn with_budget(max_bytes: u64) -> Result<Self, ExecError> {
        let reader = SqliteReader::from_connection_string("sqlite://:memory:")
            .map_err(|err| ExecError::Cache(err.to_string()))?;
        Ok(Self {
            reader,
            entries: BTreeMap::new(),
            max_bytes,
            evictions: 0,
            skipped_stores: 0,
        })
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    pub fn total_bytes(&self) -> u64 {
        self.entries.values().map(|entry| entry.stats.bytes).sum()
    }

    pub fn evictions(&self) -> u64 {
        self.evictions
    }

    pub fn skipped_stores(&self) -> u64 {
        self.skipped_stores
    }

    /// Store `frame` for `model`. Expired entries are purged and least
    /// recently used entries are evicted until the frame fits the byte
    /// budget. Returns `Ok(false)` when the frame alone exceeds the budget
    /// (the model is left uncached).
    pub fn store(
        &mut self,
        model: &str,
        frame: &DataFrame,
        ttl: Option<Duration>,
    ) -> Result<bool, ExecError> {
        self.purge_expired();
        let bytes = frame.inner().get_array_memory_size() as u64;
        self.invalidate(model);
        if bytes > self.max_bytes {
            self.skipped_stores += 1;
            return Ok(false);
        }
        while self.total_bytes().saturating_add(bytes) > self.max_bytes {
            let Some(victim) = self
                .entries
                .iter()
                .min_by(|(_, left), (_, right)| left.last_used().cmp(&right.last_used()))
                .map(|(name, _)| name.clone())
            else {
                break;
            };
            self.invalidate(&victim);
            self.evictions += 1;
        }
        let table = format!("dash_cache_{}", sanitize_table_name(model));
        self.reader
            .register(&table, frame.clone(), true)
            .map_err(|err| ExecError::Cache(err.to_string()))?;
        let rows = frame.height() as u64;
        let now = Instant::now();
        self.entries.insert(
            model.to_string(),
            CacheEntry {
                table,
                stats: ModelStats { rows, bytes },
                inserted_at: now,
                ttl,
                last_used: Cell::new(now),
            },
        );
        Ok(true)
    }

    pub fn invalidate(&mut self, model: &str) {
        if let Some(entry) = self.entries.remove(model) {
            let _ = self.reader.unregister(&entry.table);
        }
    }

    /// Remove every expired entry and return the removed model names.
    pub fn purge_expired(&mut self) -> Vec<String> {
        let expired: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| !entry.is_fresh())
            .map(|(name, _)| name.clone())
            .collect();
        for model in &expired {
            self.invalidate(model);
        }
        expired
    }

    pub fn entry(&self, model: &str) -> Option<&CacheEntry> {
        self.entries.get(model)
    }

    pub fn has(&self, model: &str) -> bool {
        self.entries.contains_key(model)
    }

    /// The fresh cache table for `model`, touching its LRU timestamp.
    pub fn table(&self, model: &str) -> Option<&str> {
        let entry = self.entries.get(model)?;
        if !entry.is_fresh() {
            return None;
        }
        entry.touch();
        Some(entry.table.as_str())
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

/// Cooperative cancellation token checked by the executor between query
/// steps. ggsql readers do not expose driver-side cancellation yet, so an
/// in-flight query cannot be interrupted mid-call; completed work after the
/// token is set is discarded.
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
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
/// identifier quoting lives in ggsql; `q2dash` only forwards calls.
#[derive(Clone, Copy)]
pub struct GgsqlDialect {
    dialect: DialectRef,
    /// Canonical ggsql registry scheme (e.g. `sqlite`, `postgres`).
    scheme: &'static str,
}

impl fmt::Debug for GgsqlDialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("GgsqlDialect")
            .field(&self.dialect.quote_ident("name"))
            .finish()
    }
}

impl GgsqlDialect {
    /// The underlying ggsql dialect reference.
    pub fn as_ggsql(self) -> DialectRef {
        self.dialect
    }

    /// Canonical registry scheme for this dialect.
    pub fn scheme(self) -> &'static str {
        self.scheme
    }
}

impl dash_pred::SqlDialect for GgsqlDialect {
    fn quote_ident(&self, ident: &str) -> String {
        self.dialect.quote_ident(ident)
    }

    fn sql_string_literal(&self, value: &str) -> String {
        self.dialect.sql_string_literal(value)
    }

    fn sql_boolean_literal(&self, value: bool) -> String {
        self.dialect.sql_boolean_literal(value)
    }

    fn string_agg(
        &self,
        expr: &str,
        separator: &str,
        distinct: bool,
        order: &str,
    ) -> Result<String, String> {
        let sep = self.dialect.sql_string_literal(separator);
        let order_clause = match order {
            "asc" => format!(" ORDER BY {expr} ASC"),
            "desc" => format!(" ORDER BY {expr} DESC"),
            _ => String::new(),
        };
        match self.scheme {
            "sqlite" => {
                if distinct {
                    let base = format!("GROUP_CONCAT(DISTINCT {expr})");
                    if separator == "," {
                        Ok(base)
                    } else if separator.contains(',') {
                        Err(
                            "concat with distinct and a separator containing ',' is not supported on SQLite"
                                .to_string(),
                        )
                    } else {
                        Ok(format!("REPLACE({base}, ',', {sep})"))
                    }
                } else {
                    Ok(format!("GROUP_CONCAT({expr}, {sep})"))
                }
            }
            "postgres" | "postgresql" | "redshift" | "duckdb" => {
                let distinct_kw = if distinct { "DISTINCT " } else { "" };
                Ok(format!(
                    "STRING_AGG({distinct_kw}{expr}, {sep}{order_clause})"
                ))
            }
            "databricks" | "spark" => {
                if distinct {
                    if order == "none" {
                        Ok(format!("array_join(collect_set({expr}), {sep})"))
                    } else if order == "desc" {
                        Ok(format!(
                            "array_join(reverse(array_sort(collect_set({expr}))), {sep})"
                        ))
                    } else {
                        Ok(format!(
                            "array_join(array_sort(collect_set({expr})), {sep})"
                        ))
                    }
                } else if order == "none" {
                    Ok(format!("array_join(collect_list({expr}), {sep})"))
                } else if order == "desc" {
                    Ok(format!(
                        "array_join(reverse(array_sort(collect_list({expr}))), {sep})"
                    ))
                } else {
                    Ok(format!(
                        "array_join(array_sort(collect_list({expr})), {sep})"
                    ))
                }
            }
            "bigquery" => {
                let distinct_kw = if distinct { "DISTINCT " } else { "" };
                Ok(format!(
                    "STRING_AGG({distinct_kw}CAST({expr} AS STRING), {sep}{order_clause})"
                ))
            }
            "snowflake" => {
                let distinct_kw = if distinct { "DISTINCT " } else { "" };
                let within = if order == "none" {
                    String::new()
                } else {
                    let direction = if order == "desc" { "DESC" } else { "ASC" };
                    format!(" WITHIN GROUP (ORDER BY {expr} {direction})")
                };
                Ok(format!("LISTAGG({distinct_kw}{expr}, {sep}){within}"))
            }
            "trino" | "presto" | "athena" => {
                let base = if distinct {
                    format!("array_sort(array_distinct(array_agg({expr})))")
                } else if order == "none" {
                    format!("array_agg({expr})")
                } else {
                    format!("array_sort(array_agg({expr}))")
                };
                if distinct && order == "desc" {
                    Ok(format!("array_join(reverse({base}), {sep})"))
                } else {
                    Ok(format!("array_join({base}, {sep})"))
                }
            }
            "mysql" | "mariadb" => {
                let distinct_kw = if distinct { "DISTINCT " } else { "" };
                Ok(format!(
                    "GROUP_CONCAT({distinct_kw}{expr}{order_clause} SEPARATOR {sep})"
                ))
            }
            _ => Err(format!(
                "concat aggregation is not supported by the {} dialect",
                self.scheme
            )),
        }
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
        && a.sql_limit("SELECT 1", 1) == b.sql_limit("SELECT 1", 1)
        && a.sql_limit_wraps_query() == b.sql_limit_wraps_query()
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
        .map(|entry| (entry.scheme, entry.dialect()));
    for (scheme, candidate) in registry {
        if same_rendering(candidate, dialect) {
            return GgsqlDialect {
                dialect: candidate,
                scheme,
            };
        }
    }
    if same_rendering(ansi_dialect(), dialect) {
        return GgsqlDialect {
            dialect: ansi_dialect(),
            scheme: "ansi",
        };
    }
    GgsqlDialect {
        dialect: ansi_dialect(),
        scheme: "ansi",
    }
}

/// Choose the ggsql dialect for a reader.
pub fn dialect_for_reader<R: Reader + ?Sized>(reader: &R) -> GgsqlDialect {
    dialect_from_sql_dialect(reader.dialect())
}

pub struct UriReader {
    inner: Box<dyn Reader + Send>,
    dialect: GgsqlDialect,
    dialect_override: Option<DialectRef>,
}

impl UriReader {
    /// Open a reader from a ggsql connection string. `${VAR}` placeholders are
    /// expanded from the process environment.
    pub fn open(uri: &str) -> Result<Self, ExecError> {
        Self::open_with_env(uri, &BTreeMap::new())
    }

    /// Open a reader expanding `${VAR}` placeholders from `credentials` first
    /// and the process environment second. Used by per-viewer targets (Shiny)
    /// so each session can use its own warehouse token.
    pub fn open_with_env(
        uri: &str,
        credentials: &BTreeMap<String, String>,
    ) -> Result<Self, ExecError> {
        let expanded = expand_env_with(uri, |name| {
            credentials
                .get(name)
                .cloned()
                .or_else(|| std::env::var(name).ok())
        })?;
        let inner = reader_from_uri(&expanded).map_err(|err| ExecError::Reader(err.to_string()))?;
        let sqlite = same_rendering(inner.dialect(), &ggsql::reader::dialects::SqliteDialect);
        let (dialect, dialect_override) = if sqlite {
            (
                GgsqlDialect {
                    dialect: sqlite_compat::dialect_ref(),
                    scheme: "sqlite",
                },
                Some(sqlite_compat::dialect_ref()),
            )
        } else {
            (dialect_from_sql_dialect(inner.dialect()), None)
        };
        Ok(Self {
            inner,
            dialect,
            dialect_override,
        })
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
    open_dashboard_reader_with_env(dashboard, &BTreeMap::new())
}

/// Open the first declared source with per-viewer credential placeholders.
pub fn open_dashboard_reader_with_env(
    dashboard: &Dashboard,
    credentials: &BTreeMap<String, String>,
) -> Result<UriReader, ExecError> {
    let uri = dashboard
        .frontmatter
        .sources
        .values()
        .next()
        .map(|source| source.ggsql_uri.as_str())
        .unwrap_or("sqlite://:memory:");
    UriReader::open_with_env(uri, credentials)
}

fn expand_env_with<F>(uri: &str, lookup: F) -> Result<String, ExecError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = String::with_capacity(uri.len());
    let mut index = 0;
    while index < uri.len() {
        let rest = &uri[index..];
        if rest.starts_with("${")
            && let Some(close) = rest[2..].find('}')
        {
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
        // Run through this wrapper so ggsql sees `self.dialect()` (including
        // the SQLite compatibility shim) instead of the inner reader's dialect.
        ggsql::reader::execute_with_reader(self, query)
    }

    fn dialect(&self) -> &dyn SqlDialect {
        match self.dialect_override {
            Some(dialect) => dialect,
            None => self.inner.dialect(),
        }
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

    fn list_catalogs(&self) -> ggsql::Result<Vec<String>> {
        self.inner.list_catalogs()
    }

    fn list_schemas(&self, catalog: &str) -> ggsql::Result<Vec<String>> {
        self.inner.list_schemas(catalog)
    }

    fn list_tables(&self, catalog: &str, schema: &str) -> ggsql::Result<Vec<TableInfo>> {
        self.inner.list_tables(catalog, schema)
    }

    fn list_columns(
        &self,
        catalog: &str,
        schema: &str,
        table: &str,
    ) -> ggsql::Result<Vec<ColumnInfo>> {
        self.inner.list_columns(catalog, schema, table)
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

    fn list_catalogs(&self) -> ggsql::Result<Vec<String>> {
        self.0.list_catalogs()
    }

    fn list_schemas(&self, catalog: &str) -> ggsql::Result<Vec<String>> {
        self.0.list_schemas(catalog)
    }

    fn list_tables(&self, catalog: &str, schema: &str) -> ggsql::Result<Vec<TableInfo>> {
        self.0.list_tables(catalog, schema)
    }

    fn list_columns(
        &self,
        catalog: &str,
        schema: &str,
        table: &str,
    ) -> ggsql::Result<Vec<ColumnInfo>> {
        self.0.list_columns(catalog, schema, table)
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

    /// Consume the executor and return the underlying warehouse reader (used
    /// to share a reader across independent server sessions).
    pub fn into_warehouse(self) -> R {
        self.warehouse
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

    /// Probe `COUNT(*)` plus a zero-row schema query to estimate a model's
    /// result size before the first full load, so the planner can decide
    /// whether a browser extract fits its budget. Returns `None` when the
    /// count query fails or returns no numeric value.
    pub fn probe_model_stats(
        &self,
        runtime: &Runtime,
        model: &str,
    ) -> Result<Option<ModelStats>, ExecError> {
        let base_sql = runtime.render_model_base_sql(model)?;
        let base_sql = base_sql.trim().trim_end_matches(';').trim();
        let dialect = runtime.dialect();
        let stats_alias = dialect.quote_ident("__dash_stats");
        let count_sql = format!(
            "SELECT COUNT(*) AS {} FROM ({base_sql}) AS {stats_alias}",
            dialect.quote_ident("__dash_rows")
        );
        let count_frame = match self.warehouse.execute_sql(&count_sql) {
            Ok(frame) => frame,
            Err(_) => return Ok(None),
        };
        let column_names = count_frame.get_column_names();
        let Some(first) = column_names.first() else {
            return Ok(None);
        };
        let Ok(column) = count_frame.column(first) else {
            return Ok(None);
        };
        let Ok(rows) = value_to_string(column, 0).trim().parse::<u64>() else {
            return Ok(None);
        };
        let probe_sql = format!("SELECT * FROM ({base_sql}) AS {stats_alias} WHERE 1 = 0");
        let columns = self
            .warehouse
            .execute_sql(&probe_sql)
            .map(|frame| frame.width().max(1) as u64)
            .unwrap_or(1);
        // Cheap row-width estimate; actual memory is verified again when the
        // frame is materialized/published.
        const ESTIMATED_BYTES_PER_COLUMN: u64 = 64;
        Ok(Some(ModelStats {
            rows,
            bytes: rows
                .saturating_mul(columns)
                .saturating_mul(ESTIMATED_BYTES_PER_COLUMN),
        }))
    }

    fn probe_missing_stats(
        &self,
        runtime: &Runtime,
        signals: &mut BTreeMap<String, ModelSignals>,
        cancel: Option<&CancelToken>,
    ) -> Result<(), ExecError> {
        let names: Vec<String> = self.dashboard.frontmatter.models.keys().cloned().collect();
        for name in names {
            let Some(model) = self.dashboard.frontmatter.models.get(&name) else {
                continue;
            };
            let policy = ModelPolicy::from_execution(model.execution.as_ref())?;
            if !policy.extract_allowed() {
                continue;
            }
            let needs_stats = signals
                .get(&name)
                .map(|signal| signal.stats.is_none())
                .unwrap_or(true);
            if !needs_stats {
                continue;
            }
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(ExecError::Cancelled);
            }
            if let Some(stats) = self.probe_model_stats(runtime, &name)?
                && let Some(signal) = signals.get_mut(&name)
            {
                signal.stats = Some(stats);
            }
        }
        Ok(())
    }

    /// Evaluate the planner for `change`, execute warehouse refreshes needed by
    /// the plan, materialize/publish cache+extracts and record placements.
    pub fn evaluate(
        &mut self,
        runtime: &Runtime,
        change: ChangeKind,
    ) -> Result<&DashboardPlan, ExecError> {
        self.evaluate_with_cancel(runtime, change, None)
    }

    /// Like [`evaluate`](Self::evaluate), but stops between query steps when
    /// `cancel` is set.
    pub fn evaluate_cancellable(
        &mut self,
        runtime: &Runtime,
        change: ChangeKind,
        cancel: &CancelToken,
    ) -> Result<&DashboardPlan, ExecError> {
        self.evaluate_with_cancel(runtime, change, Some(cancel))
    }

    fn evaluate_with_cancel(
        &mut self,
        runtime: &Runtime,
        change: ChangeKind,
        cancel: Option<&CancelToken>,
    ) -> Result<&DashboardPlan, ExecError> {
        for expired_model in self.cache.purge_expired() {
            self.extracts.remove(&expired_model);
        }
        let mut signals = self.signals();
        self.probe_missing_stats(runtime, &mut signals, cancel)?;
        let request = PlanRequest { change, signals };
        let dashboard_plan = build_plan(&self.dashboard, &request)?;

        for model_plan in &dashboard_plan.models {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(ExecError::Cancelled);
            }
            self.placements
                .insert(model_plan.model.clone(), model_plan.placement);

            if model_plan.query_warehouse {
                let wants_cache = model_plan.materialize_cache || model_plan.publish_extract;
                if wants_cache {
                    let base_sql = runtime.render_model_base_sql(&model_plan.model)?;
                    let frame = self.warehouse.execute_sql(&base_sql)?;
                    if cancel.is_some_and(CancelToken::is_cancelled) {
                        return Err(ExecError::Cancelled);
                    }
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

        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(ExecError::Cancelled);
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

    /// Like [`execute_sql_query`](Self::execute_sql_query), but asks the
    /// backend for at most `max_rows + 1` rows so callers can detect a cap
    /// overflow without materialising the whole result.
    pub fn execute_sql_query_limited(
        &self,
        query: &ExecutionQuery,
        max_rows: usize,
    ) -> Result<DataFrame, ExecError> {
        let limit = max_rows.saturating_add(1);
        match query.engine {
            Engine::Cache => {
                let reader = self.cache.reader();
                let sql = reader.dialect().sql_limit(&query.sql, limit);
                reader.execute_sql(&sql).map_err(Into::into)
            }
            _ => {
                let sql = self.warehouse.dialect().sql_limit(&query.sql, limit);
                self.warehouse.execute_sql(&sql).map_err(Into::into)
            }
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
                ) && self.cache.is_fresh(model)
                    && self.cache.table(model).is_some()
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
  local: { ggsql_uri: "sqlite://:memory:" }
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
    fn uri_reader_forwards_metadata_calls() {
        let reader = open_uri_reader("sqlite://:memory:").unwrap();
        reader
            .execute_sql("CREATE TABLE t (a INTEGER, b TEXT)")
            .unwrap();
        assert!(reader.list_catalogs().unwrap().is_empty());
        let tables = reader.list_tables("", "").unwrap();
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].name, "t");
        let columns = reader.list_columns("", "", "t").unwrap();
        let names: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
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

    #[test]
    fn cache_evicts_least_recently_used_and_skips_oversized_frames() {
        let reader = memory_reader();
        let frame = reader.execute_sql("SELECT 1 AS x, 'abc' AS y").unwrap();
        let bytes = frame.inner().get_array_memory_size() as u64;
        assert!(bytes > 0);

        let mut cache = SessionCache::with_budget(bytes * 2).unwrap();
        assert!(cache.store("a", &frame, None).unwrap());
        assert!(cache.store("b", &frame, None).unwrap());
        // Touch `a`, making `b` the least recently used entry.
        assert!(cache.table("a").is_some());
        assert!(cache.store("c", &frame, None).unwrap());
        assert!(cache.has("a") && cache.has("c"));
        assert!(!cache.has("b"), "LRU entry should be evicted");
        assert!(cache.evictions() >= 1);
        assert!(cache.total_bytes() <= cache.max_bytes());
        assert!(cache.table("b").is_none());

        let mut tiny = SessionCache::with_budget(bytes - 1).unwrap();
        assert!(!tiny.store("a", &frame, None).unwrap());
        assert!(!tiny.has("a"));
        assert_eq!(tiny.skipped_stores(), 1);
    }

    #[test]
    fn expired_cache_entries_are_purged_and_ignored() {
        let reader = memory_reader();
        let frame = reader.execute_sql("SELECT 1 AS x").unwrap();
        let mut cache = SessionCache::with_budget(u64::MAX).unwrap();
        assert!(
            cache
                .store("sales", &frame, Some(Duration::from_millis(1)))
                .unwrap()
        );
        std::thread::sleep(Duration::from_millis(8));
        assert!(!cache.is_fresh("sales"));
        assert!(cache.table("sales").is_none(), "stale table is not usable");
        assert_eq!(cache.purge_expired(), vec!["sales".to_string()]);
        assert!(!cache.has("sales"), "expired entry is purged");
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn executor_enforces_ttl_before_using_cache() {
        let mut dashboard = parse_dashboard(QMD).expect("qmd parses");
        dashboard
            .frontmatter
            .models
            .get_mut("sales")
            .unwrap()
            .execution
            .as_mut()
            .unwrap()
            .ttl = Some("500ms".into());
        let reader = memory_reader();
        let runtime = Runtime::new(dashboard.clone());
        let mut executor = Executor::new(&dashboard, &reader).unwrap();
        executor.evaluate(&runtime, ChangeKind::Initial).unwrap();
        // Selection planning can use the fresh cache/extract.
        executor.evaluate(&runtime, ChangeKind::Selection).unwrap();
        assert_eq!(
            executor.component_query(&runtime, "trend").unwrap().engine,
            Engine::Cache
        );

        std::thread::sleep(Duration::from_millis(600));
        // Stale cache is not used even before re-evaluation.
        assert_eq!(
            executor.component_query(&runtime, "trend").unwrap().engine,
            Engine::Warehouse
        );
        let plan = executor.evaluate(&runtime, ChangeKind::Selection).unwrap();
        assert!(
            plan.model("sales").unwrap().query_warehouse,
            "stale cache must escalate to warehouse"
        );
        assert!(executor.cache().is_fresh("sales"));
        executor.evaluate(&runtime, ChangeKind::Selection).unwrap();
        assert_eq!(
            executor.component_query(&runtime, "trend").unwrap().engine,
            Engine::Cache
        );
    }

    struct CountingReader {
        inner: SqliteReader,
        stats_queries: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Reader for CountingReader {
        fn execute_sql(&self, sql: &str) -> ggsql::Result<DataFrame> {
            if sql.to_ascii_uppercase().contains("COUNT(*)") {
                self.stats_queries
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            self.inner.execute_sql(sql)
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
    }

    #[test]
    fn stats_probe_runs_before_first_load_and_feeds_the_planner() {
        let mut dashboard = parse_dashboard(QMD).expect("qmd parses");
        let extract_policy = dashboard
            .frontmatter
            .models
            .get_mut("sales")
            .unwrap()
            .execution
            .as_mut()
            .unwrap()
            .extract
            .as_mut()
            .unwrap();
        extract_policy.max_rows = Some(2);
        let runtime = Runtime::new(dashboard.clone());
        let stats_queries = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reader = CountingReader {
            inner: memory_reader(),
            stats_queries: stats_queries.clone(),
        };
        let mut executor = Executor::from_owned(dashboard.clone(), reader).unwrap();
        let stats = executor
            .probe_model_stats(&runtime, "sales")
            .unwrap()
            .expect("stats probe returns an estimate");
        assert_eq!(stats.rows, 5);
        assert!(stats.bytes > 0);

        let plan = executor.evaluate(&runtime, ChangeKind::Initial).unwrap();
        assert!(
            stats_queries.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "probe_model_stats + evaluate initial should issue a COUNT(*) probe"
        );
        // 5 rows > max_rows 2, so the planner skips the extract before load.
        let model_plan = plan.model("sales").unwrap();
        assert!(model_plan.materialize_cache);
        assert!(!model_plan.publish_extract);
        assert!(!executor.extracts().contains_key("sales"));
        assert!(executor.cache().has("sales"));
    }

    #[test]
    fn cancelled_evaluation_stops_before_querying_or_caching() {
        let dashboard = parse_dashboard(QMD).expect("qmd parses");
        let runtime = Runtime::new(dashboard.clone());
        let reader = memory_reader();
        let mut executor = Executor::from_owned(
            dashboard,
            CountingReader {
                inner: reader,
                stats_queries: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            },
        )
        .unwrap();
        let token = CancelToken::new();
        token.clone().cancel();
        let err = executor
            .evaluate_cancellable(&runtime, ChangeKind::Initial, &token)
            .unwrap_err();
        assert!(matches!(err, ExecError::Cancelled), "err: {err}");
        assert!(!executor.cache().has("sales"));
        assert!(executor.extracts().is_empty());
        assert!(executor.last_plan().is_none());
    }

    #[test]
    fn credentials_override_uri_placeholders_per_session() {
        let mut credentials = BTreeMap::new();
        credentials.insert("DB_PATH".to_string(), ":memory:".to_string());
        let reader = UriReader::open_with_env("sqlite://${DB_PATH}", &credentials).unwrap();
        reader.execute_sql("CREATE TABLE t (x INTEGER)").unwrap();
        reader.execute_sql("INSERT INTO t VALUES (42)").unwrap();
        let frame = reader.execute_sql("SELECT x FROM t").unwrap();
        assert_eq!(
            ggsql::array_util::value_to_string(&frame.get_columns()[0], 0),
            "42"
        );
        // Missing placeholder is still an explicit error.
        assert!(UriReader::open_with_env("sqlite://${MISSING_CRED}", &credentials).is_err());
    }
}

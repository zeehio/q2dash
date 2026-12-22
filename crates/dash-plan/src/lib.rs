//! Execution planner: decides where each model runs/filters
//! (warehouse, session cache or browser extract) from declarative policy,
//! the kind of change and size/availability signals.
//!
//! The planner is pure and deterministic: callers supply estimates and
//! cache/extract state, and get back an inspectable plan with a reason per
//! model. The runtime is responsible for executing the plan.

use std::collections::BTreeMap;
use std::time::Duration;

use dash_ir::{Dashboard, Engine, ExecutionPolicy, ExtractPolicy, Model};

#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error("invalid byte size {0:?} in extract policy")]
    InvalidByteSize(String),
    #[error("invalid TTL {0:?} in execution policy")]
    InvalidTtl(String),
}

/// What caused the evaluation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ChangeKind {
    /// First load of the dashboard.
    #[default]
    Initial,
    /// A parameter changed (period, region, connection, ...): the data scope
    /// changes, so parameters go to the warehouse.
    Parameter,
    /// A selection/brush/cross-filter changed.
    Selection,
    /// Sort, pagination, tab switch, hover, zoom: view-only change.
    View,
}

/// Estimated size of a model result (provided by a catalog/EXPLAIN probe or
/// measured on a previous execution).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModelStats {
    pub rows: u64,
    pub bytes: u64,
}

/// Availability/freshness signals for a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModelSignals {
    pub stats: Option<ModelStats>,
    /// The model result is already materialized in the session cache.
    pub cached: bool,
    /// The cache entry is within its TTL.
    pub cache_fresh: bool,
    /// A browser extract for the model is already loaded in the client.
    pub extracted: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PlanRequest {
    pub change: ChangeKind,
    /// Signals per model name; models without an entry default to no stats,
    /// no cache and no extract.
    pub signals: BTreeMap<String, ModelSignals>,
}

impl PlanRequest {
    pub fn new(change: ChangeKind) -> Self {
        Self {
            change,
            signals: BTreeMap::new(),
        }
    }

    pub fn with_signals(mut self, model: impl Into<String>, signals: ModelSignals) -> Self {
        self.signals.insert(model.into(), signals);
        self
    }
}

/// Parsed execution policy for one model (constants and limits ready to use).
#[derive(Debug, Clone)]
pub struct ModelPolicy {
    pub initial: Option<Engine>,
    pub interactions: Option<Engine>,
    pub materialize: Option<String>,
    pub ttl: Option<Duration>,
    pub extract: Option<ExtractPolicy>,
    pub max_rows: Option<u64>,
    pub max_bytes: Option<u64>,
    pub allow_browser: bool,
}

impl ModelPolicy {
    pub fn from_execution(policy: Option<&ExecutionPolicy>) -> Result<Self, PlanError> {
        let Some(policy) = policy else {
            return Ok(Self {
                initial: None,
                interactions: None,
                materialize: None,
                ttl: None,
                extract: None,
                max_rows: None,
                max_bytes: None,
                allow_browser: false,
            });
        };
        let ttl = match policy.ttl.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(raw) => Some(parse_duration(raw)?),
        };
        let extract = policy.extract.clone();
        let max_rows = extract.as_ref().and_then(|e| e.max_rows);
        let max_bytes = match extract.as_ref().and_then(|e| e.max_bytes.as_deref()) {
            Some(raw) => Some(parse_byte_size(raw)?),
            None => None,
        };
        let allow_browser = extract
            .as_ref()
            .and_then(|e| e.allow_browser)
            .unwrap_or(false);
        Ok(Self {
            initial: policy.initial,
            interactions: policy.interactions,
            materialize: policy.materialize.clone(),
            ttl,
            extract,
            max_rows,
            max_bytes,
            allow_browser,
        })
    }

    /// Whether extract policy is configured with browser allowed and at least
    /// one budget bound.
    pub fn extract_allowed(&self) -> bool {
        self.allow_browser && (self.max_rows.is_some() || self.max_bytes.is_some())
    }

    /// Whether an initial/refreshed result should attempt to publish an
    /// extract. Without a pre-execution estimate we allow the attempt (the
    /// executor verifies the actual size against the budget before
    /// publishing); with an estimate it must fit.
    pub fn should_publish_extract(&self, stats: Option<ModelStats>) -> bool {
        match stats {
            Some(stats) => self.fits_extract(Some(stats)),
            None => self.extract_allowed(),
        }
    }

    /// Whether a result with `stats` fits the browser extract budget.
    pub fn fits_extract(&self, stats: Option<ModelStats>) -> bool {
        if !self.allow_browser {
            return false;
        }
        // An extract needs a budget and a size estimate; without stats we do
        // not risk shipping an unbounded result to the browser.
        let Some(stats) = stats else {
            return false;
        };
        if self.max_rows.is_none() && self.max_bytes.is_none() {
            return false;
        }
        if let Some(max_rows) = self.max_rows
            && stats.rows > max_rows
        {
            return false;
        }
        if let Some(max_bytes) = self.max_bytes
            && stats.bytes > max_bytes
        {
            return false;
        }
        true
    }
}

/// Concrete placement chosen for a model. Never `Auto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Warehouse,
    Cache,
    Browser,
}

impl From<Placement> for Engine {
    fn from(value: Placement) -> Self {
        match value {
            Placement::Warehouse => Engine::Warehouse,
            Placement::Cache => Engine::Cache,
            Placement::Browser => Engine::Browser,
        }
    }
}

/// What the runtime should do for one model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPlan {
    pub model: String,
    pub placement: Placement,
    /// The policy's `interactions` hint in effect (if any).
    pub reason: String,
    /// Load/compute from the warehouse for this evaluation.
    pub query_warehouse: bool,
    /// Materialize the result in the session cache after execution.
    pub materialize_cache: bool,
    /// Publish an extract to the browser after execution.
    pub publish_extract: bool,
    /// TTL hint for the cache entry.
    pub ttl: Option<Duration>,
    /// True when a selection/view evaluation was escalated to the warehouse
    /// because cache/extract was missing, stale or too large.
    pub escalated: bool,
    /// Column projection of the browser extract, if any.
    pub extract_columns: Vec<String>,
}

/// Plan for the whole dashboard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DashboardPlan {
    pub models: Vec<ModelPlan>,
}

impl DashboardPlan {
    pub fn model(&self, name: &str) -> Option<&ModelPlan> {
        self.models.iter().find(|plan| plan.model == name)
    }

    /// Human-readable plan for debugging/explain panes.
    pub fn explain(&self) -> String {
        self.models
            .iter()
            .map(|plan| {
                let mut line = format!(
                    "{}: {} ({})",
                    plan.model,
                    match plan.placement {
                        Placement::Warehouse => "warehouse",
                        Placement::Cache => "cache",
                        Placement::Browser => "browser",
                    },
                    plan.reason
                );
                if plan.materialize_cache {
                    line.push_str(" [materialize cache");
                    if let Some(ttl) = plan.ttl {
                        line.push_str(&format!(" ttl {}s", ttl.as_secs()));
                    }
                    line.push(']');
                }
                if plan.publish_extract {
                    line.push_str(" [publish extract]");
                }
                if plan.escalated {
                    line.push_str(" [escalated]");
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Build a plan for every model in `dashboard`.
pub fn plan(dashboard: &Dashboard, request: &PlanRequest) -> Result<DashboardPlan, PlanError> {
    let mut plans = Vec::with_capacity(dashboard.frontmatter.models.len());
    for (name, model) in &dashboard.frontmatter.models {
        let policy = ModelPolicy::from_execution(model.execution.as_ref())?;
        let signals = request.signals.get(name).copied().unwrap_or_default();
        plans.push(plan_model(name, model, &policy, request.change, signals));
    }
    Ok(DashboardPlan { models: plans })
}

fn normalize_engine(engine: Option<Engine>) -> Option<Engine> {
    match engine {
        Some(Engine::Auto) | None => None,
        Some(other) => Some(other),
    }
}

fn plan_model(
    name: &str,
    _model: &Model,
    policy: &ModelPolicy,
    change: ChangeKind,
    signals: ModelSignals,
) -> ModelPlan {
    let fits_extract = policy.fits_extract(signals.stats);
    let extract_columns = if policy.allow_browser {
        policy
            .extract
            .as_ref()
            .map(|extract| extract.columns.clone())
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    match change {
        ChangeKind::Initial => {
            let initial = normalize_engine(policy.initial).unwrap_or(Engine::Warehouse);
            let (placement, reason) = match initial {
                Engine::Browser if fits_extract && signals.extracted => (
                    Placement::Browser,
                    "policy initial=browser and extract available",
                ),
                Engine::Browser if fits_extract => {
                    // Needs a first load; fetch it and publish the extract.
                    (Placement::Warehouse, "initial load for browser extract")
                }
                Engine::Browser => (
                    Placement::Warehouse,
                    "policy initial=browser but extract budget/allow_browser not satisfied",
                ),
                Engine::Cache if signals.cached && signals.cache_fresh => {
                    (Placement::Cache, "policy initial=cache and cache is fresh")
                }
                Engine::Cache => (
                    Placement::Warehouse,
                    "policy initial=cache but cache is cold",
                ),
                _ => (Placement::Warehouse, "initial load from warehouse"),
            };
            let publish_extract = policy.should_publish_extract(signals.stats)
                && !matches!(placement, Placement::Browser);
            ModelPlan {
                model: name.to_string(),
                placement,
                reason: reason.to_string(),
                query_warehouse: placement == Placement::Warehouse,
                materialize_cache: placement == Placement::Warehouse
                    && policy.materialize.is_some(),
                publish_extract,
                ttl: policy.ttl,
                escalated: false,
                extract_columns,
            }
        }
        ChangeKind::Parameter => {
            // Parameters change the scope of the data: always warehouse.
            let publish_extract = policy.should_publish_extract(signals.stats);
            ModelPlan {
                model: name.to_string(),
                placement: Placement::Warehouse,
                reason: "parameter change changes the data scope".to_string(),
                query_warehouse: true,
                materialize_cache: policy.materialize.is_some(),
                publish_extract,
                ttl: policy.ttl,
                escalated: false,
                extract_columns,
            }
        }
        ChangeKind::Selection | ChangeKind::View => {
            let requested = normalize_engine(policy.interactions).unwrap_or(Engine::Auto);
            let browser_ok = fits_extract && signals.extracted;
            let cache_ok = signals.cached && signals.cache_fresh;

            let (placement, reason, escalated) = match requested {
                Engine::Warehouse => (
                    Placement::Warehouse,
                    "policy interactions=warehouse".to_string(),
                    false,
                ),
                Engine::Browser => {
                    if browser_ok {
                        (
                            Placement::Browser,
                            "policy interactions=browser and extract available".to_string(),
                            false,
                        )
                    } else if cache_ok {
                        (
                            Placement::Cache,
                            "browser extract unavailable; using fresh cache".to_string(),
                            false,
                        )
                    } else {
                        (
                            Placement::Warehouse,
                            "browser extract unavailable or over budget; escalated to warehouse"
                                .to_string(),
                            true,
                        )
                    }
                }
                Engine::Cache => {
                    if cache_ok {
                        (
                            Placement::Cache,
                            "policy interactions=cache and cache is fresh".to_string(),
                            false,
                        )
                    } else {
                        (
                            Placement::Warehouse,
                            "cache cold or stale; escalated to warehouse".to_string(),
                            true,
                        )
                    }
                }
                Engine::Auto => {
                    if browser_ok {
                        (
                            Placement::Browser,
                            "fresh extract within budget".to_string(),
                            false,
                        )
                    } else if cache_ok {
                        (Placement::Cache, "fresh session cache".to_string(), false)
                    } else {
                        (
                            Placement::Warehouse,
                            "no fresh cache/extract; escalated to warehouse".to_string(),
                            true,
                        )
                    }
                }
            };
            ModelPlan {
                model: name.to_string(),
                placement,
                reason,
                query_warehouse: placement == Placement::Warehouse,
                materialize_cache: placement == Placement::Warehouse
                    && policy.materialize.is_some(),
                publish_extract: placement == Placement::Warehouse
                    && policy.should_publish_extract(signals.stats),
                ttl: policy.ttl,
                escalated,
                extract_columns,
            }
        }
    }
}

/// Parse byte sizes like `25MB`, `512KB`, `10GB`, `1024B` (decimal units;
/// `KiB`/`MiB`/`GiB` also accepted as binary units).
pub fn parse_byte_size(raw: &str) -> Result<u64, PlanError> {
    let trimmed = raw.trim();
    let split = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(trimmed.len());
    let (number, unit) = trimmed.split_at(split);
    let number: f64 = number
        .parse()
        .map_err(|_| PlanError::InvalidByteSize(raw.to_string()))?;
    if number < 0.0 || !number.is_finite() {
        return Err(PlanError::InvalidByteSize(raw.to_string()));
    }
    let multiplier = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1.0,
        "KB" => 1_000.0,
        "MB" => 1_000_000.0,
        "GB" => 1_000_000_000.0,
        "TB" => 1_000_000_000_000.0,
        "KIB" => 1024.0,
        "MIB" => 1024.0 * 1024.0,
        "GIB" => 1024.0 * 1024.0 * 1024.0,
        _ => return Err(PlanError::InvalidByteSize(raw.to_string())),
    };
    Ok((number * multiplier).round() as u64)
}

/// Parse a TTL like `250ms`, `30s`, `15m`, `2h`, `1d`.
pub fn parse_duration(raw: &str) -> Result<Duration, PlanError> {
    let trimmed = raw.trim();
    let split = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(trimmed.len());
    let (number, unit) = trimmed.split_at(split);
    let number: f64 = number
        .parse()
        .map_err(|_| PlanError::InvalidTtl(raw.to_string()))?;
    if number < 0.0 || !number.is_finite() {
        return Err(PlanError::InvalidTtl(raw.to_string()));
    }
    let seconds = match unit.trim().to_ascii_lowercase().as_str() {
        "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => 0.001,
        "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
        "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600.0,
        "d" | "day" | "days" => 86400.0,
        _ => return Err(PlanError::InvalidTtl(raw.to_string())),
    };
    Ok(Duration::from_secs_f64(number * seconds))
}

#[cfg(test)]
mod tests {
    use dash_ir::{ExtractPolicy, Frontmatter, Model};

    use super::*;

    fn dashboard(policy: Option<ExecutionPolicy>) -> Dashboard {
        let mut fm = Frontmatter::default();
        fm.models.insert(
            "sales".into(),
            Model {
                sql: "SELECT * FROM sales".into(),
                filter_by: vec![],
                execution: policy,
            },
        );
        Dashboard {
            frontmatter: fm,
            layout: vec![],
        }
    }

    fn policy() -> ExecutionPolicy {
        ExecutionPolicy {
            initial: Some(Engine::Warehouse),
            interactions: Some(Engine::Auto),
            materialize: Some("session_cache".into()),
            ttl: Some("15m".into()),
            extract: Some(ExtractPolicy {
                max_rows: Some(100_000),
                max_bytes: Some("25MB".into()),
                allow_browser: Some(true),
                columns: vec!["week".into(), "region".into(), "revenue".into()],
            }),
        }
    }

    fn signals(rows: u64, bytes: u64, cached: bool, fresh: bool, extracted: bool) -> ModelSignals {
        ModelSignals {
            stats: Some(ModelStats { rows, bytes }),
            cached,
            cache_fresh: fresh,
            extracted,
        }
    }

    #[test]
    fn initial_loads_from_warehouse_and_publishes_extract() {
        let dash = dashboard(Some(policy()));
        let request = PlanRequest::new(ChangeKind::Initial)
            .with_signals("sales", signals(1_000, 1_000_000, false, false, false));
        let plan = plan(&dash, &request).unwrap();
        let model = plan.model("sales").unwrap();
        assert_eq!(model.placement, Placement::Warehouse);
        assert!(model.query_warehouse);
        assert!(model.materialize_cache);
        assert!(model.publish_extract);
        assert_eq!(model.extract_columns, vec!["week", "region", "revenue"]);
        assert!(!model.escalated);
    }

    #[test]
    fn parameter_change_always_goes_to_warehouse() {
        let dash = dashboard(Some(policy()));
        let request = PlanRequest::new(ChangeKind::Parameter)
            .with_signals("sales", signals(1_000, 1_000_000, true, true, true));
        let plan = plan(&dash, &request).unwrap();
        let model = plan.model("sales").unwrap();
        assert_eq!(model.placement, Placement::Warehouse);
        assert!(model.query_warehouse);
        assert!(!model.escalated);
    }

    #[test]
    fn selection_prefers_browser_when_extract_is_available_and_fits() {
        let dash = dashboard(Some(policy()));
        let request = PlanRequest::new(ChangeKind::Selection)
            .with_signals("sales", signals(1_000, 1_000_000, true, true, true));
        let plan = plan(&dash, &request).unwrap();
        let model = plan.model("sales").unwrap();
        assert_eq!(model.placement, Placement::Browser);
        assert!(!model.query_warehouse);
        assert!(!model.escalated);
    }

    #[test]
    fn selection_falls_back_to_fresh_cache_when_extract_missing() {
        let dash = dashboard(Some(policy()));
        let request = PlanRequest::new(ChangeKind::Selection)
            .with_signals("sales", signals(1_000, 1_000_000, true, true, false));
        let plan = plan(&dash, &request).unwrap();
        let model = plan.model("sales").unwrap();
        assert_eq!(model.placement, Placement::Cache);
        assert!(!model.query_warehouse);
        assert!(!model.escalated);
    }

    #[test]
    fn selection_escalates_when_cache_is_stale_or_missing() {
        let dash = dashboard(Some(policy()));
        let request = PlanRequest::new(ChangeKind::Selection)
            .with_signals("sales", signals(1_000, 1_000_000, true, false, false));
        let plan = plan(&dash, &request).unwrap();
        let model = plan.model("sales").unwrap();
        assert_eq!(model.placement, Placement::Warehouse);
        assert!(model.query_warehouse);
        assert!(model.escalated);
    }

    #[test]
    fn selection_does_not_use_browser_when_over_budget() {
        let dash = dashboard(Some(policy()));
        // 200k rows > max_rows 100k, even with extract flags set (stale/oversized).
        let request = PlanRequest::new(ChangeKind::Selection)
            .with_signals("sales", signals(200_000, 1_000_000, true, true, true));
        let plan = plan(&dash, &request).unwrap();
        let model = plan.model("sales").unwrap();
        assert_eq!(model.placement, Placement::Cache);
        assert!(!model.query_warehouse);
    }

    #[test]
    fn browser_not_allowed_falls_back_to_cache() {
        let mut p = policy();
        p.extract.as_mut().unwrap().allow_browser = Some(false);
        let dash = dashboard(Some(p));
        let request = PlanRequest::new(ChangeKind::Selection)
            .with_signals("sales", signals(1_000, 1_000_000, true, true, true));
        let plan = plan(&dash, &request).unwrap();
        let model = plan.model("sales").unwrap();
        assert_eq!(model.placement, Placement::Cache);
        assert!(model.extract_columns.is_empty());
    }

    #[test]
    fn explicit_warehouse_policy_wins() {
        let mut p = policy();
        p.interactions = Some(Engine::Warehouse);
        let dash = dashboard(Some(p));
        let request = PlanRequest::new(ChangeKind::Selection)
            .with_signals("sales", signals(1_000, 1_000_000, true, true, true));
        let plan = plan(&dash, &request).unwrap();
        let model = plan.model("sales").unwrap();
        assert_eq!(model.placement, Placement::Warehouse);
        assert!(model.query_warehouse);
        assert!(!model.escalated);
    }

    #[test]
    fn explicit_cache_policy_escalates_when_cache_is_cold() {
        let mut p = policy();
        p.interactions = Some(Engine::Cache);
        let dash = dashboard(Some(p));
        let request = PlanRequest::new(ChangeKind::Selection)
            .with_signals("sales", signals(1_000, 1_000_000, false, false, true));
        let plan = plan(&dash, &request).unwrap();
        let model = plan.model("sales").unwrap();
        assert_eq!(model.placement, Placement::Warehouse);
        assert!(model.escalated);
    }

    #[test]
    fn missing_stats_never_ships_to_browser() {
        let dash = dashboard(Some(policy()));
        let request = PlanRequest::new(ChangeKind::Selection).with_signals(
            "sales",
            ModelSignals {
                stats: None,
                cached: true,
                cache_fresh: true,
                extracted: true,
            },
        );
        let plan = plan(&dash, &request).unwrap();
        assert_eq!(plan.model("sales").unwrap().placement, Placement::Cache);
    }

    #[test]
    fn default_policy_uses_warehouse_and_auto() {
        let dash = dashboard(None);
        let initial = plan(&dash, &PlanRequest::new(ChangeKind::Initial)).unwrap();
        assert_eq!(
            initial.model("sales").unwrap().placement,
            Placement::Warehouse
        );
        assert!(!initial.model("sales").unwrap().publish_extract);

        let selection = plan(&dash, &PlanRequest::new(ChangeKind::Selection)).unwrap();
        let model = selection.model("sales").unwrap();
        assert_eq!(model.placement, Placement::Warehouse);
        assert!(model.escalated);
    }

    #[test]
    fn parses_sizes_and_durations() {
        assert_eq!(parse_byte_size("25MB").unwrap(), 25_000_000);
        assert_eq!(parse_byte_size("1GiB").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_byte_size("512KB").unwrap(), 512_000);
        assert!(matches!(
            parse_byte_size("25 parsecs"),
            Err(PlanError::InvalidByteSize(_))
        ));
        assert_eq!(parse_duration("15m").unwrap(), Duration::from_secs(900));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
        assert!(matches!(
            parse_duration("fortnight"),
            Err(PlanError::InvalidTtl(_))
        ));
    }

    #[test]
    fn explain_is_human_readable() {
        let dash = dashboard(Some(policy()));
        let request = PlanRequest::new(ChangeKind::Selection)
            .with_signals("sales", signals(1_000, 1_000_000, true, true, true));
        let plan = plan(&dash, &request).unwrap();
        let text = plan.explain();
        assert!(text.contains("sales: browser"), "explain: {text}");
        assert!(
            text.contains("fresh extract within budget"),
            "explain: {text}"
        );
    }

    #[test]
    fn parses_millisecond_ttls() {
        assert_eq!(parse_duration("250ms").unwrap(), Duration::from_millis(250));
        assert_eq!(parse_duration("15m").unwrap(), Duration::from_secs(900));
        assert!(parse_duration("bogus").is_err());
    }
}

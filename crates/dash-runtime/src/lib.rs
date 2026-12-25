//! Stateful runtime state for a dashboard: parameter values, selection
//! values and rendering of model/component SQL with filters applied.
//!
//! This first slice is database-agnostic: it produces the SQL that the next
//! stage (`dash-runtime` + ggsql readers / cache / browser) will execute.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use dash_ir::{
    ActionType, Component, ComponentAction, Dashboard, LayoutNode, ParamKind, ParamSetMode,
    SelectionMode, SelfMode,
};
use dash_pred::{AnsiDialect, Literal, SelectionValue, SqlDialect, render_json_param};
use dash_semantics::SqlContext;
use dash_semantics::template::{RefKind, TemplateError, render_template};

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("unknown parameter {0:?}")]
    UnknownParam(String),
    #[error("unknown model {0:?}")]
    UnknownModel(String),
    #[error("unknown dimension {0:?}")]
    UnknownDimension(String),
    #[error("unknown metric {0:?}")]
    UnknownMetric(String),
    #[error("metric {0:?} does not declare a model")]
    MetricMissingModel(String),
    #[error("unknown selection {0:?}")]
    UnknownSelection(String),
    #[error("unknown component {0:?}")]
    UnknownComponent(String),
    #[error("component {0:?} is not a plot or table")]
    NotQueryComponent(String),
    #[error("parameter {0:?} has no choice query (`from`)")]
    ParamMissingChoices(String),
    #[error("parameter {0:?} is not a searchable select")]
    ParamNotSearchSelect(String),
    #[error("parameter {0:?} is not multi_select; only replace mode is allowed")]
    ParamModeNotAllowed(String),
    #[error("set_param action is missing a parameter `name`")]
    ActionMissingParam,
    #[error("{0}")]
    Component(String),
    #[error("template error: {0}")]
    Template(#[from] TemplateError),
    #[error("predicate error: {0}")]
    Predicate(#[from] dash_pred::PredError),
}

/// SQL plan for one `.pivot` component. Cell values and totals each come from
/// their own aggregate query so averages/min/max/concat totals over grouped
/// rows are never computed by combining cell aggregates.
#[derive(Debug, Clone)]
pub struct PivotSqlPlan {
    pub id: String,
    pub title: String,
    pub model: String,
    pub rows: Vec<String>,
    pub columns: String,
    pub values: Vec<dash_ir::PivotValue>,
    pub row_exprs: Vec<String>,
    pub col_expr: String,
    pub cell_sql: String,
    pub row_total_sql: Option<String>,
    pub col_total_sql: Option<String>,
    pub grand_total_sql: Option<String>,
    /// `(prefix row-dimension count, SQL)` for each subtotal level.
    pub subtotal_sql: Vec<(usize, String)>,
    pub totals: dash_ir::PivotTotals,
    pub subtotals: bool,
    pub page_size: u32,
}

#[derive(Debug, Clone)]
pub struct Runtime {
    dashboard: Dashboard,
    params: BTreeMap<String, serde_json::Value>,
    selections: BTreeMap<String, SelectionValue>,
    /// SQL literal/identifier dialect used when rendering templates and
    /// predicates. Defaults to ANSI; callers with a ggsql reader should set
    /// this from the reader's dialect (`dash_exec::GgsqlDialect`).
    dialect: Arc<dyn SqlDialect>,
}

impl Runtime {
    /// Create runtime state for `dashboard`, initializing every parameter to
    /// its declared default (`null` when absent).
    pub fn new(dashboard: Dashboard) -> Self {
        let params = dashboard
            .frontmatter
            .params
            .iter()
            .map(|(name, param)| {
                (
                    name.clone(),
                    param.default.clone().unwrap_or(serde_json::Value::Null),
                )
            })
            .collect();
        let selections = dashboard
            .frontmatter
            .selections
            .keys()
            .map(|name| (name.clone(), SelectionValue::None))
            .collect();
        Self {
            dashboard,
            params,
            selections,
            dialect: Arc::new(AnsiDialect),
        }
    }

    pub fn with_dialect<D>(mut self, dialect: D) -> Self
    where
        D: SqlDialect + 'static,
    {
        self.dialect = Arc::new(dialect);
        self
    }

    pub fn set_dialect<D>(&mut self, dialect: D)
    where
        D: SqlDialect + 'static,
    {
        self.dialect = Arc::new(dialect);
    }

    pub fn dialect(&self) -> &dyn SqlDialect {
        self.dialect.as_ref()
    }

    pub fn dashboard(&self) -> &Dashboard {
        &self.dashboard
    }

    pub fn params(&self) -> &BTreeMap<String, serde_json::Value> {
        &self.params
    }

    pub fn selections(&self) -> &BTreeMap<String, SelectionValue> {
        &self.selections
    }

    pub fn set_param(&mut self, name: &str, value: serde_json::Value) -> Result<(), RuntimeError> {
        if !self.dashboard.frontmatter.params.contains_key(name) {
            return Err(RuntimeError::UnknownParam(name.to_string()));
        }
        self.params.insert(name.to_string(), value);
        // Selections may declare `reset_on: [param]` to drop stale marks when
        // the parameter changes the data scope.
        let reset: Vec<String> = self
            .dashboard
            .frontmatter
            .selections
            .iter()
            .filter(|(_, selection)| selection.reset_on.iter().any(|param| param == name))
            .map(|(selection_name, _)| selection_name.clone())
            .collect();
        for selection_name in reset {
            self.selections.insert(selection_name, SelectionValue::None);
        }
        Ok(())
    }

    /// Set a parameter using a declarative action's write mode. `replace` (the
    /// default) is identical to [`set_param`](Self::set_param). `add`, `remove`
    /// and `toggle` merge values into a `multi_select` parameter's list; a
    /// scalar value is treated as a single-item list. An empty list is kept as
    /// `[]`, which SQL templates render with the documented `[] -> (NULL)`
    /// semantics.
    pub fn set_param_with_mode(
        &mut self,
        name: &str,
        value: serde_json::Value,
        mode: ParamSetMode,
    ) -> Result<(), RuntimeError> {
        let Some(param) = self.dashboard.frontmatter.params.get(name) else {
            return Err(RuntimeError::UnknownParam(name.to_string()));
        };
        if mode == ParamSetMode::Replace {
            return self.set_param(name, value);
        }
        if param.kind != ParamKind::MultiSelect {
            return Err(RuntimeError::ParamModeNotAllowed(name.to_string()));
        }
        let incoming: Vec<serde_json::Value> = match value {
            serde_json::Value::Array(items) => {
                items.into_iter().filter(|item| !item.is_null()).collect()
            }
            serde_json::Value::Null => Vec::new(),
            other => vec![other],
        };
        let current: Vec<serde_json::Value> = match self.params.get(name) {
            Some(serde_json::Value::Array(items)) => items.clone(),
            Some(serde_json::Value::Null) | None => Vec::new(),
            Some(other) => vec![other.clone()],
        };
        let merged = match mode {
            ParamSetMode::Add => {
                let mut out = current;
                for item in incoming {
                    if !out.contains(&item) {
                        out.push(item);
                    }
                }
                out
            }
            ParamSetMode::Remove => current
                .into_iter()
                .filter(|item| !incoming.contains(item))
                .collect(),
            ParamSetMode::Toggle => {
                let mut out = current;
                for item in incoming {
                    if let Some(position) = out.iter().position(|existing| existing == &item) {
                        out.remove(position);
                    } else {
                        out.push(item);
                    }
                }
                out
            }
            ParamSetMode::Replace => unreachable!(),
        };
        self.set_param(name, serde_json::Value::Array(merged))
    }

    /// Restore every declared parameter to its default (`null` when absent),
    /// applying `reset_on` selection clearing as for any parameter change.
    pub fn reset_params(&mut self) {
        let defaults: Vec<(String, serde_json::Value)> = self
            .dashboard
            .frontmatter
            .params
            .iter()
            .map(|(name, param)| {
                (
                    name.clone(),
                    param.default.clone().unwrap_or(serde_json::Value::Null),
                )
            })
            .collect();
        for (name, default) in defaults {
            let _ = self.set_param(&name, default);
        }
    }

    /// Execute a declarative button or image-area action against runtime
    /// state. `switch_tab` and `open_url` are handled by the client (they do
    /// not change data state) and are accepted here as no-ops.
    pub fn apply_action(&mut self, action: &ComponentAction) -> Result<(), RuntimeError> {
        match action.kind {
            ActionType::ResetSelections => {
                self.clear_all_selections();
                Ok(())
            }
            ActionType::ResetParams => {
                self.reset_params();
                Ok(())
            }
            ActionType::SetParam => {
                let Some(name) = action.name.as_deref() else {
                    return Err(RuntimeError::ActionMissingParam);
                };
                let value = action.value.clone().unwrap_or(serde_json::Value::Null);
                self.set_param_with_mode(name, value, action.mode)
            }
            ActionType::SwitchTab | ActionType::OpenUrl => Ok(()),
        }
    }

    /// Selection type for a declared selection (used by runtime/action code).
    pub fn selection_definition(&self, name: &str) -> Option<&dash_ir::Selection> {
        self.dashboard.frontmatter.selections.get(name)
    }

    pub fn set_selection(&mut self, name: &str, value: SelectionValue) -> Result<(), RuntimeError> {
        let Some(selection) = self.dashboard.frontmatter.selections.get(name) else {
            return Err(RuntimeError::UnknownSelection(name.to_string()));
        };
        // Every column/dimension of the selection must be declared in the
        // semantic layer.
        match &value {
            SelectionValue::None => {}
            SelectionValue::Tuples(relation) => {
                for column in &relation.columns {
                    if !self.dashboard.frontmatter.dimensions.contains_key(column) {
                        return Err(RuntimeError::UnknownDimension(column.clone()));
                    }
                }
            }
            SelectionValue::Range { dimension, .. } => {
                if !self
                    .dashboard
                    .frontmatter
                    .dimensions
                    .contains_key(dimension)
                {
                    return Err(RuntimeError::UnknownDimension(dimension.clone()));
                }
            }
        }
        let merged = merge_selection(
            self.selections.get(name).unwrap_or(&SelectionValue::None),
            value,
            selection.mode,
        );
        self.selections.insert(name.to_string(), merged);
        Ok(())
    }

    /// JSON snapshot of the current state for the browser client: parameters
    /// as plain JSON and selections with plain JSON values
    /// (`{kind: "none" | "tuples" | "range", ...}`).
    pub fn state_json(&self) -> serde_json::Value {
        let selections = self
            .selections
            .iter()
            .map(|(name, value)| (name.clone(), selection_state_json(value)))
            .collect::<serde_json::Map<String, serde_json::Value>>();
        serde_json::json!({
            "params": self.params,
            "selections": selections,
        })
    }

    pub fn clear_selection(&mut self, name: &str) -> Result<(), RuntimeError> {
        if !self.dashboard.frontmatter.selections.contains_key(name) {
            return Err(RuntimeError::UnknownSelection(name.to_string()));
        }
        self.selections
            .insert(name.to_string(), SelectionValue::None);
        Ok(())
    }

    pub fn clear_all_selections(&mut self) {
        for value in self.selections.values_mut() {
            *value = SelectionValue::None;
        }
    }

    /// Render an arbitrary SQL template with the current parameter values
    /// (parameter/dimension/model/metric references allowed, no selection
    /// filters applied). Useful for validating parameter choice queries and
    /// other standalone SQL snippets.
    pub fn render_sql(&self, template: &str) -> Result<String, RuntimeError> {
        let mut stack = Vec::new();
        self.render_sql_template_inner(
            template,
            &BTreeSet::new(),
            &BTreeMap::new(),
            true,
            &mut stack,
        )
    }

    /// Render a dimension expression with current parameters.
    pub fn render_dimension(&self, name: &str) -> Result<String, RuntimeError> {
        let mut stack = Vec::new();
        self.render_dimension_inner(name, &BTreeSet::new(), &BTreeMap::new(), true, &mut stack)
    }

    /// Render the choice query of a `search_select` parameter with `query`
    /// escaped as a SQL string literal and `{{search.limit}}` filled in.
    pub fn render_search_choices_sql(
        &self,
        name: &str,
        query: &str,
    ) -> Result<String, RuntimeError> {
        let Some(param) = self.dashboard.frontmatter.params.get(name) else {
            return Err(RuntimeError::UnknownParam(name.to_string()));
        };
        if param.kind != dash_ir::ParamKind::SearchSelect {
            return Err(RuntimeError::ParamNotSearchSelect(name.to_string()));
        }
        let Some(from) = param.from.as_deref() else {
            return Err(RuntimeError::ParamMissingChoices(name.to_string()));
        };
        let limit = param.limit.unwrap_or(50).max(1) as usize;
        let context = SqlContext::new(&self.dashboard, &self.params).with_dialect(self.dialect());
        Ok(context.render_search(from, query, limit)?)
    }

    /// Default search limit for a `search_select` parameter.
    pub fn search_choices_limit(&self, name: &str) -> Result<usize, RuntimeError> {
        let Some(param) = self.dashboard.frontmatter.params.get(name) else {
            return Err(RuntimeError::UnknownParam(name.to_string()));
        };
        if param.kind != dash_ir::ParamKind::SearchSelect {
            return Err(RuntimeError::ParamNotSearchSelect(name.to_string()));
        }
        Ok(param.limit.unwrap_or(50).max(1) as usize)
    }

    /// Render a metric as a scalar SQL query over its model (with the model's
    /// parameter templates and selection filters applied).
    pub fn render_metric_sql(&self, name: &str) -> Result<String, RuntimeError> {
        self.render_metric_sql_with_cache(name, &BTreeMap::new())
    }

    /// Like [`render_metric_sql`](Self::render_metric_sql), but models present
    /// in `cache_overrides` (`model name -> cached table`) are read from the
    /// local cache table instead of expanding their warehouse SQL.
    pub fn render_metric_sql_with_cache(
        &self,
        name: &str,
        cache_overrides: &BTreeMap<String, String>,
    ) -> Result<String, RuntimeError> {
        let Some(metric) = self.dashboard.frontmatter.metrics.get(name).cloned() else {
            return Err(RuntimeError::UnknownMetric(name.to_string()));
        };
        let Some(model_name) = metric
            .model
            .as_deref()
            .filter(|model| !model.trim().is_empty())
        else {
            return Err(RuntimeError::MetricMissingModel(name.to_string()));
        };
        let excluded = BTreeSet::new();
        let mut stack = Vec::new();
        let model_sql =
            self.render_model_sql_inner(model_name, &excluded, cache_overrides, true, &mut stack)?;
        let expr = self.render_sql_template_inner(
            &metric.expr,
            &excluded,
            cache_overrides,
            true,
            &mut stack,
        )?;
        Ok(format!(
            "SELECT {expr} AS {} FROM ({model_sql}) AS {}",
            self.dialect.quote_ident("value"),
            self.dialect.quote_ident("_dash_metric")
        ))
    }

    /// Render a named model's final SQL: base model + parameter templates +
    /// selection predicates from `filter_by` (wrapped as a filtered subquery).
    pub fn render_model_sql(&self, name: &str) -> Result<String, RuntimeError> {
        self.render_model_sql_with_cache(name, &BTreeMap::new())
    }

    /// Like [`render_model_sql`](Self::render_model_sql), with cache overrides.
    pub fn render_model_sql_with_cache(
        &self,
        name: &str,
        cache_overrides: &BTreeMap<String, String>,
    ) -> Result<String, RuntimeError> {
        let mut stack = Vec::new();
        self.render_model_sql_inner(name, &BTreeSet::new(), cache_overrides, true, &mut stack)
    }

    /// Render a model's base SQL without any `filter_by` selection predicates.
    /// This is what gets materialized into the session cache and published as
    /// a browser extract so later selections can filter it locally.
    pub fn render_model_base_sql(&self, name: &str) -> Result<String, RuntimeError> {
        let mut stack = Vec::new();
        self.render_model_sql_inner(name, &BTreeSet::new(), &BTreeMap::new(), false, &mut stack)
    }

    /// Return the raw `{ggsql}` query of a Plot/Table component.
    pub fn component_query_source(&self, component_id: &str) -> Result<String, RuntimeError> {
        let Some(block) = self.find_query_block(component_id) else {
            if self.component_exists(component_id) {
                return Err(RuntimeError::NotQueryComponent(component_id.to_string()));
            }
            return Err(RuntimeError::UnknownComponent(component_id.to_string()));
        };
        Ok(block.query)
    }

    /// Render the `{ggsql}` query of a Plot/Table component. Selections
    /// emitted by this component are ignored unless `self: filter`.
    pub fn render_component_query(&self, component_id: &str) -> Result<String, RuntimeError> {
        self.render_component_query_with_cache(component_id, &BTreeMap::new())
    }

    /// Like [`render_component_query`](Self::render_component_query), with
    /// cache overrides (`model name -> cached table`).
    pub fn render_component_query_with_cache(
        &self,
        component_id: &str,
        cache_overrides: &BTreeMap<String, String>,
    ) -> Result<String, RuntimeError> {
        let Some(block) = self.find_query_block(component_id) else {
            // Distinguish "exists but not a query component" from "unknown".
            if self.component_exists(component_id) {
                return Err(RuntimeError::NotQueryComponent(component_id.to_string()));
            }
            return Err(RuntimeError::UnknownComponent(component_id.to_string()));
        };
        let excluded = self.ignored_selections(component_id);
        let mut stack = Vec::new();
        self.render_sql_template_inner(&block.query, &excluded, cache_overrides, true, &mut stack)
    }

    /// Render the SQL query that feeds `areas_model` rows for a `.image`
    /// component. Returns `(sql, area_shape, selection_dimensions)`.
    pub fn render_image_areas_query(
        &self,
        component_id: &str,
        cache_overrides: &BTreeMap<String, String>,
    ) -> Result<(String, dash_ir::AreaShape, Vec<String>), RuntimeError> {
        let Some(block) = self.find_image_block(component_id) else {
            if self.component_exists(component_id) {
                return Err(RuntimeError::Component(format!(
                    "component {component_id:?} is not an image"
                )));
            }
            return Err(RuntimeError::UnknownComponent(component_id.to_string()));
        };
        let Some(model_name) = block.areas_model.as_deref() else {
            return Err(RuntimeError::Component(format!(
                "image {component_id:?} does not declare `areas_model`"
            )));
        };
        if block.area_shape == dash_ir::AreaShape::Poly {
            return Err(RuntimeError::Component(
                "SQL-driven image areas do not support `poly` in v1".to_string(),
            ));
        }
        let dims: Vec<String> = self
            .dashboard
            .frontmatter
            .selections
            .iter()
            .find(|(_, sel)| sel.from == component_id && sel.on == dash_ir::SelectionGesture::Click)
            .map(|(_, sel)| sel.dimensions.clone())
            .unwrap_or_default();
        let excluded = self.ignored_selections(component_id);
        let mut stack = Vec::new();
        let model_sql =
            self.render_model_sql_inner(model_name, &excluded, cache_overrides, true, &mut stack)?;
        Ok((
            format!("SELECT * FROM ({model_sql}) AS _dash_areas LIMIT 500"),
            block.area_shape,
            dims,
        ))
    }

    fn find_image_block(&self, component_id: &str) -> Option<dash_ir::ImageBlock> {
        fn walk(nodes: &[LayoutNode], prefix: &str, target: &str) -> Option<dash_ir::ImageBlock> {
            for (index, node) in nodes.iter().enumerate() {
                let path = format!("{prefix}[{index}]");
                match node {
                    LayoutNode::Section(section) => {
                        if let Some(found) =
                            walk(&section.children, &format!("{path}.children"), target)
                        {
                            return Some(found);
                        }
                    }
                    LayoutNode::Card(card) => {
                        if let Some(found) =
                            walk(&card.children, &format!("{path}.children"), target)
                        {
                            return Some(found);
                        }
                    }
                    LayoutNode::Group(group) => {
                        if let Some(found) =
                            walk(&group.children, &format!("{path}.children"), target)
                        {
                            return Some(found);
                        }
                    }
                    LayoutNode::Component(Component::Image(block)) => {
                        let key = block.id.clone().unwrap_or(path);
                        if key == target {
                            return Some(block.clone());
                        }
                    }
                    LayoutNode::Component(_) => {}
                }
            }
            None
        }
        walk(&self.dashboard.layout, "layout", component_id)
    }

    /// Render all SQL queries needed to display a `.pivot` component:
    /// grouped cell query plus separate aggregate queries for row/column/grand
    /// totals and optional row subtotals (never averaging cells in Rust).
    pub fn render_pivot_sql_with_cache(
        &self,
        component_id: &str,
        cache_overrides: &BTreeMap<String, String>,
    ) -> Result<PivotSqlPlan, RuntimeError> {
        let Some(block) = self.find_pivot_block(component_id) else {
            if self.component_exists(component_id) {
                return Err(RuntimeError::Component(format!(
                    "component {component_id:?} is not a pivot"
                )));
            }
            return Err(RuntimeError::UnknownComponent(component_id.to_string()));
        };
        if block.model.trim().is_empty() {
            return Err(RuntimeError::Component(format!(
                "pivot {component_id:?} does not declare a model"
            )));
        }
        let excluded = self.ignored_selections(component_id);
        let mut stack = Vec::new();
        let model_sql = self.render_model_sql_inner(
            &block.model,
            &excluded,
            cache_overrides,
            true,
            &mut stack,
        )?;
        let field = |name: &str| -> String {
            let trimmed = name.trim();
            if self.dashboard.frontmatter.dimensions.contains_key(trimmed) {
                self.render_dimension(trimmed)
                    .unwrap_or_else(|_| trimmed.to_string())
            } else {
                trimmed.to_string()
            }
        };
        let row_exprs: Vec<String> = block.rows.iter().map(|name| field(name)).collect();
        let col_expr = block
            .columns
            .first()
            .map(|name| field(name))
            .unwrap_or_else(|| "1".to_string());
        let mut agg_exprs = Vec::with_capacity(block.values.len());
        for value in &block.values {
            let expr = if value.column.trim() == "*" {
                if value.agg == dash_ir::PivotAgg::Count {
                    "COUNT(*)".to_string()
                } else {
                    return Err(RuntimeError::Component(format!(
                        "pivot value column `*` only supports count (got {:?})",
                        value.agg
                    )));
                }
            } else {
                let column_expr = field(&value.column);
                match value.agg {
                    dash_ir::PivotAgg::Sum => format!("SUM({column_expr})"),
                    dash_ir::PivotAgg::Avg => format!("AVG({column_expr})"),
                    dash_ir::PivotAgg::Count => format!("COUNT({column_expr})"),
                    dash_ir::PivotAgg::Min => format!("MIN({column_expr})"),
                    dash_ir::PivotAgg::Max => format!("MAX({column_expr})"),
                    dash_ir::PivotAgg::Concat => {
                        let separator = value.separator.as_deref().unwrap_or(", ");
                        let order = match value.order {
                            dash_ir::ConcatOrder::Asc => "asc",
                            dash_ir::ConcatOrder::Desc => "desc",
                            dash_ir::ConcatOrder::None => "none",
                        };
                        self.dialect
                            .string_agg(&column_expr, separator, value.distinct, order)
                            .map_err(RuntimeError::Component)?
                    }
                }
            };
            agg_exprs.push(expr);
        }
        let from = format!("({model_sql}) AS _dash_pivot");
        let select_grouped = |row_count: usize, include_col: bool, alias_prefix: &str| -> String {
            let mut parts: Vec<String> = Vec::new();
            let mut group: Vec<String> = Vec::new();
            for (i, expr) in row_exprs.iter().take(row_count).enumerate() {
                parts.push(format!("{expr} AS r{i}"));
                group.push(expr.clone());
            }
            if include_col {
                parts.push(format!("{col_expr} AS c0"));
                group.push(col_expr.clone());
            }
            for (i, agg) in agg_exprs.iter().enumerate() {
                parts.push(format!("{agg} AS {alias_prefix}{i}"));
            }
            let mut sql = format!("SELECT {} FROM {from}", parts.join(", "));
            if !group.is_empty() {
                sql.push_str(" GROUP BY ");
                sql.push_str(&group.join(", "));
            }
            sql
        };
        let cell_sql = select_grouped(block.rows.len(), true, "v");
        let totals = block.totals;
        let show_rows = matches!(
            totals,
            dash_ir::PivotTotals::Rows | dash_ir::PivotTotals::Both
        );
        let show_cols = matches!(
            totals,
            dash_ir::PivotTotals::Columns | dash_ir::PivotTotals::Both
        );
        let row_total_sql = if show_rows {
            Some(select_grouped(block.rows.len(), false, "v"))
        } else {
            None
        };
        let col_total_sql = if show_cols {
            Some(select_grouped(0, true, "v"))
        } else {
            None
        };
        let grand_total_sql = if matches!(totals, dash_ir::PivotTotals::Both) {
            let parts: Vec<String> = agg_exprs
                .iter()
                .enumerate()
                .map(|(i, agg)| format!("{agg} AS v{i}"))
                .collect();
            Some(format!("SELECT {} FROM {from}", parts.join(", ")))
        } else {
            None
        };
        let mut subtotal_sql = Vec::new();
        if block.subtotals && block.rows.len() >= 2 {
            for prefix in 1..block.rows.len() {
                subtotal_sql.push((prefix, select_grouped(prefix, false, "v")));
            }
        }
        Ok(PivotSqlPlan {
            id: block.id.clone().unwrap_or_else(|| component_id.to_string()),
            title: block.title.clone().unwrap_or_else(|| "Pivot".to_string()),
            model: block.model.clone(),
            rows: block.rows.clone(),
            columns: block.columns.first().cloned().unwrap_or_default(),
            values: block.values.clone(),
            row_exprs,
            col_expr,
            cell_sql,
            row_total_sql,
            col_total_sql,
            grand_total_sql,
            subtotal_sql,
            totals,
            subtotals: block.subtotals,
            page_size: block.page_size.unwrap_or(50),
        })
    }

    fn find_pivot_block(&self, component_id: &str) -> Option<dash_ir::PivotBlock> {
        fn walk(nodes: &[LayoutNode], prefix: &str, target: &str) -> Option<dash_ir::PivotBlock> {
            for (index, node) in nodes.iter().enumerate() {
                let path = format!("{prefix}[{index}]");
                match node {
                    LayoutNode::Section(section) => {
                        if let Some(found) =
                            walk(&section.children, &format!("{path}.children"), target)
                        {
                            return Some(found);
                        }
                    }
                    LayoutNode::Card(card) => {
                        if let Some(found) =
                            walk(&card.children, &format!("{path}.children"), target)
                        {
                            return Some(found);
                        }
                    }
                    LayoutNode::Group(group) => {
                        if let Some(found) =
                            walk(&group.children, &format!("{path}.children"), target)
                        {
                            return Some(found);
                        }
                    }
                    LayoutNode::Component(Component::Pivot(block)) => {
                        let key = block.id.clone().unwrap_or(path);
                        if key == target {
                            return Some(block.clone());
                        }
                    }
                    LayoutNode::Component(_) => {}
                }
            }
            None
        }
        walk(&self.dashboard.layout, "layout", component_id)
    }

    fn render_model_sql_inner(
        &self,
        name: &str,
        excluded: &BTreeSet<String>,
        cache_overrides: &BTreeMap<String, String>,
        apply_filters: bool,
        stack: &mut Vec<String>,
    ) -> Result<String, RuntimeError> {
        let Some(model) = self.dashboard.frontmatter.models.get(name).cloned() else {
            return Err(RuntimeError::UnknownModel(name.to_string()));
        };
        let key = format!("model:{name}");
        if stack.iter().any(|item| item == &key) {
            let mut chain = stack.clone();
            chain.push(key);
            return Err(RuntimeError::Template(TemplateError::Cycle(
                chain.join(" -> "),
            )));
        }
        stack.push(key);
        let base = if let Some(table) = cache_overrides.get(name) {
            Ok(format!("SELECT * FROM {}", self.dialect.quote_ident(table)))
        } else {
            self.render_sql_template_inner(
                &model.sql,
                excluded,
                cache_overrides,
                apply_filters,
                stack,
            )
        };
        stack.pop();
        let base = base?;

        if !apply_filters {
            return Ok(base);
        }

        let mut predicates = Vec::new();
        for selection_name in &model.filter_by {
            if excluded.contains(selection_name) {
                continue;
            }
            let value = self
                .selections
                .get(selection_name)
                .cloned()
                .unwrap_or_default();
            let dimension_names = selection_dimensions(&value);
            let mut resolved = BTreeMap::new();
            for dimension in dimension_names {
                let sql = self.render_dimension_inner(
                    &dimension,
                    excluded,
                    cache_overrides,
                    apply_filters,
                    stack,
                )?;
                resolved.insert(dimension, sql);
            }
            if let Some(predicate) = value.to_predicate(&|dimension| {
                resolved
                    .get(dimension)
                    .cloned()
                    .unwrap_or_else(|| dimension.to_string())
            })? {
                predicates.push(predicate);
            }
        }

        if predicates.is_empty() {
            Ok(base)
        } else {
            let predicate = dash_pred::Predicate::all(predicates);
            let rendered = predicate.render_sql(self.dialect.as_ref());
            Ok(format!(
                "SELECT * FROM ({base}) AS {} WHERE {rendered}",
                self.dialect.quote_ident("_dash_base")
            ))
        }
    }

    fn render_dimension_inner(
        &self,
        name: &str,
        excluded: &BTreeSet<String>,
        cache_overrides: &BTreeMap<String, String>,
        apply_filters: bool,
        stack: &mut Vec<String>,
    ) -> Result<String, RuntimeError> {
        let Some(dimension) = self.dashboard.frontmatter.dimensions.get(name).cloned() else {
            return Err(RuntimeError::UnknownDimension(name.to_string()));
        };
        let key = format!("dimension:{name}");
        if stack.iter().any(|item| item == &key) {
            let mut chain = stack.clone();
            chain.push(key);
            return Err(RuntimeError::Template(TemplateError::Cycle(
                chain.join(" -> "),
            )));
        }
        stack.push(key);
        let rendered = self.render_sql_template_inner(
            &dimension.from,
            excluded,
            cache_overrides,
            apply_filters,
            stack,
        );
        stack.pop();
        rendered
    }

    fn render_sql_template_inner(
        &self,
        template: &str,
        excluded: &BTreeSet<String>,
        cache_overrides: &BTreeMap<String, String>,
        apply_filters: bool,
        stack: &mut Vec<String>,
    ) -> Result<String, RuntimeError> {
        // Validate the template against the dashboard too, so unknown refs
        // produce the same errors as SqlContext::render.
        let _ = SqlContext::new(&self.dashboard, &self.params)
            .with_dialect(self.dialect.as_ref())
            .render(template)?;
        render_template(template, |reference| match reference.kind {
            RefKind::Param => {
                let Some(value) = self.params.get(&reference.name) else {
                    return Err(TemplateError::Unresolved {
                        kind: reference.kind,
                        name: reference.name.clone(),
                    });
                };
                let literal = render_json_param(value, self.dialect.as_ref()).map_err(|err| {
                    TemplateError::InvalidParam {
                        name: reference.name.clone(),
                        message: err.to_string(),
                    }
                })?;
                Ok(literal)
            }
            RefKind::Dimension => self
                .render_dimension_inner(
                    &reference.name,
                    excluded,
                    cache_overrides,
                    apply_filters,
                    stack,
                )
                .map_err(|err| TemplateError::Unresolved {
                    kind: reference.kind,
                    name: format!("{} ({err})", reference.name),
                }),
            RefKind::Metric => {
                let Some(metric) = self.dashboard.frontmatter.metrics.get(&reference.name) else {
                    return Err(TemplateError::Unresolved {
                        kind: reference.kind,
                        name: reference.name.clone(),
                    });
                };
                let key = format!("metric:{}", reference.name);
                if stack.iter().any(|item| item == &key) {
                    let mut chain = stack.clone();
                    chain.push(key);
                    return Err(TemplateError::Cycle(chain.join(" -> ")));
                }
                stack.push(key);
                let rendered = self.render_sql_template_inner(
                    &metric.expr,
                    excluded,
                    cache_overrides,
                    apply_filters,
                    stack,
                );
                stack.pop();
                rendered.map_err(|err| TemplateError::Unresolved {
                    kind: reference.kind,
                    name: format!("{} ({err})", reference.name),
                })
            }
            RefKind::Model => {
                let sql = self
                    .render_model_sql_inner(
                        &reference.name,
                        excluded,
                        cache_overrides,
                        apply_filters,
                        stack,
                    )
                    .map_err(|err| TemplateError::Unresolved {
                        kind: reference.kind,
                        name: format!("{} ({err})", reference.name),
                    })?;
                Ok(format!(
                    "({sql}) AS {}",
                    self.dialect.quote_ident(&reference.name)
                ))
            }
            RefKind::Selection => Err(TemplateError::NonRenderable {
                kind: reference.kind,
                name: reference.name.clone(),
            }),
            RefKind::Search => Err(TemplateError::NonRenderable {
                kind: reference.kind,
                name: reference.name.clone(),
            }),
        })
        .map_err(RuntimeError::from)
    }

    fn ignored_selections(&self, component_id: &str) -> BTreeSet<String> {
        self.dashboard
            .frontmatter
            .selections
            .iter()
            .filter(|(_, selection)| {
                selection.from == component_id && selection.self_mode != SelfMode::Filter
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    fn find_query_block(&self, component_id: &str) -> Option<dash_ir::GgsqlBlock> {
        fn walk(nodes: &[LayoutNode], prefix: &str, target: &str) -> Option<dash_ir::GgsqlBlock> {
            for (index, node) in nodes.iter().enumerate() {
                let path = format!("{prefix}[{index}]");
                match node {
                    LayoutNode::Section(section) => {
                        if let Some(found) =
                            walk(&section.children, &format!("{path}.children"), target)
                        {
                            return Some(found);
                        }
                    }
                    LayoutNode::Card(card) => {
                        if let Some(found) =
                            walk(&card.children, &format!("{path}.children"), target)
                        {
                            return Some(found);
                        }
                    }
                    LayoutNode::Group(group) => {
                        if let Some(found) =
                            walk(&group.children, &format!("{path}.children"), target)
                        {
                            return Some(found);
                        }
                    }
                    LayoutNode::Component(component) => match component {
                        Component::Plot(block) | Component::Table(block) => {
                            let key = block.id.clone().unwrap_or(path);
                            if key == target {
                                return Some(block.clone());
                            }
                        }
                        Component::Metric(_)
                        | Component::Input(_)
                        | Component::Text(_)
                        | Component::Code(_)
                        | Component::Gauge(_)
                        | Component::Funnel(_)
                        | Component::Pivot(_)
                        | Component::Image(_)
                        | Component::Button(_) => {}
                    },
                }
            }
            None
        }
        walk(&self.dashboard.layout, "layout", component_id)
    }

    fn component_exists(&self, component_id: &str) -> bool {
        fn walk(nodes: &[LayoutNode], prefix: &str, target: &str) -> bool {
            for (index, node) in nodes.iter().enumerate() {
                let path = format!("{prefix}[{index}]");
                match node {
                    LayoutNode::Section(section) => {
                        if walk(&section.children, &format!("{path}.children"), target) {
                            return true;
                        }
                    }
                    LayoutNode::Card(card) => {
                        if walk(&card.children, &format!("{path}.children"), target) {
                            return true;
                        }
                    }
                    LayoutNode::Group(group) => {
                        if walk(&group.children, &format!("{path}.children"), target) {
                            return true;
                        }
                    }
                    LayoutNode::Component(component) => {
                        let id = match component {
                            Component::Plot(block) | Component::Table(block) => block.id.clone(),
                            Component::Metric(card) => card.id.clone(),
                            Component::Gauge(card) => card.id.clone(),
                            Component::Funnel(block) => block.id.clone(),
                            Component::Pivot(block) => block.id.clone(),
                            Component::Image(block) => block.id.clone(),
                            Component::Button(block) => block.id.clone(),
                            Component::Input(_) | Component::Text(_) | Component::Code(_) => None,
                        };
                        if id.as_deref() == Some(target) || path == target {
                            return true;
                        }
                    }
                }
            }
            false
        }
        walk(&self.dashboard.layout, "layout", component_id)
    }
}

/// Apply `mode` (`replace`, `toggle`, `multi`) when storing an incoming
/// selection over the existing one.
fn merge_selection(
    existing: &SelectionValue,
    incoming: SelectionValue,
    mode: SelectionMode,
) -> SelectionValue {
    match (existing, incoming) {
        (_, SelectionValue::None) => SelectionValue::None,
        (SelectionValue::Tuples(current), SelectionValue::Tuples(next))
            if current.columns == next.columns =>
        {
            let mut rows = current.rows.clone();
            match mode {
                SelectionMode::Replace => rows = next.rows,
                SelectionMode::Multi => {
                    for row in next.rows {
                        if !rows.contains(&row) {
                            rows.push(row);
                        }
                    }
                }
                SelectionMode::Toggle => {
                    for row in next.rows {
                        if let Some(position) = rows.iter().position(|existing| existing == &row) {
                            rows.remove(position);
                        } else {
                            rows.push(row);
                        }
                    }
                }
            }
            if rows.is_empty() {
                SelectionValue::None
            } else {
                SelectionValue::Tuples(dash_pred::Relation {
                    columns: current.columns.clone(),
                    rows,
                })
            }
        }
        (
            SelectionValue::Range {
                dimension: current_dimension,
                min: current_min,
                max: current_max,
            },
            SelectionValue::Range {
                dimension,
                min,
                max,
            },
        ) if mode == SelectionMode::Toggle
            && current_dimension == &dimension
            && current_min == &min
            && current_max == &max =>
        {
            SelectionValue::None
        }
        (_, incoming) => incoming,
    }
}

fn literal_state_json(literal: &Literal) -> serde_json::Value {
    match literal {
        Literal::Null => serde_json::Value::Null,
        Literal::Bool(value) => serde_json::Value::Bool(*value),
        Literal::Integer(value) => serde_json::json!(value),
        Literal::Float(value) => serde_json::json!(value),
        Literal::String(value) => serde_json::Value::String(value.clone()),
    }
}

fn selection_state_json(value: &SelectionValue) -> serde_json::Value {
    match value {
        SelectionValue::None => serde_json::json!({ "kind": "none" }),
        SelectionValue::Tuples(relation) => serde_json::json!({
            "kind": "tuples",
            "columns": relation.columns,
            "rows": relation
                .rows
                .iter()
                .map(|row| row.iter().map(literal_state_json).collect::<Vec<_>>())
                .collect::<Vec<_>>(),
        }),
        SelectionValue::Range {
            dimension,
            min,
            max,
        } => serde_json::json!({
            "kind": "range",
            "dimension": dimension,
            "min": min.as_ref().map(literal_state_json),
            "max": max.as_ref().map(literal_state_json),
        }),
    }
}

/// Return the SQL part of a ggsql query (everything before the top-level
/// `VISUALISE` or `TABULATE` clause). Used to fetch the plotted rows for
/// mark-level interaction metadata.
pub fn ggsql_data_sql(query: &str) -> &str {
    let bytes = query.as_bytes();
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$';
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    while i < bytes.len() {
        let byte = bytes[i];
        if in_line_comment {
            if byte == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if byte == b'*' && bytes.get(i + 1) == Some(&b'/') {
                in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_single {
            if byte == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if byte == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        if byte == b'-' && bytes.get(i + 1) == Some(&b'-') {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if byte == b'/' && bytes.get(i + 1) == Some(&b'*') {
            in_block_comment = true;
            i += 2;
            continue;
        }
        if byte == b'\'' {
            in_single = true;
            i += 1;
            continue;
        }
        if byte == b'"' {
            in_double = true;
            i += 1;
            continue;
        }
        if is_word(byte) {
            let start = i;
            let mut end = i;
            while end < bytes.len() && is_word(bytes[end]) {
                end += 1;
            }
            let word = &query[start..end];
            if word.eq_ignore_ascii_case("visualise") || word.eq_ignore_ascii_case("tabulate") {
                return query[..start].trim_end().trim_end_matches(';').trim_end();
            }
            i = end;
            continue;
        }
        i += 1;
    }
    query.trim_end().trim_end_matches(';').trim_end()
}

fn selection_dimensions(value: &SelectionValue) -> Vec<String> {
    match value {
        SelectionValue::None => Vec::new(),
        SelectionValue::Tuples(relation) => relation.columns.clone(),
        SelectionValue::Range { dimension, .. } => vec![dimension.clone()],
    }
}

#[cfg(test)]
mod tests {
    use dash_ir::{
        Component, Dashboard, Dimension, Frontmatter, GgsqlBlock, LayoutNode, Metric, Model, Param,
        ParamKind, Selection, SelectionGesture, SelectionMode, SelfMode, StringMap,
    };
    use dash_pred::{Literal, Relation};

    use super::*;

    fn dashboard() -> Dashboard {
        let mut fm = Frontmatter::default();
        fm.params.insert(
            "region".into(),
            Param {
                label: None,
                kind: ParamKind::Select,
                default: Some(serde_json::json!("North")),
                from: Some("SELECT DISTINCT region FROM main.retail.fct_orders".into()),
                choices: vec![],
                min: None,
                max: None,
                step: None,
                min_chars: None,
                limit: None,
            },
        );
        fm.params.insert(
            "threshold".into(),
            Param {
                label: None,
                kind: ParamKind::Slider,
                default: Some(serde_json::json!(100)),
                from: None,
                choices: vec![],
                min: Some(0.0),
                max: Some(1000.0),
                step: Some(10.0),
                min_chars: None,
                limit: None,
            },
        );
        fm.dimensions.insert(
            "week".into(),
            Dimension {
                from: "date_trunc('WEEK', order_date)".into(),
            },
        );
        fm.dimensions.insert(
            "region".into(),
            Dimension {
                from: "region".into(),
            },
        );
        fm.selections.insert(
            "region_pick".into(),
            Selection {
                from: "trend".into(),
                on: SelectionGesture::Click,
                dimensions: vec!["region".into()],
                mode: SelectionMode::Toggle,
                self_mode: SelfMode::Keep,
                reset_on: vec![],
            },
        );
        fm.models.insert(
            "sales".into(),
            Model {
                sql: "SELECT week, region, SUM(revenue) AS revenue FROM main.retail.fct_orders WHERE region = {{params.region}} GROUP BY 1, 2".into(),
                filter_by: vec!["region_pick".into()],
                execution: None,
            },
        );
        fm.metrics.insert(
            "revenue".into(),
            Metric {
                model: Some("sales".into()),
                expr: "sum(revenue)".into(),
                format: Some("usd".into()),
                label: None,
            },
        );
        let plot = GgsqlBlock {
            id: Some("trend".into()),
            title: None,
            query: "SELECT * FROM {{models.sales}} VISUALISE week AS x, revenue AS y DRAW line"
                .into(),
            attrs: StringMap::new(),
        };
        Dashboard {
            frontmatter: fm,
            layout: vec![LayoutNode::Component(Component::Plot(plot))],
        }
    }

    #[test]
    fn initializes_param_defaults_and_selections() {
        let rt = Runtime::new(dashboard());
        assert_eq!(rt.params()["region"], serde_json::json!("North"));
        assert_eq!(rt.params()["threshold"], serde_json::json!(100));
        assert_eq!(rt.selections()["region_pick"], SelectionValue::None);
    }

    #[test]
    fn set_param_validates_and_updates_rendering() {
        let mut rt = Runtime::new(dashboard());
        rt.set_param("region", serde_json::json!("O'Hare")).unwrap();
        let sql = rt.render_model_sql("sales").unwrap();
        assert!(sql.contains("region = 'O''Hare'"), "sql was {sql}");
        assert!(rt.set_param("missing", serde_json::json!(1)).is_err());
    }

    #[test]
    fn model_sql_without_active_selection_has_no_filter_subquery() {
        let rt = Runtime::new(dashboard());
        let sql = rt.render_model_sql("sales").unwrap();
        assert!(!sql.contains("_dash_base"), "sql was {sql}");
        assert!(sql.starts_with("SELECT week, region"));
    }

    #[test]
    fn selection_filters_model_and_combines_with_and() {
        let mut rt = Runtime::new(dashboard());
        let relation = Relation::new(
            vec!["region".into()],
            vec![
                vec![Literal::String("North".into())],
                vec![Literal::String("South".into())],
            ],
        )
        .unwrap();
        rt.set_selection("region_pick", SelectionValue::Tuples(relation))
            .unwrap();
        let sql = rt.render_model_sql("sales").unwrap();
        assert!(sql.starts_with("SELECT * FROM ("), "sql was {sql}");
        assert!(sql.contains("AS \"_dash_base\""), "sql was {sql}");
        assert!(
            sql.contains("(region IN ('North', 'South'))"),
            "sql was {sql}"
        );
    }

    #[test]
    fn range_selection_uses_dimension_expression() {
        let mut fm = dashboard().frontmatter;
        fm.selections.insert(
            "week_brush".into(),
            Selection {
                from: "trend".into(),
                on: SelectionGesture::Brush,
                dimensions: vec!["week".into()],
                mode: SelectionMode::Replace,
                self_mode: SelfMode::Keep,
                reset_on: vec![],
            },
        );
        fm.models
            .get_mut("sales")
            .unwrap()
            .filter_by
            .push("week_brush".into());
        let mut rt = Runtime::new(Dashboard {
            frontmatter: fm,
            layout: dashboard().layout,
        });
        rt.set_selection(
            "week_brush",
            SelectionValue::Range {
                dimension: "week".into(),
                min: Some(Literal::String("2026-01-01".into())),
                max: Some(Literal::String("2026-03-31".into())),
            },
        )
        .unwrap();
        let sql = rt.render_model_sql("sales").unwrap();
        assert!(
            sql.contains("(date_trunc('WEEK', order_date) BETWEEN '2026-01-01' AND '2026-03-31')"),
            "sql was {sql}"
        );
    }

    #[test]
    fn clearing_selection_removes_filter() {
        let mut rt = Runtime::new(dashboard());
        let relation = Relation::new(
            vec!["region".into()],
            vec![vec![Literal::String("North".into())]],
        )
        .unwrap();
        rt.set_selection("region_pick", SelectionValue::Tuples(relation))
            .unwrap();
        assert!(rt.render_model_sql("sales").unwrap().contains("_dash_base"));
        rt.clear_selection("region_pick").unwrap();
        assert!(!rt.render_model_sql("sales").unwrap().contains("_dash_base"));
        assert!(rt.clear_selection("missing").is_err());
    }

    #[test]
    fn selection_dimensions_must_exist() {
        let mut rt = Runtime::new(dashboard());
        let relation =
            Relation::new(vec!["nope".into()], vec![vec![Literal::String("x".into())]]).unwrap();
        assert!(matches!(
            rt.set_selection("region_pick", SelectionValue::Tuples(relation)),
            Err(RuntimeError::UnknownDimension(_))
        ));
    }

    #[test]
    fn component_query_expands_models_and_ignores_own_selection() {
        let mut rt = Runtime::new(dashboard());
        let relation = Relation::new(
            vec!["region".into()],
            vec![vec![Literal::String("North".into())]],
        )
        .unwrap();
        rt.set_selection("region_pick", SelectionValue::Tuples(relation))
            .unwrap();

        // The source component keeps unfiltered context (`self: keep`).
        let source_sql = rt.render_component_query("trend").unwrap();
        assert!(!source_sql.contains("_dash_base"), "sql was {source_sql}");

        // A different component consuming the same model does get the filter.
        let mut dash = dashboard();
        let table = GgsqlBlock {
            id: Some("detail".into()),
            title: None,
            query: "SELECT * FROM {{models.sales}} TABULATE *".into(),
            attrs: StringMap::new(),
        };
        dash.layout
            .push(LayoutNode::Component(Component::Table(table)));
        let mut rt2 = Runtime::new(dash);
        let relation = Relation::new(
            vec!["region".into()],
            vec![vec![Literal::String("North".into())]],
        )
        .unwrap();
        rt2.set_selection("region_pick", SelectionValue::Tuples(relation))
            .unwrap();
        let table_sql = rt2.render_component_query("detail").unwrap();
        assert!(table_sql.contains("_dash_base"), "sql was {table_sql}");
        assert!(
            table_sql.contains("region IN ('North')"),
            "sql was {table_sql}"
        );
    }

    #[test]
    fn component_query_unknown_component_errors() {
        let rt = Runtime::new(dashboard());
        assert!(matches!(
            rt.render_component_query("missing"),
            Err(RuntimeError::UnknownComponent(_))
        ));
    }

    #[test]
    fn unknown_model_errors() {
        let rt = Runtime::new(dashboard());
        assert!(matches!(
            rt.render_model_sql("missing"),
            Err(RuntimeError::UnknownModel(_))
        ));
    }

    #[test]
    fn base_model_sql_ignores_selection_filters() {
        let mut rt = Runtime::new(dashboard());
        let relation = Relation::new(
            vec!["region".into()],
            vec![vec![Literal::String("South".into())]],
        )
        .unwrap();
        rt.set_selection("region_pick", SelectionValue::Tuples(relation))
            .unwrap();
        let base = rt.render_model_base_sql("sales").unwrap();
        assert!(!base.contains("_dash_base"), "base sql was {base}");
        assert!(base.contains("region = 'North'"), "base sql was {base}");
        let filtered = rt.render_model_sql("sales").unwrap();
        assert!(
            filtered.contains("_dash_base"),
            "filtered sql was {filtered}"
        );
    }

    #[test]
    fn component_query_with_cache_uses_cache_table() {
        let mut rt = Runtime::new(dashboard());
        let relation = Relation::new(
            vec!["region".into()],
            vec![vec![Literal::String("South".into())]],
        )
        .unwrap();
        rt.set_selection("region_pick", SelectionValue::Tuples(relation))
            .unwrap();
        let overrides = BTreeMap::from([("sales".to_string(), "dash_cache_sales".to_string())]);
        let sql = rt
            .render_component_query_with_cache("trend", &overrides)
            .unwrap();
        assert!(sql.contains("dash_cache_sales"), "sql was {sql}");
        // Source component still ignores its own selection.
        assert!(!sql.contains("_dash_base"), "sql was {sql}");
        assert!(
            rt.component_query_source("trend")
                .unwrap()
                .contains("VISUALISE")
        );
    }

    #[test]
    fn runtime_uses_configured_dialect_for_literals_and_identifiers() {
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

        let mut rt = Runtime::new(dashboard()).with_dialect(BacktickDialect);
        rt.set_param("region", serde_json::json!("a\\b'c")).unwrap();
        let base = rt.render_model_base_sql("sales").unwrap();
        assert!(
            base.contains("region = 'a\\\\b\\'c'"),
            "base sql was {base}"
        );

        let relation = Relation::new(
            vec!["region".into()],
            vec![vec![Literal::String("North".into())]],
        )
        .unwrap();
        rt.set_selection("region_pick", SelectionValue::Tuples(relation))
            .unwrap();
        let filtered = rt.render_model_sql("sales").unwrap();
        assert!(
            filtered.contains("AS `_dash_base`"),
            "filtered sql was {filtered}"
        );
        assert!(format!("{:?}", rt.dialect()).contains("BacktickDialect"));

        // Switching back to the default ANSI rendering.
        rt.set_dialect(dash_pred::AnsiDialect);
        let filtered = rt.render_model_sql("sales").unwrap();
        assert!(
            filtered.contains("AS \"_dash_base\""),
            "filtered sql was {filtered}"
        );
    }

    #[test]
    fn metric_sql_aggregates_over_model_with_selection_filter() {
        let mut rt = Runtime::new(dashboard());
        let sql = rt.render_metric_sql("revenue").unwrap();
        assert!(
            sql.contains("SELECT sum(revenue) AS \"value\""),
            "sql was {sql}"
        );
        assert!(sql.contains("FROM (SELECT week, region"), "sql was {sql}");
        assert!(!sql.contains("_dash_base"), "sql was {sql}");

        let relation = Relation::new(
            vec!["region".into()],
            vec![vec![Literal::String("North".into())]],
        )
        .unwrap();
        rt.set_selection("region_pick", SelectionValue::Tuples(relation))
            .unwrap();
        let filtered = rt.render_metric_sql("revenue").unwrap();
        assert!(filtered.contains("_dash_base"), "sql was {filtered}");
        assert!(matches!(
            rt.render_metric_sql("missing"),
            Err(RuntimeError::UnknownMetric(_))
        ));
    }

    #[test]
    fn selection_modes_toggle_and_accumulate() {
        let mut rt = Runtime::new(dashboard());
        let north = Relation::new(
            vec!["region".into()],
            vec![vec![Literal::String("North".into())]],
        )
        .unwrap();
        let south = Relation::new(
            vec!["region".into()],
            vec![vec![Literal::String("South".into())]],
        )
        .unwrap();

        // Mode `toggle` (from the test dashboard): add North, add South,
        // toggle North off, toggle South off.
        rt.set_selection("region_pick", SelectionValue::Tuples(north.clone()))
            .unwrap();
        rt.set_selection("region_pick", SelectionValue::Tuples(south.clone()))
            .unwrap();
        let state = rt.state_json();
        assert_eq!(state["selections"]["region_pick"]["kind"], "tuples");
        assert_eq!(
            state["selections"]["region_pick"]["rows"],
            serde_json::json!([["North"], ["South"]])
        );
        rt.set_selection("region_pick", SelectionValue::Tuples(north.clone()))
            .unwrap();
        assert_eq!(
            rt.selections()["region_pick"],
            SelectionValue::Tuples(south.clone())
        );
        rt.set_selection("region_pick", SelectionValue::Tuples(south.clone()))
            .unwrap();
        assert_eq!(rt.selections()["region_pick"], SelectionValue::None);
        assert_eq!(rt.state_json()["selections"]["region_pick"]["kind"], "none");

        // Mode `replace` keeps only the latest relation.
        rt.dashboard
            .frontmatter
            .selections
            .get_mut("region_pick")
            .unwrap()
            .mode = SelectionMode::Replace;
        rt.set_selection("region_pick", SelectionValue::Tuples(north.clone()))
            .unwrap();
        rt.set_selection("region_pick", SelectionValue::Tuples(south.clone()))
            .unwrap();
        assert_eq!(
            rt.selections()["region_pick"],
            SelectionValue::Tuples(south.clone())
        );

        // Mode `multi` accumulates unique rows.
        rt.dashboard
            .frontmatter
            .selections
            .get_mut("region_pick")
            .unwrap()
            .mode = SelectionMode::Multi;
        rt.set_selection("region_pick", SelectionValue::Tuples(north.clone()))
            .unwrap();
        rt.set_selection("region_pick", SelectionValue::Tuples(south.clone()))
            .unwrap();
        rt.set_selection("region_pick", SelectionValue::Tuples(south.clone()))
            .unwrap();
        let SelectionValue::Tuples(relation) = &rt.selections()["region_pick"] else {
            panic!("expected tuples selection");
        };
        assert_eq!(relation.rows.len(), 2);
    }

    #[test]
    fn range_selection_renders_between_and_toggles() {
        let mut rt = Runtime::new(dashboard());
        let range = SelectionValue::Range {
            dimension: "week".into(),
            min: Some(Literal::String("2026-01-05".into())),
            max: Some(Literal::String("2026-01-12".into())),
        };
        rt.set_selection("region_pick", range.clone()).unwrap();
        let sql = rt.render_model_sql("sales").unwrap();
        assert!(
            sql.contains("BETWEEN '2026-01-05' AND '2026-01-12'"),
            "sql was {sql}"
        );
        let state = rt.state_json();
        assert_eq!(state["selections"]["region_pick"]["kind"], "range");
        assert_eq!(state["selections"]["region_pick"]["dimension"], "week");
        assert_eq!(
            state["selections"]["region_pick"]["min"],
            serde_json::json!("2026-01-05")
        );

        // Toggle mode clears an identical range.
        rt.set_selection("region_pick", range).unwrap();
        assert_eq!(rt.selections()["region_pick"], SelectionValue::None);
    }

    #[test]
    fn reset_on_param_change_clears_selection() {
        let mut d = dashboard();
        d.frontmatter
            .selections
            .get_mut("region_pick")
            .unwrap()
            .reset_on = vec!["region".into()];
        let mut rt = Runtime::new(d);
        let relation = Relation::new(
            vec!["region".into()],
            vec![vec![Literal::String("South".into())]],
        )
        .unwrap();
        rt.set_selection("region_pick", SelectionValue::Tuples(relation))
            .unwrap();
        rt.set_param("threshold", serde_json::json!(50)).unwrap();
        assert_ne!(rt.selections()["region_pick"], SelectionValue::None);
        rt.set_param("region", serde_json::json!("South")).unwrap();
        assert_eq!(rt.selections()["region_pick"], SelectionValue::None);
    }

    #[test]
    fn data_sql_strips_visualise_and_tabulate_clauses() {
        assert_eq!(
            ggsql_data_sql("SELECT * FROM t WHERE note = 'VISUALISE'\nVISUALISE x AS x DRAW point"),
            "SELECT * FROM t WHERE note = 'VISUALISE'"
        );
        assert_eq!(
            ggsql_data_sql("SELECT a FROM t TABULATE a"),
            "SELECT a FROM t"
        );
        assert_eq!(ggsql_data_sql("SELECT 1;"), "SELECT 1");
        assert_eq!(
            ggsql_data_sql("SELECT '--' AS a /* VISUALISE */ FROM t VISUALISE a AS x"),
            "SELECT '--' AS a /* VISUALISE */ FROM t"
        );
    }

    #[test]
    fn search_select_choices_escape_query_and_apply_limit() {
        let mut d = dashboard();
        d.frontmatter.params.insert(
            "gene".into(),
            Param {
                label: Some("Gene".into()),
                kind: dash_ir::ParamKind::SearchSelect,
                default: Some(serde_json::json!("TP53")),
                from: Some(
                    "SELECT gene FROM genes WHERE lower(gene) LIKE '%' || lower({{search.q}}) || '%' ORDER BY gene LIMIT {{search.limit}}"
                        .into(),
                ),
                choices: vec![],
                min: None,
                max: None,
                step: None,
                min_chars: Some(1),
                limit: Some(25),
            },
        );
        let rt = Runtime::new(d);
        let sql = rt.render_search_choices_sql("gene", "O'Hare").unwrap();
        assert!(
            sql.contains("lower('O''Hare')") && sql.ends_with("LIMIT 25"),
            "sql was {sql}"
        );
        assert!(matches!(
            rt.render_search_choices_sql("region", "x"),
            Err(RuntimeError::ParamNotSearchSelect(_))
        ));
        assert!(matches!(
            rt.render_search_choices_sql("missing", "x"),
            Err(RuntimeError::UnknownParam(_))
        ));
    }

    fn multi_dashboard() -> Dashboard {
        let mut d = dashboard();
        d.frontmatter.params.insert(
            "regions".into(),
            Param {
                label: None,
                kind: ParamKind::MultiSelect,
                default: Some(serde_json::json!(["North"])),
                from: None,
                choices: vec![
                    serde_json::json!("North"),
                    serde_json::json!("South"),
                    serde_json::json!("West"),
                ],
                min: None,
                max: None,
                step: None,
                min_chars: None,
                limit: None,
            },
        );
        d.frontmatter.models.get_mut("sales").unwrap().sql =
            "SELECT week, region, revenue FROM orders WHERE region IN {{params.regions}}".into();
        d
    }

    #[test]
    fn multi_select_modes_add_remove_and_toggle_values() {
        let mut rt = Runtime::new(multi_dashboard());
        rt.set_param_with_mode("regions", serde_json::json!("South"), ParamSetMode::Add)
            .unwrap();
        assert_eq!(
            rt.params()["regions"],
            serde_json::json!(["North", "South"])
        );
        // Adding an existing value does not duplicate it.
        rt.set_param_with_mode("regions", serde_json::json!(["South"]), ParamSetMode::Add)
            .unwrap();
        assert_eq!(
            rt.params()["regions"],
            serde_json::json!(["North", "South"])
        );
        rt.set_param_with_mode(
            "regions",
            serde_json::json!(["North"]),
            ParamSetMode::Remove,
        )
        .unwrap();
        assert_eq!(rt.params()["regions"], serde_json::json!(["South"]));
        rt.set_param_with_mode("regions", serde_json::json!("West"), ParamSetMode::Toggle)
            .unwrap();
        assert_eq!(rt.params()["regions"], serde_json::json!(["South", "West"]));
        rt.set_param_with_mode("regions", serde_json::json!("South"), ParamSetMode::Toggle)
            .unwrap();
        assert_eq!(rt.params()["regions"], serde_json::json!(["West"]));
        // Removing the last value keeps the documented `[] -> (NULL)` semantics.
        rt.set_param_with_mode("regions", serde_json::json!(["West"]), ParamSetMode::Remove)
            .unwrap();
        assert_eq!(rt.params()["regions"], serde_json::json!([]));
        let sql = rt.render_model_sql("sales").unwrap();
        assert!(sql.contains("IN (NULL)"), "sql was {sql}");
        // Modes other than replace are rejected for non multi_select params.
        assert!(matches!(
            rt.set_param_with_mode("region", serde_json::json!("South"), ParamSetMode::Toggle),
            Err(RuntimeError::ParamModeNotAllowed(_))
        ));
    }

    #[test]
    fn apply_action_resets_params_and_selections_and_sets_params() {
        let mut d = multi_dashboard();
        d.frontmatter
            .selections
            .get_mut("region_pick")
            .unwrap()
            .reset_on = vec!["regions".into()];
        let mut rt = Runtime::new(d);
        let relation = Relation::new(
            vec!["region".into()],
            vec![vec![Literal::String("South".into())]],
        )
        .unwrap();
        rt.set_selection("region_pick", SelectionValue::Tuples(relation.clone()))
            .unwrap();
        rt.set_param("threshold", serde_json::json!(10)).unwrap();
        rt.apply_action(&ComponentAction {
            kind: ActionType::SetParam,
            name: Some("regions".into()),
            value: Some(serde_json::json!("South")),
            mode: ParamSetMode::Add,
            tab: None,
            url: None,
        })
        .unwrap();
        assert_eq!(
            rt.params()["regions"],
            serde_json::json!(["North", "South"])
        );
        // Changing `regions` cleared the selection via reset_on.
        assert_eq!(rt.selections()["region_pick"], SelectionValue::None);

        rt.set_selection("region_pick", SelectionValue::Tuples(relation))
            .unwrap();
        rt.apply_action(&ComponentAction {
            kind: ActionType::ResetSelections,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(rt.selections()["region_pick"], SelectionValue::None);
        assert_eq!(rt.params()["threshold"], serde_json::json!(10));

        rt.apply_action(&ComponentAction {
            kind: ActionType::ResetParams,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(rt.params()["threshold"], serde_json::json!(100));
        assert_eq!(rt.params()["regions"], serde_json::json!(["North"]));
        assert_eq!(rt.params()["region"], serde_json::json!("North"));
        // Client-only actions are accepted as no-ops.
        rt.apply_action(&ComponentAction {
            kind: ActionType::SwitchTab,
            tab: Some("overview".into()),
            ..Default::default()
        })
        .unwrap();
    }
}

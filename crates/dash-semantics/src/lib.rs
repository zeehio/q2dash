//! Static semantic validation of a dashboard before execution.

pub mod template;

pub use template::{RefKind, SqlContext, TemplateError, TemplateRef, render_template, scan_refs};

use std::collections::{BTreeMap, BTreeSet};

use dash_ir::grid::{
    GridPlacement, dashboard_uses_grid, is_sidebar, is_tab_group, is_tabs_group, node_placement,
    tab_identity,
};
use dash_ir::{
    ActionType, AreaShape, ButtonBlock, Component, ComponentAction, Dashboard, ExportFormat,
    ExportSetting, FunnelBlock, GaugeCard, GroupNode, ImageBlock, LayoutNode, ParamKind,
    ParamSetMode, PivotAgg, PivotBlock, PivotTotals, SelectionGesture, SelfMode, SourceSpan,
    StringMap,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    pub code: String,
    pub path: String,
    pub message: String,
    /// Source location from the QMD adapter, when available.
    pub span: Option<SourceSpan>,
}

/// Look up the source span for a diagnostic path, falling back to parent
/// paths (`params.region.from` -> `params.region`).
pub fn span_for_path(dashboard: &Dashboard, path: &str) -> Option<SourceSpan> {
    let spans = &dashboard.frontmatter.source_spans;
    if let Some(span) = spans.get(path) {
        return Some(*span);
    }
    let mut candidate = path;
    while let Some((parent, _)) = candidate.rsplit_once('.') {
        if let Some(span) = spans.get(parent) {
            return Some(*span);
        }
        candidate = parent;
    }
    None
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValidationReport {
    pub diagnostics: Vec<Diagnostic>,
}

impl ValidationReport {
    pub fn is_valid(&self) -> bool {
        !self
            .diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error)
    }

    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
    }

    pub fn warnings(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Warning)
    }
}

/// Validate a dashboard and return all diagnostics found.
pub fn validate(dashboard: &Dashboard) -> ValidationReport {
    let mut validator = Validator::new(dashboard);
    validator.run();
    ValidationReport {
        diagnostics: validator.diagnostics,
    }
}

const IMAGE_LIMIT_PER_FILE: u64 = 5 * 1024 * 1024;
const IMAGE_LIMIT_TOTAL: u64 = 20 * 1024 * 1024;

/// Filesystem-backed checks for `.image` components that need the QMD
/// directory: local file existence, per-image (5 MB) and total (20 MB)
/// embedding size warnings.
pub fn validate_image_files(dashboard: &Dashboard, base_dir: &std::path::Path) -> ValidationReport {
    fn walk(
        nodes: &[LayoutNode],
        prefix: &str,
        dashboard: &Dashboard,
        base_dir: &std::path::Path,
        total: &mut u64,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        for (index, node) in nodes.iter().enumerate() {
            let path = format!("{prefix}[{index}]");
            match node {
                LayoutNode::Section(section) => walk(
                    &section.children,
                    &format!("{path}.children"),
                    dashboard,
                    base_dir,
                    total,
                    diagnostics,
                ),
                LayoutNode::Card(card) => walk(
                    &card.children,
                    &format!("{path}.children"),
                    dashboard,
                    base_dir,
                    total,
                    diagnostics,
                ),
                LayoutNode::Group(group) => walk(
                    &group.children,
                    &format!("{path}.children"),
                    dashboard,
                    base_dir,
                    total,
                    diagnostics,
                ),
                LayoutNode::Component(Component::Image(block)) => {
                    let src = block.src.trim();
                    let lower = src.to_ascii_lowercase();
                    if src.is_empty()
                        || lower.starts_with("http://")
                        || lower.starts_with("https://")
                        || lower.starts_with("data:")
                        || lower.starts_with("file:")
                        || lower.starts_with("javascript:")
                    {
                        continue;
                    }
                    let local = std::path::Path::new(src);
                    if local.is_absolute() {
                        diagnostics.push(Diagnostic {
                            severity: Severity::Error,
                            code: "image_invalid_src".into(),
                            path: format!("{path}.src"),
                            message: "local image paths must be relative to the QMD".into(),
                            span: span_for_path(dashboard, &path),
                        });
                        continue;
                    }
                    let full = base_dir.join(local);
                    match std::fs::metadata(&full) {
                        Ok(metadata) if metadata.is_file() => {
                            let size = metadata.len();
                            if size > IMAGE_LIMIT_PER_FILE {
                                diagnostics.push(Diagnostic {
                                    severity: Severity::Warning,
                                    code: "image_too_large".into(),
                                    path: path.clone(),
                                    message: format!(
                                        "image {} is {:.1} MB (above the 5 MB per-image limit)",
                                        src,
                                        size as f64 / (1024.0 * 1024.0)
                                    ),
                                    span: span_for_path(dashboard, &path),
                                });
                            }
                            *total += size;
                            if *total > IMAGE_LIMIT_TOTAL {
                                diagnostics.push(Diagnostic {
                                    severity: Severity::Warning,
                                    code: "image_too_large".into(),
                                    path: path.clone(),
                                    message: "total embedded image size exceeds 20 MB".into(),
                                    span: span_for_path(dashboard, &path),
                                });
                            }
                        }
                        _ => diagnostics.push(Diagnostic {
                            severity: Severity::Error,
                            code: "image_missing_file".into(),
                            path: format!("{path}.src"),
                            message: format!(
                                "local image {} does not exist relative to the QMD",
                                src
                            ),
                            span: span_for_path(dashboard, &path),
                        }),
                    }
                }
                LayoutNode::Component(_) => {}
            }
        }
    }
    let mut diagnostics = Vec::new();
    let mut total = 0u64;
    walk(
        &dashboard.layout,
        "layout",
        dashboard,
        base_dir,
        &mut total,
        &mut diagnostics,
    );
    ValidationReport { diagnostics }
}

/// Append [`validate_image_files`] diagnostics to an existing report.
pub fn extend_image_file_checks(
    report: &mut ValidationReport,
    dashboard: &Dashboard,
    base_dir: &std::path::Path,
) {
    report
        .diagnostics
        .extend(validate_image_files(dashboard, base_dir).diagnostics);
}

struct Validator<'a> {
    dashboard: &'a Dashboard,
    diagnostics: Vec<Diagnostic>,
    component_ids: BTreeMap<String, String>,
}

impl<'a> Validator<'a> {
    fn new(dashboard: &'a Dashboard) -> Self {
        Self {
            dashboard,
            diagnostics: Vec::new(),
            component_ids: BTreeMap::new(),
        }
    }

    fn error(&mut self, code: &str, path: impl Into<String>, message: impl Into<String>) {
        let path = path.into();
        let span = span_for_path(self.dashboard, &path);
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
        let span = span_for_path(self.dashboard, &path);
        self.diagnostics.push(Diagnostic {
            severity: Severity::Warning,
            code: code.to_string(),
            path,
            message: message.into(),
            span,
        });
    }

    fn run(&mut self) {
        self.check_sources();
        self.check_dimensions();
        self.check_params();
        self.collect_components();
        self.check_export();
        self.check_components();
        self.check_metrics();
        self.check_models();
        self.check_model_cycles();
        self.check_selections();
        self.check_grid_layout();
    }

    fn check_export(&mut self) {
        if let Some(ExportSetting::Config(config)) = &self.dashboard.frontmatter.export {
            for key in config.extra.keys() {
                self.error(
                    "export_invalid_config",
                    format!("export.{key}"),
                    format!("unknown export option {key:?}; expected formats or max_rows"),
                );
            }
            if let Some(formats) = &config.formats {
                for (index, raw) in formats.iter().enumerate() {
                    let valid =
                        ExportFormat::parse_id(raw).is_some_and(|format| format.id() == raw.trim());
                    if !valid {
                        self.error(
                            "export_invalid_format",
                            format!("export.formats[{index}]"),
                            format!(
                                "unknown export format {raw:?}; expected one of svg, pdf, png, csv, xlsx"
                            ),
                        );
                    }
                }
            }
            if config.max_rows.is_some() && config.max_rows().is_none() {
                self.error(
                    "export_invalid_max_rows",
                    "export.max_rows",
                    "export.max_rows must be a positive integer",
                );
            }
        }
        let mut paths = Vec::new();
        collect_component_paths(&self.dashboard.layout, "layout", &mut paths);
        for (path, component) in paths {
            let attrs: Option<&StringMap> = match component {
                Component::Plot(block) | Component::Table(block) => Some(&block.attrs),
                Component::Metric(card) => Some(&card.attrs),
                Component::Gauge(card) => Some(&card.attrs),
                Component::Funnel(block) => Some(&block.attrs),
                Component::Pivot(block) => Some(&block.attrs),
                Component::Image(block) => Some(&block.attrs),
                Component::Button(block) => Some(&block.attrs),
                Component::Input(input) => Some(&input.attrs),
                Component::Code(block) => Some(&block.attrs),
                Component::Text(_) => None,
            };
            if let Some(value) = attrs.and_then(|attrs| attrs.get("export")) {
                let normalized = value.trim().to_ascii_lowercase();
                if normalized != "true" && normalized != "false" {
                    self.error(
                        "export_invalid_component_option",
                        format!("{path}.export"),
                        format!("component export option must be true or false, got {value:?}"),
                    );
                }
            }
        }
    }

    fn check_sources(&mut self) {
        for (name, source) in &self.dashboard.frontmatter.sources {
            if source.ggsql_uri.trim().is_empty() {
                self.error(
                    "source_empty_ggsql_uri",
                    format!("sources.{name}.ggsql_uri"),
                    "source ggsql_uri must not be empty",
                );
            }
        }
    }

    fn check_dimensions(&mut self) {
        for (name, dimension) in &self.dashboard.frontmatter.dimensions {
            let path = format!("dimensions.{name}.from");
            if dimension.from.trim().is_empty() {
                self.error(
                    "dimension_empty_from",
                    path,
                    "dimension expression must not be empty",
                );
                continue;
            }
            self.check_refs(&dimension.from, &path, false);
        }
    }

    fn check_params(&mut self) {
        for (name, param) in &self.dashboard.frontmatter.params {
            let path = format!("params.{name}");
            let mut search_query = false;
            match param.kind {
                ParamKind::Select | ParamKind::MultiSelect => {
                    let has_from = param.from.as_deref().is_some_and(|s| !s.trim().is_empty());
                    if !has_from && param.choices.is_empty() {
                        self.error(
                            "param_missing_choices",
                            path.clone(),
                            "select/multi_select parameter needs either `from` or static `choices`",
                        );
                    }
                }
                ParamKind::SearchSelect => {
                    let from = param.from.as_deref().unwrap_or_default();
                    if from.trim().is_empty() {
                        self.error(
                            "param_missing_choices",
                            path.clone(),
                            "search_select parameter needs a `from` query using {{search.q}}",
                        );
                    } else if let Ok(refs) = scan_refs(from) {
                        search_query = refs
                            .iter()
                            .any(|r| r.kind == RefKind::Search && r.name == "q");
                    }
                    if !from.trim().is_empty() && !search_query {
                        self.error(
                            "param_search_missing_query",
                            format!("{path}.from"),
                            "search_select `from` query must use {{search.q}} to filter as the user types",
                        );
                    }
                }
                ParamKind::Slider => {
                    if let (Some(min), Some(max)) = (param.min, param.max)
                        && min > max
                    {
                        self.error(
                            "param_slider_range",
                            path.clone(),
                            format!("slider min ({min}) is greater than max ({max})"),
                        );
                    }
                }
                _ => {}
            }
            if let Some(from) = &param.from {
                self.check_refs(
                    from,
                    &format!("{path}.from"),
                    param.kind == ParamKind::SearchSelect,
                );
            }
        }
    }

    fn collect_components(&mut self) {
        let mut ids = Vec::new();
        collect_ids(&self.dashboard.layout, "layout", &mut ids);
        for (id, kind, path) in ids {
            if let Some(previous) = self.component_ids.get(&id) {
                self.error(
                    "component_id_duplicate",
                    path,
                    format!("component id {id:?} is already used by {previous}"),
                );
            } else {
                self.component_ids.insert(id, kind);
            }
        }
    }

    fn check_components(&mut self) {
        let mut paths = Vec::new();
        collect_component_paths(&self.dashboard.layout, "layout", &mut paths);
        for (path, component) in paths {
            let component = component.clone();
            match &component {
                Component::Plot(block) => {
                    let query = block.query.trim();
                    if query.is_empty() {
                        self.error(
                            "component_empty_query",
                            format!("{path}.query"),
                            "plot query is empty",
                        );
                    } else {
                        let upper = query.to_ascii_uppercase();
                        if !upper.contains("VISUALISE") && !upper.contains("VISUALIZE") {
                            self.error(
                                "plot_missing_visualise",
                                format!("{path}.query"),
                                "plot block must contain a VISUALISE clause",
                            );
                        }
                        self.check_refs(query, &format!("{path}.query"), false);
                    }
                }
                Component::Table(block) => {
                    let query = block.query.trim();
                    if query.is_empty() {
                        self.error(
                            "component_empty_query",
                            format!("{path}.query"),
                            "table query is empty",
                        );
                    } else {
                        if !query.to_ascii_uppercase().contains("TABULATE") {
                            self.error(
                                "table_missing_tabulate",
                                format!("{path}.query"),
                                "table block must contain a TABULATE clause",
                            );
                        }
                        self.check_refs(query, &format!("{path}.query"), false);
                    }
                }
                Component::Metric(card) => {
                    if card.metric.trim().is_empty() {
                        self.error(
                            "metric_card_missing_metric",
                            format!("{path}.metric"),
                            "KPI card must name a metric",
                        );
                    } else if !self
                        .dashboard
                        .frontmatter
                        .metrics
                        .contains_key(&card.metric)
                    {
                        self.error(
                            "unknown_metric",
                            format!("{path}.metric"),
                            format!("unknown metric {:?}", card.metric),
                        );
                    }
                }
                Component::Input(input) => {
                    if input.param.trim().is_empty() {
                        self.error(
                            "input_missing_param",
                            format!("{path}.param"),
                            "input placeholder must name a parameter",
                        );
                    } else if !self.dashboard.frontmatter.params.contains_key(&input.param) {
                        self.error(
                            "unknown_param",
                            format!("{path}.param"),
                            format!("unknown parameter {:?}", input.param),
                        );
                    }
                }
                Component::Gauge(card) => self.check_gauge(&path, card),
                Component::Funnel(block) => self.check_funnel(&path, block),
                Component::Pivot(block) => self.check_pivot(&path, block),
                Component::Image(block) => self.check_image(&path, block),
                Component::Button(block) => self.check_button(&path, block),
                Component::Text(_) | Component::Code(_) => {}
            }
        }
    }

    fn check_gauge(&mut self, path: &str, card: &GaugeCard) {
        if card.metric.trim().is_empty() {
            self.error(
                "gauge_missing_metric",
                format!("{path}.metric"),
                "gauge must name a metric",
            );
        } else if !self
            .dashboard
            .frontmatter
            .metrics
            .contains_key(&card.metric)
        {
            self.error(
                "gauge_unknown_metric",
                format!("{path}.metric"),
                format!("unknown metric {:?}", card.metric),
            );
        }
        let parse_error = ["min", "max", "target"].iter().any(|key| {
            card.attrs.get(*key).is_some_and(|raw| {
                raw.trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .is_none()
            })
        });
        let min = card.min.unwrap_or(0.0);
        let max = card.max.unwrap_or(100.0);
        if parse_error || !min.is_finite() || !max.is_finite() || min >= max {
            self.error(
                "gauge_invalid_range",
                path,
                format!("gauge needs finite min < max (got {min} and {max})"),
            );
        }
        let mut previous = f64::NEG_INFINITY;
        for threshold in &card.thresholds {
            if !matches!(
                threshold.color.as_str(),
                "ok" | "warning" | "danger" | "accent" | "neutral"
            ) {
                self.error(
                    "gauge_invalid_threshold",
                    path,
                    format!("unknown gauge threshold colour {:?}", threshold.color),
                );
            }
            if !threshold.to.is_finite() || threshold.to < previous {
                self.error(
                    "gauge_invalid_threshold",
                    path,
                    "gauge thresholds must be finite and ordered by `to`",
                );
            }
            previous = threshold.to;
        }
    }

    fn check_funnel(&mut self, path: &str, block: &FunnelBlock) {
        if block.stages.is_empty() {
            self.error("funnel_no_stages", path, "funnel needs at least one stage");
        }
        for stage in &block.stages {
            if stage.metric.trim().is_empty()
                || !self
                    .dashboard
                    .frontmatter
                    .metrics
                    .contains_key(&stage.metric)
            {
                self.error(
                    "funnel_unknown_metric",
                    format!("{path}.stages"),
                    format!("unknown funnel stage metric {:?}", stage.metric),
                );
            }
            if let Some(value) = &stage.value
                && (value.is_null() || value.is_array() || value.is_object())
            {
                self.error(
                    "funnel_invalid_selection_dimension",
                    format!("{path}.stages"),
                    "funnel stage `value` must be a non-null scalar",
                );
            }
        }
        if let Some(dimension) = &block.selection_dimension
            && !self
                .dashboard
                .frontmatter
                .dimensions
                .contains_key(dimension)
        {
            self.error(
                "funnel_invalid_selection_dimension",
                path,
                format!("unknown funnel selection dimension {dimension:?}"),
            );
        }
    }

    fn check_pivot(&mut self, path: &str, block: &PivotBlock) {
        if block.model.trim().is_empty() {
            self.error("pivot_missing_model", path, "pivot must name a model");
        } else if !self.dashboard.frontmatter.models.contains_key(&block.model) {
            self.error(
                "pivot_unknown_model",
                path,
                format!("unknown pivot model {:?}", block.model),
            );
        }
        if block.rows.is_empty() {
            self.error(
                "pivot_no_rows",
                path,
                "pivot needs at least one row dimension",
            );
        }
        if block.columns.len() != 1 {
            self.error(
                "pivot_no_columns",
                path,
                "pivot needs exactly one column dimension",
            );
        }
        if block.values.is_empty() {
            self.error("pivot_no_values", path, "pivot needs at least one value");
        }
        for value in &block.values {
            if value.column.trim().is_empty() {
                self.error("pivot_invalid_value", path, "pivot value needs a `column`");
            }
            if value.column.trim() == "*" && value.agg != PivotAgg::Count {
                self.error(
                    "pivot_invalid_value",
                    path,
                    "pivot value column `*` is only valid with `agg: count`",
                );
            }
            if value.agg == PivotAgg::Concat {
                if value.separator.as_deref().is_some_and(|sep| sep.is_empty()) {
                    self.error(
                        "pivot_invalid_value",
                        path,
                        "concat separator must not be empty",
                    );
                }
                if value.distinct && value.order == dash_ir::ConcatOrder::None {
                    // fine: distinct unordered is allowed; kept for clarity
                }
            }
            if let Some(format) = &value.format
                && !is_valid_metric_format(format)
            {
                self.error(
                    "pivot_invalid_format",
                    path,
                    format!("invalid pivot value format {format:?}"),
                );
            }
        }
        if block.subtotals && block.rows.len() < 2 {
            self.error(
                "pivot_invalid_subtotals",
                path,
                "`subtotals: true` requires at least two row dimensions",
            );
        }
        if let Some(size) = block.page_size
            && !(1..=500).contains(&size)
        {
            self.error(
                "pivot_invalid_page_size",
                path,
                "pivot `page_size` must be between 1 and 500",
            );
        }
        let _ = (block.totals, PivotTotals::None, PivotAgg::Sum);
    }

    fn check_image(&mut self, path: &str, block: &ImageBlock) {
        if block.src.trim().is_empty() {
            self.error(
                "image_missing_src",
                format!("{path}.src"),
                "image needs a `src`",
            );
        } else {
            let src = block.src.trim().to_ascii_lowercase();
            if src.starts_with("data:")
                || src.starts_with("file:")
                || src.starts_with("javascript:")
                || (block.src.contains("://")
                    && !src.starts_with("http://")
                    && !src.starts_with("https://"))
            {
                self.error(
                    "image_invalid_src",
                    format!("{path}.src"),
                    "image src must be a local relative path or an http(s) URL",
                );
            }
        }
        if block.alt.trim().is_empty() {
            self.error(
                "image_missing_alt",
                format!("{path}.alt"),
                "image needs a non-empty `alt`",
            );
        }
        if let Some(fit) = block.attrs.get("fit")
            && !matches!(
                fit.trim().to_ascii_lowercase().as_str(),
                "contain" | "cover"
            )
        {
            self.error(
                "image_invalid_fit",
                path,
                "image `fit` must be `contain` or `cover`",
            );
        }
        let has_areas = !block.areas.is_empty();
        let has_model = block
            .areas_model
            .as_deref()
            .is_some_and(|m| !m.trim().is_empty());
        if has_areas && has_model {
            self.error(
                "image_areas_conflict",
                path,
                "image cannot declare both `areas` and `areas_model`",
            );
        }
        if has_areas {
            if block.areas.len() > 500 {
                self.error(
                    "image_too_many_areas",
                    path,
                    "image defines more than 500 active areas",
                );
            }
            let image_selections: Vec<(&String, &dash_ir::Selection)> = match &block.id {
                Some(id) => self
                    .dashboard
                    .frontmatter
                    .selections
                    .iter()
                    .filter(|(_, sel)| &sel.from == id)
                    .collect(),
                None => Vec::new(),
            };
            for area in &block.areas {
                if area.label.trim().is_empty() {
                    self.error(
                        "image_invalid_area",
                        path,
                        "each active area needs a `label`",
                    );
                }
                let geometry_ok = match area.shape {
                    AreaShape::Rect => {
                        area.x.is_some()
                            && area.y.is_some()
                            && area.w.is_some()
                            && area.h.is_some()
                            && area.w.unwrap_or(0.0) > 0.0
                            && area.h.unwrap_or(0.0) > 0.0
                    }
                    AreaShape::Circle => {
                        area.cx.is_some()
                            && area.cy.is_some()
                            && area.r.is_some()
                            && area.r.unwrap_or(0.0) > 0.0
                    }
                    AreaShape::Poly => area.points.len() >= 3,
                };
                if !geometry_ok {
                    self.error(
                        "image_invalid_area_shape",
                        path,
                        "active area has incomplete or invalid geometry",
                    );
                }
                if area.selection.is_some() && area.action.is_some() {
                    self.error(
                        "image_invalid_area",
                        path,
                        "an active area cannot combine `selection` and `action`",
                    );
                }
                if let Some(action) = &area.action {
                    self.check_action(action, path, false);
                }
                if let Some(selection_name) = &area.selection {
                    let Some((_, selection)) = image_selections
                        .iter()
                        .find(|(name, _)| *name == selection_name)
                    else {
                        self.error(
                            "image_area_selection_mismatch",
                            path,
                            format!(
                                "area selection {selection_name:?} is not declared for this image"
                            ),
                        );
                        continue;
                    };
                    let keys: Vec<&String> = area.values.keys().collect();
                    let dims: Vec<&String> = selection.dimensions.iter().collect();
                    if keys.len() != dims.len()
                        || dims.iter().any(|dim| !area.values.contains_key(*dim))
                    {
                        self.error(
                            "image_area_selection_mismatch",
                            path,
                            "area `values` keys must match the selection dimensions",
                        );
                    }
                    for value in area.values.values() {
                        let valid = match value {
                            serde_json::Value::Null => false,
                            serde_json::Value::Array(items) => {
                                !items.is_empty()
                                    && items.iter().all(|item| {
                                        !item.is_null() && !item.is_array() && !item.is_object()
                                    })
                            }
                            serde_json::Value::Object(_) => false,
                            _ => true,
                        };
                        if !valid {
                            self.error("image_invalid_area_values", path, "area `values` must contain non-null scalars or non-empty lists of scalars");
                        }
                    }
                }
            }
        }
        if has_model {
            let model_name = block.areas_model.as_deref().unwrap_or_default().trim();
            if !self.dashboard.frontmatter.models.contains_key(model_name) {
                self.error(
                    "image_unknown_areas_model",
                    path,
                    format!("unknown areas model {model_name:?}"),
                );
            } else if let Some(model) = self.dashboard.frontmatter.models.get(model_name)
                && let Some(image_id) = &block.id
            {
                for filter in &model.filter_by {
                    if let Some(selection) = self.dashboard.frontmatter.selections.get(filter)
                        && &selection.from == image_id
                    {
                        self.error("image_areas_model_self_filter", path, "areas model cannot be filtered by a selection emitted by the same image");
                    }
                }
            }
            if block.area_shape == AreaShape::Poly {
                self.error(
                    "image_areas_model_poly",
                    path,
                    "`area_shape: poly` is not supported with `areas_model`",
                );
            }
            let count = match &block.id {
                Some(id) => self
                    .dashboard
                    .frontmatter
                    .selections
                    .values()
                    .filter(|sel| &sel.from == id)
                    .count(),
                None => 0,
            };
            if block.id.is_none() || count != 1 {
                self.error(
                    "image_areas_model_unsupported",
                    path,
                    "`areas_model` needs exactly one selection emitted by this image",
                );
            }
            let shape_ok = match block.attrs.get("area_shape") {
                None => true,
                Some(value) => matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "rect" | "circle"
                ),
            };
            if !shape_ok {
                self.error(
                    "image_invalid_area_shape",
                    path,
                    "`area_shape` with `areas_model` must be `rect` or `circle`",
                );
            }
        }
    }

    fn check_button(&mut self, path: &str, block: &ButtonBlock) {
        if block.label.trim().is_empty() {
            self.error(
                "button_missing_label",
                path,
                "button needs a non-empty `label`",
            );
        }
        if let Some(style) = block.attrs.get("style")
            && !matches!(
                style.trim().to_ascii_lowercase().as_str(),
                "secondary" | "primary" | "danger"
            )
        {
            self.error(
                "button_invalid_style",
                path,
                "button style must be `secondary`, `primary` or `danger`",
            );
        }
        match &block.action {
            Some(action) => self.check_action(action, path, true),
            None => self.error("button_missing_action", path, "button needs an `action`"),
        }
    }

    fn check_action(&mut self, action: &ComponentAction, path: &str, button: bool) {
        match action.kind {
            ActionType::ResetSelections | ActionType::ResetParams => {}
            ActionType::SetParam => {
                let prefix = if button { "button" } else { "image" };
                let _ = prefix;
                let Some(name) = action
                    .name
                    .as_deref()
                    .filter(|name| !name.trim().is_empty())
                else {
                    self.error(
                        if button {
                            "button_invalid_action"
                        } else {
                            "image_invalid_area_action"
                        },
                        path,
                        "set_param needs a parameter `name`",
                    );
                    return;
                };
                let Some(param) = self.dashboard.frontmatter.params.get(name) else {
                    self.error(
                        "button_unknown_param",
                        path,
                        format!("unknown parameter {name:?}"),
                    );
                    return;
                };
                if action.mode != ParamSetMode::Replace && param.kind != ParamKind::MultiSelect {
                    self.error(
                        "button_invalid_param_mode",
                        path,
                        "add/remove/toggle are only valid for multi_select parameters",
                    );
                }
                let Some(value) = &action.value else {
                    self.error(
                        "button_invalid_param_value",
                        path,
                        "set_param needs a `value`",
                    );
                    return;
                };
                let valid = match param.kind {
                    ParamKind::MultiSelect => match value {
                        serde_json::Value::Array(items) => items
                            .iter()
                            .all(|item| !item.is_null() && !item.is_array() && !item.is_object()),
                        serde_json::Value::Null | serde_json::Value::Object(_) => false,
                        _ => true,
                    },
                    ParamKind::Toggle => value.is_boolean(),
                    ParamKind::Slider => value.as_f64().is_some(),
                    ParamKind::DateRange => value.as_array().is_some_and(|items| items.len() == 2),
                    ParamKind::Select
                    | ParamKind::SearchSelect
                    | ParamKind::Search
                    | ParamKind::Text => {
                        value.is_string() || value.is_number() || value.is_boolean()
                    }
                };
                if !valid {
                    self.error(
                        "button_invalid_param_value",
                        path,
                        format!("value is not valid for parameter {name:?}"),
                    );
                } else if !param.choices.is_empty() {
                    let values: Vec<&serde_json::Value> = match value {
                        serde_json::Value::Array(items) => items.iter().collect(),
                        other => vec![other],
                    };
                    if values.iter().any(|item| !param.choices.contains(item)) {
                        self.error(
                            "button_invalid_param_value",
                            path,
                            format!("value is not one of parameter {name:?} choices"),
                        );
                    }
                }
            }
            ActionType::SwitchTab => {
                let Some(tab) = action.tab.as_deref().filter(|tab| !tab.trim().is_empty()) else {
                    self.error("button_invalid_action", path, "switch_tab needs a `tab`");
                    return;
                };
                let mut tabs = BTreeSet::new();
                collect_tab_ids(&self.dashboard.layout, &mut tabs);
                if !tabs.contains(tab) {
                    self.error("button_unknown_tab", path, format!("unknown tab {tab:?}"));
                }
            }
            ActionType::OpenUrl => {
                let url = action.url.as_deref().unwrap_or_default().trim();
                let lower = url.to_ascii_lowercase();
                if !(lower.starts_with("https://")
                    || lower.starts_with("http://")
                    || lower.starts_with("mailto:"))
                    || url.contains(char::is_whitespace)
                {
                    self.error(
                        "button_invalid_url",
                        path,
                        "open_url only allows https://, http:// or mailto: URLs",
                    );
                }
            }
        }
    }

    fn check_metrics(&mut self) {
        for (name, metric) in &self.dashboard.frontmatter.metrics {
            let path = format!("metrics.{name}.expr");
            match metric.model.as_deref().map(str::trim) {
                None | Some("") => self.error(
                    "metric_missing_model",
                    format!("metrics.{name}.model"),
                    "metric must name the model it aggregates over",
                ),
                Some(model) if !self.dashboard.frontmatter.models.contains_key(model) => {
                    self.error(
                        "unknown_model",
                        format!("metrics.{name}.model"),
                        format!("unknown model {model:?}"),
                    );
                }
                Some(_) => {}
            }
            if metric.expr.trim().is_empty() {
                self.error(
                    "metric_empty_expr",
                    path,
                    "metric expression must not be empty",
                );
                continue;
            }
            self.check_refs(&metric.expr, &path, false);
        }
    }

    fn check_models(&mut self) {
        for (name, model) in &self.dashboard.frontmatter.models {
            let path = format!("models.{name}.sql");
            if model.sql.trim().is_empty() {
                self.error("model_empty_sql", path, "model SQL must not be empty");
            } else {
                self.check_refs(&model.sql, &path, false);
            }
            for selection in &model.filter_by {
                if !self
                    .dashboard
                    .frontmatter
                    .selections
                    .contains_key(selection)
                {
                    self.error(
                        "unknown_selection",
                        format!("models.{name}.filter_by"),
                        format!("model filters by unknown selection {selection:?}"),
                    );
                }
            }
        }
    }

    fn check_model_cycles(&mut self) {
        let models = &self.dashboard.frontmatter.models;
        let mut edges: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for (name, model) in models {
            let refs = scan_refs(&model.sql).unwrap_or_default();
            let deps = refs
                .into_iter()
                .filter(|r| r.kind == RefKind::Model)
                .map(|r| r.name)
                .collect::<Vec<_>>();
            edges.insert(name.as_str(), deps);
        }

        let mut state: BTreeMap<&str, u8> = BTreeMap::new();
        let mut stack: Vec<String> = Vec::new();
        let mut reported: BTreeSet<String> = BTreeSet::new();

        fn dfs<'g>(
            node: &'g str,
            edges: &BTreeMap<&'g str, Vec<String>>,
            state: &mut BTreeMap<&'g str, u8>,
            stack: &mut Vec<String>,
            reported: &mut BTreeSet<String>,
            diagnostics: &mut Vec<Diagnostic>,
            spans: &BTreeMap<String, SourceSpan>,
        ) {
            state.insert(node, 1);
            stack.push(node.to_string());
            if let Some(deps) = edges.get(node) {
                for dep in deps {
                    let Some((dep_key, _)) = edges.get_key_value(dep.as_str()) else {
                        continue;
                    };
                    match state.get(dep_key).copied().unwrap_or(0) {
                        1 => {
                            let mut cycle = stack.clone();
                            if let Some(pos) = cycle.iter().position(|n| n == dep) {
                                cycle = cycle[pos..].to_vec();
                            }
                            cycle.push(dep.clone());
                            let key = cycle.join(" -> ");
                            if reported.insert(key.clone()) {
                                let path = format!("models.{node}.sql");
                                let span = spans.get(&path).copied().or_else(|| {
                                    spans
                                        .iter()
                                        .find(|(key, _)| key.starts_with(&path))
                                        .map(|(_, span)| *span)
                                });
                                diagnostics.push(Diagnostic {
                                    severity: Severity::Error,
                                    code: "model_cycle".to_string(),
                                    path,
                                    message: format!("cyclic model dependency: {key}"),
                                    span,
                                });
                            }
                        }
                        0 => dfs(dep_key, edges, state, stack, reported, diagnostics, spans),
                        _ => {}
                    }
                }
            }
            stack.pop();
            state.insert(node, 2);
        }

        let mut diagnostics = Vec::new();
        for name in models.keys() {
            if state.get(name.as_str()).copied().unwrap_or(0) == 0 {
                dfs(
                    name.as_str(),
                    &edges,
                    &mut state,
                    &mut stack,
                    &mut reported,
                    &mut diagnostics,
                    &self.dashboard.frontmatter.source_spans,
                );
            }
        }
        self.diagnostics.extend(diagnostics);
    }

    fn check_selections(&mut self) {
        for (name, selection) in &self.dashboard.frontmatter.selections {
            let path = format!("selections.{name}");
            if selection.from.trim().is_empty() {
                self.error(
                    "selection_missing_source",
                    format!("{path}.from"),
                    "selection must name the component that emits it",
                );
            } else if !self.component_ids.contains_key(&selection.from) {
                self.error(
                    "selection_unknown_source",
                    format!("{path}.from"),
                    format!(
                        "selection source component {:?} does not exist",
                        selection.from
                    ),
                );
            }
            if selection.dimensions.is_empty() {
                self.error(
                    "selection_empty_dimensions",
                    format!("{path}.dimensions"),
                    "selection must declare at least one dimension",
                );
            }
            for dimension in &selection.dimensions {
                if !self
                    .dashboard
                    .frontmatter
                    .dimensions
                    .contains_key(dimension)
                {
                    self.error(
                        "unknown_dimension",
                        format!("{path}.dimensions"),
                        format!("selection uses unknown dimension {dimension:?}"),
                    );
                }
            }
            for param in &selection.reset_on {
                if !self.dashboard.frontmatter.params.contains_key(param) {
                    self.error(
                        "unknown_param",
                        format!("{path}.reset_on"),
                        format!("selection resets on unknown parameter {param:?}"),
                    );
                }
            }
            if selection.on == SelectionGesture::Hover && selection.self_mode == SelfMode::Filter {
                self.error(
                    "hover_cannot_filter",
                    format!("{path}.self"),
                    "hover selections are transient and cannot use self: filter",
                );
            }
            let source_kind = self.component_ids.get(&selection.from).cloned();
            if let Some(kind) = source_kind.as_deref() {
                let gesture = match selection.on {
                    SelectionGesture::Click => "click",
                    SelectionGesture::Brush => "brush",
                    SelectionGesture::RowClick => "row_click",
                    SelectionGesture::ColumnClick => "column_click",
                    SelectionGesture::Hover => "hover",
                };
                let allowed = match kind {
                    "pivot" => matches!(gesture, "click" | "row_click" | "column_click"),
                    "funnel" | "image" => gesture == "click",
                    _ => gesture != "column_click",
                };
                if !allowed {
                    self.error(
                        "selection_unsupported_gesture",
                        format!("{path}.on"),
                        format!("gesture {gesture:?} is not supported for a {kind} component"),
                    );
                }
                if kind == "pivot" {
                    if let Some(Component::Pivot(block)) =
                        find_component_by_id(&self.dashboard.layout, &selection.from)
                    {
                        let available: Vec<&String> = match selection.on {
                            SelectionGesture::RowClick => block.rows.iter().collect(),
                            SelectionGesture::ColumnClick => block.columns.iter().collect(),
                            _ => block.rows.iter().chain(block.columns.iter()).collect(),
                        };
                        if selection
                            .dimensions
                            .iter()
                            .any(|dim| !available.contains(&dim))
                        {
                            self.error(
                                "selection_dimension_mismatch",
                                format!("{path}.dimensions"),
                                "pivot selection dimensions must be available for its gesture",
                            );
                        }
                    }
                } else if kind == "funnel"
                    && let Some(Component::Funnel(block)) =
                        find_component_by_id(&self.dashboard.layout, &selection.from)
                {
                    let expected = block.selection_dimension.as_deref();
                    if expected.is_none()
                        || selection.dimensions.len() != 1
                        || selection.dimensions.first().map(String::as_str) != expected
                    {
                        self.error(
                            "selection_dimension_mismatch",
                            format!("{path}.dimensions"),
                            "funnel selection must target `selection_dimension`",
                        );
                    }
                    if selection.dimensions.first().map(String::as_str) != expected
                        && let Some(expected) = expected
                    {
                        self.error(
                            "funnel_invalid_selection_dimension",
                            format!("{path}.dimensions"),
                            format!("funnel selection must use dimension {expected:?}"),
                        );
                    }
                }
            }
            let used = self
                .dashboard
                .frontmatter
                .models
                .values()
                .any(|model| model.filter_by.iter().any(|filter| filter == name));
            if !used {
                self.warning(
                    "selection_unused",
                    &path,
                    format!("selection {name:?} is not consumed by any model's filter_by"),
                );
            }
        }
    }

    fn check_refs(&mut self, template: &str, path: &str, allow_search: bool) {
        let refs = match scan_refs(template) {
            Ok(refs) => refs,
            Err(err) => {
                self.error("template_error", path, err.to_string());
                return;
            }
        };
        for reference in refs {
            if reference.kind == RefKind::Search {
                if !allow_search {
                    self.error(
                        "search_ref_outside_search_select",
                        path,
                        format!(
                            "{{{{search.{}}}}} is only allowed in the `from` query of a search_select parameter",
                            reference.name
                        ),
                    );
                } else if !matches!(reference.name.as_str(), "q" | "limit") {
                    self.error(
                        "unknown_search_placeholder",
                        path,
                        format!(
                            "unknown search placeholder {:?}; expected q or limit",
                            reference.name
                        ),
                    );
                }
                continue;
            }
            let exists = match reference.kind {
                RefKind::Param => self
                    .dashboard
                    .frontmatter
                    .params
                    .contains_key(&reference.name),
                RefKind::Model => self
                    .dashboard
                    .frontmatter
                    .models
                    .contains_key(&reference.name),
                RefKind::Dimension => self
                    .dashboard
                    .frontmatter
                    .dimensions
                    .contains_key(&reference.name),
                RefKind::Metric => self
                    .dashboard
                    .frontmatter
                    .metrics
                    .contains_key(&reference.name),
                RefKind::Selection | RefKind::Search => false,
            };
            if reference.kind == RefKind::Selection {
                self.error(
                    "selection_in_template",
                    path,
                    format!(
                        "cannot reference selection {:?} directly in a SQL template; use `filter_by` instead",
                        reference.name
                    ),
                );
            } else if !exists {
                let code = match reference.kind {
                    RefKind::Param => "unknown_param",
                    RefKind::Model => "unknown_model",
                    RefKind::Dimension => "unknown_dimension",
                    RefKind::Metric => "unknown_metric",
                    RefKind::Selection | RefKind::Search => unreachable!(),
                };
                self.error(
                    code,
                    path,
                    format!("unknown {} {:?}", reference.kind.as_str(), reference.name),
                );
            }
        }
    }
    fn check_grid_layout(&mut self) {
        let grid_mode = dashboard_uses_grid(self.dashboard);
        let content: Vec<(usize, &LayoutNode)> = self
            .dashboard
            .layout
            .iter()
            .enumerate()
            .filter(|(_, node)| !is_sidebar(node))
            .collect();
        let tabs_positions: Vec<usize> = content
            .iter()
            .filter(|(_, node)| is_tabs_group(node))
            .map(|(index, _)| *index)
            .collect();
        let has_stray_tab = content
            .iter()
            .any(|(_, node)| is_tab_group(node) && !is_tabs_group(node));
        if !grid_mode {
            if !tabs_positions.is_empty() || has_stray_tab {
                self.error(
                    "tab_invalid",
                    "layout",
                    "`.tabs`/`.tab` require grid placement attributes on charts",
                );
            }
            return;
        }
        if tabs_positions.len() > 1 {
            for index in &tabs_positions[1..] {
                self.error(
                    "tab_invalid",
                    format!("layout[{index}]"),
                    "a dashboard may contain only one `.tabs` container",
                );
            }
        }
        if let Some(&tabs_index) = tabs_positions.first() {
            for (index, node) in &content {
                if *index != tabs_index && !is_tabs_group(node) {
                    self.error(
                        "tab_invalid",
                        format!("layout[{index}]"),
                        "a tabbed grid dashboard cannot mix content outside `.tabs`",
                    );
                }
            }
            if let LayoutNode::Group(tabs) = &self.dashboard.layout[tabs_index] {
                self.validate_tabs(tabs, &format!("layout[{tabs_index}].children"));
            }
        } else {
            let items: Vec<(String, &LayoutNode)> = content
                .iter()
                .map(|(index, node)| (format!("layout[{index}]"), *node))
                .collect();
            self.validate_grid_items(&items);
        }
    }

    fn validate_tabs(&mut self, tabs: &GroupNode, prefix: &str) {
        if tabs.children.is_empty() {
            self.error(
                "tab_invalid",
                prefix,
                "`.tabs` must contain at least one `.tab`",
            );
            return;
        }
        let mut seen_ids = BTreeSet::new();
        for (index, child) in tabs.children.iter().enumerate() {
            let path = format!("{prefix}[{index}]");
            let LayoutNode::Group(tab) = child else {
                self.error(
                    "tab_invalid",
                    path,
                    "`.tabs` children must be `.tab` groups",
                );
                continue;
            };
            if !is_tab_group(child) {
                self.error(
                    "tab_invalid",
                    path,
                    "`.tabs` children must be `.tab` groups",
                );
                continue;
            }
            let explicit_id = tab.id.clone().or_else(|| tab.attrs.get("id").cloned());
            if explicit_id.as_deref().is_none_or(|id| id.trim().is_empty()) {
                self.error(
                    "tab_invalid",
                    format!("{path}.id"),
                    "each `.tab` needs a non-empty id (e.g. `::: {.tab id=\"overview\"}`)",
                );
            }
            let (id, _) = tab_identity(tab, index);
            if !seen_ids.insert(id.clone()) {
                self.error(
                    "tab_invalid",
                    format!("{path}.id"),
                    format!("duplicate tab id {id:?}"),
                );
            }
            let items: Vec<(String, &LayoutNode)> = tab
                .children
                .iter()
                .enumerate()
                .map(|(item_index, node)| (format!("{path}.children[{item_index}]"), node))
                .collect();
            self.validate_grid_items(&items);
        }
    }

    fn validate_grid_items(&mut self, items: &[(String, &LayoutNode)]) {
        let mut placed: Vec<(String, GridPlacement)> = Vec::new();
        for (path, node) in items {
            let supported = matches!(
                node,
                LayoutNode::Card(_)
                    | LayoutNode::Component(
                        Component::Metric(_)
                            | Component::Plot(_)
                            | Component::Table(_)
                            | Component::Code(_)
                            | Component::Gauge(_)
                            | Component::Funnel(_)
                            | Component::Pivot(_)
                            | Component::Image(_)
                            | Component::Button(_)
                    )
            );
            if !supported {
                self.error(
                    "grid_unsupported_node",
                    path.clone(),
                    "grid items must be `.card` (Markdown), `.kpi`, plot/table ggsql blocks or code blocks; inputs belong in the `.sidebar`",
                );
                continue;
            }
            if let LayoutNode::Card(card) = node {
                self.validate_grid_card_children(&card.children, &format!("{path}.children"));
            }
            match node_placement(node) {
                Ok(Some(placement)) => {
                    if let Some((other, _)) = placed
                        .iter()
                        .find(|(_, existing)| placement.overlaps(existing))
                    {
                        self.error(
                            "grid_overlap",
                            path.clone(),
                            format!("grid item overlaps {other}"),
                        );
                    }
                    placed.push((path.clone(), placement));
                }
                Ok(None) => self.error(
                    "grid_placement_missing",
                    path.clone(),
                    "grid items need `col`, `row`, `w` and `h` attributes",
                ),
                Err(message) => self.error("grid_placement_invalid", path.clone(), message),
            }
        }
    }

    /// Inputs and tabs cannot be nested inside a grid item's Markdown card:
    /// inputs belong in the top-level sidebar and tabs at the top level.
    fn validate_grid_card_children(&mut self, nodes: &[LayoutNode], prefix: &str) {
        for (index, node) in nodes.iter().enumerate() {
            let path = format!("{prefix}[{index}]");
            match node {
                LayoutNode::Component(Component::Input(_)) => self.error(
                    "grid_unsupported_node",
                    path.clone(),
                    "input placeholders must be top-level `.sidebar` children, not inside a grid item",
                ),
                LayoutNode::Section(section) => {
                    self.validate_grid_card_children(
                        &section.children,
                        &format!("{path}.children"),
                    );
                }
                LayoutNode::Card(card) => {
                    self.validate_grid_card_children(&card.children, &format!("{path}.children"));
                }
                LayoutNode::Group(group) => {
                    if is_tabs_group(node) || is_tab_group(node) {
                        self.error(
                            "tab_invalid",
                            path.clone(),
                            "`.tabs`/`.tab` must be top-level containers, not nested inside a grid item",
                        );
                    }
                    self.validate_grid_card_children(
                        &group.children,
                        &format!("{path}.children"),
                    );
                }
                LayoutNode::Component(_) => {}
            }
        }
    }
}

fn is_valid_metric_format(format: &str) -> bool {
    let format = format.trim();
    if matches!(format, "usd" | "currency" | "int" | "percent") {
        return true;
    }
    let Some(start) = format.char_indices().find_map(|(index, ch)| {
        (ch.is_ascii_digit() || matches!(ch, '.' | ',' | '#' | '+' | '%')).then_some(index)
    }) else {
        let Some((index, ch)) = format.char_indices().last() else {
            return false;
        };
        return index > 0 && matches!(ch, 'f' | 'd' | '%');
    };
    let mut rest = &format[start..];
    if let Some(stripped) = rest.strip_prefix('+') {
        rest = stripped;
    }
    if let Some(stripped) = rest.strip_prefix('0') {
        rest = stripped;
    }
    if let Some(stripped) = rest.strip_prefix(',') {
        rest = stripped;
    }
    if let Some(stripped) = rest.strip_prefix('.') {
        let digits: String = stripped
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .collect();
        if digits.is_empty() {
            return false;
        }
        if digits.parse::<usize>().map(|n| n > 6).unwrap_or(true) {
            return false;
        }
        rest = &stripped[digits.len()..];
    }
    let Some(kind) = rest.chars().next() else {
        return false;
    };
    matches!(kind, 'f' | 'd' | '%') && rest[kind.len_utf8()..].is_empty()
}

fn collect_tab_ids(nodes: &[LayoutNode], out: &mut BTreeSet<String>) {
    for node in nodes {
        match node {
            LayoutNode::Group(group) => {
                if group.classes.iter().any(|class| class == "tab") {
                    let (id, _) = tab_identity(group, 0);
                    if !id.trim().is_empty() {
                        out.insert(id);
                    }
                    if let Some(id) = &group.id
                        && !id.trim().is_empty()
                    {
                        out.insert(id.clone());
                    }
                    if let Some(id) = group.attrs.get("id")
                        && !id.trim().is_empty()
                    {
                        out.insert(id.clone());
                    }
                }
                collect_tab_ids(&group.children, out);
            }
            LayoutNode::Card(card) => collect_tab_ids(&card.children, out),
            LayoutNode::Section(section) => collect_tab_ids(&section.children, out),
            LayoutNode::Component(_) => {}
        }
    }
}

fn find_component_by_id<'a>(nodes: &'a [LayoutNode], id: &str) -> Option<&'a Component> {
    for node in nodes {
        match node {
            LayoutNode::Section(section) => {
                if let Some(found) = find_component_by_id(&section.children, id) {
                    return Some(found);
                }
            }
            LayoutNode::Card(card) => {
                if let Some(found) = find_component_by_id(&card.children, id) {
                    return Some(found);
                }
            }
            LayoutNode::Group(group) => {
                if let Some(found) = find_component_by_id(&group.children, id) {
                    return Some(found);
                }
            }
            LayoutNode::Component(component) => {
                let cid = match component {
                    Component::Plot(block) | Component::Table(block) => block.id.as_deref(),
                    Component::Metric(card) => card.id.as_deref(),
                    Component::Gauge(card) => card.id.as_deref(),
                    Component::Funnel(block) => block.id.as_deref(),
                    Component::Pivot(block) => block.id.as_deref(),
                    Component::Image(block) => block.id.as_deref(),
                    Component::Button(block) => block.id.as_deref(),
                    Component::Input(_) | Component::Text(_) | Component::Code(_) => None,
                };
                if cid == Some(id) {
                    return Some(component);
                }
            }
        }
    }
    None
}

fn collect_ids(nodes: &[LayoutNode], prefix: &str, out: &mut Vec<(String, String, String)>) {
    for (index, node) in nodes.iter().enumerate() {
        let path = format!("{prefix}[{index}]");
        match node {
            LayoutNode::Section(section) => {
                collect_ids(&section.children, &format!("{path}.children"), out);
            }
            LayoutNode::Card(card) => {
                collect_ids(&card.children, &format!("{path}.children"), out);
            }
            LayoutNode::Group(group) => {
                collect_ids(&group.children, &format!("{path}.children"), out);
            }
            LayoutNode::Component(component) => match component {
                Component::Plot(block) => {
                    if let Some(id) = &block.id {
                        out.push((id.clone(), "plot".into(), format!("{path}.id")));
                    }
                }
                Component::Table(block) => {
                    if let Some(id) = &block.id {
                        out.push((id.clone(), "table".into(), format!("{path}.id")));
                    }
                }
                Component::Metric(card) => {
                    if let Some(id) = &card.id {
                        out.push((id.clone(), "metric".into(), format!("{path}.id")));
                    }
                }
                Component::Gauge(card) => {
                    if let Some(id) = &card.id {
                        out.push((id.clone(), "gauge".into(), format!("{path}.id")));
                    }
                }
                Component::Funnel(block) => {
                    if let Some(id) = &block.id {
                        out.push((id.clone(), "funnel".into(), format!("{path}.id")));
                    }
                }
                Component::Pivot(block) => {
                    if let Some(id) = &block.id {
                        out.push((id.clone(), "pivot".into(), format!("{path}.id")));
                    }
                }
                Component::Image(block) => {
                    if let Some(id) = &block.id {
                        out.push((id.clone(), "image".into(), format!("{path}.id")));
                    }
                }
                Component::Button(block) => {
                    if let Some(id) = &block.id {
                        out.push((id.clone(), "button".into(), format!("{path}.id")));
                    }
                }
                Component::Input(_) | Component::Text(_) | Component::Code(_) => {}
            },
        }
    }
}

fn collect_component_paths<'a>(
    nodes: &'a [LayoutNode],
    prefix: &str,
    out: &mut Vec<(String, &'a Component)>,
) {
    for (index, node) in nodes.iter().enumerate() {
        let path = format!("{prefix}[{index}]");
        match node {
            LayoutNode::Section(section) => {
                collect_component_paths(&section.children, &format!("{path}.children"), out);
            }
            LayoutNode::Card(card) => {
                collect_component_paths(&card.children, &format!("{path}.children"), out);
            }
            LayoutNode::Group(group) => {
                collect_component_paths(&group.children, &format!("{path}.children"), out);
            }
            LayoutNode::Component(component) => out.push((path, component)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use dash_ir::{
        CardNode, Component, Dashboard, Dimension, Frontmatter, GgsqlBlock, GroupNode,
        InputControl, LayoutNode, Metric, MetricCard, Model, Param, ParamKind, SectionNode,
        Selection, SelectionGesture, SelfMode, Source, StringMap,
    };

    use super::*;

    fn base_dashboard() -> Dashboard {
        let mut fm = Frontmatter {
            title: Some("Demo".into()),
            ..Default::default()
        };
        fm.sources.insert(
            "uc".into(),
            Source {
                ggsql_uri:
                    "databricks://token:x@host/sql/1.0/warehouses/abc?catalog=main&schema=retail"
                        .into(),
                catalog: Some("main".into()),
                schema: Some("retail".into()),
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
        fm.params.insert(
            "region".into(),
            Param {
                label: Some("Region".into()),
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
            "period".into(),
            Param {
                label: None,
                kind: ParamKind::DateRange,
                default: None,
                from: None,
                choices: vec![],
                min: None,
                max: None,
                step: None,
                min_chars: None,
                limit: None,
            },
        );
        fm.selections.insert(
            "region_pick".into(),
            Selection {
                from: "trend".into(),
                on: SelectionGesture::Click,
                dimensions: vec!["region".into()],
                mode: dash_ir::SelectionMode::Toggle,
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
        fm.models.insert(
            "top_regions".into(),
            Model {
                sql: "SELECT * FROM {{models.sales}} ORDER BY revenue DESC".into(),
                filter_by: vec![],
                execution: None,
            },
        );
        fm.metrics.insert(
            "revenue".into(),
            Metric {
                model: Some("sales".into()),
                expr: "sum(revenue)".into(),
                format: Some("usd".into()),
                label: Some("Revenue".into()),
            },
        );

        let plot = GgsqlBlock {
            id: Some("trend".into()),
            title: None,
            query: "SELECT * FROM {{models.sales}} VISUALISE week AS x, revenue AS y DRAW line"
                .into(),
            attrs: StringMap::new(),
        };
        let table = GgsqlBlock {
            id: Some("detail".into()),
            title: None,
            query: "SELECT * FROM {{models.sales}} TABULATE *".into(),
            attrs: StringMap::new(),
        };
        let kpi = MetricCard {
            id: None,
            title: None,
            metric: "revenue".into(),
            attrs: StringMap::new(),
        };
        let input = InputControl {
            param: "region".into(),
            attrs: StringMap::new(),
        };
        let layout = vec![
            LayoutNode::Section(SectionNode {
                level: 2,
                title: "sidebar".into(),
                classes: vec!["sidebar".into()],
                attrs: StringMap::new(),
                children: vec![LayoutNode::Component(Component::Input(input))],
            }),
            LayoutNode::Section(SectionNode {
                level: 2,
                title: "Row".into(),
                classes: vec![],
                attrs: StringMap::new(),
                children: vec![
                    LayoutNode::Component(Component::Plot(plot)),
                    LayoutNode::Card(CardNode {
                        title: Some("Detail".into()),
                        attrs: StringMap::new(),
                        children: vec![
                            LayoutNode::Component(Component::Table(table)),
                            LayoutNode::Component(Component::Metric(kpi)),
                        ],
                    }),
                ],
            }),
        ];
        Dashboard {
            frontmatter: fm,
            layout,
        }
    }

    #[test]
    fn valid_dashboard_has_no_errors() {
        let report = validate(&base_dashboard());
        assert!(
            report.is_valid(),
            "unexpected errors: {:#?}",
            report.diagnostics
        );
        assert!(report.errors().next().is_none());
    }

    #[test]
    fn unknown_template_references_are_reported() {
        let mut dash = base_dashboard();
        dash.frontmatter.models.get_mut("sales").unwrap().sql =
            "SELECT * FROM main.retail.fct_orders WHERE region = {{params.nope}}".into();
        dash.frontmatter.metrics.get_mut("revenue").unwrap().expr =
            "sum({{dimensions.nope}})".into();
        let report = validate(&dash);
        assert!(!report.is_valid());
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "unknown_param" && d.path == "models.sales.sql")
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "unknown_dimension" && d.path == "metrics.revenue.expr")
        );
    }

    #[test]
    fn malformed_template_is_reported() {
        let mut dash = base_dashboard();
        dash.frontmatter.models.get_mut("sales").unwrap().sql =
            "SELECT * FROM t WHERE x = {{params.region".into();
        let report = validate(&dash);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "template_error")
        );
    }

    #[test]
    fn unknown_selection_and_source_are_reported() {
        let mut dash = base_dashboard();
        dash.frontmatter.models.get_mut("sales").unwrap().filter_by = vec!["missing".into()];
        dash.frontmatter
            .selections
            .get_mut("region_pick")
            .unwrap()
            .from = "missing_chart".into();
        let report = validate(&dash);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "unknown_selection")
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "selection_unknown_source")
        );
    }

    #[test]
    fn selection_dimension_must_exist() {
        let mut dash = base_dashboard();
        dash.frontmatter
            .selections
            .get_mut("region_pick")
            .unwrap()
            .dimensions = vec!["region".into(), "nope".into()];
        let report = validate(&dash);
        assert!(report.diagnostics.iter().any(
            |d| d.code == "unknown_dimension" && d.path == "selections.region_pick.dimensions"
        ));
    }

    #[test]
    fn unknown_component_references_are_reported() {
        let mut dash = base_dashboard();
        if let LayoutNode::Section(section) = &mut dash.layout[1] {
            if let LayoutNode::Card(card) = &mut section.children[1] {
                match &mut card.children[1] {
                    LayoutNode::Component(Component::Metric(metric)) => {
                        metric.metric = "nope".into()
                    }
                    _ => unreachable!(),
                }
            }
            if let LayoutNode::Section(sidebar) = &mut dash.layout[0] {
                match &mut sidebar.children[0] {
                    LayoutNode::Component(Component::Input(input)) => input.param = "nope".into(),
                    _ => unreachable!(),
                }
            }
        }
        let report = validate(&dash);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "unknown_metric")
        );
        assert!(report.diagnostics.iter().any(|d| d.code == "unknown_param"));
    }

    #[test]
    fn model_cycles_are_reported_once() {
        let mut dash = base_dashboard();
        dash.frontmatter.models.insert(
            "a".into(),
            Model {
                sql: "SELECT * FROM {{models.b}}".into(),
                filter_by: vec![],
                execution: None,
            },
        );
        dash.frontmatter.models.insert(
            "b".into(),
            Model {
                sql: "SELECT * FROM {{models.a}}".into(),
                filter_by: vec![],
                execution: None,
            },
        );
        let report = validate(&dash);
        let cycles = report
            .diagnostics
            .iter()
            .filter(|d| d.code == "model_cycle")
            .collect::<Vec<_>>();
        assert_eq!(cycles.len(), 1, "diagnostics: {:#?}", report.diagnostics);
    }

    fn grid_attrs(pairs: &[(&str, &str)]) -> StringMap {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    fn grid_tab(id: &str, title: &str, children: Vec<LayoutNode>) -> LayoutNode {
        LayoutNode::Group(GroupNode {
            id: Some(id.into()),
            classes: vec!["tab".into()],
            attrs: grid_attrs(&[("title", title)]),
            children,
        })
    }

    fn grid_dashboard() -> Dashboard {
        let mut dash = base_dashboard();
        let sidebar = dash.layout[0].clone();
        let plot = match &dash.layout[1] {
            LayoutNode::Section(section) => section.children[0].clone(),
            _ => unreachable!(),
        };
        let plot = match plot {
            LayoutNode::Component(Component::Plot(mut block)) => {
                block.attrs = grid_attrs(&[("col", "1"), ("row", "3"), ("w", "6"), ("h", "6")]);
                LayoutNode::Component(Component::Plot(block))
            }
            _ => unreachable!(),
        };
        let kpi = LayoutNode::Component(Component::Metric(MetricCard {
            id: Some("kpi".into()),
            title: Some("Revenue".into()),
            metric: "revenue".into(),
            attrs: grid_attrs(&[("col", "1"), ("row", "1"), ("w", "2"), ("h", "2")]),
        }));
        let notes = LayoutNode::Card(CardNode {
            title: Some("Notes".into()),
            attrs: grid_attrs(&[("col", "3"), ("row", "1"), ("w", "6"), ("h", "2")]),
            children: vec![],
        });
        let detail = LayoutNode::Component(Component::Plot(GgsqlBlock {
            id: Some("detail_plot".into()),
            title: None,
            query: "SELECT week, revenue FROM {{models.sales}} VISUALISE week AS x, revenue AS y DRAW line".into(),
            attrs: grid_attrs(&[("col", "1"), ("row", "1"), ("w", "12"), ("h", "4")]),
        }));
        dash.layout = vec![
            sidebar,
            LayoutNode::Group(GroupNode {
                id: None,
                classes: vec!["tabs".into()],
                attrs: StringMap::new(),
                children: vec![
                    grid_tab("overview", "Overview", vec![kpi, notes, plot]),
                    grid_tab("detail", "Detail", vec![detail]),
                ],
            }),
        ];
        dash
    }

    #[test]
    fn valid_grid_with_tabs_has_no_errors() {
        let dash = grid_dashboard();
        let report = validate(&dash);
        assert!(
            report.is_valid(),
            "unexpected errors: {:#?}",
            report.diagnostics
        );
    }

    #[test]
    fn grid_reports_overlaps_missing_and_invalid_placements() {
        let mut dash = grid_dashboard();
        let LayoutNode::Group(tabs) = &mut dash.layout[1] else {
            unreachable!();
        };
        let LayoutNode::Group(overview) = &mut tabs.children[0] else {
            unreachable!();
        };
        // Notes overlaps the KPI despite being on the same row.
        let LayoutNode::Card(notes) = &mut overview.children[1] else {
            unreachable!();
        };
        notes.attrs = grid_attrs(&[("col", "2"), ("row", "1"), ("w", "6"), ("h", "2")]);
        // Missing `h` is incomplete placement; missing all attrs is reported separately.
        let LayoutNode::Component(Component::Plot(plot)) = &mut overview.children[2] else {
            unreachable!();
        };
        plot.attrs = grid_attrs(&[("col", "1"), ("row", "5"), ("w", "6")]);
        let LayoutNode::Group(tabs) = &mut dash.layout[1] else {
            unreachable!();
        };
        let LayoutNode::Group(detail) = &mut tabs.children[1] else {
            unreachable!();
        };
        let LayoutNode::Component(Component::Plot(detail_plot)) = &mut detail.children[0] else {
            unreachable!();
        };
        detail_plot.attrs = StringMap::new();
        let report = validate(&dash);
        let codes: Vec<_> = report.errors().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&"grid_overlap"), "codes: {codes:?}");
        assert!(
            codes.contains(&"grid_placement_invalid"),
            "codes: {codes:?}"
        );
        assert!(
            codes.contains(&"grid_placement_missing"),
            "codes: {codes:?}"
        );
    }

    #[test]
    fn grid_reports_invalid_tabs_and_inputs_outside_the_sidebar() {
        let mut dash = grid_dashboard();
        let LayoutNode::Group(tabs) = &mut dash.layout[1] else {
            unreachable!();
        };
        tabs.children
            .push(grid_tab("overview", "Duplicate", vec![]));
        let LayoutNode::Group(duplicate) = tabs.children.last_mut().unwrap() else {
            unreachable!();
        };
        duplicate.id = Some("overview".into());
        let LayoutNode::Group(overview) = &mut tabs.children[0] else {
            unreachable!();
        };
        overview
            .children
            .push(LayoutNode::Component(Component::Input(InputControl {
                param: "region".into(),
                attrs: StringMap::new(),
            })));
        let report = validate(&dash);
        let codes: Vec<_> = report.errors().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&"tab_invalid"), "codes: {codes:?}");
        assert!(codes.contains(&"grid_unsupported_node"), "codes: {codes:?}");
    }

    #[test]
    fn grid_cards_cannot_hide_inputs_or_tabs() {
        let mut dash = grid_dashboard();
        let LayoutNode::Group(tabs) = &mut dash.layout[1] else {
            unreachable!();
        };
        let LayoutNode::Group(overview) = &mut tabs.children[0] else {
            unreachable!();
        };
        let LayoutNode::Card(notes) = &mut overview.children[1] else {
            unreachable!();
        };
        notes
            .children
            .push(LayoutNode::Component(Component::Input(InputControl {
                param: "region".into(),
                attrs: StringMap::new(),
            })));
        notes.children.push(grid_tab("hidden", "Hidden", vec![]));
        let report = validate(&dash);
        let messages: Vec<_> = report
            .errors()
            .map(|d| (d.code.as_str(), d.message.as_str()))
            .collect();
        assert!(
            messages
                .iter()
                .any(|(code, message)| *code == "grid_unsupported_node"
                    && message.contains("top-level `.sidebar`")),
            "diagnostics: {messages:#?}"
        );
        assert!(
            messages.iter().any(|(code, message)| *code == "tab_invalid"
                && message.contains("nested inside a grid item")),
            "diagnostics: {messages:#?}"
        );
    }

    #[test]
    fn tabs_require_grid_mode_and_a_single_top_level_container() {
        let mut legacy = base_dashboard();
        legacy.layout.push(LayoutNode::Group(GroupNode {
            id: None,
            classes: vec!["tabs".into()],
            attrs: StringMap::new(),
            children: vec![grid_tab("one", "One", vec![])],
        }));
        let report = validate(&legacy);
        assert!(report.errors().any(|d| d.code == "tab_invalid"));

        let mut mixed = grid_dashboard();
        mixed.layout.push(LayoutNode::Card(CardNode {
            title: Some("Stray".into()),
            attrs: grid_attrs(&[("col", "1"), ("row", "10"), ("w", "2"), ("h", "2")]),
            children: vec![],
        }));
        let report = validate(&mixed);
        assert!(report.errors().any(|d| d.code == "tab_invalid"));
    }

    #[test]
    fn duplicate_component_ids_are_reported() {
        let mut dash = base_dashboard();
        if let LayoutNode::Section(section) = &mut dash.layout[1]
            && let LayoutNode::Card(card) = &mut section.children[1]
            && let LayoutNode::Component(Component::Table(table)) = &mut card.children[0]
        {
            table.id = Some("trend".into());
        }
        let report = validate(&dash);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "component_id_duplicate")
        );
    }

    #[test]
    fn param_rules_are_checked() {
        let mut dash = base_dashboard();
        dash.frontmatter.params.get_mut("region").unwrap().from = None;
        dash.frontmatter.params.insert(
            "n".into(),
            Param {
                label: None,
                kind: ParamKind::Slider,
                default: None,
                from: None,
                choices: vec![],
                min: Some(10.0),
                max: Some(1.0),
                step: None,
                min_chars: None,
                limit: None,
            },
        );
        let report = validate(&dash);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "param_missing_choices")
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "param_slider_range")
        );
    }

    #[test]
    fn unused_selection_is_a_warning_not_an_error() {
        let mut dash = base_dashboard();
        dash.frontmatter
            .models
            .get_mut("sales")
            .unwrap()
            .filter_by
            .clear();
        let report = validate(&dash);
        assert!(report.is_valid());
        assert!(report.warnings().any(|d| d.code == "selection_unused"));
    }

    #[test]
    fn renders_sql_template_against_dashboard_and_params() {
        let dash = base_dashboard();
        let params = BTreeMap::from([("region".to_string(), serde_json::json!("O'Hare"))]);
        let rendered = SqlContext::new(&dash, &params)
            .render(&dash.frontmatter.models["sales"].sql)
            .unwrap();
        assert_eq!(
            rendered,
            "SELECT week, region, SUM(revenue) AS revenue FROM main.retail.fct_orders WHERE region = 'O''Hare' GROUP BY 1, 2"
        );
    }

    #[test]
    fn export_config_and_component_options_are_validated() {
        let mut dash = base_dashboard();
        dash.frontmatter.export = Some(dash_ir::ExportSetting::Config(dash_ir::ExportConfig {
            formats: Some(vec!["svg".into(), "tiff".into(), "CSV".into()]),
            max_rows: Some(serde_json::json!(0)),
            extra: std::collections::BTreeMap::from([(
                "bogus".to_string(),
                serde_json::json!(true),
            )]),
        }));
        let report = validate(&dash);
        let codes: Vec<&str> = report.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&"export_invalid_config"), "{codes:?}");
        assert!(codes.contains(&"export_invalid_max_rows"), "{codes:?}");
        let format_errors = report
            .diagnostics
            .iter()
            .filter(|d| d.code == "export_invalid_format")
            .count();
        assert_eq!(format_errors, 2, "{:?}", report.diagnostics);
        // Component export overrides must be booleans.
        if let Some(dash_ir::LayoutNode::Section(section)) = dash.layout.get_mut(1)
            && let Some(dash_ir::LayoutNode::Component(dash_ir::Component::Plot(block))) =
                section.children.first_mut()
        {
            block.attrs.insert("export".into(), "maybe".into());
        }
        let report = validate(&dash);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == "export_invalid_component_option")
        );
    }
}

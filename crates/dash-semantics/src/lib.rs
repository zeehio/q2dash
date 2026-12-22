//! Static semantic validation of a dashboard before execution.

pub mod template;

pub use template::{RefKind, SqlContext, TemplateError, TemplateRef, render_template, scan_refs};

use std::collections::{BTreeMap, BTreeSet};

use dash_ir::{
    Component, Dashboard, LayoutNode, ParamKind, SelectionGesture, SelfMode, SourceSpan,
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
        self.check_components();
        self.check_metrics();
        self.check_models();
        self.check_model_cycles();
        self.check_selections();
    }

    fn check_sources(&mut self) {
        for (name, source) in &self.dashboard.frontmatter.sources {
            if source.reader.trim().is_empty() {
                self.error(
                    "source_empty_reader",
                    format!("sources.{name}.reader"),
                    "source reader URI must not be empty",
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
            match component {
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
                Component::Text(_) | Component::Code(_) => {}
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
        CardNode, Component, Dashboard, Dimension, Frontmatter, GgsqlBlock, InputControl,
        LayoutNode, Metric, MetricCard, Model, Param, ParamKind, SectionNode, Selection,
        SelectionGesture, SelfMode, Source, StringMap,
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
                reader:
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
}

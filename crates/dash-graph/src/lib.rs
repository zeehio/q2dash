//! Reactive dependency graph for a dashboard.
//!
//! Nodes are parameters, dimensions, models, metrics, selections and
//! components. Edges are `dependency -> dependent` and are inferred from
//! template references, `filter_by`, `metric` cards, input placeholders and
//! selection sources.
//!
//! Selection filters are modeled as dependencies of the *consumers* of a
//! filtered model (not of the base model itself), so a selection source
//! component can show unfiltered context (`self: keep` / `highlight`) without
//! creating a cycle. A source with `self: filter` does create the cycle and is
//! reported by [`DependencyGraph::topological_order`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use dash_ir::grid::grid_layout;
use dash_ir::{Component, Dashboard, LayoutNode};
use dash_semantics::{RefKind, scan_refs};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NodeId {
    Param(String),
    Dimension(String),
    Model(String),
    Metric(String),
    Selection(String),
    Component(String),
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NodeId::Param(name) => write!(f, "param:{name}"),
            NodeId::Dimension(name) => write!(f, "dimension:{name}"),
            NodeId::Model(name) => write!(f, "model:{name}"),
            NodeId::Metric(name) => write!(f, "metric:{name}"),
            NodeId::Selection(name) => write!(f, "selection:{name}"),
            NodeId::Component(name) => write!(f, "component:{name}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GraphError {
    #[error("reactive dependency cycle: {0}")]
    Cycle(String),
}

#[derive(Debug, Clone, Default)]
pub struct DependencyGraph {
    nodes: BTreeSet<NodeId>,
    /// `node -> direct dependencies` (nodes that must be evaluated first).
    dependencies: BTreeMap<NodeId, BTreeSet<NodeId>>,
    /// `node -> direct dependents`.
    dependents: BTreeMap<NodeId, BTreeSet<NodeId>>,
}

impl DependencyGraph {
    /// Build the graph for a dashboard. Unknown references are ignored here;
    /// `dash-semantics::validate` is responsible for reporting them.
    pub fn build(dashboard: &Dashboard) -> Self {
        let mut builder = Builder::new(dashboard);
        builder.build();
        builder.graph
    }

    pub fn nodes(&self) -> impl Iterator<Item = &NodeId> {
        self.nodes.iter()
    }

    pub fn dependencies_of(&self, node: &NodeId) -> BTreeSet<NodeId> {
        self.dependencies.get(node).cloned().unwrap_or_default()
    }

    pub fn dependents_of(&self, node: &NodeId) -> BTreeSet<NodeId> {
        self.dependents.get(node).cloned().unwrap_or_default()
    }

    /// Whether there is a direct edge `dependency -> dependent`.
    pub fn edge_exists(&self, dependency: &NodeId, dependent: &NodeId) -> bool {
        self.dependents
            .get(dependency)
            .is_some_and(|children| children.contains(dependent))
    }

    /// All nodes reachable by following dependencies from `node` (excluding
    /// `node` itself unless it is part of a cycle).
    pub fn transitive_dependencies(&self, node: &NodeId) -> BTreeSet<NodeId> {
        let mut seen = BTreeSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(node.clone());
        while let Some(current) = queue.pop_front() {
            for dep in self.dependencies.get(&current).into_iter().flatten() {
                if seen.insert(dep.clone()) {
                    queue.push_back(dep.clone());
                }
            }
        }
        seen
    }

    /// Topological order (dependencies before dependents), deterministic.
    /// Returns [`GraphError::Cycle`] if the graph is cyclic.
    pub fn topological_order(&self) -> Result<Vec<NodeId>, GraphError> {
        let mut indegree: BTreeMap<NodeId, usize> = self
            .nodes
            .iter()
            .map(|node| {
                (
                    node.clone(),
                    self.dependencies.get(node).map_or(0, BTreeSet::len),
                )
            })
            .collect();
        let mut ready: BTreeSet<NodeId> = indegree
            .iter()
            .filter(|(_, degree)| **degree == 0)
            .map(|(node, _)| node.clone())
            .collect();
        let mut order = Vec::with_capacity(self.nodes.len());

        while let Some(node) = ready.iter().next().cloned() {
            ready.remove(&node);
            order.push(node.clone());
            if let Some(children) = self.dependents.get(&node) {
                for child in children {
                    if let Some(degree) = indegree.get_mut(child) {
                        *degree -= 1;
                        if *degree == 0 {
                            ready.insert(child.clone());
                        }
                    }
                }
            }
        }

        if order.len() == self.nodes.len() {
            Ok(order)
        } else {
            let remaining = self
                .nodes
                .iter()
                .filter(|node| indegree.get(*node).copied().unwrap_or(0) > 0)
                .cloned()
                .collect::<Vec<_>>();
            let cycle = self.find_cycle(&remaining);
            let label = cycle
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" -> ");
            Err(GraphError::Cycle(label))
        }
    }

    fn find_cycle(&self, candidates: &[NodeId]) -> Vec<NodeId> {
        let allowed: BTreeSet<NodeId> = candidates.iter().cloned().collect();
        let mut state: BTreeMap<NodeId, u8> = BTreeMap::new();
        let mut stack: Vec<NodeId> = Vec::new();

        fn dfs(
            node: &NodeId,
            graph: &DependencyGraph,
            allowed: &BTreeSet<NodeId>,
            state: &mut BTreeMap<NodeId, u8>,
            stack: &mut Vec<NodeId>,
        ) -> Option<Vec<NodeId>> {
            state.insert(node.clone(), 1);
            stack.push(node.clone());
            if let Some(deps) = graph.dependencies.get(node) {
                for dep in deps {
                    if !allowed.contains(dep) {
                        continue;
                    }
                    match state.get(dep).copied().unwrap_or(0) {
                        1 => {
                            let mut cycle = stack.clone();
                            if let Some(pos) = cycle.iter().position(|n| n == dep) {
                                cycle = cycle[pos..].to_vec();
                            }
                            cycle.push(dep.clone());
                            return Some(cycle);
                        }
                        0 => {
                            if let Some(cycle) = dfs(dep, graph, allowed, state, stack) {
                                return Some(cycle);
                            }
                        }
                        _ => {}
                    }
                }
            }
            stack.pop();
            state.insert(node.clone(), 2);
            None
        }

        for node in candidates {
            if state.get(node).copied().unwrap_or(0) == 0
                && let Some(cycle) = dfs(node, self, &allowed, &mut state, &mut stack)
            {
                return cycle;
            }
        }
        candidates.to_vec()
    }

    fn add_node(&mut self, node: NodeId) {
        self.nodes.insert(node);
    }

    fn add_edge(&mut self, dependency: NodeId, dependent: NodeId) {
        if dependency == dependent {
            // Self-edges are cycles too; keep them so topological_order
            // reports them instead of silently dropping them.
        }
        self.nodes.insert(dependency.clone());
        self.nodes.insert(dependent.clone());
        self.dependencies
            .entry(dependent.clone())
            .or_default()
            .insert(dependency.clone());
        self.dependents
            .entry(dependency)
            .or_default()
            .insert(dependent);
    }
}

struct Builder<'a> {
    dashboard: &'a Dashboard,
    graph: DependencyGraph,
    /// Components with an explicit id, for `selections.from`.
    component_ids: BTreeMap<String, NodeId>,
    /// Reverse lookup: selection -> source component id, so source components
    /// can ignore their own selection unless `self: filter`.
    selection_sources: BTreeMap<String, String>,
}

impl<'a> Builder<'a> {
    fn new(dashboard: &'a Dashboard) -> Self {
        Self {
            dashboard,
            graph: DependencyGraph::default(),
            component_ids: BTreeMap::new(),
            selection_sources: BTreeMap::new(),
        }
    }

    fn build(&mut self) {
        self.add_declared_nodes();
        self.add_component_nodes(&self.dashboard.layout.clone(), "layout");
        self.add_data_edges();
        self.add_component_edges(&self.dashboard.layout.clone(), "layout");
        self.add_selection_edges();
    }

    fn add_declared_nodes(&mut self) {
        let fm = &self.dashboard.frontmatter;
        for name in fm.params.keys() {
            self.graph.add_node(NodeId::Param(name.clone()));
        }
        for name in fm.dimensions.keys() {
            self.graph.add_node(NodeId::Dimension(name.clone()));
        }
        for name in fm.models.keys() {
            self.graph.add_node(NodeId::Model(name.clone()));
        }
        for name in fm.metrics.keys() {
            self.graph.add_node(NodeId::Metric(name.clone()));
        }
        for name in fm.selections.keys() {
            self.graph.add_node(NodeId::Selection(name.clone()));
            if let Some(selection) = fm.selections.get(name) {
                self.selection_sources
                    .insert(name.clone(), selection.from.clone());
            }
        }
    }

    fn add_component_nodes(&mut self, nodes: &[LayoutNode], prefix: &str) {
        for (index, node) in nodes.iter().enumerate() {
            let path = format!("{prefix}[{index}]");
            match node {
                LayoutNode::Section(section) => {
                    self.add_component_nodes(&section.children, &format!("{path}.children"));
                }
                LayoutNode::Card(card) => {
                    self.add_component_nodes(&card.children, &format!("{path}.children"));
                }
                LayoutNode::Group(group) => {
                    self.add_component_nodes(&group.children, &format!("{path}.children"));
                }
                LayoutNode::Component(component) => {
                    let id = component_id(component, &path);
                    let node_id = NodeId::Component(id.clone());
                    self.graph.add_node(node_id.clone());
                    if has_explicit_id(component) {
                        self.component_ids.insert(id, node_id);
                    }
                }
            }
        }
    }

    fn add_data_edges(&mut self) {
        let fm = &self.dashboard.frontmatter;
        let excluded = BTreeSet::new();

        for (name, param) in &fm.params {
            let dependent = NodeId::Param(name.clone());
            if let Some(from) = &param.from {
                self.add_template_refs(from, &dependent, &excluded);
            }
        }
        for (name, dimension) in &fm.dimensions {
            let dependent = NodeId::Dimension(name.clone());
            self.add_template_refs(&dimension.from, &dependent, &excluded);
        }
        for (name, model) in &fm.models {
            let dependent = NodeId::Model(name.clone());
            self.add_template_refs(&model.sql, &dependent, &excluded);
        }
        for (name, metric) in &fm.metrics {
            let dependent = NodeId::Metric(name.clone());
            if let Some(model) = metric.model.as_deref()
                && let Some(definition) = fm.models.get(model)
            {
                self.graph
                    .add_edge(NodeId::Model(model.to_string()), dependent.clone());
                for selection in &definition.filter_by {
                    if fm.selections.contains_key(selection) {
                        self.graph
                            .add_edge(NodeId::Selection(selection.clone()), dependent.clone());
                    }
                }
            }
            self.add_template_refs(&metric.expr, &dependent, &excluded);
        }
    }

    fn add_component_edges(&mut self, nodes: &[LayoutNode], prefix: &str) {
        for (index, node) in nodes.iter().enumerate() {
            let path = format!("{prefix}[{index}]");
            match node {
                LayoutNode::Section(section) => {
                    self.add_component_edges(&section.children, &format!("{path}.children"));
                }
                LayoutNode::Card(card) => {
                    self.add_component_edges(&card.children, &format!("{path}.children"));
                }
                LayoutNode::Group(group) => {
                    self.add_component_edges(&group.children, &format!("{path}.children"));
                }
                LayoutNode::Component(component) => {
                    let id = component_id(component, &path);
                    let node_id = NodeId::Component(id.clone());
                    // Selections emitted by this component are not applied to
                    // it unless `self: filter`.
                    let excluded = self.own_ignored_selections(&id);
                    match component {
                        Component::Plot(block) => {
                            self.add_template_refs(&block.query, &node_id, &excluded);
                        }
                        Component::Table(block) => {
                            self.add_template_refs(&block.query, &node_id, &excluded);
                        }
                        Component::Metric(card) => {
                            if self
                                .dashboard
                                .frontmatter
                                .metrics
                                .contains_key(&card.metric)
                            {
                                self.graph
                                    .add_edge(NodeId::Metric(card.metric.clone()), node_id);
                            }
                        }
                        Component::Input(input) => {
                            if self.dashboard.frontmatter.params.contains_key(&input.param) {
                                self.graph
                                    .add_edge(NodeId::Param(input.param.clone()), node_id);
                            }
                        }
                        Component::Gauge(card) => {
                            if self
                                .dashboard
                                .frontmatter
                                .metrics
                                .contains_key(&card.metric)
                            {
                                self.graph
                                    .add_edge(NodeId::Metric(card.metric.clone()), node_id);
                            }
                        }
                        Component::Funnel(block) => {
                            for stage in &block.stages {
                                if self
                                    .dashboard
                                    .frontmatter
                                    .metrics
                                    .contains_key(&stage.metric)
                                {
                                    self.graph.add_edge(
                                        NodeId::Metric(stage.metric.clone()),
                                        node_id.clone(),
                                    );
                                }
                            }
                        }
                        Component::Pivot(block) => {
                            if self.dashboard.frontmatter.models.contains_key(&block.model) {
                                self.graph
                                    .add_edge(NodeId::Model(block.model.clone()), node_id);
                            }
                        }
                        Component::Image(block) => {
                            if let Some(model) = block.areas_model.as_deref() {
                                if self.dashboard.frontmatter.models.contains_key(model) {
                                    self.graph
                                        .add_edge(NodeId::Model(model.to_string()), node_id);
                                }
                            }
                        }
                        Component::Button(block) => {
                            if let Some(action) = &block.action {
                                if let Some(name) = &action.name {
                                    if self.dashboard.frontmatter.params.contains_key(name) {
                                        self.graph.add_edge(NodeId::Param(name.clone()), node_id);
                                    }
                                }
                            }
                        }
                        Component::Text(_) | Component::Code(_) => {}
                    }
                }
            }
        }
    }

    fn add_selection_edges(&mut self) {
        let fm = &self.dashboard.frontmatter;
        for (name, selection) in &fm.selections {
            let dependent = NodeId::Selection(name.clone());
            if let Some(source) = self.component_ids.get(&selection.from) {
                self.graph.add_edge(source.clone(), dependent.clone());
            }
            for param in &selection.reset_on {
                if fm.params.contains_key(param) {
                    self.graph
                        .add_edge(NodeId::Param(param.clone()), dependent.clone());
                }
            }
        }
    }

    fn add_template_refs(
        &mut self,
        template: &str,
        dependent: &NodeId,
        excluded_selections: &BTreeSet<String>,
    ) {
        let Ok(refs) = scan_refs(template) else {
            return;
        };
        let fm = &self.dashboard.frontmatter;
        for reference in refs {
            let dependency = match reference.kind {
                RefKind::Param => {
                    if !fm.params.contains_key(&reference.name) {
                        continue;
                    }
                    NodeId::Param(reference.name.clone())
                }
                RefKind::Dimension => {
                    if !fm.dimensions.contains_key(&reference.name) {
                        continue;
                    }
                    NodeId::Dimension(reference.name.clone())
                }
                RefKind::Model => {
                    if !fm.models.contains_key(&reference.name) {
                        continue;
                    }
                    NodeId::Model(reference.name.clone())
                }
                RefKind::Metric => {
                    if !fm.metrics.contains_key(&reference.name) {
                        continue;
                    }
                    NodeId::Metric(reference.name.clone())
                }
                RefKind::Selection => {
                    if !fm.selections.contains_key(&reference.name) {
                        continue;
                    }
                    NodeId::Selection(reference.name.clone())
                }
                // `{{search.q}}`/`{{search.limit}}` are inputs of a
                // search_select choice query, not reactive state nodes.
                RefKind::Search => continue,
            };
            self.graph.add_edge(dependency.clone(), dependent.clone());

            // Consuming a filtered model also depends on the selections that
            // filter it (unless this consumer ignores them as the source of
            // those selections).
            if reference.kind == RefKind::Model
                && let Some(model) = fm.models.get(&reference.name)
            {
                for selection in &model.filter_by {
                    if excluded_selections.contains(selection) {
                        continue;
                    }
                    if fm.selections.contains_key(selection) {
                        self.graph
                            .add_edge(NodeId::Selection(selection.clone()), dependent.clone());
                    }
                }
            }
        }
    }

    fn own_ignored_selections(&self, component_id: &str) -> BTreeSet<String> {
        let fm = &self.dashboard.frontmatter;
        fm.selections
            .iter()
            .filter(|(_, selection)| {
                selection.from == component_id && selection.self_mode != dash_ir::SelfMode::Filter
            })
            .map(|(name, _)| name.clone())
            .collect()
    }
}

fn component_id(component: &Component, path: &str) -> String {
    let explicit = match component {
        Component::Plot(block) => block.id.clone(),
        Component::Table(block) => block.id.clone(),
        Component::Metric(card) => card.id.clone(),
        Component::Gauge(card) => card.id.clone(),
        Component::Funnel(block) => block.id.clone(),
        Component::Pivot(block) => block.id.clone(),
        Component::Image(block) => block.id.clone(),
        Component::Button(block) => block.id.clone(),
        Component::Input(_) | Component::Text(_) | Component::Code(_) => None,
    };
    explicit.unwrap_or_else(|| path.to_string())
}

fn has_explicit_id(component: &Component) -> bool {
    match component {
        Component::Plot(block) => block.id.is_some(),
        Component::Table(block) => block.id.is_some(),
        Component::Metric(card) => card.id.is_some(),
        Component::Gauge(card) => card.id.is_some(),
        Component::Funnel(block) => block.id.is_some(),
        Component::Pivot(block) => block.id.is_some(),
        Component::Image(block) => block.id.is_some(),
        Component::Button(block) => block.id.is_some(),
        Component::Input(_) | Component::Text(_) | Component::Code(_) => false,
    }
}

/// Map each grid tab id to the parameter names transitively referenced by
/// components inside that tab (through models, dimensions, metrics, selections
/// and component templates). Inputs in the sidebar use this to show only the
/// filters relevant to the active tab.
pub fn tab_param_map(dashboard: &Dashboard) -> BTreeMap<String, Vec<String>> {
    let graph = DependencyGraph::build(dashboard);
    let mut params_by_tab = BTreeMap::new();
    for tab in grid_layout(dashboard).tabs {
        let mut params = BTreeSet::new();
        for item in &tab.items {
            collect_node_params(&graph, item.node, &item.path, &mut params);
        }
        params_by_tab.insert(tab.id, params.into_iter().collect());
    }
    params_by_tab
}

fn collect_node_params(
    graph: &DependencyGraph,
    node: &LayoutNode,
    path: &str,
    params: &mut BTreeSet<String>,
) {
    match node {
        LayoutNode::Section(section) => {
            for (index, child) in section.children.iter().enumerate() {
                collect_node_params(graph, child, &format!("{path}.children[{index}]"), params);
            }
        }
        LayoutNode::Card(card) => {
            for (index, child) in card.children.iter().enumerate() {
                collect_node_params(graph, child, &format!("{path}.children[{index}]"), params);
            }
        }
        LayoutNode::Group(group) => {
            for (index, child) in group.children.iter().enumerate() {
                collect_node_params(graph, child, &format!("{path}.children[{index}]"), params);
            }
        }
        LayoutNode::Component(component) => {
            let id = component_id(component, path);
            for dependency in graph.transitive_dependencies(&NodeId::Component(id)) {
                if let NodeId::Param(name) = dependency {
                    params.insert(name);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use dash_ir::{
        CardNode, Component, Dashboard, Dimension, Frontmatter, GgsqlBlock, GroupNode, LayoutNode,
        Metric, MetricCard, Model, Param, ParamKind, Selection, SelectionGesture, SelectionMode,
        SelfMode, StringMap,
    };

    use super::*;

    fn dashboard() -> Dashboard {
        let mut fm = Frontmatter::default();
        fm.params.insert(
            "region".into(),
            Param {
                label: None,
                kind: ParamKind::Select,
                default: None,
                from: Some("SELECT DISTINCT region FROM main.retail.fct_orders".into()),
                choices: vec![],
                min: None,
                max: None,
                step: None,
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
        fm.models.insert(
            "sales".into(),
            Model {
                sql: "SELECT week, region, region = {{params.region}} AS hit FROM main.retail.fct_orders".into(),
                filter_by: vec!["region_pick".into()],
                execution: None,
            },
        );
        fm.metrics.insert(
            "revenue".into(),
            Metric {
                model: Some("sales".into()),
                expr: "sum(revenue)".into(),
                format: None,
                label: None,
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

        let plot = GgsqlBlock {
            id: Some("trend".into()),
            title: None,
            query: "SELECT * FROM {{models.sales}} VISUALISE week AS x DRAW line".into(),
            attrs: StringMap::new(),
        };
        let table = GgsqlBlock {
            id: Some("detail".into()),
            title: None,
            query: "SELECT * FROM {{models.sales}} TABULATE *".into(),
            attrs: StringMap::new(),
        };
        let kpi = MetricCard {
            id: Some("kpi".into()),
            title: None,
            metric: "revenue".into(),
            attrs: StringMap::new(),
        };
        let layout = vec![
            LayoutNode::Component(Component::Plot(plot)),
            LayoutNode::Card(CardNode {
                title: None,
                attrs: StringMap::new(),
                children: vec![
                    LayoutNode::Component(Component::Table(table)),
                    LayoutNode::Component(Component::Metric(kpi)),
                ],
            }),
        ];
        let _ = Component::Text(dash_ir::TextBlock {
            text: "unused".into(),
        });
        Dashboard {
            frontmatter: fm,
            layout,
        }
    }

    fn pos(order: &[NodeId], node: &NodeId) -> usize {
        order
            .iter()
            .position(|item| item == node)
            .unwrap_or_else(|| panic!("missing {node} in {order:#?}"))
    }

    #[test]
    fn infers_data_and_component_edges() {
        let graph = DependencyGraph::build(&dashboard());
        let trend = NodeId::Component("trend".into());
        let detail = NodeId::Component("detail".into());
        let kpi = NodeId::Component("kpi".into());
        let sales = NodeId::Model("sales".into());
        let region_pick = NodeId::Selection("region_pick".into());
        let region = NodeId::Param("region".into());
        let revenue = NodeId::Metric("revenue".into());

        assert!(graph.dependents_of(&region).contains(&sales));
        assert!(graph.dependents_of(&sales).contains(&trend));
        assert!(graph.dependents_of(&sales).contains(&detail));
        assert!(graph.dependents_of(&trend).contains(&region_pick));
        assert!(graph.dependents_of(&region_pick).contains(&detail));
        assert!(graph.dependents_of(&sales).contains(&revenue));
        assert!(graph.dependents_of(&revenue).contains(&kpi));
    }

    #[test]
    fn selection_source_ignores_its_own_filter() {
        let graph = DependencyGraph::build(&dashboard());
        let trend = NodeId::Component("trend".into());
        let region_pick = NodeId::Selection("region_pick".into());
        // trend -> region_pick (emission), but not region_pick -> trend.
        assert!(graph.edge_exists(&trend, &region_pick));
        assert!(!graph.edge_exists(&region_pick, &trend));
        assert!(
            graph
                .dependencies_of(&trend)
                .contains(&NodeId::Model("sales".into()))
        );
        assert!(!graph.dependencies_of(&trend).contains(&region_pick));
    }

    #[test]
    fn topological_order_is_consistent() {
        let graph = DependencyGraph::build(&dashboard());
        let order = graph.topological_order().expect("acyclic graph");
        let region = NodeId::Param("region".into());
        let sales = NodeId::Model("sales".into());
        let trend = NodeId::Component("trend".into());
        let detail = NodeId::Component("detail".into());
        let region_pick = NodeId::Selection("region_pick".into());
        let revenue = NodeId::Metric("revenue".into());
        let kpi = NodeId::Component("kpi".into());

        assert!(pos(&order, &region) < pos(&order, &sales));
        assert!(pos(&order, &sales) < pos(&order, &trend));
        assert!(pos(&order, &trend) < pos(&order, &region_pick));
        assert!(pos(&order, &region_pick) < pos(&order, &detail));
        assert!(pos(&order, &sales) < pos(&order, &revenue));
        assert!(pos(&order, &revenue) < pos(&order, &kpi));
    }

    #[test]
    fn selection_source_with_self_filter_creates_a_cycle() {
        let mut dash = dashboard();
        dash.frontmatter
            .selections
            .get_mut("region_pick")
            .unwrap()
            .self_mode = SelfMode::Filter;
        let graph = DependencyGraph::build(&dash);
        let err = graph.topological_order().unwrap_err();
        let message = err.to_string();
        assert!(message.contains("selection:region_pick"));
        assert!(message.contains("component:trend"));
    }

    #[test]
    fn model_cycle_is_detected() {
        let mut dash = dashboard();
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
        let graph = DependencyGraph::build(&dash);
        assert!(matches!(
            graph.topological_order(),
            Err(GraphError::Cycle(_))
        ));
    }

    #[test]
    fn transitive_dependencies_include_filters() {
        let graph = DependencyGraph::build(&dashboard());
        let detail = NodeId::Component("detail".into());
        let deps = graph.transitive_dependencies(&detail);
        assert!(deps.contains(&NodeId::Selection("region_pick".into())));
        assert!(deps.contains(&NodeId::Component("trend".into())));
        assert!(deps.contains(&NodeId::Model("sales".into())));
        assert!(deps.contains(&NodeId::Param("region".into())));
    }

    #[test]
    fn tab_params_follow_transitive_references_and_selection_reset_inputs() {
        let mut dash = dashboard();
        let extra_param = |label: &str| Param {
            label: Some(label.into()),
            kind: ParamKind::Text,
            default: None,
            from: None,
            choices: vec![],
            min: None,
            max: None,
            step: None,
            min_chars: None,
            limit: None,
        };
        dash.frontmatter
            .params
            .insert("period".into(), extra_param("Period"));
        dash.frontmatter
            .params
            .insert("unused".into(), extra_param("Unused"));
        dash.frontmatter
            .selections
            .get_mut("region_pick")
            .unwrap()
            .reset_on = vec!["period".into()];
        let tab = |id: &str, title: &str, children: Vec<LayoutNode>| {
            LayoutNode::Group(GroupNode {
                id: Some(id.into()),
                classes: vec!["tab".into()],
                attrs: [("title".to_string(), title.to_string())]
                    .into_iter()
                    .collect(),
                children,
            })
        };
        let overview = dash.layout[0].clone();
        let detail = dash.layout[1].clone();
        let notes = LayoutNode::Card(CardNode {
            title: Some("Notes".into()),
            attrs: StringMap::new(),
            children: vec![LayoutNode::Component(Component::Text(dash_ir::TextBlock {
                text: "Static notes".into(),
            }))],
        });
        dash.layout = vec![LayoutNode::Group(GroupNode {
            id: None,
            classes: vec!["tabs".into()],
            attrs: StringMap::new(),
            children: vec![
                tab("overview", "Overview", vec![overview]),
                tab("detail", "Detail", vec![detail]),
                tab("notes", "Notes", vec![notes]),
            ],
        })];
        let params = tab_param_map(&dash);
        assert_eq!(params["overview"], vec!["region"]);
        assert_eq!(params["detail"], vec!["period", "region"]);
        assert!(params["notes"].is_empty());
        assert!(!params["overview"].contains(&"period".to_string()));
        assert!(!params.values().flatten().any(|name| name == "unused"));
    }

    #[test]
    fn inputs_and_metric_cards_depend_on_their_targets() {
        let mut dash = dashboard();
        let input = Component::Input(dash_ir::InputControl {
            param: "region".into(),
            attrs: StringMap::new(),
        });
        dash.layout.push(LayoutNode::Component(input));
        let graph = DependencyGraph::build(&dash);
        let input_node = NodeId::Component("layout[2]".into());
        assert!(
            graph
                .dependencies_of(&input_node)
                .contains(&NodeId::Param("region".into()))
        );
        let kpi_node = NodeId::Component("kpi".into());
        assert!(
            graph
                .dependencies_of(&kpi_node)
                .contains(&NodeId::Metric("revenue".into()))
        );
    }
}

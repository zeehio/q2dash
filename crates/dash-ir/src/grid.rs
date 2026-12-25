//! 12-column grid and tab layout helpers.
//!
//! Grid placement is expressed with the 1-based `col`, `row`, `w`, `h`
//! attributes on chart nodes (`.card`, `.kpi`, ggsql chunks and code blocks).
//! Tabs are a `.tabs` div containing `.tab` divs; without `.tabs` a grid
//! dashboard has one implicit tab. Dashboards without any placement attribute
//! keep the legacy flow layout.

use crate::{Component, Dashboard, LayoutNode, StringMap};

/// Number of columns in the dashboard grid.
pub const GRID_COLUMNS: u32 = 12;
/// Height of one grid row in CSS pixels.
pub const GRID_ROW_UNIT_PX: u32 = 48;
/// Gap between grid cells in CSS pixels.
pub const GRID_GAP_PX: u32 = 16;

/// Position and span of a chart on the 12-column grid. All values are 1-based
/// except `w`/`h`, which are spans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridPlacement {
    pub col: u32,
    pub row: u32,
    pub w: u32,
    pub h: u32,
}

impl GridPlacement {
    /// Parse and validate placement attrs. Returns `Ok(None)` when none of the
    /// four attributes are present, and an error when they are incomplete,
    /// malformed or outside the grid.
    pub fn from_attrs(attrs: &StringMap) -> Result<Option<Self>, String> {
        const KEYS: [&str; 4] = ["col", "row", "w", "h"];
        let present = KEYS.iter().filter(|key| attrs.contains_key(**key)).count();
        if present == 0 {
            return Ok(None);
        }
        let mut parsed = [0u32; 4];
        for (index, key) in KEYS.iter().enumerate() {
            let Some(raw) = attrs.get(*key) else {
                return Err(format!("missing grid attribute `{key}`"));
            };
            let value = raw.trim().parse::<u32>().map_err(|_| {
                format!("grid attribute `{key}` must be a positive integer, got {raw:?}")
            })?;
            if value == 0 {
                return Err(format!("grid attribute `{key}` must be at least 1"));
            }
            parsed[index] = value;
        }
        let [col, row, w, h] = parsed;
        if col > GRID_COLUMNS {
            return Err(format!(
                "grid column {col} is outside the {GRID_COLUMNS}-column grid"
            ));
        }
        if w > GRID_COLUMNS - col + 1 {
            return Err(format!(
                "grid item starting at column {col} with width {w} exceeds the {GRID_COLUMNS}-column grid"
            ));
        }
        Ok(Some(Self { col, row, w, h }))
    }

    /// Whether this rectangle overlaps `other` (inclusive cell ranges).
    pub fn overlaps(&self, other: &Self) -> bool {
        let self_right = self.col + self.w - 1;
        let other_right = other.col + other.w - 1;
        let self_bottom = self.row + self.h - 1;
        let other_bottom = other.row + other.h - 1;
        self.col <= other_right
            && other.col <= self_right
            && self.row <= other_bottom
            && other.row <= self_bottom
    }
}

/// The kind of chart occupying a grid cell, with its default/minimum sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridItemKind {
    Kpi,
    Markdown,
    Table,
    Plot,
    Gauge,
    Funnel,
    Pivot,
    Image,
    Button,
    Other,
}

impl GridItemKind {
    /// Minimum `(columns, rows)` before the chart keeps its content size and
    /// scrolls internally.
    pub fn min_size(self) -> (u32, u32) {
        match self {
            Self::Kpi => (2, 2),
            Self::Markdown => (3, 2),
            Self::Table => (4, 4),
            Self::Plot => (4, 4),
            Self::Gauge => (2, 3),
            Self::Funnel => (3, 3),
            Self::Pivot => (4, 4),
            Self::Image => (2, 2),
            Self::Button => (2, 1),
            Self::Other => (1, 1),
        }
    }

    /// Default `(columns, rows)` when the studio places a new chart.
    pub fn default_size(self) -> (u32, u32) {
        match self {
            Self::Kpi => (2, 2),
            Self::Markdown => (6, 2),
            Self::Table => (6, 6),
            Self::Plot => (6, 6),
            Self::Gauge => (3, 4),
            Self::Funnel => (4, 5),
            Self::Pivot => (8, 6),
            Self::Image => (6, 4),
            Self::Button => (2, 1),
            Self::Other => (3, 2),
        }
    }

    /// CSS class fragment used by the renderer.
    pub fn css_name(self) -> &'static str {
        match self {
            Self::Kpi => "kpi",
            Self::Markdown => "markdown",
            Self::Table => "table",
            Self::Plot => "plot",
            Self::Gauge => "gauge",
            Self::Funnel => "funnel",
            Self::Pivot => "pivot",
            Self::Image => "image",
            Self::Button => "button",
            Self::Other => "other",
        }
    }
}

/// The attributes map that may carry grid placement for `node`.
pub fn placement_attrs(node: &LayoutNode) -> Option<&StringMap> {
    match node {
        LayoutNode::Card(card) => Some(&card.attrs),
        LayoutNode::Component(Component::Metric(card)) => Some(&card.attrs),
        LayoutNode::Component(Component::Plot(block))
        | LayoutNode::Component(Component::Table(block)) => Some(&block.attrs),
        LayoutNode::Component(Component::Code(block)) => Some(&block.attrs),
        LayoutNode::Component(Component::Gauge(block)) => Some(&block.attrs),
        LayoutNode::Component(Component::Funnel(block)) => Some(&block.attrs),
        LayoutNode::Component(Component::Pivot(block)) => Some(&block.attrs),
        LayoutNode::Component(Component::Image(block)) => Some(&block.attrs),
        LayoutNode::Component(Component::Button(block)) => Some(&block.attrs),
        _ => None,
    }
}

/// Whether `node` has any placement attribute at all (even malformed).
pub fn has_placement_attrs(node: &LayoutNode) -> bool {
    placement_attrs(node).is_some_and(|attrs| {
        ["col", "row", "w", "h"]
            .iter()
            .any(|key| attrs.contains_key(*key))
    })
}

/// The grid placement of `node`, if it has one.
pub fn node_placement(node: &LayoutNode) -> Result<Option<GridPlacement>, String> {
    let Some(attrs) = placement_attrs(node) else {
        return Ok(None);
    };
    GridPlacement::from_attrs(attrs)
}

/// The kind of grid item represented by `node`.
pub fn grid_item_kind(node: &LayoutNode) -> GridItemKind {
    match node {
        LayoutNode::Component(Component::Metric(_)) => GridItemKind::Kpi,
        LayoutNode::Component(Component::Plot(_)) => GridItemKind::Plot,
        LayoutNode::Component(Component::Table(_)) => GridItemKind::Table,
        LayoutNode::Component(Component::Gauge(_)) => GridItemKind::Gauge,
        LayoutNode::Component(Component::Funnel(_)) => GridItemKind::Funnel,
        LayoutNode::Component(Component::Pivot(_)) => GridItemKind::Pivot,
        LayoutNode::Component(Component::Image(_)) => GridItemKind::Image,
        LayoutNode::Component(Component::Button(_)) => GridItemKind::Button,
        LayoutNode::Card(_) => GridItemKind::Markdown,
        _ => GridItemKind::Other,
    }
}

/// Whether `node` is a sidebar container (a `.sidebar` section or div).
pub fn is_sidebar(node: &LayoutNode) -> bool {
    match node {
        LayoutNode::Section(section) => section.classes.iter().any(|class| class == "sidebar"),
        LayoutNode::Group(group) => group.classes.iter().any(|class| class == "sidebar"),
        _ => false,
    }
}

/// Whether `node` is a `.tabs` container.
pub fn is_tabs_group(node: &LayoutNode) -> bool {
    matches!(node, LayoutNode::Group(group) if group.classes.iter().any(|class| class == "tabs"))
}

/// Whether `node` is a `.tab` container.
pub fn is_tab_group(node: &LayoutNode) -> bool {
    matches!(node, LayoutNode::Group(group) if group.classes.iter().any(|class| class == "tab"))
}

fn node_has_grid_attrs_recursive(node: &LayoutNode) -> bool {
    if is_sidebar(node) {
        return false;
    }
    if has_placement_attrs(node) {
        return true;
    }
    match node {
        LayoutNode::Section(section) => section.children.iter().any(node_has_grid_attrs_recursive),
        LayoutNode::Card(card) => card.children.iter().any(node_has_grid_attrs_recursive),
        LayoutNode::Group(group) => group.children.iter().any(node_has_grid_attrs_recursive),
        LayoutNode::Component(_) => false,
    }
}

/// Whether the dashboard uses grid layout (any node has a placement attribute).
pub fn dashboard_uses_grid(dashboard: &Dashboard) -> bool {
    dashboard.layout.iter().any(node_has_grid_attrs_recursive)
}

/// A grid item node with its layout path (matching adapter span paths).
#[derive(Debug, Clone)]
pub struct GridItemRef<'a> {
    pub path: String,
    pub node: &'a LayoutNode,
}

/// One tab of a grid dashboard.
#[derive(Debug, Clone)]
pub struct GridTab<'a> {
    pub id: String,
    pub title: String,
    /// For explicit `.tabs`, the layout path of the `.tab` group.
    pub path: String,
    pub items: Vec<GridItemRef<'a>>,
}

/// The grid structure of a dashboard: explicit tabs, or one implicit tab for
/// the top-level content.
#[derive(Debug, Clone)]
pub struct GridLayoutRef<'a> {
    pub explicit_tabs: bool,
    pub tabs: Vec<GridTab<'a>>,
}

/// Resolve a `.tab` group's `(id, title)` attributes, falling back to
/// `tab-<n>` for a missing id and the id for a missing title.
pub fn tab_identity(group: &crate::GroupNode, index: usize) -> (String, String) {
    let id = group
        .id
        .clone()
        .or_else(|| group.attrs.get("id").cloned())
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| format!("tab-{}", index + 1));
    let title = group
        .attrs
        .get("title")
        .cloned()
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| id.clone());
    (id, title)
}

/// Extract tabs and grid items from a dashboard. Top-level sidebar nodes are
/// excluded. In explicit-tab mode, any content outside `.tabs` is ignored here
/// (validation reports it); each `.tab` child of `.tabs` becomes a tab.
pub fn grid_layout(dashboard: &Dashboard) -> GridLayoutRef<'_> {
    let mut tabs = Vec::new();
    let mut explicit_tabs = false;
    let mut implicit_items = Vec::new();
    for (index, node) in dashboard.layout.iter().enumerate() {
        let path = format!("layout[{index}]");
        if is_sidebar(node) {
            continue;
        }
        if is_tabs_group(node) {
            explicit_tabs = true;
            if let LayoutNode::Group(group) = node {
                for (tab_index, child) in group.children.iter().enumerate() {
                    let tab_path = format!("{path}.children[{tab_index}]");
                    if let LayoutNode::Group(tab_group) = child
                        && is_tab_group(child)
                    {
                        let (id, title) = tab_identity(tab_group, tab_index);
                        let items = tab_group
                            .children
                            .iter()
                            .enumerate()
                            .map(|(item_index, item)| GridItemRef {
                                path: format!("{tab_path}.children[{item_index}]"),
                                node: item,
                            })
                            .collect();
                        tabs.push(GridTab {
                            id,
                            title,
                            path: tab_path,
                            items,
                        });
                    }
                }
            }
            continue;
        }
        implicit_items.push(GridItemRef { path, node });
    }
    if !explicit_tabs {
        tabs.push(GridTab {
            id: "main".to_string(),
            title: String::new(),
            path: "layout".to_string(),
            items: implicit_items,
        });
    } else if !implicit_items.is_empty() {
        // Keep the non-tab content visible in an implicit first grid rather
        // than dropping it; validation reports the unsupported mix.
        tabs.insert(
            0,
            GridTab {
                id: "main".to_string(),
                title: String::new(),
                path: "layout".to_string(),
                items: implicit_items,
            },
        );
    }
    GridLayoutRef {
        explicit_tabs,
        tabs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CardNode, CodeBlock, GgsqlBlock, GroupNode, MetricCard, SectionNode};

    fn attrs(pairs: &[(&str, &str)]) -> StringMap {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    fn group(
        id: Option<&str>,
        classes: &[&str],
        attrs: StringMap,
        children: Vec<LayoutNode>,
    ) -> LayoutNode {
        LayoutNode::Group(GroupNode {
            id: id.map(str::to_string),
            classes: classes.iter().map(|class| class.to_string()).collect(),
            attrs,
            children,
        })
    }

    fn plot(attrs: StringMap) -> LayoutNode {
        LayoutNode::Component(Component::Plot(GgsqlBlock {
            id: Some("plot".into()),
            title: Some("Plot".into()),
            query: "SELECT 1 AS x VISUALISE x AS x DRAW bar".into(),
            attrs,
        }))
    }

    fn kpi(attrs: StringMap) -> LayoutNode {
        LayoutNode::Component(Component::Metric(MetricCard {
            id: Some("kpi".into()),
            title: Some("KPI".into()),
            metric: "total".into(),
            attrs,
        }))
    }

    fn card(attrs: StringMap) -> LayoutNode {
        LayoutNode::Card(CardNode {
            title: Some("Notes".into()),
            attrs,
            children: vec![],
        })
    }

    #[test]
    fn placement_parses_and_rejects_invalid_values() {
        assert_eq!(
            GridPlacement::from_attrs(&attrs(&[
                ("col", "1"),
                ("row", "3"),
                ("w", "12"),
                ("h", "6")
            ])),
            Ok(Some(GridPlacement {
                col: 1,
                row: 3,
                w: 12,
                h: 6
            }))
        );
        assert_eq!(GridPlacement::from_attrs(&attrs(&[])), Ok(None));
        assert_eq!(GridPlacement::from_attrs(&StringMap::new()), Ok(None));
        assert!(
            GridPlacement::from_attrs(&attrs(&[("col", "1"), ("row", "1"), ("w", "6")])).is_err()
        );
        assert!(
            GridPlacement::from_attrs(&attrs(&[
                ("col", "0"),
                ("row", "1"),
                ("w", "6"),
                ("h", "2")
            ]))
            .is_err()
        );
        assert!(
            GridPlacement::from_attrs(&attrs(&[
                ("col", "8"),
                ("row", "1"),
                ("w", "6"),
                ("h", "2")
            ]))
            .is_err()
        );
        assert!(
            GridPlacement::from_attrs(&attrs(&[
                ("col", "13"),
                ("row", "1"),
                ("w", "1"),
                ("h", "2")
            ]))
            .is_err()
        );
        assert!(
            GridPlacement::from_attrs(&attrs(&[
                ("col", "1"),
                ("row", "1"),
                ("w", "4294967295"),
                ("h", "2")
            ]))
            .is_err()
        );
        assert!(
            GridPlacement::from_attrs(&attrs(&[
                ("col", "1"),
                ("row", "x"),
                ("w", "6"),
                ("h", "2")
            ]))
            .is_err()
        );
    }

    #[test]
    fn overlap_and_kind_sizes_match_the_grid_spec() {
        let a = GridPlacement {
            col: 1,
            row: 1,
            w: 2,
            h: 2,
        }
        .overlaps(&GridPlacement {
            col: 3,
            row: 1,
            w: 2,
            h: 2,
        });
        let b = GridPlacement {
            col: 1,
            row: 1,
            w: 2,
            h: 2,
        }
        .overlaps(&GridPlacement {
            col: 2,
            row: 2,
            w: 2,
            h: 2,
        });
        assert!(!a);
        assert!(b);
        assert_eq!(GridItemKind::Kpi.default_size(), (2, 2));
        assert_eq!(GridItemKind::Kpi.min_size(), (2, 2));
        assert_eq!(GridItemKind::Markdown.default_size(), (6, 2));
        assert_eq!(GridItemKind::Markdown.min_size(), (3, 2));
        assert_eq!(GridItemKind::Table.default_size(), (6, 6));
        assert_eq!(GridItemKind::Table.min_size(), (4, 4));
        assert_eq!(GridItemKind::Plot.default_size(), (6, 6));
        assert_eq!(GridItemKind::Plot.min_size(), (4, 4));
        assert_eq!(grid_item_kind(&plot(StringMap::new())), GridItemKind::Plot);
        assert_eq!(grid_item_kind(&kpi(StringMap::new())), GridItemKind::Kpi);
        assert_eq!(
            grid_item_kind(&card(StringMap::new())),
            GridItemKind::Markdown
        );
        assert_eq!(
            grid_item_kind(&LayoutNode::Component(Component::Code(CodeBlock {
                language: "r".into(),
                code: "1".into(),
                attrs: StringMap::new(),
            }))),
            GridItemKind::Other
        );
    }

    #[test]
    fn grid_mode_ignores_sidebar_placement_but_detects_nested_charts() {
        let sidebar = LayoutNode::Section(SectionNode {
            level: 2,
            title: "Filters".into(),
            classes: vec!["sidebar".into()],
            attrs: StringMap::new(),
            children: vec![card(attrs(&[
                ("col", "1"),
                ("row", "1"),
                ("w", "2"),
                ("h", "2"),
            ]))],
        });
        let legacy = Dashboard {
            frontmatter: Default::default(),
            layout: vec![sidebar.clone(), plot(StringMap::new())],
        };
        assert!(!dashboard_uses_grid(&legacy));

        let nested = Dashboard {
            frontmatter: Default::default(),
            layout: vec![
                sidebar,
                LayoutNode::Card(CardNode {
                    title: None,
                    attrs: StringMap::new(),
                    children: vec![plot(attrs(&[
                        ("col", "1"),
                        ("row", "1"),
                        ("w", "4"),
                        ("h", "4"),
                    ]))],
                }),
            ],
        };
        assert!(dashboard_uses_grid(&nested));
    }

    #[test]
    fn extracts_implicit_and_explicit_tabs_in_order() {
        let implicit_plot = plot(attrs(&[("col", "1"), ("row", "1"), ("w", "6"), ("h", "6")]));
        let implicit = Dashboard {
            frontmatter: Default::default(),
            layout: vec![
                kpi(attrs(&[("col", "1"), ("row", "1"), ("w", "2"), ("h", "2")])),
                implicit_plot,
            ],
        };
        let layout = grid_layout(&implicit);
        assert!(!layout.explicit_tabs);
        assert_eq!(layout.tabs.len(), 1);
        assert_eq!(layout.tabs[0].id, "main");
        assert_eq!(layout.tabs[0].items.len(), 2);
        assert_eq!(layout.tabs[0].items[0].path, "layout[0]");
        assert_eq!(layout.tabs[0].items[1].path, "layout[1]");

        let tabs = group(
            None,
            &["tabs"],
            StringMap::new(),
            vec![
                group(
                    Some("overview"),
                    &["tab"],
                    attrs(&[("title", "Overview")]),
                    vec![
                        kpi(attrs(&[("col", "1"), ("row", "1"), ("w", "2"), ("h", "2")])),
                        card(attrs(&[("col", "3"), ("row", "1"), ("w", "6"), ("h", "2")])),
                    ],
                ),
                group(
                    Some("detail"),
                    &["tab"],
                    attrs(&[("title", "Detail")]),
                    vec![plot(attrs(&[
                        ("col", "1"),
                        ("row", "1"),
                        ("w", "6"),
                        ("h", "6"),
                    ]))],
                ),
            ],
        );
        let explicit = Dashboard {
            frontmatter: Default::default(),
            layout: vec![
                LayoutNode::Section(SectionNode {
                    level: 2,
                    title: "Filters".into(),
                    classes: vec!["sidebar".into()],
                    attrs: StringMap::new(),
                    children: vec![],
                }),
                tabs,
            ],
        };
        let layout = grid_layout(&explicit);
        assert!(layout.explicit_tabs);
        let ids: Vec<_> = layout.tabs.iter().map(|tab| tab.id.as_str()).collect();
        assert_eq!(ids, vec!["overview", "detail"]);
        assert_eq!(layout.tabs[0].title, "Overview");
        assert_eq!(layout.tabs[0].path, "layout[1].children[0]");
        assert_eq!(
            layout.tabs[0].items[0].path,
            "layout[1].children[0].children[0]"
        );
        assert_eq!(
            layout.tabs[0].items[1].path,
            "layout[1].children[0].children[1]"
        );
        assert_eq!(
            layout.tabs[1].items[0].path,
            "layout[1].children[1].children[0]"
        );
        let LayoutNode::Group(tabs) = &explicit.layout[1] else {
            unreachable!();
        };
        let LayoutNode::Group(detail) = &tabs.children[1] else {
            unreachable!();
        };
        let untitled = GroupNode {
            id: Some("summary".into()),
            classes: vec!["tab".into()],
            attrs: StringMap::new(),
            children: vec![],
        };
        assert_eq!(
            tab_identity(detail, 1),
            ("detail".to_string(), "Detail".to_string())
        );
        assert_eq!(
            tab_identity(&untitled, 4),
            ("summary".to_string(), "summary".to_string())
        );
    }
}

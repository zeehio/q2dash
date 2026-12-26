//! Core intermediate representation for declarative dashboards.
//!
//! `dash-ir` is deliberately free of any compiler-frontend, runtime, or
//! frontend-framework dependency. The QMD/q2 adapter lowers into these types;
//! later stages (semantic checks, reactive graph, planner, codegen) consume
//! them.

pub mod grid;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub type StringMap = BTreeMap<String, String>;

/// Declarations that can appear in YAML frontmatter.
///
/// The document body is parsed separately by the frontend adapter and attached
/// later as [`Dashboard::layout`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Frontmatter {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub sources: BTreeMap<String, Source>,
    #[serde(default)]
    pub dimensions: BTreeMap<String, Dimension>,
    #[serde(default)]
    pub params: BTreeMap<String, Param>,
    #[serde(default)]
    pub selections: BTreeMap<String, Selection>,
    #[serde(default)]
    pub models: BTreeMap<String, Model>,
    #[serde(default)]
    pub metrics: BTreeMap<String, Metric>,
    /// Component export policy (`export: false` or a settings mapping).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export: Option<ExportSetting>,
    /// Source spans keyed by diagnostic path (e.g. `models.sales.sql`,
    /// `layout[1].children[0].query`), populated by the QMD adapter.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub source_spans: BTreeMap<String, SourceSpan>,
}

/// A 0-based source span (LSP-compatible lines/columns plus byte offsets).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSpan {
    #[serde(default)]
    pub file_id: usize,
    pub start_line: u32,
    pub start_column: u32,
    pub end_line: u32,
    pub end_column: u32,
    pub start_offset: usize,
    pub end_offset: usize,
}

/// A complete dashboard document: frontmatter declarations + body layout.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Dashboard {
    #[serde(flatten)]
    pub frontmatter: Frontmatter,
    #[serde(default)]
    pub layout: Vec<LayoutNode>,
}

/// Component export formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    Svg,
    Pdf,
    Png,
    Csv,
    Xlsx,
}

impl ExportFormat {
    pub const ALL: [ExportFormat; 5] = [
        ExportFormat::Svg,
        ExportFormat::Pdf,
        ExportFormat::Png,
        ExportFormat::Csv,
        ExportFormat::Xlsx,
    ];

    pub fn parse_id(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "svg" => Some(Self::Svg),
            "pdf" => Some(Self::Pdf),
            "png" => Some(Self::Png),
            "csv" => Some(Self::Csv),
            "xlsx" => Some(Self::Xlsx),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Svg => "svg",
            Self::Pdf => "pdf",
            Self::Png => "png",
            Self::Csv => "csv",
            Self::Xlsx => "xlsx",
        }
    }

    pub fn extension(self) -> &'static str {
        self.id()
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Svg => "image/svg+xml",
            Self::Pdf => "application/pdf",
            Self::Png => "image/png",
            Self::Csv => "text/csv; charset=utf-8",
            Self::Xlsx => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        }
    }

    pub fn is_image(self) -> bool {
        matches!(self, Self::Svg | Self::Pdf | Self::Png)
    }

    pub fn is_data(self) -> bool {
        matches!(self, Self::Csv | Self::Xlsx)
    }
}

/// Dashboard-level `export:` setting: a boolean or a settings mapping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ExportSetting {
    Bool(bool),
    Config(ExportConfig),
}

/// Mapping form of the dashboard-level `export:` setting.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExportConfig {
    /// Allowed format ids (`svg`, `pdf`, `png`, `csv`, `xlsx`). `None` = all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formats: Option<Vec<String>>,
    /// Row cap as written in the document; validated by `dash-semantics`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rows: Option<serde_json::Value>,
    /// Unknown mapping keys retained for semantic validation.
    #[serde(flatten, default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl ExportConfig {
    pub const DEFAULT_MAX_ROWS: u64 = 100_000;

    /// The configured positive integer row cap, when valid.
    pub fn max_rows(&self) -> Option<u64> {
        match self.max_rows.as_ref()? {
            serde_json::Value::Number(number) => number.as_u64().filter(|value| *value > 0),
            _ => None,
        }
    }
}

impl ExportSetting {
    pub fn enabled(&self) -> bool {
        match self {
            Self::Bool(enabled) => *enabled,
            Self::Config(_) => true,
        }
    }

    pub fn config(&self) -> Option<&ExportConfig> {
        match self {
            Self::Config(config) => Some(config),
            Self::Bool(_) => None,
        }
    }

    /// Allowed formats as configured, or `None` when all formats are allowed.
    pub fn allowed_formats(&self) -> Option<Vec<ExportFormat>> {
        let config = self.config()?;
        let formats = config.formats.as_ref()?;
        Some(
            formats
                .iter()
                .filter_map(|format| ExportFormat::parse_id(format))
                .collect(),
        )
    }

    pub fn max_rows(&self) -> u64 {
        self.config()
            .and_then(ExportConfig::max_rows)
            .unwrap_or(ExportConfig::DEFAULT_MAX_ROWS)
    }
}

impl Dashboard {
    /// Whether exports are enabled at the dashboard level (default: yes).
    pub fn export_enabled(&self) -> bool {
        self.frontmatter
            .export
            .as_ref()
            .map(ExportSetting::enabled)
            .unwrap_or(true)
    }

    /// Dashboard row cap before any deployment ceiling.
    pub fn export_max_rows(&self) -> u64 {
        self.frontmatter
            .export
            .as_ref()
            .map(ExportSetting::max_rows)
            .unwrap_or(ExportConfig::DEFAULT_MAX_ROWS)
    }

    /// Whether a format is permitted by the dashboard `export.formats` list.
    pub fn export_format_allowed(&self, format: ExportFormat) -> bool {
        if !self.export_enabled() {
            return false;
        }
        match self
            .frontmatter
            .export
            .as_ref()
            .and_then(ExportSetting::allowed_formats)
        {
            Some(allowed) => allowed.contains(&format),
            None => true,
        }
    }
}

/// Per-component opt-out attribute (`export: false` on a div or `#| export: false`).
pub fn component_export_enabled(attrs: &StringMap) -> bool {
    !attrs
        .get("export")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("false"))
}

/// A named database connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    /// Connection URI understood by ggsql, e.g.
    /// `databricks://token:...@host/sql/1.0/warehouses/id?catalog=main&schema=retail`.
    pub ggsql_uri: String,
    #[serde(default)]
    pub catalog: Option<String>,
    #[serde(default)]
    pub schema: Option<String>,
}

/// A semantic dimension: a name components/selections can refer to, and the SQL
/// expression (or column) that implements it in a model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Dimension {
    pub from: String,
}

/// A declared input control (slider, select, date range, ...).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Param {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(rename = "type")]
    pub kind: ParamKind,
    #[serde(default)]
    pub default: Option<serde_json::Value>,
    /// SQL query that provides the choices of a select/multi-select.
    #[serde(default)]
    pub from: Option<String>,
    /// Static choices (alternative to `from`).
    #[serde(default)]
    pub choices: Vec<serde_json::Value>,
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
    #[serde(default)]
    pub step: Option<f64>,
    /// Minimum characters before a `search_select` queries its choices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_chars: Option<u32>,
    /// Maximum number of choices returned/rendered for a select.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamKind {
    Select,
    /// Searchable combobox: choices are fetched on demand from `from`.
    SearchSelect,
    MultiSelect,
    DateRange,
    Slider,
    Search,
    Toggle,
    Text,
}

/// A selection source: a typed piece of interaction state produced by a
/// component and consumed by models/components as a filter or highlight.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Selection {
    /// Component id that emits the selection.
    pub from: String,
    pub on: SelectionGesture,
    /// Dimensions selected (names from `dimensions` or plain columns).
    pub dimensions: Vec<String>,
    #[serde(default)]
    pub mode: SelectionMode,
    /// What happens to the source component itself when the selection is active.
    #[serde(default, rename = "self")]
    pub self_mode: SelfMode,
    /// Parameters that clear this selection when their value changes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reset_on: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionGesture {
    Click,
    Brush,
    RowClick,
    ColumnClick,
    Hover,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelectionMode {
    #[default]
    Replace,
    Toggle,
    Multi,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelfMode {
    #[default]
    Keep,
    Highlight,
    Filter,
}

/// A named SQL model (a table/view-like query).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Model {
    pub sql: String,
    /// Selections that filter this model (AND-ed together).
    #[serde(default)]
    pub filter_by: Vec<String>,
    #[serde(default)]
    pub execution: Option<ExecutionPolicy>,
}

/// Execution hints for the warehouse/cache/browser planner.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExecutionPolicy {
    #[serde(default)]
    pub initial: Option<Engine>,
    #[serde(default)]
    pub interactions: Option<Engine>,
    #[serde(default)]
    pub materialize: Option<String>,
    #[serde(default)]
    pub ttl: Option<String>,
    #[serde(default)]
    pub extract: Option<ExtractPolicy>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    Auto,
    Warehouse,
    Cache,
    Browser,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractPolicy {
    #[serde(default)]
    pub max_rows: Option<u64>,
    #[serde(default)]
    pub max_bytes: Option<String>,
    #[serde(default)]
    pub allow_browser: Option<bool>,
    #[serde(default)]
    pub columns: Vec<String>,
}

/// A named metric used by KPI cards.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Metric {
    /// Model whose rows the metric aggregates over.
    #[serde(default)]
    pub model: Option<String>,
    pub expr: String,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
}

// ---------------------------------------------------------------------------
// Body / layout
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LayoutNode {
    Section(SectionNode),
    Card(CardNode),
    Group(GroupNode),
    Component(Component),
}

/// A generic container div (`.sidebar`, `.toolbar`, `.rows`, `.columns`, ...).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroupNode {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub classes: Vec<String>,
    #[serde(default)]
    pub attrs: StringMap,
    #[serde(default)]
    pub children: Vec<LayoutNode>,
}

/// A layout section produced by a Markdown heading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SectionNode {
    pub level: u8,
    pub title: String,
    #[serde(default)]
    pub classes: Vec<String>,
    #[serde(default)]
    pub attrs: StringMap,
    #[serde(default)]
    pub children: Vec<LayoutNode>,
}

/// A `.card` div.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CardNode {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub attrs: StringMap,
    #[serde(default)]
    pub children: Vec<LayoutNode>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Component {
    Plot(GgsqlBlock),
    Table(GgsqlBlock),
    Metric(MetricCard),
    Input(InputControl),
    Text(TextBlock),
    Code(CodeBlock),
    Gauge(GaugeCard),
    Funnel(FunnelBlock),
    Pivot(PivotBlock),
    Image(ImageBlock),
    Button(ButtonBlock),
}

/// A `VISUALISE` ggsql block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GgsqlBlock {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    pub query: String,
    #[serde(default)]
    pub attrs: StringMap,
}

/// A `::: {.kpi metric="revenue"}` card.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricCard {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    pub metric: String,
    #[serde(default)]
    pub attrs: StringMap,
}

/// A `::: {.input param="region"}` placeholder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputControl {
    pub param: String,
    #[serde(default)]
    pub attrs: StringMap,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextBlock {
    pub text: String,
}

/// A non-ggsql code block preserved for later phases.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodeBlock {
    pub language: String,
    pub code: String,
    #[serde(default)]
    pub attrs: StringMap,
}

/// A `::: {.gauge metric="avg_sale" ...}` component.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct GaugeCard {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub metric: String,
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
    #[serde(default)]
    pub target: Option<f64>,
    #[serde(default)]
    pub thresholds: Vec<GaugeThreshold>,
    #[serde(default)]
    pub attrs: StringMap,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GaugeThreshold {
    pub to: f64,
    pub color: String,
}

/// A `::: {.funnel ...}` component.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct FunnelBlock {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub stages: Vec<FunnelStage>,
    #[serde(default)]
    pub selection_dimension: Option<String>,
    #[serde(default)]
    pub attrs: StringMap,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FunnelStage {
    pub metric: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub value: Option<serde_json::Value>,
}

/// A `::: {.pivot ...}` component.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PivotBlock {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub rows: Vec<String>,
    #[serde(default)]
    pub columns: Vec<String>,
    #[serde(default)]
    pub values: Vec<PivotValue>,
    #[serde(default)]
    pub totals: PivotTotals,
    #[serde(default)]
    pub subtotals: bool,
    #[serde(default)]
    pub page_size: Option<u32>,
    #[serde(default)]
    pub attrs: StringMap,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PivotTotals {
    #[default]
    None,
    Rows,
    Columns,
    Both,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PivotAgg {
    #[default]
    Sum,
    Avg,
    Count,
    Min,
    Max,
    Concat,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConcatOrder {
    #[default]
    Asc,
    Desc,
    None,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PivotValue {
    #[serde(default)]
    pub column: String,
    #[serde(default)]
    pub agg: PivotAgg,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub separator: Option<String>,
    #[serde(default)]
    pub distinct: bool,
    #[serde(default)]
    pub order: ConcatOrder,
}

/// A `::: {.image src="..." alt="..."}` component.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ImageBlock {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub src: String,
    #[serde(default)]
    pub alt: String,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub fit: ImageFit,
    #[serde(default)]
    pub areas: Vec<ImageArea>,
    #[serde(default)]
    pub areas_model: Option<String>,
    #[serde(default)]
    pub area_shape: AreaShape,
    #[serde(default)]
    pub attrs: StringMap,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageFit {
    #[default]
    Contain,
    Cover,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AreaShape {
    #[default]
    Rect,
    Circle,
    Poly,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ImageArea {
    #[serde(default)]
    pub shape: AreaShape,
    #[serde(default)]
    pub x: Option<f64>,
    #[serde(default)]
    pub y: Option<f64>,
    #[serde(default)]
    pub w: Option<f64>,
    #[serde(default)]
    pub h: Option<f64>,
    #[serde(default)]
    pub cx: Option<f64>,
    #[serde(default)]
    pub cy: Option<f64>,
    #[serde(default)]
    pub r: Option<f64>,
    #[serde(default)]
    pub points: Vec<[f64; 2]>,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub selection: Option<String>,
    #[serde(default)]
    pub values: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub action: Option<ComponentAction>,
}

/// A declarative button/area action.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionType {
    #[default]
    ResetSelections,
    ResetParams,
    SetParam,
    SwitchTab,
    OpenUrl,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamSetMode {
    #[default]
    Replace,
    Add,
    Remove,
    Toggle,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ComponentAction {
    #[serde(rename = "type")]
    pub kind: ActionType,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub value: Option<serde_json::Value>,
    #[serde(default)]
    pub mode: ParamSetMode,
    #[serde(default)]
    pub tab: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

/// A `::: {.button label="..."}` component.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ButtonBlock {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub style: ButtonStyle,
    #[serde(default)]
    pub action: Option<ComponentAction>,
    #[serde(default)]
    pub attrs: StringMap,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ButtonStyle {
    #[default]
    Secondary,
    Primary,
    Danger,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_full_frontmatter() {
        let json = serde_json::json!({
            "title": "Retail",
            "sources": {
                "uc": { "ggsql_uri": "databricks://token:x@host/sql/1.0/warehouses/abc?catalog=main&schema=retail" }
            },
            "dimensions": { "week": { "from": "date_trunc('WEEK', order_date)" } },
            "params": {
                "region": { "type": "select", "from": "SELECT DISTINCT region FROM orders", "default": "all" },
                "period": { "type": "date_range", "default": "last 90d" }
            },
            "selections": {
                "region_pick": {
                    "from": "trend",
                    "on": "click",
                    "dimensions": ["region"],
                    "mode": "toggle",
                    "self": "keep"
                }
            },
            "models": {
                "sales": {
                    "sql": "SELECT * FROM main.retail.fct_orders",
                    "filter_by": ["region_pick"],
                    "execution": {
                        "initial": "warehouse",
                        "interactions": "auto",
                        "materialize": "session_cache",
                        "ttl": "15m",
                        "extract": { "max_rows": 100000, "max_bytes": "25MB", "allow_browser": true, "columns": ["week", "region"] }
                    }
                }
            },
            "metrics": {
                "revenue": { "model": "sales", "expr": "sum(revenue)", "format": "usd", "label": "Revenue" }
            }
        });

        let fm: Frontmatter = serde_json::from_value(json).unwrap();
        assert_eq!(fm.title.as_deref(), Some("Retail"));
        assert!(fm.sources.contains_key("uc"));
        assert_eq!(fm.dimensions["week"].from, "date_trunc('WEEK', order_date)");
        assert_eq!(fm.params["region"].kind, ParamKind::Select);
        assert_eq!(fm.params["period"].kind, ParamKind::DateRange);
        assert_eq!(fm.selections["region_pick"].mode, SelectionMode::Toggle);
        assert_eq!(fm.selections["region_pick"].self_mode, SelfMode::Keep);
        let model = &fm.models["sales"];
        assert_eq!(model.filter_by, vec!["region_pick"]);
        let exec = model.execution.as_ref().unwrap();
        assert_eq!(exec.initial, Some(Engine::Warehouse));
        assert_eq!(exec.interactions, Some(Engine::Auto));
        assert_eq!(exec.extract.as_ref().unwrap().max_rows, Some(100_000));
        assert_eq!(fm.metrics["revenue"].model.as_deref(), Some("sales"));
        assert_eq!(fm.metrics["revenue"].expr, "sum(revenue)");
    }

    #[test]
    fn frontmatter_defaults_are_empty() {
        let fm: Frontmatter =
            serde_json::from_value(serde_json::json!({ "title": "Empty" })).unwrap();
        assert!(fm.sources.is_empty());
        assert!(fm.params.is_empty());
        assert!(fm.models.is_empty());
        assert!(fm.metrics.is_empty());
        assert!(fm.selections.is_empty());
    }

    #[test]
    fn dashboard_roundtrips() {
        let dash = Dashboard {
            frontmatter: Frontmatter {
                title: Some("Demo".into()),
                metrics: BTreeMap::from([(
                    "revenue".into(),
                    Metric {
                        model: Some("sales".into()),
                        expr: "sum(revenue)".into(),
                        format: Some("usd".into()),
                        label: None,
                    },
                )]),
                ..Default::default()
            },
            layout: vec![LayoutNode::Section(SectionNode {
                level: 2,
                title: "Row".into(),
                classes: vec![],
                attrs: StringMap::from([("height".into(), "16%".into())]),
                children: vec![LayoutNode::Component(Component::Metric(MetricCard {
                    id: None,
                    title: None,
                    metric: "revenue".into(),
                    attrs: StringMap::new(),
                }))],
            })],
        };
        let json = serde_json::to_string(&dash).unwrap();
        let back: Dashboard = serde_json::from_str(&json).unwrap();
        assert_eq!(dash, back);
        assert!(json.contains("\"metrics\""));
        assert!(json.contains("\"layout\""));
    }

    #[test]
    fn export_setting_accepts_boolean_and_mapping_forms() {
        let disabled: Frontmatter =
            serde_json::from_value(serde_json::json!({ "export": false })).unwrap();
        assert!(!disabled.export.as_ref().unwrap().enabled());

        let configured: Frontmatter = serde_json::from_value(serde_json::json!({
            "export": { "formats": ["svg", "csv"], "max_rows": 500 }
        }))
        .unwrap();
        let setting = configured.export.as_ref().unwrap();
        assert!(setting.enabled());
        assert_eq!(setting.max_rows(), 500);
        assert_eq!(
            setting.allowed_formats().unwrap(),
            vec![ExportFormat::Svg, ExportFormat::Csv]
        );
        let dashboard = Dashboard {
            frontmatter: configured,
            layout: vec![],
        };
        assert!(dashboard.export_enabled());
        assert!(dashboard.export_format_allowed(ExportFormat::Csv));
        assert!(!dashboard.export_format_allowed(ExportFormat::Pdf));
        assert_eq!(dashboard.export_max_rows(), 500);
    }

    #[test]
    fn export_config_retains_unknown_keys_and_invalid_max_rows() {
        let fm: Frontmatter = serde_json::from_value(serde_json::json!({
            "export": { "formats": ["svg"], "max_rows": -1, "extra": true }
        }))
        .unwrap();
        let config = fm.export.unwrap();
        let ExportSetting::Config(config) = config else {
            panic!("expected mapping");
        };
        assert!(config.max_rows().is_none());
        assert!(config.extra.contains_key("extra"));
    }
}

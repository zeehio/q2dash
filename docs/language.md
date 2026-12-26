# Language: syntax and semantics (draft)

A document is a regular `.qmd`. For larger dashboards, declarations can live
in shared files referenced from the frontmatter (`sources: sources.yml`,
`semantic: semantic.yml`, `models: models/`, ...); see
[getting-started.md](getting-started.md) for the multi-file layout.

1. **YAML frontmatter**: declarations for data, parameters, metrics,
   selections and dimensions.
2. **Markdown body**: layout (headings) and components (divs, code blocks,
   text).

The frontmatter is parsed with `pampa` (q2) and converted to literal JSON,
without Markdown escaping. The body is walked into a layout tree.

## Frontmatter

### `sources`

Named connections. `ggsql_uri` is a connection URI understood by ggsql
(`duckdb://`, `sqlite://`, `databricks://`, `postgres://`, ...).

```yaml
sources:
  uc:
    ggsql_uri: "databricks://token:$DATABRICKS_TOKEN@host/sql/1.0/warehouses/abc?catalog=main&schema=retail"
    catalog: main
    schema: retail
```

### `dimensions`

Semantic layer: logical name → SQL expression. Selections and models refer to
dimensions, not to concrete columns.

```yaml
dimensions:
  week:     { from: "date_trunc('WEEK', order_date)" }
  region:   { from: "region" }
  category: { from: "category" }
```

### `params`

Typed input controls. Types: `select`, `search_select`, `multi_select`,
`date_range`, `slider`, `search`, `toggle`, `text`.

| Field | Type | Description |
| --- | --- | --- |
| `type` | enum | required |
| `label` | string | visible label |
| `default` | JSON | initial value |
| `from` | SQL | query that derives choices (select/multi_select) |
| `choices` | array | static choices |
| `min`, `max`, `step` | number | for `slider` |
| `min_chars` | integer | minimum characters before a `search_select` queries choices (default 1) |
| `limit` | integer | maximum choices returned/rendered (default 50) |

```yaml
params:
  region:
    type: select
    label: Region
    from: "SELECT DISTINCT region FROM main.retail.fct_orders ORDER BY 1"
    default: all
  period:
    type: date_range
    label: Period
  gene:
    type: search_select
    label: Gene
    from: |
      SELECT gene_symbol FROM genes
      WHERE lower(gene_symbol) LIKE '%' || lower({{search.q}}) || '%'
      ORDER BY gene_symbol LIMIT {{search.limit}}
    default: TP53
    min_chars: 1
    limit: 50
```

`search_select` is a searchable combobox: its `from` query receives the typed
text as `{{search.q}}` (rendered as a safely escaped SQL string literal for the
active dialect) and the configured row cap as `{{search.limit}}`. The browser
debounces requests to `/api/choices`, aborts stale ones and renders only the
returned page; the initial HTML only embeds the current value, never the full
choice list. In Shiny for R/Python it is a selectize input with server-side
loading: selectize calls `dash_choices(handle, param, query)` through a custom
Shiny message (debounced, latest-nonce-wins) and returns only the matching
choices. Use this instead of `select` for large dictionaries (e.g. 20k gene
names).

Controls rendered by `dash-render`: `select` (single select), `multi_select`
(multiple select), `slider` (range input with `<output>`), `toggle` (checkbox),
`search`, `text` and `date_range` (two date inputs).

In SQL templates, scalar parameters render as escaped literals
(`{{params.region}}` → `'North'`); array parameters (`multi_select`,
`date_range`) render as a parenthesised SQL tuple:

```sql
WHERE region IN {{params.regions}}   -- ('North', 'South'); [] -> (NULL)
```

### `models`

Named SQL queries. `filter_by` lists selections applied as filters (AND-ed).
`execution` is a hint for the planner (see `docs/reactive.md`).

```yaml
models:
  sales:
    sql: |
      SELECT week_start, region, category, SUM(revenue) AS revenue
      FROM main.retail.fct_orders
      WHERE region = {{params.region}}
      GROUP BY 1, 2, 3
    filter_by: [region_pick, week_brush]
    execution:
      initial: warehouse
      interactions: auto
      materialize: session_cache
      ttl: 15m
      extract:
        max_rows: 100000
        max_bytes: 25MB
        allow_browser: true
        columns: [week_start, region, category, revenue]
```

### `selections`

Selection/cross-filter state. It is a **typed relation** over dimensions, not
a string.

```yaml
selections:
  region_pick:
    from: trend            # id of the emitting component
    on: click              # click | brush | row_click | column_click | hover
    dimensions: [region]
    mode: toggle           # replace (default) | toggle | multi
    self: highlight        # keep (default) | highlight | filter
    reset_on: [region]     # optional params that clear the selection
  week_brush:
    from: trend
    on: brush
    dimensions: [week]
    mode: replace
```

Gestures: `click` activates a plot mark (or table cell); `row_click` targets
table rows/cells; `brush` drags a rectangle over a plot and selects the
intersecting marks (a numeric single dimension becomes a range predicate,
discrete dimensions become a tuple `IN`); `hover` highlights matching marks
across plots without changing model filters.

`mode` merges new tuples with the existing selection: `replace` swaps it,
`toggle` adds/removes the clicked row (an identical range toggles off), and
`multi` accumulates unique rows. `self` controls the source component: `keep`
leaves it unfiltered, `highlight` keeps all marks but dims those not selected,
and `filter` also filters the source. `reset_on` clears the selection when
one of the named parameters changes. Plot mark interaction requires a
single-layer, non-faceted plot with one mark per rendered row.

### `metrics`

Metrics for KPI cards. A metric names the `model` it aggregates over so the
renderer can build `SELECT <expr> FROM (<model SQL>)`.

```yaml
metrics:
  revenue:
    model: sales
    expr: "sum(revenue)"
    format: usd
    label: Revenue
  orders:
    model: sales
    expr: "count(distinct order_id)"
    format: int
  avg_sale:
    model: sales
    expr: "AVG(revenue)"
    format: "$,.2f"
    label: "Avg Sale"
```

Supported `format` values in the static renderer: `usd`/`currency`, `int`,
`percent`, or a d3/Python-style number pattern such as `$,.2f` (optional
prefix/symbol, optional `,` grouping, optional `.N` precision up to 6 digits,
and type `f`, `d` or `%`). For example `format: "$,.2f"` renders `1234.1666`
as `$1,234.17`, and `format: ",.1%"` renders `0.1234` as `12.3%`. Unknown
patterns are shown raw.

### `export`

Component export controls are enabled by default. Disable them or restrict
formats and the data row cap from frontmatter; individual components can opt
out with `export: false` (`#| export: false` on a ggsql chunk). See
[export.md](export.md) for the full behaviour.

```yaml
export: false          # disable all export controls

export:
  formats: [svg, pdf, png, csv, xlsx]   # optional allow-list
  max_rows: 100000                      # optional positive row cap
```

## Body: layout and components

Markdown headings build nested sections:

| Heading | Typical use |
| --- | --- |
| `# Title` | page |
| `## Row {height=16%}` | row |
| `### Column {width=64%}` | column |
| `## {.sidebar}` | sidebar |

Heading classes and attributes are preserved on `SectionNode` (`level`,
`title`, `classes`, `attrs`, `children`).

### Components

- **Card** — `::: {.card title="..."}`: titled container; its content is
  parsed like the body.
- **KPI** — `::: {.kpi metric="revenue" title="Revenue"}`, also `.valuebox`
  or `.metric`.
- **Input** — `::: {.input param="region"}`: control placeholder; the
  parameter is declared in frontmatter.
- **Plot** — ```` ```{ggsql} ```` block whose text contains `VISUALISE` or
  `VISUALIZE`. Leading `#| title: "..."`/`#| id: ...` options are extracted
  as attributes and removed from the code.
- **Table** — ```` ```{ggsql} ```` block whose text contains `TABULATE`.
- **Text** — paragraphs and loose blocks (plain text is stored for now).
- **Code** — other code blocks (`{r}`, `{python}`, ...); preserved for later
  phases.
- **Group** — any other `:::` div with classes/attributes; keeps its
  children.
- **Gauge** — `::: {.gauge metric="avg_sale" ...}`: radial gauge for one
  declared metric.
- **Funnel** — `::: {.funnel}`: ordered sequence of declared metrics with
  conversion percentages.
- **Pivot** — `::: {.pivot}`: aggregated cross-tab from a model.
- **Image** — `::: {.image src="..." alt="..."}`: image with optional static
  or SQL-driven active areas.
- **Button** — `::: {.button label="..."}`: native button with a declarative
  dashboard action.

### Gauge, funnel, pivot, image and button

Common attributes are written on the opening div (`id`, `title`, `label`,
`col`, `row`, `w`, `h`, and component-specific scalar attributes); structured
configuration lives in the YAML body of the div. Selection gesture names for
these components are documented under [selections](#selections): pivot and
image areas use `click`, `row_click` and the pivot column header gesture
`column_click`.

#### Gauge

A gauge shows one scalar metric from `metrics:` (same `label`/`format` as KPI
cards). `min` defaults to `0` and `max` to `100`; `target` is optional; the
optional `thresholds` list defines colour zones from low to high using the
semantic theme colours `ok`, `warning`, `danger`, `accent` and `neutral`.
Gauges are not selection sources in v1.

```qmd
::: {.gauge id="avg_sale_gauge" title="Avg Sale" metric="avg_sale" min=0 max=2000 target=1500 col=1 row=1 w=3 h=4}
thresholds:
  - {to: 800, color: warning}
  - {to: 2000, color: ok}
:::
```

#### Funnel

A funnel displays an ordered list of declared metrics as steps. Stages are
drawn in the declared order (never re-sorted by value), with the formatted
value, percentage relative to the first stage and conversion relative to the
previous stage; the default orientation is horizontal. Each stage may set
`label` and an optional selection `value` (default: the metric name). The
optional `selection_dimension` makes stages clickable when a frontmatter
selection declares `from: <funnel id>`, `on: click` and
`dimensions: [<selection_dimension>]`.

```qmd
::: {.funnel id="sales_funnel" title="Sales funnel" col=4 row=1 w=4 h=5 selection_dimension="stage"}
stages:
  - {metric: visits, label: Visits, value: visit}
  - {metric: signups, label: Signups, value: signup}
  - {metric: purchases, label: Purchases, value: purchase}
:::
```

#### Pivot

A pivot aggregates a frontmatter `model:` by one or more `rows` and one column
dimension into a matrix. Each `values` entry aggregates a `column` with `sum`,
`avg`, `count`, `min`, `max` or `concat` and accepts `label` and `format`
(named presets or number patterns such as `$,.2f`). `concat` accepts
`separator` (default `", "`), `distinct` (default `false`) and `order`
(`asc` default, `desc`, `none`), ignores `NULL`, and truncates cells to about
200 characters with `…`. `count` with `column: "*"` counts rows; a concrete
column counts non-null values.

`totals` is `none` (default), `rows`, `columns` or `both` (including the grand
total); `subtotals: true` is valid only with at least two row dimensions.
`page_size` defaults to 50. Missing combinations render `0` for `sum`/`count`
and `—` otherwise. Totals are computed with additional aggregate queries, not
by averaging cells. Clients can sort and paginate the matrix; this is not an
OLAP field drag-and-drop builder in v1.

```qmd
::: {.pivot id="revenue_pivot" title="Revenue matrix" col=1 row=1 w=8 h=6}
model: sales
rows: [region]
columns: [category]
values:
  - {column: revenue, agg: sum, label: Revenue, format: "$,.2f"}
  - {column: category, agg: concat, label: Categories, separator: ", ", distinct: true, order: asc}
totals: both
subtotals: false
page_size: 50
:::
```

Pivot selections use `click` (body cell: row + column dimension values),
`row_click` (row header: row dimensions) and `column_click` (column header:
column dimensions). `dimensions` must be a non-empty subset of the dimensions
available to that gesture; totals/subtotals and null cells are not clickable.

#### Image

An image needs `src` (local path relative to the QMD or an `http(s)://` URL)
and a non-empty `alt`; optional `title`, `caption` and `fit` (`contain`
default or `cover`). `data:`, `file:` and `javascript:` sources are rejected.
Local images are embedded as data URIs in standalone/export/Shiny output
(warning above 5 MB per image or 20 MB total). Active areas come from either a
static `areas` list or an `areas_model` query (mutually exclusive). Coordinates
are percentages 0–100 of the visible image box. Shapes are `rect`
(`x,y,w,h`), `circle` (`cx,cy,r`) and `poly` (`points: [[x,y], ...]`); areas
have a required `label` (tooltip and accessible name) and either a `selection`
with `values` or an `action` mapping, never both. Areas are focusable buttons
with hover/focus styling; selecting an area highlights matching areas and dims
the rest under `self: highlight`/`filter`.

```qmd
::: {.image id="map_static" src="assets/map.png" alt="Map" title="Select a group" fit="contain" col=1 row=1 w=6 h=4}
areas:
  - shape: rect
    x: 10
    y: 20
    w: 6
    h: 8
    label: "Group A"
    selection: group_pick
    values: {group: [A1, A2]}
  - shape: circle
    cx: 40
    cy: 30
    r: 4
    label: "Reset"
    action: {type: reset_selections}
:::
```

With `areas_model`, the referenced model returns one row per area: optional
`label`, geometry columns for `area_shape` (`rect`: `x,y,w,h`; `circle`:
`cx,cy,r`) and one column per dimension of the single selection declared with
`from: <image id>` (values supplied by the row; null dimension rows are skipped
with a warning). `poly` is not supported from SQL in v1. The areas model may
depend on parameters and selections from other components but not on a
selection emitted by the same image; at most 500 areas are rendered; query
failure shows an error placeholder with diagnostics.

```qmd
::: {.image id="map_sql" src="assets/map.png" alt="Map" title="Select a region" areas_model="map_areas" area_shape="circle" col=7 row=1 w=6 h=4}
:::
```

#### Button and actions

A button is a native `<button>` with a required `label`, optional `style`
(`secondary` default, `primary`, `danger`) and one declarative action mapping.
The same action mapping can be used by a static image area. No arbitrary
JavaScript, HTML, HTTP requests or forms are allowed.

```qmd
::: {.button id="toggle_group" label="Toggle group A" style="secondary" col=1 row=5 w=3 h=1}
action: {type: set_param, name: group, value: A, mode: toggle}
:::
```

Actions:

- `reset_selections` — clears all selections.
- `reset_params` — restores every parameter to its default.
- `set_param` — `name`, `value` (scalar or list for `multi_select`) and optional
  `mode` (`replace` default; `add`, `remove`, `toggle` are valid only for
  `multi_select`). An empty `multi_select` keeps the existing `[] -> (NULL)`
  template semantics.
- `switch_tab` — `tab` must name an existing explicit tab.
- `open_url` — `url` must be `https://`, `http://` or `mailto:` and opens with
  `noopener noreferrer`.

### Grid and tabs

Dashboards can use a 12-column grid with tabs. Without any `col`/`row`/`w`/`h`
placement attribute the dashboard keeps the legacy flow layout above. As soon
as a chart has a placement attribute, the dashboard switches to **grid mode**:
all charts must be placed on the grid, either at the top level (one implicit
grid) or inside `.tab` containers of a single `.tabs` div.

```qmd
::: {.sidebar}
::: {.input param="region"}
:::
:::

::: {.tabs}
::: {.tab id="overview" title="Overview"}
::: {.kpi metric="revenue" title="Revenue" col=1 row=1 w=2 h=2}
:::
::: {.card title="Notes" col=3 row=1 w=6 h=2}
Markdown **notes** live in a card.
:::
```{ggsql}
#| id: trend
#| title: "Weekly revenue"
#| col: 1
#| row: 3
#| w: 6
#| h: 6
SELECT week, revenue FROM {{models.sales}}
VISUALISE week AS x, revenue AS y DRAW bar
```
:::
::: {.tab id="detail" title="Detail"}
```{ggsql}
#| id: detail
#| col: 1
#| row: 1
#| w: 12
#| h: 6
SELECT region, revenue FROM {{models.sales}} TABULATE region, revenue
```
:::
:::
```

- Placement attributes are 1-based: `col` 1–12, `row` ≥ 1, `w` ≥ 1 and
  `h` ≥ 1, with `col + w - 1 <= 12`. They can be set on `.card`, `.kpi` and
  ggsql chunks (`#| col: 1`, `#| row: 1`, `#| w: 6`, `#| h: 6`). A partially
  specified or out-of-range placement is an error, and placed items may not
  overlap.
- Each tab owns its own grid. Every `.tab` needs a unique `id` and may set a
  `title` (defaults to the id). A tabbed grid dashboard cannot mix content
  outside `.tabs`; an un-tabbed grid dashboard has one implicit grid. `.tabs`
  and `.tab` require grid mode, so a flow dashboard using them is an error.
- Grid geometry: 12 columns, 48px row unit, 16px gap, vertical page scroll.
  Empty cells are allowed. Charts are placed freely; moving/resizing charts in
  the studio pushes overlapped charts down instead of swapping them.
- Minimum and default sizes (columns × rows):

  | Component | Minimum | Default |
  | --- | --- | --- |
  | KPI | 2×2 | 2×2 |
  | Markdown `.card` | 3×2 | 6×2 |
  | Table | 4×4 | 6×6 |
  | Plot | 4×4 | 6×6 |
  | Gauge | 2×3 | 3×4 |
  | Funnel | 3×3 | 4×5 |
  | Pivot | 4×4 | 8×6 |
  | Image | 2×2 | 6×4 |
  | Button | 2×1 | 2×1 |

  Below the minimum size a chart keeps its minimum content size and scrolls
  internally; at or above it the chart fills the assigned cells.
- Inputs belong in the top-level `.sidebar` (a heading section or `:::`
  group) and are never grid items. Their order follows declaration order.
- On viewports narrower than 900px the grid collapses to a single full-width
  column in `(row, col)` reading order, keeping row heights with the minimum
  enforced, and the sidebar becomes a collapsible panel above the grid.
- In published dashboards (static HTML, `dash-serve`, Shiny and WASM) the
  sidebar is a left collapsible drawer, expanded on desktop and collapsed on
  narrow screens; its collapse state is stored per browser and a reload always
  starts on the first tab. Only inputs transitively referenced by charts,
  models or metrics on the active tab are shown (inputs read through
  selections and `reset_on` included). Inputs with no consumer on the active
  tab stay hidden with their values preserved, and a tab with no referenced
  inputs hides the sidebar entirely.

## SQL templates

`models.sql`, `dimensions.from`, `metrics.expr`, `params.from` and `{ggsql}`
queries may use references:

```text
{{params.region}}      -> escaped SQL literal (e.g. 'O''Hare')
{{dimensions.week}}    -> dimension SQL expression
{{models.sales}}       -> (SELECT ...) AS "sales"
{{metrics.revenue}}    -> metric expression
```

`dash-semantics` scans and validates references (unknown, malformed, or
selections used directly in SQL are errors) and detects cycles between
models. Template rendering lives in `SqlContext` (`dash-semantics`).
`dash-schema` additionally probes the connected database reader (zero-row
queries) to validate model SQL, dimensions against filtered models, metrics,
parameter queries and component SQL before rendering.

## Example

```qmd
---
title: "Retail · Unity Catalog"
sources:
  uc:
    ggsql_uri: "databricks://token:$DATABRICKS_TOKEN@host/sql/1.0/warehouses/abc?catalog=main&schema=retail"
dimensions:
  week: { from: "date_trunc('WEEK', order_date)" }
  region: { from: "region" }
  category: { from: "category" }
params:
  period: { type: date_range, default: last 90d }
  region:
    type: select
    from: "SELECT DISTINCT region FROM main.retail.fct_orders ORDER BY 1"
    default: all
selections:
  region_pick:
    from: trend
    on: click
    dimensions: [region]
    mode: toggle
    self: keep
models:
  orders:
    sql: |
      SELECT * FROM main.retail.fct_orders
    filter_by: [region_pick]
  sales:
    sql: |
      SELECT CAST(DATE_TRUNC('WEEK', order_date) AS DATE) AS week_start,
             region, category, SUM(revenue) AS revenue
      FROM main.retail.fct_orders
      GROUP BY 1, 2, 3
    filter_by: [region_pick]
metrics:
  revenue: { model: sales, expr: "sum(revenue)", format: usd, label: Revenue }
  orders:  { model: sales, expr: "count(distinct order_id)", format: int, label: Orders }
---

# Overview

## {.sidebar}

::: {.input param="period"}
:::

::: {.input param="region"}
:::

## Row {height=16%}

::: {.kpi metric="revenue" title="Revenue"}
:::

::: {.kpi metric="orders" title="Orders"}
:::

## Row {height=46%}

### Column {width=64%}

```{ggsql}
#| id: trend
#| title: "Weekly revenue by region"
SELECT week_start, region, revenue FROM sales
VISUALISE week_start AS x, revenue AS y, region AS color
DRAW line
TITLE
  x => 'Week',
  y => 'Revenue (USD)'
```

### Column {width=36%}

```{ggsql}
#| title: "Revenue by category"
SELECT category, SUM(revenue) AS revenue FROM sales GROUP BY category
VISUALISE category AS x, revenue AS y
DRAW bar
```

## Row {height=38%}

::: {.card title="Detail by region and category"}
```{ggsql}
SELECT region, category, SUM(revenue) AS revenue, COUNT(DISTINCT order_id) AS orders
FROM main.retail.fct_orders
GROUP BY region, category
TABULATE region, category, revenue, orders
TITLE
  region   => 'Region',
  category => 'Category',
  revenue  => 'Revenue (USD)',
  orders   => 'Orders'
FORMAT revenue LABEL * => '{:num %.0f}'
SUMMARISE GRAND sum OF revenue, orders
  SETTING rowlabel => 'Total'
```
:::
```

## Not implemented yet (design)

- Reactive graph evaluation, non-scalar parameter support (arrays for
  `multi_select`/`date_range`) and real bindings instead of inline literals.
- Layout rules (`Row`, `Column`, `sidebar`) and rendering.
- Model execution, planner and reactive runtime.

See [architecture.md](architecture.md) and [reactive.md](reactive.md).

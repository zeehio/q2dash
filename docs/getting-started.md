# Getting started: designing a dashboard from a database

This guide is for an analyst who has access to a database and wants to build a
dashboard with `q2-dash`. It explains the concepts, how to split a larger
dashboard across files, and a step-by-step workflow from tables to a rendered
dashboard.

For the complete clause/syntax reference see [language.md](language.md); for
the internal design see [architecture.md](architecture.md) and
[reactive.md](reactive.md).

> **Current database status.** The language, templates and planner are
> database-agnostic and use ggsql connection URIs. The bundled Rust executor,
> Shiny worker and examples currently build with the **SQLite** reader, so the
> runnable example uses an in-memory SQLite table. The same models can be
> written against Unity Catalog three-part names (`main.retail.fct_orders`);
> wiring the Databricks ADBC/ODBC reader into the executor is tracked in the
> [roadmap](roadmap.md).

## Mental model

A dashboard is a small data pipeline with a UI:

```text
source (connection)
   └─ models (SQL at a chosen grain, optional selection filters)
        ├─ dimensions (semantic names → SQL expressions)
        ├─ metrics (aggregates over a model → KPI cards)
        └─ components (plots / tables / KPIs / inputs) → layout
params & selections = interaction state that changes what models/components show
```

The compiler validates the declarations, infers a reactive dependency graph,
plans where queries run (warehouse, session cache or browser extract) and
renders the result as static HTML, a hybrid WASM page, a server-backed page or
a Shiny app.

## Core concepts

### Source

A named connection. `reader` is a ggsql connection string:

```yaml
local:
  reader: "sqlite://:memory:"
# Databricks Unity Catalog shape (once the reader is wired):
# uc:
#   reader: "databricks://token:${DATABRICKS_TOKEN}@${DATABRICKS_HOST}/sql/1.0/warehouses/<id>?catalog=main&schema=retail"
```

Never put secrets directly in a file; use environment variables or your
platform's credential manager.

### Model

A named SQL query. It is the unit of caching, planning and filtering. Give it a
clear **grain** (one row per order, per week/region, ...) and reference it from
components with `{{models.sales}}`:

```sql
SELECT week, region, category, revenue, order_id
FROM fct_orders
WHERE ({{params.region}} = 'all' OR region = {{params.region}})
```

Model metadata lives next to the SQL or inline:

```yaml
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
```

- `filter_by` lists selections applied to the model as `WHERE` predicates
  (AND-ed).
- `execution` is a hint for the planner (see below).

### Dimension

A **semantic name** mapped to a SQL expression. Selections and cross-filtering
refer to dimensions, not raw column names, so the same dimension can be
resolved across models:

```yaml
dimensions:
  week:
    from: "date_trunc('WEEK', order_date)"   # or simply "week" on a prepared model
  region:
    from: "region"
  category:
    from: "category"
```

Every selection dimension must be declared here; the compiler rejects unknown
dimensions.

### Metric

A named aggregate displayed as a KPI card. It must name the `model` it
aggregates over, the SQL aggregate expression, an optional `format`
(`usd`/`currency`, `int`, `percent` or raw) and an optional `label`:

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
    label: Orders
```

A metric runs as `SELECT <expr> FROM (<model SQL>)`. **Mind the grain:** if the
model is already aggregated by week/region, `sum(revenue)` sums those groups;
use a base-grain model (or a model whose rows match the metric definition) when
you need exact order/customer aggregates.

### Param

A declared input control (not a one-off widget). Types: `select`,
`multi_select`, `date_range`, `slider`, `search`, `toggle`, `text`.

```yaml
params:
  region:
    type: select
    label: Region
    from: "SELECT 'all' AS region UNION SELECT DISTINCT region FROM fct_orders ORDER BY 1"
    default: all
```

- Use `choices` for static options or `from` for a SQL query that returns
  option values in its first column.
- Reference a parameter in SQL with `{{params.region}}`. Scalars render as
  escaped literals; arrays (`multi_select`, `date_range`) render as SQL tuples,
  e.g. `WHERE region IN {{params.regions}}` → `('North', 'South')` (empty →
  `(NULL)`).
- A parameter change can change the **data scope**. The planner sends parameter
  changes to the warehouse and refreshes cache/extracts. In snapshot WASM mode
  parameters are disabled; in hybrid/server mode they round-trip to the server.

### Selection

A typed interaction state emitted by a component and consumed by models as a
cross-filter:

```yaml
selections:
  region_pick:
    from: trend            # component id that emits it
    on: click              # click | brush | row_click | hover
    dimensions: [region]
    mode: toggle           # replace | toggle | multi
    self: keep             # keep | highlight | filter
```

Consume it from a model with `filter_by: [region_pick]`. Semantics:

- Multiple selections combine with AND; multi-valued selections become `IN`.
- A range/brush selection becomes `BETWEEN`/`>=`/`<=`.
- The source component ignores its own selection with `self: keep` (default),
  so it keeps showing context; `self: filter` also filters the source.
- Every dimension must exist in `dimensions`; the compiler checks this.
- In the current UI, clicking a table cell whose column matches a selection
  dimension emits a tuple selection; richer plot-click/brush gestures are on
  the roadmap.

### Components and layout

The QMD body is the layout and the component-local queries:

- `# Page`, `## Row {height=...}`, `### Column {width=...}`, `## {.sidebar}`
- `::: {.input param="region"}` — place a parameter control
- `::: {.kpi metric="revenue" title="Revenue"}` — KPI card
- `::: {.card title="..."}` — titled container for components/text
- ```` ```{ggsql} ```` blocks — `VISUALISE ... DRAW ...` for plots,
  `TABULATE ...` for tables; `#| id:` and `#| title:` are chunk options
- Markdown paragraphs/cards for narrative

### Templates

Inside model SQL, dimension expressions, metric expressions, parameter choice
queries and `{ggsql}` queries:

```text
{{params.region}}      -> escaped SQL literal ('North')
{{params.regions}}     -> tuple (('North', 'South'))
{{dimensions.week}}    -> dimension SQL expression
{{models.sales}}       -> (SELECT ...) AS "sales"
{{metrics.revenue}}    -> metric expression
```

`dash-semantics` validates references, catches cycles between models and
rejects selections used directly in SQL templates (use `filter_by`).

### Execution policy and planner

`execution` tells `dash-plan` how a model should be served:

- `initial`: `warehouse` (default), `cache` or `browser`.
- `interactions`: `auto` (default), `warehouse`, `cache`, `browser`.
- `materialize`: e.g. `session_cache`.
- `ttl`: e.g. `15m`.
- `extract`: `max_rows`, `max_bytes`, `allow_browser`, `columns`.

Rules: parameter changes always go to the warehouse; selection/view changes
prefer browser extract → fresh session cache → warehouse escalation. The
executor materializes base models in a session SQLite cache and publishes
projected extracts only when their actual size fits the budget. The HTML
renderer embeds the plan and extracts (`RenderOptions { debug_plan: true }`
shows a plan panel).

## Multi-file structure for larger dashboards

Keep the `.qmd` as a thin manifest + layout and move reusable declarations to
shared files:

```text
examples/
  shared/
    sources.yml
    semantic.yml
    models/
      sales.sql
      sales.model.yml
  retail_multi/
    dashboard.qmd
    params.yml
    selections.yml
```

In `dashboard.qmd`:

```yaml
---
title: "Retail (multi-file)"
sources: ../shared/sources.yml
semantic: ../shared/semantic.yml
models: ../shared/models/
params: params.yml
selections: selections.yml
---
```

How the loader resolves paths (relative to the QMD file):

- `sources`, `params`, `selections`, `dimensions`, `metrics`: a YAML file
  containing that mapping.
- `semantic`: a YAML file with `dimensions` and/or `metrics` (also accepts
  `sources`, `params`, `selections`, `models`).
- `models`: either a **directory** containing `<name>.sql` plus optional
  `<name>.model.yml` sidecars (`filter_by`, `execution`), or a YAML file
  mapping model names to a SQL file path or an inline model mapping.
- Inline declarations still work; use them for small page-local additions and
  shared files for reusable definitions.

This keeps SQL in `.sql` files (syntax highlighting, review, reuse), the
semantic layer in one place, and each page focused on layout and local
queries. See [../examples/retail_multi/dashboard.qmd](../examples/retail_multi/dashboard.qmd)
for the complete runnable example.

## Step-by-step: from database tables to a dashboard

1. **List the questions and KPIs.** Example: “What is revenue and order count,
   and how does weekly revenue evolve by region/category?” Decide the metrics
   and dimensions first.
2. **Inspect the tables.** In Unity Catalog use `catalog.schema.table`
   (`main.retail.fct_orders`). Check column names, date types and the grain.
3. **Write a base model** at the grain you need in
   `shared/models/sales.sql`. Keep filtering to a minimum; prefer exposing
   dimensions and using parameters/selections.
4. **Describe its metadata** in `sales.model.yml` (`filter_by`, `execution`).
   Add `materialize: session_cache` and `extract` limits if selections should
   run locally.
5. **Define dimensions and metrics** in `shared/semantic.yml`. Dimensions are
   the names selections can filter on; metrics are the KPI aggregates.
6. **Declare page params and selections** in `params.yml` / `selections.yml`
   (or inline if only used on this page).
7. **Lay out components** in `dashboard.qmd`: sidebar inputs, KPI cards, plot
   and table cards. Query models with `{{models.sales}}` inside `{ggsql}`
   blocks; use `VISUALISE` for plots and `TABULATE` for tables.
8. **Validate and render.** Run the Rust tests/example (below); the compiler
   reports unknown references, missing dimensions, bad parameters and cycles.
9. **Choose a target.** Static HTML for reports, hybrid/server for live
   parameter refresh, WASM for local selection filtering, Shiny for native
   Shiny sessions/deployment.

### SQL sketch for Unity Catalog

```sql
-- shared/models/sales.sql
SELECT
  CAST(DATE_TRUNC('WEEK', order_date) AS DATE) AS week,
  region,
  category,
  revenue,
  order_id
FROM main.retail.fct_orders
WHERE ({{params.region}} = 'all' OR region = {{params.region}})
```

```yaml
# shared/semantic.yml
dimensions:
  week: { from: "week" }
  region: { from: "region" }
  category: { from: "category" }
metrics:
  revenue: { model: sales, expr: "sum(revenue)", format: usd, label: Revenue }
  orders:  { model: sales, expr: "count(distinct order_id)", format: int, label: Orders }
```

```yaml
# params.yml
region:
  type: select
  label: Region
  from: "SELECT 'all' AS region UNION SELECT DISTINCT region FROM main.retail.fct_orders ORDER BY 1"
  default: all
```

The checked-in example uses `fct_orders` in SQLite so it runs without a
database; with a Databricks reader wired, use the three-part names and the
`databricks://` source URI shown above.

## Running the example

```sh
# all Rust tests
cargo test --workspace

# render the multi-file example to HTML (uses the SQLite sample seeded by the example)
cargo run -p dash-render --example render_retail -- \
  examples/retail_multi/dashboard.qmd examples/retail_multi/dashboard.html

# server-backed interactive version (parameter + table-cell selection)
cargo run -p dash-serve --example serve_retail -- 127.0.0.1:8080

# hybrid WASM version (needs browser assets: see README)
cargo run -p dash-serve --example serve_retail -- 127.0.0.1:8080 --wasm

# real Shiny for R app
cargo build -p dash-shiny --bin dash-shiny-worker
cargo run -p dash-shiny --example generate_retail
Rscript -e 'shiny::runApp("target/shiny-retail", port = 8080, launch.browser = FALSE)'
```

## Troubleshooting checklist

- **Unknown model/dimension/param** — check the spelling and that the shared
  file is referenced with the right relative path; `dash-semantics` reports
  the exact path.
- **Selection does not filter a table** — make sure the target model lists the
  selection in `filter_by`, and that the selection dimension is declared in
  `dimensions`.
- **Parameter has no options** — provide `choices` or a `from` SQL query whose
  first column contains the values. (Remember YAML strings containing SQL
  quotes; the adapter preserves them.)
- **Metric shows an unexpected total** — check the model grain; metrics
  aggregate over the model result, not directly over the database table.
- **Extract is not used** — ensure `extract.allow_browser: true`, both or one
  budget limit is set, and the measured result fits `max_rows`/`max_bytes`.
- **Shiny/worker cannot connect** — the worker currently supports only
  `sqlite://`; use a file-backed SQLite database for a persistent demo until
  the Databricks reader lands.

## Current limitations

- Databricks ADBC/ODBC reader is not yet wired into the Rust executor/worker;
  SQLite is the runnable backend.
- Selection gestures currently implemented: table-cell click tuple selections;
  plot mark clicks and brush ranges are planned.
- Parameter controls are disabled in snapshot WASM mode; use server/hybrid
  mode for scope-changing parameters.
- Shiny target currently emits Shiny for R using a worker subprocess per
  session; direct extendr/PyO3 bindings and Shiny for Python are future work.
- Layout uses a prototype CSS renderer rather than q2's HTML dashboard
  renderer.

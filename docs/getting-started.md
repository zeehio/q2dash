# Getting started: designing a dashboard from a database

This guide is for an analyst who has access to a database and wants to build a
dashboard with `q2dash`. It explains the concepts, how to split a larger
dashboard across files, and a step-by-step workflow from tables to a rendered
dashboard.

For the complete clause/syntax reference see [language.md](language.md); for
the internal design see [architecture.md](architecture.md) and
[reactive.md](reactive.md).

> **Database status.** The Rust executor/shiny worker open readers through
> ggsql's `reader_from_uri`, with ggsql's `sqlite`, `adbc` and `odbc` reader
> features compiled in: SQLite, DuckDB (opt-in feature), Databricks,
> PostgreSQL, MySQL, Snowflake, BigQuery, SQL Server, ClickHouse and the rest
> of ggsql's supported schemes all go through the same source URI. External
> ADBC/ODBC driver libraries still need to be installed (`dbc install
> databricks`, an ODBC driver, ...). The checked-in runnable example uses
> SQLite because CI has no external database; live warehouse integration is
> not covered by tests here yet. DuckDB and Parquet readers are optional cargo
> features (`--features duckdb` / `--features parquet`).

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

A named connection. `ggsql_uri` is a ggsql connection string:

```yaml
local:
  ggsql_uri: "sqlite://:memory:"
uc:
  ggsql_uri: "databricks://token:${DATABRICKS_TOKEN}@${DATABRICKS_HOST}/sql/1.0/warehouses/<id>?catalog=main&schema=retail"
# or postgres://user:${PGPASSWORD}@host:5432/db, snowflake://..., odbc://DSN=..., ...
```

`UriReader` expands `${VAR}` placeholders from the environment before handing
the URI to ggsql (`open_dashboard_reader`). Never put secrets directly in a
file; use environment variables or your platform's credential manager. You can
also use ggsql's composite cache form (`duckdb+databricks://...` or
`sqlite+odbc://...`) and option `reader=odbc` / `cache=off` in the URI.

Install the driver for your backend (ADBC drivers via `dbc install <name>`, or
the vendor's ODBC driver); ADBC is tried first and ggsql falls back to ODBC
when available.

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
  option values in its first column. For large dictionaries (tens of thousands
  of gene names, TODO items, ...), use `type: search_select` with
  `{{search.q}}` / `{{search.limit}}` in `from` and a `LIMIT`: the browser
  queries `/api/choices` while typing (debounced, stale requests aborted)
  instead of rendering every option in the page.
- Reference a parameter in SQL with `{{params.region}}`. Scalars render as
  typed, safely escaped literals for the active backend dialect (numbers,
  booleans, `NULL`, strings; quotes and backslashes escaped according to the
  backend's rules; strings containing NUL bytes are rejected); arrays
  (`multi_select`, `date_range`) render as SQL tuples, e.g.
  `WHERE region IN {{params.regions}}` → `('North', 'South')` (empty →
  `(NULL)`). Literal escaping and identifier quoting are delegated to the
  active ggsql reader's `SqlDialect` (`dash_exec::dialect_for_reader`), so
  `q2dash` follows ggsql's dialect support (including `dialect=` overrides)
  without keeping its own backend rules.
- Parameter values are rendered as escaped literals inline because ggsql's
  reader API currently takes a single SQL string; if/when ggsql exposes
  bound query parameters, the template renderer can switch to driver-side
  binding without changing dashboard syntax.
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
    self: highlight        # keep | highlight | filter
    reset_on: [region]     # optional params that clear the selection
```

Consume it from a model with `filter_by: [region_pick]`. Semantics:

- Multiple selections combine with AND; multi-valued selections become `IN`.
- A range/brush selection becomes `BETWEEN`/`>=`/`<=`.
- `mode`: `replace` (default), `toggle` (click again to remove) or `multi`
  (accumulate unique rows).
- `self: keep` (default) leaves the source unfiltered; `self: highlight`
  keeps all marks but dims unselected ones; `self: filter` also filters the
  source.
- `reset_on: [region]` clears the selection when that parameter changes.
- Every dimension must exist in `dimensions`; the compiler checks this.
- Interactions: click a plot mark, drag across a plot (`on: brush`), click a
  table cell, or hover marks (`on: hover`, highlight only). Active selections
  appear as removable chips with a clear-all button; marks are keyboard
  focusable (Enter/Space). Plot mark interactions apply to single-layer,
  non-faceted plots with one mark per rendered row.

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
8. **Validate and render.** `dash-semantics` checks references, cycles and
   declarations; `dash-schema` probes the actual reader (zero-row queries) to
   validate model SQL/tables/columns, selection dimension expressions against
   filtered models, metric expressions, parameter choice queries and component
   ggsql/SQL. `render_qmd` runs both (`validate_all`), and `dash-serve`/Shiny
   refuse to start an invalid dashboard.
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
database; point `sources.yml` at your `databricks://` source (or PostgreSQL,
Snowflake, ...), install the ADBC/ODBC driver and use three-part Unity Catalog
names in the SQL models. Any reader scheme supported by ggsql works through
the same `UriReader`.

## Running the example

```sh
# all Rust tests
cargo test --workspace

# render the multi-file example to HTML (SQLite sample seeded by the example)
cargo run -p dash-render --example render_retail -- \
  examples/retail_multi/dashboard.qmd examples/retail_multi/dashboard.html

# render any QMD using the source URI in its frontmatter
cargo run -p dash-render --example render_qmd -- my_dashboard.qmd my_dashboard.html

# optional readers (DuckDB / Parquet) when needed
cargo run -p dash-render --features duckdb --example render_qmd -- my_dashboard.qmd out.html

# server-backed interactive version (params, plot clicks/brush/hover, table clicks)
cargo run -p dash-serve --example serve_retail -- 127.0.0.1:8080

# live preview: watches dashboard files and reloads the browser on change
cargo run -p dash-serve --example preview -- path/to/dashboard.qmd 127.0.0.1:8080 --init-sql seed.sql

# same preview + validate/render/snapshot/MCP from the q2dash binary
cargo run -p dash-mcp -- preview path/to/dashboard.qmd 127.0.0.1:8080 --init-sql seed.sql
cargo run -p dash-mcp -- validate path/to/dashboard.qmd --init-sql seed.sql

# LSP server for editors (diagnostics + schema-aware completion)
cargo run -p dash-lsp -- --init-sql seed.sql

# hybrid WASM version (needs browser assets: see README)
cargo run -p dash-serve --example serve_retail -- 127.0.0.1:8080 --wasm

# real Shiny for R app (direct extendr binding, no worker subprocess)
cargo build -p dash-r
cargo run -p dash-shiny --example generate_retail
Rscript -e 'shiny::runApp("target/shiny-retail", port = 8080, launch.browser = FALSE)'

# Shiny for Python app (direct PyO3 binding)
cargo build -p dash-python
cargo run -p dash-shiny --example generate_retail_python
python3 -m shiny run target/shiny-retail-py/app.py
```

## Troubleshooting checklist

- **Schema-aware validation fails** — `dash-schema` reports codes such as
  `model_schema_error` (table/column/SQL error in a model),
  `metric_schema_error` (bad metric expression), `param_choices_schema_error`
  (bad parameter `from` query), `selection_dimension_schema_error` (dimension
  expression not valid against a model it filters) and
  `component_ggsql_error`/`component_sql_schema_error` (bad plot/table query).
  Fix the named path; the message includes the database error.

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
- **Database connection fails** — install the backend's ADBC driver
  (`dbc install databricks`) or ODBC driver, check `${VAR}` environment
  placeholders are set, and try `reader=odbc` or `cache=off` in the URI. The
  worker/renderer use the same ggsql `reader_from_uri` path; DuckDB/Parquet
  need the optional `--features duckdb` / `--features parquet` build.

## Current limitations

- External databases are supported through ggsql's generic URI reader, but
  live warehouse paths (Databricks/Postgres/Snowflake/...) are not yet covered
  by integration tests in this repo, and per-viewer credentials/RLS in Shiny
  still need hardening.
- Selection gestures implemented: plot-mark click, brush (range/tuples), hover
  highlight, table-cell click, toggle/multi modes, highlight styling, chips and
  keyboard activation. Faceted/multi-layer plots and isolated line marks are
  not yet mark-annotated.
- `dash-serve` gives each browser a cookie-scoped session, so users do not
  share parameters/selections/cache; sessions run concurrently over one
  reader connection.
- Query cancellation is cooperative between executor steps: ggsql's reader
  API cannot interrupt an in-flight SQL statement yet, so cancelling stops
  remaining model refreshes and discards stale work rather than killing the
  driver query.
- Shiny for R/Python render `search_select` as a server-loaded selectize
  combobox: search requests call the native `dash_choices` binding with
  debounce and stale-nonce rejection, returning only `limit` matching rows.
- The legacy `dash-shiny-worker` JSON-lines binary is still built for
  protocol tests, but generated apps use direct extendr/PyO3 bindings.
- Parameter controls are disabled in snapshot WASM mode; use server/hybrid
  mode for scope-changing parameters.
- Shiny targets use direct extendr (R) and PyO3 (Python) bindings with
  per-session handles; per-viewer credentials can be supplied through
  `session$userData$dash_credentials` (R) / `session.user_data` (Python) or a
  Bearer token in R, with environment fallback. Live warehouse integration
  tests and RLS enforcement remain future work.
- Layout uses a lightweight bslib-compatible CSS layer (with `quarto-brand`
  `_brand.yml` tokens and bslib class names) rather than compiling q2's full
  SASS/HTML dashboard pipeline.

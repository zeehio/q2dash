# Architecture: components, dependencies and languages

## Principle

A dashboard compiler: **one declarative document → IR + state/query graph +
layout/component tree → targets** (static HTML, Shiny, Connect, Wasm). A single
Rust semantic core so server and browser execute the same rules.

```text
q2 (pampa, AST, LSP, render) ──► dash-q2-adapter ──► dash-ir
                                                       │
                             ┌─────────────────────────┼────────────────┐
                             ▼                         ▼                ▼
                      dash-semantics             dash-pred        dash-format
                             │                         │
                             └──────────► dash-graph ◄─┘
                                             │
                                             ▼
                                        dash-plan ──► dash-runtime ──► dash-render
                                                           │               │
                                          ggsql readers/writers           ├─ dash-static
                                          (ADBC/ODBC/DuckDB/SQLite)       ├─ dash-shiny
                                                                          └─ dash-wasm
```

## Components

### Already in the repository

- **`dash-ir` (Rust, no frontend dependencies).**
  Document model: `Frontmatter`, `Dashboard`, `LayoutNode`, `Component` and
  policies (`ExecutionPolicy`, `ExtractPolicy`, `Selection`). Depends only on
  `serde`/`serde_json`. It is the stable contract.

- **`dash-q2-adapter` (Rust).**
  Uses `pampa::wasm_entry_points::qmd_to_pandoc` and `quarto-pandoc-types`
  to parse QMD; converts metadata to literal JSON (without the Markdown
  escaping of `pampa::config_json`) and walks blocks, divs, headings and code
  blocks into `dash-ir`. It resolves multi-file declarations relative to the
  QMD (`sources`/`params`/`selections`/`dimensions`/`metrics` YAML files,
  `semantic` YAML, `models` directory with `.sql` + `.model.yml` sidecars or
  a models YAML file). It is the only layer that absorbs q2 AST changes.

- **`dash-pred` (Rust, MVP done).**
  Typed predicate IR (`=`, `IN`, tuple `IN`, `BETWEEN`, AND/OR, nulls),
  `Literal` rendered through a minimal `SqlDialect` trait (`quote_ident`,
  `sql_string_literal`, `sql_boolean_literal`; NUL rejection), and
  `Relation`/`SelectionValue` (tuples or range). The crate stays independent
  of ggsql so it compiles to WASM; `dash-exec::GgsqlDialect` implements the
  trait by delegating directly to ggsql's `SqlDialect`. Local evaluation with
  `arrow` remains pending.

- **`dash-semantics` (Rust, MVP done).**
  Static validation (unknown references, cycles between models, duplicate
  ids, selections without a source component, parameters without choices,
  etc.) and `{{params.x}}`/`{{dimensions.x}}`/`{{models.x}}`/`{{metrics.x}}`
  templates via `SqlContext::render` / `with_dialect` (so parameter literals
  and model aliases use the active ggsql dialect). Later it will validate
  against a real schema through a `SchemaProvider` trait.

- **`dash-graph` (Rust, done for the MVP).**
  Reactive dependency graph over params, dimensions, models, metrics,
  selections and components; deterministic topological order and cycle
  reporting. Selection filters are modeled as dependencies of the consumers
  of a filtered model, so a `self: keep`/`highlight` source can show
  unfiltered context without a cycle; `self: filter` does close the cycle.

- **`dash-runtime` (Rust, state layer done).**
  Parameter defaults, validation of selection values, `render_model_sql`,
  `render_metric_sql` and `render_component_query` (template expansion +
  `filter_by` predicates wrapped as filtered subqueries). Executor/cache
  integration with `dash-plan` is still pending.

- **`dash-render` (Rust, static HTML vertical slice done).**
  Executes model/component/metric SQL through a `ggsql::reader::Reader`,
  renders plots with `SvgWriter`, tables with `HtmlWriter`, formats KPI cards
  and composes the layout tree into a standalone HTML document. Currently
  tested against SQLite; interactive targets and q2's HTML renderer come
  later.

- **`dash-plan` (Rust, done).**
  Pure deterministic planner: parses `ExecutionPolicy` (`ttl`, `max_bytes`,
  extract limits), takes `ChangeKind` + per-model `ModelStats`/cache/extract
  signals, and returns an inspectable `DashboardPlan` (`Placement`,
  `query_warehouse`, `materialize_cache`, `publish_extract`, `escalated`,
  `extract_columns`, reason) with `explain()`.

- **`dash-exec` (Rust, done).**
  Executes the plan: runs base model SQL on the warehouse, stores results in
  an in-memory SQLite session cache, publishes browser extracts (projected
  columns, budget-checked), invalidates stale entries on parameter changes and
  routes component/metric queries through cache-table overrides
  (`Engine::Cache`) or the warehouse. `UriReader` / `open_dashboard_reader`
  wrap ggsql's `reader_from_uri` (SQLite + ADBC + ODBC enabled, optional
  `duckdb`/`parquet` features, `${ENV_VAR}` expansion), so any ggsql-supported
  database source works through the same path. The static renderer embeds
  extracts and plan JSON in the HTML.

- **`dash-serve` (Rust, minimal interactive server done).**
  Serves the rendered page with `RenderOptions { interactive: true }` and
  handles `POST /api/state` by applying events to the runtime, re-evaluating
  executor/cache/extracts and reloading the page. The client script enables
  parameter selects, plot-mark clicks/brush/hover, table-cell selection
  clicks, highlight styling, selection chips and clearing selections.

- **`dash-wasm` (Rust + JS client, browser DOM wiring done).**
  Raw WASM JSON ABI (`dash_alloc`/`dash_call`) around `dash-runtime` state and
  cache-table SQL generation, plus a JS `ClientDashboard`/`bindDashboardDom`
  that registers embedded extracts as CSV tables in `ggsql-wasm`, attaches
  DOM events to rendered components and re-renders plots/tables/KPIs locally.
  Verified in Node (ggsql-wasm) and jsdom (DOM binding); `dash-serve` serves
  the browser asset bundle under `/assets/` and combines it with interactive
  server mode as a hybrid: selections re-render locally while parameter
  changes post to `/api/state` for a warehouse refresh.

- **`dash-shiny` (Rust, Shiny for R target implemented).**
  `generate_shiny_app` writes a real Shiny app (app.R, dashboard JSON,
  optional init SQL, CSS/selection JS assets, copied `dash-shiny-worker`).
  Each Shiny session starts a Rust worker process; JSON-lines requests
  (`metadata`, `event`, `render`) drive runtime/planner/cache and return
  content fragments. Shiny owns sessions, native widgets and outputs.
  Verified via `shiny::testServer`; direct extendr/PyO3 bindings and Shiny
  for Python remain future options.

- **`dash-schema` (Rust, done).**
  Schema-aware validation against a live `ggsql::reader::Reader`: probes each
  rendered model SQL, selection dimension expression against the model it
  filters, metric query, parameter choice query and component SQL with
  zero-row derived tables (`WHERE 1 = 0`), plus ggsql syntax validation for
  component queries. Exposes `validate_with_schema` and `validate_all`
  (static `dash-semantics` + schema diagnostics). Used by `render_qmd` and
  `DashboardApp`/Shiny startup.

### Shiny direct bindings (done) and remaining work

- **`dash-bindings` + `dash-r` (extendr) + `dash-python` (PyO3).** Shared
  native session API over JSON/integer handles; generated Shiny for R and
  Shiny for Python apps load the native library directly (no worker
  subprocess), build layout-driven first-class component outputs and
  `selection_<name>` inputs, and pass per-viewer credential overrides for
  `${VAR}` URI placeholders. Remaining: live integration tests against
  external readers and per-viewer RLS enforcement.

- **`dash-static` (Rust).** Static HTML target using q2's renderer and the
  embedded Wasm runtime.

- **`dash-shiny` (Rust + R/Python generated apps).** Generates the Shiny
  apps; the graph and planner remain in native `dash-runtime`, exposed with
  extendr/PyO3.

- **`dash-wasm` (Rust → Wasm + minimal TS glue).** Exposes the runtime to the
  browser (init, input/selection events, SVG/HTML rendering).

- **`dash-cli` / q2 integration (Rust).** `q2 dash build/preview` or its own
  subcommand; `clap` + q2 crates.

## Languages

- **Rust**: the entire core (IR, semantics, predicates, graph, planner,
  runtime, rendering, CLI, Wasm, q2 adapter).
- **TypeScript**: only browser/DOM glue and the Wasm npm package.
- **R / Python**: generated templates and thin bindings for Shiny; no
  compiler logic.
- **CSS**: generated theme tokens.

## What we do not build

Database drivers (ggsql/ADBC/ODBC), Markdown parser/LSP/HTML renderer (q2),
plot renderer (hephaestus), base UI/theme system (q2/Bootstrap/bslib), or
authentication/deployment (Posit Connect).

## q2 integration

q2 is under active development (2.0 release expected January 2027). The
checkout is pinned to a specific commit (`~/src/q2`) and the adapter is kept
thin. We reuse its parser (`pampa`), AST, frontmatter, errors and, later, LSP
and HTML rendering; we do not assume stability of its internals outside the
adapter.

## Design decisions

- **One compiler, several targets**: IR and runtime are independent of
  Shiny, q2 and the browser.
- **No imperative code in the document**: SQL/ggsql is the expression
  language; the compiler infers dependencies and generates the glue.
- **Security**: bound parameters, never string interpolation; RLS and
  sensitive columns are applied at the source before materializing.
- **Document state vs session state**: definitions and defaults live in the
  `.qmd` (compatible with q2 collaborative editing); active
  filters/selections are ephemeral per user.


## First-class dashboard components

Besides plots, tables, KPIs, inputs, Markdown cards and code blocks, the IR
supports `GaugeCard`, `FunnelBlock`, `PivotBlock`, `ImageBlock` and
`ButtonBlock` (`Component::Gauge`, `Funnel`, `Pivot`, `Image`, `Button`).
They are parsed from fenced divs with YAML bodies, validated in
`dash-semantics`/`dash-schema`, rendered to SVG/HTML by `dash-render`, and
included in studio operations, LSP completions, MCP/standalone exports and the
Shiny targets. The WASM client mirrors gauge/funnel/pivot and button/area
actions from the same data attributes; selection gestures include
`column_click` for pivot column headers. Image local files are embedded as
data URIs with size limits and active areas can come from static YAML or an
`areas_model` query. See [language.md](language.md) and
[ADR 0010](adr/0010-first-class-components.md).

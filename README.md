# q2dash

Prototype of a **declarative dashboard language** built on top of
[Quarto 2](https://github.com/quarto-dev/q2) (QMD parser/AST/LSP) and, later,
[ggsql](https://github.com/posit-dev/ggsql) (plots, tables, database readers).

The idea: a `.qmd` declares sources, parameters, SQL models, metrics,
selections, components and layout; the compiler infers the reactive graph and
executes/compiles it to static HTML, Shiny or Wasm. No `reactive({})`, no
`renderUI()`, no `processx::run()`.

## Status

- `crates/dash-ir`: typed IR (frontmatter + layout + components). **Done.**
- `crates/dash-q2-adapter`: QMD → q2 AST (`pampa`) → `dash-ir`, including
  multi-file resolution (`sources`/`semantic`/`models`/`params`/`selections`
  as YAML files or a models directory with `.sql` + `.model.yml` sidecars).
  **MVP done.**
- `examples/retail_multi/` + `examples/shared/`: runnable multi-file example
  (thin QMD manifest/layout, shared sources/semantic layer/models, page params
  and selections).
- `crates/dash-pred`: typed predicate IR, selection relations and
  dialect-parameterized SQL rendering. It defines a small `SqlDialect` trait
  (`quote_ident`, `sql_string_literal`, `sql_boolean_literal`) with an ANSI
  fallback; all backend-specific SQL is produced by ggsql's `SqlDialect`
  through the `GgsqlDialect` adapter in `dash-exec`. Booleans/numbers/nulls/
  arrays and NUL-byte rejection live here. **Done.**
- `crates/dash-semantics`: static validation of references, cycles,
  components, parameters and selections; template engine for
  `{{params.x}}`/`{{dimensions.x}}`/`{{models.x}}`/`{{metrics.x}}` with SQL
  rendering and literal escaping. **Done for the MVP.**
- `crates/dash-graph`: reactive dependency graph (params, dimensions, models,
  metrics, selections, components), topological order and cycle detection;
  selection sources ignore their own filter unless `self: filter`. **Done.**
- `crates/dash-runtime`: runtime state (parameter defaults, selection values,
  model/component/metric SQL rendering with filters applied, cache-table
  overrides). **State layer done.**
- `crates/dash-render`: static HTML target: `VISUALISE` → SVG via ggsql,
  `TABULATE` → HTML, KPI cards with formatting, all parameter control types
  (`select`, `search_select`, `multi_select`, `date_range`, `slider`,
  `search`, `toggle`, `text`) with choices from the database (`search_select`
  queries `/api/choices` on demand for large dictionaries), layout CSS, embedded
  extracts/plan JSON and optional debug plan panel. **Done for the vertical
  slice.**
- `examples/retail.qmd`: end-to-end sample using an in-memory SQLite dataset;
  `cargo run -p dash-render --example render_retail` writes
  `examples/retail.html`.
- `examples/penguins.qmd` + `examples/penguins_init.sql`: self-contained
  Palmer Penguins showcase (5 KPI cards, scatter/bar/box/line plots and two
  tables) with the 344-row dataset embedded in SQLite seed SQL. Two declared
  toggle selections (`species_pick` from scatter clicks, `island_pick` from
  island bar clicks; click several points/bars to combine values) plus Sex and
  multi-year sidebar selectors cross-filter the KPIs, plots and tables; for server/WASM
  interactivity use `q2dash preview`/`q2dash render`, and for the
  self-contained offline HTML `examples/penguins_offline.mjs` injects the
  embedded rows and `examples/penguins_offline.js` (same two selections,
  client-side, no server or WASM needed), plus download buttons for the QMD,
  SQL seed and a source `.zip`.
- `crates/dash-plan`: deterministic warehouse/cache/browser planner: policy
  parsing (TTL, byte sizes), `ChangeKind`, size/availability signals, extract
  budgets, escalation rules, inspectable plans and `explain()`. **Done.**
- `Runtime` carries a SQL dialect handle (`dash_exec::dialect_for_reader`)
  that wraps the ggsql reader's own `SqlDialect`; every quote/escape is
  delegated to ggsql, so `q2dash` does not maintain backend-specific SQL
  rules. Parameter substitution is escaped-literal rendering; true
  driver-side bind parameters depend on ggsql exposing them.
- `crates/dash-exec`: executes the plan, materializes base models into an
  in-memory SQLite session cache, publishes browser extracts (projected and
  budget-checked), invalidates stale entries on parameter changes and routes
  component/metric queries to cache or warehouse. The cache enforces TTLs
  (millisecond-capable) and an LRU byte budget (`DASH_CACHE_MAX_BYTES`,
  default 256 MiB), `Executor::probe_model_stats` estimates model size with a
  `COUNT(*)` + zero-row schema probe before first load, and `CancelToken`
  stops evaluation between query steps. Includes `UriReader` /
  `open_dashboard_reader` built on ggsql's `reader_from_uri` (SQLite + ADBC +
  ODBC readers enabled; `${ENV_VAR}` placeholders expanded; optional
  `duckdb`/`parquet` crate features). **Done.**
- `crates/dash-serve`: minimal interactive HTTP runtime: serves the page with
  `RenderOptions { interactive: true }`, accepts `POST /api/state` events
  (`set_param`, `set_selection`, `set_selection_range`, `clear_selection`,
  `clear_selections`) plus `GET /api/choices` for `search_select` parameters,
  updates runtime/executor state and reloads; inputs are
  real controls and plot-mark clicks/brush/hover plus table cells trigger
  selection/cross-filter with highlight styling, chips and keyboard support.
  `DashboardApp` runs schema validation at startup (via `dash-schema`) and
  rejects invalid dashboards early. Each browser gets an independent
  cookie-scoped session (`dash_session`: own parameters, selections,
  cache/extracts and cancellation); connections run concurrently over a
  shared reader, and rapid events cancel superseded evaluations.
  `DASH_MAX_SESSIONS` caps active sessions. `PreviewServer` / `serve_preview`
  add a live-reload mode: a debounced `notify`/inotify watcher (with a polling
  fallback when inotify is unavailable) reloads the dashboard, streams
  `reload`/`diagnostics` events over `/api/events` (SSE), injects a browser
  client, keeps the last good render behind a diagnostic overlay on invalid
  edits, and carries parameters/selections across reloads when they still
  apply. **Server-backed interactivity done.**
- `crates/dash-schema`: schema-aware validation against the live reader:
  zero-row probes (`SELECT * FROM (<sql>) alias WHERE 1 = 0`) validate model
  SQL, selection dimension expressions against filtered models, metric
  expressions, parameter choice queries, and component ggsql/SQL queries
  (syntax via `ggsql::validate` + schema probe). **Done.**
- `crates/dash-mcp`: shared AI authoring core + `q2dash` CLI (`describe`,
  `validate`, `render`, `plan`, `sources`, `describe-table`, `snapshot`,
  `choices`, `preview`, `studio`, `skill`) and a local stdio **MCP server**
  (`q2dash mcp`: `initialize`, `ping`, `tools/list`, `tools/call`) exposing
  eight authoring tools. Data-plane tools report explicit
  `reachable`/`cached`/`unavailable` statuses: live database first, then
  `.q2dash/schema/<source>.json` schema snapshots (redacted URIs, no secrets)
  for offline metadata and best-effort validation; rendering/planning/
  `search_choices` require live data. `UriReader` now forwards catalog/table/
  column metadata calls to the underlying ggsql reader. See
  [docs/mcp.md](docs/mcp.md) and the bundled thin authoring Skill
  (`skills/q2dash-dashboard/SKILL.md`, `q2dash skill`). **MCP + CLI + Skill
  done.**
- `crates/dash-lsp`: standalone stdio **LSP server** (`q2dash-lsp`) for
  editors: push diagnostics with q2 source spans and catalog codes
  (`qmd_parse_error`, `frontmatter_error`, `model_schema_error`, ...) plus
  schema-aware completion for frontmatter keys/references, `{{...}}`
  templates, SQL tables/columns/aliases/model outputs and ggsql
  clauses/aesthetics/marks. Validation/completion share the live-first,
  schema-snapshot-fallback data plane with the MCP tools; typing is debounced
  and analysis runs on a background worker; `--init-sql` seeds in-memory
  SQLite demos. See [docs/lsp.md](docs/lsp.md). **LSP done.**
- `crates/dash-wasm`: client-side WASM runtime: raw JSON ABI over
  `dash_alloc`/`dash_call` exposing state, selections and SQL generation
  (cache-table overrides), plus a JS `ClientDashboard` and
  `bindDashboardDom` that pair it with `ggsql-wasm` to execute SQL against
  embedded extracts and re-render plots/tables/KPIs locally after selection
  clicks; `search_select` comboboxes debounce `/api/choices` requests and
  abort stale ones. **Client DOM wiring done; tested with ggsql-wasm in Node
  and jsdom; served from `dash-serve` assets.**
- **Hybrid mode** (`interactive: true` + `client_assets`): selection clicks
  re-render locally in WASM while parameter changes post to `/api/state` so
  the server refreshes warehouse scope/extracts and reloads.
- `crates/dash-bindings`: shared native session engine (JSON over integer
  handles) used by both language bindings: create/destroy, metadata + layout
  spec + first-class output list, per-component fragments, state events,
  `search_select` choices and state snapshots.
- `crates/dash-r` / `crates/dash-python`: **direct extendr and PyO3 bindings**
  (`libdash_r.so` loaded as `dash_r_extendr.so`, `dash_python.so`) — no
  worker subprocess or pipe protocol. `crates/dash-shiny` generates:
  - **Shiny for R** (`app.R`, `dashboard.json`, `init.sql`, `www/*`,
    `dash_r_extendr.so`): native Shiny parameter controls, layout built from
    the dashboard structure with a first-class `uiOutput("out_<component>")`
    per plot/table/KPI, a `selection_<name>` Shiny input per declared
    selection (click/table/brush events), selection chips, and a
    `viewer_credentials(session)` hook (per-viewer `session$userData`
    credentials or a Bearer token mapped to `DATABRICKS_TOKEN`; missing URI
    placeholders fall back to the process environment). `search_select`
    parameters are server-loaded selectize comboboxes (`dash_choices` through
    custom Shiny messages, debounced, latest nonce wins). Verified with
    `shiny::testServer`.
  - **Shiny for Python** (`app.py`, same assets, `dash_python.so`): the same
    layout/first-class outputs, `selection_<name>` inputs and server-loaded
    selectize `search_select` inputs using `shiny.ui`/`reactive.effect`,
    verified with `shiny.testserver`.
  The legacy JSON-lines `dash-shiny-worker` binary remains for protocol tests
  and compatibility, but generated apps use the direct bindings.
- **Python package (`q2dash` wheel)**: `crates/dash-python` builds an
  `abi3-py39` PyO3 extension with maturin (`crates/dash-python/pyproject.toml`,
  Python wrapper in `python/q2dash/`). Besides the session bindings used by
  generated Shiny for Python apps (`from q2dash import dash_python as native`),
  it exposes `qmd_inspect`, `qmd_apply_operation`, `skill_text` and
  `shiny_bundle_python` for hosted authoring apps. Generate a Connect-ready
  bundle that imports the installed wheel instead of bundling a `.so` via
  `generate_shiny_python_installed_app`. `.github/workflows/wheels.yml` builds
  manylinux x86_64 wheels and publishes tagged releases with PyPI trusted
  publishing. Build locally with `cd crates/dash-python && maturin build --out
  ../../dist` (the wheel tag matches the build platform; Connect needs the
  manylinux x86_64 wheel).
- `crates/dash-studio`: **`q2dash studio <dashboard.qmd|project-dir>`** local
  single-user graphical editor: a Rust HTTP backend + browser SPA. QMD is the
  single source of truth; the SPA has a drag/resize 12-column canvas with
  push-down collision handling, tabs add/rename/reorder/delete, palette for
  KPI/plot/table/Markdown, chart inspector (title/id/tab/placement, metric +
  format, SQL/ggsql and Markdown editors), visual Models / Metrics /
  Interactions / Filters & Inputs panels for all eight parameter types, and a
  two-way QMD/SQL source editor with schema-aware autocomplete, browser
  undo/redo, dirty indicator, explicit Save / Save As and confirm-on-leave.
  Draft canvas rendering reuses the existing `dash-render`/`DashboardApp`
  stack (interactive iframe backed by `/api/canvas` + `/api/state`), debounced
  over the in-memory draft and session credentials. Supports project dashboard
  picker + New Dashboard (`<slug>.qmd` at project root, ignoring
  subdirectories), structured Add Source forms (SQLite, Databricks,
  PostgreSQL, MySQL, SQL Server, ODBC, custom URI) with Test connection,
  editable `${ENV_VAR}` secret placeholders resolved session-memory → server
  env → credentials panel (never written/logged/persisted), connection-required
  canvas placeholders plus `.q2dash/schema` autocomplete fallback while
  offline, and multi-file CSV import (`data/<name>.csv` + project
  `data/source.sqlite`, inferred integer/real/date/text types, editable table
  names, replace confirmation). See [docs/studio.md](docs/studio.md).
- **q2 integration and polish**: `_brand.yml` files load through q2's
  `quarto-brand` model into shared `--dash-*` CSS tokens consumed by layout,
  cards, tables, KPIs and controls, with bslib-compatible dashboard classes
  (`bslib-sidebar-layout`, `bslib-grid`, `bslib-card`, `bslib-value-box`) and
  accessibility landmarks/focus styles/skip link. The QMD adapter records
  source spans; diagnostics convert to q2 `quarto-error-reporting` messages
  and LSP-compatible records (`code`, `range`, `codeDescription`) backed by a
  catalog that delegates `Q-*` codes to q2's error catalog. A font-independent
  golden HTML test and the jsdom/Shiny server suites run in CI alongside fmt,
  clippy `-D warnings` and coverage.
- Remaining stages (live warehouse integration tests with per-viewer
  credentials, Shiny server deployment/RLS and full q2 SASS compilation):
  **partially designed, not fully implemented yet.**

See [docs/roadmap.md](docs/roadmap.md).

## Documentation

- [Getting started: designing a dashboard from a database](docs/getting-started.md)
- [Language: syntax and semantics](docs/language.md)
- [Architecture: components, dependencies and languages](docs/architecture.md)
- [Reactivity, selection/cross-filter and planner](docs/reactive.md)
- [AI authoring: MCP server, CLI and Skill](docs/mcp.md)
- [Editor integration: LSP server](docs/lsp.md)
- [Dashboard studio and grid/tab layout](docs/studio.md)
- [Roadmap and status](docs/roadmap.md)
- [Error codes](docs/errors.md)

## Workspace

External Rust dependencies are fetched by Cargo (no sibling checkouts
required):

- **q2** (`pampa`, `quarto-pandoc-types`, `quarto-error-catalog`,
  `quarto-brand`): git dependency pinned to tag `v2.0.55`, commit
  `71504271af551a3c082a2889b477fff17a460241` (`quarto-dev/q2`). These are
  internal interfaces without a crates.io release.
- **ggsql**: crates.io crate `0.6.0` with features `sqlite`, `adbc`, `odbc`,
  `html`, `svg`. The PyPI `ggsql` package is separate Python bindings and is
  not used by this Rust build.

Workspace crates:

```text
crates/
  dash-ir/            frontend-independent IR
  dash-q2-adapter/    QMD (q2/pampa) -> dash-ir adapter
  dash-pred/          typed predicates, selections and SQL rendering
  dash-semantics/     static validation and SQL templates
  dash-graph/         reactive dependency graph and cycle detection
  dash-runtime/       runtime state and filtered SQL rendering
  dash-render/        static HTML renderer (ggsql SVG/HTML + KPI cards)
  dash-plan/          warehouse/cache/browser execution planner
  dash-exec/          plan executor, session cache and browser extracts
  dash-serve/         interactive HTTP runtime and state events
  dash-wasm/          WASM state/SQL runtime + JS client (ggsql-wasm)
  dash-shiny/         Shiny for R / Python app generators
  dash-bindings/      shared native session API for R/Python bindings
  dash-r/             direct extendr bindings for Shiny for R
  dash-python/        direct PyO3 bindings for Shiny for Python
  dash-schema/        schema-aware validation against database readers
  dash-mcp/           q2dash CLI, stdio MCP server and schema snapshots
  dash-lsp/           q2dash-lsp stdio LSP server (diagnostics + completion)
```

## Toolchain

- Rust `nightly-2026-04-28` (pinned by `rust-toolchain.toml`, matching q2),
  `rustfmt`, `clippy` and the `wasm32-unknown-unknown` target.
- Alpine Linux aarch64 locally (`clang`, `lld`, `mold`, `cmake`, `pkgconf`,
  `openssl-dev`, `sqlite-dev`, Node 24); CI runs on `ubuntu-latest` with
  `build-essential`, `clang`, `cmake`, `pkg-config`, `libssl-dev`,
  `libfontconfig1` and `fonts-dejavu-core`, plus Node 22 and `tree-sitter-cli`
  (`npm install -g tree-sitter-cli`) because ggsql's `tree-sitter-ggsql` build
  script regenerates its parser.

## CI and coverage

`.github/workflows/ci.yml` runs on pushes to `main`, pull requests and manual
dispatches. Cargo fetches the pinned q2 git revision and crates.io ggsql, then
runs four jobs:

- **rust**: `cargo fmt --check`, `cargo clippy --workspace --all-targets --
  -D warnings`, `cargo test --workspace`, example checks and a render smoke
  test of `examples/retail_multi/dashboard.qmd`.
- **wasm**: `npm ci`, `npm test` (wasm build + `ggsql-wasm`/jsdom tests) and
  `npm run build:assets`.
- **shiny**: builds the worker and generated Shiny app, then runs
  `shiny::testServer` (`crates/dash-shiny/tests/shiny_server_test.R`).
- **coverage**: runs `cargo llvm-cov --workspace --all-targets` and publishes
  the text summary in the workflow job summary plus `lcov.info`,
  `coverage.txt` and `coverage-html/` as the `coverage-report` artifact.

Run the same coverage report locally:

```sh
./scripts/coverage.sh
# target/coverage/coverage.txt, target/coverage/lcov.info, target/coverage/html/
```

## Test

```sh
cd ~/src/q2dash
cargo test --workspace
```

Render the sample dashboard:

```sh
cargo run -p dash-render --example render_retail
# writes examples/retail.html

# or render the multi-file example (thin QMD + shared project files)
cargo run -p dash-render --example render_retail -- \
  examples/retail_multi/dashboard.qmd examples/retail_multi/dashboard.html

# generic renderer: uses the source URI declared in the QMD frontmatter
# (any ggsql reader; --init-sql only needed for an empty SQLite demo)
cargo run -p dash-render --example render_qmd -- path/to/dashboard.qmd out.html

# Palmer Penguins showcase (embedded data, KPIs, plots, tables)
cargo run -p dash-mcp -- render examples/penguins.qmd \
  --init-sql examples/penguins_init.sql --output examples/penguins.html
node examples/penguins_offline.mjs   # offline click-to-cross-filter layer
```

Plot text (axis/legend labels) is shaped natively with ggsql's font stack. If
the OS font database enumerates no families (minimal containers or chroots),
`dash-render` registers the first usable system font (DejaVu Sans, Droid Sans,
Liberation Sans, Noto Sans, Arial, ...) and maps the CSS generic families to
it; otherwise ggsql would silently draw the plot chrome without text. Set
`Q2DASH_FONT=/path/to/font.ttf` to force a specific font.

Serve it interactively (inputs, plot-mark clicks/brush/hover and table clicks):

```sh
cargo run -p dash-serve --example serve_retail -- 127.0.0.1:8080
# open http://127.0.0.1:8080
```

Live-preview while editing (file watcher with `notify`/inotify, automatic
browser reload over SSE, diagnostic overlay that keeps the last good render):

```sh
# retail multi-file example: watches the QMD + examples/shared files
cargo run -p dash-serve --example preview_retail -- 127.0.0.1:8080

# any dashboard QMD (add --init-sql for in-memory SQLite demos)
cargo run -p dash-serve --example preview -- path/to/dashboard.qmd 127.0.0.1:8080 \
  --init-sql target/retail-preview-init.sql
```

The same preview, plus validation, rendering, schema snapshots and the local
stdio MCP server for AI authoring, live in one binary (`crates/dash-mcp`):

```sh
cargo run -p dash-mcp -- validate path/to/dashboard.qmd --init-sql seed.sql
cargo run -p dash-mcp -- snapshot path/to/dashboard.qmd --init-sql seed.sql
cargo run -p dash-mcp -- preview path/to/dashboard.qmd 127.0.0.1:8080 --init-sql seed.sql
cargo run -p dash-mcp -- studio path/to/dashboard.qmd   # or a project directory; prints http://127.0.0.1:8765/
cargo run -p dash-mcp -- mcp        # stdio MCP server for AI clients
cargo run -p dash-mcp -- skill      # print the bundled authoring Skill

cargo run -p dash-lsp -- --help     # LSP server for editors (q2dash-lsp)
```

See [docs/mcp.md](docs/mcp.md) for MCP client configuration, tool reference,
schema snapshots and the authoring workflow.

Test the client-side WASM selection runtime in Node (uses `ggsql-wasm` from
npm):

```sh
cd crates/dash-wasm
npm install
npm test   # builds dash_wasm.wasm, runs ggsql-wasm + DOM binding tests
npm run build:assets   # writes target/dash-assets for the browser
```

Generate and test the direct-binding Shiny apps (R via extendr, Python via
PyO3):

```sh
# on Alpine/musl only: RUSTFLAGS='-C target-feature=-crt-static'
cargo build -p dash-r
cargo build -p dash-python
cargo run -p dash-shiny --example generate_retail
cargo run -p dash-shiny --example generate_retail_python
Rscript -e 'shiny::runApp("target/shiny-retail", port = 8080, launch.browser = FALSE)'
Rscript crates/dash-shiny/tests/shiny_server_test.R target/shiny-retail
python3 -m shiny run target/shiny-retail-py/app.py
python3 crates/dash-shiny/tests/shiny_python_test.py target/shiny-retail-py
```

Serve the browser WASM-client demo (hybrid: selection clicks stay local in
WASM, parameter changes refresh via the server):

```sh
cargo run -p dash-serve --example serve_retail -- 127.0.0.1:8080 --wasm
# open http://127.0.0.1:8080
```

The first build takes a few minutes (`pampa`, `ggsql` and their dependencies);
afterwards it is incremental.

## Minimal syntax example

```qmd
---
title: "Retail"
sources:
  uc:
    reader: "databricks://token:$TOKEN@host/sql/1.0/warehouses/abc?catalog=main&schema=retail"
dimensions:
  week: { from: "date_trunc('WEEK', order_date)" }
  region: { from: "region" }
params:
  region: { type: select, from: "SELECT DISTINCT region FROM main.retail.fct_orders" }
models:
  sales:
    sql: |
      SELECT * FROM main.retail.fct_orders
      WHERE region = {{params.region}}
    filter_by: [region_pick]
metrics:
  revenue: { model: sales, expr: "sum(revenue)", format: usd }
selections:
  region_pick:
    from: trend
    on: click
    dimensions: [region]
---

## {.sidebar}

::: {.input param="region"}
:::

## Row {height=16%}

::: {.kpi metric="revenue" title="Revenue"}
:::

## Row {height=60%}

```{ggsql}
#| id: trend
#| title: "Weekly revenue"
SELECT week_start, region, revenue FROM sales
VISUALISE week_start AS x, revenue AS y, region AS color
DRAW line
```
```

The complete example with a table, KPIs and filters is in
`docs/language.md`.

# Implementation status (detailed notes)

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
- `crates/dash-schema`: schema-aware validation against the live ggsql_uri:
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
- **Standalone interactive export** (`q2dash export` / `export_dashboard`):
  embeds the `q2dash-assets` bundle (built `dash_wasm.wasm` + `dash-client.mjs`
  + pinned `ggsql-wasm@0.6.0` JS/WASM/fonts) and the source's tables as JSON
  into one self-contained HTML file. The inline bootstrap registers the tables
  as CSV in `ggsql-wasm`, runs model SQL/params/selections locally, paginates
  `execute_sql` plot data past ggsql-wasm's 100-row cap, and works offline from
  `file://`. `dash-python` exposes `q2dash.export_dashboard`; tested in
  `dash-mcp` integration tests and the `q2dash` wheel smoke test.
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
  `generate_shiny_python_installed_app`. It also exposes
  `export_dashboard` for standalone interactive HTML and installs a `q2dash`
  console entry point that runs the bundled CLI/MCP server
  (`python -m q2dash.cli` equivalent). `.github/workflows/wheels.yml`
  builds abi3 wheels for Linux x86_64/aarch64 (manylinux 2014 and musllinux
  1.2), macOS x86_64/arm64 and Windows x86_64 plus a source distribution,
  smoke-tests each
  (including rebuilding the sdist with `GGSQL_SKIP_GENERATE=1` and no
  tree-sitter CLI), and publishes all tagged releases with PyPI trusted
  publishing. Build locally with `cd
  crates/dash-python && maturin build --out ../../dist` (the wheel tag matches
  the build platform; Connect needs the manylinux x86_64 wheel).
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
- **Component export (v1)**: per-component export menus for plots (SVG, PDF,
  PNG, CSV, XLSX) and data-bearing components (CSV, XLSX), with dashboard
  `export:` policy, per-component opt-out and a default 100,000-row cap.
  Native generation lives in `dash-render::export` using the `dash-export`
  policy and CSV/XLSX encoders; `dash-serve`/preview expose
  `GET /api/export`, Shiny R/Python use native `downloadHandler`s through
  `dash-bindings`, and the offline `q2dash export` page exports SVG/PNG/CSV/XLSX
  in the browser (PDF is hidden offline until `ggsql-wasm` exposes `toPdf`).
  See [docs/export.md](docs/export.md).
- Remaining stages (live warehouse integration tests with per-viewer
  credentials, Shiny server deployment/RLS and full q2 SASS compilation):
  **partially designed, not fully implemented yet.**

See [docs/roadmap.md](docs/roadmap.md).

See [roadmap.md](roadmap.md) for the higher-level status and next steps, and [architecture.md](architecture.md) for the design.

# Roadmap and status

## Phase 0 — Toolchain and checkouts (done)

- [x] Rust `nightly-2026-04-28` + `wasm32-unknown-unknown` target.
- [x] Alpine: `build-base`, `clang`, `lld`, `mold`, `cmake`, `pkgconf`,
  `openssl-dev`, `sqlite-dev`, Node 24.
- [x] q2 Rust crates via git `quarto-dev/q2` pinned at tag `v2.0.55` (`71504271`); ggsql `0.6.0` from crates.io.

## Phase 1 — IR and QMD adapter (done, MVP)

- [x] `dash-ir`: frontmatter (`sources`, `dimensions`, `params`, `selections`,
  `models`, `metrics`) + layout/components.
- [x] `dash-q2-adapter`: parsing with `pampa`, literal metadata conversion,
  section tree, `.card`, `.kpi`, `.input`, `{ggsql}` blocks (`Plot`/`Table`),
  `#|` options.
- [x] Multi-file resolution: path-valued `sources`, `params`, `selections`,
  `dimensions`, `metrics`; `semantic` YAML (`dimensions`/`metrics`/...);
  `models` directory (`<name>.sql` + optional `<name>.model.yml`) or YAML
  file mapping; relative to the QMD. Runnable `examples/retail_multi` +
  `examples/shared` structure and docs/getting-started guide.
- [x] IR and adapter tests.
- [x] Component ids from `#| id:` or the block attr, referenceable by
  `selections.from`.
- [ ] Shortcodes/`::input(...)::` if we want syntactic sugar.
- [x] Span-aware diagnostics (use q2's catalog/LSP instead of generic errors).

## Phase 2 — Semantics and predicates (done, MVP)

- [x] `dash-semantics`: validation of `params`, `dimensions`, `metrics`,
  `selections`, `models` and components; unknown references, parameters
  without choices, slider ranges, duplicate ids, selections without a source
  and cycles between models.
- [x] `dash-pred`: typed predicate IR, selection relations (`Tuples`,
  `Range`) and dialect-parameterized SQL rendering via a `SqlDialect` trait.
- [x] `{{params.x}}`, `{{models.x}}`, `{{dimensions.x}}`, `{{metrics.x}}`
  interpolation with SQL rendering (`SqlContext`) and cycle protection.
- [x] Non-scalar parameters (arrays for `multi_select`/`date_range`) rendered
  as SQL tuples.
- [x] Dialect-aware safe literal rendering: `GgsqlDialect` delegates string,
  boolean and identifier rendering directly to the active ggsql reader's
  `SqlDialect`; `Runtime` and `SqlContext` carry the dialect, NUL bytes are
  rejected, and no backend-specific SQL rules live in `q2dash`.
- [ ] True driver-side bind parameters once ggsql's `Reader` API exposes them
  (currently escaped literals inline is the safe available mechanism).
- [ ] Local predicate evaluation with `arrow` and SQL generation delegated to
  ggsql dialects for every generated fragment.

## Phase 3 — Minimal runtime and static HTML target (vertical slice done)

- [x] `dash-graph`: inferred edges, topological order, cycle detection,
  selection-source filter exclusion (`self: keep/highlight`).
- [x] `dash-runtime` state layer: parameter defaults, selection values,
  `render_model_sql`/`render_component_query`/`render_metric_sql` with
  parameter templates and `filter_by` predicates.
- [x] `dash-render`: static HTML target integrating `ggsql` (`VISUALISE` →
  SVG, `TABULATE` → `HtmlWriter`), KPI formatting, input placeholders with
  choices from the DB, layout CSS, ggsql reader execution (SQLite tested).
- [x] `examples/retail.qmd` + `render_retail` example producing
  `examples/retail.html`.
- [ ] `dash-runtime` executor abstraction, caching and DuckDB/warehouse
  connections (currently the renderer calls a `ggsql::reader::Reader`).
- [ ] Layout fidelity with q2's HTML dashboard renderer (current layout CSS is
  a prototype).

## Phase 4 — Reactivity and targets

- [x] `dash-serve` minimal server-backed interactive runtime: interactive HTML
  script, enabled parameter controls, `POST /api/state` events
  (`set_param`, `set_selection`, `clear_selection`, `clear_selections`),
  table-cell click cross-filtering and state reload, with HTTP integration
  tests.
- [x] Wasm state/SQL runtime (`dash-wasm`: `dash_alloc`/`dash_call` JSON ABI
  compiled to `wasm32-unknown-unknown`) and JS `ClientDashboard` using
  `ggsql-wasm` to register extracts as SQLite tables and re-render plots,
  tables and KPIs locally; Node smoke test covers selection cross-filtering
  and clearing.
- [x] Browser DOM wiring for the WASM client: renderer emits `data-kind` /
  `data-component` / `data-metric` hooks and a `dash-dashboard` JSON blob;
  `bindDashboardDom` handles select changes, table-cell selection clicks and
  clearing, re-rendering plots/tables/KPIs locally; `dash-serve` serves
  `/assets/*` and `serve_retail --wasm` loads the client bundle. Tested with
  jsdom DOM binding tests and a Node ggsql-wasm integration test.
- [x] Parameter changes in hybrid WASM mode: `bindDashboardDom` delegates to
  an async `onParam` handler which posts `set_param` to `/api/state`; the
  server refreshes warehouse scope/extracts and reloads. Snapshot client mode
  (no server) keeps parameter controls disabled.
- [x] Shiny for R target (`dash-shiny`): generated app with native Shiny
  inputs, layout-driven first-class outputs (`uiOutput("out_<component>")`)
  for each plot/table/KPI and first-class `selection_<name>` inputs for
  click/table/brush events; verified with `shiny::testServer`.
- [x] Direct Rust↔R/Python bindings: `dash-r` (extendr cdylib) and
  `dash-python` (PyO3 extension) wrap the shared `dash-bindings` session API;
  generated apps load the native library directly instead of using the
  `dash-shiny-worker` subprocess. Both bindings have server tests
  (`shiny::testServer` and `shiny.testserver`).
- [x] Shiny for Python target (`app.py` generator) with the same layout,
  first-class outputs, `selection_<name>` inputs, chips and direct PyO3
  binding.
- [x] `search_select` in Shiny for R/Python: server-loaded selectize combobox
  using native `dash_choices` via custom Shiny messages (debounced, stale
  nonces ignored, no full option list in HTML/DOM).
- [x] Non-SQLite readers in Shiny sessions: direct bindings open the declared
  source URI through ggsql's generic reader (`open_dashboard_reader_with_env`)
  and accept per-viewer credentials for `${VAR}` placeholders
  (`session$userData$dash_credentials` / Bearer `DATABRICKS_TOKEN` in the
  generated R hook, `session.user_data["dash_credentials"]` in Python,
  process-env fallback). Live Databricks/ADBC integration tests and full RLS
  handling remain pending.
- [x] Full input control rendering and event value shapes: `select`,
  `multi_select` (array, SQL tuple rendering), `date_range` (two date inputs →
  `[start, end]`), `slider` (number/range + output), `toggle` (boolean),
  `search` and `text`; covered by Rust HTML tests and jsdom DOM tests.

## Phase 5 — Selection and cross-filter

- [x] Declare selections (`click`, `brush`, `row_click`, `hover`) and
  `self: keep | highlight | filter`.
- [x] `filter_by` on models; plot-mark click/brush/hover annotations from
  prepared plot rows, highlight styling and selection chips in interactive
  server and WASM clients (table clicks already worked).
- [x] `mode` semantics (`replace`/`toggle`/`multi`) in the runtime, empty =
  no filter, range `BETWEEN`, `reset_on` parameter resets.
- [x] Accessibility: removable chips, clear-all button, keyboard activation
  (Enter/Space) and ARIA labels on plot marks.
- [ ] AND/OR selection groups, explicit null-selection policy and
  highlight/filter for faceted or multi-layer plots (line marks currently stay
  non-annotated).

## Phase 6 — Planner and warehouse

- [x] `dash-plan`: deterministic warehouse/cache/browser decision from
  `ExecutionPolicy`, `ChangeKind` (initial/parameter/selection/view),
  `ModelStats`/signals, extract row/byte budgets and `explain()`. Parameter
  changes always go to warehouse; selection/view prefer browser → fresh cache
  → warehouse escalation; missing stats never ship to browser.
- [x] `dash-exec`: evaluates the plan, executes base model SQL on the
  warehouse, materializes an in-memory SQLite session cache, publishes
  browser extracts (projected to requested columns and verified against the
  budget), invalidates stale cache/extracts on parameter changes, and routes
  component/metric queries to cache-table overrides or warehouse.
- [x] `dash-render` integration: embeds extracts/plan JSON in the HTML and an
  optional debug plan panel (`RenderOptions { debug_plan: true }`).
- [x] Generic ggsql reader path in the Rust executor and Shiny worker:
  ggsql features `sqlite` + `adbc` + `odbc` enabled; `UriReader` /
  `open_dashboard_reader` use `ggsql::reader::connection::reader_from_uri`
  with `${ENV_VAR}` placeholder expansion; optional `duckdb`/`parquet`
  features; `render_qmd` example and worker open any declared source URI.
- [x] Schema-aware validation (`dash-schema`): zero-row probes against the
  live reader validate model SQL tables/columns, selection dimension
  expressions against filtered models, metric expressions, parameter choice
  queries and component ggsql/SQL; `validate_all` merges static + schema
  diagnostics; used in `render_qmd` and `DashboardApp`/Shiny startup.
- [x] Schema-aware editor integration via the standalone stdio LSP server
  (`crates/dash-lsp`, binary `q2dash-lsp`): push diagnostics with q2 source
  spans and catalog codes, debounced background live/snapshot validation,
  parse/frontmatter diagnostics, and completion for frontmatter keys/reference
  values, `{{...}}` templates, SQL tables/columns/aliases/model outputs,
  ggsql marks/aesthetics/keywords and SQL keywords/functions. Supports
  full document sync, `didSave`, `didClose` clearing and
  `workspace/didChangeWatchedFiles` refresh. Documented in `docs/lsp.md` and
  tested at unit and process level (`tests/lsp_stdio.rs`).
- [ ] Explicit column/type checks for ggsql mapping aesthetics beyond SQL
  probing.
- [ ] Live integration tests against non-SQLite readers.
- [x] TTL expiry enforcement in the executor loop (`dash-exec` purges expired
  cache entries and their extracts; stale cache is never used even before
  re-evaluation), millisecond TTLs.
- [x] Cache byte-budget eviction: `SessionCache` has an LRU byte budget
  (`DASH_CACHE_MAX_BYTES`, default 256 MiB), unregisters evicted tables and
  skips caching a single oversized frame.
- [x] Stats probes before first load: `Executor::probe_model_stats` runs a
  `COUNT(*)` derived-table estimate plus a zero-row schema probe for models
  with extract policy, so the planner can reject over-budget extracts before
  fetching them (actual memory is verified again on materialization; ggsql's
  generic `Reader` does not expose EXPLAIN/catalog statistics yet).
- [x] Cancellation/debounce: cooperative `CancelToken` checked between
  executor steps and used by `dash-serve` to supersede rapid events; the
  browser cancels stale `/api/state` and `/api/choices` requests with
  `AbortController` and debounces `search_select` typing. Mid-query driver
  cancellation still needs a ggsql reader API.
- [x] Multiple independent sessions in `dash-serve`: cookie-scoped sessions
  (`dash_session`) each own runtime state, executor cache/extracts and
  cancellation; connections are handled concurrently over a shared
  mutex-protected reader, with a session cap (`DASH_MAX_SESSIONS`).

## Phase 7 — Polish

- [x] Shared theme/design tokens via q2's `quarto-brand`: `_brand.yml` colors,
  palette and typography become `--dash-*` CSS variables used by layout,
  cards, tables, KPI value boxes and controls; bslib-compatible dashboard
  classes (`bslib-sidebar-layout`, `bslib-grid`, `bslib-grid-item`,
  `bslib-card`, `bslib-value-box`) are emitted alongside the prototype hooks.
  (The full q2 SASS pipeline is not embedded yet; ggsql's SVG palette remains
  renderer-owned.)
- [x] Diagnostics with source spans through q2 tooling: the adapter records
  line/column + byte-offset spans for frontmatter and layout nodes,
  `dash-semantics`/`dash-schema` attach them to diagnostics,
  `dash-q2-adapter::diagnostics` converts them to `quarto-error-reporting`
  messages and LSP-compatible records with a `DashCatalog` that delegates
  `Q-*` codes to q2's embedded catalog (`docs/errors.md` documents q2dash
  codes).
- [x] Accessibility: skip-to-content link, landmarks (`main`, labelled
  sidebar), `aria-live` KPI values, figure/table labels, visible
  `:focus-visible` outlines, reduced-motion media query, keyboard-activated
  plot marks, chips and combobox ARIA roles.
- [x] Golden test (`crates/dash-render/tests/golden.rs`, SVG-normalised so it
  is font-independent) plus existing jsdom DOM/browserless tests and Shiny
  server tests; CI runs fmt, clippy `-D warnings`, workspace tests, WASM/Node,
  Shiny R/Python and coverage.
- [x] Live preview (`dash-serve::PreviewServer` / `serve_preview` and the
  `preview`/`preview_retail` examples): debounced `notify`/inotify watcher over
  the QMD and referenced multi-file declarations, SSE `/api/events` pushing
  `reload`/`diagnostics`, injected browser client, diagnostic overlay that
  preserves the last good render on invalid edits, parameter/selection
  carry-over across rebuilds, polling fallback if inotify is unavailable, and
  `/api/status` for automation. Tested end-to-end (file write → watcher →
  reload/SSE, state preserved across reload and error recovery).
- [x] Shared AI authoring core + CLI (`crates/dash-mcp`, binary `q2dash`):
  `describe`, `validate`, `render`, `plan`, `sources`, `describe-table`,
  `snapshot`, `choices`, `preview` and `skill` over one shared tool core used
  by both the CLI and the MCP server.
- [x] Local stdio MCP server (`q2dash mcp`): newline-delimited JSON-RPC 2.0
  `initialize` (protocol negotiation), `ping`, `tools/list` and `tools/call`
  with input schemas, tool annotations and pretty-JSON `content` +
  `structuredContent` results. Eight tools: `describe_dashboard`,
  `validate_dashboard`, `render_dashboard`, `plan_dashboard`,
  `describe_source`, `describe_table`, `capture_schema_snapshot` and
  `search_choices`. No arbitrary SQL tool; no credential arguments.
- [x] Schema snapshots (`.q2dash/schema/<source>.json`, `format: 2`) with
  redacted connection URIs and no secrets; live-first with snapshot fallback
  and explicit `reachable`/`cached`/`unavailable` statuses. Offline validation
  probes an in-memory SQLite schema built from the snapshot and reports only
  trustworthy missing-table/column errors (`complete: false`, with
  `unverified_probes`). `describe_source`/`describe_table` work from the
  snapshot; `render_dashboard`/`plan_dashboard`/`search_choices` require live
  data. `UriReader` forwards metadata (`list_catalogs`/`list_schemas`/
  `list_tables`/`list_columns`) to the underlying ggsql reader.
- [x] Thin authoring Skill (`skills/q2dash-dashboard/SKILL.md`, printed or
  installed with `q2dash skill [--install DIR]`) documenting the inspect →
  edit → validate → render/preview workflow, statuses, language essentials
  and common diagnostic fixes. Unit, tool-integration and process-level
  CLI/MCP tests in `crates/dash-mcp`; docs in `docs/mcp.md`.
- [ ] Graphical webapp authoring UI (lower priority than MCP/Skill).
- [ ] Full q2 HTML/bslib renderer/SASS compilation instead of the
  bslib-compatible lightweight CSS layer.
- [x] Static serverless interactive export (`q2dash export` /
  `export_dashboard`): embeds the pinned `q2dash-assets` browser runtime
  (dash-wasm + ggsql-wasm + fonts) and the live source's tables into one
  offline HTML file; Python wheel exposes `q2dash.export_dashboard`.
- [ ] Editor LSP extras beyond diagnostics/completion (hover, go-to-definition,
  rename, formatting, document symbols, incremental sync), collaboration
  (CRDT document state), deployment (Posit Connect), benchmarks.

## Phase 8 — Grid/tabs and studio

- [x] Phase 1 grid/tabs/sidebar parity (see `docs/studio.md`): 12-column grid
  placement (`col`/`row`/`w`/`h`) with default/minimum sizes and free
  placement, `.tabs`/`.tab` containers in grid mode, legacy flow fallback,
  per-tab input relevance from the dependency graph (including `reset_on`),
  collapsible sidebar with persisted state and narrow-screen collapsed default,
  responsive single-column stacking, and matching markup/CSS/JS in static
  HTML, `dash-serve`/preview, Shiny for R/Python and the WASM client. Tests
  cover IR/adapter, semantics diagnostics, render/golden, bindings metadata,
  `dash-serve`, generated Shiny R/Python UI helpers and jsdom layout behavior.
- [x] Phase 2 `q2dash studio`: local single-user Rust backend + browser SPA
  for visual QMD authoring (project picker, drag/resize grid canvas, inspectors,
  two-way source editor, sources/credentials and CSV import). Implemented in
  `crates/dash-studio` and exposed as `q2dash studio <dashboard.qmd|project-dir>`;
  details and tests in `docs/studio.md`.

## Risks

- **q2 under development**: 2.0 release expected January 2027 and not fully
  compatible with Quarto 1. Mitigation: pinned checkout and thin adapter.
- **Posit may ship an integrated solution**: the core (`dash-ir`, graph,
  planner) remains reusable; the prototype is valuable as a proof of concept
  and for learning.
- **Machine memory**: 7.4 GB with little headroom; build with
  `CARGO_BUILD_JOBS=2` and selectively.

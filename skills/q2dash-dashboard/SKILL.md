---
name: q2dash-dashboard
description: Author, validate, render and debug q2dash declarative dashboards (a Quarto QMD layout with a 12-column grid and tabs, ggsql components over ggsql models/metrics/params/selections). Use when creating or editing a dashboard .qmd in a q2dash project, or when the user asks to validate, render, preview, explain or fix a q2dash dashboard.
---

# Authoring q2dash dashboards

q2dash dashboards are `.qmd` files: YAML frontmatter declares sources,
dimensions, parameters, selections, models and metrics; the Markdown body lays
out a 12-column grid (optionally inside tabs) with cards, KPIs and `ggsql`
plot/table blocks, plus a top-level sidebar with inputs. There is no reactive
code to write — selections and parameters update models through declarative
bindings. For **new dashboards, use the grid/tab layout described below**.

If a user asks for a new dashboard from a CSV file, read the CSV header/rows and
load it into a local SQLite database in the same project (Python's stdlib
`sqlite3` is enough; preserve column names and values, use SQLite types
INTEGER/REAL/TEXT and quote identifiers). Then point the dashboard source at
`sqlite://<relative-path-to-sqlite>`. q2dash reads databases via ggsql URIs,
not raw CSV files, so this small import step is expected. Never invent column
names: inspect the CSV/SQLite schema first.

This Skill is a workflow guide on top of the `q2dash` MCP server (or the same
`q2dash` CLI if MCP is not configured). Prefer the tools over guessing.

## Tool workflow

1. **Inspect first.** If the dashboard `.qmd` exists, call
   `describe_dashboard` on it. It returns sources (credentials redacted),
   models/metrics/params/selections and every layout component. Use it before
   editing so existing ids, expressions and bindings stay consistent. For a new
   dashboard, create a minimal `.qmd` with frontmatter `title`, a `sources`
   entry and an empty layout, then use `describe_source`/`describe_table`
   before writing SQL.
2. **Learn the schema before writing SQL.**
   - `describe_source` lists tables (live, or a cached schema snapshot).
   - `describe_table` returns columns and types for a table.
   - If both return `status: "unavailable"`, ask the user to connect/run where
     the database is reachable, or ask for permission to use an existing
     `.q2dash/schema/<source>.json`. Never invent column names.
3. **Edit** the QMD (and shared declaration files it points at). Keep changes
   focused; preserve component `id`s that selections or code reference.
4. **Validate** with `validate_dashboard`. Fix every error, then re-run. Check
   `valid`, `complete` and `status`:
   - `status: "reachable"` + `complete: true`: live schema was probed.
   - `status: "cached"` + `complete: false`: only a schema snapshot was
     available; missing table/column errors are trustworthy, other SQL may be
     unverified.
   - `status: "unavailable"` + `complete: false`: static validation only;
     say so and do not claim the dashboard is fully validated.
5. **Render or export.** `render_dashboard` writes static HTML (controls
   disabled; default `.q2dash/renders/<stem>.html`) or use `plan_dashboard` to
   understand warehouse/cache/browser placement. When the user wants one
   self-contained interactive HTML file they can open from disk, use
   `export_dashboard` (default `.q2dash/exports/<stem>.html`): it embeds the
   q2dash browser runtime and the live source's tables, so filters, tabs and
   chart-click cross-filtering work offline. It is intended for local
   SQLite/small datasets; warehouse-scale sources should use preview or server
   deployment instead. `search_select` suggestions need a server and are not
   available in standalone HTML.
6. **Preview live** while iterating: ask the user to run
   `q2dash preview path/to/dashboard.qmd 127.0.0.1:8080` (or run it in a
   terminal if available) and open `http://127.0.0.1:8080`. The preview
   watches the QMD and referenced declaration files, reloads the browser on
   valid edits, keeps the last good render with a diagnostic overlay on errors,
   and preserves parameters/selections across reloads.
7. **Snapshots for offline work.** When connected, `capture_schema_snapshot`
   writes `.q2dash/schema/<source>.json` (tables + columns, redacted URI, no
   secrets). Later validation, `describe_source` and `describe_table` fall back
   to it with `status: "cached"`. Refresh it after schema changes and commit it
   if the team wants offline/review-time validation.

## Authoring reference (essentials)

- **Frontmatter**: `title`, `subtitle`, `author`; `sources.<name>` with
  `ggsql_uri: <ggsql URI>`, optional `catalog`/`schema`; `dimensions.<name>: { from: <SQL expr> }`;
  `params.<name>: { type, default, choices | from, min, max, step, label, ... }`;
  `selections.<name>: { from: <component id>, on: click|brush|hover|row_click, dimensions: [...], mode, self, reset_on }`;
  `models.<name>: { sql, filter_by: [...], execution: {...} }`;
  `metrics.<name>: { model, expr, format, label }` (`format` is a named preset
  `usd`/`currency`, `int`, `percent`, or a number pattern like `"$,.2f"` for a
  fixed two-decimal currency value, `",.0f"` or `",.1%"`).
  Any declaration may instead reference a YAML/JSON/SQL path or folder
  relative to the QMD (multi-file projects), e.g. `models: ../shared/models/`.
- **Templates**: `{{models.<name>}}` embeds a model's SQL (already filtered by
  active selections); `{{params.<name>}}` renders an escaped SQL literal;
  `{{dimensions.<name>}}` renders the dimension expression.
- **Extra components**: fenced divs `.gauge` (metric + optional min/max/target/
  thresholds), `.funnel` (ordered `stages` of metrics, optional
  `selection_dimension`), `.pivot` (model + rows/columns/values with `sum`,
  `avg`, `count`, `min`, `max`, `concat`; totals/subtotals/page_size),
  `.image` (src/alt/fit + static `areas` or SQL `areas_model` with active
  areas) and `.button` (label/style + declarative action). Structured options
  live in the YAML body. Selection gestures include `column_click` for pivot
  column headers; image areas/funnels/pivots can emit standard selections.
- **Layout (grid + tabs, preferred for new dashboards)**: a dashboard can wrap
  charts in `::: {.tabs}` with one or more `::: {.tab id="<unique-id>"
  title="<Title>"}` containers; each tab owns a 12-column grid. Without
  `.tabs`, the top level is one implicit 12-column grid. Every grid item must
  set 1-based `col` (1–12), `row` (≥1), `w` and `h` (spans): on `.kpi` divs,
  `.card` divs and ggsql chunks (`#| col: 1`, `#| row: 1`, `#| w: 6`, `#| h: 6`).
  `col + w - 1` must be ≤ 12 and grid items must not overlap. Inputs live in a
  top-level `::: {.sidebar}` with `::: {.input param="..."}` placeholders and
  are never grid items; the sidebar shows only inputs referenced by the active
  tab. `::: {.kpi metric="<metric>" title="..."}` is a KPI card;
  `::: {.card title="..."}` is a Markdown card. Default/minimum sizes
  (columns × rows): KPI 2×2/2×2, Markdown card 6×2/3×2, plot 6×6/4×4, table
  6×6/4×4. `row` starts at 1 and increases downward; `h` is measured in 48px
  units. Prefer tabs for multi-section dashboards and keep a consistent grid
  rhythm.
  Legacy flow-layout dashboards use Markdown headings (`## Row`,
  `### Column`, `## {.sidebar}`); preserve that layout if asked to edit an old
  dashboard, but do not use it for new work.
- **Card body text**: content inside a `.card` is plain Markdown text; use
  cards for notes, not for embedding charts inside a grid item.
- **ggsql blocks**: fence ```` ```{ggsql} ```` with a `#| id: <id>` and
  optional `#| title: "..."`. Plot queries end in
  `VISUALISE <col> AS x, <col> AS y[, <col> AS fill|color] DRAW <mark>`;
  table queries use `TABULATE ...`. Every plot/table `id` is the address for
  selections and outputs.
- **Grid/tab skeleton** (new dashboard):

  ````qmd
  ::: {.sidebar}
  ::: {.input param="species"}
  :::
  :::

  ::: {.tabs}
  ::: {.tab id="overview" title="Overview"}
  ::: {.kpi metric="total" title="Total" col=1 row=1 w=2 h=2}
  :::
  ::: {.card title="Notes" col=3 row=1 w=6 h=2}
  A short note.
  :::
  ```{ggsql}
  #| id: trend
  #| title: "Trend"
  #| col: 1
  #| row: 3
  #| w: 6
  #| h: 6
  SELECT ... VISUALISE ... DRAW bar
  ```
  :::
  ::: {.tab id="data" title="Data"}
  ```{ggsql}
  #| id: detail
  #| title: "Detail"
  #| col: 1
  #| row: 1
  #| w: 12
  #| h: 6
  SELECT ... TABULATE ...
  ```
  :::
  :::
  ````
- **Selections**: the emitting plot must expose the selected dimensions as
  columns/marks; a model filters on a selection via `filter_by: [<selection>]`.
  `self: highlight` keeps source context while filtering other views.
- **Brand**: `_brand.yml` next to the QMD feeds `--dash-*` CSS tokens.
- **Secrets**: never write credentials or tokens in the QMD, YAML, snapshot or
  docs. Use `${ENV_VAR}` placeholders in `ggsql_uri` URIs; the process environment
  (or per-viewer Shiny credentials) supplies values. Never ask the user to paste
  a secret into chat.

## Tool cheat sheet

| Tool | Use |
| --- | --- |
| `describe_dashboard` | Static summary of declarations/components (no DB). |
| `validate_dashboard` | Static + schema probes; live or snapshot fallback. |
| `render_dashboard` | Validate + write static HTML (needs live source). |
| `export_dashboard` | Validate + write one self-contained interactive HTML file (embedded runtime + source tables; local/small data). |
| `plan_dashboard` | Initial evaluation + planner placements/cache. |
| `describe_source` | Source metadata + table list (live/cached). |
| `describe_table` | Column names/types (live/cached). |
| `capture_schema_snapshot` | Save `.q2dash/schema/<source>.json` (needs live source). |
| `search_choices` | Test a `search_select` parameter's choices query. |

CLI equivalents: `q2dash validate|describe|render|export|plan|sources|describe-table|snapshot|choices|preview`,
plus `q2dash mcp` (stdio server) and `q2dash skill` (print this Skill).

## Fixing common diagnostics

- `model_schema_error` / `component_sql_schema_error`: table/column does not
  exist (or SQL failed against the dialect). Re-check `describe_table`; do not
  "fix" by wrapping in subqueries blindly.
- `metric_schema_error`: metric `expr` is invalid for its model's columns; check
  the model's projected columns first.
- `component_ggsql_error`: ggsql syntax/spec problem (missing `VISUALISE`/
  `TABULATE`, unknown aesthetic/mark, unsupported plot shape). Keep plot
  queries to single-layer, single-mark, non-faceted shapes supported by the
  renderer.
- `selection_dimension_schema_error`: a selection dimension is not produced by
  the emitting component or its model; align `dimensions` with projected
  columns.
- `param_choices_schema_error`: a select/multi-select `from` query failed;
  `search_select` requires `from` and honors `limit`/`min_chars`.
- Diagnostic locations are 0-based LSP ranges with the catalog `code`
  (`docs/errors.md` documents q2dash codes; `Q-*` codes come from q2).

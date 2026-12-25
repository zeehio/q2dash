# Dashboard studio and grid/tab layout

This document records the agreed requirements for q2dash's visual dashboard
editor (`q2dash studio`) and the grid/tab/sidebar layout it uses. Implementation
is split into two phases:

1. **Phase 1 — layout parity across targets**: QMD syntax + IR/adapter, static
   HTML, `dash-serve`, Shiny for R/Python, and the WASM client all support the
   12-column grid, tabs, responsive stacking and per-tab sidebar filtering,
   with tests.
2. **Phase 2 — studio webapp**: a local single-user graphical editor with full
   support, saving QMD-first project files.

## Phase 1: QMD grid/tabs/sidebar

### QMD encoding

- A dashboard may wrap its charts in `::: {.tabs}` containing
  `::: {.tab id="<id>" title="<title>"}` containers. Each tab owns one
  12-column grid. Without `.tabs`, the dashboard has one implicit grid.
- Grid placement uses 1-based attributes `col`, `row`, `w`, `h` on `.card`,
  `.kpi` and ggsql chunks (`#| col: 1`, `#| row: 1`, `#| w: 6`, `#| h: 6`).
  `col` is 1–12, `row` ≥ 1, `w` ≥ 1 (`col + w - 1 <= 12`), `h` ≥ 1.
- If at least one component has a placement attribute, the dashboard is in
  **grid mode**. Legacy dashboards with no placement attributes keep the
  existing flow layout.
- Markdown text is a `.card` grid item with optional `title` and ordinary
  Markdown content; no separate `.text` syntax.
- Inputs are always top-level sidebar `.input` placeholders (`.sidebar`), never
  grid items. Their sidebar order follows declaration order.

### Grid geometry and sizing

- 12 columns; fixed 48px row unit and 16px gap.
- Charts are freely placed; empty cells are allowed. Moving/resizing a chart
  onto an occupied cell pushes the overlapped charts down (no swapping); the
  grid grows rows downward and the page scrolls vertically.
- Default and minimum sizes (columns × rows):

  | Component | Minimum | Default |
  | --- | --- | --- |
  | KPI | 2×2 | 2×2 |
  | Markdown text | 3×2 | 6×2 |
  | Table | 4×4 | 6×6 |
  | Plot | 4×4 | 6×6 |

- Below the minimum size, a chart keeps its minimum content size and scrolls
  internally. At or above it, the chart stretches to fill the assigned cells.
- Below 900px viewport width, published dashboards collapse to a single column:
  charts stack full-width in `(row, col)` reading order, keeping their row
  heights (with the minimum enforced), and the sidebar becomes a collapsible
  panel above the grid.

### Tabs and sidebar inputs

- The sidebar is a left collapsible drawer, expanded by default on desktop and
  collapsed on narrow screens.
- Only inputs transitively referenced by a chart/model/metric on the active tab
  are shown (param → model/selection → component/metric); shared inputs appear
  on every tab that uses them.
- If the active tab has no referenced inputs, the sidebar is hidden entirely.
- Switching tabs never resets input values; hidden inputs retain their state.
- Sidebar collapse state is remembered per browser; a full page reload starts
  on the first tab.

## Phase 2: `q2dash studio` webapp (full support)

### Runtime and project format

- Launch: `q2dash studio <dashboard.qmd|project-dir>` — a Rust backend serving a
  browser SPA on localhost (single-user, no hosted auth in v1), reusing
  `dash-render`/`dash-serve`/`dash-schema`/LSP validation.
- QMD-first project format is the single source of truth. Project directory
  layout: root `.qmd` files are listed in the dashboard picker; shared `data/`
  (uploaded CSVs + local SQLite), `_brand.yml`, and `.q2dash/` (schema
  snapshots/studio state). New Dashboard creates root `<slug>.qmd`; v1 ignores
  subdirectories for the dashboard list.
- Explicit Save / Save As (`Ctrl/Cmd+S`), dirty indicator, confirm-on-leave,
  browser-side undo/redo, and saving semantically incomplete drafts is allowed
  while diagnostics stay visible. No autosave, revision history or
  collaboration in v1.

### Sources, credentials and CSV import

- One active source per dashboard (matching the executor's first-source
  behavior).
- Add Source dialog: backend picker (SQLite file, Databricks, PostgreSQL,
  MySQL, SQL Server, ODBC, custom URI) with structured host/port/database/
  catalog/schema/user/secret fields and Test connection.
- Non-secret connection settings are saved in the QMD; secret values are
  replaced by editable `${ENV_VAR}` placeholders (conventional names such as
  `DATABRICKS_TOKEN` suggested).
- Credential resolution order: session-memory value → server environment
  variable → prompt/credentials panel. Secrets are never written to disk,
  logs, snapshots or rendered files.
- If the source is unreachable or credentials are missing, editing, layout and
  saving still work; schema autocomplete falls back to
  `.q2dash/schema/<source>.json`; charts show an explicit “connection required”
  placeholder instead of stale data.
- CSV upload: multiple files; UTF-8 comma-separated with a header row; empty/
  `NA` → NULL; infer integer/real/date/text; persist originals under
  `data/<name>.csv`, import into project-local `data/source.sqlite` with one
  table per CSV (sanitized filename stem, editable in an import preview);
  confirm before replacing an existing table; source URI saved as that local
  SQLite file so `q2dash render/preview` still works later.

### Editing canvas and inspectors

- Palette: KPI, plot, table, Markdown, gauge, funnel, pivot, image, button;
  inputs are managed separately in a Filters/Inputs panel, never in the grid
  palette.
- Canvas: drag from palette, drag-to-move and resize handles plus numeric
  `col`/`row`/`w`/`h` fields; free placement with push-down collision handling.
- Chart inspector fields: common `id`/`title`/tab/grid position; KPI metric +
  label + format; plot/table title + SQL/ggsql query editor with schema-aware
  autocomplete; Markdown editor. Named models, metrics and
  interactions/selections have visual panels (models: SQL + `filter_by`;
  metrics: model + expression + format + label; interactions: source chart,
  gesture, dimensions, mode/self, consuming models). An advanced two-way QMD/
  SQL source editor is always available.
- All eight existing parameter types are supported in v1 (`select`,
  `multi_select`, `search_select`, `slider`, `search`, `toggle`, `text`,
  `date_range`) with their relevant fields, always rendered in the sidebar.
- Canvas rendering uses the existing Rust renderer/executor against the
  in-memory draft QMD and session credentials, debounced, making tabs, inputs,
  KPIs, plots and tables interactive in the canvas (no separate preview
  renderer, no WASM dependency for the editor canvas).
- Tabs can be added, renamed, reordered and deleted in the studio (at least one
  tab always remains).
- New component palette items use the same grid operations (`add_item` kinds
  `gauge`, `funnel`, `pivot`, `image`, `button`) with default sizes: gauge 3×4
  (min 2×3), funnel 4×5 (min 3×3), pivot 8×6 (min 4×4), image 6×4 (min 2×2),
  button 2×1 (min 2×1). Inspectors edit metric/thresholds for gauges,
  stages/selection dimension for funnels, model/rows/columns/values/totals for
  pivots, src/alt/fit/areas for images and label/style/action for buttons; the
  advanced QMD editor remains the fallback for every field.


## Implementation notes (Phase 1 + Phase 2)

- Launch with `q2dash studio <dashboard.qmd|project-dir> [ADDR]` (default
  `127.0.0.1:8765`). The `dash-studio` crate serves the embedded SPA at `/`
  plus JSON/HTML endpoints: `/api/state`, `/api/open`, `/api/new`,
  `/api/save`, `/api/render`, `/api/op`, `/api/canvas`, `/api/state` events
  for the canvas iframe, `/api/choices`, `/api/credentials`,
  `/api/source/build`, `/api/source/test`, `/api/csv/preview` and
  `/api/csv/commit`.
- Visual edits are QMD transformations (`dash-studio::qmd`): frontmatter
  entities are updated in the YAML mapping, while body edits use the adapter's
  source spans to rewrite individual chart/tab blocks and preserve the rest of
  the Markdown. `add_item`, `update_item`, `clone_item` and `move_item` run a
  deterministic push-down placement pass before rewriting the affected blocks.
  `clone_item` deep-copies a component (including thresholds, stages, pivot
  configuration, image areas and button actions), gives it a new id/title or
  label, and duplicates any selections emitted by the source under suffixed
  names (`<name>_copy`), retargeting `from` and image-area selection references
  to the clone. Dashboard views expose new components with their `id`,
  `title`/`label`, opening `attrs` and a `config` summary (`metric`/thresholds,
  stages, pivot model/rows/columns/values/totals, image src/areas/areas_model,
  button action).
- The canvas is the real interactive dashboard in a same-origin iframe
  (`/api/canvas`), rendered by `dash-render`/`DashboardApp` from the draft
  text and session credentials. The SPA injects move/resize handles and source
  path selection into the iframe and debounces rendering while typing.
- CSV imports write `data/<filename>.csv` and tables in `data/source.sqlite`,
  then return the QMD draft with a single active `local` source
  (`sqlite://data/source.sqlite`); the user confirms the QMD Save explicitly.
  The studio resolves that relative SQLite path against the project root when
  opening the reader, so published `q2dash render/preview` runs from the
  project directory continue to work.
- Tests live in `crates/dash-studio/src/tests.rs` and
  `crates/dash-wasm/tests/node_dom_binding.mjs` (the latter exercises the
  shared grid/tab/sidebar script with jsdom). They cover frontmatter and body
  operations, push-down collisions, tab lifecycle, CSV inference/replace
  confirmation/source wiring, source forms and secret hygiene, credential
  missing/reachable/unreachable canvas states, schema snapshot fallback,
  project/save/save-as rules, and the HTTP API end to end.

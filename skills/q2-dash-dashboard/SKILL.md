---
name: q2-dash-dashboard
description: Author, validate, render and debug q2-dash declarative dashboards (a Quarto QMD layout plus ggsql components over ggsql models/metrics/params/selections). Use when creating or editing a dashboard .qmd in a q2-dash project, or when the user asks to validate, render, preview, explain or fix a q2-dash dashboard.
---

# Authoring q2-dash dashboards

q2-dash dashboards are `.qmd` files: YAML frontmatter declares sources,
dimensions, parameters, selections, models and metrics; the Markdown body lays
out sections, cards, inputs, KPIs and `ggsql` plot/table blocks. There is no
reactive code to write — selections and parameters update models through
declarative bindings.

This Skill is a workflow guide on top of the `q2-dash` MCP server (or the same
`q2-dash` CLI if MCP is not configured). Prefer the tools over guessing.

## Tool workflow

1. **Inspect first.** Call `describe_dashboard` on the QMD. It returns sources
   (credentials redacted), models/metrics/params/selections and every layout
   component. Use it before editing so existing ids, expressions and bindings
   stay consistent.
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
5. **Render** with `render_dashboard` (writes HTML to
   `.q2dash/renders/<stem>.html` unless `output` is given) or use
   `plan_dashboard` to understand warehouse/cache/browser placement.
6. **Preview live** while iterating: ask the user to run
   `q2-dash preview path/to/dashboard.qmd 127.0.0.1:8080` (or run it in a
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
  `reader: <ggsql URI>`, optional `catalog`/`schema`; `dimensions.<name>: { from: <SQL expr> }`;
  `params.<name>: { type, default, choices | from, min, max, step, label, ... }`;
  `selections.<name>: { from: <component id>, on: click|brush|hover|row_click, dimensions: [...], mode, self, reset_on }`;
  `models.<name>: { sql, filter_by: [...], execution: {...} }`;
  `metrics.<name>: { model, expr, format, label }`.
  Any declaration may instead reference a YAML/JSON/SQL path or folder
  relative to the QMD (multi-file projects), e.g. `models: ../shared/models/`.
- **Templates**: `{{models.<name>}}` embeds a model's SQL (already filtered by
  active selections); `{{params.<name>}}` renders an escaped SQL literal;
  `{{dimensions.<name>}}` renders the dimension expression.
- **Layout**: `## Row`, `### Column` headings make rows/columns with optional
  `{height=...}`/`{width=...}`; `## {.sidebar}` is the input sidebar;
  `::: {.kpi metric="<metric>" title="..."}` is a KPI card;
  `::: {.input param="<param>"}` places an input; `::: {.card title="..."}`
  wraps notes/text.
- **ggsql blocks**: fence ```` ```{ggsql} ```` with a `#| id: <id>` and
  optional `#| title: "..."`. Plot queries end in
  `VISUALISE <col> AS x, <col> AS y[, <col> AS fill|color] DRAW <mark>`;
  table queries use `TABULATE ...`. Every plot/table `id` is the address for
  selections and outputs.
- **Selections**: the emitting plot must expose the selected dimensions as
  columns/marks; a model filters on a selection via `filter_by: [<selection>]`.
  `self: highlight` keeps source context while filtering other views.
- **Brand**: `_brand.yml` next to the QMD feeds `--dash-*` CSS tokens.
- **Secrets**: never write credentials or tokens in the QMD, YAML, snapshot or
  docs. Use `${ENV_VAR}` placeholders in `reader` URIs; the process environment
  (or per-viewer Shiny credentials) supplies values. Never ask the user to paste
  a secret into chat.

## Tool cheat sheet

| Tool | Use |
| --- | --- |
| `describe_dashboard` | Static summary of declarations/components (no DB). |
| `validate_dashboard` | Static + schema probes; live or snapshot fallback. |
| `render_dashboard` | Validate + write static HTML (needs live source). |
| `plan_dashboard` | Initial evaluation + planner placements/cache. |
| `describe_source` | Source metadata + table list (live/cached). |
| `describe_table` | Column names/types (live/cached). |
| `capture_schema_snapshot` | Save `.q2dash/schema/<source>.json` (needs live source). |
| `search_choices` | Test a `search_select` parameter's choices query. |

CLI equivalents: `q2-dash validate|describe|render|plan|sources|describe-table|snapshot|choices|preview`,
plus `q2-dash mcp` (stdio server) and `q2-dash skill` (print this Skill).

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
  (`docs/errors.md` documents q2-dash codes; `Q-*` codes come from q2).

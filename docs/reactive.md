# Reactivity, selection/cross-filter and execution

> Status: **design + partial implementation**. `dash-pred`, `dash-graph`,
> `dash-plan`, `dash-exec` (session cache/extracts), the static renderer,
> `dash-serve` (server-backed events and `/assets` hosting) and `dash-wasm`
> (client-side state/SQL + `ggsql-wasm` rendering over embedded extracts;
> browser DOM binding for plot-mark click/brush/hover, highlight styling,
> selection chips and table-cell cross-filter verified in Node and jsdom;
> hybrid parameter changes bridged to `/api/state`; all parameter
> control types rendered and parsed into typed event values; Shiny for R
> target with per-session Rust worker and native Shiny inputs/outputs) implement the
> core of this spec. Direct R/Python bindings, Shiny for Python, TTL expiry
> enforcement, debounce/cancellation and Databricks ADBC wiring are still
> pending.

## Reactive graph

Nodes: parameters, selections, models, metrics and components. Edges are
inferred from references (`{{params.x}}`, `filter_by: [...]`, `metric: ...`,
`from: <component>`), not declared by hand.

- Pull-based, lazy evaluation: a component is only re-evaluated when one of
  its dependencies changes.
- Invalidation by snapshot version; memoization and cancellation of in-flight
  queries.
- The compiler detects cycles (a component cannot depend on a selection it
  emits itself unless `self: filter`, and even then it is modeled as an
  explicit edge).
- Session state (inputs, active selections) is separate from document state
  (definitions, default values).

## Selection / cross-filter

A selection is a **typed relation** over dimensions, not a string:

- Schema: e.g. `{region: string}` or `{week: date}`.
- Value: a set of tuples; empty = no filter (identity), distinct from an
  active selection with zero values.
- Values are resolved against the semantic layer (`dimensions`), so a click
  on an aggregated bar selects `region = 'North'` and any model/table
  exposing `region` can consume it.

Declaration (see `language.md`):

```yaml
selections:
  region_pick:
    from: trend            # source component
    on: click              # click | brush | row_click | hover
    dimensions: [region]
    mode: toggle           # replace | toggle | multi
    self: keep             # keep | highlight | filter
    reset_on: [region]     # optional: clear when these params change
```

Consumption:

```yaml
models:
  sales:
    sql: ...
    filter_by: [region_pick, week_brush]   # AND across selections
```

Semantics:

- Multiple selections combine with AND; inside a multi-valued selection, with
  OR (`region IN (...)`).
- `brush` generates range predicates (`week BETWEEN ...`), not value lists.
- A click on an aggregated chart selects the `GROUP BY` dimensions, not the
  metric.
- `highlight` dims/highlights without re-querying; `filter` re-executes or
  filters.
- A target must be able to resolve every dimension; otherwise it is a
  compile error (no implicit JOIN).
- `mode` (`replace`, `toggle`, `multi`) is enforced in `Runtime::set_selection`
  so server, WASM and Shiny behave identically; `reset_on: [param]` clears a
  selection from `Runtime::set_param`. Nulls: explicit policy is still pending
  (`null` selectable or excluded).
- Plot interactions work on single-layer, non-faceted plots with one mark per
  row (bars, points, tiles); the renderer annotates SVG marks from ggsql's
  prepared plot rows (`data-dash-mark`, ARIA label) and the client handles
  click, brush, hover and highlight classes. Faceted/multi-layer plots and
  grouped line paths are not mark-annotated yet.

### New components and selections

- **Funnel**: stages are declared metrics. Clicking a stage emits a selection
  over the funnel's `selection_dimension` with the stage `value` (default: the
  metric name) when a frontmatter selection declares `from: <funnel id>`,
  `on: click` and `dimensions: [<selection_dimension>]`.
- **Pivot**: `click` on a body cell emits the selected dimensions with that
  cell's row + column values; `row_click` on a row header emits row-dimension
  values; `column_click` (new gesture) on a column header emits the column
  dimension value. `dimensions` must be a non-empty subset of the dimensions
  available to that gesture; totals/subtotals and null cells are not
  clickable. `mode`/`self`/`reset_on` work as for plots/tables.
- **Image active areas**: each selectable area names a selection declared with
  `from: <image id>` and `on: click`, plus a `values` map. Lists of values form
  the Cartesian product of tuples; null values are invalid. Areas highlight and
  dim under `self: highlight`/`filter`. With `areas_model`, every row of the
  referenced model supplies one area and one tuple from columns named after the
  selection dimensions (plus optional `label` and geometry columns); the model
  must not be filtered by a selection emitted by the same image, and the image
  renders at most 500 areas.
- **Buttons and area actions**: `reset_selections` clears selections,
  `reset_params` restores defaults, `set_param` replaces (or for
  `multi_select`, adds/removes/toggles) a parameter value, `switch_tab`
  activates an explicit tab, and `open_url` opens an allowed URL. Actions never
  run arbitrary JavaScript or HTTP requests; the static/Shiny/WASM clients all
  route them through the same runtime state operations.

## Planner: Databricks, cache or browser?

The widget that receives the click does not decide; a planner converts the
logical plan (model + filters + selection) into a physical one. Rule of
thumb: *whatever changes the scope of the data goes to the warehouse;
whatever only changes the view over already-fetched data is resolved in cache
or browser*.

Decision inputs:

- **Declarations**: `execution.initial`, `execution.interactions`,
  `allow_browser`, `max_rows`, `max_bytes`, `ttl`, extract columns.
- **Kind of change**: parameters (period, region, connection) change the
  scope → warehouse. Selection, brush, sort or pagination over an
  already-loaded snapshot → cache/browser if the data is in the extract.
- **Query shape**: filter is pushable if the dimension exists in the model;
  if the detail needs rows that were not materialized, go back to the
  warehouse.
- **Size/cost**: estimated rows/bytes, selectivity, network latency,
  warehouse startup, interaction frequency (a brush does not fire a query per
  event).
- **Security**: RLS, masked columns and sensitive data are applied in
  Databricks before materializing; if a model is not browser-safe, `browser`
  is not a candidate.
- **Freshness**: the warehouse is the source of truth; the cache has a TTL
  and a snapshot version.

Typical flow:

1. Initial load with period/region filters → Databricks query and
   materialization into a session cache (in-memory DuckDB) with a byte limit
   and TTL. If the result is small and policy allows it, publish an extract
   to the browser (Wasm).
2. Each selection is compiled to the same predicate IR (`dash-pred`). The
   planner looks for the nearest materialization covering the predicate:
   session cache → browser (if an extract exists) → Databricks.
3. If the estimate exceeds the budget or a column is missing from the
   extract, escalate to Databricks. If the cache expired, refresh from the
   warehouse.
4. The plan is inspectable: each card records where it ran, with rows/bytes
   and reason.

A policy sketch already represented in the IR (`ExecutionPolicy`):

```yaml
models:
  sales_by_week:
    sql: SELECT week, region, category, SUM(revenue) AS revenue ...
    filter_by: [region_pick, week_brush]
    execution:
      initial: warehouse
      interactions: auto
      materialize: session_cache
      extract:
        max_rows: 100000
        max_bytes: 25MB
        columns: [week, region, category, revenue]
        allow_browser: true
      ttl: 15m
```

Example: the initial "last 90 days" load goes to Databricks and leaves an
aggregated cube by week/region/category in cache; clicks and brushes filter
that cube in milliseconds in cache or browser. If the user asks for
order-level detail (not in the cube), the planner sends that filter to
Databricks and shows loading only on that card, keeping snapshot and version
consistent.

## Guarantees

- Same predicate IR for server and Wasm: a single semantics.
- Consistent snapshot across cards; per-card loading/error states.
- Never serve a selection over an expired snapshot without warning.
- The plan can be forced (`warehouse`) for debugging.
- Accessibility: removable selection chips, clear-all, keyboard activation of
  marked plot elements (Enter/Space) and ARIA labels are implemented; a
  `select` equivalent for non-mark/non-accessible charts is still pending.

# Gauge, funnel, pivot, image and button are first-class QMD components

The IR and QMD frontmatter now model five additional components as fenced divs (`.gauge`, `.funnel`, `.pivot`, `.image`, `.button`) with common layout attributes on the opening div and structured YAML in the body. Gauges reuse declared metrics; funnels display ordered metrics with conversion percentages; pivots aggregate an existing model into a matrix with `sum`/`avg`/`count`/`min`/`max`/`concat` values, optional totals and client-side sort/pagination; images support static or SQL-driven (`areas_model`) active areas; buttons and static image areas execute a closed set of declarative actions (`reset_selections`, `reset_params`, `set_param` with `replace|add|remove|toggle` for `multi_select`, `switch_tab`, `open_url`). Selection emission reuses the typed selection runtime: funnels select their stage value over `selection_dimension`, pivots add `column_click` and emit row/column/cell tuples, and image areas emit declared selection tuples with list values expanded as a Cartesian product. Rendering stays in Rust for static/export/Shiny with a mirrored `dash-client.mjs` implementation for WASM updates; no charting library or arbitrary JavaScript/HTML is added.

## Considered Options

- **Embed raw HTML/JS or third-party charting widgets**: rejected because static/standalone, Shiny and WASM targets share one HTML contract, and arbitrary scripts would break offline exports, security and validation.
- **Reuse ggsql `VISUALISE` for gauges/funnels/pivots**: ggsql already covers plots and `TABULATE`; gauges, funnels and pivots have structured configuration (metrics, stages, aggregations, totals) that does not map cleanly to a single plot grammar and needs dedicated SQL/aggregation handling and validation.
- **Make image areas only drive `set_param` on multi-select inputs**: rejected as the primary mechanism because `multi_select` empty means `(NULL)` (no rows), lacks chips/highlight/cross-filter and requires rewriting model SQL; typed selections give visible selected/dimmed areas, toggle/multi modes and `filter_by`, while `set_param` modes remain available as an explicit action for sidebar filters.
- **Allow arbitrary polygon geometry from SQL areas**: rejected for v1; SQL-driven areas support `rect` and `circle` with percentage coordinates, while `poly` stays in static YAML.

## Consequences

- `dash-ir` gains component structs and grid kinds with defaults (gauge 3×4/min 2×3, funnel 4×5/min 3×3, pivot 8×6/min 4×4, image 6×4/min 2×2, button 2×1/min 2×1).
- Pivot values and totals are executed through additional aggregate queries per total level (never averaging cells); `concat` uses dialect-specific string aggregation with explicit diagnostics. Missing cells show `0` for `sum`/`count` and `—` otherwise.
- Active image areas are keyboard-focusable overlays with hover/focus tooltips; local image files are embedded as data URIs under 5 MB per image / 20 MB total limits, remote URLs are left as URLs, and `areas_model` is limited to 500 rows and cannot depend on a selection emitted by the same image.
- Actions and selections are validated statically with source spans and documented error codes; clients route actions through the same runtime state operations, without arbitrary HTTP or script execution.
- q2dash-chat integration (Add menu, focus, suggestions) follows after the q2dash release.

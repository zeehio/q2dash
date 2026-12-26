# Component export: images and data files

Status: **v1 implemented**; offline PDF remains deferred upstream work.

## Goal

When a dashboard is rendered, every exportable component has an export control
next to it. From there a viewer can download the component's plot as SVG, PDF
or PNG, or download the data behind it as CSV or XLSX, in the component's
currently filtered state (active parameters and selections).

## Targets

v1 covers the targets that can have a live or embedded runtime:

- Shiny for R and Shiny for Python (server-side downloads through Shiny);
- `q2dash export` (one self-contained offline HTML file with the embedded
  `dash-wasm` / `ggsql-wasm` runtime, no server); and
- `dash-serve` / `q2dash preview` (the Rust interactive server).

Static `q2dash render` HTML stays export-free: it has no runtime to apply
filters or generate files. Dashboards that need a shareable, exportable offline
file use `q2dash export`. Studio gets export through the preview server, not
as a separate implementation.

## Exportable components and formats

| Component | Image exports | Data exports |
| --- | --- | --- |
| ggsql plot | SVG, PDF, PNG | CSV, XLSX |
| ggsql table | — | CSV, XLSX |
| Pivot | — | CSV, XLSX |
| KPI, gauge, funnel | — | CSV, XLSX |
| Image | — | — |
| Button, Markdown card | — | — |

Only ggsql plots get image exports in v1. Each menu lists only the formats that
apply to its component and are allowed by the dashboard's export configuration.
PDF is a server-target format in v1: the offline target hides it until
`ggsql-wasm` exposes ggsql's PDF writer (see Deferred work).

## What "data" means

"Data" is the component's own query result with the current parameters and
selections applied. It is not the raw rows of the model behind the component.

- **Plot**: the SQL `SELECT` result before ggsql's internal mark/stat
  transforms. A bar of counts by species exports the per-species counts; a
  scatter exports the rows of its query. Columns are the SELECT's columns in
  query order.
- **Table**: the rows of the table's source query (not the rendered HTML
  cells), with the query's columns in query order.
- **Pivot**: the rendered matrix — row labels and column headers as shown, raw
  numeric cells, totals included. Not a long-format table.
- **KPI and gauge**: one row with columns `metric` (the metric id) and `value`
  (raw numeric).
- **Funnel**: one row per stage in declared order with columns `stage` (stage
  label), `metric` (metric id) and `value` (raw numeric). No derived
  conversion/percentage column.

The currently highlighted subset is not a filter: only `filter_by` selections
and parameters change the exported data. A source plot that keeps its own
context (`self: keep` / `self: highlight`) therefore exports the same rows it
shows. An empty current result still produces a file with the header row.

## Data file conventions

- Values are raw and typed, not display-formatted strings: numbers
  unformatted, dates in ISO 8601, booleans as `true`/`false`, nulls empty.
- Column names are the SQL result column names, in the query's order (or the
  fixed columns listed above for metric components and pivot).
- CSV: UTF-8, header row, comma-separated, RFC 4180 quoting.
- XLSX: one worksheet per export, header row, real cell types, no styling or
  formulas. Pivot uses its matrix layout; funnel and KPI/gauge use the tidy
  columns above.
- All rows of the current result are exported (not only the visible page or
  viewport), subject to the row cap.

## Export controls

- Export menus are **on by default** for every exportable component.
- One always-visible compact **Export ▾** button sits in the top-right of each
  exportable component's header/grid item. It is reachable by keyboard and
  does not rely on hover.
- The menu groups actions as **Image** (SVG / PDF / PNG) and **Data**
  (CSV / XLSX), omitting groups or formats the component or dashboard does not
  allow.
- Choosing a format starts the download immediately. v1 has no options dialog.
- Failed exports (query error, unsupported format, row cap, policy rejection)
  show an error message and do not start a partial download.
- Download names follow `<dashboard>-<component>.<ext>`: both parts are slugged
  (lowercase ASCII letters, digits and hyphens); the dashboard part comes from
  the dashboard title (falling back to `dashboard`), the component part from
  its explicit id (falling back to its title, then kind and ordinal). Empty
  slugs fall back to `dashboard` / `component`.

## Image content

- Image exports contain only the plot itself: no card title, export button,
  filters or other dashboard chrome.
- Exports are **clean**: regenerated from ggsql for the current filtered state,
  without selection dim/outline styling, hover highlights or DOM annotations.
  Selection evidence belongs to the viewer.
- SVG and PDF are vector output at the plot's declared dimensions. PNG is
  rasterised at 2× the plot's CSS pixel size.

## Configuration and limits

Top-level QMD frontmatter `export` (all keys optional):

```yaml
# Omitted or `export: true` -> enabled, all applicable formats.
export: false                # disable exports everywhere.

export:
  formats: [svg, pdf, png, csv, xlsx]   # restrict allowed formats.
  max_rows: 100000                      # positive integer; default 100000.
```

- Format ids are the lowercase names above. A listed format that does not apply
  to a component is ignored for that component.
- Unknown keys, unknown format ids and a non-positive or non-integer
  `max_rows` are static validation errors.
- An individual component can opt out with a boolean `export: false`:
  `#| export: false` on ggsql chunks, or `export: false` on the opening div of
  KPI/gauge/funnel/pivot components. Per-component format lists are not in v1.
- The server (and the native export core) enforces the export policy, not only
  the menu.
- The effective row cap is
  `min(export.max_rows (default 100000), DASH_EXPORT_MAX_ROWS if set)` — a
  server environment variable acts as a deployment hard ceiling. Exceeding the
  cap is an explicit error asking the viewer to narrow filters or raise the
  limit; exports are never silently truncated.
- Exports use the same session, credentials and row-level security as the
  rendered component. They never bypass the runtime by querying the warehouse
  directly from the browser.

## Architecture

### Server targets: native Rust export core

A shared native Rust export core (native generation in `dash-render`'s export
module; policy, slugs and the CSV/XLSX encoders in the `dash-export` crate)
takes the current `DashboardApp` session, a component id and a format, and
returns the file bytes plus content type and filename. It owns format rules,
data extraction, row caps, policy checks, file naming and error mapping.

- **Plots**: execute the component query through the existing runtime/executor
  routing (cache, extracts or warehouse) and render the resolved plot with
  ggsql's `SvgWriter` or `PdfWriter`. Images never contain selection styling.
- **Data**: execute the component's data SQL (`ggsql_data_sql` for plots and
  tables; metric/pivot queries for the other components) in the same session
  and encode the result with the shared table encoder.
- **`dash-serve` / preview**: a download route
  (`GET /api/export?component=<id>&format=<fmt>`) serves the bytes with
  `Content-Disposition: attachment` and does not mutate state. In
  `dash-serve` the route is session-bound through the existing cookie; preview
  serves its single shared app.
  Dashboard HTML adds the export menu markup.
- **Shiny for R and Python**: `dash-bindings` gains an export function over
  the session handle. The generated app renders the export control in the
  component wrapper and registers a native Shiny `downloadHandler` for each
  exportable component/format; the handler calls the binding and writes the
  bytes. The toolbar uses the same markup and CSS as the HTML targets.
- **PNG (all targets)**: generated in the browser from the clean SVG for the
  current state and rasterised with an `Image` + `<canvas>` at 2× CSS size.
  This avoids ggsql's GPU-dependent `PngWriter` and a native SVG rasteriser
  dependency. Server targets still serve SVG and PDF natively.

### Offline target (`q2dash export`)

The offline page has no Rust server; `dash-wasm` owns state/SQL generation and
`ggsql-wasm` renders components.

- **SVG and PNG**: regenerate the clean SVG for the current state from
  `ggsql-wasm`, download it directly (SVG) or rasterise it in the browser
  (PNG, the same 2× canvas path as above).
- **CSV and XLSX**: use the same Rust table encoder as the native core,
  compiled to WASM. The offline client gets rows from `ggsql-wasm` (paging past
  its 100-row `execute_sql` limit, as the runtime already does), passes them to
  the wasm encoder, and downloads the returned bytes.
- **PDF**: not offered in v1; the menu hides it offline. See Deferred work.

### Deferred work: ggsql-wasm PDF

PDF for offline files ideally comes from ggsql's own vector `PdfWriter` exposed
by `ggsql-wasm` (`toPdf()`), which requires an upstream ggsql change outside
this project's control. A prototype can be built in the `zeehio/ggsql` fork
for review and possible upstream submission, but v1 does not depend on it.
Once available it enables offline PDF and replaces the hidden entry; no
browser-side SVG→PDF fallback is planned for v1.

## Out of scope / follow-ups

- Static `q2dash render` export controls.
- Per-component format lists.
- Downloading the original file of an image component (not in v1).
- Offline PDF until the ggsql-wasm writer exists.

## Test expectations

- Native unit/integration tests for each format, component kind and data
  semantics, including metric column shapes, pivot layout, messy CSV values
  (quotes, commas, newlines, nulls, dates), filename slugs, row-cap errors and
  policy rejection.
- `dash-serve` HTTP test for the download route with session state and cookies.
- Shiny R and Python tests that a download handler returns the expected bytes.
- Offline/jsdom tests for the client adapter (SVG/PNG/data/CSV/XLSX bytes) and
  a browser test for canvas rasterisation; PDF is absent from the offline menu.
- Golden/structural checks for SVG/PDF magic bytes, CSV quoting/types and XLSX
  XML; image comparison only where stable.

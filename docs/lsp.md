# Editor integration: LSP server

`q2dash-lsp` (crate `crates/dash-lsp`) is a standalone Language Server
Protocol server for q2dash dashboards. It speaks Content-Length framed
JSON-RPC 2.0 over stdin/stdout and provides:

- **Diagnostics** with q2 source spans, `q2dash`/`Q-*` catalog codes and
  documentation links (`codeDescription`), combining static semantics with
  schema probes against the live source (or the cached schema snapshot);
- **Schema-aware completion** for frontmatter keys/references, `{{...}}`
  templates, SQL tables/columns/aliases/model outputs and ggsql clauses,
  aesthetics and marks.

It is separate from the MCP server (`q2dash mcp`, see [mcp.md](mcp.md)):
editors use the LSP server for live feedback while typing; AI agents use MCP
or the `q2dash` CLI.

## Build and run

The workspace fetches ggsql `0.6.0` from crates.io and the q2 Rust crates
from a pinned git revision (`v2.0.55`); see the README.

```sh
cargo build -p dash-lsp --release
# binary: target/release/q2dash-lsp
q2dash-lsp --help
```

The server is normally launched by an editor. Options:

- `--init-sql FILE` — SQL executed before schema probes/table discovery, needed
  for in-memory SQLite dashboards (`ggsql_uri: "sqlite://:memory:"`).
- `initializationOptions.initSql` — alternative to the flag, resolved relative
  to the workspace root when not absolute.

## Editor configuration

Any LSP client that can launch a stdio server for `.qmd`/Quarto files works.
Pass the dashboard file URI when opening a document; the server uses the file's
directory to resolve multi-file declarations, `_brand.yml` and
`.q2dash/schema/<source>.json`.

Neovim 0.11+ (`vim.lsp.config`):

```lua
vim.lsp.config("q2dash", {
  cmd = { "/absolute/path/to/q2dash-lsp" },
  filetypes = { "quarto", "markdown" },
  root_markers = { "dashboard.qmd", "_quarto.yml", ".git" },
  init_options = {},
})
vim.lsp.enable("q2dash")
```

VS Code and other editors: use your preferred generic LSP client extension and
register `q2dash-lsp` for `.qmd` files with the command above (there is no
bundled editor extension). If your client asks for initialization options,
`{ "initSql": "path/to/seed.sql" }` is supported.

## Protocol behaviour

- **Lifecycle**: `initialize` (capabilities, `serverInfo.name = "q2dash-lsp"`),
  `initialized`, `shutdown`, `exit` (exit code 0 after `shutdown`, 1
  otherwise). Unknown requests get JSON-RPC `-32601`; malformed messages get
  `-32700`/`-32600`.
- **Synchronization**: full document sync (`textDocumentSync.change = 1`),
  open/close and save notifications. Documents are analysed from the in-memory
  buffer, so unsaved edits are validated.
- **Requests/notifications handled**: `textDocument/didOpen`,
  `didChange`, `didSave`, `didClose`, `textDocument/completion`,
  `workspace/didChangeWatchedFiles` (re-analyses open documents and refreshes
  their schema), `$/cancelRequest` and `workspace/didChangeConfiguration`
  (ignored).
- **Analysis loop**: typing debounces validation for 300 ms; validation runs
  on a background worker so completion and other messages stay responsive.
  Stale results (older document version) are discarded. `didOpen`/`didSave`
  schedule immediate validation and refresh table/column metadata.
- **Diagnostics** are pushed with `textDocument/publishDiagnostics` (including
  the document version) and cleared on `didClose`. Parse/frontmatter errors
  use codes such as `qmd_parse_error`, `frontmatter_error`, `yaml_error` or
  `declaration_error` at the start of the file; model/schema errors keep their
  `dash-semantics`/`dash-schema` codes (for example `model_schema_error`) and
  source spans.

## Schema connectivity

Diagnostics and completion share the q2dash data-plane statuses:

- `reachable`: the first declared source connected; schema probes ran and
  tables/columns/model outputs were collected from the live reader.
- `cached`: the live source failed (missing VPN/env var, offline, ...) and
  `.q2dash/schema/<source>.json` was used instead. As in the MCP server, only
  SQLite `no such table` / `no such column` probe errors are reported; other
  SQL is unverified and static validation still runs in full. Capture the
  snapshot while connected with `q2dash snapshot dashboard.qmd`.
- `unavailable`: neither worked; only static validation runs and completion
  offers keywords/templates/references without schema tables or columns.

Source URIs keep `${ENV_VAR}` placeholders; the server inherits the editor's
environment. It never logs secrets. In-memory SQLite sources need `--init-sql`
or `initializationOptions.initSql`; file-backed SQLite and warehouse readers
work without it. Only the first declared source is used, matching rendering
and the MCP tools.

Multi-file declaration edits are picked up when the dashboard is saved/changed
or when the client sends `workspace/didChangeWatchedFiles` (most clients do
when configured to watch `.qmd`, `.yml`, `.sql` and `.q2dash/schema/*.json`).

## Completion coverage

| Context | Suggestions |
| --- | --- |
| Frontmatter keys | Top-level keys (`title`, `sources`, `params`, `models`, ...), and per-section fields for sources, dimensions, params, selections, models/execution and metrics. |
| Frontmatter values | Param types, metric formats, selection gesture/mode/self, execution engines, metric `model` → model names, selection `from` → component ids, `filter_by` → selection names, `reset_on` → param names, selection `dimensions` → dimension names + schema columns, param `default` → static choices. |
| Templates | `{{models.}}`, `{{params.}}`, `{{dimensions.}}`, `{{metrics.}}` references and `{{search.q}}`/`{{search.limit}}`. |
| SQL in `{ggsql}` blocks and `models.*.sql` / `params.*.from` / `dimensions.*.from` / `metrics.*.expr` | Tables after `FROM`/`JOIN`; models inserted as `{{models.name}}`; columns from tables and `{{models.x}}` outputs; qualified `alias.`/`table.` columns; SQL keywords/functions. |
| ggsql | Marks after `DRAW` (bar, line, point, ...), aesthetics after `VISUALISE ... AS` (x, y, fill, color, ...), ggsql clauses (`VISUALISE`, `DRAW`, `TABULATE`, `FORMAT`, ...). |

Completions use explicit `textEdit` ranges, including insertions after `{{`
(namespaces insert their trailing dot) and inside quoted YAML values. SQL
alias/table resolution is token-based (FROM/JOIN tables, aliases and
`{{models.x}}` references); arbitrary CTE/subquery output columns are not
inferred. Hover, go-to-definition, rename, formatting and document symbols are
not implemented yet.

## Tests

- `crates/dash-lsp/src/transport.rs`: Content-Length framing (UTF-8 lengths,
  case-insensitive headers, malformed frames).
- `crates/dash-lsp/src/completion.rs`: template, SQL (tables, columns,
  aliases, model outputs, ggsql marks/aesthetics/keywords), frontmatter keys/
  values and frontmatter SQL completion; UTF-16 position conversion.
- `crates/dash-lsp/tests/lsp_stdio.rs`: spawns `q2dash-lsp` over stdio, checks
  initialize capabilities, live SQLite diagnostics cleared/fixed across
  versions, completion results and shutdown/exit.


## New component completions

The LSP knows the `.gauge`, `.funnel`, `.pivot`, `.image` and `.button` div
classes, their opening attributes, action types (`reset_selections`,
`reset_params`, `set_param`, `switch_tab`, `open_url`) and YAML body keys
(`thresholds`, `stages`, `model`/`rows`/`columns`/`values`/`totals`/`page_size`,
`areas`/`areas_model`/`area_shape`). Selection gestures include
`column_click` for pivot column headers. Diagnostics for the new components are
listed in [errors.md](errors.md).

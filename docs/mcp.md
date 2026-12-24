# AI authoring: MCP server, CLI and Skill

q2dash ships one shared authoring core (`crates/dash-mcp`) with two front
ends:

- a **local stdio MCP server** (`q2dash mcp`) for AI chat clients, editors
  and agent frameworks;
- the **`q2dash` CLI** with the same tools plus `preview` (live-reload
  server) and `skill` (print/install the bundled authoring Skill).

The primary AI interface is the MCP server; the Skill
(`skills/q2dash-dashboard/SKILL.md`) is a thin workflow guide on top of it.
A graphical webapp authoring UI is still planned.

## Why local stdio + schema snapshots?

q2dash separates the **control plane** (authoring, validation, metadata,
rendering) from the **data plane** (database connectivity):

- A local MCP server runs inside the author's environment, so it inherits
  their VPN, SSO/CLI credentials and environment variables. It never needs
  raw credentials from the model: source URIs use `${ENV_VAR}` placeholders,
  and tools accept no credential arguments.
- When the database is not reachable (offline, code review, CI, or a remote
  MCP deployment without database access), tools fall back to a **schema
  snapshot** at `.q2dash/schema/<source>.json` next to the dashboard.

Every data-plane tool reports an explicit `status`:

| `status` | Meaning |
| --- | --- |
| `reachable` | The live database connection was used. |
| `cached` | The live connection failed and the schema snapshot was used instead. Metadata is cached; validation is best effort. |
| `unavailable` | Neither the live connection nor a snapshot was usable. |

## Build and run

The workspace fetches ggsql `0.6.0` from crates.io and the q2 Rust crates
from a pinned git revision (`v2.0.55`); see the README. Build the single binary with:

```sh
cargo build -p dash-mcp --release
# binary: target/release/q2dash
```

Run the MCP server on stdio (stdout is protocol only; logs go to stderr):

```sh
q2dash mcp
# or, from a checkout:
cargo run -p dash-mcp -- mcp
```

`q2dash help` lists every CLI command.

## MCP client configuration

The server speaks newline-delimited JSON-RPC 2.0 and implements
`initialize`, `ping`, `tools/list` and `tools/call` (protocol revisions
`2025-06-18`, `2025-03-26`, `2024-11-05`).

Claude Desktop (`claude_desktop_config.json`) or Claude Code (`.mcp.json`):

```json
{
  "mcpServers": {
    "q2dash": {
      "command": "/absolute/path/to/q2dash",
      "args": ["mcp"],
      "env": {
        "DATABRICKS_TOKEN": "${DATABRICKS_TOKEN}"
      }
    }
  }
}
```

OpenCode (`opencode.json`):

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "q2dash": {
        "type": "local",
        "command": ["/absolute/path/to/q2dash", "mcp"]
      }
    }
  }
}
```

Notes:

- `pip install q2dash` installs the `q2dash` CLI console script (which provides
  `q2dash mcp`) as well as the Python bindings; `cargo install --path
  crates/dash-mcp` provides the same binary from a checkout. Find its absolute
  path with `command -v q2dash` (macOS/Linux), `where.exe q2dash` (Windows) or
  `python -c "import shutil; print(shutil.which('q2dash'))"`.
- Use an absolute binary path; MCP clients launch the server from an
  arbitrary working directory. Pass dashboard paths explicitly (absolute
  paths are the least ambiguous).
- The server inherits its environment. If the client's `env` expansion does
  not support `${VAR}`, launch from a shell that exports the variables or set
  them literally in the client's private config (never in the dashboard or
  snapshot files).
- `env` keys referenced by source URIs (for example `DATABRICKS_TOKEN` in
  `databricks://token:${DATABRICKS_TOKEN}@...`) can be discovered with
  `describe_dashboard`/`describe_source`, which report only the variable
  names, never values.

For Claude Code, `claude mcp add q2dash -- /absolute/path/to/q2dash mcp`
does the same registration.

## Tools

| Tool | What it does | Writes files? |
| --- | --- | --- |
| `describe_dashboard` | Parse the QMD (including multi-file declarations) and summarize sources (redacted), models, metrics, params, selections, dimensions, layout components and static-validation counts. No DB connection. | No |
| `validate_dashboard` | Static semantics plus schema-aware zero-row probes against the live source; falls back to the schema snapshot. Returns `valid`, `complete`, `status`, `errors`, `warnings`, LSP-style `diagnostics` with spans and human-readable `text`. | No |
| `render_dashboard` | Validate and render static HTML with the live source. Default output: `<qmd-dir>/.q2dash/renders/<stem>.html` (override with `output`). Invalid dashboards are not written and return diagnostics; unreachable sources return `status: "unavailable"`. | HTML |
| `export_dashboard` | Validate and export one self-contained interactive HTML file with the embedded q2dash browser runtime (dash-wasm + ggsql-wasm + fonts) and the live source's tables. Default output: `<qmd-dir>/.q2dash/exports/<stem>.html`. Works offline from `file://`; intended for local SQLite/small datasets (`search_select` suggestions need a server). | HTML |
| `plan_dashboard` | Validate, run the initial evaluation against the live source, and return the planner explanation, per-model placements (`warehouse`/`cache`/`browser`), model plans and cache state. | No |
| `describe_source` | Source metadata (redacted URI, catalog/schema, required env var names) and tables, live (`reachable`) or from the snapshot (`cached`). | No |
| `describe_table` | Column names/types for a table (`table`, `schema.table`, `catalog.schema.table`), live or cached. Returns `found: false` plus available snapshot tables when absent. | No |
| `capture_schema_snapshot` | Capture the live source schema into `.q2dash/schema/<source>.json` (or `output`). Stores a redacted URI and no secret values. | Snapshot JSON |
| `search_choices` | Run a `search_select` parameter's `from` query against the live source with a search query, bounded by the parameter's `limit`, to verify what choices it suggests. | No |

Common arguments: `path` (dashboard `.qmd`), optional `source` (name under
frontmatter `sources`, defaults to the first declared source), optional
`init_sql` (SQL file executed before probing/rendering — useful for in-memory
SQLite demos).

Tools return MCP `content` text (pretty JSON) plus `structuredContent` with the
same object. Validation results look like:

```json
{
  "ok": true,
  "valid": true,
  "complete": true,
  "status": "reachable",
  "errors": 0,
  "warnings": 0,
  "schema": { "status": "reachable", "mode": "live", "source": { "name": "local" } },
  "diagnostics": [],
  "text": ""
}
```

An offline validation from a snapshot reports `status: "cached"` and
`complete: false`; schema details include `snapshot`, `captured_at`, `tables`,
`unverified_probes` and the `live_error`. A dashboard with only static checks
reports `status: "unavailable"` and `complete: false` — agents should not
claim it is fully validated.

The `valid`/`complete` distinction matters: `valid: true` with
`complete: false` means "no errors were found in the checks that could run",
not "the SQL is verified against the warehouse".

## CLI

All tools are available without an MCP client:

```sh
q2dash describe path/to/dashboard.qmd
q2dash validate path/to/dashboard.qmd --init-sql seed.sql
q2dash validate path/to/dashboard.qmd --json
q2dash sources path/to/dashboard.qmd --init-sql seed.sql
q2dash describe-table path/to/dashboard.qmd fct_orders --init-sql seed.sql
q2dash snapshot path/to/dashboard.qmd --init-sql seed.sql
q2dash plan path/to/dashboard.qmd --init-sql seed.sql
q2dash render path/to/dashboard.qmd --init-sql seed.sql --output out.html
q2dash export path/to/dashboard.qmd --init-sql seed.sql --output out.html
q2dash choices path/to/dashboard.qmd region_search --query nor --init-sql seed.sql
q2dash preview path/to/dashboard.qmd 127.0.0.1:8080 --init-sql seed.sql
```

Exit codes: `0` for success/valid, `1` for invalid dashboards or
`ok: false` data-plane results (for example render with an unreachable
source), `2` for usage errors. `validate` prints diagnostics plus a
`status: ...; valid: ...; complete: ...` line by default; add `--json` for
the full MCP-shaped result.

`q2dash export` writes a single self-contained interactive HTML file: the
q2dash browser runtime is compiled into the binary from the pinned
`q2dash-assets` crate, and the selected live source's tables are embedded as
JSON for in-browser SQL execution. It needs no server or network when opened;
use `render` for static HTML or `preview` for larger/warehouse-backed data.

`q2dash preview` is the same live-reload server exposed by
`dash-serve::PreviewServer`: a debounced `notify`/inotify watcher (polling
fallback when inotify is unavailable) reloads on changes to the QMD and
referenced multi-file declarations, pushes `reload`/`diagnostics` events over
SSE (`/api/events`), keeps the last good render under a diagnostic overlay on
invalid edits, and carries parameters/selections across reloads when they
still apply. `GET /api/status` returns the current revision/status/diagnostics
for automation.

## Schema snapshots

Capturing while connected:

```sh
q2dash snapshot path/to/dashboard.qmd
# -> path/to/.q2dash/schema/<source>.json (or --output FILE, --source NAME,
#    --catalog C, --schema S, --init-sql seed.sql)
```

Snapshot format (`format: 2`):

```json
{
  "format": 2,
  "source": {
    "name": "warehouse",
    "ggsql_uri": "databricks://***@host/sql/1.0/warehouses/abc?catalog=main&schema=retail",
    "catalog": "main",
    "schema": "retail"
  },
  "captured_at": "2026-12-22T10:00:00Z",
  "tables": [
    {
      "catalog": "main",
      "schema": "retail",
      "name": "fct_orders",
      "table_type": "BASE TABLE",
      "columns": [
        { "name": "week", "data_type": "DATE" },
        { "name": "revenue", "data_type": "DECIMAL(18,2)" }
      ]
    }
  ]
}
```

- Connection URIs are stored **redacted**: userinfo becomes `***@` and
  secret-looking query parameters (`token`, `password`, `pwd`, `secret`,
  `api_key`, `credential`, `auth`, ...) become `key=***`. `${VAR}` values are
  never stored.
- `capture_schema_snapshot`/`snapshot` uses the source's `catalog`/`schema`
  when declared, otherwise lists catalogs/schemas/tables from the reader.
  `--catalog`/`--schema` override discovery. SQLite sources list their
  `sqlite_master` tables/views.
- Offline validation builds an in-memory SQLite database from the snapshot
  tables (empty tables) and runs the same zero-row probes. Schemas are
  attached by name so `table` and `schema.table` references resolve; SQLite
  does not model three-part `catalog.schema.table` names or warehouse
  dialects. Because the real warehouse dialect cannot be fully emulated, only
  SQLite `no such table` / `no such column` probe errors are reported as
  schema errors; other probe failures (for example warehouse-only functions,
  syntax, or catalog-qualified names SQLite cannot parse) are counted as
  `unverified_probes` instead of false positives. Static validation always
  runs in full.
- Offline metadata tools (`describe_source`, `describe_table`) read the
  snapshot directly. Rendering, planning and `search_choices` need real data
  and therefore require a live source; they return `status: "unavailable"`
  offline.
- Commit `.q2dash/schema/*.json` if teammates or CI should be able to
  validate and inspect dashboards without warehouse access. Refresh snapshots
  after schema changes.

## Authoring Skill

`skills/q2dash-dashboard/SKILL.md` is a thin Skill that teaches an AI agent
the inspect → edit → validate → render/preview workflow, the core language
conventions and how to react to `reachable`/`cached`/`unavailable` results.
It relies on the MCP tools above (or the CLI equivalents).

```sh
q2dash skill                    # print the Skill (SKILL.md)
q2dash skill --install ~/.claude/skills
# writes ~/.claude/skills/q2dash-dashboard/SKILL.md
```

Install into whichever skills directory your AI client reads (for example
`~/.claude/skills` for Claude Code, or your OpenCode/agent skills folder).
The Skill is versioned with the repository so its guidance stays in sync with
the tool schemas.

## Security notes

- No tool accepts credentials as arguments, and no tool returns secret values.
  URIs in results are redacted; error strings have referenced environment
  values and URI userinfo masked before leaving the server.
- Tools never write credentials or connection URIs into snapshots or rendered
  HTML. Source URIs keep `${ENV_VAR}` placeholders in the dashboard files.
- Read-only tools (`describe_dashboard`, `validate_dashboard`,
  `plan_dashboard`, `describe_source`, `describe_table`, `search_choices`)
  carry `readOnlyHint: true`; `render_dashboard` and
  `capture_schema_snapshot` write only an HTML file or snapshot JSON at the
  requested/default path.
- There is no arbitrary SQL execution tool. `search_choices` only runs the
  choices query declared for a `search_select` parameter, bounded by its
  `limit`; everything else uses schema probes (`WHERE 1 = 0`) or model
  evaluation through the normal planner.
- MCP clients still decide which tool calls to run; review approvals in your
  client, especially for `render_dashboard` and `capture_schema_snapshot`.
- Secrets must stay in the environment (or Shiny per-viewer credential
  hooks), never in QMD/YAML/snapshot files or chat.

## Tests

`crates/dash-mcp` contains unit tests (URI redaction, snapshot lookup,
argument parsing, JSON-RPC lifecycle), tool integration tests (live SQLite
validation/render/plan/choices, snapshot capture and cached fallback,
unavailable statuses) and process-level tests that drive the real binary over
stdio (`q2dash mcp`) and exercise the CLI. They run in the workspace test job
in CI.


### Component coverage

`describe_dashboard`, `validate_dashboard`, `render_dashboard`,
`plan_dashboard`, `capture_schema_snapshot` and the standalone exporter include
the first-class `gauge`, `funnel`, `pivot`, `image` and `button` components.
`q2dash studio` operations (`add_item`/`update_item`/`delete_item`) accept the
kind names `gauge`, `funnel`, `pivot`, `image` and `button`; active image areas
and actions are validated with the same diagnostics as the CLI/LSP.

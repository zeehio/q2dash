# q2dash

[![CI](https://github.com/zeehio/q2dash/actions/workflows/ci.yml/badge.svg)](https://github.com/zeehio/q2dash/actions/workflows/ci.yml)
[![Python wheels](https://github.com/zeehio/q2dash/actions/workflows/wheels.yml/badge.svg)](https://github.com/zeehio/q2dash/actions/workflows/wheels.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

q2dash provides a declarative way to create dashboards using Quarto and ggsql. It is still very experimental: it is a fun way for me to explore tools such as Quarto and ggsql, and to understand how to model a dashboard declaratively. The implementation is highly vibe-coded—expect rough edges, changing APIs and unfinished features.

A dashboard is a single `.qmd` file declaring its data sources, SQL models, metrics, parameters, interactions and layout. q2dash validates the declarations and renders the same dashboard to static HTML, a live interactive server, Shiny for R/Python, or an interactive browser/WASM page.

## Quick start

You need a Rust toolchain (the pinned version is in `rust-toolchain.toml`) and a C toolchain. The first build takes a few minutes while Cargo fetches and compiles dependencies.

```sh
git clone https://github.com/zeehio/q2dash.git
cd q2dash

# Live preview of the Palmer Penguins demo (filters, cross-filtering, tabs)
cargo run -p dash-mcp -- preview examples/penguins.qmd \
  --init-sql examples/penguins_init.sql 127.0.0.1:8080
# open http://127.0.0.1:8080

# Or render a standalone HTML file
cargo run -p dash-mcp -- render examples/penguins.qmd \
  --init-sql examples/penguins_init.sql --output penguins.html
```

The same `q2dash` binary also provides validation, schema snapshots, a local MCP
server and the visual editor:

```sh
cargo run -p dash-mcp -- validate examples/penguins.qmd --init-sql examples/penguins_init.sql
cargo run -p dash-mcp -- studio path/to/dashboard.qmd   # or a project directory
cargo run -p dash-mcp -- mcp                            # stdio MCP server for AI clients
cargo run -p dash-mcp -- skill                          # bundled authoring Skill
```

If you prefer a regular `q2dash` command on your `PATH`:
`cargo install --path crates/dash-mcp`.

## Examples

- **Palmer Penguins** (`examples/penguins.qmd` + `examples/penguins_init.sql`):
  five KPIs, scatter/bar/box/line plots and two tables with click
  cross-filtering, plus an offline interactive build in `examples/penguins.html`.
- **Retail** (`examples/retail.qmd`): compact single-file dashboard.
- **Retail multi-file** (`examples/retail_multi/` + `examples/shared/`): thin
  dashboard QMD with shared sources, semantic layer and model SQL files.

## What you can build

- Declarative dashboards with reusable SQL models, semantic dimensions,
  metrics/KPIs, parameters (8 input types) and click/brush/hover selections.
- A 12-column responsive grid with tabs and a per-tab collapsible sidebar.
- Static HTML, live server (`dash-serve`/`preview`), Shiny for R or Python,
  and a client-side WASM runtime with a Python package (`q2dash` wheel).
- A visual editor (`q2dash studio`) with drag/resize canvas, inspectors,
  two-way QMD/SQL source editor, source setup and CSV import.
- Data sources through ggsql connection URIs: SQLite, Databricks, PostgreSQL,
  MySQL, SQL Server, Snowflake, BigQuery, ODBC/ADBC and more (drivers permitting).

## Documentation

### Using q2dash

- [Getting started: designing a dashboard from a database](docs/getting-started.md)
- [Language: QMD syntax and semantics](docs/language.md)
- [Dashboard studio and grid/tab layout](docs/studio.md)
- [CLI, MCP server and authoring Skill](docs/mcp.md)
- [Reactivity, selections and the query planner](docs/reactive.md)
- [Error codes and diagnostics](docs/errors.md)

### Deploying and integrating

- [Shiny for R and Python targets](crates/dash-shiny/)
- [Python bindings and PyPI wheel packaging](crates/dash-python/)
- [WASM client](crates/dash-wasm/)
- [Schema snapshots and offline validation](docs/mcp.md)
- [LSP server for editors](docs/lsp.md)

### Technical reference

- [Architecture and design](docs/architecture.md)
- [Detailed implementation notes](docs/implementation-status.md)
- [Roadmap and project status](docs/roadmap.md)
- [Contributing and development guide](CONTRIBUTING.md)

## Contributing

q2dash is experimental and feedback, bug reports, ideas and pull requests are
welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for the toolchain, build, test,
CI and coverage details.

## License

MIT © 2026 Sergio Oller. See [LICENSE](LICENSE).

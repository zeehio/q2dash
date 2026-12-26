# Contributing to q2dash

Thanks for taking a look! q2dash is highly experimental and contributions,
bug reports, ideas and documentation fixes are welcome.

- Open an issue or pull request at <https://github.com/zeehio/q2dash>.
- For implementation notes moved out of the README, see
  [docs/implementation-status.md](docs/implementation-status.md) and
  [docs/roadmap.md](docs/roadmap.md).
- User-facing docs live under [docs/](docs/).

## Workspace

External Rust dependencies are fetched by Cargo (no sibling checkouts
required):

- **q2** (`pampa`, `quarto-pandoc-types`, `quarto-error-catalog`,
  `quarto-brand`): git dependency pinned to tag `v2.0.55`, commit
  `71504271af551a3c082a2889b477fff17a460241` (`quarto-dev/q2`). These are
  internal interfaces without a crates.io release.
- **ggsql**: crates.io crate `0.6.0` with features `sqlite`, `adbc`, `odbc`,
  `html`, `svg`, `pdf`. The PyPI `ggsql` package is separate Python bindings and
  is not used by this Rust build.
- **q2dash-assets**: prebuilt browser runtime bundle (`dash_wasm.wasm`,
  `dash-client.mjs`, pinned `ggsql-wasm@0.6.0` JS/WASM/fonts) from
  <https://github.com/zeehio/q2dash-assets>, pinned by git tag `v0.4.0`. It is
  embedded in the `q2dash` binary and Python wheel and powers `q2dash export`.

Workspace crates:

```text
crates/
  dash-ir/            frontend-independent IR
  dash-q2-adapter/    QMD (q2/pampa) -> dash-ir adapter
  dash-pred/          typed predicates, selections and SQL rendering
  dash-semantics/     static validation and SQL templates
  dash-graph/         reactive dependency graph and cycle detection
  dash-runtime/       runtime state and filtered SQL rendering
  dash-render/        static HTML renderer (ggsql SVG/HTML + KPI cards)
  dash-export/        shared export policy, slugs and CSV/XLSX encoders
  dash-plan/          warehouse/cache/browser execution planner
  dash-exec/          plan executor, session cache and browser extracts
  dash-serve/         interactive HTTP runtime and state events
  dash-wasm/          WASM state/SQL runtime + JS client (ggsql-wasm)
  dash-shiny/         Shiny for R / Python app generators
  dash-bindings/      shared native session API for R/Python bindings
  dash-r/             direct extendr bindings for Shiny for R
  dash-python/        direct PyO3 bindings for Shiny for Python
  dash-schema/        schema-aware validation against database readers
  dash-mcp/           q2dash CLI, stdio MCP server, standalone export and schema snapshots
  dash-lsp/           q2dash-lsp stdio LSP server (diagnostics + completion)
```

## Toolchain

- Rust `nightly-2026-04-28` (pinned by `rust-toolchain.toml`, matching q2),
  `rustfmt`, `clippy` and the `wasm32-unknown-unknown` target.
- Alpine Linux aarch64 locally (`clang`, `lld`, `mold`, `cmake`, `pkgconf`,
  `openssl-dev`, `sqlite-dev`, Node 24); CI runs on `ubuntu-latest` with
  `build-essential`, `clang`, `cmake`, `pkg-config`, `libssl-dev`,
  `libfontconfig1` and `fonts-dejavu-core`, plus Node 22.
- `.cargo/config.toml` forces `GGSQL_SKIP_GENERATE=1`, so ggsql uses its
  pre-generated tree-sitter parser and `tree-sitter-cli` is not required.
  `crates/dash-python/rust-toolchain.toml`,
  `crates/dash-python/.cargo/config.toml` and
  `crates/dash-python/skills/q2dash-dashboard/SKILL.md` mirror the root files
  so maturin can include them at their expected paths in the source
  distribution (sdists build with `GGSQL_SKIP_GENERATE=1` even when
  `tree-sitter-cli` is absent). Keep those mirror copies in sync when changing
  the root files.

## CI and coverage

`.github/workflows/ci.yml` runs on pushes to `main`, pull requests and manual
dispatches. Cargo fetches the pinned q2 git revision and crates.io ggsql, then
runs four jobs:

- **rust**: `cargo fmt --check`, `cargo clippy --workspace --all-targets --
  -D warnings`, `cargo test --workspace`, example checks and a render smoke
  test of `examples/retail_multi/dashboard.qmd`.
- **wasm**: `npm ci`, `npm test` (wasm build + `ggsql-wasm`/jsdom tests) and
  `npm run build:assets` (writes the `target/dash-assets` bundle).
- **shiny**: builds the worker and generated Shiny app, then runs
  `shiny::testServer` (`crates/dash-shiny/tests/shiny_server_test.R`).
- **coverage**: runs `cargo llvm-cov --workspace --all-targets` and publishes
  the text summary in the workflow job summary plus `lcov.info`,
  `coverage.txt` and `coverage-html/` as the `coverage-report` artifact.

Run the same coverage report locally:

```sh
./scripts/coverage.sh
# target/coverage/coverage.txt, target/coverage/lcov.info, target/coverage/html/
```

## Updating the browser runtime bundle

`q2dash export` embeds the prebuilt bundle from the `q2dash-assets` crate, so
it works offline without `npm`/WASM at install time. To publish a new bundle
(for example after changing `crates/dash-wasm/client/dash-client.mjs` or
bumping `ggsql-wasm`), run the **Publish browser assets** workflow
(`.github/workflows/publish-assets.yml`) from the Actions tab with a new tag
such as `v0.1.1`. It builds `target/dash-assets`, syncs it into
`zeehio/q2dash-assets`, runs that crate's tests, pushes the new commit and tag,
and opens a q2dash PR bumping `crates/dash-mcp/Cargo.toml` + `Cargo.lock`.

The workflow needs a repository secret `Q2DASH_ASSETS_TOKEN`: a fine-grained
PAT with `contents: write` access to `zeehio/q2dash-assets`. (The built-in
`GITHUB_TOKEN` cannot push to the separate repository.) To do the same step
manually from a checkout with both repositories:

```sh
(cd crates/dash-wasm && npm ci && npm run build:wasm && npm run build:assets)
sh scripts/sync-q2dash-assets.sh ../q2dash-assets
```

Then bump `version` in `q2dash-assets/Cargo.toml`, commit/tag, and bump the
pinned tag in `crates/dash-mcp/Cargo.toml` + `cargo update -p q2dash-assets`.
CI's `wasm` job builds the same bundle so WASM/client changes are exercised,
and `q2dash-assets` has its own CI workflow for its crate tests.

## Test

```sh
cd ~/src/q2dash
cargo test --workspace
```

Render the sample dashboard:

```sh
cargo run -p dash-render --example render_retail
# writes examples/retail.html

# or render the multi-file example (thin QMD + shared project files)
cargo run -p dash-render --example render_retail -- \
  examples/retail_multi/dashboard.qmd examples/retail_multi/dashboard.html

# generic renderer: uses the source URI declared in the QMD frontmatter
# (any ggsql reader; --init-sql only needed for an empty SQLite demo)
cargo run -p dash-render --example render_qmd -- path/to/dashboard.qmd out.html

# Palmer Penguins showcase (embedded data, KPIs, plots, tables)
cargo run -p dash-mcp -- render examples/penguins.qmd \
  --init-sql examples/penguins_init.sql --output examples/penguins.html
node examples/penguins_offline.mjs   # offline click-to-cross-filter layer
```

Plot text (axis/legend labels) is shaped natively with ggsql's font stack. If
the OS font database enumerates no families (minimal containers or chroots),
`dash-render` registers the first usable system font (DejaVu Sans, Droid Sans,
Liberation Sans, Noto Sans, Arial, ...) and maps the CSS generic families to
it; otherwise ggsql would silently draw the plot chrome without text. Set
`Q2DASH_FONT=/path/to/font.ttf` to force a specific font.

Serve it interactively (inputs, plot-mark clicks/brush/hover and table clicks):

```sh
cargo run -p dash-serve --example serve_retail -- 127.0.0.1:8080
# open http://127.0.0.1:8080
```

Live-preview while editing (file watcher with `notify`/inotify, automatic
browser reload over SSE, diagnostic overlay that keeps the last good render):

```sh
# retail multi-file example: watches the QMD + examples/shared files
cargo run -p dash-serve --example preview_retail -- 127.0.0.1:8080

# any dashboard QMD (add --init-sql for in-memory SQLite demos)
cargo run -p dash-serve --example preview -- path/to/dashboard.qmd 127.0.0.1:8080 \
  --init-sql target/retail-preview-init.sql
```

The same preview, plus validation, rendering, schema snapshots and the local
stdio MCP server for AI authoring, live in one binary (`crates/dash-mcp`):

```sh
cargo run -p dash-mcp -- validate path/to/dashboard.qmd --init-sql seed.sql
cargo run -p dash-mcp -- snapshot path/to/dashboard.qmd --init-sql seed.sql
cargo run -p dash-mcp -- preview path/to/dashboard.qmd 127.0.0.1:8080 --init-sql seed.sql
cargo run -p dash-mcp -- studio path/to/dashboard.qmd   # or a project directory; prints http://127.0.0.1:8765/
cargo run -p dash-mcp -- mcp        # stdio MCP server for AI clients
cargo run -p dash-mcp -- skill      # print the bundled authoring Skill

cargo run -p dash-lsp -- --help     # LSP server for editors (q2dash-lsp)
```

See [docs/mcp.md](docs/mcp.md) for MCP client configuration, tool reference,
schema snapshots and the authoring workflow.

Test the client-side WASM selection runtime in Node (uses `ggsql-wasm` from
npm):

```sh
cd crates/dash-wasm
npm install
npm test   # builds dash_wasm.wasm, runs ggsql-wasm + DOM binding tests
npm run build:assets   # writes target/dash-assets for the browser
```

Generate and test the direct-binding Shiny apps (R via extendr, Python via
PyO3):

```sh
# on Alpine/musl only: RUSTFLAGS='-C target-feature=-crt-static'
cargo build -p dash-r
cargo build -p dash-python
cargo run -p dash-shiny --example generate_retail
cargo run -p dash-shiny --example generate_retail_python
Rscript -e 'shiny::runApp("target/shiny-retail", port = 8080, launch.browser = FALSE)'
Rscript crates/dash-shiny/tests/shiny_server_test.R target/shiny-retail
python3 -m shiny run target/shiny-retail-py/app.py
python3 crates/dash-shiny/tests/shiny_python_test.py target/shiny-retail-py
```

Serve the browser WASM-client demo (hybrid: selection clicks stay local in
WASM, parameter changes refresh via the server):

```sh
cargo run -p dash-serve --example serve_retail -- 127.0.0.1:8080 --wasm
# open http://127.0.0.1:8080
```

The first build takes a few minutes (`pampa`, `ggsql` and their dependencies);
afterwards it is incremental.

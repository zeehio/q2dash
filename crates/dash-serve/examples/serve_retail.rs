//! Serve the retail example as an interactive dashboard.
//!
//! Server-backed mode (default):
//!   cargo run -p dash-serve --example serve_retail -- 127.0.0.1:8080
//!
//! Client-side WASM mode (assets must be built first):
//!   (cd crates/dash-wasm && npm install && npm run build:wasm && npm run build:assets)
//!   cargo run -p dash-serve --example serve_retail -- 127.0.0.1:8080 --wasm
//!
//! In server mode inputs and table-cell selection clicks post to `/api/state`.
//! In `--wasm` mode the page loads dash-wasm + ggsql-wasm: selection clicks
//! re-render plots/tables/KPIs entirely in the browser, while parameter
//! changes post to `/api/state` so the server can refresh warehouse scope.

use std::path::PathBuf;

use dash_q2_adapter::parse_dashboard;
use dash_render::RenderOptions;
use dash_semantics::validate;
use dash_serve::{DashboardApp, serve, serve_with_assets};
use ggsql::reader::{Reader, SqliteReader};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let qmd_path = root.join("examples/retail.qmd");
    let source = std::fs::read_to_string(&qmd_path)?;
    let dashboard = parse_dashboard(&source)?;
    let report = validate(&dashboard);
    if !report.is_valid() {
        for diagnostic in &report.diagnostics {
            eprintln!(
                "{:?} {}: {}",
                diagnostic.severity, diagnostic.path, diagnostic.message
            );
        }
        return Err("dashboard validation failed".into());
    }

    let reader = SqliteReader::from_connection_string("sqlite://:memory:")?;
    reader.execute_sql(
        "CREATE TABLE fct_orders (week TEXT, region TEXT, category TEXT, order_id TEXT, revenue REAL)",
    )?;
    reader.execute_sql(
        "INSERT INTO fct_orders VALUES
         ('2026-01-05','North','A','o1',100),
         ('2026-01-05','North','B','o2',50),
         ('2026-01-12','North','A','o3',200),
         ('2026-01-12','South','A','o4',75),
         ('2026-01-19','South','B','o5',125)",
    )?;

    let mut addr = "127.0.0.1:8080".to_string();
    let mut wasm = false;
    for arg in std::env::args().skip(1) {
        if arg == "--wasm" {
            wasm = true;
        } else {
            addr = arg;
        }
    }

    if wasm {
        let assets = root.join("target/dash-assets");
        if !assets.is_dir() {
            return Err(format!(
                "missing browser assets at {}; run `npm install && npm run build:wasm && npm run build:assets` in crates/dash-wasm",
                assets.display()
            )
            .into());
        }
        let options = RenderOptions {
            interactive: true,
            client_assets: Some("/assets".into()),
            ..Default::default()
        };
        let app = DashboardApp::with_options(dashboard, reader, options)?;
        println!(
            "Serving hybrid WASM-client dashboard (selections local, parameters via server) on http://{addr}"
        );
        serve_with_assets(app, &addr, Some(assets))?;
    } else {
        let app = DashboardApp::new(dashboard, reader)?;
        println!("Serving server-interactive dashboard on http://{addr}");
        serve(app, &addr)?;
    }
    Ok(())
}

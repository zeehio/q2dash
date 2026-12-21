//! Serve the retail example as an interactive dashboard.
//!
//! Run with:
//!   cargo run -p dash-serve --example serve_retail -- 127.0.0.1:8080
//!
//! Inputs and table-cell selection clicks talk to `POST /api/state`; the
//! Rust server keeps the session runtime, cache and extracts.

use std::path::PathBuf;

use dash_q2_adapter::parse_dashboard;
use dash_semantics::validate;
use dash_serve::{DashboardApp, serve};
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

    let addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:8080".to_string());
    let app = DashboardApp::new(dashboard, reader)?;
    println!("Serving on http://{addr}");
    serve(app, &addr)?;
    Ok(())
}

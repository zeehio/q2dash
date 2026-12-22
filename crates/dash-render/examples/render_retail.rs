//! Render a dashboard QMD with an in-memory SQLite sample dataset.
//!
//! Run with:
//!   cargo run -p dash-render --example render_retail
//!   cargo run -p dash-render --example render_retail -- examples/retail_multi/dashboard.qmd examples/retail_multi/dashboard.html

use std::path::PathBuf;

use dash_exec::dialect_for_reader;
use dash_q2_adapter::parse_dashboard_file;
use dash_render::{RenderOptions, load_brand_file, render_dashboard_with_options};
use dash_runtime::Runtime;
use dash_schema::validate_all;
use ggsql::reader::{Reader, SqliteReader};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut args = std::env::args().skip(1);
    let qmd_path = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("examples/retail.qmd"));
    let html_path = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| qmd_path.with_extension("html"));
    let dashboard = parse_dashboard_file(&qmd_path)?;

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

    let report = validate_all(&dashboard, &reader);
    if !report.is_valid() {
        for diagnostic in &report.diagnostics {
            eprintln!(
                "{:?} {}: {}",
                diagnostic.severity, diagnostic.path, diagnostic.message
            );
        }
        return Err("dashboard validation failed".into());
    }

    let runtime = Runtime::new(dashboard.clone()).with_dialect(dialect_for_reader(&reader));
    let brand = load_brand_file(
        &qmd_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("_brand.yml"),
    )
    .ok()
    .flatten();
    let html = render_dashboard_with_options(
        &dashboard,
        &runtime,
        &reader,
        &RenderOptions {
            debug_plan: true,
            brand,
            ..Default::default()
        },
    )?;
    std::fs::write(&html_path, html)?;
    println!("Wrote {}", html_path.display());
    Ok(())
}

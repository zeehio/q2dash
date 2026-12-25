//! Render any dashboard QMD using the ggsql URI declared in its `sources`.
//!
//! Usage:
//!   cargo run -p dash-render --example render_qmd -- path/to/dashboard.qmd [output.html] [--init-sql setup.sql]
//!
//! Examples:
//!   # any ggsql-supported source (SQLite, Databricks, PostgreSQL, Snowflake, ...)
//!   cargo run -p dash-render --example render_qmd -- my_dashboard.qmd my_dashboard.html
//!   # in-memory SQLite demo needs schema/seed SQL
//!   cargo run -p dash-render --example render_qmd -- examples/retail_multi/dashboard.qmd examples/retail_multi/dashboard.html --init-sql target/retail-init.sql

use std::fs;
use std::path::PathBuf;

use dash_exec::{dialect_for_reader, open_dashboard_reader};
use dash_q2_adapter::parse_dashboard_file;
use dash_render::{RenderOptions, load_brand_file, render_dashboard_with_options};
use dash_runtime::Runtime;
use dash_schema::validate_all;
use ggsql::reader::Reader;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut qmd_path: Option<PathBuf> = None;
    let mut output_path: Option<PathBuf> = None;
    let mut init_sql: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--init-sql" => init_sql = args.next().map(PathBuf::from),
            other if qmd_path.is_none() => qmd_path = Some(PathBuf::from(other)),
            other if output_path.is_none() => output_path = Some(PathBuf::from(other)),
            other => return Err(format!("unexpected argument: {other}").into()),
        }
    }
    let qmd_path =
        qmd_path.ok_or("usage: render_qmd <dashboard.qmd> [output.html] [--init-sql setup.sql]")?;

    let dashboard = parse_dashboard_file(&qmd_path)?;
    let reader = open_dashboard_reader(&dashboard)?;
    if let Some(init_sql) = init_sql {
        let sql = fs::read_to_string(&init_sql)?;
        for statement in sql.split(';') {
            let statement = statement.trim();
            if !statement.is_empty() {
                reader.execute_sql(statement)?;
            }
        }
    }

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
            base_dir: Some(
                qmd_path
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .to_path_buf(),
            ),
            ..Default::default()
        },
    )?;
    let output_path = output_path.unwrap_or_else(|| qmd_path.with_extension("html"));
    fs::write(&output_path, html)?;
    println!("Wrote {}", output_path.display());
    Ok(())
}

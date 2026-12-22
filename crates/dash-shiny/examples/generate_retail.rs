//! Generate a real Shiny for R app using direct extendr bindings for the
//! retail example.
//!
//! Build the native binding library and generate the app:
//!   RUSTFLAGS='-C target-feature=-crt-static' cargo build -p dash-r   # only needed on musl
//!   cargo run -p dash-shiny --example generate_retail
//!   Rscript -e 'shiny::runApp("target/shiny-retail", port = 8080, launch.browser = FALSE)'
//!
//! The `RUSTFLAGS` workaround is only for the Alpine/musl development phone;
//! on glibc Linux and macOS `cargo build -p dash-r` produces a loadable cdylib
//! directly.

use std::path::PathBuf;

use dash_q2_adapter::parse_dashboard;
use dash_semantics::validate;
use dash_shiny::{ShinyTargetOptions, generate_shiny_app};

const INIT_SQL: &str = r#"
CREATE TABLE fct_orders (week TEXT, region TEXT, category TEXT, order_id TEXT, revenue REAL);
INSERT INTO fct_orders VALUES
  ('2026-01-05','North','A','o1',100),
  ('2026-01-05','North','B','o2',50),
  ('2026-01-12','North','A','o3',200),
  ('2026-01-12','South','A','o4',75),
  ('2026-01-19','South','B','o5',125);
"#;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = std::fs::read_to_string(root.join("examples/retail.qmd"))?;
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

    let native_library = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target/debug/libdash_r.so"));
    if !native_library.is_file() {
        return Err(format!(
            "missing native binding library {}; run `cargo build -p dash-r` first (on musl use RUSTFLAGS='-C target-feature=-crt-static')",
            native_library.display()
        )
        .into());
    }

    let init_sql = root.join("target/retail-init.sql");
    std::fs::create_dir_all(root.join("target"))?;
    std::fs::write(&init_sql, INIT_SQL)?;

    let app_dir = root.join("target/shiny-retail");
    let _ = std::fs::remove_dir_all(&app_dir);
    let app_r = generate_shiny_app(
        &dashboard,
        &ShinyTargetOptions {
            native_library,
            init_sql: Some(init_sql),
            title: None,
        },
        &app_dir,
    )?;
    println!("Generated {}", app_r.display());
    println!(
        "Run with: Rscript -e 'shiny::runApp(\"{}\", port = 8080, launch.browser = FALSE)'",
        app_dir.display()
    );
    Ok(())
}

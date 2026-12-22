//! Live preview for the multi-file retail example.
//!
//!   cargo run -p dash-serve --example preview_retail -- 127.0.0.1:8080
//!
//! Edit `examples/retail_multi/dashboard.qmd` or any file under
//! `examples/shared/` and the browser reloads automatically. Validation errors
//! keep the last good render on screen with a diagnostic overlay.

use std::path::PathBuf;

use dash_serve::{PreviewConfig, serve_preview};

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
    let init_sql = root.join("target/retail-preview-init.sql");
    std::fs::create_dir_all(root.join("target"))?;
    std::fs::write(&init_sql, INIT_SQL)?;
    let qmd = root.join("examples/retail_multi/dashboard.qmd");
    let bind = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:8080".to_string());
    let mut config = PreviewConfig::new(qmd)
        .with_init_sql(init_sql)
        .with_bind(bind);
    let assets = root.join("target/dash-assets");
    if assets.is_dir() {
        config = config.with_assets(assets);
    }
    serve_preview(config)?;
    Ok(())
}

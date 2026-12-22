//! Live preview a dashboard QMD: watches the dashboard and referenced files,
//! reloads on change and pushes reload/diagnostic events over SSE.
//!
//! Usage:
//!   cargo run -p dash-serve --example preview -- path/to/dashboard.qmd \
//!     [127.0.0.1:8080] [--init-sql seed.sql] [--assets target/dash-assets]
//!
//! For the in-memory SQLite retail example:
//!   cargo run -p dash-serve --example preview_retail

use std::path::PathBuf;
use std::time::Duration;

use dash_serve::{PreviewConfig, serve_preview};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let Some(qmd) = args.next() else {
        return Err(
            "usage: preview <dashboard.qmd> [addr] [--init-sql file] [--assets dir]".into(),
        );
    };
    let mut config = PreviewConfig::new(PathBuf::from(qmd));
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--init-sql" => {
                let Some(path) = args.next() else {
                    return Err("--init-sql needs a file".into());
                };
                config = config.with_init_sql(PathBuf::from(path));
            }
            "--assets" => {
                let Some(path) = args.next() else {
                    return Err("--assets needs a directory".into());
                };
                config = config.with_assets(PathBuf::from(path));
            }
            "--debounce-ms" => {
                let Some(ms) = args.next() else {
                    return Err("--debounce-ms needs a number".into());
                };
                config = config.with_debounce(Duration::from_millis(ms.parse()?));
            }
            other if !other.starts_with("--") => config = config.with_bind(other),
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }
    serve_preview(config)?;
    Ok(())
}

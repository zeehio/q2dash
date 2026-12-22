use std::path::PathBuf;
use std::process::ExitCode;

use dash_lsp::{ServerOptions, run_server};

const USAGE: &str = r#"q2dash-lsp — Language Server Protocol server for q2dash dashboards

USAGE:
  q2dash-lsp [--init-sql FILE]

Speaks LSP over stdin/stdout (Content-Length framed JSON-RPC). Configure your
editor's LSP client to launch it for .qmd dashboard files.

OPTIONS:
  --init-sql FILE   SQL executed on each validation (for in-memory SQLite demos)
  --help, -h        Show this help
  --version         Print the version
"#;

fn main() -> ExitCode {
    let mut init_sql: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--init-sql" => {
                let Some(path) = args.next() else {
                    eprintln!("q2dash-lsp: --init-sql needs a file");
                    return ExitCode::from(2);
                };
                init_sql = Some(PathBuf::from(path));
            }
            "--help" | "-h" => {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            "--version" => {
                println!("q2dash-lsp {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("q2dash-lsp: unknown argument {other:?}\n\n{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    match run_server(ServerOptions { init_sql }) {
        Ok(code) => ExitCode::from(code as u8),
        Err(err) => {
            eprintln!("q2dash-lsp: {err}");
            ExitCode::from(1)
        }
    }
}

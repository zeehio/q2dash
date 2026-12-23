//! `q2dash` command-line interface: the same tool core as the MCP server,
//! plus `preview` (live-reload server) and `skill` (bundled authoring Skill).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use dash_serve::{PreviewConfig, serve_preview};
use serde_json::Value;

use crate::{mcp, tools};

const SKILL_NAME: &str = "q2dash-dashboard";
const SKILL_SOURCE: &str = include_str!("../../../skills/q2dash-dashboard/SKILL.md");

pub const USAGE: &str = r#"q2dash — declarative dashboard authoring tools, MCP server and live preview

USAGE:
  q2dash mcp
      Run the local stdio Model Context Protocol server (for AI clients).

  q2dash validate <dashboard.qmd> [--init-sql FILE] [--source NAME] [--json]
      Validate static semantics + schema probes (live, or cached schema snapshot).
      Exit code 0 when valid, 1 when invalid.

  q2dash describe <dashboard.qmd>
      Summarize frontmatter declarations and layout components (JSON).

  q2dash render <dashboard.qmd> [--output FILE] [--init-sql FILE] [--source NAME] [--debug-plan]
      Validate and render static HTML (default: <dir>/.q2dash/renders/<stem>.html).

  q2dash export <dashboard.qmd> [--output FILE] [--init-sql FILE] [--source NAME]
      Validate and export one self-contained interactive HTML file (embedded
      runtime + source tables; works offline in a browser; default:
      <dir>/.q2dash/exports/<stem>.html).

  q2dash plan <dashboard.qmd> [--init-sql FILE] [--source NAME]
      Run the initial evaluation and print the planner explanation/placements.

  q2dash sources <dashboard.qmd> [--source NAME] [--init-sql FILE] [--limit N]
      Inspect a source and list its tables (live or cached snapshot).

  q2dash describe-table <dashboard.qmd> <table> [--source NAME] [--catalog C] [--schema S] [--init-sql FILE]
      Show a table's columns (live or cached snapshot).

  q2dash snapshot <dashboard.qmd> [--source NAME] [--output FILE] [--catalog C] [--schema S] [--init-sql FILE]
      Capture the live source schema into .q2dash/schema/<source>.json.

  q2dash choices <dashboard.qmd> <param> [--query TEXT] [--source NAME] [--init-sql FILE]
      Run a search_select parameter's choices query against the live source.

  q2dash preview <dashboard.qmd> [ADDR] [--init-sql FILE] [--assets DIR] [--debounce-ms N]
      Serve a live-reloading preview (file watcher + SSE reload/diagnostics).

  q2dash studio <dashboard.qmd|project-dir> [ADDR]
      Open the local graphical dashboard studio (browser SPA + Rust backend).
      ADDR defaults to 127.0.0.1:8765.

  q2dash skill [--install DIR]
      Print the bundled authoring Skill, or install it into DIR/q2dash-dashboard/SKILL.md.

  q2dash help | --help | -h
      Show this help.
"#;

struct ParsedArgs {
    positionals: Vec<String>,
    values: BTreeMap<String, String>,
    flags: BTreeSet<String>,
}

fn parse_args(
    args: Vec<String>,
    value_options: &[&str],
    bool_options: &[&str],
) -> Result<ParsedArgs, String> {
    let mut parsed = ParsedArgs {
        positionals: Vec::new(),
        values: BTreeMap::new(),
        flags: BTreeSet::new(),
    };
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if !arg.starts_with("--") {
            parsed.positionals.push(arg);
            continue;
        }
        let trimmed = arg.trim_start_matches("--");
        let (name, inline_value) = match trimmed.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (trimmed, None),
        };
        if value_options.contains(&name) {
            let value = match inline_value {
                Some(value) => value,
                None => iter
                    .next()
                    .ok_or_else(|| format!("option --{name} requires a value"))?,
            };
            parsed.values.insert(name.to_string(), value);
        } else if bool_options.contains(&name) {
            if inline_value.is_some() {
                return Err(format!("option --{name} does not take a value"));
            }
            parsed.flags.insert(name.to_string());
        } else {
            return Err(format!("unknown option --{name}"));
        }
    }
    Ok(parsed)
}

fn print_json(value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|err| format!("could not serialize result: {err}"))?;
    println!("{text}");
    Ok(())
}

fn value_opt<'a>(parsed: &'a ParsedArgs, name: &str) -> Option<&'a str> {
    parsed.values.get(name).map(String::as_str)
}

fn path_opt<'a>(parsed: &'a ParsedArgs, name: &str) -> Option<&'a Path> {
    parsed.values.get(name).map(Path::new)
}

fn ok_status(value: &Value) -> bool {
    value.get("ok").and_then(Value::as_bool).unwrap_or(false)
}

fn command_validate(args: Vec<String>) -> Result<i32, String> {
    let parsed = parse_args(args, &["init-sql", "source"], &["json"])?;
    let Some(path) = parsed.positionals.first() else {
        return Err("validate requires <dashboard.qmd>".to_string());
    };
    if parsed.positionals.len() > 1 {
        return Err("validate accepts a single dashboard path".to_string());
    }
    let result = tools::validate_dashboard(
        Path::new(path),
        path_opt(&parsed, "init-sql"),
        value_opt(&parsed, "source"),
    )?;
    if parsed.flags.contains("json") {
        print_json(&result)?;
    } else {
        let text = result.get("text").and_then(Value::as_str).unwrap_or("");
        if !text.trim().is_empty() {
            println!("{}", text.trim_end());
        }
        let status = result
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let valid = result
            .get("valid")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let complete = result
            .get("complete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let errors = result.get("errors").and_then(Value::as_u64).unwrap_or(0);
        let warnings = result.get("warnings").and_then(Value::as_u64).unwrap_or(0);
        println!(
            "status: {status}; valid: {valid}; complete: {complete}; errors: {errors}; warnings: {warnings}"
        );
        if let Some(message) = result
            .get("schema")
            .and_then(|schema| schema.get("message"))
            .and_then(Value::as_str)
        {
            eprintln!("note: {message}");
        }
    }
    Ok(
        if result
            .get("valid")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            0
        } else {
            1
        },
    )
}

fn command_describe(args: Vec<String>) -> Result<i32, String> {
    let parsed = parse_args(args, &[], &[])?;
    let Some(path) = parsed.positionals.first() else {
        return Err("describe requires <dashboard.qmd>".to_string());
    };
    let result = tools::describe_dashboard(Path::new(path))?;
    print_json(&result)?;
    Ok(0)
}

fn command_render(args: Vec<String>) -> Result<i32, String> {
    let parsed = parse_args(args, &["output", "init-sql", "source"], &["debug-plan"])?;
    let Some(path) = parsed.positionals.first() else {
        return Err("render requires <dashboard.qmd>".to_string());
    };
    let result = tools::render_dashboard(
        Path::new(path),
        path_opt(&parsed, "output"),
        path_opt(&parsed, "init-sql"),
        parsed.flags.contains("debug-plan"),
        value_opt(&parsed, "source"),
    )?;
    let ok = ok_status(&result);
    print_json(&result)?;
    Ok(if ok { 0 } else { 1 })
}

fn command_export(args: Vec<String>) -> Result<i32, String> {
    let parsed = parse_args(args, &["output", "init-sql", "source"], &[])?;
    let Some(path) = parsed.positionals.first() else {
        return Err("export requires <dashboard.qmd>".to_string());
    };
    if parsed.positionals.len() > 1 {
        return Err("export accepts a single dashboard path".to_string());
    }
    let result = crate::standalone::export_dashboard(
        Path::new(path),
        path_opt(&parsed, "output"),
        path_opt(&parsed, "init-sql"),
        value_opt(&parsed, "source"),
    )?;
    let ok = ok_status(&result);
    print_json(&result)?;
    Ok(if ok { 0 } else { 1 })
}

fn command_plan(args: Vec<String>) -> Result<i32, String> {
    let parsed = parse_args(args, &["init-sql", "source"], &[])?;
    let Some(path) = parsed.positionals.first() else {
        return Err("plan requires <dashboard.qmd>".to_string());
    };
    let result = tools::plan_dashboard(
        Path::new(path),
        path_opt(&parsed, "init-sql"),
        value_opt(&parsed, "source"),
    )?;
    let ok = ok_status(&result);
    print_json(&result)?;
    Ok(if ok { 0 } else { 1 })
}

fn command_sources(args: Vec<String>) -> Result<i32, String> {
    let parsed = parse_args(args, &["source", "init-sql", "limit"], &[])?;
    let Some(path) = parsed.positionals.first() else {
        return Err("sources requires <dashboard.qmd>".to_string());
    };
    let limit = match value_opt(&parsed, "limit") {
        Some(raw) => Some(
            raw.parse::<usize>()
                .map_err(|_| format!("invalid --limit value {raw:?}"))?,
        ),
        None => None,
    };
    let result = tools::describe_source(
        Path::new(path),
        value_opt(&parsed, "source"),
        path_opt(&parsed, "init-sql"),
        limit,
    )?;
    let ok = ok_status(&result);
    print_json(&result)?;
    Ok(if ok { 0 } else { 1 })
}

fn command_describe_table(args: Vec<String>) -> Result<i32, String> {
    let parsed = parse_args(args, &["source", "catalog", "schema", "init-sql"], &[])?;
    if parsed.positionals.len() < 2 {
        return Err("describe-table requires <dashboard.qmd> <table>".to_string());
    }
    let result = tools::describe_table(
        Path::new(&parsed.positionals[0]),
        &parsed.positionals[1],
        value_opt(&parsed, "source"),
        value_opt(&parsed, "catalog"),
        value_opt(&parsed, "schema"),
        path_opt(&parsed, "init-sql"),
    )?;
    let ok = ok_status(&result);
    print_json(&result)?;
    Ok(if ok { 0 } else { 1 })
}

fn command_snapshot(args: Vec<String>) -> Result<i32, String> {
    let parsed = parse_args(
        args,
        &["source", "output", "catalog", "schema", "init-sql"],
        &[],
    )?;
    let Some(path) = parsed.positionals.first() else {
        return Err("snapshot requires <dashboard.qmd>".to_string());
    };
    let result = tools::capture_schema_snapshot(
        Path::new(path),
        value_opt(&parsed, "source"),
        path_opt(&parsed, "output"),
        value_opt(&parsed, "catalog"),
        value_opt(&parsed, "schema"),
        path_opt(&parsed, "init-sql"),
    )?;
    let ok = ok_status(&result);
    print_json(&result)?;
    Ok(if ok { 0 } else { 1 })
}

fn command_choices(args: Vec<String>) -> Result<i32, String> {
    let parsed = parse_args(args, &["query", "source", "init-sql"], &[])?;
    if parsed.positionals.len() < 2 {
        return Err("choices requires <dashboard.qmd> <param>".to_string());
    }
    let result = tools::search_choices(
        Path::new(&parsed.positionals[0]),
        &parsed.positionals[1],
        value_opt(&parsed, "query"),
        value_opt(&parsed, "source"),
        path_opt(&parsed, "init-sql"),
    )?;
    let ok = ok_status(&result);
    print_json(&result)?;
    Ok(if ok { 0 } else { 1 })
}

fn command_preview(args: Vec<String>) -> Result<i32, String> {
    let parsed = parse_args(args, &["init-sql", "assets", "debounce-ms"], &[])?;
    let Some(path) = parsed.positionals.first() else {
        return Err("preview requires <dashboard.qmd>".to_string());
    };
    let mut config = PreviewConfig::new(PathBuf::from(path));
    if let Some(addr) = parsed.positionals.get(1) {
        config = config.with_bind(addr.clone());
    }
    if let Some(init_sql) = path_opt(&parsed, "init-sql") {
        config = config.with_init_sql(init_sql.to_path_buf());
    }
    if let Some(assets) = path_opt(&parsed, "assets") {
        config = config.with_assets(assets.to_path_buf());
    }
    if let Some(ms) = value_opt(&parsed, "debounce-ms") {
        let ms: u64 = ms
            .parse()
            .map_err(|_| format!("invalid --debounce-ms value {ms:?}"))?;
        config = config.with_debounce(Duration::from_millis(ms));
    }
    serve_preview(config).map_err(|err| err.to_string())?;
    Ok(0)
}

fn command_studio(args: Vec<String>) -> Result<i32, String> {
    let parsed = parse_args(args, &[], &[])?;
    let Some(path) = parsed.positionals.first() else {
        return Err("studio requires <dashboard.qmd|project-dir>".to_string());
    };
    if parsed.positionals.len() > 2 {
        return Err("studio accepts a target path and an optional bind address".to_string());
    }
    let mut config = dash_studio::StudioConfig::new(PathBuf::from(path));
    if let Some(addr) = parsed.positionals.get(1) {
        config = config.with_bind(addr.clone());
    }
    dash_studio::serve_studio(config).map_err(|err| err.to_string())?;
    Ok(0)
}

fn command_skill(args: Vec<String>) -> Result<i32, String> {
    let parsed = parse_args(args, &["install"], &[])?;
    match value_opt(&parsed, "install") {
        Some(dir) => {
            let target_dir = Path::new(dir).join(SKILL_NAME);
            fs::create_dir_all(&target_dir)
                .map_err(|err| format!("could not create {}: {err}", target_dir.display()))?;
            let target = target_dir.join("SKILL.md");
            fs::write(&target, SKILL_SOURCE)
                .map_err(|err| format!("could not write {}: {err}", target.display()))?;
            println!("Installed Skill to {}", target.display());
        }
        None => print!("{SKILL_SOURCE}"),
    }
    Ok(0)
}

/// Run the CLI with arguments (without the program name) and return an exit
/// code.
pub fn run(args: Vec<String>) -> i32 {
    let Some(command) = args.first().cloned() else {
        eprint!("{USAGE}");
        return 2;
    };
    let rest = args[1..].to_vec();
    let result = match command.as_str() {
        "help" | "--help" | "-h" => {
            print!("{USAGE}");
            Ok(0)
        }
        "mcp" => mcp::serve_stdio().map(|()| 0),
        "validate" => command_validate(rest),
        "describe" => command_describe(rest),
        "render" => command_render(rest),
        "export" => command_export(rest),
        "plan" => command_plan(rest),
        "sources" => command_sources(rest),
        "describe-table" => command_describe_table(rest),
        "snapshot" => command_snapshot(rest),
        "choices" => command_choices(rest),
        "preview" => command_preview(rest),
        "studio" => command_studio(rest),
        "skill" => command_skill(rest),
        other => Err(format!("unknown command {other:?}\n\n{USAGE}")),
    };
    match result {
        Ok(code) => code,
        Err(message) => {
            eprintln!("error: {message}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_handles_inline_and_separate_values() {
        let parsed = parse_args(
            vec![
                "dashboard.qmd".into(),
                "--init-sql".into(),
                "seed.sql".into(),
                "--source=warehouse".into(),
                "--json".into(),
            ],
            &["init-sql", "source"],
            &["json"],
        )
        .unwrap();
        assert_eq!(parsed.positionals, vec!["dashboard.qmd".to_string()]);
        assert_eq!(
            parsed.values.get("init-sql").map(String::as_str),
            Some("seed.sql")
        );
        assert_eq!(
            parsed.values.get("source").map(String::as_str),
            Some("warehouse")
        );
        assert!(parsed.flags.contains("json"));
    }

    #[test]
    fn parse_args_rejects_unknown_options_and_missing_values() {
        assert!(parse_args(vec!["--nope".into()], &[], &[]).is_err());
        assert!(parse_args(vec!["--source".into()], &["source"], &[]).is_err());
        assert!(parse_args(vec!["--json=1".into()], &[], &["json"]).is_err());
    }
}

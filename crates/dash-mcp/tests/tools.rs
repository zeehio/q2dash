//! End-to-end tests for the shared tool core (used by CLI and MCP).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use dash_mcp::tools;
use serde_json::Value;

const INIT_SQL: &str = "CREATE TABLE fct_orders (week TEXT, region TEXT, revenue REAL);\n\
INSERT INTO fct_orders VALUES ('2026-01-05', 'North', 100), ('2026-01-12', 'South', 75);\n";

fn dashboard_source(source_yaml: &str, model_sql: &str) -> String {
    format!(
        r#"---
title: "MCP Test"
sources:
{source_yaml}
dimensions:
  region: {{ from: "region" }}
params:
  region:
    type: select
    choices: [all, North, South]
    default: all
  region_search:
    type: search_select
    from: "SELECT DISTINCT region FROM fct_orders WHERE lower(region) LIKE '%' || lower({{{{search.q}}}}) || '%' ORDER BY region LIMIT {{{{search.limit}}}}"
    limit: 5
    min_chars: 1
    default: North
selections:
  region_pick:
    from: trend
    on: click
    dimensions: [region]
models:
  sales:
    sql: "{model_sql}"
    filter_by: [region_pick]
metrics:
  revenue:
    model: sales
    expr: "sum(revenue)"
    format: usd
    label: Revenue
---

## Row

::: {{.kpi metric="revenue" title="Revenue"}}
:::

```{{ggsql}}
#| id: trend
#| title: "Revenue by region"
SELECT region, SUM(revenue) AS revenue FROM {{{{models.sales}}}} GROUP BY region
VISUALISE region AS x, revenue AS y DRAW bar
```
"#
    )
}

const GOOD_SQL: &str = "SELECT week, region, revenue FROM fct_orders WHERE ({{params.region}} = 'all' OR region = {{params.region}})";
const BAD_SQL: &str = "SELECT week, region, missing_column AS revenue FROM fct_orders";

struct Project {
    dir: PathBuf,
    init_sql: PathBuf,
    local_qmd: PathBuf,
    warehouse_live_qmd: PathBuf,
    warehouse_remote_qmd: PathBuf,
    broken_qmd: PathBuf,
}

impl Project {
    fn new(label: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let dir = std::env::temp_dir().join(format!(
            "q2dash-mcp-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let init_sql = dir.join("init.sql");
        fs::write(&init_sql, INIT_SQL).unwrap();
        let local_yaml = "  local: { ggsql_uri: \"sqlite://:memory:\" }";
        let warehouse_live_yaml = "  warehouse: { ggsql_uri: \"sqlite://:memory:\" }";
        let warehouse_remote_yaml = "  warehouse: { ggsql_uri: \"databricks://token:${Q2_DASH_TEST_UNSET_TOKEN}@example.invalid/sql/1.0/warehouses/abc?catalog=main&schema=retail\" }";
        let local_qmd = dir.join("local.qmd");
        let warehouse_live_qmd = dir.join("warehouse_live.qmd");
        let warehouse_remote_qmd = dir.join("warehouse_remote.qmd");
        let broken_qmd = dir.join("broken.qmd");
        fs::write(&local_qmd, dashboard_source(local_yaml, GOOD_SQL)).unwrap();
        fs::write(
            &warehouse_live_qmd,
            dashboard_source(warehouse_live_yaml, GOOD_SQL),
        )
        .unwrap();
        fs::write(
            &warehouse_remote_qmd,
            dashboard_source(warehouse_remote_yaml, GOOD_SQL),
        )
        .unwrap();
        fs::write(&broken_qmd, dashboard_source(local_yaml, BAD_SQL)).unwrap();
        Self {
            dir,
            init_sql,
            local_qmd,
            warehouse_live_qmd,
            warehouse_remote_qmd,
            broken_qmd,
        }
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn describe_dashboard_summarizes_declarations_and_components() {
    let project = Project::new("describe");
    let result = tools::describe_dashboard(&project.local_qmd).unwrap();
    assert_eq!(result["ok"], true);
    assert_eq!(result["title"], "MCP Test");
    assert_eq!(result["sources"][0]["name"], "local");
    assert_eq!(result["sources"][0]["ggsql_uri"], "sqlite://:memory:");
    assert_eq!(result["models"]["sales"]["filter_by"][0], "region_pick");
    assert_eq!(result["selections"]["region_pick"]["from"], "trend");
    assert_eq!(result["params"]["region"]["type"], "select");
    assert!(result["metrics"]["revenue"]["expr"].is_string());
    let components = result["components"].as_array().unwrap();
    assert!(
        components
            .iter()
            .any(|c| c["kind"] == "metric" && c["metric"] == "revenue")
    );
    assert!(
        components
            .iter()
            .any(|c| c["kind"] == "plot" && c["id"] == "trend" && c["query"].is_string())
    );
    assert_eq!(result["static_validation"]["valid"], true);
    // Describing must not create snapshots or renders.
    assert!(!project.dir.join(".q2dash").exists());
}

#[test]
fn validate_live_reports_schema_errors_with_spans() {
    let project = Project::new("validate-live");
    let good =
        tools::validate_dashboard(&project.local_qmd, Some(&project.init_sql), None).unwrap();
    assert_eq!(good["status"], "reachable");
    assert_eq!(good["complete"], true);
    assert_eq!(good["valid"], true, "{good}");
    assert_eq!(good["errors"], 0, "{good}");
    assert_eq!(good["schema"]["mode"], "live");

    let bad =
        tools::validate_dashboard(&project.broken_qmd, Some(&project.init_sql), None).unwrap();
    assert_eq!(bad["status"], "reachable");
    assert_eq!(bad["complete"], true);
    assert_eq!(bad["valid"], false, "{bad}");
    assert!(bad["errors"].as_u64().unwrap() >= 1, "{bad}");
    let diagnostics = bad["diagnostics"].as_array().unwrap();
    assert!(!diagnostics.is_empty());
    let diagnostic = &diagnostics[0];
    assert_eq!(diagnostic["source"], "q2dash");
    assert!(diagnostic["code"].is_string(), "{diagnostic}");
    assert!(
        diagnostic["message"]
            .as_str()
            .unwrap()
            .contains("missing_column"),
        "{diagnostic}"
    );
    assert!(
        diagnostic["range"]["start"]["line"].is_number(),
        "{diagnostic}"
    );
    assert!(
        bad["text"].as_str().unwrap().contains("missing_column"),
        "{bad}"
    );
}

#[test]
fn offline_validation_uses_snapshot_then_reports_unavailable() {
    let project = Project::new("validate-offline");
    // No snapshot yet: live connection fails (unset env placeholder), static
    // validation still runs, status is unavailable and incomplete.
    let unavailable = tools::validate_dashboard(&project.warehouse_remote_qmd, None, None).unwrap();
    assert_eq!(unavailable["status"], "unavailable", "{unavailable}");
    assert_eq!(unavailable["complete"], false);
    assert_eq!(unavailable["valid"], true, "{unavailable}");
    assert_eq!(unavailable["schema"]["snapshot_found"], false);
    let error = unavailable["schema"]["error"].as_str().unwrap();
    assert!(error.contains("Q2_DASH_TEST_UNSET_TOKEN"), "{error}");

    // Capture a snapshot from a live SQLite source named "warehouse".
    let captured = tools::capture_schema_snapshot(
        &project.warehouse_live_qmd,
        None,
        None,
        None,
        None,
        Some(&project.init_sql),
    )
    .unwrap();
    assert_eq!(captured["ok"], true, "{captured}");
    assert_eq!(captured["status"], "reachable");
    let snapshot_path = project.dir.join(".q2dash/schema/warehouse.json");
    assert_eq!(captured["path"], snapshot_path.display().to_string());
    assert_eq!(captured["tables"], 1);
    assert_eq!(captured["columns"], 3);
    let snapshot_text = fs::read_to_string(&snapshot_path).unwrap();
    assert!(snapshot_text.contains("fct_orders"));
    assert!(snapshot_text.contains("\"format\": 2"));
    assert!(!snapshot_text.contains("Q2_DASH_TEST_UNSET_TOKEN"));

    // Remote source is unreachable; validation now falls back to the snapshot.
    let cached = tools::validate_dashboard(&project.warehouse_remote_qmd, None, None).unwrap();
    assert_eq!(cached["status"], "cached", "{cached}");
    assert_eq!(cached["complete"], false);
    assert_eq!(cached["valid"], true, "{cached}");
    assert_eq!(cached["schema"]["mode"], "snapshot");
    assert_eq!(cached["schema"]["tables"], 1);
    assert_eq!(cached["schema"]["snapshot_source"]["name"], "warehouse");
    assert!(cached["schema"]["live_error"].as_str().is_some());

    // A missing column in the snapshot is caught offline.
    let remote_bad = project.dir.join("warehouse_remote_bad.qmd");
    fs::write(
        &remote_bad,
        dashboard_source(
            "  warehouse: { ggsql_uri: \"databricks://token:${Q2_DASH_TEST_UNSET_TOKEN}@example.invalid/sql/1.0/warehouses/abc?catalog=main&schema=retail\" }",
            BAD_SQL,
        ),
    )
    .unwrap();
    let cached_bad = tools::validate_dashboard(&remote_bad, None, None).unwrap();
    assert_eq!(cached_bad["status"], "cached", "{cached_bad}");
    assert_eq!(cached_bad["valid"], false, "{cached_bad}");
    assert!(
        cached_bad["text"]
            .as_str()
            .unwrap()
            .contains("no such column"),
        "{cached_bad}"
    );
}

#[test]
fn describe_source_and_table_fall_back_to_snapshot() {
    let project = Project::new("describe-data");
    let live_source =
        tools::describe_source(&project.local_qmd, None, Some(&project.init_sql), None).unwrap();
    assert_eq!(live_source["status"], "reachable", "{live_source}");
    assert_eq!(live_source["total"], 1);
    assert_eq!(live_source["tables"][0]["name"], "fct_orders");

    let live_table = tools::describe_table(
        &project.local_qmd,
        "fct_orders",
        None,
        None,
        None,
        Some(&project.init_sql),
    )
    .unwrap();
    assert_eq!(live_table["status"], "reachable", "{live_table}");
    assert_eq!(live_table["found"], true);
    let columns: Vec<&str> = live_table["columns"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|column| column["name"].as_str())
        .collect();
    assert_eq!(columns, vec!["week", "region", "revenue"]);

    let missing_table = tools::describe_table(
        &project.local_qmd,
        "nope",
        None,
        None,
        None,
        Some(&project.init_sql),
    )
    .unwrap();
    assert_eq!(missing_table["status"], "reachable");
    assert_eq!(missing_table["found"], false);
    assert_eq!(missing_table["ok"], false);

    // Capture snapshot, then check the remote source uses cached metadata.
    tools::capture_schema_snapshot(
        &project.warehouse_live_qmd,
        None,
        None,
        None,
        None,
        Some(&project.init_sql),
    )
    .unwrap();
    let cached_source =
        tools::describe_source(&project.warehouse_remote_qmd, None, None, None).unwrap();
    assert_eq!(cached_source["status"], "cached", "{cached_source}");
    assert_eq!(cached_source["tables"][0]["name"], "fct_orders");

    let cached_table = tools::describe_table(
        &project.warehouse_remote_qmd,
        "fct_orders",
        None,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(cached_table["status"], "cached", "{cached_table}");
    assert_eq!(cached_table["found"], true);
    assert_eq!(cached_table["ok"], true);
    assert_eq!(cached_table["columns"][0]["name"], "week");
    assert_eq!(cached_table["columns"][0]["data_type"], "TEXT");

    let cached_missing = tools::describe_table(
        &project.warehouse_remote_qmd,
        "nope",
        None,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(cached_missing["status"], "cached");
    assert_eq!(cached_missing["found"], false);
    assert_eq!(cached_missing["available_tables"][0], "fct_orders");

    // Fresh project without snapshot: unknown remote source is unavailable.
    let project2 = Project::new("describe-unavailable");
    let unavailable =
        tools::describe_source(&project2.warehouse_remote_qmd, None, None, None).unwrap();
    assert_eq!(unavailable["status"], "unavailable", "{unavailable}");
    assert_eq!(unavailable["ok"], false);
    let unavailable_table = tools::describe_table(
        &project2.warehouse_remote_qmd,
        "fct_orders",
        None,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(unavailable_table["status"], "unavailable");
    assert_eq!(unavailable_table["found"], false);
}

#[test]
fn export_writes_self_contained_interactive_html_and_reports_unavailable() {
    let project = Project::new("export");
    let output = project.dir.join("out/standalone.html");
    let exported = dash_mcp::standalone::export_dashboard(
        &project.local_qmd,
        Some(&output),
        Some(&project.init_sql),
        None,
    )
    .unwrap();
    assert_eq!(exported["ok"], true, "{exported}");
    assert_eq!(exported["status"], "reachable");
    assert_eq!(exported["output"], output.display().to_string());
    assert_eq!(exported["tables"][0]["name"], "fct_orders");
    assert_eq!(exported["tables"][0]["rows"], 2);
    assert!(
        exported["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning.as_str().unwrap().contains("search_select")),
        "search_select limitation warning missing: {exported}"
    );
    let html = fs::read_to_string(&output).unwrap();
    assert!(html.contains("MCP Test"));
    assert!(html.contains("id=\"dash-source-tables\""));
    assert!(html.contains("fct_orders"));
    assert!(html.contains("North") && html.contains("South"));
    assert!(html.contains("q2dash-asset-dash-wasm"));
    assert!(html.contains("q2dash-asset-ggsql-wasm-bg"));
    assert!(html.contains("q2dash-standalone-style"));
    assert!(!html.contains("__q2dash_standalone_assets__"));
    assert!(!html.contains("id=\"dash-extracts\""));

    // Optional table filter + row cap (used by bounded in-app previews).
    let filtered_output = project.dir.join("out/filtered.html");
    let filtered = dash_mcp::standalone::export_dashboard_with_options(
        &project.local_qmd,
        &dash_mcp::standalone::ExportOptions {
            output: Some(filtered_output.clone()),
            init_sql: Some(project.init_sql.clone()),
            tables: Some(vec!["main.fct_orders".into()]),
            max_rows: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(filtered["ok"], true, "{filtered}");
    assert_eq!(filtered["tables"][0]["rows"], 1);
    assert!(
        filtered["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning.as_str().unwrap().contains("at most 1 rows")),
        "row cap warning missing: {filtered}"
    );
    let empty_tables = dash_mcp::standalone::export_dashboard_with_options(
        &project.local_qmd,
        &dash_mcp::standalone::ExportOptions {
            output: Some(project.dir.join("out/no-tables.html")),
            init_sql: Some(project.init_sql.clone()),
            tables: Some(vec![]),
            max_rows: None,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(empty_tables["ok"], true, "{empty_tables}");
    assert_eq!(empty_tables["tables"].as_array().unwrap().len(), 0);

    // Default output lives under .q2dash/exports next to the QMD.
    let default_export = dash_mcp::standalone::export_dashboard(
        &project.local_qmd,
        None,
        Some(&project.init_sql),
        None,
    )
    .unwrap();
    assert_eq!(
        default_export["output"],
        project
            .dir
            .join(".q2dash/exports/local.html")
            .display()
            .to_string()
    );

    // Invalid dashboard: nothing written, diagnostics returned.
    let broken_output = project.dir.join("out/broken-export.html");
    let broken = dash_mcp::standalone::export_dashboard(
        &project.broken_qmd,
        Some(&broken_output),
        Some(&project.init_sql),
        None,
    )
    .unwrap();
    assert_eq!(broken["ok"], false, "{broken}");
    assert_eq!(broken["status"], "reachable");
    assert_eq!(broken["valid"], false);
    assert!(!broken_output.exists());
    assert!(!broken["diagnostics"].as_array().unwrap().is_empty());

    // Offline source: explicit unavailable status, no file.
    let offline_output = project.dir.join("out/offline-export.html");
    let offline = dash_mcp::standalone::export_dashboard(
        &project.warehouse_remote_qmd,
        Some(&offline_output),
        None,
        None,
    )
    .unwrap();
    assert_eq!(offline["ok"], false);
    assert_eq!(offline["status"], "unavailable", "{offline}");
    assert!(!offline_output.exists());
}

#[test]
fn render_and_plan_work_live_and_report_unavailable_offline() {
    let project = Project::new("render-plan");
    let output = project.dir.join("out/render.html");
    let rendered = tools::render_dashboard(
        &project.local_qmd,
        Some(&output),
        Some(&project.init_sql),
        false,
        None,
    )
    .unwrap();
    assert_eq!(rendered["ok"], true, "{rendered}");
    assert_eq!(rendered["status"], "reachable");
    assert_eq!(rendered["output"], output.display().to_string());
    let html = fs::read_to_string(&output).unwrap();
    assert!(html.contains("MCP Test"));
    assert!(html.contains("$175"), "KPI value missing");

    // Default output lives under .q2dash/renders next to the QMD.
    let default_render = tools::render_dashboard(
        &project.local_qmd,
        None,
        Some(&project.init_sql),
        false,
        None,
    )
    .unwrap();
    assert_eq!(
        default_render["output"],
        project
            .dir
            .join(".q2dash/renders/local.html")
            .display()
            .to_string()
    );

    // Invalid dashboard: nothing written, diagnostics returned.
    let broken_output = project.dir.join("out/broken.html");
    let broken = tools::render_dashboard(
        &project.broken_qmd,
        Some(&broken_output),
        Some(&project.init_sql),
        false,
        None,
    )
    .unwrap();
    assert_eq!(broken["ok"], false, "{broken}");
    assert_eq!(broken["status"], "reachable");
    assert_eq!(broken["valid"], false);
    assert!(!broken_output.exists());
    assert!(!broken["diagnostics"].as_array().unwrap().is_empty());

    // Offline source: explicit unavailable status for render and plan.
    let offline_render = tools::render_dashboard(
        &project.warehouse_remote_qmd,
        Some(&project.dir.join("out/offline.html")),
        None,
        false,
        None,
    )
    .unwrap();
    assert_eq!(offline_render["ok"], false);
    assert_eq!(offline_render["status"], "unavailable", "{offline_render}");
    assert!(!project.dir.join("out/offline.html").exists());

    let plan = tools::plan_dashboard(&project.local_qmd, Some(&project.init_sql), None).unwrap();
    assert_eq!(plan["ok"], true, "{plan}");
    assert_eq!(plan["status"], "reachable");
    assert!(
        plan["explain"].as_str().unwrap().contains("sales"),
        "{plan}"
    );
    assert_eq!(plan["placements"]["sales"], "warehouse");
    assert!(
        plan["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["model"] == "sales")
    );
    assert!(
        plan["cache"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["model"] == "sales")
    );

    let offline_plan = tools::plan_dashboard(&project.warehouse_remote_qmd, None, None).unwrap();
    assert_eq!(offline_plan["ok"], false);
    assert_eq!(offline_plan["status"], "unavailable", "{offline_plan}");
}

#[test]
fn search_choices_runs_search_select_query() {
    let project = Project::new("choices");
    let all = tools::search_choices(
        &project.local_qmd,
        "region_search",
        None,
        None,
        Some(&project.init_sql),
    )
    .unwrap();
    assert_eq!(all["ok"], true, "{all}");
    assert_eq!(all["status"], "reachable");
    let choices: Vec<&str> = all["choices"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(choices, vec!["North", "South"]);

    let filtered = tools::search_choices(
        &project.local_qmd,
        "region_search",
        Some("no"),
        None,
        Some(&project.init_sql),
    )
    .unwrap();
    assert_eq!(filtered["choices"], serde_json::json!(["North"]));

    let unknown = tools::search_choices(
        &project.local_qmd,
        "region",
        None,
        None,
        Some(&project.init_sql),
    );
    assert!(unknown.is_err(), "not a search_select param: {unknown:?}");
}

#[test]
fn snapshot_capture_reports_unavailable_without_source() {
    let project = Project::new("snapshot-offline");
    let result =
        tools::capture_schema_snapshot(&project.warehouse_remote_qmd, None, None, None, None, None)
            .unwrap();
    assert_eq!(result["ok"], false);
    assert_eq!(result["status"], "unavailable", "{result}");
    assert!(!project.dir.join(".q2dash/schema/warehouse.json").exists());
}

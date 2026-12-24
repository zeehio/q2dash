//! Analysis tests for the LSP core: live schema diagnostics, parse errors and
//! cached schema-snapshot fallback.

use std::fs;
use std::path::PathBuf;

use dash_lsp::{WorkerCache, analyze};
use serde_json::json;

const INIT_SQL: &str = "CREATE TABLE fct_orders (week TEXT, region TEXT, revenue REAL);\n\
INSERT INTO fct_orders VALUES ('2026-01-05', 'North', 100);\n";

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "q2dash-lsp-analysis-{label}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn dashboard(source_yaml: &str, model_sql: &str) -> String {
    format!(
        r#"---
title: "Analysis Test"
sources:
{source_yaml}
dimensions:
  region: {{ from: "region" }}
models:
  sales:
    sql: "{model_sql}"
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
"#
    )
}

const LOCAL_SOURCE: &str = "  local: { ggsql_uri: \"sqlite://:memory:\" }";
const GOOD_SQL: &str = "SELECT week, region, revenue FROM fct_orders";
const BAD_SQL: &str = "SELECT week, region, missing_column AS revenue FROM fct_orders";

#[test]
fn live_analysis_returns_schema_metadata_and_diagnostics() {
    let dir = temp_dir("live");
    let path = dir.join("dashboard.qmd");
    let mut cache = WorkerCache::new();
    let uri = format!("file://{}", path.display());

    let good = analyze(
        &uri,
        &path,
        1,
        &dashboard(LOCAL_SOURCE, GOOD_SQL),
        Some(INIT_SQL),
        true,
        &mut cache,
    );
    assert!(good.valid, "diagnostics: {:?}", good.diagnostics);
    assert!(good.complete);
    assert_eq!(good.status, "reachable");
    assert!(good.diagnostics.is_empty());
    assert!(good.dashboard.is_some());
    assert_eq!(good.schema.status, "reachable");
    assert_eq!(good.schema.tables.len(), 1);
    assert_eq!(good.schema.tables[0].name, "fct_orders");
    let columns: Vec<&str> = good.schema.tables[0]
        .columns
        .iter()
        .map(|column| column.name.as_str())
        .collect();
    assert_eq!(columns, vec!["week", "region", "revenue"]);
    let model_columns = good.schema.model_columns.get("sales").unwrap();
    assert_eq!(model_columns, &vec!["week", "region", "revenue"]);

    // Cached schema snapshot path in the worker avoids relisting tables on a
    // non-refresh analysis while still validating against the live source.
    let cached_schema = analyze(
        &uri,
        &path,
        2,
        &dashboard(LOCAL_SOURCE, GOOD_SQL),
        Some(INIT_SQL),
        false,
        &mut cache,
    );
    assert!(cached_schema.valid);
    assert_eq!(cached_schema.schema.tables.len(), 1);

    let bad = analyze(
        &uri,
        &path,
        3,
        &dashboard(LOCAL_SOURCE, BAD_SQL),
        Some(INIT_SQL),
        false,
        &mut cache,
    );
    assert!(!bad.valid);
    assert!(bad.complete);
    assert_eq!(bad.status, "reachable");
    let diagnostic = bad
        .diagnostics
        .iter()
        .find(|diagnostic| diagnostic["code"] == "model_schema_error")
        .unwrap_or_else(|| panic!("missing model_schema_error: {:?}", bad.diagnostics));
    assert_eq!(diagnostic["severity"], 1);
    assert_eq!(diagnostic["source"], "q2dash");
    assert!(
        diagnostic["message"]
            .as_str()
            .unwrap()
            .contains("missing_column"),
        "{diagnostic}"
    );
    assert!(diagnostic["range"]["start"]["line"].as_u64().unwrap() > 0);
    assert!(diagnostic["codeDescription"]["href"].is_string());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn parse_errors_become_file_start_diagnostics() {
    let dir = temp_dir("parse");
    let path = dir.join("broken.qmd");
    let mut cache = WorkerCache::new();
    let result = analyze(
        "file:///tmp/broken.qmd",
        &path,
        1,
        "---\nsources: 42\n---\n",
        None,
        true,
        &mut cache,
    );
    assert!(!result.valid);
    assert!(!result.complete);
    assert!(result.dashboard.is_none());
    assert_eq!(result.diagnostics.len(), 1);
    let diagnostic = &result.diagnostics[0];
    assert_eq!(diagnostic["severity"], 1);
    assert_eq!(diagnostic["source"], "q2dash");
    assert_eq!(diagnostic["range"]["start"]["line"], 0);
    assert!(
        diagnostic["code"].as_str().unwrap().contains("error"),
        "{diagnostic}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unreachable_source_uses_cached_snapshot_then_static_only() {
    let dir = temp_dir("snapshot");
    let path = dir.join("dashboard.qmd");
    let remote = "  warehouse: { ggsql_uri: \"databricks://token:${Q2DASH_LSP_TEST_UNSET_TOKEN}@example.invalid/sql/1.0/warehouses/abc?catalog=main&schema=retail\" }";
    let mut cache = WorkerCache::new();
    let uri = format!("file://{}", path.display());

    // No snapshot: static validation only.
    let static_only = analyze(
        &uri,
        &path,
        1,
        &dashboard(remote, GOOD_SQL),
        None,
        true,
        &mut cache,
    );
    assert!(static_only.valid, "{:?}", static_only.diagnostics);
    assert!(!static_only.complete);
    assert_eq!(static_only.status, "unavailable");
    assert_eq!(static_only.schema.status, "unavailable");
    assert!(static_only.schema.tables.is_empty());

    // Write a schema snapshot; offline analysis now reports cached status.
    let snapshot = json!({
        "format": 2,
        "source": {
            "name": "warehouse",
            "ggsql_uri": "databricks://***@example.invalid/sql/1.0/warehouses/abc?catalog=main&schema=retail",
            "catalog": "main",
            "schema": "retail"
        },
        "captured_at": "2026-12-22T12:00:00Z",
        "tables": [{
            "catalog": "main",
            "schema": "retail",
            "name": "fct_orders",
            "table_type": "BASE TABLE",
            "columns": [
                { "name": "week", "data_type": "DATE" },
                { "name": "region", "data_type": "STRING" },
                { "name": "revenue", "data_type": "DECIMAL(18,2)" }
            ]
        }]
    });
    let snapshot_dir = dir.join(".q2dash/schema");
    fs::create_dir_all(&snapshot_dir).unwrap();
    fs::write(
        snapshot_dir.join("warehouse.json"),
        serde_json::to_string_pretty(&snapshot).unwrap(),
    )
    .unwrap();

    let cached = analyze(
        &uri,
        &path,
        2,
        &dashboard(remote, GOOD_SQL),
        None,
        true,
        &mut cache,
    );
    assert!(cached.valid, "{:?}", cached.diagnostics);
    assert!(!cached.complete);
    assert_eq!(cached.status, "cached");
    assert_eq!(cached.schema.status, "cached");
    assert_eq!(cached.schema.tables.len(), 1);
    assert_eq!(
        cached.schema.tables[0].qualified_name(),
        "retail.fct_orders"
    );
    assert_eq!(
        cached.schema.model_columns.get("sales"),
        Some(&vec![
            "week".to_string(),
            "region".to_string(),
            "revenue".to_string()
        ])
    );

    // Missing columns in the snapshot are reported offline.
    let bad = analyze(
        &uri,
        &path,
        3,
        &dashboard(remote, BAD_SQL),
        None,
        true,
        &mut cache,
    );
    assert!(!bad.valid, "{:?}", bad.diagnostics);
    assert_eq!(bad.status, "cached");
    let diagnostic = bad
        .diagnostics
        .iter()
        .find(|diagnostic| diagnostic["code"] == "model_schema_error")
        .unwrap_or_else(|| panic!("missing model_schema_error: {:?}", bad.diagnostics));
    assert!(
        diagnostic["message"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("no such column"),
        "{diagnostic}"
    );

    let _ = fs::remove_dir_all(&dir);
}

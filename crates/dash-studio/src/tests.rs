use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use dash_ir::LayoutNode;
use dash_ir::grid::{GridPlacement, grid_layout, node_placement};
use dash_q2_adapter::parse_dashboard_with_base;
use serde_json::json;

use super::*;

static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "q2dash-studio-{label}-{}-{}",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn parse(text: &str, root: &Path) -> Dashboard {
    parse_dashboard_with_base(text, root).expect("dashboard parses")
}

fn tab_placements(dashboard: &Dashboard, tab_id: &str) -> Vec<(String, GridPlacement)> {
    let layout = grid_layout(dashboard);
    let tab = layout
        .tabs
        .iter()
        .find(|tab| tab.id == tab_id)
        .expect("tab exists");
    let mut items: Vec<_> = tab
        .items
        .iter()
        .map(|item| {
            (
                item.path.clone(),
                node_placement(item.node).unwrap().unwrap_or(GridPlacement {
                    col: 1,
                    row: 1,
                    w: 1,
                    h: 1,
                }),
            )
        })
        .collect();
    items.sort_by_key(|(path, _)| path.clone());
    items
}

fn assert_no_overlap(placements: &[(String, GridPlacement)]) {
    for (index, (left_path, left)) in placements.iter().enumerate() {
        for (right_path, right) in placements.iter().skip(index + 1) {
            assert!(
                !left.overlaps(right),
                "{left_path} {left:?} overlaps {right_path} {right:?}"
            );
        }
    }
}

const GRID_STARTER: &str = r#"---
title: "Grid"
sources:
  local: { ggsql_uri: "sqlite://:memory:" }
params:
  region:
    type: select
    label: Region
    choices: [all, North, South]
    default: all
models:
  sales:
    sql: "SELECT region, revenue FROM orders WHERE ({{params.region}} = 'all' OR region = {{params.region}})"
metrics:
  revenue: { model: sales, expr: "sum(revenue)", format: usd, label: Revenue }
---
::: {.sidebar}
::: {.input param="region"}
:::
:::
::: {.tabs}
::: {.tab id="overview" title="Overview"}
::: {.kpi id="kpi" metric="revenue" title="Revenue" col=1 row=1 w=2 h=2}
:::
::: {.card title="Notes" col=3 row=1 w=6 h=2}
Static notes.
:::
```{ggsql}
#| id: trend
#| title: "Trend"
#| col: 1
#| row: 3
#| w: 6
#| h: 6
SELECT region, revenue FROM {{models.sales}} VISUALISE region AS x, revenue AS y DRAW bar
```
:::
::: {.tab id="detail" title="Detail"}
```{ggsql}
#| id: detail
#| title: "Detail"
#| col: 1
#| row: 1
#| w: 12
#| h: 4
SELECT region, revenue FROM {{models.sales}} TABULATE region, revenue
```
:::
:::
"#;

#[test]
fn frontmatter_operations_add_entities_and_sidebar_inputs() {
    let root = temp_dir("frontmatter");
    let text = qmd::apply_operation(
        "---\ntitle: \"Demo\"\n---\n\n::: {.card title=\"Hello\" col=1 row=1 w=6 h=2}\nHi\n:::\n",
        &root,
        &json!({"op": "set_title", "title": "Retail"}),
    )
    .unwrap();
    assert!(text.contains("title: Retail"));
    let text = qmd::apply_operation(&text, &root, &json!({"op": "upsert_model", "name": "sales", "model": {"sql": "SELECT 1 AS x", "filter_by": ["pick"]}})).unwrap();
    assert!(text.contains("models:"), "{text}");
    assert!(text.contains("filter_by:"), "{text}");
    let text = qmd::apply_operation(&text, &root, &json!({"op": "upsert_metric", "name": "total", "metric": {"model": "sales", "expr": "count(*)", "format": "int", "label": "Total"}})).unwrap();
    let text = qmd::apply_operation(&text, &root, &json!({"op": "upsert_selection", "name": "pick", "selection": {"from": "trend", "on": "click", "dimensions": ["region"], "mode": "toggle", "self": "highlight", "reset_on": ["region"]}})).unwrap();
    assert!(text.contains("selections:"), "{text}");
    let text = qmd::apply_operation(
        &text,
        &root,
        &json!({"op": "upsert_param", "name": "region", "param": {
            "type": "multi_select", "label": "Region", "choices": ["North", "South"],
            "default": ["North"], "from": null, "min": null, "max": null, "step": null
        }}),
    )
    .unwrap();
    assert!(text.contains("params:"), "{text}");
    assert!(text.contains("::: {.sidebar}"), "{text}");
    assert!(text.contains("::: {.input param=\"region\"}"), "{text}");
    let dashboard = parse(&text, &root);
    assert_eq!(
        dashboard.frontmatter.params["region"].kind,
        dash_ir::ParamKind::MultiSelect
    );
    assert_eq!(
        dashboard.frontmatter.params["region"].choices,
        vec![json!("North"), json!("South")]
    );
    assert_eq!(
        dashboard.frontmatter.params["region"].default,
        Some(json!(["North"]))
    );
    assert_eq!(
        dashboard.frontmatter.selections["pick"].reset_on,
        vec!["region"]
    );
    // Upserting the same param does not duplicate its placeholder.
    let text = qmd::apply_operation(
        &text,
        &root,
        &json!({"op": "upsert_param", "name": "region", "param": {"type": "select", "choices": ["all"], "default": "all"}}),
    )
    .unwrap();
    assert_eq!(text.matches("::: {.input param=\"region\"}").count(), 1);
    // Deleting the param removes both declaration and placeholder.
    let text = qmd::apply_operation(
        &text,
        &root,
        &json!({"op": "delete_param", "name": "region"}),
    )
    .unwrap();
    let dashboard = parse(&text, &root);
    assert!(!dashboard.frontmatter.params.contains_key("region"));
    assert!(!text.contains("::: {.input param=\"region\"}"));
    let text = qmd::apply_operation(
        &text,
        &root,
        &json!({"op": "delete_metric", "name": "total"}),
    )
    .unwrap();
    assert!(!text.contains("metrics:"));
    // All eight parameter types survive a frontmatter round-trip.
    let mut current = text;
    for kind in [
        "select",
        "multi_select",
        "search_select",
        "slider",
        "search",
        "toggle",
        "text",
        "date_range",
    ] {
        let mut param = json!({"type": kind, "label": format!("Label {kind}")});
        if kind == "select" || kind == "multi_select" {
            param["choices"] = json!(["a", "b"]);
        }
        if kind == "search_select" {
            param["from"] = json!(
                "SELECT gene WHERE lower(gene) LIKE '%' || lower({{search.q}}) || '%' LIMIT {{search.limit}}"
            );
            param["min_chars"] = json!(1);
            param["limit"] = json!(10);
        }
        if kind == "slider" {
            param["min"] = json!(0);
            param["max"] = json!(10);
            param["step"] = json!(1);
        }
        if kind == "toggle" {
            param["default"] = json!(true);
        }
        if kind == "date_range" {
            param["default"] = json!(["2026-01-01", "2026-01-31"]);
        }
        current = qmd::apply_operation(
            &current,
            &root,
            &json!({"op": "upsert_param", "name": kind, "param": param}),
        )
        .unwrap_or_else(|err| panic!("{kind}: {err}"));
    }
    let dashboard = parse(&current, &root);
    assert_eq!(dashboard.frontmatter.params.len(), 8);
    let inputs: Vec<String> = view::dashboard_view(&dashboard)["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(inputs.len(), 8);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn palette_add_update_push_down_and_delete_keep_grid_valid() {
    let root = temp_dir("layout");
    let text = GRID_STARTER;
    let text = qmd::apply_operation(
        text,
        &root,
        &json!({"op": "add_item", "kind": "kpi", "tab_id": "overview", "col": 3, "row": 1, "w": 2, "h": 2}),
    )
    .unwrap();
    let dashboard = parse(&text, &root);
    let placements = tab_placements(&dashboard, "overview");
    assert_no_overlap(&placements);
    // The original card at col 3 row 1 was pushed below the new KPI.
    let card_placement = placements
        .iter()
        .find(|(path, _)| path.ends_with(".children[1]"))
        .map(|(_, placement)| *placement)
        .unwrap();
    assert_eq!(
        card_placement.row, 3,
        "notes card pushed down: {placements:?}"
    );
    assert!(text.contains(".kpi"), "{text}");

    // Dragging the trend plot onto occupied cells pushes charts down (no swap).
    let trend_path = tab_placements(&dashboard, "overview")
        .into_iter()
        .find(|(path, _)| {
            let dashboard = parse(&text, &root);
            let node = view::dashboard_view(&dashboard)["tabs"][0]["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["path"] == *path)
                .unwrap()
                .clone();
            node["id"] == "trend"
        })
        .map(|(path, _)| path)
        .unwrap();
    let text = qmd::apply_operation(
        &text,
        &root,
        &json!({"op": "update_item", "path": trend_path, "col": 1, "row": 1, "w": 6, "h": 6, "title": "Revenue trend", "query": "SELECT region, revenue FROM {{models.sales}} VISUALISE region AS x, revenue AS y DRAW line"}),
    )
    .unwrap();
    let dashboard = parse(&text, &root);
    let placements = tab_placements(&dashboard, "overview");
    assert_no_overlap(&placements);
    let trend = placements
        .iter()
        .find(|(path, _)| path == &trend_path)
        .unwrap()
        .1;
    assert_eq!((trend.col, trend.row, trend.w, trend.h), (1, 1, 6, 6));
    assert!(text.contains("#| title: \"Revenue trend\""));
    assert!(text.contains("DRAW line"));

    // Numeric update of a Markdown card (title + body) and a KPI metric field.
    let card_path = placements
        .iter()
        .map(|(path, _)| path.clone())
        .find(|path| !path.ends_with(".children[0]") && !path.ends_with(".children[2]"))
        .unwrap();
    let text = qmd::apply_operation(
        &text,
        &root,
        &json!({"op": "update_item", "path": card_path, "title": "Updated notes", "markdown": "New **body**", "col": 3, "row": 7, "w": 6, "h": 2}),
    )
    .unwrap();
    let dashboard = parse(&text, &root);
    assert_no_overlap(&tab_placements(&dashboard, "overview"));
    assert!(
        text.contains("title=\"Updated notes\"")
            || text.contains("title: \"Updated notes\"")
            || text.contains("title=\"Updated notes\""),
        "{text}"
    );
    let view = view::dashboard_view(&dashboard);
    let card = view["tabs"][0]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["path"] == card_path)
        .unwrap();
    assert_eq!(card["title"], "Updated notes");
    assert_eq!(card["markdown"], "New body");

    let kpi_path = tab_placements(&dashboard, "overview")
        .into_iter()
        .find(|(path, _)| {
            let dashboard = parse(&text, &root);
            view::dashboard_view(&dashboard)["tabs"][0]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["path"] == *path && item["kind"] == "kpi")
        })
        .map(|(path, _)| path)
        .unwrap();
    let text = qmd::apply_operation(&text, &root, &json!({"op": "update_item", "path": kpi_path, "title": "Total revenue", "id": "total_kpi"})).unwrap();
    assert!(text.contains("id=\"total_kpi\""), "{text}");
    assert!(text.contains("Total revenue"), "{text}");

    // Delete an item and verify it disappears.
    let text = qmd::apply_operation(
        &text,
        &root,
        &json!({"op": "delete_item", "path": trend_path}),
    )
    .unwrap();
    assert!(!text.contains("#| id: trend"), "{text}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn tabs_can_be_added_renamed_reordered_and_deleted() {
    let root = temp_dir("tabs");
    let text = qmd::apply_operation(
        GRID_STARTER,
        &root,
        &json!({"op": "add_tab", "title": "Summary"}),
    )
    .unwrap();
    eprintln!("AFTER ADD TAB:\n{text}");
    let dashboard = parse(&text, &root);
    let layout = grid_layout(&dashboard);
    let ids: Vec<_> = layout.tabs.iter().map(|tab| tab.id.clone()).collect();
    eprintln!("IDS: {ids:?}");
    assert_eq!(ids.len(), 3);
    assert_eq!(layout.tabs[2].title, "Summary");

    // New item goes into the requested tab.
    let tab_id = ids[2].clone();
    let text = qmd::apply_operation(
        &text,
        &root,
        &json!({"op": "add_item", "kind": "markdown", "tab_id": tab_id, "title": "Summary notes", "markdown": "Hello summary", "col": 1, "row": 1, "w": 6, "h": 2}),
    )
    .unwrap();
    let dashboard = parse(&text, &root);
    let layout = grid_layout(&dashboard);
    let summary_items: Vec<_> = layout
        .tabs
        .iter()
        .find(|tab| tab.id == tab_id)
        .unwrap()
        .items
        .iter()
        .map(|item| item.path.clone())
        .collect();
    assert_eq!(summary_items.len(), 1);

    // Rename title and id, reorder to the front.
    let text = qmd::apply_operation(
        &text,
        &root,
        &json!({"op": "rename_tab", "id": tab_id, "title": "Summary & notes", "new_id": "summary"}),
    )
    .unwrap();
    let dashboard = parse(&text, &root);
    let titles: Vec<_> = grid_layout(&dashboard)
        .tabs
        .iter()
        .map(|tab| (tab.id.clone(), tab.title.clone()))
        .collect();
    assert!(
        titles.contains(&("summary".to_string(), "Summary & notes".to_string())),
        "{titles:?}"
    );

    let text = qmd::apply_operation(
        &text,
        &root,
        &json!({"op": "reorder_tab", "id": "summary", "direction": "up"}),
    )
    .unwrap();
    let dashboard = parse(&text, &root);
    let order: Vec<_> = grid_layout(&dashboard)
        .tabs
        .iter()
        .map(|tab| tab.id.clone())
        .collect();
    assert_eq!(order[order.len() - 2], "summary", "{order:?}");

    // Move an existing chart to another tab and keep target placements valid.
    let chart_path = {
        let layout = grid_layout(&dashboard);
        layout
            .tabs
            .iter()
            .find(|tab| tab.id == "overview")
            .unwrap()
            .items
            .iter()
            .find(|item| item.path.ends_with(".children[2]"))
            .unwrap()
            .path
            .clone()
    };
    let text = qmd::apply_operation(
        &text,
        &root,
        &json!({"op": "move_item", "path": chart_path, "tab_id": "summary"}),
    )
    .unwrap();
    let dashboard = parse(&text, &root);
    let layout = grid_layout(&dashboard);
    let summary = layout.tabs.iter().find(|tab| tab.id == "summary").unwrap();
    assert!(
        summary
            .items
            .iter()
            .any(|item| item.path.ends_with(".children[1]") || item.path.ends_with(".children[0]"))
    );
    assert_no_overlap(&tab_placements(&dashboard, "summary"));
    assert!(
        !layout
            .tabs
            .iter()
            .find(|tab| tab.id == "overview")
            .unwrap()
            .items
            .iter()
            .any(|item| item.path == chart_path)
    );

    // Delete down to one tab; deleting the last tab is refused.
    let text =
        qmd::apply_operation(&text, &root, &json!({"op": "delete_tab", "id": "detail"})).unwrap();
    let text =
        qmd::apply_operation(&text, &root, &json!({"op": "delete_tab", "id": "summary"})).unwrap();
    assert!(
        qmd::apply_operation(&text, &root, &json!({"op": "delete_tab", "id": "overview"})).is_err()
    );
    let dashboard = parse(&text, &root);
    assert_eq!(grid_layout(&dashboard).tabs.len(), 1);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn adding_a_tab_wraps_an_implicit_grid_and_sidebar_survives() {
    let root = temp_dir("implicit");
    let qmd = r#"---
title: "Implicit"
---
::: {.sidebar}
::: {.input param="region"}
:::
:::
::: {.card title="Notes" col=1 row=1 w=6 h=2}
Hello
:::
"#;
    let text = qmd::apply_operation(
        qmd,
        &root,
        &json!({"op": "upsert_param", "name": "region", "param": {"type": "select", "choices": ["a"], "default": "a"}}),
    )
    .unwrap();
    let text = qmd::apply_operation(
        &text,
        &root,
        &json!({"op": "add_item", "kind": "plot", "col": 7, "row": 1, "w": 6, "h": 6}),
    )
    .unwrap();
    let dashboard = parse(&text, &root);
    let layout = grid_layout(&dashboard);
    assert!(!layout.explicit_tabs);
    assert_eq!(layout.tabs[0].items.len(), 2);
    let text =
        qmd::apply_operation(&text, &root, &json!({"op": "add_tab", "title": "Second"})).unwrap();
    let dashboard = parse(&text, &root);
    let layout = grid_layout(&dashboard);
    assert!(layout.explicit_tabs);
    assert_eq!(layout.tabs.len(), 2);
    assert_eq!(layout.tabs[1].title, "Second");
    assert_eq!(layout.tabs[0].items.len(), 2);
    assert!(text.contains("::: {.sidebar}"), "{text}");
    assert!(!text.contains("## "), "{text}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn csv_preview_commit_types_nulls_and_replace_confirmation() {
    let root = temp_dir("csv");
    let csv = "id,amount,day,label\n1,10.5,2026-01-02,alpha\n2,,2026-01-03,\"beta, gamma\"\n3,NA,2026-01-04,\"say \"\"hi\"\"\"\n";
    let files = vec![CsvFileInput {
        name: "sales-2026.csv".into(),
        content: csv.into(),
    }];
    let preview = csv::preview_upload(&root, &files).unwrap();
    assert_eq!(preview["files"][0]["table"], "sales_2026");
    assert_eq!(preview["files"][0]["table_exists"], false);
    let columns = preview["files"][0]["columns"].as_array().unwrap();
    let types: Vec<&str> = columns
        .iter()
        .map(|column| column["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, vec!["integer", "real", "date", "text"]);
    assert_eq!(preview["files"][0]["row_count"], 3);
    assert_eq!(preview["files"][0]["sample_rows"][1][1], Value::Null);
    assert!(
        !root.join("data/source.sqlite").exists(),
        "preview must not write files"
    );

    let choices = vec![CsvTableChoice {
        name: "sales_2026".into(),
        replace: false,
    }];
    let outcome = csv::commit_upload(&root, &files, &choices).unwrap();
    assert_eq!(outcome.source_uri, "sqlite://data/source.sqlite");
    assert!(root.join("data/sales-2026.csv").is_file());
    assert!(root.join("data/source.sqlite").is_file());
    let conn = rusqlite::Connection::open(root.join("data/source.sqlite")).unwrap();
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM sales_2026", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 3);
    let (amount, day, label): (Option<f64>, String, String) = conn
        .query_row(
            "SELECT amount, day, label FROM sales_2026 WHERE id = 2",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(amount, None);
    assert_eq!(day, "2026-01-03");
    assert_eq!(label, "beta, gamma");
    let quoted: String = conn
        .query_row("SELECT label FROM sales_2026 WHERE id = 3", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(quoted, "say \"hi\"");

    // Replacing an existing table requires explicit confirmation and leaves data intact.
    let changed = vec![CsvFileInput {
        name: "sales-2026.csv".into(),
        content: "id,amount\n9,1.0\n".into(),
    }];
    let err = csv::commit_upload(&root, &changed, &choices).unwrap_err();
    match err {
        CsvCommitError::NeedsConfirmation(tables) => assert_eq!(tables, vec!["sales_2026"]),
        other => panic!("unexpected: {other:?}"),
    }
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM sales_2026", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 3);
    let replace = vec![CsvTableChoice {
        name: "my_edit".into(),
        replace: true,
    }];
    let preview = csv::preview_upload(&root, &changed).unwrap();
    assert_eq!(preview["files"][0]["table"], "sales_2026");
    let ok = csv::commit_upload(&root, &changed, &replace).unwrap();
    assert!(ok.imported.as_array().unwrap()[0]["table"] == "my_edit");
    assert!(csv::table_exists(&root, "my_edit"));
    assert!(csv::table_exists(&root, "sales_2026"));
    assert!(
        csv::preview_upload(
            &root,
            &[CsvFileInput {
                name: "x.csv".into(),
                content: "a,b\n1\n".into()
            }]
        )
        .is_err()
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn csv_source_import_renders_through_the_studio_canvas() {
    let root = temp_dir("csv-render");
    let mut state = StudioState::new(root.clone(), None);
    let files = vec![CsvFileInput {
        name: "sales data.csv".into(),
        content: "region,revenue\nNorth,100\nSouth,75\n".into(),
    }];
    let preview = csv::preview_upload(&root, &files).unwrap();
    assert_eq!(preview["files"][0]["table"], "sales_data");
    let outcome = csv::commit_upload(
        &root,
        &files,
        &[CsvTableChoice {
            name: "sales_data".into(),
            replace: false,
        }],
    )
    .unwrap();
    let qmd = r#"---
title: "Imported"
sources:
  local: { ggsql_uri: "sqlite://data/source.sqlite" }
---
::: {.tabs}
::: {.tab id="overview" title="Overview"}
```{ggsql}
#| id: by_region
#| title: "Revenue by region"
#| col: 1
#| row: 1
#| w: 6
#| h: 4
SELECT region, revenue FROM sales_data VISUALISE region AS x, revenue AS y DRAW bar
```
:::
:::
"#;
    let qmd = qmd::apply_operation(
        qmd,
        &root,
        &json!({"op": "set_source", "name": "local", "ggsql_uri": outcome.source_uri}),
    )
    .unwrap();
    let response = state.render_draft(&qmd);
    assert_eq!(response["status"], "ok", "{response}");
    assert_eq!(response["valid"], true, "{response}");
    let html = state.canvas_html();
    assert!(html.contains("<svg"), "plot rendered: {html}");
    assert!(
        html.contains("data-dash-path"),
        "grid paths present: {html}"
    );
    let layout = view::dashboard_view(&parse(&qmd, &root));
    assert_eq!(layout["tabs"][0]["items"][0]["id"], "by_region");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn source_forms_build_placeholder_uris_and_never_persist_secrets() {
    let root = temp_dir("sources");
    // SQLite structured form and connection test.
    let form: SourceForm = serde_json::from_value(json!({
        "backend": "sqlite", "fields": {"file": "data/demo.sqlite"}
    }))
    .unwrap();
    let built = sources::build_source(&form).unwrap();
    assert_eq!(built.ggsql_uri, "sqlite://data/demo.sqlite");
    assert!(built.placeholders.is_empty());
    let db_path = root.join("data/demo.sqlite");
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute("CREATE TABLE t (x INTEGER)", []).unwrap();
    drop(conn);
    let verdict = sources::test_source(&form, None, &BTreeMap::new(), &root);
    assert_eq!(verdict["ok"], true, "{verdict}");
    assert_eq!(verdict["status"], "reachable");

    // Structured remote forms only embed `${ENV_VAR}` placeholders.
    let databricks: SourceForm = serde_json::from_value(json!({
        "backend": "databricks",
        "fields": {"host": "https://dbc.example.com", "http_path": "/sql/1.0/warehouses/abc", "catalog": "main", "schema": "retail"},
        "env_var": "MY_DATABRICKS_TOKEN"
    }))
    .unwrap();
    let built = sources::build_source(&databricks).unwrap();
    assert_eq!(
        built.ggsql_uri,
        "databricks://token:${MY_DATABRICKS_TOKEN}@dbc.example.com/sql/1.0/warehouses/abc?catalog=main&schema=retail"
    );
    assert_eq!(built.placeholders, vec!["MY_DATABRICKS_TOKEN"]);
    for (backend, env_name, expected_start) in [
        (
            "postgres",
            "PGPASSWORD",
            "postgres://analyst:${PGPASSWORD}@db.example.com:5432/warehouse",
        ),
        (
            "mysql",
            "MYSQL_PASSWORD",
            "mysql://analyst:${MYSQL_PASSWORD}@db.example.com:3306/warehouse",
        ),
        (
            "mssql",
            "MSSQL_PASSWORD",
            "mssql://analyst:${MSSQL_PASSWORD}@db.example.com:1433/warehouse",
        ),
    ] {
        let form: SourceForm = serde_json::from_value(json!({
            "backend": backend,
            "fields": {"host": "db.example.com", "port": if backend == "postgres" { "5432" } else if backend == "mysql" { "3306" } else { "1433" }, "database": "warehouse", "user": "analyst"},
            "env_var": env_name
        }))
        .unwrap();
        let built = sources::build_source(&form).unwrap();
        assert!(
            built.ggsql_uri.starts_with(expected_start),
            "{backend}: {}",
            built.ggsql_uri
        );
        assert!(
            built.ggsql_uri.contains("${"),
            "{backend}: {}",
            built.ggsql_uri
        );
    }
    let odbc: SourceForm = serde_json::from_value(json!({
        "backend": "odbc",
        "fields": {"driver": "ODBC Driver 18 for SQL Server", "host": "sql.example.com", "database": "warehouse", "user": "analyst"},
        "env_var": "ODBC_PASSWORD"
    }))
    .unwrap();
    let built = sources::build_source(&odbc).unwrap();
    assert!(built.ggsql_uri.starts_with("odbc://Driver={ODBC Driver 18 for SQL Server};Server=sql.example.com;Database=warehouse;Uid=analyst;Pwd=${ODBC_PASSWORD}"), "{}", built.ggsql_uri);
    let custom_bad: SourceForm = serde_json::from_value(json!({
        "backend": "custom", "fields": {"uri": "postgres://user:literal-secret@host/db"}
    }))
    .unwrap();
    assert!(sources::build_source(&custom_bad).is_err());
    let custom_ok: SourceForm = serde_json::from_value(json!({
        "backend": "custom", "fields": {"uri": "postgres://user:${PGPASS}@host/db"}
    }))
    .unwrap();
    assert!(sources::build_source(&custom_ok).unwrap().placeholders == vec!["PGPASS"]);

    // Safe display and error sanitization.
    let uri = "databricks://token:${MY_DATABRICKS_TOKEN}@db.example.com/sql";
    assert_eq!(sources::safe_reader_display(uri), uri);
    let literal = "databricks://token:super-secret-token@db.example.com/sql";
    let safe = sources::safe_reader_display(literal);
    assert!(safe.contains("token:***@"), "{safe}");
    assert!(!safe.contains("super-secret-token"), "{safe}");
    let creds = BTreeMap::from([(
        "MY_DATABRICKS_TOKEN".to_string(),
        "viewer-secret-123".to_string(),
    )]);
    let cleaned = sources::sanitize_error(
        "failed for databricks://token:viewer-secret-123@db.example.com: viewer-secret-123",
        uri,
        &creds,
        &["transient-secret".to_string()],
    );
    assert!(!cleaned.contains("viewer-secret-123"), "{cleaned}");
    let cleaned = sources::sanitize_error(
        "secret transient-secret failed",
        uri,
        &creds,
        &["transient-secret".to_string()],
    );
    assert!(!cleaned.contains("transient-secret"), "{cleaned}");

    // Missing credentials are reported without attempting a connection.
    let foo = sources::test_source(&databricks, None, &BTreeMap::new(), &root);
    if std::env::var("MY_DATABRICKS_TOKEN").is_err() {
        assert_eq!(foo["connection_required"], true, "{foo}");
        assert!(
            foo["missing_credentials"]
                .as_array()
                .unwrap()
                .contains(&json!("MY_DATABRICKS_TOKEN"))
        );
        assert!(!foo["message"].as_str().unwrap().contains("viewer-secret"));
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn render_requires_credentials_and_never_leaks_secrets() {
    let root = temp_dir("creds");
    let secret = "super-secret-studio-value-987";
    let qmd = r#"---
title: "Creds"
sources:
  local: { ggsql_uri: "sqlite://${STUDIO_DB_PATH}" }
---
::: {.tabs}
::: {.tab id="overview" title="Overview"}
```{ggsql}
#| id: plot
#| col: 1
#| row: 1
#| w: 6
#| h: 4
SELECT 1 AS x, 2 AS y VISUALISE x AS x, y AS y DRAW bar
```
:::
:::
"#;
    let mut state = StudioState::new(root.clone(), None);
    let response = state.render_draft(qmd);
    assert_eq!(response["status"], "connection_required", "{response}");
    assert_eq!(response["connection_required"], true);
    assert_eq!(response["missing_credentials"], json!(["STUDIO_DB_PATH"]));
    assert_eq!(response["parse_ok"], true);
    assert_eq!(response["dashboard"]["tabs"][0]["items"][0]["id"], "plot");
    let html = state.canvas_html();
    assert!(html.contains("Connection required"), "{html}");
    assert!(!html.contains(secret));
    // Release / remove env var if it happened to be set for the test.
    // SAFETY: this test only touches a private test variable.
    unsafe { std::env::remove_var("STUDIO_DB_PATH") };

    // Session-memory credentials resolve (sqlite :memory: works).
    let stored = state.set_credentials(json!({"STUDIO_DB_PATH": ":memory:"}).as_object().unwrap());
    assert_eq!(stored["ok"], true);
    assert!(
        stored["session_keys"]
            .as_array()
            .unwrap()
            .contains(&json!("STUDIO_DB_PATH"))
    );
    let serialized = serde_json::to_string(&stored).unwrap();
    assert!(
        !serialized.contains(":memory:"),
        "credentials values must not be returned: {serialized}"
    );
    let response = state.render_draft(qmd);
    assert_eq!(response["status"], "ok", "{response}");
    assert_eq!(response["valid"], true);
    let html = state.canvas_html();
    assert!(html.contains("<svg"), "{html}");
    assert!(!html.contains(secret));

    // An unreachable source clears the canvas and shows the connection-required placeholder.
    let unreachable = qmd.replace(
        "sqlite://${STUDIO_DB_PATH}",
        "sqlite:///no/such/dir/studio-db.sqlite",
    );
    let response = state.render_draft(&unreachable);
    assert_eq!(response["connection_required"], true, "{response}");
    assert_eq!(response["status"], "unreachable", "{response}");
    let html = state.canvas_html();
    assert!(html.contains("Connection required"), "{html}");
    assert!(
        !html.contains("<svg"),
        "stale data must not be shown: {html}"
    );

    // A missing credential must not leak a secret passed to sanitize/render.
    let response_json = serde_json::to_string(&response).unwrap();
    assert!(!response_json.contains(secret));
    let credentials = state.credentials_json();
    let credentials_json = serde_json::to_string(&credentials).unwrap();
    assert!(credentials_json.contains("STUDIO_DB_PATH"));
    assert!(!credentials_json.contains(":memory:"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn project_launch_resolution_new_open_save_and_save_as() {
    let base = temp_dir("project");
    let project = base.join("project");
    fs::create_dir_all(project.join("nested")).unwrap();
    fs::write(
        project.join("nested/ignored.qmd"),
        "---\ntitle: Ignored\n---\n",
    )
    .unwrap();
    fs::write(project.join("alpha.qmd"), starter_qmd("Alpha")).unwrap();

    let (root, active) = resolve_project(&project).unwrap();
    assert_eq!(root, fs::canonicalize(&project).unwrap());
    assert_eq!(active.as_deref(), Some("alpha.qmd"));
    let (_, file_active) = resolve_project(&project.join("alpha.qmd")).unwrap();
    assert_eq!(file_active.as_deref(), Some("alpha.qmd"));

    let mut state = StudioState::new(root.clone(), active);
    let listed = state.state_json();
    let names: Vec<&str> = listed["dashboards"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["alpha.qmd"], "subdirectories are ignored");

    // New dashboard slugifies the name and creates a valid starter at the root.
    let created = state.new_dashboard("Sales Overview!").unwrap();
    assert_eq!(created["active"]["path"], "sales-overview.qmd");
    assert!(root.join("sales-overview.qmd").is_file());
    let starter = created["text"].as_str().unwrap().to_string();
    let dashboard = parse(&starter, &root);
    assert!(dash_ir::grid::dashboard_uses_grid(&dashboard));
    assert!(
        state.new_dashboard("Sales Overview!").is_err(),
        "duplicate name is refused"
    );

    // Open existing.
    let opened = state.open("alpha.qmd").unwrap();
    assert_eq!(opened["active"]["path"], "alpha.qmd");
    assert!(state.open("../outside.qmd").is_err());
    assert!(state.open("missing.qmd").is_err());

    // Save updates the current file; Save As refuses overwrite unless confirmed.
    let saved = state
        .save("---\ntitle: Alpha updated\n---\n", Some("alpha.qmd"), false)
        .unwrap();
    assert_eq!(saved["ok"], true, "{saved}");
    let save_as = state
        .save("---\ntitle: Beta\n---\n", Some("beta.qmd"), false)
        .unwrap();
    assert_eq!(save_as["ok"], true, "{save_as}");
    assert_eq!(save_as["active"]["path"], "beta.qmd");
    assert!(root.join("beta.qmd").is_file());
    let clash = state
        .save("---\ntitle: Clash\n---\n", Some("alpha.qmd"), false)
        .unwrap();
    assert_eq!(clash["ok"], false);
    let overwritten = state
        .save("---\ntitle: Alpha 2\n---\n", Some("alpha.qmd"), true)
        .unwrap();
    assert_eq!(overwritten["ok"], true);
    assert!(
        fs::read_to_string(root.join("alpha.qmd"))
            .unwrap()
            .contains("Alpha 2")
    );
    assert!(state.save("x", Some("nested/evil.qmd"), false).is_err());

    // State JSON never exposes credential values.
    let secret_state =
        state.set_credentials(json!({"MY_SECRET": "hidden-value"}).as_object().unwrap());
    assert!(
        !serde_json::to_string(&secret_state)
            .unwrap()
            .contains("hidden-value")
    );
    assert!(
        !serde_json::to_string(&state.state_json())
            .unwrap()
            .contains("hidden-value")
    );
    let _ = fs::remove_dir_all(&base);
}

fn http_request(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> (u16, String, String) {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    let payload = body.unwrap_or("");
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, head.to_string(), body.to_string())
}

fn json_body(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|err| panic!("invalid JSON body {body:?}: {err}"))
}

const HTTP_QMD: &str = r#"---
title: "HTTP Demo"
sources:
  local: { ggsql_uri: "sqlite://:memory:" }
params:
  region:
    type: select
    label: Region
    choices: [all, North, South]
    default: all
  gene:
    type: search_select
    label: Gene
    from: "SELECT 'BRCA1' AS gene WHERE lower('BRCA1') LIKE '%' || lower({{search.q}}) || '%' UNION ALL SELECT 'BRCA2' WHERE lower('BRCA2') LIKE '%' || lower({{search.q}}) || '%' LIMIT {{search.limit}}"
    default: BRCA1
    limit: 5
models:
  sales:
    sql: "SELECT region, revenue FROM (SELECT 'North' AS region, 100 AS revenue UNION ALL SELECT 'South', 75) WHERE ({{params.region}} = 'all' OR region = {{params.region}})"
metrics:
  revenue: { model: sales, expr: "sum(revenue)", format: usd, label: Revenue }
---
::: {.sidebar}
::: {.input param="region"}
:::
::: {.input param="gene"}
:::
:::
::: {.tabs}
::: {.tab id="overview" title="Overview"}
::: {.kpi id="kpi" metric="revenue" title="Revenue" col=1 row=1 w=2 h=2}
:::
```{ggsql}
#| id: trend
#| title: "Trend"
#| col: 3
#| row: 1
#| w: 6
#| h: 6
SELECT region, revenue FROM {{models.sales}} VISUALISE region AS x, revenue AS y DRAW bar
```
:::
:::
"#;

#[test]
fn http_api_serves_spa_renders_draft_and_handles_edits_save_and_credentials() {
    use std::net::TcpListener;

    let root = temp_dir("http");
    fs::write(root.join("alpha.qmd"), HTTP_QMD).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(Mutex::new(StudioState::new(
        fs::canonicalize(&root).unwrap(),
        Some("alpha.qmd".into()),
    )));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            handle_connection(stream, state.clone());
        }
    });

    // SPA shell and assets.
    let (status, _, index) = http_request(addr, "GET", "/", None);
    assert_eq!(status, 200, "{index}");
    assert!(index.contains("q2dash") && index.contains("/studio.js"));
    let (status, _, js) = http_request(addr, "GET", "/studio.js", None);
    assert_eq!(status, 200);
    assert!(js.contains("renderDraft") && js.contains("/api/render"));
    let (status, _, css) = http_request(addr, "GET", "/studio.css", None);
    assert_eq!(status, 200);
    assert!(css.contains(".workspace"));

    // State and project picker.
    let (status, _, state_body) = http_request(addr, "GET", "/api/state", None);
    assert_eq!(status, 200);
    let state_json = json_body(&state_body);
    assert_eq!(state_json["active"]["path"], "alpha.qmd");
    assert_eq!(state_json["dashboards"].as_array().unwrap().len(), 1);
    assert_eq!(state_json["text"], HTTP_QMD);

    // Render draft.
    let (status, _, body) = http_request(
        addr,
        "POST",
        "/api/render",
        Some(&json!({"text": HTTP_QMD}).to_string()),
    );
    assert_eq!(status, 200);
    let rendered = json_body(&body);
    assert_eq!(rendered["status"], "ok", "{rendered}");
    assert_eq!(rendered["valid"], true);
    assert_eq!(rendered["dashboard"]["tabs"][0]["items"][0]["id"], "kpi");
    assert_eq!(rendered["dashboard"]["tabs"][0]["items"][1]["id"], "trend");
    assert_eq!(rendered["required_credentials"], json!([]));

    // Canvas document is interactive and carries studio source paths.
    let (status, _, canvas) = http_request(addr, "GET", "/api/canvas", None);
    assert_eq!(status, 200);
    assert!(canvas.contains("$175"), "initial KPI: {canvas}");
    assert!(
        canvas.contains("data-dash-path="),
        "source paths on grid items"
    );
    assert!(canvas.contains("/api/state"), "interactive canvas script");
    assert!(canvas.contains("data-dash-tabs"));

    // Event endpoint updates the canvas app; reloading the canvas keeps the state.
    let event = json!({"type": "set_param", "name": "region", "value": "South"}).to_string();
    let (status, _, event_body) = http_request(addr, "POST", "/api/state", Some(&event));
    assert_eq!(status, 200, "{event_body}");
    assert_eq!(json_body(&event_body)["ok"], true);
    let (_, _, canvas) = http_request(addr, "GET", "/api/canvas", None);
    assert!(canvas.contains("$75"), "South KPI: {canvas}");
    let (status, _, choices_body) = http_request(addr, "GET", "/api/choices?param=gene&q=BR", None);
    assert_eq!(status, 200, "{choices_body}");
    assert_eq!(
        json_body(&choices_body)["choices"],
        json!(["BRCA1", "BRCA2"])
    );

    // Visual operation returns new text; rendering it updates the canvas.
    let (status, _, op_body) = http_request(addr, "POST", "/api/op", Some(&json!({"text": HTTP_QMD, "op": {"op": "add_item", "kind": "markdown", "tab_id": "overview", "title": "Notes", "markdown": "Added from studio", "col": 1, "row": 3, "w": 6, "h": 2}}).to_string()));
    assert_eq!(status, 200, "{op_body}");
    let op_json = json_body(&op_body);
    assert_eq!(op_json["ok"], true, "{op_json}");
    let edited_text = op_json["text"].as_str().unwrap().to_string();
    assert!(edited_text.contains("Added from studio"));
    let (_, _, body) = http_request(
        addr,
        "POST",
        "/api/render",
        Some(&json!({"text": edited_text}).to_string()),
    );
    assert_eq!(json_body(&body)["status"], "ok");
    let (_, _, canvas) = http_request(addr, "GET", "/api/canvas", None);
    assert!(canvas.contains("Added from studio"));

    // Save writes the draft; Save As conflict returns 409 with exists.
    let (status, _, save_body) = http_request(
        addr,
        "POST",
        "/api/save",
        Some(&json!({"text": edited_text, "path": "alpha.qmd"}).to_string()),
    );
    assert_eq!(status, 200, "{save_body}");
    assert_eq!(json_body(&save_body)["ok"], true);
    assert_eq!(
        fs::read_to_string(root.join("alpha.qmd")).unwrap(),
        edited_text
    );

    // New dashboard + Save As conflict.
    let (status, _, new_body) = http_request(
        addr,
        "POST",
        "/api/new",
        Some(&json!({"name": "Second One"}).to_string()),
    );
    assert_eq!(status, 200, "{new_body}");
    let created = json_body(&new_body);
    assert_eq!(created["active"]["path"], "second-one.qmd");
    assert_eq!(created["dashboards"].as_array().unwrap().len(), 2);
    let (status, _, clash_body) = http_request(
        addr,
        "POST",
        "/api/save",
        Some(
            &json!({"text": "---\ntitle: Clash\n---\n", "path": "alpha.qmd", "overwrite": false})
                .to_string(),
        ),
    );
    assert_eq!(status, 409, "{clash_body}");
    let clash = json_body(&clash_body);
    assert_eq!(clash["exists"], true);
    let (status, _, overwrite_body) = http_request(addr, "POST", "/api/save", Some(&json!({"text": "---\ntitle: Overwritten\n---\n", "path": "alpha.qmd", "overwrite": true}).to_string()));
    assert_eq!(status, 200, "{overwrite_body}");
    assert!(
        fs::read_to_string(root.join("alpha.qmd"))
            .unwrap()
            .contains("Overwritten")
    );
    let (status, _, open_body) = http_request(
        addr,
        "POST",
        "/api/open",
        Some(&json!({"path": "alpha.qmd"}).to_string()),
    );
    assert_eq!(status, 200, "{open_body}");
    assert_eq!(json_body(&open_body)["active"]["path"], "alpha.qmd");
    // Path traversal and subdirectory dashboards are rejected.
    let (status, _, bad_open) = http_request(
        addr,
        "POST",
        "/api/open",
        Some(&json!({"path": "../outside.qmd"}).to_string()),
    );
    assert_eq!(status, 400, "{bad_open}");
    let (status, _, bad_save) = http_request(
        addr,
        "POST",
        "/api/save",
        Some(&json!({"text": "x", "path": "nested/evil.qmd", "overwrite": true}).to_string()),
    );
    assert_eq!(status, 400, "{bad_save}");

    // Session credentials are stored in memory only and never echoed or saved.
    let secret = "top-secret-http-value-4242";
    let (status, _, cred_body) = http_request(
        addr,
        "POST",
        "/api/credentials",
        Some(&json!({"values": {"MY_SECRET": secret}}).to_string()),
    );
    assert_eq!(status, 200, "{cred_body}");
    assert!(
        !cred_body.contains(secret),
        "POST credentials leaked a value: {cred_body}"
    );
    let (_, _, state_body) = http_request(addr, "GET", "/api/state", None);
    assert!(!state_body.contains(secret));
    let (_, _, cred_get) = http_request(addr, "GET", "/api/credentials", None);
    assert!(!cred_get.contains(secret));
    assert!(
        !fs::read_to_string(root.join("alpha.qmd"))
            .unwrap()
            .contains(secret)
    );
    for entry in fs::read_dir(&root).unwrap().flatten() {
        if entry.path().is_file() {
            assert!(
                !fs::read_to_string(entry.path())
                    .unwrap_or_default()
                    .contains(secret)
            );
        }
    }

    // Source build endpoint creates placeholders, test endpoint probes sqlite.
    let build = json!({"backend": "postgres", "fields": {"host": "db.example.com", "port": "5432", "database": "warehouse", "user": "analyst"}, "env_var": "PGPASSWORD"}).to_string();
    let (status, _, build_body) = http_request(addr, "POST", "/api/source/build", Some(&build));
    assert_eq!(status, 200, "{build_body}");
    let built = json_body(&build_body);
    assert_eq!(
        built["ggsql_uri"],
        "postgres://analyst:${PGPASSWORD}@db.example.com:5432/warehouse"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn http_csv_endpoints_preview_commit_and_update_source_uri() {
    use std::net::TcpListener;
    let root = temp_dir("http-csv");
    let qmd = starter_qmd("CSV Import");
    fs::write(root.join("dashboard.qmd"), &qmd).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(Mutex::new(StudioState::new(
        fs::canonicalize(&root).unwrap(),
        Some("dashboard.qmd".into()),
    )));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            handle_connection(stream, state.clone());
        }
    });
    let files = json!([{"name": "orders.csv", "content": "region,amount\nNorth,10\nSouth,\n"}]);
    let (status, _, preview_body) = http_request(
        addr,
        "POST",
        "/api/csv/preview",
        Some(&json!({"files": files}).to_string()),
    );
    assert_eq!(status, 200, "{preview_body}");
    let preview = json_body(&preview_body);
    assert_eq!(preview["files"][0]["table"], "orders");
    assert_eq!(preview["files"][0]["columns"][1]["type"], "integer");

    let commit_body =
        json!({"text": qmd, "files": files, "tables": [{"name": "orders", "replace": false}]});
    let (status, _, commit_response) = http_request(
        addr,
        "POST",
        "/api/csv/commit",
        Some(&commit_body.to_string()),
    );
    assert_eq!(status, 200, "{commit_response}");
    let committed = json_body(&commit_response);
    assert_eq!(committed["ok"], true, "{committed}");
    let new_text = committed["text"].as_str().unwrap();
    assert!(
        new_text.contains("sqlite://data/source.sqlite"),
        "{new_text}"
    );
    assert_eq!(committed["imported"][0]["table"], "orders");
    assert!(root.join("data/orders.csv").is_file());
    assert!(root.join("data/source.sqlite").is_file());

    // Re-importing without replace needs confirmation (HTTP 409) and leaves data intact.
    let changed = json!([{"name": "orders.csv", "content": "region,amount\nWest,5\n"}]);
    let commit_body = json!({"text": new_text, "files": changed, "tables": [{"name": "orders", "replace": false}]});
    let (status, _, conflict) = http_request(
        addr,
        "POST",
        "/api/csv/commit",
        Some(&commit_body.to_string()),
    );
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(
        json_body(&conflict)["needs_confirmation"],
        json!(["orders"])
    );
    let commit_body = json!({"text": new_text, "files": changed, "tables": [{"name": "orders", "replace": true}]});
    let (status, _, replaced) = http_request(
        addr,
        "POST",
        "/api/csv/commit",
        Some(&commit_body.to_string()),
    );
    assert_eq!(status, 200, "{replaced}");
    assert_eq!(json_body(&replaced)["ok"], true);

    // The updated draft renders against the project-local sqlite file.
    let (status, _, rendered) = http_request(
        addr,
        "POST",
        "/api/render",
        Some(&json!({"text": new_text}).to_string()),
    );
    assert_eq!(status, 200);
    assert_eq!(json_body(&rendered)["status"], "ok");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn disconnected_source_falls_back_to_schema_snapshot_for_autocomplete() {
    let root = temp_dir("snapshot");
    let schema_dir = root.join(".q2dash/schema");
    fs::create_dir_all(&schema_dir).unwrap();
    fs::write(
        schema_dir.join("local.json"),
        r#"{
          "format": 2,
          "source": {"name": "local", "ggsql_uri": "sqlite://${STUDIO_SNAPSHOT_DB}"},
          "captured_at": "2026-12-23T00:00:00Z",
          "tables": [
            {"name": "orders", "columns": [{"name": "region", "data_type": "TEXT"}, {"name": "revenue", "data_type": "REAL"}]},
            {"schema": "analytics", "name": "customers", "columns": [{"name": "customer_id", "data_type": "INTEGER"}]}
          ]
        }"#,
    )
    .unwrap();
    let qmd = r#"---
title: "Offline"
sources:
  local: { ggsql_uri: "sqlite://${STUDIO_SNAPSHOT_DB}" }
---
::: {.tabs}
::: {.tab id="overview" title="Overview"}
::: {.card title="Notes" col=1 row=1 w=6 h=2}
Editing works offline.
:::
:::
:::
"#;
    let mut state = StudioState::new(root.clone(), None);
    let response = state.render_draft(qmd);
    assert_eq!(response["status"], "connection_required", "{response}");
    assert_eq!(response["connection_required"], true);
    let schema = response["schema"].as_array().unwrap();
    let orders = schema
        .iter()
        .find(|table| table["name"] == "orders")
        .unwrap();
    let columns: Vec<&str> = orders["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|column| column["name"].as_str().unwrap())
        .collect();
    assert_eq!(columns, vec!["region", "revenue"]);
    assert!(
        schema
            .iter()
            .any(|table| table["name"] == "analytics.customers")
    );
    // The dashboard view is still returned so layout/inspector editing works offline.
    assert_eq!(
        response["dashboard"]["tabs"][0]["items"][0]["kind"],
        "markdown"
    );
    assert!(state.canvas_html().contains("Connection required"));

    // Saving a semantically incomplete draft is allowed.
    let broken = "---\ntitle: Broken\n---\n::: {.tabs}\n::: {.tab id=\"overview\" title=\"Overview\"}\n::: {.kpi metric=\"missing\" title=\"Missing\" col=1 row=1 w=2 h=2}\n:::\n:::\n:::\n";
    let saved = state.save(broken, Some("broken.qmd"), false).unwrap();
    assert_eq!(saved["ok"], true, "{saved}");
    assert_eq!(fs::read_to_string(root.join("broken.qmd")).unwrap(), broken);
    let response = state.render_draft(broken);
    assert_eq!(response["status"], "invalid", "{response}");
    assert!(
        response["dashboard"].is_object(),
        "view still returned for incomplete drafts"
    );
    assert!(
        response["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diag| diag["code"] == "unknown_metric")
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn adds_and_updates_gauge_funnel_pivot_image_and_button_items() {
    let root = temp_dir("new-components");
    let mut text = GRID_STARTER.to_string();
    for (kind, extra) in [
        ("gauge", json!({"metric": "revenue", "title": "Gauge"})),
        ("funnel", json!({"title": "Funnel"})),
        ("pivot", json!({"model": "sales", "title": "Pivot"})),
        (
            "image",
            json!({"src": "map.png", "alt": "Map", "title": "Map"}),
        ),
        ("button", json!({"title": "Reset"})),
    ] {
        let mut op = json!({
            "op": "add_item",
            "kind": kind,
            "tab_id": "overview",
            "col": 1,
            "row": 7,
            "w": 4,
            "h": 3
        });
        if let Some(object) = op.as_object_mut() {
            for (key, value) in extra.as_object().unwrap() {
                object.insert(key.clone(), value.clone());
            }
        }
        text =
            qmd::apply_operation(&text, &root, &op).unwrap_or_else(|err| panic!("{kind}: {err}"));
    }
    let dashboard = parse(&text, &root);
    let layout = grid_layout(&dashboard);
    let items = &layout.tabs[0].items;
    let find_path = |pred: &dyn Fn(&LayoutNode) -> bool| -> String {
        items
            .iter()
            .find(|item| pred(item.node))
            .map(|item| item.path.clone())
            .expect("component item present")
    };
    // Update every new component's structured fields and placement.
    let gauge_path =
        find_path(&|node| matches!(node, LayoutNode::Component(dash_ir::Component::Gauge(_))));
    text = qmd::apply_operation(
        &text,
        &root,
        &json!({
            "op": "update_item",
            "path": gauge_path,
            "title": "Avg sale",
            "metric": "revenue",
            "min": 0,
            "max": 200,
            "target": 100,
            "thresholds": [{"to": 100, "color": "danger"}, {"to": 200, "color": "ok"}],
            "col": 1, "row": 7, "w": 3, "h": 4
        }),
    )
    .unwrap();

    let funnel_path =
        find_path(&|node| matches!(node, LayoutNode::Component(dash_ir::Component::Funnel(_))));
    text = qmd::apply_operation(
        &text,
        &root,
        &json!({
            "op": "update_item",
            "path": funnel_path,
            "title": "Sales funnel",
            "selection_dimension": "stage",
            "stages": [{"metric": "revenue", "label": "Revenue", "value": "rev"}]
        }),
    )
    .unwrap();

    let pivot_path =
        find_path(&|node| matches!(node, LayoutNode::Component(dash_ir::Component::Pivot(_))));
    text = qmd::apply_operation(
        &text,
        &root,
        &json!({
            "op": "update_item",
            "path": pivot_path,
            "title": "Matrix",
            "model": "sales",
            "rows": ["region"],
            "columns": ["region"],
            "values": [{"column": "revenue", "agg": "sum", "label": "Revenue", "format": "usd"}],
            "totals": "both",
            "subtotals": false,
            "page_size": 20
        }),
    )
    .unwrap();

    let image_path =
        find_path(&|node| matches!(node, LayoutNode::Component(dash_ir::Component::Image(_))));
    text = qmd::apply_operation(
        &text,
        &root,
        &json!({
            "op": "update_item",
            "path": image_path,
            "title": "Map",
            "src": "assets/map.png",
            "alt": "Region map",
            "caption": "Pick a region",
            "fit": "cover",
            "areas": [{"shape": "circle", "cx": 40, "cy": 30, "r": 4, "label": "Reset", "action": {"type": "reset_selections"}}],
            "areas_model": null
        }),
    )
    .unwrap();

    let button_path =
        find_path(&|node| matches!(node, LayoutNode::Component(dash_ir::Component::Button(_))));
    text = qmd::apply_operation(
        &text,
        &root,
        &json!({
            "op": "update_item",
            "path": button_path,
            "label": "Clear selections",
            "style": "danger",
            "action": {"type": "reset_selections"}
        }),
    )
    .unwrap();

    let dashboard = parse(&text, &root);
    let layout = grid_layout(&dashboard);
    let items = &layout.tabs[0].items;
    let mut seen_gauge = false;
    let mut seen_funnel = false;
    let mut seen_pivot = false;
    let mut seen_image = false;
    let mut seen_button = false;
    for item in items {
        match item.node {
            LayoutNode::Component(dash_ir::Component::Gauge(card)) => {
                seen_gauge = true;
                assert_eq!(card.title.as_deref(), Some("Avg sale"));
                assert_eq!(card.min, Some(0.0));
                assert_eq!(card.max, Some(200.0));
                assert_eq!(card.target, Some(100.0));
                assert_eq!(card.thresholds.len(), 2);
                assert_eq!(node_placement(item.node).unwrap().unwrap().w, 3);
            }
            LayoutNode::Component(dash_ir::Component::Funnel(block)) => {
                seen_funnel = true;
                assert_eq!(block.title.as_deref(), Some("Sales funnel"));
                assert_eq!(block.selection_dimension.as_deref(), Some("stage"));
                assert_eq!(block.stages.len(), 1);
                assert_eq!(block.stages[0].metric, "revenue");
            }
            LayoutNode::Component(dash_ir::Component::Pivot(block)) => {
                seen_pivot = true;
                assert_eq!(block.title.as_deref(), Some("Matrix"));
                assert_eq!(block.rows, vec!["region".to_string()]);
                assert_eq!(block.columns, vec!["region".to_string()]);
                assert_eq!(block.values.len(), 1);
                assert_eq!(block.totals, dash_ir::PivotTotals::Both);
                assert_eq!(block.page_size, Some(20));
            }
            LayoutNode::Component(dash_ir::Component::Image(block)) => {
                seen_image = true;
                assert_eq!(block.src, "assets/map.png");
                assert_eq!(block.alt, "Region map");
                assert_eq!(block.caption.as_deref(), Some("Pick a region"));
                assert_eq!(block.fit, dash_ir::ImageFit::Cover);
                assert_eq!(block.areas.len(), 1);
                assert!(block.areas_model.is_none());
            }
            LayoutNode::Component(dash_ir::Component::Button(block)) => {
                seen_button = true;
                assert_eq!(block.label, "Clear selections");
                assert_eq!(block.style, dash_ir::ButtonStyle::Danger);
                assert_eq!(
                    block.action.as_ref().map(|action| action.kind),
                    Some(dash_ir::ActionType::ResetSelections)
                );
            }
            _ => {}
        }
    }
    assert!(seen_gauge && seen_funnel && seen_pivot && seen_image && seen_button);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn view_and_clone_item_cover_gauge_funnel_pivot_image_and_button() {
    let root = temp_dir("clone-new");
    let text = r#"---
title: "Clone test"
sources:
  local: { ggsql_uri: "sqlite://:memory:" }
dimensions:
  region: { from: "region" }
  channel: { from: "channel" }
  group: { from: "group" }
params:
  region:
    type: select
    choices: [North, South]
    default: North
selections:
  funnel_pick:
    from: funnel_1
    on: click
    dimensions: [region]
    mode: toggle
    self: highlight
  pivot_pick:
    from: pivot_1
    on: click
    dimensions: [region, channel]
    mode: replace
    self: keep
  image_pick:
    from: image_1
    on: click
    dimensions: [group]
    mode: toggle
    self: highlight
models:
  sales:
    sql: "SELECT region, channel, revenue FROM sales"
metrics:
  revenue: { model: sales, expr: "sum(revenue)", format: usd, label: Revenue }
---
::: {.tabs}
::: {.tab id="overview" title="Overview"}
::: {.gauge id="gauge_1" title="Gauge" metric="revenue" min=0 max=100 col=1 row=1 w=3 h=4}
thresholds:
  - {to: 50, color: warning}
  - {to: 100, color: ok}
:::
::: {.funnel id="funnel_1" title="Funnel" col=4 row=1 w=4 h=4 selection_dimension="region"}
stages:
  - {metric: revenue, label: Revenue, value: rev}
:::
::: {.pivot id="pivot_1" title="Matrix" col=8 row=1 w=5 h=4}
model: sales
rows: [region]
columns: [channel]
values:
  - {column: revenue, agg: sum, label: Revenue, format: usd}
totals: both
:::
::: {.image id="image_1" src="assets/map.png" alt="Map" title="Map" col=1 row=5 w=4 h=3}
areas:
  - shape: rect
    x: 1
    y: 2
    w: 3
    h: 4
    label: Area
    selection: image_pick
    values: {group: A}
:::
::: {.button id="button_1" label="Reset" style="primary" col=5 row=5 w=2 h=1}
action: {type: set_param, name: region, value: North, mode: replace}
:::
:::
:::
"#;
    let dashboard = parse(text, &root);
    let view = view::dashboard_view(&dashboard);
    let items = view["tabs"][0]["items"].as_array().unwrap();
    let by_id = |id: &str| {
        items
            .iter()
            .find(|item| item["id"] == id)
            .unwrap_or_else(|| panic!("missing view item {id}"))
    };
    assert_eq!(by_id("gauge_1")["title"], "Gauge");
    assert_eq!(by_id("gauge_1")["metric"], "revenue");
    assert_eq!(by_id("gauge_1")["config"]["max"], 100.0);
    assert_eq!(
        by_id("funnel_1")["config"]["stages"][0]["metric"],
        "revenue"
    );
    assert_eq!(by_id("pivot_1")["model"], "sales");
    assert_eq!(by_id("pivot_1")["config"]["totals"], "both");
    assert_eq!(
        by_id("image_1")["config"]["areas"][0]["selection"],
        "image_pick"
    );
    assert_eq!(by_id("button_1")["label"], "Reset");
    assert_eq!(by_id("button_1")["config"]["action"]["type"], "set_param");
    for id in ["gauge_1", "funnel_1", "pivot_1", "image_1", "button_1"] {
        assert!(
            view["component_ids"]
                .as_array()
                .unwrap()
                .contains(&json!(id))
        );
    }

    let layout = grid_layout(&dashboard);
    let path_of = |id: &str| {
        layout.tabs[0]
            .items
            .iter()
            .find(|item| match item.node {
                LayoutNode::Component(dash_ir::Component::Gauge(card)) => {
                    card.id.as_deref() == Some(id)
                }
                LayoutNode::Component(dash_ir::Component::Funnel(block)) => {
                    block.id.as_deref() == Some(id)
                }
                LayoutNode::Component(dash_ir::Component::Pivot(block)) => {
                    block.id.as_deref() == Some(id)
                }
                LayoutNode::Component(dash_ir::Component::Image(block)) => {
                    block.id.as_deref() == Some(id)
                }
                LayoutNode::Component(dash_ir::Component::Button(block)) => {
                    block.id.as_deref() == Some(id)
                }
                _ => false,
            })
            .map(|item| item.path.clone())
            .unwrap_or_else(|| panic!("missing item {id}"))
    };
    // Clone each new component through clone_item.
    let mut updated = text.to_string();
    for (id, extra) in [
        ("gauge_1", json!({})),
        ("funnel_1", json!({})),
        ("pivot_1", json!({})),
        ("image_1", json!({})),
        ("button_1", json!({})),
    ] {
        let path = path_of(id);
        let mut op = json!({ "op": "clone_item", "path": path });
        if let Some(object) = op.as_object_mut() {
            for (key, value) in extra.as_object().unwrap() {
                object.insert(key.clone(), value.clone());
            }
        }
        updated = qmd::apply_operation(&updated, &root, &op).unwrap();
    }
    let cloned = parse(&updated, &root);
    let cloned_layout = grid_layout(&cloned);
    let cloned_items: Vec<_> = cloned_layout.tabs[0]
        .items
        .iter()
        .map(|item| item.node)
        .collect();
    let find = |pred: &dyn Fn(&LayoutNode) -> bool| -> usize {
        cloned_items.iter().filter(|node| pred(node)).count()
    };
    assert_eq!(
        find(
            &|n| matches!(n, LayoutNode::Component(dash_ir::Component::Gauge(c)) if c.id.as_deref() == Some("gauge_1-copy"))
        ),
        1
    );
    assert_eq!(
        find(
            &|n| matches!(n, LayoutNode::Component(dash_ir::Component::Funnel(b)) if b.id.as_deref() == Some("funnel_1-copy"))
        ),
        1
    );
    assert_eq!(
        find(
            &|n| matches!(n, LayoutNode::Component(dash_ir::Component::Pivot(b)) if b.id.as_deref() == Some("pivot_1-copy"))
        ),
        1
    );
    assert_eq!(
        find(
            &|n| matches!(n, LayoutNode::Component(dash_ir::Component::Image(b)) if b.id.as_deref() == Some("image_1-copy"))
        ),
        1
    );
    assert_eq!(
        find(
            &|n| matches!(n, LayoutNode::Component(dash_ir::Component::Button(b)) if b.id.as_deref() == Some("button_1-copy"))
        ),
        1
    );
    let gauge_copy = cloned_items
        .iter()
        .find_map(|n| match n {
            LayoutNode::Component(dash_ir::Component::Gauge(c))
                if c.id.as_deref() == Some("gauge_1-copy") =>
            {
                Some(c)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(gauge_copy.thresholds.len(), 2);
    assert_eq!(gauge_copy.title.as_deref(), Some("Gauge copy"));
    let funnel_copy = cloned_items
        .iter()
        .find_map(|n| match n {
            LayoutNode::Component(dash_ir::Component::Funnel(b))
                if b.id.as_deref() == Some("funnel_1-copy") =>
            {
                Some(b)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(funnel_copy.stages.len(), 1);
    let pivot_copy = cloned_items
        .iter()
        .find_map(|n| match n {
            LayoutNode::Component(dash_ir::Component::Pivot(b))
                if b.id.as_deref() == Some("pivot_1-copy") =>
            {
                Some(b)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(pivot_copy.totals, dash_ir::PivotTotals::Both);
    assert_eq!(pivot_copy.values.len(), 1);
    let image_copy = cloned_items
        .iter()
        .find_map(|n| match n {
            LayoutNode::Component(dash_ir::Component::Image(b))
                if b.id.as_deref() == Some("image_1-copy") =>
            {
                Some(b)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(image_copy.src, "assets/map.png");
    assert_eq!(image_copy.areas.len(), 1);
    assert_eq!(
        image_copy.areas[0].selection.as_deref(),
        Some("image_pick_copy")
    );
    let button_copy = cloned_items
        .iter()
        .find_map(|n| match n {
            LayoutNode::Component(dash_ir::Component::Button(b))
                if b.id.as_deref() == Some("button_1-copy") =>
            {
                Some(b)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(button_copy.label, "Reset copy");
    assert_eq!(button_copy.style, dash_ir::ButtonStyle::Primary);
    assert_eq!(
        button_copy.action.as_ref().map(|a| a.name.as_deref()),
        Some(Some("region"))
    );
    let selections = &cloned.frontmatter.selections;
    assert_eq!(selections["funnel_pick_copy"].from, "funnel_1-copy");
    assert_eq!(selections["pivot_pick_copy"].from, "pivot_1-copy");
    assert_eq!(selections["image_pick_copy"].from, "image_1-copy");
    // Original selections remain untouched on the originals.
    assert_eq!(selections["image_pick"].from, "image_1");
    let report = dash_semantics::validate(&cloned);
    assert!(
        report.is_valid(),
        "cloned dashboard invalid: {:#?}",
        report.diagnostics
    );
    let _ = fs::remove_dir_all(&root);
}

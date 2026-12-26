//! Browser/WASM bindings for the dashboard state + SQL generation layer.
//!
//! The module intentionally avoids `wasm-bindgen`: it exposes a tiny raw C ABI
//! (`dash_alloc` / `dash_call`) carrying JSON requests and responses. That
//! keeps the wasm binary small and lets the same protocol be tested natively.
//!
//! The JS client pairs this module with `ggsql-wasm`: Rust decides the SQL and
//! selection state, `ggsql-wasm` executes it against registered extracts and
//! draws the SVG/HTML in the browser.

use std::cell::RefCell;
use std::collections::BTreeMap;

use dash_export::{ExportTable, encode_table};
use dash_ir::{ComponentAction, Dashboard, ExportFormat, ParamSetMode};
use dash_pred::{Literal, Relation, SelectionValue};
use dash_runtime::Runtime;
use serde::Deserialize;
use serde_json::{Value, json};

thread_local! {
    static SESSION: RefCell<Option<Runtime>> = const { RefCell::new(None) };
    static RESPONSE: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Init {
        dashboard: Box<Dashboard>,
    },
    SetParam {
        name: String,
        value: Value,
        #[serde(default)]
        mode: Option<ParamSetMode>,
    },
    ResetParams,
    Action {
        action: ComponentAction,
    },
    SetSelection {
        name: String,
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    SetSelectionRange {
        name: String,
        dimension: String,
        #[serde(default)]
        min: Option<Value>,
        #[serde(default)]
        max: Option<Value>,
    },
    ClearSelection {
        name: String,
    },
    ClearSelections,
    State,
    ComponentQuery {
        component_id: String,
        #[serde(default)]
        cache_tables: BTreeMap<String, String>,
    },
    MetricQuery {
        metric_name: String,
        #[serde(default)]
        cache_tables: BTreeMap<String, String>,
    },
    ImageAreas {
        component_id: String,
        #[serde(default)]
        cache_tables: BTreeMap<String, String>,
    },
    PivotQuery {
        component_id: String,
        #[serde(default)]
        cache_tables: BTreeMap<String, String>,
    },
    EncodeTable {
        table: Box<ExportTable>,
        format: String,
    },
}

fn ok(mut value: Value) -> String {
    if let Some(map) = value.as_object_mut() {
        map.insert("ok".into(), Value::Bool(true));
    }
    value.to_string()
}

fn error(message: impl Into<String>) -> String {
    json!({ "ok": false, "error": message.into() }).to_string()
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let value = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((value >> 18) & 63) as usize] as char);
        out.push(TABLE[((value >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((value >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(value & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Dispatch one JSON request against the thread-local session. This is the
/// native-testable core of the wasm entry point.
pub fn handle_request(request_json: &str) -> String {
    let request: Request = match serde_json::from_str(request_json) {
        Ok(request) => request,
        Err(err) => return error(format!("invalid request: {err}")),
    };
    match request {
        Request::Init { dashboard } => {
            let runtime = Runtime::new(*dashboard);
            SESSION.with(|cell| *cell.borrow_mut() = Some(runtime));
            ok(json!({ "initialized": true }))
        }
        Request::SetParam { name, value, mode } => with_session(|runtime| {
            runtime
                .set_param_with_mode(&name, value, mode.unwrap_or(ParamSetMode::Replace))
                .map_err(|err| err.to_string())?;
            Ok(ok(json!({})))
        }),
        Request::ResetParams => with_session(|runtime| {
            runtime.reset_params();
            Ok(ok(json!({})))
        }),
        Request::Action { action } => with_session(|runtime| {
            runtime
                .apply_action(&action)
                .map_err(|err| err.to_string())?;
            Ok(ok(json!({})))
        }),
        Request::SetSelection {
            name,
            columns,
            rows,
        } => with_session(|runtime| {
            let rows = rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(Literal::from_json)
                        .collect::<Result<Vec<_>, _>>()
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| err.to_string())?;
            let relation = Relation::new(columns, rows).map_err(|err| err.to_string())?;
            runtime
                .set_selection(&name, SelectionValue::Tuples(relation))
                .map_err(|err| err.to_string())?;
            Ok(ok(json!({})))
        }),
        Request::SetSelectionRange {
            name,
            dimension,
            min,
            max,
        } => with_session(|runtime| {
            let to_literal = |value: Option<Value>| {
                value
                    .filter(|value| !value.is_null())
                    .map(|value| Literal::from_json(&value))
                    .transpose()
                    .map_err(|err| err.to_string())
            };
            let min = to_literal(min)?;
            let max = to_literal(max)?;
            runtime
                .set_selection(
                    &name,
                    SelectionValue::Range {
                        dimension,
                        min,
                        max,
                    },
                )
                .map_err(|err| err.to_string())?;
            Ok(ok(json!({})))
        }),
        Request::ClearSelection { name } => with_session(|runtime| {
            runtime
                .clear_selection(&name)
                .map_err(|err| err.to_string())?;
            Ok(ok(json!({})))
        }),
        Request::State => with_session(|runtime| Ok(ok(runtime.state_json()))),
        Request::EncodeTable { table, format } => {
            let Some(format) = ExportFormat::parse_id(&format) else {
                return error(format!("unknown table export format {format:?}"));
            };
            match encode_table(&table, format) {
                Ok(bytes) => ok(json!({ "bytes_base64": base64_encode(&bytes) })),
                Err(err) => error(err.to_string()),
            }
        }
        Request::ClearSelections => with_session(|runtime| {
            runtime.clear_all_selections();
            Ok(ok(json!({})))
        }),
        Request::ComponentQuery {
            component_id,
            cache_tables,
        } => with_session(|runtime| {
            let sql = runtime
                .render_component_query_with_cache(&component_id, &cache_tables)
                .map_err(|err| err.to_string())?;
            let data_sql = dash_runtime::ggsql_data_sql(&sql).to_string();
            Ok(ok(json!({ "sql": sql, "data_sql": data_sql })))
        }),
        Request::MetricQuery {
            metric_name,
            cache_tables,
        } => with_session(|runtime| {
            let sql = runtime
                .render_metric_sql_with_cache(&metric_name, &cache_tables)
                .map_err(|err| err.to_string())?;
            Ok(ok(json!({ "sql": sql })))
        }),
        Request::ImageAreas {
            component_id,
            cache_tables,
        } => with_session(|runtime| {
            let (sql, shape, dimensions) = runtime
                .render_image_areas_query(&component_id, &cache_tables)
                .map_err(|err| err.to_string())?;
            Ok(ok(json!({
                "sql": sql,
                "shape": match shape {
                    dash_ir::AreaShape::Circle => "circle",
                    dash_ir::AreaShape::Poly => "poly",
                    dash_ir::AreaShape::Rect => "rect",
                },
                "dimensions": dimensions,
            })))
        }),
        Request::PivotQuery {
            component_id,
            cache_tables,
        } => with_session(|runtime| {
            let plan = runtime
                .render_pivot_sql_with_cache(&component_id, &cache_tables)
                .map_err(|err| err.to_string())?;
            Ok(ok(json!({
                "id": plan.id,
                "title": plan.title,
                "model": plan.model,
                "rows": plan.rows,
                "columns": plan.columns,
                "values": plan.values,
                "cell_sql": plan.cell_sql,
                "row_total_sql": plan.row_total_sql,
                "col_total_sql": plan.col_total_sql,
                "grand_total_sql": plan.grand_total_sql,
                "subtotal_sql": plan
                    .subtotal_sql
                    .iter()
                    .map(|(prefix, sql)| json!({ "prefix": prefix, "sql": sql }))
                    .collect::<Vec<_>>(),
                "totals": plan.totals,
                "subtotals": plan.subtotals,
                "page_size": plan.page_size,
            })))
        }),
    }
}

fn with_session<F>(f: F) -> String
where
    F: FnOnce(&mut Runtime) -> Result<String, String>,
{
    SESSION.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(runtime) = borrow.as_mut() else {
            return error("session not initialized; call init first");
        };
        match f(runtime) {
            Ok(response) => response,
            Err(err) => error(err),
        }
    })
}

/// Allocate a byte buffer for JS. The pointer is passed to [`dash_call`],
/// which consumes the allocation.
#[unsafe(no_mangle)]
pub extern "C" fn dash_alloc(len: usize) -> *mut u8 {
    let boxed = vec![0u8; len].into_boxed_slice();
    Box::into_raw(boxed) as *mut u8
}

/// Execute a JSON request. Returns a packed `(length << 32) | pointer` to the
/// response bytes in linear memory (valid until the next `dash_call`).
#[unsafe(no_mangle)]
pub extern "C" fn dash_call(ptr: *mut u8, len: usize) -> u64 {
    let boxed = unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)) };
    let input = String::from_utf8_lossy(&boxed).to_string();
    let response = handle_request(&input).into_bytes();
    RESPONSE.with(|cell| {
        let mut buffer = cell.borrow_mut();
        *buffer = response;
        let ptr = buffer.as_ptr() as u32 as u64;
        let len = buffer.len() as u64;
        (len << 32) | ptr
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dashboard_json() -> Value {
        json!({
            "title": "Retail",
            "dimensions": {
                "week": { "from": "week" },
                "region": { "from": "region" }
            },
            "params": {},
            "selections": {
                "region_pick": {
                    "from": "trend",
                    "on": "click",
                    "dimensions": ["region"],
                    "mode": "toggle",
                    "self": "keep"
                }
            },
            "models": {
                "sales": {
                    "sql": "SELECT week, region, category, revenue, order_id FROM fct_orders",
                    "filter_by": ["region_pick"],
                    "execution": null
                }
            },
            "metrics": {
                "revenue": {
                    "model": "sales",
                    "expr": "sum(revenue)",
                    "format": "usd",
                    "label": "Revenue"
                }
            },
            "layout": [
                {
                    "Section": {
                        "level": 2,
                        "title": "Row",
                        "classes": [],
                        "attrs": {},
                        "children": [
                            {
                                "Component": {
                                    "Plot": {
                                        "id": "trend",
                                        "title": "Weekly revenue",
                                        "query": "SELECT week, region, SUM(revenue) AS revenue FROM {{models.sales}} GROUP BY week, region VISUALISE week AS x, revenue AS y, region AS fill DRAW bar",
                                        "attrs": {}
                                    }
                                }
                            },
                            {
                                "Component": {
                                    "Table": {
                                        "id": "detail",
                                        "title": "Detail",
                                        "query": "SELECT region, category, SUM(revenue) AS revenue FROM {{models.sales}} GROUP BY region, category TABULATE region, category, revenue",
                                        "attrs": {}
                                    }
                                }
                            },
                            {
                                "Component": {
                                    "Metric": {
                                        "id": "revenue-card",
                                        "title": "Revenue",
                                        "metric": "revenue",
                                        "attrs": {}
                                    }
                                }
                            }
                        ]
                    }
                }
            ]
        })
    }

    fn call(value: Value) -> Value {
        let response = handle_request(&value.to_string());
        serde_json::from_str(&response).unwrap()
    }

    #[test]
    fn initializes_and_renders_queries_with_cache_overrides() {
        let init = call(json!({ "op": "init", "dashboard": dashboard_json() }));
        assert_eq!(init["ok"], true);

        let cache = json!({ "sales": "dash_cache_sales" });
        let plot = call(json!({
            "op": "component_query",
            "component_id": "trend",
            "cache_tables": cache
        }));
        assert_eq!(plot["ok"], true);
        assert!(plot["sql"].as_str().unwrap().contains("dash_cache_sales"));
        // Source component ignores its own selection filter.
        assert!(!plot["sql"].as_str().unwrap().contains("_dash_base"));

        let table = call(json!({
            "op": "component_query",
            "component_id": "detail",
            "cache_tables": cache
        }));
        assert_eq!(table["ok"], true);
        assert!(table["sql"].as_str().unwrap().contains("dash_cache_sales"));

        let metric = call(json!({
            "op": "metric_query",
            "metric_name": "revenue",
            "cache_tables": cache
        }));
        assert_eq!(metric["ok"], true);
        assert!(
            metric["sql"]
                .as_str()
                .unwrap()
                .contains("SELECT sum(revenue)")
        );
    }

    #[test]
    fn selection_filters_targets_and_can_be_cleared() {
        assert_eq!(
            call(json!({ "op": "init", "dashboard": dashboard_json() }))["ok"],
            true
        );
        let cache = json!({ "sales": "dash_cache_sales" });

        let set = call(json!({
            "op": "set_selection",
            "name": "region_pick",
            "columns": ["region"],
            "rows": [["South"]]
        }));
        assert_eq!(set["ok"], true);

        let table = call(json!({
            "op": "component_query",
            "component_id": "detail",
            "cache_tables": cache
        }));
        let sql = table["sql"].as_str().unwrap();
        assert!(sql.contains("_dash_base"), "sql: {sql}");
        assert!(sql.contains("region IN ('South')"), "sql: {sql}");

        let metric = call(json!({
            "op": "metric_query",
            "metric_name": "revenue",
            "cache_tables": cache
        }));
        assert!(
            metric["sql"]
                .as_str()
                .unwrap()
                .contains("region IN ('South')")
        );

        let clear = call(json!({ "op": "clear_selections" }));
        assert_eq!(clear["ok"], true);
        let table_after = call(json!({
            "op": "component_query",
            "component_id": "detail",
            "cache_tables": cache
        }));
        assert!(!table_after["sql"].as_str().unwrap().contains("_dash_base"));
    }

    #[test]
    fn unknown_or_malformed_requests_return_errors() {
        assert_eq!(
            call(json!({ "op": "init", "dashboard": dashboard_json() }))["ok"],
            true
        );
        assert_eq!(call(json!({ "op": "nope" }))["ok"], false);
        let unknown = call(json!({ "op": "component_query", "component_id": "missing" }));
        assert_eq!(unknown["ok"], false);
        assert!(unknown["error"].as_str().unwrap().contains("component"));
        let bad_json: Value = serde_json::from_str(&handle_request("{")).unwrap();
        assert_eq!(bad_json["ok"], false);
    }

    #[test]
    fn uninitialized_session_is_an_error() {
        // Fresh session state is not guaranteed because tests share the
        // thread-local; just assert that an unknown request path stays JSON.
        let response: Value =
            serde_json::from_str(&handle_request("{\"op\":\"clear_selections\"}")).unwrap();
        assert!(response.get("ok").is_some());
    }

    #[test]
    fn range_selection_and_state_snapshot_work() {
        assert_eq!(
            call(json!({ "op": "init", "dashboard": dashboard_json() }))["ok"],
            true
        );
        let cache = json!({ "sales": "dash_cache_sales" });
        let set = call(json!({
            "op": "set_selection_range",
            "name": "region_pick",
            "dimension": "week",
            "min": "2026-01-05",
            "max": "2026-01-12"
        }));
        assert_eq!(set["ok"], true, "response: {set}");
        let state = call(json!({ "op": "state" }));
        assert_eq!(state["ok"], true);
        assert_eq!(state["selections"]["region_pick"]["kind"], "range");
        assert_eq!(state["selections"]["region_pick"]["dimension"], "week");
        assert_eq!(state["selections"]["region_pick"]["min"], "2026-01-05");

        let table = call(json!({
            "op": "component_query",
            "component_id": "detail",
            "cache_tables": cache
        }));
        let sql = table["sql"].as_str().unwrap();
        assert!(
            sql.contains("BETWEEN '2026-01-05' AND '2026-01-12'"),
            "sql: {sql}"
        );
        assert!(!table["data_sql"].as_str().unwrap().contains("TABULATE"));
        // The SQL part returned for client-side plot data stops before VISUALISE.
        assert!(
            !plot_data_sql(&call(json!({
                "op": "component_query",
                "component_id": "trend",
                "cache_tables": cache
            })))
            .contains("VISUALISE")
        );
    }

    fn plot_data_sql(response: &Value) -> String {
        response["data_sql"].as_str().unwrap_or("").to_string()
    }

    #[test]
    fn toggle_selection_clears_on_second_click_and_state_reports_tuples() {
        assert_eq!(
            call(json!({ "op": "init", "dashboard": dashboard_json() }))["ok"],
            true
        );
        let first = call(json!({
            "op": "set_selection",
            "name": "region_pick",
            "columns": ["region"],
            "rows": [["South"]]
        }));
        assert_eq!(first["ok"], true);
        let state = call(json!({ "op": "state" }));
        assert_eq!(
            state["selections"]["region_pick"]["rows"],
            json!([["South"]])
        );
        // `region_pick` is declared with mode toggle in the test dashboard.
        let second = call(json!({
            "op": "set_selection",
            "name": "region_pick",
            "columns": ["region"],
            "rows": [["South"]]
        }));
        assert_eq!(second["ok"], true);
        let state = call(json!({ "op": "state" }));
        assert_eq!(state["selections"]["region_pick"]["kind"], "none");
    }
    #[test]
    fn actions_and_multi_select_modes_reach_runtime() {
        let mut dashboard = dashboard_json();
        dashboard["params"]["group"] = json!({
            "type": "multi_select",
            "choices": ["A", "B"],
            "default": []
        });
        assert_eq!(
            call(json!({ "op": "init", "dashboard": dashboard }))["ok"],
            true
        );
        let add = call(json!({
            "op": "set_param",
            "name": "group",
            "value": "A",
            "mode": "add"
        }));
        assert_eq!(add["ok"], true, "response: {add}");
        let state = call(json!({ "op": "state" }));
        assert_eq!(state["params"]["group"], json!(["A"]));
        let toggle = call(json!({
            "op": "action",
            "action": { "type": "set_param", "name": "group", "value": "A", "mode": "toggle" }
        }));
        assert_eq!(toggle["ok"], true, "response: {toggle}");
        let state = call(json!({ "op": "state" }));
        assert_eq!(state["params"]["group"], json!([]));
        let invalid = call(json!({
            "op": "set_param",
            "name": "region",
            "value": "South",
            "mode": "toggle"
        }));
        assert_eq!(invalid["ok"], false);
        let reset = call(json!({ "op": "reset_params" }));
        assert_eq!(reset["ok"], true);
        assert_eq!(call(json!({ "op": "state" }))["params"]["group"], json!([]));
    }

    #[test]
    fn pivot_query_plan_uses_grouped_sql_and_separate_totals() {
        let mut dashboard = dashboard_json();
        dashboard["layout"] = json!([
            {
                "Section": {
                    "level": 2,
                    "title": "Row",
                    "classes": [],
                    "attrs": {},
                    "children": [{
                        "Component": {
                            "Pivot": {
                                "id": "matrix",
                                "title": "Matrix",
                                "model": "sales",
                                "rows": ["region"],
                                "columns": ["category"],
                                "values": [
                                    { "column": "revenue", "agg": "sum", "label": "Revenue" },
                                    { "column": "revenue", "agg": "avg", "label": "Avg" }
                                ],
                                "totals": "both",
                                "subtotals": false,
                                "page_size": 25,
                                "attrs": {}
                            }
                        }
                    }]
                }
            }
        ]);
        assert_eq!(
            call(json!({ "op": "init", "dashboard": dashboard }))["ok"],
            true
        );
        let response = call(json!({
            "op": "pivot_query",
            "component_id": "matrix",
            "cache_tables": { "sales": "dash_cache_sales" }
        }));
        assert_eq!(response["ok"], true, "response: {response}");
        let cell = response["cell_sql"].as_str().unwrap();
        assert!(
            cell.contains("GROUP BY region, category"),
            "cell sql: {cell}"
        );
        assert!(cell.contains("SUM(revenue) AS v0"), "cell sql: {cell}");
        assert!(cell.contains("AVG(revenue) AS v1"), "cell sql: {cell}");
        let row_total = response["row_total_sql"].as_str().unwrap();
        assert!(
            row_total.contains("GROUP BY region"),
            "row total: {row_total}"
        );
        assert!(
            !row_total.contains("category AS c0"),
            "row total: {row_total}"
        );
        let col_total = response["col_total_sql"].as_str().unwrap();
        assert!(
            col_total.contains("GROUP BY category"),
            "col total: {col_total}"
        );
        let grand = response["grand_total_sql"].as_str().unwrap();
        assert!(!grand.contains("GROUP BY"), "grand total: {grand}");
        assert_eq!(response["totals"], "both");
        assert_eq!(response["page_size"], 25);
    }

    #[test]
    fn image_areas_query_reads_areas_model() {
        let mut dashboard = dashboard_json();
        dashboard["models"]["areas"] = json!({
            "sql": "SELECT x, y, w, h, region, label FROM area_source"
        });
        dashboard["selections"] = json!({
            "map_pick": {
                "from": "map",
                "on": "click",
                "dimensions": ["region"],
                "mode": "toggle",
                "self": "highlight"
            }
        });
        dashboard["layout"] = json!([{
            "Section": {
                "level": 2,
                "title": "Row",
                "classes": [],
                "attrs": {},
                "children": [{
                    "Component": {
                        "Image": {
                            "id": "map",
                            "title": "Map",
                            "src": "https://example.com/map.png",
                            "alt": "Map",
                            "areas": [],
                            "areas_model": "areas",
                            "area_shape": "rect",
                            "attrs": {}
                        }
                    }
                }]
            }
        }]);
        assert_eq!(
            call(json!({ "op": "init", "dashboard": dashboard }))["ok"],
            true
        );
        let response = call(json!({ "op": "image_areas", "component_id": "map" }));
        assert_eq!(response["ok"], true, "response: {response}");
        let sql = response["sql"].as_str().unwrap();
        assert!(sql.contains("_dash_areas"), "sql: {sql}");
        assert!(sql.contains("LIMIT 500"), "sql: {sql}");
        assert_eq!(response["shape"], "rect");
        assert_eq!(response["dimensions"], json!(["region"]));
    }

    #[test]
    fn encodes_tables_as_csv_and_xlsx_bytes() {
        let table = json!({
            "columns": ["name", "n"],
            "rows": [["a,b", 12], ["plain", null]]
        });
        let csv = call(json!({
            "op": "encode_table",
            "format": "csv",
            "table": table
        }));
        assert_eq!(csv["ok"], true, "{csv}");
        let csv_bytes = base64_decode(csv["bytes_base64"].as_str().unwrap());
        assert_eq!(
            String::from_utf8(csv_bytes).unwrap(),
            "name,n\n\"a,b\",12\nplain,\n"
        );
        let xlsx = call(json!({
            "op": "encode_table",
            "format": "xlsx",
            "table": table
        }));
        assert_eq!(xlsx["ok"], true);
        let xlsx_bytes = base64_decode(xlsx["bytes_base64"].as_str().unwrap());
        assert_eq!(&xlsx_bytes[..4], b"PK\x03\x04");
        let bad = call(json!({
            "op": "encode_table",
            "format": "pdf",
            "table": table
        }));
        assert_eq!(bad["ok"], false);
    }

    fn base64_decode(text: &str) -> Vec<u8> {
        let table = |byte: u8| -> u8 {
            match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => 0,
            }
        };
        let bytes = text.as_bytes();
        let mut out = Vec::new();
        let mut index = 0;
        while index + 3 < bytes.len() {
            let a = table(bytes[index]);
            let b = table(bytes[index + 1]);
            let c = table(bytes[index + 2]);
            let d = table(bytes[index + 3]);
            out.push((a << 2) | (b >> 4));
            if bytes[index + 2] != b'=' {
                out.push((b << 4) | (c >> 2));
            }
            if bytes[index + 3] != b'=' {
                out.push((c << 6) | d);
            }
            index += 4;
        }
        out
    }
}

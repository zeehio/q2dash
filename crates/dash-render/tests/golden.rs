//! Golden snapshot test for the static dashboard renderer. Plot SVGs are
//! replaced by a placeholder so the snapshot is independent of system fonts
//! and SVG rasterisation details; layout/markup/CSS/table/extracts stay
//! byte-for-byte checked.

use std::path::PathBuf;

use dash_q2_adapter::parse_dashboard;
use dash_render::{RenderOptions, render_dashboard_with_options};
use dash_runtime::Runtime;
use ggsql::reader::{Reader, SqliteReader};

const QMD: &str = r#"---
title: "Golden"
sources:
  local: { ggsql_uri: "sqlite://:memory:" }
dimensions:
  region: { from: "region" }
params:
  region:
    type: select
    label: Region
    choices: [all, North, South]
    default: all
selections:
  region_pick:
    from: trend
    on: click
    dimensions: [region]
    self: highlight
models:
  sales:
    sql: |
      SELECT region, revenue FROM fct_orders
      WHERE ({{params.region}} = 'all' OR region = {{params.region}})
    filter_by: [region_pick]
    execution:
      initial: warehouse
      interactions: auto
      materialize: session_cache
      ttl: 15m
      extract:
        max_rows: 10
        max_bytes: 1MB
        allow_browser: true
        columns: [region, revenue]
metrics:
  revenue:
    model: sales
    expr: "sum(revenue)"
    format: usd
    label: Revenue
---

::: {.input param="region"}
:::

## Row

```{ggsql}
#| id: trend
#| title: "Revenue by region"
SELECT region, SUM(revenue) AS revenue FROM {{models.sales}} GROUP BY region
VISUALISE region AS x, revenue AS y DRAW bar
```

```{ggsql}
#| id: detail
#| title: "Detail"
SELECT region, SUM(revenue) AS revenue FROM {{models.sales}} GROUP BY region
TABULATE region, revenue
```

::: {.kpi metric="revenue" title="Revenue"}
:::
"#;

fn normalize(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find("<svg") {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        if let Some(end) = after.find("</svg>") {
            out.push_str("<svg data-golden-plot=\"true\"></svg>");
            rest = &after[end + "</svg>".len()..];
        } else {
            out.push_str(after);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

#[test]
fn static_dashboard_matches_golden() {
    let dashboard = parse_dashboard(QMD).expect("qmd parses");
    let reader = SqliteReader::from_connection_string("sqlite://:memory:").unwrap();
    reader
        .execute_sql("CREATE TABLE fct_orders (region TEXT, revenue REAL)")
        .unwrap();
    reader
        .execute_sql("INSERT INTO fct_orders VALUES ('North', 100), ('South', 75)")
        .unwrap();
    let runtime = Runtime::new(dashboard.clone());
    let html =
        render_dashboard_with_options(&dashboard, &runtime, &reader, &RenderOptions::default())
            .unwrap();
    let actual = normalize(&html);
    let golden =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/small_dashboard.html");
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(golden.parent().unwrap()).unwrap();
        std::fs::write(&golden, &actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&golden).expect("golden file exists");
    if actual != expected {
        let mut report = String::new();
        for (index, (left, right)) in actual.lines().zip(expected.lines()).enumerate() {
            if left != right {
                report.push_str(&format!(
                    "line {}:\n  actual:   {left}\n  expected: {right}\n",
                    index + 1
                ));
                break;
            }
        }
        panic!(
            "rendered HTML differs from golden {} (run with UPDATE_GOLDEN=1 to refresh)\n{report}",
            golden.display()
        );
    }
}

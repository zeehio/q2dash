//! Regression test: ggsql's boxplot stat emits FLOOR/CEIL, which the bundled
//! SQLite build lacks. `UriReader` must route SQLite through the compatibility
//! dialect so boxplots render from SQLite dashboards.

use dash_exec::{UriReader, dialect_for_reader, open_uri_reader};
use dash_q2_adapter::parse_dashboard;
use dash_render::render_dashboard;
use dash_runtime::Runtime;
use ggsql::reader::Reader;

#[test]
fn sqlite_boxplot_renders_without_math_functions() {
    let reader: UriReader = open_uri_reader("sqlite://:memory:").unwrap();
    reader
        .execute_sql("CREATE TABLE penguins (species TEXT, mass REAL)")
        .unwrap();
    reader
        .execute_sql(
            "INSERT INTO penguins VALUES \
             ('Adelie', 3000), ('Adelie', 3400), ('Adelie', 3700), ('Adelie', 4000), ('Adelie', 4700), \
             ('Gentoo', 4300), ('Gentoo', 4800), ('Gentoo', 5000), ('Gentoo', 5500), ('Gentoo', 6300)",
        )
        .unwrap();
    let qmd = r#"---
title: "Boxplot"
sources:
  local: { ggsql_uri: "sqlite://:memory:" }
---

```{ggsql}
#| id: mass_box
#| title: "Body mass by species"
SELECT species, mass FROM penguins
VISUALISE species AS x, mass AS y
DRAW boxplot
```
"#;
    let dashboard = parse_dashboard(qmd).unwrap();
    let runtime = Runtime::new(dashboard.clone()).with_dialect(dialect_for_reader(&reader));
    let html = render_dashboard(&dashboard, &runtime, &reader).expect("boxplot renders");
    assert!(html.contains("Body mass by species"), "{html}");
    let svg_start = html.find("<svg").expect("SVG output");
    let svg_end = html[svg_start..].find("</svg>").expect("SVG end") + svg_start;
    let svg = &html[svg_start..svg_end];
    assert!(svg.contains("<path"), "boxplot marks missing: {svg}");
    assert!(
        html.contains("data-component=\"mass_box\""),
        "component wrapper missing"
    );
}

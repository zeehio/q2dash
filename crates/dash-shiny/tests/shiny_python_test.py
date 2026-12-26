#!/usr/bin/env python3
"""Server-side integration test for the generated Shiny for Python app.

Run after `cargo run -p dash-shiny --example generate_retail_python`:
    python3 crates/dash-shiny/tests/shiny_python_test.py target/shiny-retail-py

Uses shiny.testserver (in-memory, no browser) to exercise direct PyO3
bindings, first-class plot/table/KPI outputs, native parameter input,
first-class selection_<name> input and the clear button.
"""

import os
import sys
from pathlib import Path

from shiny.testserver import test_server


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def output_html(output):
    value = output.value
    if isinstance(value, dict):
        return value.get("html", "")
    return str(value)


def main():
    app_dir = Path(sys.argv[1] if len(sys.argv) > 1 else "target/shiny-retail-py").resolve()
    sys.path.insert(0, str(app_dir))
    os.chdir(app_dir)
    import app as generated_app

    class FakeSession:
        user_data = {"dash_credentials": {"DATABRICKS_HOST": "viewer-host"}}

    creds = generated_app.viewer_credentials(FakeSession())
    check(creds.get("DATABRICKS_HOST") == "viewer-host", "per-viewer credentials hook")

    gene_control = str(
        generated_app.build_control(
            "gene",
            {"kind": "search_select", "label": "Gene", "default": "TP53", "limit": 5, "min_chars": 1},
        )
    )
    check("param_gene" in gene_control, "search_select control id")
    check("dashSearchSelectLoad" in gene_control, "search_select uses the async selectize loader")
    check('"loadThrottle": 200' in gene_control, "search_select debounces queries")
    search_js = (app_dir / "www" / "dash-search-select.js").read_text(encoding="utf-8")
    check("dashSearchSelectLoad" in search_js, "search select JS helper present")
    check("addCustomMessageHandler" in search_js, "search select message handler present")

    with test_server(app_dir / "app.py", timeout_secs=20) as ts:
        layout = output_html(ts.get_output("dashboard_content"))
        check("out_trend" in layout, "layout has trend output")
        check("out_detail" in layout, "layout has detail output")
        check("out_layout_1_children_0" in layout, "layout has KPI output")
        check("dash-shiny-export-link" in layout, "layout has export links")
        check('data-dash-export-format="csv"' in layout, "layout has csv export link")
        check('data-dash-export-format="png"' not in layout, "png export is browser-side")
        download = ts.get_output("dash_export_out_detail_csv")
        check(
            "dash_export_out_detail_csv" in str(download.value),
            "detail csv download output is registered",
        )

        plot = output_html(ts.get_output("out_trend"))
        check("<svg" in plot, "plot is a first-class Shiny output")
        check("data-dash-mark" in plot, "plot marks annotated")
        table = output_html(ts.get_output("out_detail"))
        check("<table" in table, "table is a first-class Shiny output")
        kpi = output_html(ts.get_output("out_layout_1_children_0"))
        check("$550" in kpi, "KPI output renders revenue")

        ts.set_inputs(param_region="South")
        ts.flush()
        table = output_html(ts.get_output("out_detail"))
        kpi = output_html(ts.get_output("out_layout_1_children_0"))
        check("$200" in kpi, "South parameter revenue KPI")
        check(">75</td>" in table, "South rows rendered")
        check(">300</td>" not in table, "North rows filtered by parameter")

        ts.set_inputs(param_region="all")
        ts.flush()
        ts.set_inputs(
            selection_region_pick={
                "kind": "tuples",
                "columns": ["region"],
                "rows": [["North"]],
                "nonce": 1,
            }
        )
        ts.flush()
        kpi = output_html(ts.get_output("out_layout_1_children_0"))
        table = output_html(ts.get_output("out_detail"))
        chips = output_html(ts.get_output("selection_chips"))
        check("$350" in kpi, "North selection revenue KPI")
        check(">300</td>" in table, "North rows shown after selection")
        check(">75</td>" not in table, "South rows filtered by selection")
        check("region_pick" in chips, "selection chip output shown")

        ts.set_inputs(clear_selections=1)
        ts.flush()
        kpi = output_html(ts.get_output("out_layout_1_children_0"))
        table = output_html(ts.get_output("out_detail"))
        check("$550" in kpi, "cleared selection restores total")
        check(">75</td>" in table, "cleared selection restores South rows")

    print("Shiny for Python app server test passed")


if __name__ == "__main__":
    main()

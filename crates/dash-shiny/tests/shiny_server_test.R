# Server-side integration test for the generated Shiny for R app (run after
# `cargo run -p dash-shiny --example generate_retail`):
#   Rscript crates/dash-shiny/tests/shiny_server_test.R target/shiny-retail
#
# Uses shiny::testServer so no browser is required. It exercises direct
# extendr bindings, first-class plot/table/KPI outputs, native parameter input,
# first-class selection_<name> input and the clear button.

args <- commandArgs(trailingOnly = TRUE)
app_dir <- if (length(args) >= 1) args[1] else "target/shiny-retail"
setwd(app_dir)

suppressPackageStartupMessages(library(shiny))
source("app.R")

check <- function(condition, message) {
  if (!isTRUE(condition)) stop(paste("assertion failed:", message))
}

# Per-viewer credentials hook: session$userData and Bearer token mapping.
hook_creds <- viewer_credentials(list(
  userData = list(dash_credentials = list(DATABRICKS_HOST = "viewer-host")),
  request = list()
))
check(identical(hook_creds$DATABRICKS_HOST, "viewer-host"), "userData credentials hook")
bearer_creds <- viewer_credentials(list(
  userData = list(),
  request = list(HTTP_AUTHORIZATION = "Bearer viewer-token")
))
check(identical(bearer_creds$DATABRICKS_TOKEN, "viewer-token"), "Bearer token becomes DATABRICKS_TOKEN")

# Async search_select uses selectize with server-side choice loading.
gene_control <- paste(as.character(build_control("gene", list(
  kind = "search_select", label = "Gene", default = "TP53", limit = 5, min_chars = 1
))), collapse = "")
check(grepl("param_gene", gene_control, fixed = TRUE), "search_select control id")
check(grepl("selectize", gene_control, fixed = TRUE), "search_select is a selectize control")
search_js <- paste(readLines(file.path("www", "dash-search-select.js"), warn = FALSE), collapse = "\n")
check(grepl("dashSearchSelectLoad", search_js, fixed = TRUE), "search select JS helper present")
check(grepl("addCustomMessageHandler", search_js, fixed = TRUE), "search select message handler present")

testServer(server, {
  session$flushReact()
  layout_html <- paste(output$dashboard_content, collapse = "")
  check(grepl("out_trend", layout_html, fixed = TRUE), "layout has trend output")
  check(grepl("out_detail", layout_html, fixed = TRUE), "layout has detail output")
  check(grepl("out_layout_1_children_0", layout_html, fixed = TRUE), "layout has KPI output")

  plot_html <- paste(output$out_trend, collapse = "")
  check(grepl("<svg", plot_html, fixed = TRUE), "plot is a first-class Shiny output")
  check(grepl("data-dash-mark", plot_html, fixed = TRUE), "plot marks annotated")
  table_html <- paste(output$out_detail, collapse = "")
  check(grepl("<table", table_html, fixed = TRUE), "table is a first-class Shiny output")
  kpi_html <- paste(output$out_layout_1_children_0, collapse = "")
  check(grepl("$550", kpi_html, fixed = TRUE), "KPI output renders revenue")

  # Native parameter input updates component outputs separately.
  session$setInputs(param_region = "South")
  session$flushReact()
  table_html <- paste(output$out_detail, collapse = "")
  kpi_html <- paste(output$out_layout_1_children_0, collapse = "")
  check(grepl("$200", kpi_html, fixed = TRUE), "South parameter revenue KPI")
  check(grepl(">75</td>", table_html, fixed = TRUE), "South rows rendered")
  check(!grepl(">300</td>", table_html, fixed = TRUE), "North rows filtered by parameter")

  # Component exports come from native download handlers and follow state.
  layout_html <- paste(output$dashboard_content, collapse = "")
  check(grepl("dash-shiny-export-link", layout_html, fixed = TRUE), "export links rendered")
  check(grepl('data-dash-export-format="csv"', layout_html, fixed = TRUE), "csv export link rendered")
  check(!grepl('data-dash-export-format="png"', layout_html, fixed = TRUE), "png export is browser-side")
  filtered_path <- output$dash_export_out_detail_csv
  check(grepl("retail-detail.csv$", filtered_path), "export filename follows dashboard-component")
  filtered_csv <- paste(readLines(filtered_path, warn = FALSE), collapse = "\n")
  check(grepl("South,A,75", filtered_csv, fixed = TRUE), "filtered export contains South row")
  check(!grepl("North", filtered_csv, fixed = TRUE), "filtered export excludes North rows")

  # First-class selection_region_pick input updates outputs and chips.
  session$setInputs(param_region = "all")
  session$flushReact()
  session$setInputs(selection_region_pick = list(
    kind = "tuples",
    columns = list("region"),
    rows = list(list("North")),
    nonce = 1
  ))
  session$flushReact()
  kpi_html <- paste(output$out_layout_1_children_0, collapse = "")
  table_html <- paste(output$out_detail, collapse = "")
  chips_html <- paste(output$selection_chips, collapse = "")
  check(grepl("$350", kpi_html, fixed = TRUE), "North selection revenue KPI")
  check(grepl(">300</td>", table_html, fixed = TRUE), "North rows shown after selection")
  check(!grepl(">75</td>", table_html, fixed = TRUE), "South rows filtered by selection")
  check(grepl("region_pick", chips_html, fixed = TRUE), "selection chip output shown")

  session$setInputs(clear_selections = 1)
  session$flushReact()
  kpi_html <- paste(output$out_layout_1_children_0, collapse = "")
  table_html <- paste(output$out_detail, collapse = "")
  check(grepl("$550", kpi_html, fixed = TRUE), "cleared selection restores total")
  check(grepl(">75</td>", table_html, fixed = TRUE), "cleared selection restores South rows")

  # Plot image export returns a clean SVG with the native filename.
  svg_path <- output$dash_export_out_trend_svg
  check(grepl("retail-trend.svg$", svg_path), "svg export filename")
  svg_text <- paste(readLines(svg_path, warn = FALSE), collapse = "\n")
  check(grepl("<svg", svg_text, fixed = TRUE), "svg export content")
  check(!grepl("data-dash-mark", svg_text, fixed = TRUE), "svg export is clean")
})

cat("Shiny app server test passed\n")

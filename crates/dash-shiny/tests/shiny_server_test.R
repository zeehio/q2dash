# Server-side integration test for the generated Shiny app (run after
# `cargo run -p dash-shiny --example generate_retail`):
#   Rscript crates/dash-shiny/tests/shiny_server_test.R target/shiny-retail
#
# Uses shiny::testServer so no browser is required. It exercises initial
# render, native parameter input, table-cell selection event and clear button.

args <- commandArgs(trailingOnly = TRUE)
app_dir <- if (length(args) >= 1) args[1] else "target/shiny-retail"
setwd(app_dir)

suppressPackageStartupMessages(library(shiny))
source("app.R")

check <- function(condition, message) {
  if (!isTRUE(condition)) stop(paste("assertion failed:", message))
}

testServer(server, {
  session$flushReact()
  html <- paste(output$dashboard_content, collapse = "")
  check(grepl("$550", html, fixed = TRUE), "initial revenue KPI")

  session$setInputs(param_region = "South")
  session$flushReact()
  html <- paste(output$dashboard_content, collapse = "")
  check(grepl("$200", html, fixed = TRUE), "South parameter revenue KPI")
  check(!grepl(">300<", html, fixed = TRUE), "North rows filtered by parameter")

  session$setInputs(param_region = "all")
  session$flushReact()
  session$setInputs(selection_event = list(
    name = "region_pick",
    columns = list("region"),
    rows = list(list("North")),
    nonce = 1
  ))
  session$flushReact()
  html <- paste(output$dashboard_content, collapse = "")
  check(grepl("$350", html, fixed = TRUE), "North selection revenue KPI")
  check(grepl(">300<", html, fixed = TRUE), "North rows shown after selection")
  check(!grepl(">75<", html, fixed = TRUE), "South rows filtered by selection")

  session$setInputs(clear_selections = 1)
  session$flushReact()
  html <- paste(output$dashboard_content, collapse = "")
  check(grepl("$550", html, fixed = TRUE), "cleared selection restores total")
  check(grepl(">75<", html, fixed = TRUE), "cleared selection restores South rows")
})

cat("Shiny app server test passed\n")

// Node integration smoke test: dash-wasm (Rust state/SQL) + ggsql-wasm
// (SQLite execution and SVG/HTML rendering) over an embedded extract.
//
// Run:
//   cargo build -p dash-wasm --target wasm32-unknown-unknown --release
//   npm test   (from crates/dash-wasm)

import fs from "node:fs";
import { fileURLToPath } from "node:url";
import path from "node:path";
import initGgsql, { GgsqlContext } from "ggsql-wasm";
import { ClientDashboard } from "../client/dash-client.mjs";

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, "../../..");

const ggsqlWasm = fs.readFileSync(
  path.join(here, "../node_modules/ggsql-wasm/dist/ggsql_wasm_bg.wasm"),
);
await initGgsql(ggsqlWasm);

const dashWasmBytes = fs.readFileSync(
  path.join(repoRoot, "target/wasm32-unknown-unknown/release/dash_wasm.wasm"),
);
const { instance } = await WebAssembly.instantiate(dashWasmBytes, {});

const dashboard = {
  title: "Retail",
  dimensions: {
    week: { from: "week" },
    region: { from: "region" },
  },
  params: {},
  selections: {
    region_pick: {
      from: "trend",
      on: "click",
      dimensions: ["region"],
      mode: "toggle",
      self: "keep",
    },
  },
  models: {
    sales: {
      sql: "SELECT week, region, category, revenue, order_id FROM fct_orders",
      filter_by: ["region_pick"],
      execution: null,
    },
  },
  metrics: {
    revenue: {
      model: "sales",
      expr: "sum(revenue)",
      format: "usd",
      label: "Revenue",
    },
    orders: {
      model: "sales",
      expr: "count(distinct order_id)",
      format: "int",
      label: "Orders",
    },
  },
  layout: [
    {
      Section: {
        level: 2,
        title: "Row",
        classes: [],
        attrs: {},
        children: [
          {
            Component: {
              Plot: {
                id: "trend",
                title: "Weekly revenue",
                query:
                  "SELECT week, region, SUM(revenue) AS revenue FROM {{models.sales}} GROUP BY week, region VISUALISE week AS x, revenue AS y, region AS fill DRAW bar",
                attrs: {},
              },
            },
          },
          {
            Component: {
              Table: {
                id: "detail",
                title: "Detail",
                query:
                  "SELECT region, category, SUM(revenue) AS revenue FROM {{models.sales}} GROUP BY region, category TABULATE region, category, revenue",
                attrs: {},
              },
            },
          },
          {
            Component: {
              Metric: {
                id: "revenue-card",
                title: "Revenue",
                metric: "revenue",
                attrs: {},
              },
            },
          },
        ],
      },
    },
  ],
};

const extracts = {
  sales: {
    model: "sales",
    columns: ["week", "region", "category", "revenue", "order_id"],
    requested_columns: ["week", "region", "category", "revenue", "order_id"],
    row_count: 5,
    rows: [
      ["2026-01-05", "North", "A", "100", "o1"],
      ["2026-01-05", "North", "B", "50", "o2"],
      ["2026-01-12", "North", "A", "200", "o3"],
      ["2026-01-12", "South", "A", "75", "o4"],
      ["2026-01-19", "South", "B", "125", "o5"],
    ],
  },
};

function assert(condition, message) {
  if (!condition) {
    throw new Error(`assertion failed: ${message}`);
  }
}

const ctx = new GgsqlContext();
const client = new ClientDashboard({
  wasm: instance.exports,
  ggsqlContext: ctx,
  dashboard,
  extracts,
});

assert(client.renderMetric("revenue", "usd") === "$550", "initial revenue KPI");
assert(client.renderMetric("orders", "int") === "5", "initial orders KPI");

const svg = client.renderPlot("trend", 800, 400);
assert(svg.startsWith("<svg"), "plot renders as SVG");
assert(svg.length > 1000, "plot SVG has content");

const table = client.renderTable("detail");
assert(table.includes("<table"), "table renders as HTML");
assert(table.includes("300"), "table includes North total");
assert(table.includes("South"), "table includes South rows");

// Selection/cross-filter happens entirely in the browser/WASM now.
client.setSelection("region_pick", ["region"], [["South"]]);
assert(client.renderMetric("revenue", "usd") === "$200", "filtered revenue KPI");
assert(client.renderMetric("orders", "int") === "2", "filtered orders KPI");
const filteredTable = client.renderTable("detail");
assert(filteredTable.includes("75"), "filtered table has South A");
assert(filteredTable.includes("125"), "filtered table has South B");
assert(!filteredTable.includes("300"), "filtered table drops North total");
const filteredSvg = client.renderPlot("trend", 800, 400);
assert(filteredSvg.startsWith("<svg"), "source plot still renders");

client.clearSelections();
assert(client.renderMetric("revenue", "usd") === "$550", "cleared selection restores total");

// Range selections (brush) filter numeric/string dimensions with BETWEEN.
client.setSelectionRange("region_pick", "week", "2026-01-12", "2026-01-12");
assert(client.renderMetric("revenue", "usd") === "$275", "range selection filters revenue");
assert(client.renderMetric("orders", "int") === "2", "range selection filters orders");
const rangeState = client.getState();
assert(rangeState.selections.region_pick.kind === "range", "state reports range kind");
assert(rangeState.selections.region_pick.dimension === "week", "state reports range dimension");
client.clearSelections();

// Toggle mode: adding the same tuple twice removes it.
client.setSelection("region_pick", ["region"], [["North"]]);
assert(client.getState().selections.region_pick.kind === "tuples", "tuple selection stored");
client.setSelection("region_pick", ["region"], [["North"]]);
assert(client.getState().selections.region_pick.kind === "none", "toggle removes selection");

// Plot rows are available through the component query's data SQL.
const trendData = client.plotData("trend");
assert(Array.isArray(trendData.columns) && trendData.columns.includes("region"), "plot data columns");
assert(trendData.rows.length === 4, "plot data rows");
const query = client.componentQuery("trend");
assert(typeof query.data_sql === "string" && !query.data_sql.includes("VISUALISE"), "data SQL strips VISUALISE");

console.log("dash-wasm client smoke test passed");

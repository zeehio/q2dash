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

// New components: gauge/funnel metric values, pivot SQL plan + client matrix
// data, dynamic image areas and button/action parameter modes in WASM.
{
  const ctx2 = new GgsqlContext();
  const dashboard2 = {
    title: "Components",
    dimensions: {
      region: { from: "region" },
      category: { from: "category" },
    },
    params: {
      group: { type: "multi_select", choices: ["A", "B"], default: [] },
    },
    selections: {
      pivot_pick: {
        from: "pivot",
        on: "click",
        dimensions: ["region", "category"],
        mode: "toggle",
        self: "highlight",
      },
      map_pick: {
        from: "map",
        on: "click",
        dimensions: ["region"],
        mode: "toggle",
        self: "highlight",
      },
    },
    models: {
      sales: { sql: "SELECT region, category, revenue FROM fct_orders" },
      areas: { sql: "SELECT x, y, w, h, region, label FROM area_source" },
    },
    metrics: {
      revenue: { model: "sales", expr: "sum(revenue)", format: "usd", label: "Revenue" },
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
                Gauge: {
                  id: "gauge",
                  title: "Revenue",
                  metric: "revenue",
                  min: 0,
                  max: 800,
                  target: 700,
                  thresholds: [],
                  attrs: {},
                },
              },
            },
            {
              Component: {
                Pivot: {
                  id: "pivot",
                  title: "Matrix",
                  model: "sales",
                  rows: ["region"],
                  columns: ["category"],
                  values: [
                    { column: "revenue", agg: "sum", label: "Revenue", format: "usd" },
                    { column: "category", agg: "concat", label: "Categories", separator: "|", distinct: true, order: "asc" },
                  ],
                  totals: "both",
                  subtotals: false,
                  page_size: 50,
                  attrs: {},
                },
              },
            },
            {
              Component: {
                Image: {
                  id: "map",
                  title: "Map",
                  src: "https://example.com/map.png",
                  alt: "Map",
                  areas: [],
                  areas_model: "areas",
                  area_shape: "rect",
                  attrs: {},
                },
              },
            },
          ],
        },
      },
    ],
  };
  const extracts2 = {
    sales: {
      model: "sales",
      columns: ["region", "category", "revenue"],
      rows: [
        ["North", "A", "100"],
        ["North", "B", "50"],
        ["South", "A", "75"],
        ["South", "A", "25"],
      ],
    },
    areas: {
      model: "areas",
      columns: ["x", "y", "w", "h", "region", "label"],
      rows: [
        ["10", "10", "20", "20", "North", "North area"],
        ["40", "10", "20", "20", "South", "South area"],
      ],
    },
  };
  const client2 = new ClientDashboard({
    wasm: instance.exports,
    ggsqlContext: ctx2,
    dashboard: dashboard2,
    extracts: extracts2,
  });
  assert(Number(client2.renderMetricRaw("revenue")) === 250, "raw metric value for gauge/funnel");
  client2.setParam("group", "A", "add");
  assert(JSON.stringify(client2.getState().params.group) === '["A"]', "add mode works in WASM");
  client2.applyAction({ type: "set_param", name: "group", value: "A", mode: "toggle" });
  assert(JSON.stringify(client2.getState().params.group) === "[]", "toggle action works in WASM");

  const matrix = client2.pivotMatrix("pivot");
  assert(matrix.plan.cell_sql.includes("GROUP BY region, category"), "pivot plan groups in SQL");
  assert(matrix.cell.rows.length === 3, "pivot cell rows");
  assert(matrix.rowTotals && matrix.rowTotals.rows.length === 2, "pivot row totals query");
  assert(matrix.colTotals && matrix.colTotals.rows.length === 2, "pivot column totals query");
  assert(matrix.grandTotal && Number(matrix.grandTotal.rows[0][0]) === 250, "pivot grand total");
  const northRow = matrix.cell.rows.find((row) => row[0] === "North" && row[1] === "A");
  assert(northRow && Number(northRow[2]) === 100, "pivot cell aggregate");
  assert(String(northRow[3]) === "A", "pivot concat aggregate");

  const areas = client2.imageAreas("map");
  assert(Array.isArray(areas.rows) && areas.rows.length === 2, "image areas rows");
  assert(areas.columns.includes("region") && areas.columns.includes("label"), "image areas columns");

  client2.setSelection("map_pick", ["region"], [["North"]]);
  assert(client2.getState().selections.map_pick.kind === "tuples", "image selection stored");
  client2.clearSelections();

  const csv = new TextDecoder().decode(
    client2.encodeTable("csv", {
      columns: ["name", "n"],
      rows: [["a,b", 12], ["plain", null]],
    }),
  );
  assert(csv === 'name,n\n"a,b",12\nplain,\n', "encode_table CSV: " + JSON.stringify(csv));
  const xlsx = client2.encodeTable("xlsx", {
    columns: ["name", "n"],
    rows: [["a,b", 12]],
  });
  assert(xlsx[0] === 0x50 && xlsx[1] === 0x4b, "encode_table XLSX is a ZIP");
}

console.log("dash-wasm client smoke test passed");

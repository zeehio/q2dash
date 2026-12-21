// DOM binding test with jsdom and a fake rendering client.
//
// Run:
//   npm install
//   npm test

import { JSDOM } from "jsdom";
import { bindDashboardDom } from "../client/dash-client.mjs";

function assert(condition, message) {
  if (!condition) throw new Error(`assertion failed: ${message}`);
}

const html = `<!DOCTYPE html><html><body>
<script type="application/json" id="dash-selections">
{"region_pick":{"from":"trend","on":"click","dimensions":["region"],"mode":"toggle","self":"keep"}}
</script>
<div data-kind="metric" data-metric="revenue" data-format="usd">
  <div class="kpi-value" data-kpi-value>$550</div>
</div>
<div data-kind="table" data-component="detail">
  <table><thead><tr><th>region</th><th>revenue</th></tr></thead>
  <tbody><tr><td>South</td><td>75</td></tr></tbody></table>
</div>
<div data-kind="plot" data-component="trend" data-width="800" data-height="400"></div>
<button type="button" data-clear-selections>Clear selections</button>
</body></html>`;

const dom = new JSDOM(html);
const document = dom.window.document;
const calls = [];

let filtered = false;
const client = {
  setSelection(name, columns, rows) {
    calls.push(["selection", name, columns, rows]);
    filtered = true;
  },
  clearSelections() {
    calls.push(["clear"]);
    filtered = false;
  },
  setParam(name, value) {
    calls.push(["param", name, value]);
  },
  renderPlot(id, width, height) {
    return `<svg data-id="${id}" data-width="${width}" data-height="${height}"></svg>`;
  },
  renderTable(id) {
    const rows = filtered
      ? "<tr><td>South</td><td>75</td></tr>"
      : "<tr><td>North</td><td>300</td></tr><tr><td>South</td><td>75</td></tr>";
    return `<table data-id="${id}"><thead><tr><th>region</th><th>revenue</th></tr></thead><tbody>${rows}</tbody></table>`;
  },
  renderMetric(metric) {
    return filtered ? "$200" : "$550";
  },
};

const binding = bindDashboardDom(client, document);
assert(typeof binding.rerender === "function", "bind returns rerender");

// Click the region cell in the table -> selects region=South and rerenders.
const regionCell = document.querySelector("tbody td");
regionCell.dispatchEvent(new dom.window.MouseEvent("click", { bubbles: true }));
assert(calls.length === 1, "one call recorded");
assert(calls[0][0] === "selection", "setSelection called");
assert(calls[0][1] === "region_pick", "selection name");
assert(JSON.stringify(calls[0][2]) === '["region"]', "selection columns");
assert(JSON.stringify(calls[0][3]) === '[["South"]]', "selection rows");
assert(
  document.querySelector("[data-kpi-value]").textContent === "$200",
  "metric updated after selection",
);
assert(
  document.querySelector('[data-kind="table"]').innerHTML.includes("data-id=\"detail\""),
  "table rerendered",
);
const plot = document.querySelector('[data-kind="plot"] svg');
assert(plot.dataset.id === "trend", "plot id passed");
assert(plot.dataset.width === "800" && plot.dataset.height === "400", "plot dimensions passed");

// Clicking clear restores the initial output and calls clearSelections.
document
  .querySelector("[data-clear-selections]")
  .dispatchEvent(new dom.window.MouseEvent("click", { bubbles: true }));
assert(calls.length === 2 && calls[1][0] === "clear", "clearSelections called");
assert(
  document.querySelector("[data-kpi-value]").textContent === "$550",
  "metric restored after clear",
);

binding.dispose();

// Hybrid mode: parameter changes can be delegated to a server handler while
// selection clicks stay local. An async onParam returning true suppresses the
// local rerender (the server reloads the page).
{
  const hybridDom = new JSDOM(`<!DOCTYPE html><html><body>
    <select data-param="region"><option value="North">North</option><option value="South">South</option></select>
  </body></html>`);
  const hybridDocument = hybridDom.window.document;
  const hybridCalls = [];
  const hybridClient = {
    setParam(name, value) {
      hybridCalls.push(["local-param", name, value]);
    },
    renderPlot() {},
    renderTable() {},
    renderMetric() {},
    clearSelections() {},
    setSelection() {},
  };
  const hybridBinding = bindDashboardDom(hybridClient, hybridDocument, {
    onParam: async (name, value) => {
      hybridCalls.push(["server-param", name, value]);
      return true;
    },
  });
  const select = hybridDocument.querySelector("select[data-param]");
  select.value = "South";
  select.dispatchEvent(new hybridDom.window.Event("change", { bubbles: true }));
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert(
    hybridCalls.length === 1 &&
      hybridCalls[0][0] === "server-param" &&
      hybridCalls[0][1] === "region" &&
      hybridCalls[0][2] === "South",
    "server param handler called",
  );
  assert(
    !hybridCalls.some((call) => call[0] === "local-param"),
    "local param path skipped when server handles it",
  );
  hybridBinding.dispose();
}

// If the server handler returns false, fall back to local state update.
{
  const localDom = new JSDOM(`<!DOCTYPE html><html><body>
    <select data-param="region"><option value="North">North</option><option value="South">South</option></select>
  </body></html>`);
  const localDocument = localDom.window.document;
  const localCalls = [];
  const localClient = {
    setParam(name, value) {
      localCalls.push(["local-param", name, value]);
    },
    renderPlot() {},
    renderTable() {},
    renderMetric() {},
    clearSelections() {},
    setSelection() {},
  };
  const localBinding = bindDashboardDom(localClient, localDocument, {
    onParam: async () => false,
  });
  const select = localDocument.querySelector("select[data-param]");
  select.value = "South";
  select.dispatchEvent(new localDom.window.Event("change", { bubbles: true }));
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert(
    localCalls.length === 1 &&
      localCalls[0][0] === "local-param" &&
      localCalls[0][2] === "South",
    "local param path used when server declines",
  );
  localBinding.dispose();
}

console.log("dash-wasm DOM binding test passed");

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

// Input control value parsing (multi-select, checkbox, range, text/search,
// date range) is passed to the client in the right JSON shape.
{
  const controlsDom = new JSDOM(`<!DOCTYPE html><html><body>
    <div class="input-placeholder"><select data-param="regions" multiple>
      <option value="North" selected>North</option>
      <option value="South" selected>South</option>
      <option value="East">East</option>
    </select></div>
    <div class="input-placeholder"><input type="checkbox" data-param="active" checked></div>
    <div class="input-placeholder"><div class="range-row"><input type="range" data-param="threshold" min="0" max="100" step="5" value="30"><output>30</output></div></div>
    <div class="input-placeholder"><input type="search" data-param="query" value="abc"></div>
    <div class="input-placeholder"><input type="text" data-param="note" value="hello"></div>
    <div class="input-placeholder">
      <input type="date" data-param="period" data-param-part="start" value="2026-01-01">
      <input type="date" data-param="period" data-param-part="end" value="2026-03-31">
    </div>
  </body></html>`);
  const controlsDocument = controlsDom.window.document;
  const values = [];
  const controlsClient = {
    setParam(name, value) {
      values.push([name, value]);
    },
    renderPlot() {},
    renderTable() {},
    renderMetric() {},
    clearSelections() {},
    setSelection() {},
  };
  const controlsBinding = bindDashboardDom(controlsClient, controlsDocument);
  const fire = async (element) => {
    element.dispatchEvent(new controlsDom.window.Event("change", { bubbles: true }));
    await new Promise((resolve) => setTimeout(resolve, 0));
  };

  await fire(controlsDocument.querySelector("select[multiple]"));
  const slider = controlsDocument.querySelector('input[type="range"]');
  slider.value = "45";
  await fire(slider);
  const checkbox = controlsDocument.querySelector('input[type="checkbox"]');
  checkbox.checked = false;
  await fire(checkbox);
  await fire(controlsDocument.querySelector('input[type="search"]'));
  await fire(controlsDocument.querySelector('input[type="text"]'));
  const endDate = controlsDocument.querySelector('input[data-param-part="end"]');
  endDate.value = "2026-04-30";
  await fire(endDate);

  assert(
    values[0][0] === "regions" && JSON.stringify(values[0][1]) === '["North","South"]',
    "multi-select becomes array",
  );
  assert(
    values[1][0] === "threshold" &&
      values[1][1] === 45 &&
      controlsDocument.querySelector("output").textContent === "45",
    "range becomes number and output updates",
  );
  assert(
    values[2][0] === "active" && values[2][1] === false,
    "checkbox becomes boolean",
  );
  assert(values[3][0] === "query" && values[3][1] === "abc", "search becomes string");
  assert(values[4][0] === "note" && values[4][1] === "hello", "text becomes string");
  assert(
    values[5][0] === "period" &&
      JSON.stringify(values[5][1]) === '["2026-01-01","2026-04-30"]',
    "date range becomes [start, end]",
  );
  controlsBinding.dispose();
}

console.log("dash-wasm DOM binding test passed");

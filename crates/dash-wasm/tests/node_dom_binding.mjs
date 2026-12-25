// DOM binding test with jsdom and a fake rendering client.
//
// Run:
//   npm install
//   npm test

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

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


// ---------------------------------------------------------------------------
// Plot mark interactions: annotation, click, keyboard and highlight/chips.
// ---------------------------------------------------------------------------
{
  const plotDom = new JSDOM(`<!DOCTYPE html><html><body>
    <script type="application/json" id="dash-selections">
    {"region_pick":{"from":"trend","on":"click","dimensions":["region"],"mode":"toggle","self":"highlight"}}
    </script>
    <div class="dash-toolbar"><span class="dash-chips" data-selection-chips></span><button type="button" data-clear-selections>Clear selections</button></div>
    <div data-kind="plot" data-component="trend" data-width="500" data-height="300"></div>
  </body></html>`);
  const plotDoc = plotDom.window.document;
  const plotCalls = [];
  const plotState = { params: {}, selections: { region_pick: { kind: "none" } } };
  const markSvg = `<svg><g clip-path="url(#c)"><path d="M0 0L10 0L10 10L0 10Z" fill="#0067a5" stroke="#000"/><path d="M0 0L10 0L10 10L0 10Z" fill="#f38400" stroke="#000"/></g></svg>`;
  const plotClient = {
    renderPlotWithData(id) {
      plotCalls.push(["render", id]);
      return {
        svg: markSvg,
        data: { columns: ["region", "revenue"], rows: [["North", 10], ["South", 20]] },
      };
    },
    renderTable() {},
    renderMetric() {},
    setSelection(name, columns, rows) {
      plotCalls.push(["selection", name, columns, rows]);
      const existing = plotState.selections[name];
      const same =
        existing &&
        existing.kind === "tuples" &&
        JSON.stringify(existing.columns) === JSON.stringify(columns);
      const currentRows = same ? existing.rows.slice() : [];
      for (const row of rows) {
        const index = currentRows.findIndex((item) => JSON.stringify(item) === JSON.stringify(row));
        if (index >= 0) currentRows.splice(index, 1);
        else currentRows.push(row);
      }
      plotState.selections[name] = currentRows.length
        ? { kind: "tuples", columns, rows: currentRows }
        : { kind: "none" };
    },
    setSelectionRange(name, dimension, min, max) {
      plotCalls.push(["range", name, dimension, min, max]);
      plotState.selections[name] = { kind: "range", dimension, min, max };
    },
    clearSelection(name) {
      plotCalls.push(["clear-one", name]);
      plotState.selections[name] = { kind: "none" };
    },
    clearSelections() {
      plotCalls.push(["clear-all"]);
      for (const key of Object.keys(plotState.selections)) {
        plotState.selections[key] = { kind: "none" };
      }
    },
    getState() {
      return plotState;
    },
  };
  const plotBinding = bindDashboardDom(plotClient, plotDoc);
  plotBinding.rerender();
  const plotContainer = plotDoc.querySelector('[data-kind="plot"]');
  const marks = plotContainer.querySelectorAll("[data-dash-mark]");
  assert(marks.length === 2, "plot marks annotated 1:1 with rows");
  assert(marks[0].getAttribute("role") === "button", "mark has button role");
  assert(marks[0].getAttribute("tabindex") === "0", "mark is keyboard focusable");
  assert(marks[0].getAttribute("aria-label").includes("North"), "mark aria label has dimension value");

  // Click mark 1 -> selects South.
  marks[1].dispatchEvent(new plotDom.window.MouseEvent("click", { bubbles: true }));
  const selectionCall = plotCalls.find((call) => call[0] === "selection");
  assert(selectionCall && selectionCall[1] === "region_pick", "mark click selects");
  assert(JSON.stringify(selectionCall[2]) === '["region"]', "mark click columns");
  assert(JSON.stringify(selectionCall[3]) === '[["South"]]', "mark click row");

  // Highlight selection: South mark highlighted, North dimmed.
  const highlighted = plotContainer.querySelectorAll("[data-dash-mark]");
  assert(highlighted[1].classList.contains("dash-selected"), "selected mark highlighted");
  assert(highlighted[0].classList.contains("dash-dimmed"), "unselected mark dimmed");
  const chip = plotDoc.querySelector("[data-selection-chips] .dash-chip");
  assert(chip && chip.textContent.includes("region_pick: South"), "selection chip shown");

  // Keyboard activation toggles the selection off (toggle mode).
  highlighted[1].dispatchEvent(
    new plotDom.window.KeyboardEvent("keydown", { key: "Enter", bubbles: true }),
  );
  const secondSelection = plotCalls.filter((call) => call[0] === "selection")[1];
  assert(secondSelection, "keyboard activates mark");
  assert(plotState.selections.region_pick.kind === "none", "toggle removed selection");
  assert(!plotContainer.querySelector(".dash-selected"), "highlight cleared");

  // Re-select and remove via the chip button.
  plotBinding.rerender();
  plotContainer
    .querySelectorAll("[data-dash-mark]")[1]
    .dispatchEvent(new plotDom.window.MouseEvent("click", { bubbles: true }));
  const remove = plotDoc.querySelector("[data-selection-chips] [data-clear-selection]");
  assert(remove, "chip has remove button");
  remove.dispatchEvent(new plotDom.window.MouseEvent("click", { bubbles: true }));
  assert(
    plotCalls.some((call) => call[0] === "clear-one" && call[1] === "region_pick"),
    "chip remove clears that selection",
  );
  plotBinding.dispose();
}

// ---------------------------------------------------------------------------
// Brush selection: numeric dimension -> range event; discrete -> tuples.
// ---------------------------------------------------------------------------
{
  const brushDom = new JSDOM(`<!DOCTYPE html><html><body>
    <script type="application/json" id="dash-selections">
    {"brush_pick":{"from":"trend","on":"brush","dimensions":["revenue"],"mode":"replace","self":"keep"}}
    </script>
    <div data-kind="plot" data-component="trend" data-width="500" data-height="300"></div>
  </body></html>`);
  const brushDoc = brushDom.window.document;
  const brushCalls = [];
  const brushState = { params: {}, selections: { brush_pick: { kind: "none" } } };
  const brushClient = {
    renderPlotWithData() {
      return {
        svg: `<svg><g clip-path="url(#c)"><path d="M0 0L10 0L10 10L0 10Z" fill="#0067a5"/><path d="M0 0L10 0L10 10L0 10Z" fill="#0067a5"/><path d="M0 0L10 0L10 10L0 10Z" fill="#0067a5"/></g></svg>`,
        data: { columns: ["week", "revenue"], rows: [["W1", 10], ["W2", 20], ["W3", 30]] },
      };
    },
    renderTable() {},
    renderMetric() {},
    setSelection(name, columns, rows) {
      brushCalls.push(["selection", name, columns, rows]);
    },
    setSelectionRange(name, dimension, min, max) {
      brushCalls.push(["range", name, dimension, min, max]);
      brushState.selections[name] = { kind: "range", dimension, min, max };
    },
    clearSelection() {},
    clearSelections() {},
    getState() {
      return brushState;
    },
  };
  const brushBinding = bindDashboardDom(brushClient, brushDoc);
  brushBinding.rerender();
  const container = brushDoc.querySelector('[data-kind="plot"]');
  const marks = Array.from(container.querySelectorAll("[data-dash-mark]"));
  const boxes = [
    { left: 0, top: 0, right: 10, bottom: 10 },
    { left: 20, top: 0, right: 30, bottom: 10 },
    { left: 60, top: 0, right: 70, bottom: 10 },
  ];
  marks.forEach((mark, index) => {
    mark.getBoundingClientRect = () => boxes[index];
  });
  container.dispatchEvent(
    new brushDom.window.MouseEvent("mousedown", { bubbles: true, button: 0, clientX: 5, clientY: 5 }),
  );
  brushDoc.dispatchEvent(
    new brushDom.window.MouseEvent("mousemove", { bubbles: true, clientX: 40, clientY: 15 }),
  );
  brushDoc.dispatchEvent(
    new brushDom.window.MouseEvent("mouseup", { bubbles: true, clientX: 40, clientY: 15 }),
  );
  const rangeCall = brushCalls.find((call) => call[0] === "range");
  assert(rangeCall, "brush emits range selection");
  assert(rangeCall[1] === "brush_pick" && rangeCall[2] === "revenue", "brush range dimension");
  assert(rangeCall[3] === 10 && rangeCall[4] === 20, "brush range min/max from intersected marks");
  brushBinding.dispose();
}

// ---------------------------------------------------------------------------
// Discrete brush -> tuple selection, plus hover highlight across plots.
// ---------------------------------------------------------------------------
{
  const hoverDom = new JSDOM(`<!DOCTYPE html><html><body>
    <script type="application/json" id="dash-selections">
    {"brush_pick":{"from":"trend","on":"brush","dimensions":["week"],"mode":"multi","self":"keep"},
     "hover_pick":{"from":"trend","on":"hover","dimensions":["region"],"mode":"replace","self":"keep"}}
    </script>
    <div data-kind="plot" data-component="trend"></div>
    <div data-kind="plot" data-component="detail"></div>
  </body></html>`);
  const hoverDoc = hoverDom.window.document;
  const hoverCalls = [];
  const hoverClient = {
    renderPlotWithData(id) {
      if (id === "trend") {
        return {
          svg: `<svg><g clip-path="url(#c)"><path d="M0 0" fill="#0067a5"/><path d="M1 0" fill="#0067a5"/><path d="M2 0" fill="#0067a5"/></g></svg>`,
          data: { columns: ["week", "region"], rows: [["W1", "North"], ["W2", "South"], ["W3", "South"]] },
        };
      }
      return {
        svg: `<svg><g clip-path="url(#c)"><path d="M0 0" fill="#0067a5"/><path d="M1 0" fill="#0067a5"/></g></svg>`,
        data: { columns: ["week", "region"], rows: [["W1", "North"], ["W2", "South"]] },
      };
    },
    renderTable() {},
    renderMetric() {},
    setSelection(name, columns, rows) {
      hoverCalls.push(["selection", name, columns, rows]);
    },
    setSelectionRange(name, dimension, min, max) {
      hoverCalls.push(["range", name, dimension, min, max]);
    },
    clearSelection() {},
    clearSelections() {},
  };
  const hoverBinding = bindDashboardDom(hoverClient, hoverDoc);
  hoverBinding.rerender();
  const trend = hoverDoc.querySelector('[data-component="trend"]');
  const detail = hoverDoc.querySelector('[data-component="detail"]');
  const trendMarks = Array.from(trend.querySelectorAll("[data-dash-mark]"));
  // Hover South on trend -> detail's South mark matches, North is dimmed.
  trendMarks[1].dispatchEvent(new hoverDom.window.MouseEvent("mouseover", { bubbles: true }));
  const detailMarks = Array.from(detail.querySelectorAll("[data-dash-mark]"));
  assert(detailMarks[1].classList.contains("dash-hover-match"), "hover highlights matching mark");
  assert(detailMarks[0].classList.contains("dash-hover-dim"), "hover dims non-matching mark");
  trendMarks[1].dispatchEvent(new hoverDom.window.MouseEvent("mouseout", { bubbles: true }));
  assert(!detail.querySelector(".dash-hover-match"), "hover clears on mouseout");

  // Brush selecting W1 and W3 (discrete dimension) sends tuple rows.
  const boxes = [
    { left: 0, top: 0, right: 10, bottom: 10 },
    { left: 100, top: 0, right: 110, bottom: 10 },
    { left: 50, top: 0, right: 60, bottom: 10 },
  ];
  const freshTrendMarks = Array.from(trend.querySelectorAll("[data-dash-mark]"));
  freshTrendMarks.forEach((mark, index) => {
    mark.getBoundingClientRect = () => boxes[index];
  });
  trend.dispatchEvent(
    new hoverDom.window.MouseEvent("mousedown", { bubbles: true, button: 0, clientX: -5, clientY: -5 }),
  );
  hoverDoc.dispatchEvent(
    new hoverDom.window.MouseEvent("mousemove", { bubbles: true, clientX: 65, clientY: 15 }),
  );
  hoverDoc.dispatchEvent(
    new hoverDom.window.MouseEvent("mouseup", { bubbles: true, clientX: 65, clientY: 15 }),
  );
  const discrete = hoverCalls.find((call) => call[0] === "selection");
  assert(discrete, "discrete brush emits tuple selection");
  assert(discrete[1] === "brush_pick", "discrete brush selection name");
  assert(JSON.stringify(discrete[2]) === '["week"]', "discrete brush columns");
  assert(JSON.stringify(discrete[3]) === '[["W1"],["W3"]]', "discrete brush rows");
  hoverBinding.dispose();
}


// ---------------------------------------------------------------------------
// Searchable select: debounce, AbortController cancellation and keyboard pick.
// ---------------------------------------------------------------------------
{
  const comboDom = new JSDOM(`<!DOCTYPE html><html><body>
    <div class="dash-combobox" data-combobox data-param="gene" data-min-chars="1" data-limit="5">
      <input type="search" role="combobox" aria-expanded="false" data-search-input value="TP53">
      <ul class="dash-choices" role="listbox" hidden></ul>
    </div>
  </body></html>`);
  const comboDoc = comboDom.window.document;
  const comboInput = comboDoc.querySelector("[data-search-input]");
  const comboList = comboDoc.querySelector(".dash-choices");
  const comboState = { params: {}, selections: {} };
  const comboClient = {
    setParam(name, value) {
      comboState.params[name] = value;
    },
    renderPlot() {},
    renderTable() {},
    renderMetric() {},
    setSelection() {},
    clearSelection() {},
    clearSelections() {},
    getState() {
      return comboState;
    },
  };
  const fetchCalls = [];
  const fakeFetch = async (url, opts = {}) => {
    fetchCalls.push({ url, signal: opts.signal });
    await new Promise((resolve) => setTimeout(resolve, 10));
    if (opts.signal && opts.signal.aborted) {
      const error = new Error("aborted");
      error.name = "AbortError";
      throw error;
    }
    const query = new URL(url, "http://localhost").searchParams.get("q");
    const choices = query.startsWith("BR") ? ["BRCA1", "BRCA2"] : ["TP53"];
    return { ok: true, json: async () => ({ choices }) };
  };
  const comboBinding = bindDashboardDom(comboClient, comboDoc, {
    fetch: fakeFetch,
    debounceMs: 5,
  });

  // Rapid typing: the second request aborts the first one.
  comboInput.value = "B";
  comboInput.dispatchEvent(new comboDom.window.Event("input", { bubbles: true }));
  await new Promise((resolve) => setTimeout(resolve, 8));
  comboInput.value = "BR";
  comboInput.dispatchEvent(new comboDom.window.Event("input", { bubbles: true }));
  await new Promise((resolve) => setTimeout(resolve, 100));
  assert(fetchCalls.length === 2, "two choice requests issued");
  assert(fetchCalls[0].signal.aborted, "stale choice request aborted");
  assert(!fetchCalls[1].signal.aborted, "latest choice request active");
  assert(
    fetchCalls[1].url.includes("param=gene") &&
      fetchCalls[1].url.includes("q=BR") &&
      fetchCalls[1].url.includes("limit=5"),
    "choices URL carries param, q and limit",
  );
  const options = Array.from(comboList.querySelectorAll('li[role="option"]'));
  assert(options.length === 2, "two options rendered");
  assert(options[0].textContent === "BRCA1", "first option text");
  assert(comboInput.getAttribute("aria-expanded") === "true", "combobox expanded");
  assert(comboList.hidden === false, "list visible");

  // Arrow down to BRCA2 and press Enter.
  comboInput.dispatchEvent(
    new comboDom.window.KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }),
  );
  assert(
    options[1].getAttribute("aria-selected") === "true",
    "arrow key moves active option",
  );
  comboInput.dispatchEvent(
    new comboDom.window.KeyboardEvent("keydown", { key: "Enter", bubbles: true }),
  );
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert(comboInput.value === "BRCA2", "selected option fills input");
  assert(comboState.params.gene === "BRCA2", "selection commits parameter");
  assert(comboList.hidden === true, "list closes after selection");
  comboBinding.dispose();
}


// ---------------------------------------------------------------------------
// WASM/static grid layout script: tabs, per-tab sidebar filtering, collapse.
// The script is read from dash-render so the embedded and test runs use the
// exact same code that the WASM page embeds.
// ---------------------------------------------------------------------------
{
  const here = path.dirname(fileURLToPath(import.meta.url));
  const renderSource = fs.readFileSync(
    path.resolve(here, "../../dash-render/src/lib.rs"),
    "utf8",
  );
  const marker = 'const GRID_LAYOUT_JS: &str = r#"';
  const start = renderSource.indexOf(marker);
  assert(start >= 0, "GRID_LAYOUT_JS found in dash-render");
  const bodyStart = start + marker.length;
  const end = renderSource.indexOf('"#;', bodyStart);
  const layoutJs = renderSource.slice(bodyStart, end);

  const fixture = `<!DOCTYPE html><html><body>
    <script type="application/json" id="dash-tab-params">{"overview":["region"],"detail":["min_revenue","region"],"notes":[]}</script>
    <div class="layout bslib-sidebar-layout dash-grid-layout">
      <button type="button" class="dash-sidebar-toggle" data-dash-sidebar-toggle aria-expanded="true" aria-controls="dash-sidebar">Filters</button>
      <aside id="dash-sidebar" class="sidebar dash-sidebar">
        <div class="input-placeholder" data-param="region"><select data-param="region"><option value="all">all</option><option value="North">North</option><option value="South">South</option></select></div>
        <div class="input-placeholder" data-param="min_revenue"><input type="range" data-param="min_revenue" min="0" max="100" value="10"></div>
      </aside>
      <main id="main-content" class="content main">
        <div class="dash-tabs" data-dash-tabs>
          <div class="dash-tablist" role="tablist">
            <button type="button" class="dash-tab-button active" data-dash-tab-target="overview" aria-selected="true" tabindex="0">Overview</button>
            <button type="button" class="dash-tab-button" data-dash-tab-target="detail" aria-selected="false" tabindex="-1">Detail</button>
            <button type="button" class="dash-tab-button" data-dash-tab-target="notes" aria-selected="false" tabindex="-1">Notes</button>
          </div>
          <div class="dash-tab-panels">
            <div class="dash-grid" data-dash-panel="overview"></div>
            <div class="dash-grid" data-dash-panel="detail" hidden></div>
            <div class="dash-grid" data-dash-panel="notes" hidden></div>
          </div>
        </div>
      </main>
    </div>
  </body></html>`;

  const layoutDom = new JSDOM(fixture, {
    runScripts: "outside-only",
    url: "http://localhost/dashboard.html",
  });
  const layoutWindow = layoutDom.window;
  layoutWindow.eval(layoutJs);
  const layoutDoc = layoutWindow.document;
  const layout = layoutDoc.querySelector(".dash-grid-layout");
  const toggle = layoutDoc.querySelector("[data-dash-sidebar-toggle]");
  const buttons = Array.from(layoutDoc.querySelectorAll("[data-dash-tab-target]"));
  const panels = Array.from(layoutDoc.querySelectorAll("[data-dash-panel]"));
  const regionWrap = layoutDoc.querySelector('.input-placeholder[data-param="region"]');
  const revenueWrap = layoutDoc.querySelector('.input-placeholder[data-param="min_revenue"]');
  const regionSelect = regionWrap.querySelector("select");
  const revenueInput = revenueWrap.querySelector("input");

  assert(typeof layoutWindow.dashLayoutInit === "function", "layout JS exported init");
  assert(buttons[0].getAttribute("aria-selected") === "true", "first tab selected on load");
  assert(layoutDoc.querySelector('[data-dash-panel="overview"]').hidden === false, "overview visible");
  assert(layoutDoc.querySelector('[data-dash-panel="detail"]').hidden === true, "detail hidden initially");
  assert(layoutDoc.querySelector('[data-dash-panel="notes"]').hidden === true, "notes hidden initially");
  assert(!layout.classList.contains("sidebar-collapsed"), "sidebar expanded on desktop");
  assert(toggle.getAttribute("aria-expanded") === "true", "toggle expanded state");
  assert(!regionWrap.hidden && revenueWrap.hidden, "overview shows only its referenced input");
  assert(!layout.classList.contains("sidebar-hidden"), "sidebar visible on overview");

  // Switch tabs; hidden inputs keep their values and only referenced ones show.
  regionSelect.value = "South";
  regionSelect.dispatchEvent(new layoutWindow.Event("change", { bubbles: true }));
  revenueInput.value = "42";
  buttons[1].dispatchEvent(new layoutWindow.MouseEvent("click", { bubbles: true }));
  assert(buttons[1].getAttribute("aria-selected") === "true", "detail tab selected");
  assert(layoutDoc.querySelector('[data-dash-panel="overview"]').hidden === true, "overview hidden");
  assert(layoutDoc.querySelector('[data-dash-panel="detail"]').hidden === false, "detail visible");
  assert(!regionWrap.hidden && !revenueWrap.hidden, "detail shows both inputs");
  revenueInput.value = "57";
  buttons[0].dispatchEvent(new layoutWindow.MouseEvent("click", { bubbles: true }));
  assert(regionSelect.value === "South", "region value survives tab switches");
  assert(revenueInput.value === "57", "hidden revenue value survives tab switches");
  assert(revenueWrap.hidden, "revenue hidden again on overview");
  assert(regionSelect.value === "South", "hidden select retains selection");

  // Keyboard navigation across tabs.
  buttons[0].dispatchEvent(
    new layoutWindow.KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }),
  );
  assert(buttons[1].getAttribute("aria-selected") === "true", "ArrowRight selects next tab");
  assert(layoutDoc.querySelector('[data-dash-panel="detail"]').hidden === false, "keyboard switched panel");
  buttons[1].dispatchEvent(
    new layoutWindow.KeyboardEvent("keydown", { key: "End", bubbles: true }),
  );
  assert(buttons[2].getAttribute("aria-selected") === "true", "End selects last tab");
  buttons[2].dispatchEvent(new layoutWindow.MouseEvent("click", { bubbles: true }));
  assert(layoutDoc.querySelector('[data-dash-panel="notes"]').hidden === false, "notes visible");
  assert(layout.classList.contains("sidebar-hidden"), "no-input tab hides sidebar");
  assert(buttons[2].getAttribute("aria-selected") === "true", "notes selected");

  // Back to a tab with inputs restores the sidebar; collapse persists.
  buttons[0].dispatchEvent(new layoutWindow.MouseEvent("click", { bubbles: true }));
  assert(!layout.classList.contains("sidebar-hidden"), "sidebar restored for overview");
  toggle.dispatchEvent(new layoutWindow.MouseEvent("click", { bubbles: true }));
  assert(layout.classList.contains("sidebar-collapsed"), "toggle collapses sidebar");
  assert(toggle.getAttribute("aria-expanded") === "false", "toggle reports collapsed");
  assert(layoutWindow.localStorage.getItem("q2dash-sidebar-collapsed") === "true", "collapse stored");
  // Calling init again (as Shiny/WASM rerender hooks do) restores saved state.
  layoutWindow.dashLayoutInit();
  assert(layout.classList.contains("sidebar-collapsed"), "collapse restored from storage");
  assert(buttons[0].getAttribute("aria-selected") === "true", "init resets to first tab");

  // Narrow viewport: collapsed by default, toggle expands and remembers.
  const narrowDom = new JSDOM(fixture, {
    runScripts: "outside-only",
    url: "http://localhost/narrow.html",
  });
  Object.defineProperty(narrowDom.window, "innerWidth", { value: 600, configurable: true });
  narrowDom.window.eval(layoutJs);
  const narrowLayout = narrowDom.window.document.querySelector(".dash-grid-layout");
  const narrowToggle = narrowDom.window.document.querySelector("[data-dash-sidebar-toggle]");
  assert(narrowLayout.classList.contains("sidebar-collapsed"), "narrow starts collapsed");
  assert(narrowToggle.getAttribute("aria-expanded") === "false", "narrow toggle collapsed");
  narrowToggle.dispatchEvent(new narrowDom.window.MouseEvent("click", { bubbles: true }));
  assert(!narrowLayout.classList.contains("sidebar-collapsed"), "narrow toggle expands");
  assert(narrowDom.window.localStorage.getItem("q2dash-sidebar-collapsed") === "false", "narrow expand stored");
}

console.log("dash-wasm DOM binding test passed");

// New components: declarative actions, selection events, highlights and
// client-side gauge/funnel refresh.
{
  const newDom = new JSDOM(`<!DOCTYPE html><html><body>
    <script type="application/json" id="dash-selections">
    {
      "funnel_pick":{"from":"funnel","on":"click","dimensions":["stage"],"mode":"toggle","self":"highlight"},
      "image_pick":{"from":"map","on":"click","dimensions":["group"],"mode":"toggle","self":"highlight"},
      "pivot_cell":{"from":"pivot","on":"click","dimensions":["region","channel"],"mode":"toggle","self":"keep"}
    }
    </script>
    <button type="button" data-kind="button" id="set-param"
      data-action='{"type":"set_param","name":"group","value":"A","mode":"toggle"}'>Toggle</button>
    <button type="button" data-kind="button" id="reset-params"
      data-action='{"type":"reset_params"}'>Reset</button>
    <button type="button" data-kind="button" id="switch-tab"
      data-action='{"type":"switch_tab","tab":"overview"}'>Tab</button>
    <button type="button" data-kind="button" id="open-url"
      data-action='{"type":"open_url","url":"https://example.com/x"}'>Open</button>
    <button type="button" data-kind="button" id="bad-url"
      data-action='{"type":"open_url","url":"javascript:alert(1)"}'>Bad</button>
    <div data-kind="funnel" data-component="funnel">
      <button type="button" data-kind="funnel-stage" data-metric="visits" data-format="int"
        data-selection="funnel_pick" data-values='{"stage":"visit"}' aria-pressed="false">
        <span data-funnel-bar></span><span data-funnel-value></span>
      </button>
      <button type="button" data-kind="funnel-stage" data-metric="orders" data-format="int"
        data-selection="funnel_pick" data-values='{"stage":"order"}' aria-pressed="false">
        <span data-funnel-bar></span><span data-funnel-value></span>
      </button>
    </div>
    <div data-kind="image" data-component="map">
      <button type="button" data-kind="image-area" data-selection="image_pick"
        data-values='{"group":["A1","A2"]}' aria-pressed="false">Area</button>
    </div>
    <div data-kind="pivot" data-component="pivot">
      <button type="button" class="dash-pivot-click" data-selection="pivot_cell"
        data-values='{"region":"North","channel":"online"}' aria-pressed="false">100</button>
    </div>
    <div data-kind="gauge" data-metric="avg_sale" data-min="0" data-max="100"
      data-format=".1f" data-title="Avg" data-thresholds='[{"to":50,"color":"warning"},{"to":100,"color":"ok"}]'>
      <circle data-gauge-arc cx="100" cy="100" r="70" stroke="#2563eb"></circle>
      <div data-gauge-value>0.0</div>
    </div>
  </body></html>`);
  const newDocument = newDom.window.document;
  const calls = [];
  const tabCalls = [];
  const opened = [];
  newDom.window.dashActivateTab = (tabId) => tabCalls.push(tabId);
  newDom.window.open = (...args) => opened.push(args);
  const state = { params: { group: [] }, selections: {} };
  const newClient = {
    setParam(name, value, mode = "replace") {
      calls.push(["param", name, value, mode]);
    },
    resetParams() {
      calls.push(["reset-params"]);
    },
    clearSelections() {
      calls.push(["clear"]);
    },
    setSelection(name, columns, rows) {
      calls.push(["selection", name, columns, rows]);
      state.selections[name] = { kind: "tuples", columns, rows };
    },
    getState() {
      return state;
    },
    renderMetricRaw(metric) {
      if (metric === "avg_sale") return 50;
      return metric === "visits" ? 10 : 5;
    },
    renderPlot() {
      return "<svg></svg>";
    },
    renderTable() {
      return "<table></table>";
    },
    renderMetric() {
      return "";
    },
  };
  const newBinding = bindDashboardDom(newClient, newDocument);
  const tick = () => new Promise((resolve) => setTimeout(resolve, 0));
  const click = (element) =>
    element.dispatchEvent(new newDom.window.MouseEvent("click", { bubbles: true }));

  // set_param action keeps its mode and triggers a rerender that refreshes
  // gauges/funnels client-side.
  click(newDocument.querySelector("#set-param"));
  await tick();
  assert(
    calls.some((call) => call[0] === "param" && call[1] === "group" && call[2] === "A" && call[3] === "toggle"),
    "set_param action mode forwarded",
  );
  const gaugeValue = newDocument.querySelector("[data-gauge-value]").textContent;
  assert(gaugeValue === "50.0", `gauge refreshed value: ${gaugeValue}`);
  const arc = newDocument.querySelector("[data-gauge-arc]");
  assert(arc.getAttribute("stroke") === "#b45309", "gauge threshold colour applied");
  assert(arc.getAttribute("stroke-dasharray").startsWith("219.91 "), "gauge arc updated");
  const funnelValues = Array.from(newDocument.querySelectorAll("[data-funnel-value]")).map(
    (node) => node.textContent,
  );
  assert(funnelValues[0] === "10 · 100.0%", `funnel first stage: ${funnelValues[0]}`);
  assert(funnelValues[1] === "5 · 50.0% · 50.0% prev", `funnel conversion: ${funnelValues[1]}`);
  const bars = newDocument.querySelectorAll("[data-funnel-bar]");
  assert(parseFloat(bars[0].style.width) === 100, `funnel bar width: ${bars[0].style.width}`);
  assert(parseFloat(bars[1].style.width) === 50, `second funnel bar width: ${bars[1].style.width}`);

  click(newDocument.querySelector("#reset-params"));
  await tick();
  assert(calls.some((call) => call[0] === "reset-params"), "reset_params action called");

  click(newDocument.querySelector("#switch-tab"));
  assert(tabCalls.length === 1 && tabCalls[0] === "overview", "switch_tab activates tab");
  click(newDocument.querySelector("#open-url"));
  assert(
    opened.length === 1 &&
      opened[0][0] === "https://example.com/x" &&
      opened[0][1] === "_blank" &&
      opened[0][2] === "noopener,noreferrer",
    "open_url uses noopener noreferrer",
  );
  click(newDocument.querySelector("#bad-url"));
  assert(opened.length === 1, "non-http(s)/mailto URL rejected");

  // Funnel stage selection + highlight (selected stage highlighted, rest dimmed).
  const stages = Array.from(newDocument.querySelectorAll('[data-kind="funnel-stage"]'));
  click(stages[0]);
  const stageCall = calls.find((call) => call[0] === "selection" && call[1] === "funnel_pick");
  assert(
    stageCall && JSON.stringify(stageCall[2]) === '["stage"]' && JSON.stringify(stageCall[3]) === '[["visit"]]',
    "funnel stage selects stage value",
  );
  assert(stages[0].classList.contains("dash-selected"), "selected stage highlighted");
  assert(stages[1].classList.contains("dash-dimmed"), "other stage dimmed");
  assert(stages[0].getAttribute("aria-pressed") === "true", "selected stage aria-pressed");

  // Image area with list values expands as a Cartesian product.
  click(newDocument.querySelector('[data-kind="image-area"]'));
  const imageCall = calls.find((call) => call[0] === "selection" && call[1] === "image_pick");
  assert(
    imageCall &&
      JSON.stringify(imageCall[2]) === '["group"]' &&
      JSON.stringify(imageCall[3]) === '[["A1"],["A2"]]',
    "image area list values expand to tuples",
  );

  // Pivot cell selection emits row + column values.
  click(newDocument.querySelector(".dash-pivot-click"));
  const pivotCall = calls.find((call) => call[0] === "selection" && call[1] === "pivot_cell");
  assert(
    pivotCall &&
      JSON.stringify(pivotCall[2]) === '["region","channel"]' &&
      JSON.stringify(pivotCall[3]) === '[["North","online"]]',
    "pivot cell selection emits row+column",
  );
  newBinding.dispose();
}

// Client-side dashboard state + rendering glue.
//
// dash-wasm (compiled Rust) owns state and SQL generation; ggsql-wasm executes
// SQL against registered extracts and draws SVG / HTML tables in the browser.

const encoder = new TextEncoder();
const decoder = new TextDecoder();

function sanitizeTableName(model) {
  return "dash_cache_" + model.replace(/[^A-Za-z0-9_]/g, "_");
}

function csvCell(value) {
  const text = value == null ? "" : String(value);
  if (/[",\n\r]/.test(text)) {
    return '"' + text.replaceAll('"', '""') + '"';
  }
  return text;
}

function toCsv(columns, rows) {
  const lines = [columns.map(csvCell).join(",")];
  for (const row of rows) {
    lines.push(row.map(csvCell).join(","));
  }
  return lines.join("\n") + "\n";
}

export function formatMetric(raw, format) {
  const text = raw == null ? "" : String(raw).trim();
  if (text === "" || text.toLowerCase() === "null") return "—";
  const value = Number(text);
  if (!Number.isFinite(value)) return text;
  const withCommas = (number, digits) =>
    number.toLocaleString("en-US", {
      minimumFractionDigits: digits,
      maximumFractionDigits: digits,
    });
  switch (format) {
    case "usd":
    case "currency": {
      const sign = value < 0 ? "-" : "";
      const abs = Math.abs(value);
      const digits = Math.abs(abs - Math.trunc(abs)) < 1e-9 ? 0 : 2;
      return `${sign}$${withCommas(abs, digits)}`;
    }
    case "int":
      return `${value < 0 ? "-" : ""}${withCommas(Math.abs(value), 0)}`;
    case "percent":
      return `${(value * 100).toFixed(1)}%`;
    default:
      return text;
  }
}

/** Wrap a raw dash-wasm instance into a JSON request function. */
export function createWasmCaller(wasm) {
  return function call(request) {
    const bytes = encoder.encode(JSON.stringify(request));
    const ptr = wasm.dash_alloc(bytes.length);
    new Uint8Array(wasm.memory.buffer, ptr, bytes.length).set(bytes);
    const packed = wasm.dash_call(ptr, bytes.length);
    const responsePtr = Number(packed & 0xffffffffn);
    const responseLen = Number(packed >> 32n);
    const text = decoder.decode(
      new Uint8Array(wasm.memory.buffer, responsePtr, responseLen),
    );
    const response = JSON.parse(text);
    if (!response.ok) {
      throw new Error(response.error || "dash-wasm request failed");
    }
    return response;
  };
}

export class ClientDashboard {
  constructor({ wasm, ggsqlContext, dashboard, extracts = {} }) {
    this.call = typeof wasm === "function" ? wasm : createWasmCaller(wasm);
    this.ctx = ggsqlContext;
    this.dashboard = dashboard;
    this.extracts = extracts;
    this.cacheTables = Object.fromEntries(
      Object.keys(extracts).map((model) => [model, sanitizeTableName(model)]),
    );
    this.call({ op: "init", dashboard });
    for (const [model, extract] of Object.entries(extracts)) {
      const csv = toCsv(extract.columns, extract.rows);
      this.ctx.register_csv(this.cacheTables[model], encoder.encode(csv));
    }
  }

  setParam(name, value) {
    this.call({ op: "set_param", name, value });
  }

  setSelection(name, columns, rows) {
    this.call({ op: "set_selection", name, columns, rows });
  }

  clearSelection(name) {
    this.call({ op: "clear_selection", name });
  }

  clearSelections() {
    this.call({ op: "clear_selections" });
  }

  sqlForComponent(componentId) {
    return this.call({
      op: "component_query",
      component_id: componentId,
      cache_tables: this.cacheTables,
    }).sql;
  }

  sqlForMetric(metricName) {
    return this.call({
      op: "metric_query",
      metric_name: metricName,
      cache_tables: this.cacheTables,
    }).sql;
  }

  renderPlot(componentId, width = 900, height = 420) {
    const spec = this.ctx.execute(this.sqlForComponent(componentId));
    try {
      return spec.toSvg(width, height, `${componentId}-`).svg;
    } finally {
      spec.free?.();
    }
  }

  renderTable(componentId) {
    const spec = this.ctx.execute(this.sqlForComponent(componentId));
    try {
      return spec.html;
    } finally {
      spec.free?.();
    }
  }

  renderMetric(metricName, format = undefined) {
    const result = JSON.parse(this.ctx.execute_sql(this.sqlForMetric(metricName)));
    const raw = result.rows?.[0]?.[0] ?? "";
    return formatMetric(raw, format);
  }
}

function readJsonScript(doc, id) {
  const element = doc.getElementById(id);
  if (!element) return {};
  try {
    return JSON.parse(element.textContent || "{}");
  } catch {
    return {};
  }
}

/**
 * Wire a [ClientDashboard] to the rendered HTML DOM.
 *
 * Updates every `[data-kind="plot"|"table"]` output container and every
 * `[data-kind="metric"]` KPI value locally. Table-cell clicks on a column that
 * matches a declared selection dimension set that selection; the clear button
 * clears all selections. Returns an object with `rerender` and `dispose`.
 */
export function bindDashboardDom(client, doc = document, options = {}) {
  const selections = readJsonScript(doc, "dash-selections");

  function rerender() {
    for (const element of doc.querySelectorAll('[data-kind="plot"]')) {
      const id = element.dataset.component;
      const width = Number(element.dataset.width || 900);
      const height = Number(element.dataset.height || 420);
      element.innerHTML = client.renderPlot(id, width, height);
    }
    for (const element of doc.querySelectorAll('[data-kind="table"]')) {
      element.innerHTML = client.renderTable(element.dataset.component);
    }
    for (const element of doc.querySelectorAll('[data-kind="metric"]')) {
      const valueElement = element.querySelector("[data-kpi-value]");
      if (valueElement) {
        valueElement.textContent = client.renderMetric(
          element.dataset.metric,
          element.dataset.format || undefined,
        );
      }
    }
  }

  function paramValue(target) {
    if (target.matches("select[multiple]")) {
      return Array.from(target.selectedOptions).map((option) => option.value);
    }
    if (target.matches('input[type="checkbox"]')) {
      return target.checked;
    }
    if (target.matches('input[type="number"], input[type="range"]')) {
      return Number(target.value);
    }
    if (target.matches('input[type="date"][data-param-part]')) {
      const container = target.closest(".input-placeholder");
      if (container) {
        return Array.from(container.querySelectorAll('input[type="date"][data-param]')).map(
          (element) => element.value,
        );
      }
    }
    return target.value;
  }

  async function onChange(event) {
    const target = event.target;
    if (target && target.matches && target.matches("select[data-param], input[data-param]")) {
      if (target.matches('input[type="range"]')) {
        const output = target.parentElement?.querySelector("output");
        if (output) output.textContent = target.value;
      }
      const name = target.dataset.param;
      const value = paramValue(target);
      if (typeof options.onParam === "function") {
        const handled = await options.onParam(name, value);
        if (handled) return;
      }
      client.setParam(name, value);
      rerender();
    }
  }

  function onClick(event) {
    const target = event.target;
    if (!target || !target.closest) return;
    if (target.closest("[data-clear-selections]")) {
      client.clearSelections();
      rerender();
      return;
    }
    const cell = target.closest("td");
    const table = cell && cell.closest("table");
    if (!cell || !table) return;
    const headers = Array.from(table.querySelectorAll("thead th")).map((th) =>
      th.textContent.trim(),
    );
    const column = headers[cell.cellIndex];
    if (!column) return;
    const value = cell.textContent.trim();
    for (const [name, selection] of Object.entries(selections)) {
      if (Array.isArray(selection.dimensions) && selection.dimensions.includes(column)) {
        client.setSelection(name, [column], [[value]]);
        rerender();
        return;
      }
    }
  }

  doc.addEventListener("change", onChange);
  doc.addEventListener("click", onClick);
  return {
    rerender,
    dispose() {
      doc.removeEventListener("change", onChange);
      doc.removeEventListener("click", onClick);
    },
  };
}

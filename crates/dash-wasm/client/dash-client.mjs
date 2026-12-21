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

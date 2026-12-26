// Standalone interactive bootstrap embedded in exported HTML.
// All runtime assets (dash-wasm, ggsql-wasm, fonts) and the extracted source
// tables are base64/JSON payloads in the same file, so the dashboard works
// offline from file:// without network access.

const FONT_ASSETS = [
  ["q2dash-asset-font-regular", 400, "normal"],
  ["q2dash-asset-font-bold", 700, "normal"],
  ["q2dash-asset-font-italic", 400, "italic"],
  ["q2dash-asset-font-bolditalic", 700, "italic"],
];

function assetBytes(id) {
  const element = document.getElementById(id);
  if (!element) throw new Error("Missing embedded asset: " + id);
  const binary = atob(element.textContent.replace(/\s+/g, ""));
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

function assetText(id) {
  return new TextDecoder().decode(assetBytes(id));
}

function blobUrl(source, type) {
  return URL.createObjectURL(new Blob([source], { type }));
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
  for (const row of rows) lines.push(row.map(csvCell).join(","));
  return lines.join("\n") + "\n";
}

async function boot() {
  const status = document.getElementById("dash-boot-status");
  const say = (message, isError) => {
    if (!status) return;
    status.hidden = false;
    status.textContent = message;
    status.classList.toggle("dash-boot-error", Boolean(isError));
  };

  // Load ES modules from blob URLs so everything works from file://.
  const ggsqlWasmJsUrl = blobUrl(assetText("q2dash-asset-ggsql-wasm-js"), "text/javascript");
  const ggsqlSource = assetText("q2dash-asset-ggsql-js").replaceAll(
    '"./ggsql_wasm.js"',
    JSON.stringify(ggsqlWasmJsUrl),
  );
  const ggsqlUrl = blobUrl(ggsqlSource, "text/javascript");
  const clientUrl = blobUrl(assetText("q2dash-asset-dash-client"), "text/javascript");

  const [ggsqlModule, clientModule] = await Promise.all([import(ggsqlUrl), import(clientUrl)]);
  const initGgsql = ggsqlModule.default;
  const { GgsqlContext, registerFont, setGenericFamily } = ggsqlModule;
  const { ClientDashboard, bindDashboardDom, installDashboardExport } = clientModule;

  await initGgsql({ module_or_path: assetBytes("q2dash-asset-ggsql-wasm-bg") });

  const families = new Set();
  const fontFaces = [];
  for (const [assetId, weight, style] of FONT_ASSETS) {
    const bytes = assetBytes(assetId);
    for (const family of registerFont(bytes)) families.add(family);
    const url = URL.createObjectURL(new Blob([bytes], { type: "font/ttf" }));
    fontFaces.push(
      `@font-face{font-family:'Roboto';src:url('${url}') format('truetype');font-weight:${weight};font-style:${style};font-display:block}`,
    );
  }
  if (families.size) setGenericFamily("sans-serif", [...families]);
  const fontStyle = document.createElement("style");
  fontStyle.id = "q2dash-standalone-fonts";
  fontStyle.textContent = fontFaces.join("\n");
  document.head.appendChild(fontStyle);

  const { instance } = await WebAssembly.instantiate(assetBytes("q2dash-asset-dash-wasm"), {});
  const ctx = new GgsqlContext();
  const sourceTables = JSON.parse(
    document.getElementById("dash-source-tables").textContent || "{}",
  );
  for (const [name, table] of Object.entries(sourceTables)) {
    ctx.register_csv(
      name,
      new TextEncoder().encode(toCsv(table.columns || [], table.rows || [])),
    );
  }

  const dashboard = JSON.parse(document.getElementById("dash-dashboard").textContent);
  const client = new ClientDashboard({
    wasm: instance.exports,
    ggsqlContext: ctx,
    dashboard,
    extracts: {},
  });
  const controller = bindDashboardDom(client, document, {});
  controller.rerender();
  if (typeof installDashboardExport === "function") installDashboardExport(client, document);
  window.q2dashStandalone = { client, controller, rerender: () => controller.rerender() };
  if (status) status.hidden = true;
}

boot().catch((error) => {
  console.error("q2dash standalone client failed", error);
  const status = document.getElementById("dash-boot-status");
  if (status) {
    status.hidden = false;
    status.classList.add("dash-boot-error");
    status.textContent =
      "Interactive mode could not start (" + (error && error.message ? error.message : error) + ").";
  }
});

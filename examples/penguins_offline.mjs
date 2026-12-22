// Post-process a static Palmer Penguins render into a self-contained,
// offline-interactive HTML file:
//
//   q2dash render examples/penguins.qmd --init-sql examples/penguins_init.sql \
//     --output examples/penguins.html
//   node examples/penguins_offline.mjs
//
// It reads the same rows from examples/penguins_init.sql, embeds them as JSON
// and injects examples/penguins_offline.js before </body>. Cross-filtering then
// works in any browser without a server (the q2dash preview server and WASM
// modes handle arbitrary dashboards).

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const htmlPath = path.join(here, "penguins.html");
const sqlPath = path.join(here, "penguins_init.sql");
const scriptPath = path.join(here, "penguins_offline.js");

const COLUMNS = [
  "species",
  "island",
  "bill_length_mm",
  "bill_depth_mm",
  "flipper_length_mm",
  "body_mass_g",
  "sex",
  "year",
];
const START = "<!-- q2dash:penguins-offline:start -->";
const END = "<!-- q2dash:penguins-offline:end -->";

function parseSqlValues(sql) {
  const rows = [];
  const insertRe = /INSERT INTO penguins_raw VALUES([\s\S]*?);/g;
  for (const match of sql.matchAll(insertRe)) {
    const text = match[1];
    let i = 0;
    const skipWs = () => {
      while (i < text.length && /\s/.test(text[i])) i += 1;
    };
    const parseValue = () => {
      skipWs();
      if (text.startsWith("NULL", i)) {
        i += 4;
        return null;
      }
      if (text[i] === "'") {
        i += 1;
        let out = "";
        while (i < text.length) {
          if (text[i] === "'") {
            if (text[i + 1] === "'") {
              out += "'";
              i += 2;
            } else {
              i += 1;
              break;
            }
          } else {
            out += text[i];
            i += 1;
          }
        }
        return out;
      }
      const start = i;
      while (i < text.length && !/[\s,)]/.test(text[i])) i += 1;
      const raw = text.slice(start, i);
      const number = Number(raw);
      return raw !== "" && Number.isFinite(number) ? number : raw;
    };
    while (i < text.length) {
      skipWs();
      if (text[i] !== "(") {
        i += 1;
        continue;
      }
      i += 1;
      const row = [];
      while (i < text.length) {
        row.push(parseValue());
        skipWs();
        if (text[i] === ",") {
          i += 1;
          continue;
        }
        if (text[i] === ")") {
          i += 1;
          break;
        }
        throw new Error(`unexpected token in penguins_init.sql at offset ${i}`);
      }
      if (row.length !== COLUMNS.length) {
        throw new Error(`expected ${COLUMNS.length} values, got ${row.length}`);
      }
      rows.push(row);
    }
  }
  return rows;
}

const rows = parseSqlValues(fs.readFileSync(sqlPath, "utf8"));
if (rows.length !== 344) {
  throw new Error(`expected 344 penguin rows, parsed ${rows.length}`);
}
const script = fs.readFileSync(scriptPath, "utf8");
const qmdPath = path.join(here, "penguins.qmd");
const mjsPath = fileURLToPath(import.meta.url);
const readme = `Palmer Penguins q2dash dashboard source
========================================

Files:
  examples/penguins.qmd          declarative dashboard (models, selections, layout, ggsql plots/tables)
  examples/penguins_init.sql     embedded Palmer Penguins rows (344 observations)
  examples/penguins_offline.js   offline cross-filter layer (no server/WASM needed)
  examples/penguins_offline.mjs  injects the rows + offline layer into the static render

Render the static HTML:
  q2dash render examples/penguins.qmd --init-sql examples/penguins_init.sql --output examples/penguins.html
  node examples/penguins_offline.mjs

Or serve it with live reload / server-backed selections:
  q2dash preview examples/penguins.qmd --init-sql examples/penguins_init.sql
`;
const sourceFiles = [
  { name: "examples/penguins.qmd", content: fs.readFileSync(qmdPath, "utf8") },
  { name: "examples/penguins_init.sql", content: fs.readFileSync(sqlPath, "utf8") },
  { name: "examples/penguins_offline.js", content: script },
  { name: "examples/penguins_offline.mjs", content: fs.readFileSync(mjsPath, "utf8") },
  { name: "README.txt", content: readme },
];
let html = fs.readFileSync(htmlPath, "utf8");

// Make reruns idempotent: replace a previously injected block if present.
if (html.includes(START)) {
  const start = html.indexOf(START);
  const end = html.indexOf(END, start);
  if (end < 0) throw new Error("found start marker without end marker");
  html = html.slice(0, start) + html.slice(end + END.length);
}

const payload = JSON.stringify({ columns: COLUMNS, rows }).replaceAll("<", "\\u003c");
const sourcesJson = JSON.stringify({ files: sourceFiles }).replaceAll("<", "\\u003c");
const injection = `
${START}
<style>
.dash-offline-toolbar { margin: 0 20px 12px; }
.dash-offline-hint { color: var(--dash-muted); font-size: 0.9rem; }
.dash-offline-toolbar button:disabled { opacity: 0.45; cursor: default; }
.dash-offline-point, .dash-offline-bar { cursor: pointer; }
.dash-offline-point:focus, .dash-offline-bar:focus { outline: none; }
.dash-offline-point:focus-visible, .dash-offline-bar:focus-visible { stroke: #111111; stroke-width: 3; }
.dash-offline-selected { filter: drop-shadow(0 0 3px rgba(0, 103, 165, 0.9)); }
.dash-offline-downloads { display: inline-flex; gap: 6px; flex-wrap: wrap; margin-left: auto; }
.dash-offline-downloads a, .dash-offline-downloads button { text-decoration: none; }
</style>
<script type="application/json" id="dash-penguins-data">${payload}</script>
<script type="application/json" id="dash-penguins-sources">${sourcesJson}</script>
<script>${script}</script>
${END}
`;

const bodyEnd = html.lastIndexOf("</body>");
if (bodyEnd < 0) throw new Error("penguins.html has no </body>");
html = html.slice(0, bodyEnd) + injection + html.slice(bodyEnd);
fs.writeFileSync(htmlPath, html);
console.log(
  `Injected ${rows.length} penguin rows and offline cross-filter into ${htmlPath} (${html.length} bytes)`,
);

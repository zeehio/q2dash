// Assemble the browser assets into <repo>/target/dash-assets/:
//   - built dash_wasm.wasm
//   - client/dash-client.mjs
//   - ggsql-wasm dist (JS + wasm + fonts) from node_modules
//
// Run `npm install && npm run build:wasm && npm run build:assets` from
// crates/dash-wasm.

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const crateDir = path.resolve(here, "..");
const repoRoot = path.resolve(crateDir, "../..");
const outDir = path.join(repoRoot, "target/dash-assets");

fs.rmSync(outDir, { recursive: true, force: true });
fs.mkdirSync(path.join(outDir, "ggsql-wasm"), { recursive: true });

const dashWasm = path.join(
  repoRoot,
  "target/wasm32-unknown-unknown/release/dash_wasm.wasm",
);
if (!fs.existsSync(dashWasm)) {
  throw new Error("dash_wasm.wasm missing; run `npm run build:wasm` first");
}
fs.copyFileSync(dashWasm, path.join(outDir, "dash_wasm.wasm"));
fs.copyFileSync(
  path.join(crateDir, "client/dash-client.mjs"),
  path.join(outDir, "dash-client.mjs"),
);

const ggsqlDist = path.join(crateDir, "node_modules/ggsql-wasm/dist");
fs.cpSync(ggsqlDist, path.join(outDir, "ggsql-wasm"), { recursive: true });

console.log(`Wrote browser assets to ${outDir}`);

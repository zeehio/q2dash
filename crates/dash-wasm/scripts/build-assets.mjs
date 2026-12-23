// Assemble the browser assets into <repo>/target/dash-assets/:
//   - built dash_wasm.wasm
//   - client/dash-client.mjs
//   - pruned ggsql-wasm dist (JS + wasm + fonts + license) from node_modules
//   - manifest.json with the ggsql-wasm version and SHA-256 hashes
//
// Run `npm ci && npm run build:wasm && npm run build:assets` from
// crates/dash-wasm.

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const crateDir = path.resolve(here, "..");
const repoRoot = path.resolve(crateDir, "../..");
const outDir = path.join(repoRoot, "target/dash-assets");

fs.rmSync(outDir, { recursive: true, force: true });
fs.mkdirSync(path.join(outDir, "ggsql-wasm/fonts"), { recursive: true });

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

const ggsqlPackageDir = path.join(crateDir, "node_modules/ggsql-wasm");
const ggsqlDist = path.join(ggsqlPackageDir, "dist");
const ggsqlPackage = JSON.parse(
  fs.readFileSync(path.join(ggsqlPackageDir, "package.json"), "utf8"),
);
for (const file of ["ggsql.js", "ggsql_wasm.js", "ggsql_wasm_bg.wasm"]) {
  fs.copyFileSync(path.join(ggsqlDist, file), path.join(outDir, "ggsql-wasm", file));
}
for (const font of ["roboto-regular.ttf", "roboto-bold.ttf", "roboto-italic.ttf", "roboto-bolditalic.ttf", "OFL-Roboto.txt"]) {
  fs.copyFileSync(
    path.join(ggsqlDist, "fonts", font),
    path.join(outDir, "ggsql-wasm", "fonts", font),
  );
}
fs.copyFileSync(
  path.join(ggsqlPackageDir, "LICENSE"),
  path.join(outDir, "ggsql-wasm", "LICENSE"),
);

function walk(dir, prefix = "") {
  const files = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name))) {
    const relative = prefix ? `${prefix}/${entry.name}` : entry.name;
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) files.push(...walk(full, relative));
    else files.push(relative);
  }
  return files;
}

const files = walk(outDir).map((relative) => {
  const bytes = fs.readFileSync(path.join(outDir, relative));
  return {
    path: relative,
    bytes: bytes.length,
    sha256: crypto.createHash("sha256").update(bytes).digest("hex"),
  };
});
const manifest = {
  format: 1,
  bundle: "q2dash-browser-assets",
  ggsql_wasm_version: ggsqlPackage.version,
  files,
};
fs.writeFileSync(
  path.join(outDir, "manifest.json"),
  JSON.stringify(manifest, null, 2) + "\n",
);

console.log(`Wrote browser assets to ${outDir}`);

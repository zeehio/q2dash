#!/usr/bin/env sh
# Copy the built browser asset bundle (target/dash-assets) into a
# q2dash-assets checkout. Build the bundle first:
#
#   (cd crates/dash-wasm && npm ci && npm run build:wasm && npm run build:assets)
#   sh scripts/sync-q2dash-assets.sh ../q2dash-assets
#
# Then commit/tag the q2dash-assets repo, bump the pinned git tag in
# crates/dash-mcp/Cargo.toml (and crates/dash-python if it has its own pin),
# and run tests.
set -eu

ASSETS_DIR=${1:-../q2dash-assets}
SRC=${2:-target/dash-assets}

if [ ! -f "$SRC/manifest.json" ]; then
  echo "missing $SRC/manifest.json; build browser assets first:" >&2
  echo "  (cd crates/dash-wasm && npm ci && npm run build:wasm && npm run build:assets)" >&2
  exit 1
fi
if [ ! -f "$ASSETS_DIR/Cargo.toml" ] || [ ! -f "$ASSETS_DIR/src/lib.rs" ]; then
  echo "$ASSETS_DIR does not look like a q2dash-assets checkout" >&2
  exit 1
fi

rm -rf "$ASSETS_DIR/assets"
mkdir -p "$ASSETS_DIR/assets"
cp -R "$SRC/." "$ASSETS_DIR/assets/"
printf 'Synced %s -> %s/assets\n' "$SRC" "$ASSETS_DIR"

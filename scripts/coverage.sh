#!/usr/bin/env bash
# Generate the Rust code coverage report locally (requires llvm-tools-preview
# and cargo-llvm-cov). Writes LCOV, HTML and text reports under
# target/coverage/, excluding pinned q2/ggsql checkouts and build artifacts.
set -euo pipefail
cd "$(dirname "$0")/.."

rustup component add llvm-tools-preview
if ! command -v cargo-llvm-cov >/dev/null 2>&1; then
  cargo install cargo-llvm-cov --locked
fi

IGNORE='(/q2/|/ggsql/|/target/)'
mkdir -p target/coverage
cargo llvm-cov --workspace --all-targets \
  --ignore-filename-regex "$IGNORE" \
  --lcov --output-path target/coverage/lcov.info
cargo llvm-cov report \
  --ignore-filename-regex "$IGNORE" \
  --html --output-dir target/coverage/html
cargo llvm-cov report \
  --ignore-filename-regex "$IGNORE" \
  --text > target/coverage/coverage.txt
cat target/coverage/coverage.txt
echo
echo "HTML report: target/coverage/html/index.html"

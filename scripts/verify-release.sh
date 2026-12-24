#!/bin/sh
# Run the release validation suite from the BlockHarbor project root.
set -eu

command -v cargo >/dev/null 2>&1 || { echo "cargo is required" >&2; exit 127; }

cargo fmt --all -- --check
cargo check --all-targets
cargo test --all-targets
cargo clippy --all-targets -- -D warnings

if command -v node >/dev/null 2>&1; then
  node --check static/app.js
else
  echo "Skipping JavaScript syntax check (node is not installed)."
fi

sh -n deploy/install.sh

echo "BlockHarbor release checks passed."

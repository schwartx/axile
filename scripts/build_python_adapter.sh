#!/usr/bin/env bash
# Stage the independent broker library alongside the core build artifacts.
set -euo pipefail
cd "$(dirname "$0")/.."
: "${CARGO_TARGET_DIR:?Set CARGO_TARGET_DIR outside the checkout}"

src=axile/brokers/python
dest=axile/shared/_native/brokers/python
case "$OSTYPE" in
    darwin*) library=libaxile_python.dylib ;;
    msys*|cygwin*) library=axile_python.dll ;;
    *) library=libaxile_python.so ;;
esac
cargo build --locked --release --manifest-path "$src/Cargo.toml"
mkdir -p "$dest"
cp "$src/broker.json" "$CARGO_TARGET_DIR/release/$library" "$dest/"

#!/usr/bin/env bash
# Stage independent broker libraries alongside the core build artifacts.
set -euo pipefail
cd "$(dirname "$0")/.."
: "${CARGO_TARGET_DIR:?Set CARGO_TARGET_DIR outside the checkout}"

case "$OSTYPE" in
    darwin*) prefix=lib suffix=dylib ;;
    msys*|cygwin*) prefix= suffix=dll ;;
    *) prefix=lib suffix=so ;;
esac

stage() {
    local src=axile/brokers/$1 dest=axile/shared/_native/brokers/$2
    cargo build --locked --release --lib --manifest-path "$src/Cargo.toml"
    mkdir -p "$dest"
    cp "$src/broker.json" "$CARGO_TARGET_DIR/release/${prefix}axile_$2.$suffix" "$dest/"
}

stage python python
# The broker needs axile-trading without Python. Keep its cdylib separate from the Python extension.
CARGO_TARGET_DIR="$CARGO_TARGET_DIR/rebalance_signal" stage local rebalance_signal

cargo build --locked --release -p axile-core --bin axile-validate
worker=axile-validate
if [[ "$suffix" == dll ]]; then worker+=.exe; fi
cp "$CARGO_TARGET_DIR/release/$worker" axile/shared/_native/

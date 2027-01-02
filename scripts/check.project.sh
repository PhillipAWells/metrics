#!/bin/sh
# Project checks, run by scripts/check.sh after check.rust.sh (which covers all features).
# Stops at the first failure.
set -eu

cd "$(dirname "$0")/.."

# Each feature must build and pass on its own, and with none.
for features in "" redaction prometheus otlp http testing; do
  cargo test --locked -p pawells-metrics --no-default-features --features "$features"
  cargo clippy --locked -p pawells-metrics --all-targets --no-default-features --features "$features" -- -D warnings
done

# Everything but `http` runs on wasm32. Fresh machines and CI runners do not have its standard
# library.
wasm=wasm32-unknown-unknown
if [ ! -d "$(rustc --print target-libdir --target "$wasm")" ]; then
  rustup target add "$wasm"
fi
for features in "" redaction prometheus otlp testing redaction,prometheus,otlp,testing; do
  cargo clippy --locked -p pawells-metrics --target "$wasm" --lib --no-default-features --features "$features" -- -D warnings
done

RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --all-features --no-deps

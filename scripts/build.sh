#!/usr/bin/env bash
# usage: FPGSTREAM_REPO=owner/fpgstream scripts/build.sh linux-x86_64|linux-aarch64|windows-x86_64
set -euo pipefail
cd "$(dirname "$0")/.."
T=${1:-}; EXE=""
case $T in
  linux-x86_64) TRIPLE=x86_64-unknown-linux-musl ;;
  linux-aarch64) TRIPLE=aarch64-unknown-linux-musl ;;
  windows-x86_64) TRIPLE=x86_64-pc-windows-gnu; EXE=.exe ;;
  *) echo "usage: $0 linux-x86_64|linux-aarch64|windows-x86_64" >&2; exit 1 ;;
esac
bash scripts/fetch-fpgstream.sh "$T"
rustup target add "$TRIPLE"
cargo build --release --target "$TRIPLE"
mkdir -p dist
cp "target/$TRIPLE/release/youstream$EXE" "dist/youstream-$T$EXE"
# Native Linux builds can run the result: this executes fpgstream from memory.
if [[ $T == "linux-$(uname -m)" ]]; then "dist/youstream-$T" --self-test; fi

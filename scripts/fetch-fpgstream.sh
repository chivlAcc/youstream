#!/usr/bin/env bash
# usage: FPGSTREAM_REPO=owner/fpgstream [FPGSTREAM_TAG=v1.0.1-ffmpeg-9.1] fetch-fpgstream.sh <target>
set -euo pipefail
cd "$(dirname "$0")/.."
case ${1:-} in
  linux-x86_64|linux-aarch64) ASSET=fpgstream-$1; OUT=src/ffmpeg_bin ;;
  windows-x86_64) ASSET=fpgstream-$1.exe; OUT=src/ffmpeg.exe ;;
  *) echo "usage: $0 linux-x86_64|linux-aarch64|windows-x86_64" >&2; exit 1 ;;
esac
: "${FPGSTREAM_REPO:?set FPGSTREAM_REPO=owner/fpgstream}"
if [ -n "${FPGSTREAM_TAG:-}" ]; then
  BASE=https://github.com/$FPGSTREAM_REPO/releases/download/$FPGSTREAM_TAG
else
  BASE=https://github.com/$FPGSTREAM_REPO/releases/latest/download
fi
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
curl -fsSL --retry 3 -o "$TMP/$ASSET" "$BASE/$ASSET"
curl -fsSL --retry 3 -o "$TMP/SHA256SUMS.txt" "$BASE/SHA256SUMS.txt"
(cd "$TMP" && grep -E "  $ASSET\$" SHA256SUMS.txt | sha256sum -c -)
cp "$TMP/$ASSET" "$OUT"

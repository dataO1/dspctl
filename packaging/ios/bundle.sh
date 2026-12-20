#!/usr/bin/env bash
# Wrap the iOS binary into an unsigned .app / .ipa.
# Usage: bundle.sh <binary> <outdir>
set -euo pipefail
bin=$1
out=$2
here=$(cd "$(dirname "$0")" && pwd)
app="$out/Payload/dspctl.app"
rm -rf "$out"
mkdir -p "$app"
cp "$bin" "$app/dspctl-app"
cp "$here/Info.plist" "$app/Info.plist"
(cd "$out" && zip -qr dspctl-unsigned.ipa Payload)
echo "$out/dspctl-unsigned.ipa"

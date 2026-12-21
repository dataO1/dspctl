#!/usr/bin/env bash
# Build a signed release APK (arm64 + x86_64). Run inside `nix develop .#android`.
# Signing key: $DSPCTL_KEYSTORE / $DSPCTL_KEYSTORE_PASSWORD, default a local
# debug keystore (created on first use). Fine for sideloading; use your own
# key for distribution.
set -euo pipefail
ks=${DSPCTL_KEYSTORE:-$HOME/.android/debug.keystore}
pw=${DSPCTL_KEYSTORE_PASSWORD:-android}
if [ ! -f "$ks" ]; then
  mkdir -p "$(dirname "$ks")"
  keytool -genkeypair -keystore "$ks" -storepass "$pw" -alias androiddebugkey -keypass "$pw" \
    -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=Android Debug,O=Android,C=US" >/dev/null
fi
export CARGO_APK_RELEASE_KEYSTORE=$ks
export CARGO_APK_RELEASE_KEYSTORE_PASSWORD=$pw
cargo apk build --release -p dspctl-app --lib
ls -la target/release/apk/dspctl.apk

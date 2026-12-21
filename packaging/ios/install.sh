#!/usr/bin/env bash
# Sign dspctl with a free Apple ID and install it on a USB-connected iPhone.
# Run again to renew the 7-day signature (app settings are kept).
#
#   packaging/ios/install.sh [path/to/dspctl.ipa]
#
# Without an argument it downloads the newest IPA: the latest release if there
# is one, else the newest CI artifact. Needs: plumesign (Impactor CLI), gh,
# usbmuxd; the phone unlocked and trusting this computer. The first run asks
# for the Apple ID (`plumesign account login`); it is remembered afterwards.
set -euo pipefail
repo=dataO1/dspctl
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

ipa=${1:-}
if [[ -z $ipa ]]; then
  if gh release download -R "$repo" -p 'dspctl-*.ipa' -D "$work" 2>/dev/null; then
    ipa=$(ls "$work"/dspctl-*.ipa | head -1)
  else
    gh run download -R "$repo" -n dspctl-ios-unsigned -D "$work"
    ipa=$work/dspctl-unsigned.ipa
  fi
fi
echo "IPA: $ipa"

if ! plumesign account list 2>/dev/null | grep -q '@'; then
  echo "No Apple ID saved yet: logging in. The password (and a 2FA code) is asked next."
  read -r -p "Apple ID email: " apple_id
  plumesign account login -u "$apple_id"
fi

plumesign sign --package "$ipa" --apple-id --register-and-install
echo "Installed. First time only: on the iPhone allow the developer under"
echo "Settings > General > VPN & Device Management, then open dspctl."

#!/usr/bin/env bash
# Sign dspctl with a free Apple ID and install it on a USB-connected iPhone.
# Run again to renew the 7-day signature (app settings are kept).
#
#   packaging/ios/install.sh [path/to/dspctl.ipa]
#
# Without an argument it downloads the newest IPA: the latest release if there
# is one, else the newest CI artifact. Needs: isideload-install (dotfiles), gh,
# usbmuxd; the phone unlocked and trusting this computer. Every run asks for
# the Apple ID, its password and a 2FA code.
set -euo pipefail
repo=dataO1/dspctl
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

ipa=${1:-}
if [[ -z $ipa ]]; then
  if gh release download -R "$repo" -p 'dspctl-*.ipa' -D "$work" 2>/dev/null; then
    ipa=$(ls "$work"/dspctl-*.ipa | head -1)
  else
    # The ios job runs only on manual dispatch, so take the run of the newest
    # unexpired IPA artifact from main. Name an exact run: without one gh
    # searches every run and can hang.
    run=$(gh api "repos/$repo/actions/artifacts?name=dspctl-ios-unsigned&per_page=30" \
      --jq '[.artifacts[] | select(.expired | not) | select(.workflow_run.head_branch == "main")][0].workflow_run.id // empty')
    [[ -n $run ]] || { echo "No IPA artifact on main: run 'gh workflow run ci.yml -R $repo' first." >&2; exit 1; }
    timeout 120 gh run download "$run" -R "$repo" -n dspctl-ios-unsigned -D "$work"
    ipa=$work/dspctl-unsigned.ipa
  fi
fi
echo "IPA: $ipa"

read -r -p "Apple ID email: " apple_id
read -r -s -p "Apple ID password (hidden): " apple_pw; echo
# isideload-install = iloader's library as a CLI (dotfiles derivation).
ISIDELOAD_PASSWORD=$apple_pw isideload-install "$apple_id" "$ipa"
unset apple_pw
echo "First time only: on the iPhone allow the developer under"
echo "Settings > General > VPN & Device Management, then open dspctl."

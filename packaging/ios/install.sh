#!/usr/bin/env bash
# Sign dspctl with a free Apple ID and install it on a USB-connected iPhone.
# Run again to renew the 7-day signature (app settings are kept).
#
#   install-ios [path/to/dspctl.ipa]      (dev shell; or: nix run .#install-ios)
#
# Without an argument it installs the latest release if there is one, else the
# newest CI build of the pushed main branch. If main has newer app code than
# that build, it offers to build it on CI first. Needs: isideload-install
# (dotfiles), a logged-in gh, usbmuxd; the phone on USB, unlocked and trusting
# this computer. Every run asks for the Apple ID, its password and a 2FA code.
set -euo pipefail
repo=dataO1/dspctl
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

command -v isideload-install >/dev/null \
  || { echo "isideload-install is not on PATH (it comes from the dotfiles)." >&2; exit 1; }

# "<run id> <commit>" of the newest unexpired IPA artifact from main, or nothing.
newest_build() {
  gh api "repos/$repo/actions/artifacts?name=dspctl-ios-unsigned&per_page=30" \
    --jq '[.artifacts[] | select(.expired | not) | select(.workflow_run.head_branch == "main")][0]
          | select(. != null) | "\(.workflow_run.id) \(.workflow_run.head_sha)"'
}

# Id of the newest unfinished manual CI run on main, or nothing.
pending_build() {
  gh run list -R "$repo" -w ci.yml -b main -e workflow_dispatch -L 5 --json databaseId,status,headSha \
    --jq "[.[] | select(.status != \"completed\" and .headSha == \"$1\")][0].databaseId // empty"
}

# Build commit $1 (the head of main) on CI and wait for it.
build() {
  local run
  run=$(pending_build "$1")
  if [[ -z $run ]]; then
    gh workflow run ci.yml -R "$repo" --ref main
    for _ in {1..30}; do
      sleep 2
      run=$(pending_build "$1")
      [[ -z $run ]] || break
    done
  fi
  [[ -n $run ]] || { echo "The CI run did not show up: gh run list -R $repo" >&2; exit 1; }
  gh run watch "$run" -R "$repo" --interval 15 --exit-status
}

ipa=${1:-}
if [[ -z $ipa ]]; then
  if gh release download -R "$repo" -p 'dspctl-*.ipa' -D "$work" 2>/dev/null; then
    ipa=$(echo "$work"/dspctl-*.ipa)
  else
    head=$(gh api "repos/$repo/commits/main" --jq .sha)
    read -r run sha <<<"$(newest_build)"
    if [[ -z $run ]]; then
      echo "No IPA for main yet, building it on CI (about 15 to 30 min)."
      build "$head"
      read -r run sha <<<"$(newest_build)"
    elif [[ $sha != "$head" ]]; then
      # Commits that touch only docs, nix files etc. do not need a new build.
      changed=$(gh api "repos/$repo/compare/$sha...$head" \
        --jq '[.files[].filename | select(test("^(crates/|Cargo\\.|packaging/ios/(Info\\.plist|bundle\\.sh))"))] | length')
      if [[ $changed != 0 ]]; then
        echo "Newest IPA is from ${sha:0:7}, main is at ${head:0:7} with newer app code."
        read -r -p "Build main on CI first (about 15 to 30 min)? n installs the older IPA. [Y/n] " answer
        if [[ ! $answer =~ ^[Nn] ]]; then
          build "$head"
          read -r run sha <<<"$(newest_build)"
        fi
      fi
    fi
    [[ -n $run ]] || { echo "CI finished without an IPA artifact." >&2; exit 1; }
    echo "Installing the build of ${sha:0:7}."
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

# Run the vendor ALLControl under Wine in a throwaway prefix.
# Needs the app tree produced by `vendor-extract` (vendor-re/allcontrol).
# Usage: allcontrol-wine [path/to/vendor-re/allcontrol]
set -euo pipefail
app=${1:-vendor-re/allcontrol}
app=$(realpath "$app")
export WINEPREFIX=${WINEPREFIX:-$HOME/.local/share/dspctl/wine-allcontrol}
export WINEARCH=win64
export WINEDEBUG=${WINEDEBUG:--all}
mkdir -p "$WINEPREFIX"
cd "$app"
exec wine "Control Software.exe"

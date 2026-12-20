# Differential test: run the vendor ALLControl (from your own installer, see
# vendor-extract) against dspctl-sim inside an isolated network namespace, so
# the vendor's subnet sweep can never reach real devices on your LAN.
#
# Usage (from the dev shell):
#   unshare -rn bash scripts/allcontrol-vs-sim.sh <allcontrol-dir> <dspctl-sim> <outdir> [seconds]
# Needs: Xvfb, wine, ip (iproute2), imagemagick `import`.
set -u
app=$1 sim=$2 out=$3 secs=${4:-120}
mkdir -p "$out"
ip link set lo up
ip link add dummy0 type dummy
ip addr add 10.99.0.1/24 dev dummy0
ip link set dummy0 up
Xvfb :84 -screen 0 1600x1000x24 -nolisten tcp >/dev/null 2>&1 &
xv=$!
export DISPLAY=:84
unset WAYLAND_DISPLAY
sleep 2
"$sim" --bind 10.99.0.1:50675 --announce 10.99.0.255:50774 -v > "$out/sim.log" 2>&1 &
sp=$!
export WINEPREFIX=${WINEPREFIX:-$HOME/.local/share/dspctl/wine-allcontrol}
(cd "$app" && wine "Control Software.exe" > "$out/wine.log" 2>&1) &
w=$!
sleep "$secs"
import -window root "$out/screen.png" 2>/dev/null || true
kill $w 2>/dev/null; wineserver -k 2>/dev/null; sleep 1
kill $sp $xv 2>/dev/null
wait 2>/dev/null
echo "sim trace: $out/sim.log"
grep -ci 'violation' "$out/sim.log" | sed 's/^/NEVER-SEND violations: /'

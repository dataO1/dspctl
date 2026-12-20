# Extract and decompile the vendor ALLControl app from YOUR OWN installer MSI.
# Output goes to ./vendor-re (gitignored). Nothing here is redistributed.
# Usage: vendor-extract /path/to/DSP_Control_Software_64_bit_v_4_0_1_*.msi [outdir]
set -euo pipefail
msi=${1:?usage: vendor-extract <installer.msi> [outdir]}
out=${2:-vendor-re}
mkdir -p "$out"
out=$(realpath "$out")
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

msiextract -C "$out/msi" "$msi" >/dev/null
app="$out/msi/Program Files/DSP/Control Software"
ln -sfn "$app" "$out/allcontrol"

# py2exe appends library.zip to the exe.
unzip -o -q "$app/Control Software.exe" -d "$out/pyc" || true

python3 -m venv "$tmp/venv"
"$tmp/venv/bin/pip" -q install 'uncompyle6==3.9.3'
mkdir -p "$out/decompiled"
mods=$(find "$out/pyc" -maxdepth 1 -name '*.pyc' -printf '%f\n' | sed 's|\.pyc$||')
for m in $mods; do
  # Only the vendor's own modules (stdlib/numpy/scipy are skipped by name list).
  case "$m" in
    child_unit|cleanImage|configure_group|control_panel|countDSPs|data_model|d_*|definitions|diagram|dialog|fir_dialog|keyfile|main|makePDF|my_menu|MyOGLlike|mytime|network_*|one_unit|protocol|record|rta_measurements|select_*|server|svg_panel|user_config*) ;;
    *) continue ;;
  esac
  echo "$m"
done | xargs -P "$(nproc)" -I{} sh -c "'$tmp/venv/bin/uncompyle6' '$out/pyc/{}.pyc' > '$out/decompiled/{}.py' 2>/dev/null || echo 'failed: {}'"
echo "decompiled into $out/decompiled"

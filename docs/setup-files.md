# Setup files and the CLI workflow

Everything the GUI can do is reachable from `dspctl`. For tuning work (by a
person or an agent that measured the system) the unit of exchange is a
**setup file**: TOML in engineering units.

A setup file is **complete**: it describes the whole DSP setup. When it is
applied, every channel parameter the file does not list goes back to the
**unit's own default** (its empty preset), so the result never depends on what
the unit had before (old EQ bands, a gain changed by hand). The file only
needs to list what differs from that. Never reset: unit settings (`unit.*`:
name, network, standby), channel names, and the `comp.*` fields the unit
derives from the limiter.

The defaults are learned from the unit, not built into dspctl: units differ
per model, firmware and channel (input sources, routing, compressor types,
linked pairs). `dspctl defaults learn --yes` makes the unit load its empty
preset, reads every value and caches them per model and firmware build
(`~/.local/share/dspctl/defaults/`). The first complete `setup apply --yes`
does the same automatically; `setup diff` needs them learned. Learning changes
the live sound until a setup is applied or a preset recalled; stored presets
are untouched.

The empty preset links channel pairs (In 1+2, In 3+4, Out 1+2, Out 3+4). A
linked pair copies every write onto its partner, so a setup with different
settings per output must set `link = false` on out1 and out3. dspctl writes
link changes first.

For a quick change of a few values, mark the file partial:

```toml
[meta]
mode = "partial"               # only the listed parameters are written
```

## Workflow

```sh
U=192.168.0.50                                   # or: export DSPCTL_UNIT=...

dspctl setup template -o full.toml               # every parameter with defaults (offline)
dspctl -u $U setup export -o current.toml        # what the amp has now (backup!)
$EDITOR tuned.toml                               # list what differs from the defaults
dspctl setup validate tuned.toml                 # offline: unknown names, types, clamping, rounding
dspctl -u $U setup diff tuned.toml               # what would change on this amp
dspctl -u $U setup apply tuned.toml  # dry run: prints the plan
dspctl -u $U setup apply tuned.toml --yes --store 2 --name "Party"
dspctl -u $U preset recall 2
```

`apply` writes only values that differ, confirms each by the unit's echo, and
reports anything the unit clamped. `diff` and `apply` mark values that are
not in the file and go back to their default with `(default)`. `--store N` saves the result into preset
slot N afterwards.

## Format

```toml
[meta]
name = "Party"                 # preset name used by --store
model = "1_10_51"              # optional: refuse units of another model (skin id)
mode = "complete"              # default; "partial" writes only listed values

[in1]
gain = -6.0                    # dB
mute = false
input_select = "Analog 1"      # see `dspctl params in1` for all names

[out1]
gain = -3.0
invert = false
delay = 0.0                    # ms (speaker delay, 0-50)
align_delay = 0                # cm (0-1000)

[out1.hpf]                     # also [out1.lpf]
type = "Linkwitz-Riley 24"     # Butterworth/Bessel 6..24, Linkwitz-Riley 12/24/48 (48: outputs only)
freq = 33                      # Hz; HPF 19 / LPF 20001 = off
on = true

[out1.peq.1]                   # bands 1-10 on outputs, 1-15 on inputs
type = "Bell"                  # Bell, Notch, All-pass, Low shelf, High shelf, Band-pass, High-pass, Low-pass
freq = 57
q = 4.2                        # 0.1 steps; shelves: slope parameter, 3-25
gain = -2.0                    # dB, -12..+12
on = true

[out1.limiter]
threshold = 3.0                # dB; outputs capped at +12.6
release = 300                  # ms
attack = 5                     # ms (4 = shown as 0)

[out1.comp]                    # full-band compressor
ratio = 10.0
release = 100
hold = 100
gain = 0.0

[out1.blc.1]                   # band-limited compressors 1-4
type = "Full range"            # Band, High, Low, Full range
freq = 1000
q = 1.0
on = true
threshold = 1.0
ratio = 10.0
attack = 3500
release = 7000

[out1.mixer]                   # routing into this output, dB, -48 = off
in1 = -6.0
in2 = -6.0

[in1]                          # pairs: link on in1/in3/out1/out3
link = false

[unit]
name = "D4-3500"
standby_delay = 15             # minutes
```

Every path and its range: `dspctl params` (or `dspctl params out1`).

Notes for measurement-driven tuning:

- Q travels in 0.1 steps, gains in 0.01 dB, frequencies in whole Hz, delays
  in µs. `validate` warns when a value rounds.
- The unit's bell Q is wider than RBJ Q. Measured on this amp: entered Q is
  about 1.4x the RBJ Q for tops bells, 1.5-2.3x on the kick. Convert model Q
  to entered Q before writing, and verify by PEQ on/off A/B.
- Shelf Q is a slope parameter, not RBJ Q; the unit accepts 3-25.
- Limiter thresholds are the numbers ALLControl shows (dBu at the DSP
  output); keep the amplifier gain in mind when converting to speaker volts.

Example: `examples/dnb-pa-goto.toml` (the approved DnB PA preset).

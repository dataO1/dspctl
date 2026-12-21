# dspctl CLI guide

`dspctl` controls amplifiers built on the ALLDSP DSP platform (ALLControl
software) over Ethernet. Supported model: **Sinbosen D4-3500** = ALLDSP SBD44 +
D4, 4 inputs (in1-in4) and 4 outputs (out1-out4). Everything the GUI does is
available here. This guide is written for people and for automation agents.

## 1. Connecting

| What | How |
|:--|:--|
| Unit address | `-u <ip>` or `-u <ip:port>`, or `export DSPCTL_UNIT=<ip>` (port defaults to 50675) |
| Find units | `dspctl discover 192.168.1.0/24` (listens for announcements and probes every host in the subnet) |
| Check identity | `dspctl -u <ip> info` |
| Simulator | `dspctl-sim --bind 127.0.0.1:50675 -v`, then `dspctl -u 127.0.0.1 ...` |

Global flags (valid on every command):

| Flag | Meaning |
|:--|:--|
| `--read-only` | Refuse every write. Use for first contact with unknown hardware. |
| `-v`, `-vv` | Logging to stderr. |

Exit status is 0 on success and non-zero on any error; errors are printed to
stderr, results to stdout.

## 2. Parameter paths

Every parameter has a path. The same paths are used by `get`, `set`,
`params` and setup files.

```
<channel>.<name>                 in1.gain, out2.mute, out3.invert, out1.delay, out4.align_delay, in1.input_select, in2.name
<channel>.<block>.<name>         out1.hpf.freq, out1.lpf.type, in1.limiter.threshold, out2.comp.ratio
<channel>.peq.<band>.<name>      out1.peq.3.gain   (bands 1-15 on inputs, 1-10 on outputs)
<channel>.blc.<band>.<name>      out1.blc.1.threshold   (band-limited compressors 1-4)
<output>.mixer.<input>           out2.mixer.in1    (routing gain into an output, dB, -48 = off)
unit.<name>                      unit.name, unit.standby_delay, unit.sw_version (read-only)
```

`dspctl params [in1|out1|unit]` lists every path with its wire key, layer and
range. Prefixes select groups for `get`: `dspctl get out1.peq.3`, `dspctl get out1`.

Values are engineering units:

| Kind | Unit / form | Resolution |
|:--|:--|:--|
| gain, threshold | dB | 0.01 |
| freq | Hz | 1 |
| q, ratio | plain number | 0.1 |
| delay | ms | 0.001 |
| align_delay | cm | 1 |
| attack, release, hold | ms | 1 |
| standby_delay | minutes | |
| on, mute, invert, link | on/off, true/false, 1/0 | |
| type, input_select | names, e.g. `"Linkwitz-Riley 24"`, `"Low shelf"`, `"Analog 1"` | |

Out-of-range values are clamped by dspctl and the unit, and the clamped value
is printed. The output limiter threshold never exceeds the factory +12.6 dB.

## 3. Commands

| Command | Purpose |
|:--|:--|
| `discover [CIDR or IP ...] [--seconds N]` | Find units |
| `info` | Identity, firmware, user level, status flags, network |
| `params [channel]` | List parameters (offline) |
| `get <path or prefix>...` / `get all` | Read values |
| `set <path> <value>` | Write one value and print what the unit confirmed |
| `preset list` / `preset recall N` / `preset store N [--name X]` / `preset startup [N\|last]` | Preset slots 1-100; `startup` shows or sets the power-on preset |
| `setup template` / `export` / `validate` / `diff` / `apply` | Setup files (section 4) |
| `defaults show` / `defaults learn --yes` | The unit's own defaults that complete setups reset to (learned from the unit, cached) |
| `command "load empty preset"` | Load the unit's empty preset (live state only) |
| `dump [--presets] [-o file.json]` / `restore file.json --yes` | Raw full backup in wire units |
| `command standby\|wake\|locate` | Unit commands |
| `login <password>` | Log in to a higher user level |
| `meters [--seconds N]` | Live level and gain-reduction meters (dB), temperature |
| `watch` | Print every value change |
| `guide [setup]` | This guide; `guide setup` prints the setup-file reference |

## 4. Setup files (presets as text)

A setup file is TOML in engineering units. It is the way to hand tuned
settings from a measurement session to the amplifier. Files are complete:
applying one resets every channel parameter it does not list to the unit's
own default, learned once per model and firmware (`dspctl defaults learn
--yes`; unit settings and channel names excepted). The empty preset links
Out 1+2 and Out 3+4: set `link = false` when the outputs differ. `[meta] mode = "partial"`
writes only the listed values.

```sh
dspctl setup template -o full.toml                         # every parameter, defaults
dspctl -u $U setup export -o before.toml                   # back up the unit first
dspctl setup validate tuned.toml                           # offline check
dspctl -u $U setup diff tuned.toml                         # what would change
dspctl -u $U setup apply tuned.toml            # dry run (plan only)
dspctl -u $U setup apply tuned.toml --yes --store 2 --name "Party"
```

`apply` writes only values that differ (resets are marked `(default)`), waits for the unit to echo each one,
reports clamped or refused values, and with `--store N` saves the result as
preset N. Full format: `dspctl guide setup`.

## 5. Recipes for agents

**Read before you write.** Always export a backup and diff first:

```sh
dspctl -u $U setup export -o backup-$(date +%F-%H%M).toml
dspctl -u $U setup diff new.toml
```

**Measurement-driven EQ change** (e.g. a room mode at 57 Hz on the sub):

```toml
[out1.peq.1]
type = "Bell"
freq = 57
q = 4.2        # entered Q; the unit's bells are wider than RBJ, see below
gain = -2.0
on = true
```

```sh
dspctl setup validate fix.toml && dspctl -u $U setup apply fix.toml --yes
```

**A/B a band:** `dspctl -u $U set out1.peq.1.on off`, measure,
then `... on`.

**Level change:** `dspctl -u $U set out2.mixer.in1 -6`.

**Store and recall:** `dspctl -u $U preset store 3 --name "Garden"`,
`dspctl -u $U preset recall 3`. Recall replaces every DSP value.

Facts that matter when converting measurements into settings:

- Bell Q: the unit's bells are wider than RBJ bells of the same Q. Measured on
  this amp, entered Q ≈ 1.4 × RBJ Q (tops), 1.5-2.3 × on the kick. Verify by
  on/off A/B.
- Shelf Q is a slope parameter (3-25), not RBJ Q. Lower values are raised to 3.
- Q is sent in 0.1 steps (5.55 becomes 5.6). `validate` warns.
- Limiter thresholds are the numbers ALLControl shows (dBu at the DSP output).
  Speaker voltage = DSP voltage × amplifier gain.
- Crossover "off": HPF freq 19 Hz or LPF 20001 Hz, or `on = false`.
- Output delay (`delay`, ms) and alignment delay (`align_delay`, cm) add up.

## 6. Safety rules built in

- dspctl never sends firmware-update, bootloader, factory or flash-erase
  commands, and refuses commands that change the model number or clear presets.
- The output limiter is capped at +12.6 dB.
- Writes that change unit identity (IP, passwords) go through dedicated
  commands and are never retried automatically.
- Discovery only sends the 9-byte probe the vendor software also uses.

## 7. Troubleshooting

| Symptom | Cause / fix |
|:--|:--|
| `connecting ... timed out` | Wrong IP or subnet; amp must be on Ethernet (not USB); only one controller at a time, close ALLControl |
| `unsupported unit: skin ...` | Not an SBD44 + D4; dspctl refuses to write to models it does not know |
| `write ... not confirmed` | The unit did not echo; check `dspctl -u $U get <path>` |
| `unit applied X` warnings | The unit clamped or rejected the value; the printed value is what it has |

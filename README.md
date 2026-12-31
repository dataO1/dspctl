# dspctl

Free and open-source remote control for amplifiers built on the ALLDSP DSP platform,
the replacement for the vendor's Windows-only **ALLControl**. Tested on the
**Sinbosen D4-3500** (ALLDSP module *SBD44 + D4*, skin id `1_10_51`, firmware 3.9.3).

One Rust codebase with a [Slint](https://slint.dev) UI runs on Linux, Windows,
macOS, Android and iOS. The CLI drives everything the app can do, so presets can be
written as text files, versioned in git, and applied by scripts or agents after a
measurement session.

| Overview | Channel editor |
|:--:|:--:|
| ![Overview: input and output strips, meters, routing](docs/screenshots/overview.png) | ![Channel editor: EQ graph and parametric EQ](docs/screenshots/channel-editor.png) |

![Devices: units found on the network](docs/screenshots/devices.png)

Not affiliated with or endorsed by ALLDSP GmbH or Sinbosen. The protocol was
reimplemented for interoperability with hardware the authors own.

## What it does

| Area | Features |
|:--|:--|
| Devices | Finds units by their UDP announcements, a TCP probe of the local networks, and every address a unit was reachable at before; manual address entry; connection state |
| Overview | 4 input and 4 output strips: gain, mute, polarity, level and gain-reduction meters, input source, channel links, 4×4 routing matrix, temperature, presets with file save and load |
| Channel editor | Interactive EQ graph with draggable bands, 15 input / 10 output PEQ bands, crossovers (Butterworth, Bessel, Linkwitz-Riley up to LR48), speaker delay, alignment delay, copy to other channels |
| Dynamics | Peak limiter with dBu, volt and watt equivalents for your amplifier gain and speaker load, RMS compressor, 4 band-limited compressors |
| Presets | 100 slots: list, recall, store, rename, power-on preset; complete setup files in TOML; full raw backup and restore |
| Preset files | The preset folder and the unit's slots are one library: every file names its slot (`[meta] slot`), Save stores it verified, a per-slot status (in sync, pending, file only, unit only, unknown) with Sync all / Push / Pull / Verify; files are edited without a unit using its learned defaults; folder via Settings, `DSPCTL_PRESET_DIR` or `programs.dspctl.presetDir` ([details](docs/setup-files.md#in-the-app-preset-files-are-the-units-presets)) |
| Phones | The same UI adapts to phone sizes: menu and preset section in a drawer, bottom navigation, strips and tables reflow, no horizontal scrolling |
| Device | Unit name, firmware, status flags, standby and wake, locate, auto-standby, network settings, login |
| Safety | Output limiter capped at the factory +12.6 dB, read-only mode, firmware/bootloader/factory commands are never sent |
| Simulator | `dspctl-sim` behaves like the real D4-3500 (measured empty preset, linked pairs, request and reply limits, one controller at a time), so everything can be developed and tested without hardware |

Everything was verified against a real D4-3500: reads, writes with echo
confirmation, preset store and recall, power-on preset, and complete setup files
(apply, store, recall: `0 of 888 differ`). Details in
[`docs/protocol.md` §11](docs/protocol.md).

## Install

### Nix / NixOS

```nix
# flake.nix
inputs.dspctl.url = "github:dataO1/dspctl";

# Home Manager
imports = [ inputs.dspctl.homeManagerModules.default ];
programs.dspctl.enable = true;   # optional: unit = "192.168.0.100"; exports DSPCTL_UNIT
programs.dspctl.presetDir = "~/presets";   # optional: the app's preset folder (DSPCTL_PRESET_DIR)

# or as a plain package
home.packages = [ inputs.dspctl.packages.${pkgs.system}.dspctl ];
```

This installs `dspctl-app` (GUI), `dspctl` (CLI with man page and shell completions)
and `dspctl-sim` (simulator). `overlays.default` provides `pkgs.dspctl`.

Try it without installing:

```sh
nix run github:dataO1/dspctl          # GUI
nix run github:dataO1/dspctl#sim      # simulated D4-3500 on 0.0.0.0:50675
```

### Android

```sh
nix develop .#android -c scripts/build-apk.sh
```

### iOS

```sh
install-ios      # in the dev shell, or: nix run .#install-ios
```

Installs the latest build of `main` on an iPhone connected over USB, without a Mac
and without a paid developer account. CI builds the unsigned IPA on request; see [`packaging/ios/README.md`](packaging/ios/README.md).

## First contact with an amplifier

1. Connect the amplifier's Ethernet port to your network, or directly to your
   computer (it then uses a 169.254.x.x link-local address).
2. Turn the system down or disconnect the speakers for the first session.
3. `dspctl discover 192.168.0.0/24` (your subnet), then `dspctl -u <ip> --read-only setup export -o before.toml`.
   This reads every setting without writing anything.
4. Try one harmless write: `dspctl -u <ip> set in1.mute on`, then `off`.

The unit accepts one controller at a time: close the app (or ALLControl) while
the CLI talks to it.

## CLI

```sh
dspctl discover 192.168.0.0/24              # announcements, known hosts, and a probe of the subnet
dspctl -u 192.168.0.100 info
dspctl -u 192.168.0.100 get out1.peq.1 in1.gain
dspctl -u 192.168.0.100 set out1.hpf.freq 35
dspctl -u 192.168.0.100 preset list
dspctl -u 192.168.0.100 preset recall 7
dspctl -u 192.168.0.100 preset startup 7     # power-on preset
dspctl -u 192.168.0.100 meters
dspctl params out1                          # every parameter with range and unit
dspctl guide                                # full manual, written for people and agents
```

## Setup files: presets as text

A setup file is TOML in engineering units (dB, Hz, ms). It describes the complete
sound: everything it does not list goes back to the unit's own defaults, which
dspctl learns from the unit once per model and firmware. So applying a file always
gives the same result, whatever the amplifier had before.

```toml
[meta]
name = "Party"
model = "1_10_51"

[out1]
gain = -3.0
link = false
[out1.hpf]
type = "Linkwitz-Riley 24"
freq = 33
[out1.peq.1]
type = "Bell"
freq = 57
q = 4.2
gain = -2.0
on = true
```

```sh
dspctl setup validate party.toml                      # offline check
dspctl -u $U setup diff party.toml                    # what would change
dspctl -u $U setup apply party.toml --yes --store 7   # write, then store as preset 7
```

Format and workflow: [`docs/setup-files.md`](docs/setup-files.md). A complete
real-world example is [`examples/dnb-pa-goto.toml`](examples/dnb-pa-goto.toml),
a four-way DnB PA tuned with measurements.

## Development

```sh
nix develop                       # or: direnv allow
cargo test --workspace
cargo run -p dspctl-sim -- --bind 127.0.0.1:50675 -v
DSPCTL_CONNECT=127.0.0.1:50675 cargo run -p dspctl-app
cargo run -p dspctl -- -u 127.0.0.1 info
```

| Path | Content |
|:--|:--|
| `crates/proto` | Wire format: framing, cipher, checksums, keys, value codecs, device model, setup files |
| `crates/client` | Discovery, sessions with write confirmation, state cache, learned unit defaults |
| `crates/sim` | Simulated SBD44 + D4 that behaves like the real unit |
| `crates/cli` | The `dspctl` command-line tool |
| `crates/app` | Slint GUI for desktop, Android and iOS |
| `docs/` | Protocol specification, device model, CLI and setup-file guides |

## How the protocol was recovered

The vendor application is a py2exe-frozen Python 2.6 program. Its bytecode
decompiles cleanly, which gave the framing, the fixed XOR key stream, the checksums,
the parameter key space and the command codes. The result was cross-checked against
101 request frames captured from real ALLControl traffic by the
[zerodsp](https://github.com/Vyjill/zerodsp) project (every frame decodes and
re-encodes byte for byte, `crates/proto/tests/conformance.rs`) and then against a
real D4-3500. No vendor code or binaries are included in this repository;
`nix run .#vendor-extract` reproduces the analysis from your own installer.

## License

GPL-3.0-or-later.

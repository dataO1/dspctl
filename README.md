# dspctl

Free/open-source network control for amplifiers built on the ALLDSP DSP platform
("ALLControl" / "DSP Control Software"), starting with the **Sinbosen D4-3500**
(ALLDSP module *SBD44 + D4*, skin id `1_10_51`).

dspctl runs on Linux, Windows and macOS, and on Android and iOS phones, from one
Rust codebase with a [Slint](https://slint.dev) UI.

Not affiliated with or endorsed by ALLDSP GmbH or Sinbosen. The protocol was
reimplemented for interoperability with hardware the authors own.

## What it does

| Area | Features |
|:--|:--|
| Devices | UDP announcement discovery, safe TCP probe of a subnet, manual IP, connection state |
| Overview | 4 input / 4 output strips: gain, mute, polarity, meters (level + gain reduction), source select, links, 4×4 routing matrix, temperature, standby |
| Channel editor | Interactive EQ graph, 15 input / 10 output PEQ bands, HPF/LPF (Butterworth/Bessel/Linkwitz-Riley up to LR48), delay, alignment delay, limiter, compressor, 4 band-limited compressors, channel copy, linked pairs |
| Presets | 100 slots: list, recall, store/rename; full JSON backup/restore of all parameters |
| Device | Unit name, firmware info, status flags, standby/wake, locate, auto-standby, network settings, login |
| Safety | Output limiter capped at the factory +12.6 dB, speaker layer locked behind *installer mode*, read-only mode, every vendor firmware/bootloader/factory command is refused |

## Install

Nix flake (GUI `dspctl-app`, CLI `dspctl` with man page and completions, simulator `dspctl-sim`):

```nix
# flake.nix
inputs.dspctl.url = "github:dataO1/dspctl";

# Home Manager
imports = [ inputs.dspctl.homeManagerModules.default ];
programs.dspctl = { enable = true; unit = "192.168.1.50"; };   # unit: optional default DSPCTL_UNIT

# or plain package
home.packages = [ inputs.dspctl.packages.${pkgs.system}.dspctl ];
```

`overlays.default` provides `pkgs.dspctl`. Usage guide: `dspctl guide`, `man dspctl`.

## Quick start (NixOS / any Nix)

```sh
nix run github:dataO1/dspctl            # GUI
nix run github:dataO1/dspctl#cli -- discover 192.168.1.0/24
nix run github:dataO1/dspctl#sim        # simulated D4-3500 on 0.0.0.0:50675
```

Development:

```sh
nix develop                              # or: direnv allow
cargo test --workspace
cargo run -p dspctl-sim -- --bind 127.0.0.1:50675 -v
cargo run -p dspctl-app                  # DSPCTL_CONNECT=127.0.0.1:50675 to auto-connect
cargo run -p dspctl -- -u 127.0.0.1 info
```

## CLI

```sh
dspctl discover 192.168.0.0/24           # listen + probe
dspctl -u 192.168.0.50 info
dspctl -u 192.168.0.50 get in1.gain out1.peq
dspctl -u 192.168.0.50 set in1.gain -6
dspctl -u 192.168.0.50 --installer set out1.hpf.freq 35
dspctl -u 192.168.0.50 --installer set out1.peq.3.gain -2.5
dspctl -u 192.168.0.50 preset list
dspctl -u 192.168.0.50 preset recall 2
dspctl -u 192.168.0.50 dump --presets -o backup.json
dspctl -u 192.168.0.50 meters
dspctl params out1                       # every parameter, key and range
```

## Setup files (presets as text)

Presets can be written as TOML in engineering units, validated offline, diffed
against the amp, applied, and stored into a preset slot, all from the CLI:

```sh
dspctl setup validate examples/dnb-pa-goto.toml
dspctl -u 192.168.0.50 --installer setup apply examples/dnb-pa-goto.toml --yes --store 2
dspctl -u 192.168.0.50 setup export -o backup.toml
```

Format and workflow: [`docs/setup-files.md`](docs/setup-files.md).

## First contact with real hardware

1. Connect the amp's Ethernet port and give your machine an address in the amp's subnet.
2. Turn the system volume down or disconnect speakers for the first session.
3. `dspctl discover <subnet>/24`, then `dspctl -u <ip> --read-only dump -o before.json`.
   This reads everything without writing.
4. Try one harmless write: `dspctl -u <ip> set in1.mute on`, then `off`.
5. Only then use the GUI. Installer mode (speaker layer) stays off unless you need it.

## Layout

| Path | Content |
|:--|:--|
| `crates/proto` | Wire format: framing, cipher, checksums, keys, value codecs, device model (ranges, units, safety caps) |
| `crates/client` | Discovery, sessions, write confirmation, state cache, events |
| `crates/sim` | Simulated SBD44 + D4 unit for development and tests |
| `crates/cli` | `dspctl` command-line tool |
| `crates/app` | Slint GUI (desktop + Android + iOS) |
| `docs/protocol.md` | Protocol specification |
| `docs/device-model.md` | Device capabilities and parameter ranges |
| `scripts/` | Research helpers (vendor extraction for interoperability analysis, Wine runner) |

## How the protocol was recovered

The vendor application is a py2exe-frozen Python 2.6 program. Its bytecode
decompiles cleanly, which gave the exact framing, the fixed XOR key stream,
checksums, key space and command codes. The result was cross-checked against
101 request frames captured from real ALLControl ↔ ALLDSP 1.10.51 traffic by
the [zerodsp](https://github.com/Vyjill/zerodsp) project; every frame decodes
and re-encodes byte for byte (`crates/proto/tests/conformance.rs`). No vendor
code or binaries are included in this repository. `nix run .#vendor-extract`
reproduces the analysis from your own installer.

## License

GPL-3.0-or-later.

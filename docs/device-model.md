# SBD44 MK2 + D4 (Sinbosen D4-3500): device model and feature set

Clean-room description of how ALLDSP ALLControl v4.0.1 models the Sinbosen D4-3500.
The source is the decompiled client and its installed data files. No vendor code is reproduced.

## Sources and conventions

- `RE` = `/home/data01/Projects/dspctl-re`. Decompiled sources are `RE/decompiled/*.py`, and the installed app is `RE/allcontrol/`.
- Skin files are abbreviated `A:n`, `D:n`, `U:n` and `L:n`. These mean line `n` of `allcontrol/skins/1_10_51_0_{a,d,u,l}/default.cfg`.
- Python files are cited as `file.py:line`. Lines are approximate (±5) because uncompyle6 output shifts.
- A wire key is `(struct, member, channel, num)`. In the vendor code `num` is called "index".
- `raw` is the integer on the wire. `display = raw / scale`.
- UNCERTAIN marks inference that no line of code states directly. These items need a capture or a hardware test.

---

## 1. How ALLControl decides what this device can do

### 1.1 Identity

1. The unit announces itself by UDP broadcast. The packet starts `DDB`, is 42 bytes long and ends in `Q`.
   - Ports are 50674 and 50774. Bytes 33/34/35 carry the unit type triple, and the model number follows (`d_ethernet.py:636-648`).
   - The tail `67890Q` marks an MK2 unit.
   - Control traffic uses TCP 50675 (`d_ethernet.py:386,434`).
2. At connect the client reads GLOBAL (struct 13) members:
   - SW_VERSION 33, MODEL_FIRMWARE 49, MODEL_NUMBER 48, CURRENT_USER 38, ACCESS_RIGHTS 30, HARDWARE_STATUS_FLAGS 35, SHORT_NAME 16, PIN 51.
   - Then mute (`d_protocol.py:2624-2663`).
3. The skin id is `<type>_<model number>`. Type `1_10_51` with model number 0 gives `1_10_51_0`. `main.cfg` names it "SBD44 MK2 + D4" (`main.cfg:13`).
   - The siblings are `1_10_51_1` (SBD44 + Milan + D4), `_2` (MK2 + D2) and `_3` (Milan + D2) (`main.cfg:79-86`).
4. `versions.cfg` expects firmware 4.0.0 for `1_10_51` (`versions.cfg` `fwl`).

### 1.2 File chain for SBD44 D4

| Step | File | Role |
|---|---|---|
| 1 | `allcontrol/main.cfg` | `supported_units` includes `1_10_51_0` (`main.cfg:27`). Global flags (section 5.3). |
| 2 | `skins/1_10_51_0/default.cfg` + `pw_panel.svg` | Bare skin. One view, `pw_panel`, with one text control `check_password` → `(13,29,0,0)`. Shown before login. |
| 3 | `skins/1_10_51_0_<sfx>/default.cfg` | The real device model. It lists views, controls, wire keys, min, max, default and choice lists, chosen by user level (1.3). |
| 4 | `skins/1_10_51_0_<sfx>/*.svg` | Panel artwork. Element ids equal control names. |
| 5 | `skins/1_10_51_0_<sfx>/channelFlagMask.cfg` | Per-control visibility overrides (section 5.2). |
| 6 | `configurations/DPD4.cfg` + `DPD4.csv` | Front-panel (D4 display, keys, LEDs) preset. This is not an amp config. It is selected by the display-type byte the unit reports (`v0=189` UI-control record, `primary & 15 == 3` → `D4`, `user_config_display.py:9`, `user_config.py:88-117`). |
| 7 | `factory/SBD44 D4 20250313.51023 … .ffi` | Raw flash image: firmware, 5 presets, global and last setting. See section 7. |
| 8 | `dfi/1_10_51_0.{dfi,dfu,txt}` | Firmware and bootloader images (SKIP). The `.dfu` is byte-identical to the `.ffi`. |
| 9 | `local/english.cfg` | UI strings. |

`subtypes.cfg` has no entry for `1_10_51`. It only covers legacy MK1 OEM ids such as `1_1_51` "SBD44 Default".

### 1.3 Skin selection by user level

- Levels come from the unit as `CURRENT_USER (13,38)` (`protocol.py:60-80`):

  | Value | Level |
  |---|---|
  | 0 | AllDSP |
  | 1 | Factory |
  | 2 | Developer |
  | 3 | Admin |
  | 4 | User |
  | 5 | Locked |

- Lower numbers have more privilege. If the value is unread, the client assumes Locked (`child_unit.py:741`).
- Suffix mapping is `0/1/2 → _d`, `3 → _a`, `4 → _u` and `5 → _l` (`one_unit.py:230-240`, `child_unit.py:1070-1120`, `control_panel.py:990-1025`).
- If the rights include `arShowFullSkin` (33554432), Admin, User and Locked also get `_d`.
- Fallback order is `<type>_<model><sfx>`, then `<type>_0<sfx>`, then `_u`, then the bare skin (`one_unit.py:244-283`).

### 1.4 Runtime configuration read from the device

- Every SBD44 skin sets `skip = True` (`A:10`). This disables the bulk config path in `d_protocol.get_config_vars` (`d_protocol.py:2732-2775`).
- Instead, `child_unit.get_config_vars` (`child_unit.py:5476-5622`) walks every section of the active skin. It expands `channel`/`channels` × `num` into keys and queues a GET for each (`data_model.fastAdd`, `data_model.py:92-109`).
- Meters, commands, struct 255 and members ≥1000 are excluded (`data_model.py:165-224`, `d_protocol.py:4554`).
- Preset names `(9,16,i,0)` are read for i = 1..100 (`child_unit.py:5527-5541`).
- After that, IP `(13,87)`, subnet `(13,40)` and STARTUP_PRESET `(13,43)` are read (`d_protocol.py:3141-3237`).
- MK2 firmware at build 41995 or later also reads the activity log (13,59) and 512 UI-control records `(32,64,ui>>8,ui&255)` (`d_protocol.py:4248-4257`).

**Consequence for dspctl.** The set of parameters is defined by the skin. The device has no capability descriptor. The capability table must ship with dspctl as data built from `_d` (the superset) and `_a`.

### 1.5 Wire scaling

- Formats and scales come from `protocol.py` `MEMBER_FORMATS`/`MEMBER_SCALE` (`protocol.py:346-420`). The `scale=` lines in the skin are ignored unless `custom_scales` is set, and no SBD44 skin sets it (`d_protocol.py:3508-3540`).
- Several skin `scale=` values are wrong, for example `peq_q_11 scale=11`. Do not use them.
- Unlisted members default to big-endian `int32` (`protocol.py:434-438`).
- Exception: `PRESET_GLOBAL.DELAY (9,8)` has scale 1 (`data_model.py:94-96`).

| Member (id) | Format | Scale |
|---|---|---|
| GAIN 0 | i16 BE | 100 |
| FREQ 1 | u16 BE | 1 |
| Q 2 | u16 BE | 10 |
| TYPE 3 | u8 | 1 |
| THRESHOLD 4 | i16 BE | 100 |
| ATTACK 5 / RELEASE 6 / HOLD 7 | i16 BE | 1 (ms) |
| DELAY 8 | u32 BE | 1000 (µs from ms) |
| MUTE 14, INVERT 15, ON 24, LINK 25, COMMAND 26 | u8 | 1 |
| SHORT_NAME 16 | 16 bytes, space padded | n/a |
| LONG_NAME 17 | 64 bytes | n/a |
| PRESET_NUMBER 18, STARTUP_PRESET 43, INPUT_SELECT 44, IP 87, SUBNET 40, HW_STATUS 35, AMP_READINGS 37/39, CONFIGURATION 36 | u32 BE | 1 |
| RATIO 27 | i16 BE | 10 |
| STANDBY_DELAY 34 | u32 BE | 60000 (ms from min) |
| KNEE 61, THRESHOLD_LIMIT 62, GAIN_ADJUSTMENT 63 | i16 BE | 1 (not used by SBD44) |
| UI_CONTROL 64 | 8 bytes | n/a |
| CHECK_PASSWORD 29 | 8 bytes | n/a |
| VU 10/11, GR 12/13 | i8 | 1 (dB) |
| FIR 128 | i32 BE | Q31 |

Wire framing:
- MK2 packets start `DDW` with a 10-byte header. The length is in bytes 8–9.
- The payload is XOR-obfuscated with a fixed table (`d_protocol.py:71-72,4631,4923`). The checksum is an XOR seeded with 170 (`d_protocol.py:4715`).
- GET fragment: `[3][7][s][m][ch][num]'j'`.
- SET fragment: `[4][6+len][s][m][ch][num][value BE]` (`d_protocol.py:4562,4622`).
- The protocol document should cover framing in detail. It is listed here only for orientation.

---

## 2. Channel model

| Wire channel | Name (default) | Role |
|---|---|---|
| 0, 1, 2, 3 | In 1..4 (skin letters A..D) | Inputs |
| 128, 129, 130, 131 (0x80..0x83) | Out 1..4 | Outputs |
| 0 | n/a | Global/device keys (struct 9, 11, 13) |

- Channel discovery comes from `get_all_channels` (`d_protocol.py:3275`). It takes every skin section with struct 0 (gain) or -1 (VU) and a single `channel`.
- Channel names are `(14,16,ch,0)`, 16 characters. The skin default is "No Name", the factory default is "In 1".."Out 4" (from the .ffi).
- **Links** are `(10,25,ch,2)`, a boolean on the first channel of each pair:
  - `link_ab` = ch 0 links In1+In2.
  - `link_cd` = ch 2 links In3+In4.
  - `out_link_0` = ch 128 links Out1+Out2 (`linkee=129`).
  - `out_link_2` = ch 130 links Out3+Out4 (`linkee=131`).
  - Source lines are `A:1374,2008,652,660`.
  - The link is client-side behaviour (section 5.4). The device only stores the flag (UNCERTAIN whether firmware also mirrors).
- **Bridge** pairs are `[[0,1],[2,3]]`, which means Out1+2 and Out3+4 (`A:262`).
  - They are stored as bits in `PRESET_GLOBAL.CONFIGURATION (9,36,0,0)`: `confBridge = 256 << pair`, `confTwoWay = 4096`, `confAllModes = 61440` (`protocol.py:51-55`, `child_unit.py:1984-2030`).
  - A bridged slave channel is hidden in the UI.
- **Mute channel set.** `_u`/`_l` define `mute_channels=[0,1,2,3]` (`L:12`). `_a`/`_d` fall back to all input channels (`d_protocol.py:3289-3303`). Output mutes are still individual keys.
- **Groups** (multi-unit) are a host-side concept (`configure_group.py`). See section 5.

---

## 3. Per-channel processing

### 3.0 Two layers

The skins split processing into two layers.

- **Speaker layer, Developer only (`_d`).**
  - Covers output HPF/LPF (crossover), output PEQ, output polarity, output delay (struct 2), output gain on the XV panel, the output limiter and the dynamics bands.
  - Edited in `XV_panel` and the `_d` `out_panel` (`D:288,580,793`).
- **User/preset layer, Admin (`_a`).**
  - Covers input gain, input PEQ, input HPF/LPF, input limiter, mixer, output gain, mute, and an extra output alignment delay in cm (struct 9).
  - In `_a`, `out_panel` contains only mixer, mute, VU and delay (`A:455-502`), and there is no `XV_panel`.

UNCERTAIN: whether Admin can reach output EQ through `in_panel` by selecting an output with `cs_outN`. The admin `channelFlagMask.cfg` force-shows `cs_out1..4`, and `control_panel.py:1217` exempts `_a` from the output-panel access check, but `out_panel` is the view tied to `cs_out` (`cs_button_value=cs_out`).

**dspctl decision needed.** Expose both layers, because the user owns the device. Keep the speaker layer behind an explicit "speaker/installer" mode, since it holds the amp-protection limiter (section 3.5).

### 3.1 Input chain (channels 0..3), in signal-flow order

The order follows the panel layout and the factory image record order (`HPF/LPF → PEQ → dynamics → limiter`). UNCERTAIN: the true DSP order is firmware-internal.

| Block | Wire key | Range (display) | Raw range | Default | Notes / source |
|---|---|---|---|---|---|
| Input select | (13,44,ch,0) u32 | codes below | n/a | 0x10 (Analog 1) | `A:2501-2528` |
| Input gain | (0,0,ch,0) i16 ×100 | −48 … +12 dB | −4800 … 1200 | 0 | −48 is shown as "Mute" (`off_value`) (`A:503,622`) |
| Mute | (7,14,ch,0) u8 | 0/1 | n/a | 0 | `A:890` |
| Polarity | (8,15,ch,0) u8 | 0/1 | n/a | 0 | `_d` only (`D:2038`) |
| Delay | (2,8,ch,0) u32 ×1000 | 0 … 20 ms | 0 … 20000 µs | 0 | `A:1201`. A unit selector offers ms, s, mm, m, mil, inch, feet (`control_panel.py:3170-3175`). The speed of sound used is UNCERTAIN. |
| HPF freq | (4,1,ch,0) u16 | 19 … 20000 Hz | same | 19 (= off) | `A:1819` |
| HPF type/slope | (4,3,ch,0) u8 | codes in 3.4 | n/a | 0 | `A:897` |
| HPF on | (4,24,ch,0) u8 | 0/1 | n/a | 0 | `A:2085` |
| LPF freq | (3,1,ch,0) u16 | 20 … 20001 Hz | same | 20001 (= off) | `A:2125` |
| LPF type/slope | (3,3,ch,0) u8 | codes in 3.4 | n/a | 0 | LR48 (0x27) is removed for inputs (`control_panel.py:2696-2703`) |
| LPF on | (3,24,ch,0) u8 | 0/1 | n/a | 0 | `A:787` |
| PEQ ×15 | (5,m,ch,num 0..14) | see 3.3 | n/a | n/a | Bands 10..14 exist only on inputs. Only bands 0..9 have panel controls. The graph drives 0..14 (`A:1038-1052`). |
| Dynamics band filters ×4 | (5,m,ch,num 15..18) | see 3.6 | n/a | n/a | n/a |
| Compressor / dynamics | (12,m,ch,num 0..4) | see 3.6 | n/a | n/a | n/a |
| Limiter threshold | (6,4,ch,0) i16 ×100 | −48 … +24 dB | −4800 … 2400 | max (+24 = off) | Shown in dBu in `in_panel` (`A:1311`) |
| Limiter release | (6,6,ch,0) i16 | 10 … 10000 ms | same | 50 | `A:641` |
| Limiter attack | (12,5,ch,0) i16 | 4 … 10000 ms | same | 10 | Shares the compressor-num-0 attack key. 4 is shown as "0" (`A:2537`). |

**Input select codes** (`A:2501`):

| Code | Source |
|---|---|
| 0x10 | Analog 1 |
| 0x11 | Analog 2 |
| 0x21 | Analog 1+2 |
| 0x12 | Analog 3 |
| 0x13 | Analog 4 |
| 0x23 | Analog 3+4 |
| 0x50 | Dante 1 |
| 0x51 | Dante 2 |
| 0x61 | Dante 1+2 |
| 0x52 | Dante 3 |
| 0x53 | Dante 4 |
| 0x63 | Dante 3+4 |
| 6 | White noise |
| 7 | Pink noise |
| 8 | Sine |

- `_u`/`_l` add Milan codes 0x70, 0x71, 0x81, 0x72, 0x73, 0x83 (`L:763`). That list is shared across the 1_10_51 family. The D4-3500 has no Milan, so those codes apply to `_1`/`_3`.
- The pattern is: high nibble = source bus (1 analog, 5 Dante, 7 Milan; +1 for a summed pair), low nibble = channel. UNCERTAIN: inferred from the pattern.
- The "AES backup" option (`support_aes_backup_onoff`) is a global failover flag (section 4.7).

### 3.2 Mixer (routing)

| Key | Range | Raw | Default |
|---|---|---|---|
| (1,0,out_ch 128..131,num = input 0..3) i16 ×100 | −48 … 0 dB, where −48 means off | −4800 … 0 | Diagonal 0 dB (In n → Out n), all others −48 (from the .ffi) |

- `channel` is the output and `num` is the input (`A:2072,1322,794,1085`, `control_panel.py:405-410`).
- There is no separate on/off in the protocol. The factory image stores an "on" flag next to each gain (section 7.4), but the client only writes gain.
- The 4×4 matrix allows summing.

### 3.3 PEQ (struct 5, all channels)

| Member | Key | Range | Raw | Default |
|---|---|---|---|---|
| Type | (5,3,ch,n) u8 | codes below | n/a | 128 Bell |
| Freq | (5,1,ch,n) u16 | 20 … 20000 Hz | same | Skin: 20, 50, 100, 250, 500, 1k, 2.5k, 5k, 10k, 15k (bands 0..9), 20 (10..14). Factory image: 20, 40, 80 … 10240, 67, 200, 600, 1800, 5400 |
| Q | (5,2,ch,n) u16 ×10 | 0.2 … 25 | 2 … 250 | 1.0 |
| Gain | (5,0,ch,n) i16 ×100 | −12 … +12 dB | −1200 … 1200 | 0 |
| On | (5,24,ch,n) u8 | 0/1 | n/a | 0 |

- **Band counts.** Inputs have 15 bands (num 0..14). Outputs have 10 (num 0..9). Both also have 4 dynamics band slots (num 15..18).
- **Type codes** (`protocol.py:8-15`, `A:694`):

  | Code | Type |
  |---|---|
  | 128 | Bell |
  | 129 | Notch |
  | 130 | All-pass |
  | 131 | Low shelf |
  | 132 | High shelf |
  | 133 | Band-pass |
  | 134 | High-pass (2nd order) |
  | 136 | Low-pass (2nd order) |

  135 is unused.
- The meaning of Q depends on the type (`control_panel.py:1519-1541`):
  - **Bell, band-pass, all-pass:** Q. The UI can instead show bandwidth in octaves, `BW = (2/ln2)·asinh(1/(2Q))`.
  - **Notch:** the stored Q is shown ×10, as "10..80".
  - **PEQ HP/LP:** the stored Q is shown ÷10, as "0.5..2.0". The diagram clamps the stored value to 5..20.
  - **Shelves:** the stored value is shown as a slope of `30/Q` dB/oct. The stored value is clamped to 3..25.
- The Q/BW toggle `(255,1000)` is UI-only and never sent (`protocol.py:237`).

### 3.4 Crossover HPF/LPF slope codes (struct 3/4, member 3)

Codes come from `A:826`/`D:1126`. Code = `family<<4 | (order−1)`, where the family is 0 Butterworth, 1 Bessel or 2 Linkwitz-Riley (`diagram.py:1938-1950`).

| Code | Filter | Code | Filter |
|---|---|---|---|
| 0x00 | Butterworth 6 dB/oct | 0x12 | Bessel 18 |
| 0x10 | Bessel 6 | 0x03 | Butterworth 24 |
| 0x01 | Butterworth 12 | 0x13 | Bessel 24 |
| 0x11 | Bessel 12 | 0x23 | Linkwitz-Riley 24 |
| 0x21 | Linkwitz-Riley 12 | 0x27 | Linkwitz-Riley 48 (outputs only) |
| 0x02 | Butterworth 18 | | |

- "Off" is the `on` member set to 0. The graph also treats HPF ≤ 19 Hz or LPF ≥ 20001 Hz as off.
- The factory image stores HPF 19 Hz and LPF 20002 Hz.

### 3.5 Output chain (channels 128..131)

| Block | Wire key | Range | Raw | Default | Layer / source |
|---|---|---|---|---|---|
| Mixer | section 3.2 | n/a | n/a | n/a | Admin |
| Output gain | (0,0,ch,0) i16 ×100 | −48 … +12 dB (−48 = Mute) | −4800 … 1200 | 0 | Admin (`A:303,862`) |
| Mute | (7,14,ch,0) | 0/1 | n/a | 0 | Admin |
| Polarity | (8,15,ch,0) | 0/1 | n/a | 0 | Defined in `_a` (`A:1805,1843`) but placed only in `_d` panels |
| Alignment delay | (9,8,ch,0) u32, scale 1 | 0 … 1000, shown in cm | same | 0 | Admin Main_panel `delay0..3` (`A:2550-2577`) |
| Speaker delay | (2,8,ch,0) u32 ×1000 | 0 … 50 ms | 0 … 50000 | 0 | Developer (`D:1989`) |
| HPF / LPF | as 3.1, all slope codes including LR48 | n/a | n/a | off | Developer (XV_panel) |
| PEQ ×10 | (5,·,ch,0..9) | as 3.3 | n/a | n/a | Developer |
| Dynamics ×4 bands + compressor | section 3.6 | n/a | n/a | n/a | Developer |
| Limiter threshold | (6,4,ch,0) i16 ×100 | −48 … **+12.6 dB** (`_d`) / **+14.25 dB** (`_a`) | −4800 … 1260 / 1425 | max | `D:1917`, `A:1724` |
| Limiter release | (6,6,ch,0) | 10 … 10000 ms | same | 50 | n/a |
| Limiter attack | (12,5,ch,0) | 4 … 10000 ms | same | 10 | n/a |

- Struct 2 delay and struct 9 delay are two separate parameters. They do not conflict.
- **Limiter hold.** There is no limiter-hold control. `HOLD (6,7)` exists in the protocol but no SBD44 skin uses it.
- **Factory limiter values** (from the .ffi, section 7.4):
  - Each output carries a threshold of about 12.6 dB in the limiter record and about 18.6 dB in the compressor-num-0 record. Inputs carry 24 dB (off).
  - The developer skin caps the output limiter at exactly 12.6 dB. So 12.6 dB is the factory amp-protection ceiling, and dspctl must not exceed it by default.
  - The admin skin's +14.25 dB allows about 1.65 dB over that.
  - UNCERTAIN: which record the firmware uses as the peak limiter and which is the RMS stage.

### 3.6 Dynamics (compressor + 4 band compressors)

Full-band stage, struct 12, num 0 (`A:315-337,927`):

| Param | Key | Range | Default |
|---|---|---|---|
| Make-up gain | (12,0,ch,0) ×100 | −12 … +12 dB | 0 |
| Attack | (12,5,ch,0) | 1 … 10000 ms. The limiter control uses min 4. | 100. The limiter view uses 10. |
| Release | (12,6,ch,0) | 1 … 10000 ms | 100 |
| Hold | (12,7,ch,0) | 1 … 10000 ms | 100 |
| Ratio | (12,27,ch,0) ×10 | 1.2 … 25.0 | 10.0 |
| Threshold | (12,4,ch,0) ×100 | No `_a`/`_d` section for num 0. The factory image has 18.6 dB on outputs (UNCERTAIN). | n/a |

Band stages, n = 1..4. The filter is (5,·,ch,14+n) and the compressor is (12,·,ch,n) (`A:2201-2500`, `dynamics_panel.svg`):

| Param | Key | Range | Default |
|---|---|---|---|
| Band filter type | (5,3,ch,14+n) | 133 "Band Cut", 134 "High Cut", 136 "Low Cut", 255 "Full Range" | 133 |
| Band freq | (5,1,ch,14+n) | 20 … 20000 Hz | 1000 |
| Band Q | (5,2,ch,14+n) ×10 | 0.5 … 25 | 1.0 |
| Band enable | (5,24,ch,14+n) | 0/1 | 1 (`_d` only, `D:2392`) |
| Threshold | (12,4,ch,n) ×100 | −48 … +24 dB. The panel text unit is Vrms (0.775 V reference conversion, `svg_panel.py:2480-2510`). | +24 |
| Ratio | (12,27,ch,n) ×10 | 1.2 … 25 | 10.0 |
| Attack | (12,5,ch,n) | 10 … 10000 ms | 100 |
| Release | (12,6,ch,n) | 10 … 10000 ms | 100 |

- UNCERTAIN: the labels "Band/High/Low Cut" disagree with the PEQ meaning of codes 133/134/136 (band-pass, high-pass, low-pass). These probably mean "the band this compressor acts on". Verify on hardware.

### 3.7 Things the protocol defines that SBD44 does not use

- **Knee, threshold limit, gain adjustment and protect.** `KNEE (61)`, `THRESHOLD_LIMIT (62)`, `GAIN_ADJUSTMENT (63)` and `PROTECT` (struct 17) appear in no SBD44 skin. `_d` only declares the `member_id_knee=61` alias (`D:34`). Treat them as absent.
- **FIR, configured in `_d` only** (`D:12-25`).
  - Outputs have 144 taps each (`firBlockSize=144`, `fs=48000`, `fir_taps={128..131:144}`).
  - Flavours 0..5 redistribute 576 taps across outputs: 576 on Out1, 288+288, and so on.
  - Taps are key `(15,128,ch,tap)`, i32 Q31.
  - The factory image holds unit impulses, so FIR is bypassed. Classified SHOULD/SKIP (section 5).
- **Noise gate and feedback suppression.** Neither exists anywhere in the SBD44 skins.
- **Tone control, master volume and timer.** These are generic flags with no SBD44 controls.

---

## 4. Global and device parameters

### 4.1 Presets

| Item | Key / mechanism | Source |
|---|---|---|
| Count | 100 slots (`recall_preset` max 100). `preset_no` allows up to 250, but only 100 are listed. The factory image ships 5 (Factory Default, Preset 2..5). | `A:1591,1599`, `child_unit.py:5527-5541` |
| Slot name | (9,16,n,0) 16 bytes. An empty name or "Empty" means an empty slot. | `d_protocol.py:4322-4329`, `control_panel.py:2284` |
| Long name | (9,17,0,0) 64 bytes, `_d` only | `D:530` |
| Working name | (9,16,0,0) | `A:405` |
| Current/selected number | (9,18,0,0) | `A:1599` |
| Recall | Write (9,18,0,0)=n, then command 1, then flush the cache and re-read all keys | `child_unit.py:6299-6315` |
| Store / rename | Check the read-only range and confirm overwrite. Write the name to (9,16,0,0), write (9,18,0,0)=n, send command 2, then re-read (9,16,n,0). | `control_panel.py:2265-2318` |
| Copy | No device command. The UI does recall source then store to target. | UNCERTAIN, no explicit op found |
| Delete | No single-slot delete. Command 27 clears all user presets and command 28 clears the read-only ones. | `child_unit.py:3371-3395` |
| Read-only (locked) presets | High byte of STARTUP_PRESET (13,43) = count N. Slots 1..N cannot be stored by Admin or lower. | `control_panel.py:2268-2281` |
| Startup preset | Low byte of (13,43) = slot. 252 means "last setting". | `child_unit.py:3730-3750` |
| Other preset commands | 24 save-last, 25 load-last, 26 load-empty, 33 store-factory-defaults | `protocol.py:42-62` |

**Command mechanism.**
- Write `(11,26,0,cmd)=1`, wait until it is acknowledged, then write 0.
- The client sleeps about 0.5 s before and 0.2–0.3 s around the write (`child_unit.py:6281-6297`).
- Some commands carry an argument in `channel`. For example, command 30 (load speaker from library) uses channel = output.

Other commands:

| Command | Meaning |
|---|---|
| 4 / 5 | Standby enter / exit |
| 6 | Locate (identify) |
| 14 | Activate network settings |
| 19 | Write global |
| 20 | Login |
| 23 | Prepare firmware update (SKIP) |
| 31 | Reset log |
| 32 | Start test (SKIP) |

### 4.2 Device name, standby and power

- Unit name is (13,16,0,0), 16 bytes space-padded, default "No Name" (`A:285`).
- Standby is command 4 to enter and 5 to exit. Its state is status bit 4 (`control_panel.py:1807-1840`).
- Auto-standby delay is (13,34,0,0), u32 in ms with scale 60000. It ranges 0–30 min and defaults to 15 min (`A:376`).

### 4.3 Network

- IP is (13,87,0,0) and the subnet mask is (13,40,0,0), each a big-endian u32 of the dotted quad (`network_settings.py:195-215`).
- DHCP means both are 0 (`network_settings.py:129`).
- No gateway, DNS or MAC member exists. The MAC comes from the UDP announce.
- **Apply sequence:**
  1. Write IP and mask (and optionally the Telnet bit 32768 in the status flags).
  2. Send command 14.
  3. Wait 1 s, then write 0 (`child_unit.py:3775-3805`).

### 4.4 Users, passwords and access

**Levels.** See section 1.3. The device holds the authoritative level.
- The client writes the typed password to `(13,29,0,0)` (8 bytes), and the unit updates `CURRENT_USER (13,38)` (`child_unit.py:4826+`, `control_panel.py:1844-1911`).
- Demo mode is a local fake for virtual "DEMO" units. Its demo passwords are in `main.cfg` (`demo_password`, `demo_admin_password`, `demo_developer_password`). They never touch a real unit.

**Rights mask.**
- Effective rights = `(13,31,0,user)` AND (`(9,31,0,user)` OR `0xFFFFFFFC`) (`child_unit.py:692-760`).
- Bits (`protocol.py:61-84`):

  | Bit | Right |
  |---|---|
  | 1 | Input channels |
  | 2 | Output channels |
  | 4 | Load preset |
  | 8 | Save preset |
  | 16 | Front panel |
  | 16384 | Display lock |
  | 32768 | Language |
  | 65536 | User rights |
  | 131072 | Locked rights |
  | 262144 | Unit name |
  | 524288 | Auto lock |
  | 1048576 | Unit configuration |
  | 2097152 | Load empty preset |
  | 4194304 | Admin rights |
  | 8388608 | Developer rights |
  | 16777216 | Firmware upgrade |
  | 33554432 | Show full skin |
  | 67108864 | Master volume |
  | 134217728 | Tone control |

- Per-level passwords and rights are set through the "unit access" and "unit pw" menus (section 5). They are written to `SET_PASSWORD` and `USER_ACCESS_RIGHTS` under struct 9/13 (`d_protocol.py:2649-2651`).

**What each level sees** (skin diffs):

| Level | Views and capabilities |
|---|---|
| Locked (`_l`) | Main panel only: input gain, mutes, meters, preset recall, names, input select, temperature. Links are read-only indicators. |
| User (`_u`) | Identical config to `_l`. The difference is the rights mask, for example load and save presets. |
| Admin (`_a`) | Main, input, output (mixer) and dynamics panels, plus speaker select and alignment delay. Output limiter up to +14.25 dB. |
| Developer/Factory/AllDSP (`_d`) | Adds XV (crossover) panel, output PEQ/HPF/LPF/polarity/speaker delay, dynamics band enables, long preset name and FIR config. Output limiter up to +12.6 dB. Only this level may store read-only presets and speaker-library-prefixed preset names (`control_panel.py:2063-2080`). |

**Where "Develo_p" appears.**
- The string does not occur in the decompiled sources, `english.cfg` or the skins.
- It occurs only inside the factory `.ffi` global slot, in a cleartext user/password table at global-slot offsets ~0x4F7 and 0x780–0x7B2, next to "Ad_min". These are the factory login records. Restoring an `.ffi` writes them back to the unit.
- `scripts/parse_ffi.py` masks them unless `--show-secrets` is used. Treat the `.ffi` as sensitive.
- `child_unit.py` `OnEnterPassword` (~4826) also contains obfuscated built-in master-password bypass strings. They are not reproduced here.

### 4.5 Amp readings and temperature

| Reading | Key / opcode | Decode | Used by SBD44 UI? |
|---|---|---|---|
| Temperature | (13,1006,0,0). Filled by ADC opcode 18, never requested. | `value & 255` = °C. Gauge yellow at 60, red at 75 (`svg_panel.py:3114-3120`, `d_protocol.py:4049-4060`). | Yes, the only amp reading in the skin. Default 25. |
| AMP_READINGS | (13,37) u32 | byte0 = temperature °C. byte3/2/1 → impedance of out 128/129/130 as raw/10 Ω (">20" above 20) (`d_protocol.py:4362-4392`, `child_unit.py:4566-4630`). | Not referenced by SBD44 skins (UNCERTAIN whether the firmware fills it) |
| AMP_READINGS_2 | (13,39) u32 | byte0 = temperature of channel 2, bytes 1–3 = extra readings | Not referenced |
| Voltage / current / power / impedance | opcode 12, byte pairs from ch 128 | `V = 10^((b/4−3.75)/20)`, `I = 10^((b/4−13.75)/20)` (I < 0.3 → 0), `Z = V/I` smoothed, `P = 20·log10(V·I)` (`d_protocol.py:3930-4000`) | Not used (no `show_impedance` in skin) |

### 4.6 Hardware status flags (13,35) u32

Source: `protocol.py:16-47`.

| Bit | Meaning | Bit | Meaning |
|---|---|---|---|
| 1 | Init running | 1024 | AES/analog backup active |
| 2 | Memory test failed | 2048 | Prepared for firmware update |
| 4 | Standby | 4096/8192/16384 | Tone bass/mid/treble |
| 8 | Codec failed | 32768 | Telnet enabled |
| 16 | DSP not synced | 524288 | Front-panel keys locked |
| 32 | Protect | 1048576/2097152/4194304 | AVB enabled/bound/locked |
| 64 | Display dim | | |
| 128 | Display off | | |
| 256 | User config | | |
| 512 | Preset changed (unsaved) | | |

- The display on/off/dim and AES-backup menus write bits 64, 128 and 1024 (`child_unit.py:2693-2720`).
- UNCERTAIN: the read-only mask `0xFFFFFFBF` applies only to the client's write verification.

### 4.7 Meters

- **VU.** Opcode 1 (inputs from ch 0) and opcode 2 (outputs from ch 128) carry signed bytes in dB.
  - Skin range is −48 … +12. LED colours are yellow above 0 and red at 10 and above (`vu_in_red=10`).
  - Peak hold is clamped at +24 (`d_protocol.py:3861-3929,4219`).
  - No dBFS/dBu offset is defined for SBD44. UNCERTAIN: the reference level, so calibrate against hardware.
- **Gain reduction.** Opcodes 7 and 8 carry signed bytes in dB, positive meaning reduction. Skin scale is 0 … 48 (`_a`) or −1 … 34 (`_d`).
- The dynamics panel meter is (−1,11,ch), range −48 … +24 (`A:1184`).
- **Activity log** (opcode 15) uses 8-byte records:
  - byte0 is a time code.
  - Temperature nibble: `n·5+25` °C.
  - Level nibble: `n·6−64` dB.
  - Gain-reduction nibble.
  - The 32-bit status word is in LE (`d_protocol.py:4102-4210`).

### 4.8 Front panel (D4), low priority

- `DPD4.cfg` defines:
  - 16 LEDs: User 1..5, Mute In 1..4, Mute Out 1..4.
  - Keys: Menu 32, Exit 33, Rotary 35, presets 37–39, Mute In 40–43, Mute Out 44–47.
  - VU bar groups: In 1&2, In 3&4, Out 1&2, Out 3&4.
- `DPD4.csv` has 55 UI-control records of 8 bytes, key `(32,64,0,slot)`. `v0` is the item type: 32–47 key action, 184 LED, 187/188 VU LED, 88 rotary, 189 display config.
- The "configure primary display" action clears old records and then writes the CSV rows (`user_config_display.py:205-263`).

---

## 5. ALLControl UI feature inventory for this device

Codes: **M** = MUST, **S** = SHOULD, **X** = SKIP.

### 5.1 Screens and actions

| Id | Feature | What it does | Flag |
|---|---|---|---|
| U1 | Network/device list | Discovers units by UDP, lists them, and opens a unit (`network_customized.py`, `network_graphical.py`) | M |
| U2 | Password panel | `pw_panel`, writes (13,29) | M |
| U3 | Main panel | 4 in / 4 out gain, mute, VU, links, preset recall and store, unit and channel names, input select, temperature, alignment delay | M |
| U4 | Input panel (per channel) | PEQ, HPF/LPF, gain, limiter, attack/release, delay, plus the EQ graph | M |
| U5 | Output panel | Mixer row for the selected output, mute, delay (Admin). Full output EQ/xover/limiter in Developer. | M |
| U6 | XV (crossover) panel | Output HPF/LPF with shapes, delay, gain, polarity, links, plus the crossover graph (Developer) | M |
| U7 | Dynamics panel | 4-band compressor (filter, freq, Q, threshold, ratio, attack, release) with level and GR meters | M |
| U8 | EQ/crossover graph | Drag points, see summed response (section 6) | M |
| U9 | Preset recall/store/rename | See 4.1 | M |
| U10 | Startup preset dialog | (13,43) low byte (menu 215) | M |
| U11 | Read-only preset count | (13,43) high byte (menu 216) | S |
| U12 | Clear user / read-only presets | Commands 27/28 (menus 1920/1921) | S |
| U13 | Backup/restore all presets | Writes or reads a folder with one `.preset` file per slot (section 7.4) | M |
| U13b | Save/open working preset file | `.preset`, `.EQpreset` (PEQ only), `.UIpreset`, plus text/CSV export (section 7.4) | M |
| U14 | Copy/paste channel | Copies every struct 0–16 key of one channel to another, skipping global, preset, command, link, protect and UI keys (`child_unit.py:2997-3024`) | M |
| U15 | Link channels | Pairs A+B, C+D, Out1+2, Out3+4. Linking asks for confirmation, copies master to slave, and mirrors later edits. It skips link, name, global, preset, mixer, command and UI structs, and HPF/LPF gain and Q. Mute is mirrored only if `link_mute` is set (`control_panel.py:2155-2196`, `child_unit.py:10009`). | M |
| U16 | Bridge mode | Bridges Out1+2 and Out3+4 via (9,36) bits | S |
| U17 | Standby on/off, auto-standby time | Commands 4/5, (13,34) | M |
| U18 | Locate | Command 6 | S |
| U19 | Unit and channel naming | (13,16), (14,16) | M |
| U20 | Network settings | IP, mask, DHCP, Telnet, then command 14 (menu 214) | M |
| U21 | Access management | Per-level passwords and rights masks, lock, logout (menus 201–213, 450/451) | S |
| U22 | Display on/off/dim | Status bits 64/128 | S |
| U23 | AES/analog backup on/off | Status bit 1024 | S |
| U24 | Front-panel key lock | Status bit 524288 | S |
| U25 | Advanced configuration (`user_config`) tabs | Audio routing, display, keys, LEDs, model, network, various (output config), VU | S |
| U26 | Advanced configuration: dc, tcs, timer | No SBD44 hardware (DC inputs, TCS panel, timer `haveTimer=False`) | X |
| U27 | Group control (Carbon Copy / Advanced groups) | Multi-unit edit, saved as `.group` INI | S |
| U28 | Project save/load | `.project` INI of groups (`network_graphical.py:3390-3435`) | S |
| U29 | Speaker library / select speaker | `select_speaker_1..4`, command 30 | S |
| U30 | FIR dialog | Load or design 144-tap FIR per output (`fir_dialog.py`, menu 219). `_d` only. | S |
| U31 | Export/print PDF | `makePDF.py`. No menu caller found for this unit (UNCERTAIN). | S |
| U32 | RTA | `rta_measurements.py` (`rta_enabled=True`). Needs a PC audio interface, not the device. | X |
| U33 | Recording | `record.py` | X |
| U34 | Activity log view/reset | Opcode 15, command 31 | S |
| U35 | Demo mode | Offline virtual units. Useful as a pattern for the dspctl simulator, not as a feature. | X |
| U36 | Firmware/interface/display update, bootloader | `d_bootloader.py`, menus 209/210/111, command 23 | X (no flashing) |
| U37 | Read flash image (`make_image`) | Raw flash read (`d_protocol.py:699-885`). Enters firmware-update mode. | X |
| U38 | Factory test | Unit name "start test"/"stop test", command 32 | X |
| U39 | Connection test | Menu 212 | X |
| U40 | Tetris easter egg | Unit name text "ssstart tetrisss" | X |
| U41 | "list USB" easter egg | Unit name text | X |

### 5.2 channelFlagMask.cfg

- This file holds per-control visibility overrides, not hardware flags.
- Section format is `[<view>|<channel>|<control>]` with `channelFlagShow = always|never|{...}` and `channelFlagMask = {ch: bits}`. Bits are ANDed with user bits read from the unit (`control_panel.py:822-880`, `svg_panel.py:78-103`).
- `_a` forces visible `cs_out1..4`, main mutes, meters, names, and the `out_panel` mixer, mute and delay.
- `_d` has every override commented out, so stock access rules apply.
- `_u` and `_l` keep only the VU overrides.
- A per-user copy in the config directory overrides the skin copy.

### 5.3 main.cfg flags relevant to this build

| Flag | Value | Effect |
|---|---|---|
| `gain_always_allowed` | True | Gain is editable regardless of channel rights |
| `alwaysgrantaccesstooutpanel` | False | Output panel follows `arOutChannel`, except that `_a` is exempt |
| `allow_user_load_open`, `allow_admin_load_open` | True | File open/save is allowed for User and Admin |
| `enable_backup_presets`, `enable_restore_presets` | True | Preset backup/restore menus are shown |
| `haveadvancedconfiguration`, `havehardwareuserinterface` | True | `user_config` dialogs are shown |
| `enablecontextmenu` | False | The per-control customize menu is hidden |
| `rta_enabled`, `showconnectiontest`, `showinterfaceupdate`, `always_enable_update` | True | Out of scope |

---

## 6. EQ and crossover graph math (client)

The client does not run biquads. It evaluates closed-form or empirical magnitude curves and sums them in dB, with no phase (`diagram.py:1930-2084`).

**Grid.** Log-spaced from 10 Hz to 20 kHz, one point per pixel (`diagram.py:1054-1070`). The sample rate is not involved. `Fs=48828` is used only for the FIR overlay.

**Total curve.** `total(f) = HPF(f) + LPF(f) + Σ enabled PEQ(f) + FIR(f)` in dB. Output gain, delay and polarity are not drawn.

**Crossover magnitude** (`diagram.py:3208-3226`):
- The x term is `x = f0/f` for HPF and `f/f0` for LPF. Then `dB = −8.7·q'·ln(1 + x^(n/q'))`, with `q' = 1/(4·q²)`.
- The order is `n = (code & 15) + 1`.
- The `q` value depends on the family:
  - Butterworth: q = 0.7071, which gives `−10·log10(1+x^(2n))`, an exact Butterworth with −3 dB at fc.
  - Linkwitz-Riley: q = 0.5, which gives `−20·log10(1+x^n)`, an exact LR with −6 dB at fc.
  - Bessel: q = `0.769·0.866^n`. This is an ad-hoc approximation, not a true Bessel response.
- Disabled filters draw 0 dB. The plot floor is −50 dB.

**PEQ shapes** (`diagram.py:3078-3205`). These are empirical fits, not RBJ:
- **Bell:** let `r = (f0/f)^(2.7·Q^0.75)`. Then `dB = g·11.03·log10(1+r)·log10(1+1/r)`, which equals g at f0. The curve is forced to 0 beyond `f/f0 > 35/Q` (or below `Q/35`) when Q > 0.7.
- **Notch:** a similar product form with exponent 50·Q, about −100 dB deep, within ±0.25/Q.
- **Band-pass:** the bell form with Q/2, offset so the peak is 0 dB and the floor is −50 dB.
- **Shelves:** let `r = (f/f0)^(Q/3.33)` (inverted for the high shelf). Then `dB = 1.62·g·ln(1+1/(1+r))^1.31`. Extra overshoot bumps are added when Q > 12.
- **PEQ HP/LP:** the crossover formula with n = 2 and `q' = 1/(Qs/5)²`, plus a resonance bump when Qs > 7.1.
- **All-pass:** 0 dB.

**Q definition.**
- The client's Q ↔ bandwidth conversion is the standard RBJ octave relation: `BW = 2/ln2 · asinh(1/(2Q))` (`control_panel.py:1519-1526`).
- There is no √2 factor, no gain-dependent Q and no `bw=1/Q` anywhere.
- The client's own bell drawing is wider than RBJ by a factor that varies with Q. Measured at the half-gain points against an analog RBJ peak: Q 1 looks like RBJ 0.55, Q 2 like 0.99, Q 5 like 2.0.
- That does not produce a constant 1.4×. The user's measured ~1.4× (≈√2) must come from the firmware's coefficient design, which the client does not contain.
- A candidate to test with a measurement sweep: the firmware defines bell Q on the −3 dB points of the boost, or uses `Q_rbj = Q·√2`. UNCERTAIN.

**Shelf Q.** This is a slope parameter. The stored value 3..25 is shown as `30/Q` dB/oct.

**Recommendation for dspctl.** Draw HPF/LPF with exact Butterworth/LR formulas. Draw PEQ with real RBJ biquads using a calibrated Q mapping (start with ×√2) fitted to device measurements. Do not copy the vendor's empirical fits, because they do not match the device either.

---

## 7. File formats

### 7.1 `.ffi` factory settings

- **Container.** A raw flash image of 282624 bytes (0x45000), with no header, compression, pickle or INI.
  - It is byte-identical to `dfi/1_10_51_0.dfu`.
  - The loader also accepts a zip containing the image plus `info.lst`, an obfuscated `"<type>_<model>"` tag (`countDSPs.py:8-30`, `definitions.py:78-96`). Images read back from a unit are wrapped this way (`d_protocol.py:859-866`).
- **Layout:**

  | Range | Content |
  |---|---|
  | 0x00000–0x1C4FF | Firmware code |
  | up to 0x2FFFF | 0xFF |
  | 0x30000 | Start of the flash disk (`cleanImage.py:178`) |

  - Slots are 0x3000 bytes (3 × 4 KiB sectors). Slot byte 0 is the slot id:
    - 1..N: presets (here 1..5 at 0x30000, 0x33000, 0x36000, 0x39000, 0x3C000)
    - 0xFB: global (0x3F000)
    - 0xFC: last setting (0x42000)
- **Checksum.**
  - Strip trailing 0xFF from the slot. The final 4 bytes are a little-endian u32.
  - It is computed as a seeded byte-XOR over three length-dependent ranges (`cleanImage.py:18-48`). The global slot has no checksum.
  - The port in `parse_ffi.py` validates all 6 checksummed slots.
  - Edited slots must be re-checksummed.
- **Encoding.** The firmware's native 32-bit little-endian structs. This differs from the big-endian wire encoding. There is no host-side offset map, so the map below was derived from data.

### 7.2 Preset slot map (11320-byte payload; offsets relative to the slot)

| Offset | Content | Confidence |
|---|---|---|
| 0, 1 | Slot id, preset number | sure |
| 67..82 | Preset name, 16 bytes, space padded | sure (`cleanImage.py:159-163`) |
| 380..571 | Mixer, 16 × 12-byte `[marker −17][on][gain×100]`, row = output, col = input | high |
| 656..5263 | FIR, 8 × 144 × i32 Q31 (factory: unit impulse) | high |
| 5364 + 716·k | Channel record k (in 0..3, out 0..3). Entries of 24 bytes `[marker −32][freq][Q×10][gain×100][type][flag]`. Entry 0 is LPF, entry 1 is HPF, entries 2..20 are PEQ num 0..18. | high for freq, Q and gain. Firmware-internal type codes (9 filter-off, 11 bell, 19 dynamics band) are UNCERTAIN. |
| +544..703 in record | 5 dynamics entries `[−255][threshold×100][4 params]` (num 0..4) | medium |
| +704 in record | Limiter `[−19][threshold×100][release?]` | medium |
| 11092..11315 | 8 channel names, 28-byte records with a 16-byte name | sure |
| 148..190, 572..603, 5264..5363 | Unknown header and per-channel words. Gain, mute, polarity and delay were not yet located. | UNCERTAIN |

### 7.3 What was decoded from the D4 factory file

Decoded:
- **Presets.** "Factory Default" plus "Preset 2"…"Preset 5", all checksums OK.
- **Mixer.** Identity routing (diagonal 0 dB, others −48).
- **Filters.** All HPF 19 Hz / LPF 20002 Hz with type "off". PEQ at 0 dB, Q 1.0, frequencies 20/40/…/10240/67/200/600/1800/5400. The dynamics bands are at 1 kHz.
- **Output limiters in Factory Default.** About 12.6 dB in the limiter record and about 18.6 dB in the compressor-num-0 record. Inputs are 24 dB (off). Presets 2..5 have 24 dB everywhere. Apart from name and id, that is the only difference between the presets.
- **Channel names.** In 1..4 and Out 1..4.
- **Global slot strings.** Model "SBD44", firmware name "SBD44 D4 20250313.51023", the factory user table (masked), IEEE 1722.1/Milan descriptor strings, and 74 UI-control records that match `DPD4.csv` rows.

Differences from the D2 image:
- 235 bytes differ in total.
- The global slot differs (UI records and an entity-id-like field).
- The limiter trailer differs by 0.01 dB.
- The factory presets are otherwise identical.

Not decoded:
- The meaning of the marker words.
- Attack, release, ratio and hold positions.
- Gain, mute, polarity and delay fields.
- The order of the global UI table.

How to close these: change one parameter on the unit, read the image back, and run `parse_ffi.py --diff`. Reading back requires the firmware-update image path, which is SKIP. The safer route is to infer from wire GETs. UNCERTAIN.

**Simulator use.** Use the decoded fields to seed the simulator's preset 1..5 and channel names. Use the skin defaults for anything still opaque.

### 7.4 Preset files: `.preset`, `.EQpreset`, `.UIpreset` and backup folders

The device stores presets internally. The client can also save the current working state of one unit to a file, using menu Save 103 and Open 101 (`child_unit.py:2864-2867,4704-4750`).

**Selecting what to save** (`get_vars_to_store`, `child_unit.py:7361-7420`).
- The client walks every skin section of the active config.
- It skips commands, meters (struct < 0), struct 255, GLOBAL (13) and PRESET_GLOBAL (9), with some exceptions such as the current user's rights.
- It saves the client's cached value for each key.
- `EQpreset` keeps only struct 5 (PEQ). `UIpreset` keeps only struct 32.
- One internal key, `(255, 29, 0, 1)`, carries the "save preset restriction" (`child_unit.py:7860-7864`).
- The file extension comes from `main.cfg` `preset_extension`, default `preset` (`child_unit.py:606-608`).

**Encoding** (`save_vars_to_file`, `child_unit.py:7857-7905`). The file is built in five steps:
1. A Python dict mapping `Key(struct_id, member_id, channel, num)` to a value. `Key` is a `collections.namedtuple` from module `data_model` (`data_model.py:7`). Values are display-scaled numbers or strings.
2. That dict is serialized as a Python 2 `cPickle`, protocol 0, which is ASCII.
3. The pickle is base64-encoded.
4. If a preset key exists (`keyfile.py`), the result is obfuscated with a repeating-key byte add followed by url-safe base64 (`definitions.py:78-96`).
5. The result is written as the only member of a zip archive, with the same file name, and the zip is the `.preset` file.

**Loading** (`load_vars_from_file`, `child_unit.py:8019-8100`).
- The member's extension must match the outer file's extension.
- The loader tries the preset key, then the backup key, then a default key (`child_unit.py:13`). The key values are not reproduced here. They are in `keyfile.py` and `child_unit.py:13`.
- If none of the keys decodes the data, the loader falls back to plain base64. Very old files are a bare pickle with no zip.
- With `presets_backward_compatible`, the client writes a bare pickle.

**Text and CSV export.** The same dialog can also export `Input;;;n` / `Output;n` sections as text or CSV (`child_unit.py:7800-7850`). This export is read-only documentation and cannot be imported.

**Backup all presets** (menu 104, `store_library`, `child_unit.py:9401-9600`).
- Creates the folder `<chosen dir>/<MAC with _>/Backup_<timestamp>/`.
- Recalls every non-empty slot from 1 to 100 in turn and saves each one as its own `.preset` file named after the preset.
- Also saves `Default.preset`.
- Restore (menu 102, `load_library`) reverses this. It loads each file and stores it to its slot.
- UNCERTAIN: the exact mapping from file name to slot number is not traced.

**What dspctl needs to import and export these files.**
- A protocol-0 pickle reader and writer limited to dicts, tuples, ints, floats, strings and the `data_model.Key` namedtuple. Never run a general unpickler on these files.
- The key-add codec.
- The zip wrapper.
- The obfuscation keys must be supplied by the user from their own installation. dspctl should not embed them.
- Values are display units, for example dB and Hz rather than raw ×100. Apply the scales from section 1.5 when writing to the device.

### 7.5 Other host-side files ALLControl writes

| File | Format | Source |
|---|---|---|
| `*.group` | ConfigParser INI: name, description, members, linked key tuples | `configure_group.py:341-472` |
| `*.project`, `grouping.cfg` | Same INI, holding multiple groups | `network_graphical.py:3390-3435` |
| `asys.cfg` | INI of paths (lib, preset, music, skin), stored as double base64 | `one_unit.py:3094-3107,3505-3514` |
| `unitConfig.cfg` | INI | `one_unit.py:3520` |
| `.dfl` log | base64 text | `one_unit.py:2148-2165` |
| FIR export | Text, one tap per line | `fir_dialog.py` |
| `*_channelFlagMask.cfg` | INI (section 5.2) | `control_panel.py:831-835` |

Helper script: `RE/scripts/parse_ffi.py`. It verifies checksums, prints presets, supports `--diff <other.ffi>`, and masks credentials unless `--show-secrets` is given. Run it with:

```
nix shell nixpkgs#python3 -c python3 -I RE/scripts/parse_ffi.py <file.ffi>
```

---

## 8. Open items for hardware verification

| Id | Item |
|---|---|
| Q1 | Which output limiter record (≈12.6 dB vs ≈18.6 dB) is the peak limiter, and whether the firmware clamps writes above +12.6 dB |
| Q2 | Firmware bell Q definition (the ~1.4× observation), by a measurement sweep |
| Q3 | Whether Admin can edit output EQ through `in_panel` |
| Q4 | Whether input PEQ bands 10..14 accept writes |
| Q5 | Dynamics band filter-type labels vs codes |
| Q6 | VU reference level (dBFS vs dBu) |
| Q7 | Whether AMP_READINGS (13,37/39) or opcode 12 are sent by this unit |
| Q8 | How backup file names map to preset slots in `load_library` |

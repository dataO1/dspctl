# ALLDSP MK2 Ethernet control protocol

Clean-room specification for the control protocol spoken between ALLDSP "ALLControl" v4.0.1 and ALLDSP MK2 DSP modules over Ethernet. Target device: Sinbosen D4-3500, ALLDSP module "SBD44 MK2 + D4", skin/OEM id `1_10_51`, model firmware `0` (`main.cfg`: `1_10_51_0 = SBD44 MK2 + D4`).

Sources:

- Decompiled ALLControl Python 2.6 (`/home/data01/Projects/dspctl-re/decompiled/*.py`). Citations are `file.py:line`.
- Device skin `allcontrol/skins/1_10_51_0_{d,a,u,l}/default.cfg`. Cited as `skin_d`, `skin_a`.
- Capture-derived replies and frames from the community AD42 project (`zerodsp/research/reports/admark_20260919_130720.report.txt`). The AD42 announces skin `1.10.51`, the same module family. Every golden vector in section 8 reproduces byte-exact from this spec.

Conventions:

- All multi-byte integers are big-endian unless stated.
- Byte offsets are zero-based.
- "Key" means the 4-tuple `(struct_id, member_id, channel, num)`, each one byte on the wire.
- **UNCERTAIN** marks a rule the code implies but does not prove, with the reason.
- Python list comprehensions in the decompiled source are mangled. `[_[1] for i in (a,b)]` means `[chr(i) for i in (a,b)]`.

## 1. Discovery

Three mechanisms find units. A client needs only one of them (1.1 or 1.2).

### 1.1 UDP announcement (passive)

ALLControl binds UDP `0.0.0.0:50674` and `0.0.0.0:50774` with `SO_REUSEADDR` and parses every datagram the same way (`d_ethernet.py:382-477`). The AD42 was captured broadcasting about once per second to `255.255.255.255:50774` from a low ephemeral source port. Datagrams from a foreign subnet trigger a re-read of local interfaces but are still parsed (`d_ethernet.py:410-421`).

Announcement: exactly 42 bytes (`d_ethernet.py:628-677`, `d_usb.py:425-470`).

| Offset | Size | Field | Notes |
|---:|---:|:--|:--|
| 0-2 | 3 | `"DDB"` | Magic. Reject otherwise. |
| 3 | 1 | unused | `0x33` observed. |
| 4 | 1 | UnitType2 | `0x30` observed. Not used for anything else. |
| 5-21 | 17 | MAC | ASCII `aa:bb:cc:dd:ee:ff`. This string is the unit identity everywhere. The vendor also reads byte 5 as "UnitType1"; that is an overlap bug, ignore it. |
| 22-24 | 3 | HW version | Displayed as `b22.b23.b24`. |
| 25-27 | 3 | Interface (PIC/NIC) version | `b25.b26.b27`. Gates bootloader block size only. |
| 28-30 | 3 | Serial | 24-bit big-endian. |
| 31-32 | 2 | Production year/month | USB parser only: year = 2000+b31, month = b32 (`d_usb.py:463-466`). |
| 33-35 | 3 | Skin id | `skin = "b33_b34_b35"`, e.g. `1_10_51`. Selects the skin directory together with MODEL_FIRMWARE (section 7). |
| 36-38 | 3 | Original SW id | `b36.b37.b38`. Byte 37 is also stored as "DSPState" (`d_ethernet.py:676`); value 1 = "PASS" and 67 = not blank in bootloader mode (`d_protocol.py:1166-1176`). USB uses byte 36 as production day. |
| 39 | 1 | PC_PacketID | Stored, not used. |
| 40 | 1 | HW_PacketID | Used as the HW_id of the very first TCP request (section 2.4). |
| 41 | 1 | `'Q'` (0x51) | Terminator. Reject otherwise. |

MK2 marker: if bytes 36-41 equal ASCII `"67890Q"` the unit is flagged MK2 (`d_ethernet.py:636`). The bytes look like an untouched `...67890Q` template tail, so an MK2 unit leaves 36-40 at their template values. The flag only selects the framing of the first request; it is corrected from the first reply (section 2.3).

Observed AD42 announcement (not MK2-flagged, yet it answers with MK2 `DDW` replies):

```text
44 44 42 33 30  "b8:96:74:02:d0:7d"  30 30 30  00 00 01  38 39 30  31 32  01 0a 33  01 0a 33  39  30  51
DDB  b3 b4      MAC 5..21            HW 48.48.48 PIC 0.0.1 serial    b31-32 skin 1_10_51 sw 1.10.51 PC HW 'Q'
```

### 1.2 TCP probe (active)

ALLControl sweeps every host `x.y.z.0..255` of each local IPv4 /24 (skipping 169.254/16 when another interface exists) and every previously known IP, connecting to TCP 50675 with a 50-400 ms connect timeout (`d_ethernet.py:168-246`, `d_ethernet.py:315-380`, `d_ethernet.py:478-509`).

Probe frame, 9 bytes (`d_ethernet.py:176-179`):

```text
'4' 'D' 'P' 'P'  FD 00 FF 00  CS        -> 34 44 50 50 fd 00 ff 00 d8
```

`CS` = XOR of the 8 preceding bytes, seeded with `0xAA` (same checksum as section 3.1).

Expected reply: one 42-byte `DDB` announcement, identical in layout to 1.1. If the first `recv` does not start with `DDB`, the vendor reads once more (`d_ethernet.py:193-199`). Close the connection after the reply.

**Do not copy the vendor's failure handling.** On a probe timeout it fires the loader-reset sequence; on an unparsable reply it sends firmware-copy commands 20 times. Both are listed in 1.3.

### 1.3 NEVER SEND

The vendor sends each of the following in the listed situation. A FOSS client and the simulator's test harness must never emit them. A simulator should log and drop them.

| Bytes / command | Transport | When the vendor sends it | Effect (inferred from names and flow) |
|:--|:--|:--|:--|
| `00 07 00 00` + 512 x `'0'` | TCP 50675 | `sendResetLoader`, step 1: probe got no reply within 1 s (`d_ethernet.py:66-90`, `d_ethernet.py:184-187`). Also MK2 "abort/last block" in firmware upload (`d_protocol.py:1605-1612`, `d_protocol.py:1644-1648`). | Bootloader TFTP-style final/abort block. |
| `00 'Q'` + 512 x `'0'` | TCP 50675 | `sendResetLoader` step 2 (`d_ethernet.py:92-111`). | Flash-image read of last block. |
| `"DDReset_Interface"` | TCP 50675 | `sendResetLoader` step 3; interface (NIC/PIC) update, repeated 10x every 3 s for up to 25 s (`d_protocol.py:988-1018`). | Resets the network interface into its bootloader. |
| `"DDUPLOADFIRMWARE"` | TCP 50675 | `sendResetLoader` step 4; start of main firmware update (`d_protocol.py:1198-1210`); auto-sent 30x on connect in emergency recovery mode (`d_protocol.py:2210-2224`). Unit answers `00 01 'B' 'L'`. | Enters firmware update mode. |
| `"DCRESARTFIRMWARE"` (sic) | TCP 50675 | `sendResetLoader` step 5; end of flash-image read and firmware upload (`d_protocol.py:851-856`, `d_protocol.py:1794-1797`). | Restarts firmware. |
| `"DDCOPY__FIRMWARE"` then `"DQ"`, 20x at 100 ms | TCP 50675 | Probe answered with something that is not an announcement (`d_ethernet.py:217-236`); start of "make flash image" (`d_protocol.py:701-708`). | Starts flash-image readout. |
| `00 'R' bh bl`, `00 'Q' bh bl` | TCP 50675 | Flash-image readout block requests (`d_protocol.py:723-730`). | Reads flash. |
| `00 02 <name> 00 "netascii" 00`, name in `dddd.dfi`, `jmam_gud` (full erase), `dfdg_dfv` (partial erase) | TCP 50675, UDP 30684 broadcast | Firmware upload; also auto-sent 30x on connect in emergency recovery mode (`d_protocol.py:2226-2240`, `d_protocol.py:1403-1414`, `d_bootloader.py:158`). | **Erases flash.** |
| `00 03 bh bl` + data | TCP 50675, UDP 30684 | Firmware data blocks (`d_protocol.py:1650-1651`, `d_bootloader.py:226-229`). | Writes flash. |
| `00 02 "hgzd.dam" 00 "netascii" 00`, every 100 ms | UDP broadcast :57383 | `d_keepalive.py:18-36`. The class is imported but never instantiated in v4.0.1 (`server.py:140-151`). | Bootloader keep-alive / hold. |
| Answering `00 01 'B' 'L' s1 s2 s3` on UDP :30684 | UDP 30684 | ALLControl listens there; when a unit in bootloader announces itself and `enable_bootloader` is set, it broadcasts the erase WRQ and uploads firmware (`d_bootloader.py:44-140`). A FOSS client must not bind this port. | Erase + reflash. |
| `"DCDISPLAY_FILENAME"`, `"DCDISPLAY_FILEDATA"`, `"DCDISPLAY_FILELAST"`, `"DCDISPLAY_FINISHED"` | TCP 50675 | Front-panel display file upload (`d_protocol.py:333-507`). | Writes display flash. |
| SET `(11,26,0,23)` cmdPrepareForFirmwareUpdate; SET HW status flag bit 11 `confPrepareForFirmwareUpdate` | protocol | Firmware update flow. | Prepares unit for update. |
| SET `(11,26,0,17)` cmdChangeUnitType; SET `(13,48,0,0)` MODEL_NUMBER | protocol | "Change Model Number" dialog; the GUI warns the choice "can NOT be undone" (`child_unit.py:3440-3500`). | Irreversible model change. |
| SET `(11,26,0,27)` cmdClearUserPresets, `(11,26,0,28)` cmdClearFactoryPresets, `(11,26,0,33)` cmdStoreFactoryDefaults, `(11,26,0,31)` cmdResetLog | protocol | Developer/factory menus. | Destructive flash writes. |
| Any opcode 10 (FACTORY) item | protocol | Backup restore after a firmware update and model-number change (`child_unit.py:2281`, `child_unit.py:3452`, `server.py:800`). | Writes with factory privilege. |

`"DDRESETCONNECTIO"` (16 ASCII bytes, no checksum) is sent by the vendor on every orderly disconnect and after 13 s without replies (`d_protocol.py:2400`, `d_protocol.py:2487`, `d_protocol.py:2500`). It looks benign (session reset) and a client may send it before closing. **UNCERTAIN**: its device-side effect is not visible in the client.

Flash-wear note: preset store (cmd 2), SET of IP/subnet + cmd 14, password/PIN/access-rights SETs, and unit/preset name SETs most likely write flash. Never put them in a loop. The vendor retries an unconfirmed SET every 0.5 s up to 50 times (section 2.6); a FOSS client should not retry commands that way.

## 2. TCP session

### 2.1 Connect

- One TCP connection per unit to port **50675** (`d_protocol.py:2167-2181`). Connect timeout 3 s, then 100 ms receive timeout.
- No handshake, login or identification frame. The first frame is an ordinary request (section 3). Units are identified by the MAC from discovery.
- No TCP keep-alive option is set (`setkeepalives` is defined but unused, `d_protocol.py:4874`). The poll loop is the keep-alive.

### 2.2 Poll loop

The client is strictly request/response. Exactly one request is outstanding at a time and every request is answered by exactly one `DDW` reply (community capture: 30,905 of 30,917 polls answered, replies in request order).

Per iteration (`d_protocol.py:2310-2470`):

1. Build a request from pending SETs and GETs (section 3.3). With nothing to send it is the 9-byte empty request, which is the poll.
2. Send it. Remember `send_ts`.
3. Read. If nothing arrives within 50 ms, resend the **identical** bytes (same `my_id`) and keep waiting (`d_protocol.py:2412-2429`).
4. If 1 s passes without a reply: close the socket, reconnect, resend. After about 13 consecutive such seconds the vendor sends `DDRESETCONNECTIO`, closes, and marks the unit disconnected (`d_protocol.py:2371-2410`). **UNCERTAIN**: the decompiled try/except/else nesting here is damaged; the 1 s / 13-retry numbers are certain, the exact branch order is not.
5. On a valid `DDW` reply: process its fragments, increment `my_id`, sleep, repeat.

Pacing after each reply (`d_protocol.py:2321-2345`): 30 ms during the initial sync, 0 ms while SETs/GETs are pending, 50 ms when idle (`MIN_DELAY`, `SYNC_DELAY`, `MAX_DELAY`, `d_protocol.py:64-71`). When idle and the GUI has no meter view open, empty polls are additionally throttled to one per `clamp(n_units/50, 0.1 s, 1 s)`. The capture shows about 16 polls/s (median gap 61 ms). **UNCERTAIN**: the decompiled delay branch is mangled; the constants are certain.

Every 30 s while idle the vendor re-reads HW status flags and the mute of every mute channel (`refresh_get_list`, `d_protocol.py:3240-3272`). This is the periodic 44-byte frame the community called "`ea` message" (golden vector G3).

### 2.3 Framing variant (MK2 flag)

The flag is taken from the announcement, then overwritten by every reply: a `DDW` reply sets MK2 (`d_protocol.py:4795-4797`, `d_protocol.py:2315-2317`). The flag also persists per MAC for later connections (`d_protocol.py:2513-2520`).

- MK2: header `len_hi len_lo 'D' 'J'`, maximum request payload 768 bytes.
- Legacy: header `05 'D' 'D' 'J'`, maximum 16 bytes (`d_protocol.py:4494-4500`).

Recommendation: always use MK2 framing for this device. **UNCERTAIN**: whether a legacy-framed first request is accepted. The device-side error list (2.5) says it validates the length field, which the legacy header would fail.

### 2.4 Packet ids

Request trailer: `FD HW_id FF my_id` (`d_protocol.py:4636`).

- `my_id`: starts at 1 for each connection attempt, +1 after each accepted reply, wraps from 254 to 1. Never 0 or 255 (`d_protocol.py:2453-2456`). A resend after a timeout reuses the same `my_id`. The capture confirms 01..fe and one exact repeat.
- `HW_id`: for the first request, announcement byte 40. Afterwards the vendor uses `HW_PacketID` of the last reply, which its parser reads from reply **byte 8** (`d_protocol.py:4794`). Byte 8 is also the high byte of the reply payload length (`d_protocol.py:4918`). In practice `HW_id` is 0 after any reply shorter than 266 bytes, which is why the capture shows `fd 00 ff` almost always and `fd 01 ff` once (after a long reply). Recommendation: copy reply byte 8 like the vendor. **UNCERTAIN**: whether firmware checks this byte at all.

### 2.5 Reply matching, NACK and errors

The vendor does **not** check that reply byte 7 equals `my_id`. It accepts the first complete `DDW` frame (`d_protocol.py:2430-2463`). The capture shows byte 7 always echoes the request's `my_id`, so a FOSS client should check it and discard stale replies.

The vendor treats one `recv()` as one frame and drops anything whose length does not match bytes 8-9 (`d_protocol.py:4913-4918`). A FOSS client must do proper stream reassembly: read 10 header bytes, then `256*b8+b9` payload bytes.

Non-data frames (`d_protocol.py:4909-4980`, `d_protocol.py:4692-4762`):

| Frame | Layout | Vendor handling |
|:--|:--|:--|
| `DDN`, 10 bytes | `'D' 'D' 'N' b3 b4 code n1_hi n1_lo n2_hi n2_lo` | Ignored (frame dropped). Codes (`readableErrorcode`, `d_protocol.py:4893-4906`): 1 request shorter than 9 bytes; 2 length field != total length - 5; 3 request byte 3 != `'J'`; 4 checksum failed; 5 request longer than 1200 bytes; 7 send while busy. |
| `DDN`, `DDM`, `DDC`, 42 bytes ending `'Q'` | PC id at 39, HW id at 40 | Parsed as NACK, then ignored as "not a data packet". The 50 ms resend repeats the same frame with the same ids, which is the documented intent: "the command can be repeated, the sequence numbers should not change" (`d_protocol.py:4692-4697`). |
| `DDA` | MK1 reply format, XOR from byte 3 with `CodeTable[i%32]`, 42 bytes | Not used by MK2 units. |
| `DDB` on TCP | Announcement | Only expected as the probe reply. |

Recommended client behaviour: on NACK or `DDN`, resend the identical frame after 50 ms, at most a few times, then reconnect.

### 2.6 Write confirmation and retries

A SET is confirmed when a later RSP for the same key carries the written value (`d_protocol.py:4336-4357`). For HW status flags only the writable bits are compared (mask `~0xFF00003F`, `protocol.py:40`). While unconfirmed, the vendor resends the SET every 0.5 s, up to 50 times, then gives up and restores the old value (`d_protocol.py:3755-3776`). While a write is pending, incoming RSP values for that key are ignored (`d_protocol.py:4336-4360`).

The device echoes the stored value in an RSP fragment in the reply to the SET itself (golden vectors G1/G2). A rejected or clamped value therefore shows up immediately as a different echo.

GET retry (`d_protocol.py:3777-3815`): with 5 or fewer keys pending, each key is re-requested after 100 ms (MK2, fewer than 100 keys) or 1 s, and dropped after 148 retries. With more than 5 pending keys they are requested round-robin.

### 2.7 Multiple clients

The vendor opens one connection per unit and skips probing IPs it is already connected to (`d_ethernet.py:350-353`). **UNCERTAIN**: whether firmware accepts concurrent TCP clients. Because the vendor re-reads only HW flags and mutes every 30 s, changes made by another client are otherwise not seen. A FOSS client should assume a single session, and should re-read keys it displays if it wants to coexist.

## 3. Requests

### 3.1 Frame

```text
offset  0        1        2    3    4 .. 4+P-1        +0   +1     +2   +3     +4
        len_hi   len_lo   'D'  'J'  items XOR mask    FD   HW_id  FF   my_id  CS
```

- `P` = total length of the plaintext items. `len = 4 + P` = total frame length − 5 (`d_protocol.py:4495`, `d_protocol.py:4638`).
- Item bytes are XORed with `CodeTable[i % 32]`, `i` counted from 0 at frame byte 4 (`d_protocol.py:4626-4634`). Header and trailer are not masked.
- `CS` = `0xAA` XOR every preceding byte of the frame, header and trailer included (`d_protocol.py:4709-4728`, `d_protocol.py:4639-4642`). Equivalently, the XOR of the whole frame including CS is `0xAA`.
- Empty request (the poll): `00 04 'D' 'J' FD HW_id FF my_id CS`, 9 bytes.

`CodeTable` (34 entries, `d_protocol.py:71-72`). Requests use entries 0-31; replies use all 34.

```text
idx  0   1   2   3   4   5   6   7   8   9  10  11  12  13  14  15  16
     e9  2d  62  d7  7b  2a  63  17  b2  84  c8  96  64  32  4d  2b  36
idx 17  18  19  20  21  22  23  24  25  26  27  28  29  30  31  32  33
     5a  1f  2b  7b  ea  d3  b1  41  85  03  40  17  53  fb  01  36  22
```

### 3.2 Items

All items start with the 4-byte key after an opcode and a length byte.

GET, opcode 3, always 7 bytes (`d_protocol.py:4562`):

```text
03  07  struct  member  channel  num  'j'(0x6a)
```

SET, opcode 4, `6 + n` bytes (`d_protocol.py:4612-4614`):

```text
04  06+n  struct  member  channel  num  value[n]
```

`value` is packed with the member's format (section 5.1). The length byte counts the opcode and itself.

FACTORY, opcode 10: identical to SET with opcode 10. The vendor uses it when its factory flag is set (`d_protocol.py:4569-4571`). See 1.3.

Keys with `member_id >= 1000` or negative `struct_id` are client-side pseudo keys and are never sent (`d_protocol.py:4554-4559`, `d_protocol.py:3749`).

### 3.3 Request assembly rules (vendor)

`build_command`, `getVarsForCommand` (`d_protocol.py:4463-4643`):

- Loop while the plaintext length (starting at 4) is below `maxLen` (768). A frame can therefore exceed 768 by one item.
- While the plaintext is 50 bytes or less, or 5 or fewer GETs are pending, the next item is a due SET if one exists, else a GET. Above 50 bytes with more than 5 GETs pending, only GETs are added.
- GET substitutions (`data_model.py:13-17`, `d_protocol.py:4468-4472`, `d_protocol.py:4484-4488`): a GET for PIN (13,51), MODEL_NUMBER (13,48) or MODEL_FIRMWARE (13,49) is sent as GET ACCESS_RIGHTS (13,30,0,0). A GET for BUILD_NUMBER (13,53) or MODEL_NAME (13,50) is sent as GET SW_VERSION (13,33,0,0). A GET for AMP_READINGS (13,37) or AMP_READINGS_2 (13,39) is sent as GET CURRENT_USER (13,38,0,0). **UNCERTAIN**: the substitution implies the device returns the substituted keys as extra RSP fragments when the replacement key is read. The capture shows an unsolicited RSP for (13,37) in a poll reply, which supports it. A simulator should emit those extra RSPs.
- Follow-up reads (`data_model.py:9-12`): 0.5 s after SET CHECK_PASSWORD, GET CURRENT_USER. 0.5 s after cmdGotoStandby/cmdExitStandby, GET HW status flags.

### 3.4 FIR coefficients (may be skipped)

Skin values: `firBlockSize = 144`, `fir_taps = {128:144, 129:144, 130:144, 131:144}` (`skin_d` DEFAULT). The FIR block map is built from the tap table (`d_protocol.py:3315-3407`): blocks are numbered from 0 in channel order, one block per 144 taps, so outputs 1-4 own blocks 0-3. The GUI also offers other tap layouts (576/288/432 taps), selected through the UI_CONTROL area.

Firmware build > 44356 (block mode, `d_protocol.py:4521-4547`, `d_protocol.py:4572-4606`):

- Coefficients are logical keys `(15, 128, ch, tap)`, value `>l` (signed 32-bit). **UNCERTAIN**: the fixed-point format; Q1.31 or Q8.24 are both plausible.
- On the wire they travel as half blocks of `firBlockSize/2 = 72` coefficients under struct 16 (FIR_BLOCK):
  - GET: `03 07 10 80 block half 'j'`, with `half` ∈ {0, 72}.
  - SET: `04 (6+72) 10 80 block half` + 72 × `>l` = 294 bytes. **The length byte counts 32-bit words, not bytes**: it is `6 + number_of_coefficients`.
  - Reply RSP for struct 16 uses the same word count in its length byte (`d_protocol.py:4851-4853`). Payload = 4 key bytes + 72 × 4 bytes.
- `cmdMirrorFIR` (16) exists (`diagram.py:2617`).

Older firmware (build ≤ 44356): keys `(15, 128 + tap/256, ch, tap%256)`, one `>l` per SET item (`d_protocol.py:4548-4551`, `d_protocol.py:4602-4606`). RSP decoding reverses it: `tap = num + 256*(member & 127)` (`d_protocol.py:4072-4074`).

## 4. Replies

### 4.1 Frame

```text
offset  0   1   2   3   4   5   6   7         8        9        10 .. 10+L-1
        'D' 'D' 'W' 00  00  00  00  pc_id     len_hi   len_lo   fragments XOR mask
```

- `L = 256*b8 + b9`; total frame length = `L + 10` (`d_protocol.py:4913-4918`).
- Byte 7 echoes the request's `my_id` (capture, every reply).
- Bytes 3-6 were always zero in the capture. **UNCERTAIN** meaning.
- Payload byte `k` (frame byte `10+k`) is XORed with `CodeTable[k % 34]` (`d_protocol.py:4920-4924`). Note: modulo 34 here, modulo 32 in requests.
- There is no trailing checksum byte outside the payload. Integrity comes from the CHECKSUM fragment.
- **Reply size.** The vendor reads each reply with a single `recv(1280)` and drops any frame not complete in it (`d_protocol.py:2432`, `d_protocol.py:4918`), so units never send more than 1280 bytes. The vendor still sends GET batches whose answers would be larger (e.g. 110 UI_CONTROL keys); the unit answers what fits and the client re-requests the rest. Verified 2026-12-20: real ALLControl (under Wine) against dspctl-sim stalls with >1280-byte replies and syncs fully with the cap. **UNCERTAIN**: the firmware's exact cut-off rule.

### 4.2 Fragments

After unmasking, the payload is a sequence of fragments (`parse_data_packet`, `d_protocol.py:4762-4871`):

```text
generic:     opcode  size  payload[size-2]       (size counts opcode and size byte)
CHECKSUM:    09  cs                              (no size byte)
DATA_END:    00                                  (no size byte; stops parsing)
ACTIVITY_LOG: 0F  payload[513]                   (no size byte, fixed length)
RSP for struct 16 (FIR_BLOCK): size byte = 6 + word count (see 3.4)
```

Rules:

- CHECKSUM: `cs = 213 (0xD5)` XOR every unmasked payload byte before the `09` opcode. If it differs, the whole reply is discarded. A reply without a CHECKSUM fragment is also discarded (`d_protocol.py:4806-4824`, `d_protocol.py:4867-4869`).
- Parsing stops at DATA_END or when fewer than 3 bytes remain. The captured replies end with CHECKSUM and carry no DATA_END.
- A fragment with `size < 3`, or one that runs past the end, invalidates the whole reply.

Observed order in a poll or SET reply (capture): `VU_IN, VU_OUT, GR_IN, GR_OUT, ADC, [RSP...], CHECKSUM`. A reply to a pure-GET frame can contain only RSPs plus CHECKSUM. An empty reply is just `09 D5` (golden vector G4).

### 4.3 Fragment catalogue

| Op | Name | Payload | Client interpretation |
|---:|:--|:--|:--|
| 0 | DATA_END | none | Stop. |
| 1 | VU_DATA_IN | one `int8` per input, channel 0.. | Level in dB per input (`d_protocol.py:3858-3890`). The vendor also stores the max over channels as unit input level, clipped to +24. Capture idle values: −94..−81. |
| 2 | VU_DATA_OUT | one `int8` per output, channel 128.. | As VU_IN for outputs. |
| 3 | GET | — | Request only. |
| 4 | SET | — | Request only. |
| 5 | RSP | `struct member channel num value...` | Value unpacked with the member's format (5.1) from the bytes after the key (`d_protocol.py:4061-4100`). Struct 16 handled per 3.4. A payload shorter than 5 bytes invalidates the reply. |
| 6 | ERR | unknown | Logged as unknown opcode. **UNCERTAIN** layout. |
| 7 | GR_DATA_IN | one `int8` per input | Gain reduction in dB per input. Max over channels → unit GR. |
| 8 | GR_DATA_OUT | one `int8` per output, channel 128.. | Gain reduction per output. |
| 9 | CHECKSUM | `cs` | See 4.2. |
| 10 | FACTORY | — | Request only. |
| 11 | RAW_VU_IN | one `int8` per input | Stored as key (−3,47,ch,0). |
| 12 | VU_DATA_READING | pairs `(u8 v, u8 i)` per output from 128 | `V = 10^((v/4 − 3.75)/20)`, `I = 10^((i/4 − 13.75)/20)`, I < 0.3 → 0. Impedance `V/I` when V > 2, smoothed 99:1, shown as `--` above 100 Ω. Power stored as `20·log10(V·I)` (`d_protocol.py:3930-4005`). |
| 13 | INCLINATION | 3 × `>h` / 100 | x, y, z. |
| 14 | ORIENTATION | 3 × `>h` | x, y, z. |
| 15 | ACTIVITY_LOG | `page u8` + 512 bytes | 64 entries × 8 bytes (`d_protocol.py:4102-4224`), see below. |
| 16 | TEST_RESULT | size-prefixed | Stored opaque. |
| 17 | GPI | `>L` bitmask | Inputs. |
| 18 | ADC | `adc u8, hi u8, lo u8` | See below. |
| 19 | FOUND_HARDWARE | `>L` bitmask | Codec/PLL/sensor presence (`d_protocol.py:21-61`): 0x1/0x2/0x1000/0x2000 ES9290Q 1-4, 0x4 ES9006, 0x8 ES9017Q, 0x10 PCM1690, 0x20 TAS5760M, 0x40 AK5702, 0x80 AK5534, 0x100 AK5534 no I²C, 0x200/0x8000 TLV320ADC5140 1/2, 0x400 AK5704, 0x800 AK4619, 0x4000 ES9026PRO, 0x10000 CS2100, 0x20000 Si5351, 0x100000 LSM303, 0x200000 DS18B20, 0x10000000 ADAU1452. |
| 98 | LIST_SLAVES | `n, id[n]` | RS485 slave ids. Not relevant on Ethernet. |
| 99 | ID | `slave_id` | The vendor drops the rest of the reply when it differs from its slave id; because it compares an int with a str it always differs (`d_protocol.py:3846-3848`). Do not emit from a simulator. |

ADC fragment (`d_protocol.py:4027-4060`): `raw = >H(hi,lo)`.

- `adc ≤ 23`: voltage `1.02 · raw / 10000` V. adc 19 = 3.3 V main reference, 22 = 3.3 V standby reference, 0 → VCC = ×5.7, 5 → VD = ×5.7, 16 → VSS = `ref_standby − (ref_standby − v)·11`, others generic ADC readings.
- `adc ≥ 24`, `t = adc − 24`: two temperatures in °C as `u8` in `hi` and `lo`. `t < 16`: unit sensors `t` and `t+1` (key 13,1006). `t ≥ 16`: output channels `128 + t − 16` and `+1` (key 14,1006).
- The device rotates `adc` from reply to reply. Captured: `18 18 00` (sensor 0 = 24 °C), `1e 00 00`, `26 00 00`, `2c 00 00`.

Activity log entry (8 bytes): `b0` time code (low 5 bits; bit 5 set = error entry; entry 0 must have `b0` 0xE0 or 0xE1 for the page to be valid), `b1` temperature (high nibble ×5+25 avg, low nibble ×5+25 peak, °C), `b2` signal (nibble ×6−64 dB avg/peak), `b3` gain reduction (nibbles avg/peak), `b4..b7` status bits as little-endian `u32`. Entries 1-4 cover 10 days, 5-19 16 hours, 20-35 1 hour, 36-63 6 minutes. TCS-type units use a different scaling (not this device).

## 5. Key space

### 5.1 Member formats and scales

`protocol.py:346-424`. Any member not listed defaults to `>l` and scale 1 (`protocol.py:432-454`). Scale: wire value = display value × scale.

| Member | Id | Format | Scale | Meaning |
|:--|---:|:--|---:|:--|
| GAIN | 0 | `>h` | 100 | dB × 100 |
| FREQ | 1 | `>H` | 1 | Hz |
| Q | 2 | `>H` | 10 | Q × 10 |
| TYPE | 3 | `B` | 1 | filter type/shape code |
| THRESHOLD | 4 | `>h` | 100 | dB × 100 |
| ATTACK | 5 | `>h` | 1 | raw time; **UNCERTAIN** unit, most likely ms (skin ranges 1-10000) |
| RELEASE | 6 | `>h` | 1 | raw time, as ATTACK |
| HOLD | 7 | `>h` | 1 | raw time, as ATTACK |
| DELAY | 8 | `>L` | 1000 | µs (ms × 1000) |
| STATUS | 9 | `B` | 1 | |
| VU_IN / VU_OUT / GR_IN / GR_OUT | 10-13 | `b` | 1 | meter pseudo keys |
| MUTE | 14 | `B` | 1 | 0/1 |
| INVERT | 15 | `B` | 1 | 0/1 |
| SHORT_NAME | 16 | `16s` | — | name |
| LONG_NAME | 17 | `64s` | — | name |
| PRESET_NUMBER | 18 | `>L` | 1 | |
| ON | 24 | `B` | 1 | enable 0/1 |
| LINK | 25 | `B` | 1 | 0/1 |
| COMMAND | 26 | `B` | 1 | pulse 1 |
| RATIO | 27 | `>h` | 10 | ratio × 10 |
| SET_PASSWORD | 28 | `8s` | — | |
| CHECK_PASSWORD | 29 | `8s` | — | |
| ACCESS_RIGHTS, USER_ACCESS_RIGHTS | 30, 31 | `>L` | 1 | bit masks |
| SW_VERSION | 33 | `>L` | 1 | `major<<16 | minor<<8 | patch` |
| STANDBY_DELAY | 34 | `>L` | 60000 | ms (minutes × 60000) |
| HARDWARE_STATUS_FLAGS | 35 | `>L` | 1 | 5.3 |
| CONFIGURATION | 36 | `>L` | 1 | |
| AMP_READINGS, AMP_READINGS_2 | 37, 39 | `>L` | 1 | packed bytes, 5.2 |
| CURRENT_USER | 38 | `>L` | 1 | user level 0-5 |
| SUBNET_MASK | 40 | `>L` | 1 | IPv4 as integer |
| STARTUP_PRESET | 43 | `>L` | 1 | 5.2 |
| INPUT_SELECT | 44 | `>L` | 1 | 5.2 |
| AES_FS | 45 | `>L` | 100 | |
| CONNECTOR_NAME | 46 | `16s` | — | |
| RAW_VU_IN | 47 | `b` | 1 | |
| MODEL_NUMBER, MODEL_FIRMWARE | 48, 49 | `>L` | 1 | |
| MODEL_NAME | 50 | `16s` | — | |
| PIN, CHECK_PIN | 51, 52 | `>L` | 1 | |
| BUILD_NUMBER | 53 | `>L` | 1 | |
| LINK_TO_FIR | 58 | `B` | 1 | |
| KNEE, THRESHOLD_LIMIT, GAIN_ADJUSTMENT | 61-63 | `>h` | 1 | not used by this skin |
| UI_CONTROL | 64 | `8s` | — | front-panel/UI config |
| IP | 87 | `>L` | 1 | IPv4 as integer, 0 = DHCP |
| FIR | 128 | `>l` | 1 | coefficient |

Members 19-23 (PRESET_VERSION, NUMBER_OF_GROUPS, NUMBER_OF_WAYS, GROUND_LIFT, LANGUAGE), 59 (ACTIVITY_LOG), 60 (TEST_RESULT), 65 (PROTECT) fall back to `>l`. Members ≥ 1000 are client-only.

String encoding (`d_protocol.py:3699-3722`): convert to bytes < 128, keep only `A-Z a-z 0-9` and `` #$%&*"+!?/-_.,^@<>=;:{}[]|() `` (space included), pad with spaces, truncate to the field length. No NUL terminator.

### 5.2 Keys used by the SBD44 MK2 + D4 skin

Channels: inputs 0-3, outputs 128-131 (0x80-0x83). Ranges come from `skin_d` (`min_value`, `max_value`, display units). `num` is the band/slot index. Every key below is readable with GET and writable with SET unless noted.

**Gain and routing**

| Key | Value | Range | Notes |
|:--|:--|:--|:--|
| (0,0,ch,0) | gain dB×100 `>h` | −48..+12 | inputs and outputs. −48 is displayed as "Mute" (`off_value`). |
| (1,0,out,in) | mixer gain dB×100 `>h` | −48..0 | out = 128-131, num = input 0-3. −48 shown as "Mute". |
| (7,14,ch,0) | mute `B` | 0/1 | inputs and outputs. |
| (8,15,ch,0) | polarity invert `B` | 0/1 | skin lists inputs and outputs. |
| (10,25,ch,2) | link `B` | 0/1 | pairs: ch 0 = inputs 1/2, ch 2 = inputs 3/4, ch 128 = outputs 1/2, ch 130 = outputs 3/4. **UNCERTAIN**: `num = 2` is likely the pair size. When linked, ALLControl itself writes both channels (captured 29-byte frame = two SET items for ch 128 and 129, section 9). Whether firmware also propagates is unknown. |
| (13,44,in,0) | input source `>L` | see list | 0x10 Analog 1, 0x11 Analog 2, 0x21 Analog 1+2, 0x12 Analog 3, 0x13 Analog 4, 0x23 Analog 3+4, 0x50 Dante 1, 0x51 Dante 2, 0x61 Dante 1+2, 0x52 Dante 3, 0x53 Dante 4, 0x63 Dante 3+4, 6 white noise, 7 pink noise, 8 sine. Pattern: high nibble 1 analog / 5 Dante (+1 = sum of pair), low nibble source index. |

**Delay**

| Key | Value | Range |
|:--|:--|:--|
| (2,8,in,0) | `>L` µs | 0..20 ms |
| (2,8,out,0) | `>L` µs | 0..50 ms |
| (9,8,out,0) | `>L` raw, scale 1 | 0..1000; admin skin only (`skin_a`). **UNCERTAIN** meaning, probably a locked alignment delay. |

The GUI's ms/m/ft delay unit is display-only.

**Crossover** (struct 3 = LPF, 4 = HPF; all channels)

| Key | Value | Range / codes |
|:--|:--|:--|
| (3/4,1,ch,0) | freq `>H` Hz | HPF 19..20000, 19 = off. LPF 20..20001, 20001 = off. |
| (3/4,3,ch,0) | shape `B` | high nibble family: 0 Butterworth, 1 Bessel, 2 Linkwitz-Riley. Low nibble: 0 = 6 dB/oct, 1 = 12, 2 = 18, 3 = 24, 7 = 48. Offered: 0x00 BW6, 0x10 Bes6, 0x01 BW12, 0x11 Bes12, 0x21 LR12, 0x02 BW18, 0x12 Bes18, 0x03 BW24, 0x13 Bes24, 0x23 LR24, 0x27 LR48. |
| (3/4,24,ch,0) | on `B` | The GUI writes ON=1 when the frequency is set strictly inside its range and ON=0 at the end stops (`control_panel.py:2234-2240`). |
| (3/4,0,ch,0), (3/4,2,ch,0) | gain `>h`, Q `>H` | Read by the vendor bootstrap for every gain channel (`d_protocol.py:3180-3189`) but absent from the skin. **UNCERTAIN** meaning. |

**Parametric EQ** (struct 5; all 8 channels)

| Key | Value | Range |
|:--|:--|:--|
| (5,0,ch,b) | gain dB×100 `>h` | −12..+12 |
| (5,1,ch,b) | freq `>H` Hz | 20..20000 |
| (5,2,ch,b) | Q×10 `>H` | 0.2..25 |
| (5,3,ch,b) | type `B` | 128 Bell, 129 Notch, 130 All-pass, 131 Low shelf, 132 High shelf, 133 Band pass, 134 High pass, 136 Low pass (`protocol.py:8-15`). 135 unused. |
| (5,24,ch,b) | band on `B` | 0/1 |

`b = 0..14` are PEQ bands 1-15. The GUI couples writes: setting band gain also sends ON = (gain ≠ 0); gain writes are suppressed for Notch, All-pass, LP and HP; choosing a shelf with Q < 3 also writes Q = 3.0 (`control_panel.py:2213-2232`, `control_panel.py:2307-2311`). The captured 24-byte frames are exactly these pairs (section 9).

**Band-limited compressor (BLC, 4 bands per channel)**

| Key | Value | Range |
|:--|:--|:--|
| (5,3,ch,15+k) | band filter `B` | 133 "Band Cut", 134 "High Cut", 136 "Low Cut", 255 "Full Range" |
| (5,1,ch,15+k) | freq Hz | 20..20000 |
| (5,2,ch,15+k) | Q×10 | 0.5..25 |
| (5,24,ch,15+k) | enable | default 1 |
| (12,4,ch,1+k) | threshold dB×100 | −48..+24 |
| (12,5,ch,1+k) | attack raw | 10..10000 |
| (12,6,ch,1+k) | release raw | 10..10000 |
| (12,27,ch,1+k) | ratio ×10 | 1.2..25 |

`k = 0..3` for BLC bands 1-4.

**Limiter / compressor** (struct 6 is the peak limiter, struct 12 num 0 the RMS-style channel compressor; **UNCERTAIN**: the peak/RMS split is inferred from struct naming, the code does not state detector types)

| Key | Value | Range |
|:--|:--|:--|
| (6,4,in,0) | limiter threshold dB×100 | −48..+24 |
| (6,4,out,0) | limiter threshold dB×100 | −48..+12.6 |
| (6,6,ch,0) | limiter release raw | 10..10000 |
| (12,0,ch,0) | compressor gain dB×100 | −12..+12 |
| (12,5,ch,0) | compressor attack raw | 1..10000 (`out_attack`: 4..10000, 4 displayed as "0") |
| (12,6,ch,0) | compressor release raw | 1..10000 |
| (12,7,ch,0) | compressor hold raw | 1..10000 |
| (12,27,ch,0) | compressor ratio ×10 | 1.2..25 |

No num-0 compressor threshold is exposed by this skin. **UNCERTAIN** whether one exists.

**Presets** (struct 9)

| Key | Value | Notes |
|:--|:--|:--|
| (9,16,0,0) | current preset name `16s` | |
| (9,16,n,0) | name of stored preset n, n = 1..100 | If an RSP arrives with `num > 0`, the vendor takes `num` as the maximum preset count (`d_protocol.py:4304-4306`). If the value's first byte is 0x00, each following non-zero byte is the number of an empty preset (`d_protocol.py:4321-4330`). |
| (9,17,0,0) | current preset long name `64s` | |
| (9,18,0,0) | selected preset number `>L` | 1..100 (`recall_preset.max_value`). Target of load and store. |
| (9,28,i,0) | preset password `8s`, i = 1..4 | Read at bootstrap when SW ≥ 3.8.0 (198656). |
| (9,31,0,lvl) | preset access rights `>L`, lvl = 2..5 | Only bits 0-1 (input/output channel access) matter (`protocol.py:123`). |
| (9,36,ch,0) | CONFIGURATION | Never read by the vendor (`protocol.py:581-590`). Output mode bits `confTwoWay` 0x1000, `confBridge` 0x100. Not applicable to this skin. |

**Commands** (struct 11, member 26, channel 0, num = command code, value `B` 1)

The command is a pulse: write 1. The vendor GUI later "writes 0", but the protocol layer silently drops every COMMAND write of 0 (`d_protocol.py:3685-3686`), so only the 1 goes on the wire. The device's RSP echo of 1 confirms it (5.1, 2.6). Codes (`protocol.py:41-60`):

| Code | Name | Notes |
|---:|:--|:--|
| 0 | None | |
| 1 | LoadPreset | Recall the preset selected in (9,18,0,0). Skin `cmd_load_unit_preset`. |
| 2 | SavePreset | Store current settings into slot (9,18,0,0). Skin `cmd_store_unit_preset`. Flash write. |
| 3 | ResetCommunication | |
| 4 | GotoStandby | Vendor re-reads HW flags 0.5 s later. |
| 5 | ExitStandby | Same. |
| 6 | Locate | Identify; GUI holds it for 10 s. |
| 14 | ActivateNewNetworkSettings | Apply (13,87) and (13,40). |
| 16 | MirrorFIR | |
| 17 | ChangeUnitType | NEVER SEND. |
| 19 | WriteGlobal | Persist globals. |
| 20 | Login | |
| 23 | PrepareForFirmwareUpdate | NEVER SEND. |
| 24 | SaveLastPreset | |
| 25 | LoadLastPreset | |
| 26 | LoadEmptyPreset | Gated by `arLoadEmptyPreset`. |
| 27 | ClearUserPresets | NEVER SEND. |
| 28 | ClearFactoryPresets | NEVER SEND. |
| 30 | LoadSpeakerFromLibrary | |
| 31 | ResetLog | NEVER SEND. |
| 32 | StartTest | |
| 33 | StoreFactoryDefaults | NEVER SEND. |

Preset recall flow (`control_panel.py:2101-2135`, `control_panel.py:2372-2400`): SET (9,18,0,0) = n, wait for its echo, SET (11,26,0,1) = 1, wait for its echo, then discard all cached values except unit-global items and preset names and re-read everything. The GUI refuses to load a preset named "Empty"/"Empty Preset" unless `arLoadEmptyPreset` is set.

Preset store flow (`control_panel.py:2265-2310`): SET (9,18,0,0) = slot, optionally SET (9,16,0,0) = name, SET (11,26,0,2) = 1, then re-read (9,16,slot,0). Slots `≤ (STARTUP_PRESET >> 8) & 0xFF` are read-only for users above Developer (client-side check).

**Global** (struct 13, channel 0 unless noted)

| Key | Value | Notes |
|:--|:--|:--|
| (13,16,0,0) | unit name `16s` | |
| (13,28,lvl,0) | password of user level `lvl` `8s` | Read for lvl 1-4 at bootstrap. Plain text. See section 6. |
| (13,29,0,0) | CHECK_PASSWORD `8s` | Write to log in. |
| (13,30,0,0) | effective access rights `>L` | Bits in section 6. |
| (13,31,0,lvl) | access rights of level `lvl` `>L` | Read for lvl 2-5. |
| (13,33,0,0) | SW version `>L` | `major.minor.patch` = bytes 2,1,0. Feature gates: ≥ 3.8.0 (198656) preset lock and PIN, ≥ 3.8.21 FIR gain, ≥ 3.8.23 (198679) BUILD_NUMBER and MODEL_FIRMWARE exist (`d_protocol.py:225-229`). |
| (13,34,0,0) | standby delay `>L` ms | 0..30 min. |
| (13,35,0,0) | HW status flags `>L` | 5.3. |
| (13,37,ch,0) | AMP_READINGS `>L` | The vendor splits it: bits 31-24 → channel 128, 23-16 → 129, 15-8 → 130, 7-0 → the key's own channel (`d_protocol.py:4362-4393`). Never GET directly (3.3). **UNCERTAIN** semantics; captured value 0x00000018. |
| (13,39,ch,0) | AMP_READINGS_2 `>L` | Split into (13,39,0,0..2) from bits 15-8, 23-16, 31-24 (`d_protocol.py:4394-4420`). **UNCERTAIN**. |
| (13,38,0,0) | current user level `>L` | 0-5. The vendor never writes it (`d_protocol.py:3683-3684`). |
| (13,40,0,0) | subnet mask `>L` | 0 with IP 0 = DHCP. |
| (13,43,0,0) | startup preset `>L` | bits 0-7: preset loaded at power-up (1..100, 252 = last setting). Bits 8-15: number of read-only presets (`child_unit.py:3730-3770`). |
| (13,44,in,0) | input select | above. |
| (13,48,0,0) | MODEL_NUMBER `>L` | −1 when firmware build < 40190. NEVER write. |
| (13,49,0,0) | MODEL_FIRMWARE `>L` | Selects the skin suffix (`1_10_51_<n>`). |
| (13,50,0,0) | MODEL_NAME `16s` | |
| (13,51,0,0) | PIN `>L` | 0 = no PIN. Plain text. |
| (13,52,0,0) | CHECK_PIN `>L` | Write the entered PIN. |
| (13,53,0,0) | BUILD_NUMBER `>L` | ≥ 41995 on MK2 Ethernet enables activity log and UI_CONTROL reads; > 44356 enables FIR block mode. |
| (13,59,0,page) | ACTIVITY_LOG | GET only; answered by fragment 15. |
| (13,87,0,0) | IP `>L` | `a<<24 | b<<16 | c<<8 | d`; 0 = DHCP. The GUI rejects a last octet > 223. Apply with command 14. |
| (13,1006,n,0) | temperature | client-side, filled from ADC fragments. |

**Other**

| Key | Value | Notes |
|:--|:--|:--|
| (14,16,ch,0) | channel name `16s` | inputs and outputs. |
| (32,64,ui/256,ui%256) | UI_CONTROL `8s`, ui = 0..511 | Front-panel key/LED/display configuration, read when build ≥ 41995 (`d_protocol.py:4248-4257`). Contents are skin-specific. |
| (15,…), (16,…) | FIR | Section 3.4. |
| 17 PROTECT, 18 AVB_CONTROL | — | Defined, unused by this skin. |
| struct −1, −2, −3, 254, 255; members ≥ 1000 | — | Client-side pseudo keys (meters, ADC readings, Q/BW toggle). Never on the wire. |

### 5.3 HW status flags (13,35)

`protocol.py:16-39`:

| Bit | Value | Name |
|---:|---:|:--|
| 0 | 0x1 | InitRunning |
| 1 | 0x2 | MemoryTestFailed |
| 2 | 0x4 | Standby |
| 3 | 0x8 | CodecFailed |
| 4 | 0x10 | DSPNotSynced |
| 5 | 0x20 | Protect |
| 6 | 0x40 | DimDisplay |
| 7 | 0x80 | DisableDisplay |
| 8 | 0x100 | UserConfig |
| 9 | 0x200 | PresetChanged |
| 10 | 0x400 | AESBackup |
| 11 | 0x800 | PrepareForFirmwareUpdate (never set) |
| 12-14 | 0x1000/0x2000/0x4000 | ToneControl Bass/Mid/Treble |
| 15 | 0x8000 | TelnetEnabled |
| 19 | 0x80000 | LockFrontPanelKeys |
| 20-22 | 0x100000/0x200000/0x400000 | AVB enabled/bound/locked |

Read-only mask: `0xFF00003F` (bits 0-5 and 24-31). Write the register read-modify-write and never touch read-only bits. Captured values: `0x00007701`, `0x00007001`.

## 6. Users, passwords, PIN, access rights

User levels (`protocol.py:63-78`): 0 AllDSP, 1 Factory, 2 Developer, 3 Admin, 4 User, 5 Locked. Lower is more privileged. Skin suffixes: `_d` for 0/1/2, `_a` Admin, `_u` User, `_l` Locked.

Login:

1. The vendor reads every level's password in plain text at bootstrap: GET (13,28,lvl,0), lvl 1-4, and the preset passwords (9,28,i,0) (`d_protocol.py:3169-3195`).
2. When the user types a password, the GUI compares it locally against those values (`control_panel.py:1844-1912`).
3. On a match it writes CHECK_PASSWORD (13,29,0,0) = the typed text as `8s` (no hashing, no encoding beyond 5.1 padding) and, 0.5 s later, reads CURRENT_USER (13,38,0,0) and ACCESS_RIGHTS.
4. Changing a password: SET (13,28,current_level,0) = new text, max 8 characters (`child_unit.py:5097-5130`). Preset passwords: SET (9,28,lvl,0) (`child_unit.py:5060-5095`).

**UNCERTAIN**: whether firmware masks (13,28,…) for lower levels. The client logic only works if it does not, which means anyone on the LAN can read all passwords.

PIN (`one_unit.py:1025-1092`): the vendor reads PIN (13,51) in plain text (through the ACCESS_RIGHTS substitution, 3.3), asks the user, compares locally, and writes CHECK_PIN (13,52) = PIN. If PIN = 0 no prompt is shown. `main.cfg` sets `have pin = False`. The PIN gate is entirely client-side.

Demo passwords (`main.cfg`, `one_unit.py:1746-1770`): `demo_admin_password = Admin`, `demo_developer_password = Developer`, `demo_user_password` default `Demo`, `demo_locked_password` default `Locked`, all truncated to 8. They select the user level of the offline DEMO/virtual units only (`child_unit.py:704-711`, `one_unit.py:196-203`). They are never sent to hardware. The string "Develo_p" does not occur anywhere in the decompiled sources, `main.cfg`, the skins or the `.pyc` files. "Developer" truncated to 8 is `Develope`. Separately, the application start-up lock accepts the hard-coded bypass `8734ibdsfi` (`one_unit.py:1678`). That gates the PC application only, not the device.

Access rights (`protocol.py:81-118`): effective rights = USER_ACCESS_RIGHTS[current_user] AND (preset rights | ~3); Factory gets all bits; Developer always gets ShowFullSkin (`child_unit.py:742-779`). Over USB an MK2 unit is always treated as at least Admin.

| Bit | Name | Gates (client-side) |
|---:|:--|:--|
| 0x1 | InChannel | input panels |
| 0x2 | OutChannel | output panels |
| 0x4 | LoadPreset | cmd 1 |
| 0x8 | SavePreset | cmd 2 |
| 0x10 | FrontPanelEnabled | front panel |
| 0x4000 | DisplayLock | lock unit |
| 0x8000 | Language | |
| 0x10000 | UserAccessRights | edit User rights |
| 0x20000 | LockedAccessRights | edit Locked rights |
| 0x40000 | UnitName | (13,16) |
| 0x80000 | AutoLock | lock after power cycle |
| 0x100000 | UnitConfiguration | config dialogs |
| 0x200000 | LoadEmptyPreset | cmd 1 on empty slot |
| 0x400000 | AdminAccessRights | edit Admin rights |
| 0x800000 | DeveloperAccessRights | edit Developer rights |
| 0x1000000 | UpgradeFirmware | |
| 0x2000000 | ShowFullSkin | |
| 0x4000000 | MasterVolumeControl | |
| 0x8000000 | ToneControl | |

All checks in the decompiled code are in the GUI (`control_panel.py`, `child_unit.py`). Nothing in the protocol layer refuses to send a SET because of rights. **UNCERTAIN**: whether firmware enforces anything. The only evidence is the vendor's "SET Aborted ... not accepted by the unit" path, which fires after 50 unconfirmed retries (`d_protocol.py:3772-3776`). A FOSS client should still respect the device-reported rights by default.

## 7. Bootstrap (what the client reads on connect)

There is no "describe yourself" request. The channel/band layout comes from the skin file on the PC, selected by the announced skin id plus MODEL_FIRMWARE (`d_protocol.py:2624-3240`). For this device: 4 inputs (0-3), 4 outputs (128-131), 15 PEQ bands, 4 BLC bands, 100 presets, `firBlockSize` 144. `skip = True` is set in all `1_10_51_0` skins, so the vendor does not pre-read the whole skin; panels add keys lazily when shown (`data_model.py:88-160`).

Phase 1, on connect (`d_protocol.py:2624-2663`):

```text
(13,33,0,0) SW_VERSION
(13,49,0,0) MODEL_FIRMWARE      -> sent as GET (13,30,0,0)
(13,48,0,0) MODEL_NUMBER        -> sent as GET (13,30,0,0)
(13,38,0,0) CURRENT_USER
(13,30,0,0) ACCESS_RIGHTS
if SW >= 3.8.0: (9,28,i,0) and (9,31,0,i+1) for i = 1..4
(13,35,0,0) HW_STATUS_FLAGS
(13,16,0,0) unit name
(13,51,0,0) PIN                 -> sent as GET (13,30,0,0)
(7,14,0,0)  mute input 1
```

Depending on SW_VERSION and BUILD_NUMBER replies, keys that the firmware lacks are dropped (`d_protocol.py:4229-4300`). With build ≥ 41995 on MK2 Ethernet, the activity log page 0 and all 512 UI_CONTROL keys are added.

Phase 2, once phase 1 is answered (`process_data_pkt` calls `make_get_list` again, `d_protocol.py:3837-3839`, list at `d_protocol.py:3150-3240`):

```text
(13,34,0,0) STANDBY_DELAY
(3,0,ch,0) (4,0,ch,0) (3,2,ch,0) (4,2,ch,0) for every gain channel 0-3, 128-131
(13,28,i,0) and (13,31,0,i+1) for i = 1..4
(13,38,0,0) (13,30,0,0) (13,35,0,0) (13,16,0,0) (13,29,0,0) (13,33,0,0) (13,43,0,0)
(13,87,0,0) IP, (13,40,0,0) SUBNET           (Ethernet only)
(13,49,0,0) MODEL_FIRMWARE
(7,14,ch,0) for every mute channel           (inputs 0-3 for this skin)
```

Preset names (9,16,1..100,0) are read only when the skin is not skipped or `always_load_presets` is set; the preset dialog reads them on demand.

Recommended FOSS bootstrap: GET (13,33), (13,53), (13,49), (13,38), (13,30), (13,35), (13,16), (9,18), (9,16,0,0), then the DSP keys of section 5.2 that the UI needs. Read MODEL_FIRMWARE before choosing a key map; refuse unknown skin/model combinations.

## 8. Worked examples

Every frame below was computed with a Python 3 reference implementation of sections 3-4 and passes these checks: XOR of the whole request = `0xAA`; length field = total − 5; reply length = bytes 8-9; reply CHECKSUM fragment = `0xD5` XOR unmasked payload. G1-G4 are real captured frames (AD42, skin 1.10.51) that the implementation reproduces exactly.

Common synthetic meter block used in the E-replies (unmasked):

```text
01 06 a2 af ae af   VU_IN   -94 -81 -82 -81 dB
02 06 94 94 a5 a6   VU_OUT  -108 -108 -91 -90 dB
07 06 00 00 00 00   GR_IN   0
08 06 00 00 00 00   GR_OUT  0
12 05 18 18 00      ADC     sensor 0 = 24 C, sensor 1 = 0 C
```

### E1. TCP discovery probe

```text
34 44 50 50 fd 00 ff 00 d8
```

Expected answer: a 42-byte `DDB` announcement (1.1).

### E2. Empty poll, my_id 1

```text
00 04 44 4a fd 00 ff 01 a3
```

### E3. GET input 1 gain (0,0,0,0), my_id 2

```text
request  00 0b 44 4a ea 2a 62 d7 7b 2a 09 fd 00 ff 02 82
         plain item: 03 07 00 00 00 00 6a
reply    44 44 57 00 00 00 00 02 00 27
         e8 2b c0 78 d5 85 61 11 26 10 6d 30 63 34 4d 2b 36 5a 17 2d
         7b ea d3 b1 53 80 1b 58 17 56 f3 01 36 22 e9 d6 d6 de f8
unmasked <meters> 05 08 00 00 00 00 fb b4 09 83
         RSP (0,0,0,0) = 0xfbb4 = -1100 -> -11.00 dB; checksum 0x83
```

### E4. SET output 2 mute on (7,14,129,0) = 1, my_id 3

```text
request  00 0b 44 4a ed 2a 65 d9 fa 2a 62 fd 00 ff 03 67
         plain item: 04 07 07 0e 81 00 01
reply    44 44 57 00 00 00 00 03 00 26
         e8 2b c0 78 d5 85 61 11 26 10 6d 30 63 34 4d 2b 36 5a 17 2d
         7b ea d3 b1 53 80 1b 58 17 56 fc 06 38 a3 e9 2c 6b 9d
unmasked <meters> 05 07 07 0e 81 00 01 09 4a
```

### E5. SET output 1 PEQ band 3 frequency (5,1,128,2) = 1000 Hz, my_id 4

```text
request  00 0c 44 4a ed 25 67 d6 fb 28 60 ff fd 00 ff 04 9b
         plain item: 04 08 05 01 80 02 03 e8
reply    44 44 57 00 00 00 00 04 00 27
         e8 2b c0 78 d5 85 61 11 26 10 6d 30 63 34 4d 2b 36 5a 17 2d
         7b ea d3 b1 53 80 1b 58 17 56 f3 04 37 a2 eb 2e 8a de da
unmasked <meters> 05 08 05 01 80 02 03 e8 09 a1
```

Byte 9 = `0x28` settles the community's open question: band 3 is `0x2a ^ 2` (XOR rule), not `0x2c`.

### E6. Recall preset 2 (two frames), my_id 5 and 6

```text
E6a SET (9,18,0,0) = 2 (>L)
request  00 0e 44 4a ed 27 6b c5 7b 2a 63 17 b2 86 fd 00 ff 05 d8
         plain item: 04 0a 09 12 00 00 00 00 00 02
reply    44 44 57 00 00 00 00 05 00 29
         e8 2b c0 78 d5 85 61 11 26 10 6d 30 63 34 4d 2b 36 5a 17 2d
         7b ea d3 b1 53 80 1b 58 17 56 f1 08 24 22 e9 2d 62 d7 79 23 b4
unmasked <meters> 05 0a 09 12 00 00 00 00 00 02 09 d7

E6b SET (11,26,0,1) = 1 (cmdLoadPreset), only after E6a's echo
request  00 0b 44 4a ed 2a 69 cd 7b 2b 62 fd 00 ff 06 fa
         plain item: 04 07 0b 1a 00 01 01
reply    44 44 57 00 00 00 00 06 00 26
         e8 2b c0 78 d5 85 61 11 26 10 6d 30 63 34 4d 2b 36 5a 17 2d
         7b ea d3 b1 53 80 1b 58 17 56 fc 0a 2c 22 e8 2c 6b 05
unmasked <meters> 05 07 0b 1a 00 01 01 09 d2
```

**UNCERTAIN**: the E6b reply. Whether the device echoes 1 or 0 for a command key is not captured. The vendor's retry logic only terminates if it echoes 1.

### G1/G2. Real SET input 1 gain −11 dB and its reply (captured, my_id 0xde)

```text
request  00 0c 44 4a ed 25 62 d7 7b 2a 98 a3 fd 00 ff de 63
reply    44 44 57 00 00 00 00 de 00 27
         e8 2b c4 72 d4 84 61 11 20 16 40 0e 63 34 4d 2b 36 5a 17 2d
         7b ea d3 b1 53 80 25 40 17 56 f3 01 36 22 e9 d6 d6 de c3
unmasked 01 06 a6 a5 af ae          VU_IN   -90 -91 -81 -82
         02 06 92 92 88 98          VU_OUT  -110 -110 -120 -104
         07 06 00 00 00 00          GR_IN
         08 06 00 00 00 00          GR_OUT
         12 05 26 00 00             ADC 38 -> sensors 14,15 = 0 C
         05 08 00 00 00 00 fb b4    RSP (0,0,0,0) = -11.00 dB
         09 b8                      checksum (0xD5 ^ ... = 0xb8, matches)
```

This is the VU decode vector: each VU byte is a signed dB value per channel, inputs then outputs.

### G3. Real periodic refresh (5 GETs, my_id 0x1b)

```text
00 27 44 4a ea 2a 6f f4 7b 2a 09 14 b5 83 c6 96 64 58 4e 2c 31 54 1e 2b
11 e9 d4 b6 4f 87 03 2a 14 54 fc 0f ea 2d 08 fd 00 ff 1b e2
plain: GET (13,35,0,0), GET (7,14,0,0), GET (7,14,1,0), GET (7,14,2,0), GET (7,14,3,0)
```

A captured reply to the same refresh (my_id 0xbf) unmasks to five RSPs and no meters: `05 08 0d 23 00 00 00 00 70 01`, `05 07 07 0e 00 00 00` … `05 07 07 0e 03 00 00`, `09 85`.

### G4. Real empty reply (my_id 0x36)

```text
44 44 57 00 00 00 00 36 00 02 e0 f8     unmasked: 09 d5 (checksum of nothing)
```

## 9. Cross-check against the community wire-format notes

Right:

- Frame length field = total − 5, signature `44 4a`, trailer `fd 00 ff`, checksum (whole frame XOR = 0xAA), sequence byte 01..fe with exact repeats.
- Value encodings: gain dB×100 int16, delay µs uint32, frequency integer Hz, Q×10, filter types are `0x80 + n` with Low Pass = 136 and code 135 unused.
- Channel selector: outputs = inputs + 0x80.
- Band selector `0x2a ^ (band − 1)`.
- Reply header: `DDW`, byte 7 = request sequence, bytes 8-9 = length − 10, one reply per request.
- The AD42/AD442 use the same skin family (1.10.51) as the SBD44.

Wrong or incomplete:

- "Opcode `ed` = set, `ea` = undecoded, `fd` = poll": `ed`/`ea` are opcodes 4 (SET) and 3 (GET) XORed with `CodeTable[0]` = 0xE9. `fd` is the trailer marker; the "poll" is a request with zero items.
- "Parameter ID bytes 5-7" and "per-width XOR masks 0x6317 / 0x6317B284 / 0x63 / 0xE3": bytes 5-7 are the item length, struct id and member id, all masked by `CodeTable[1..3]`. Every byte after offset 3 is masked by its position (`CodeTable[i%32]`), so the mask depends on position, not on field width. `0x6317` is `CodeTable[6..7]`; `0xE3` = 0x80 (Bell) ^ 0x63.
- "Linked delay, 2nd field with mask 0x1F2B": the 29-byte frame carries two SET items, (2,8,128,0) and (2,8,129,0). Bytes 14-21 are the first value's tail and the second item's header. `0x1F2B` is `CodeTable[18..19]`, the mask at the position of the second value's low half. The GUI writes both linked channels itself.
- "Link toggle `2a 68 ce`, byte 9 `28`": SET (10,25,128,2) = 1. The `fd 01 ff` variant afterwards is `HW_id` = high byte of the previous reply's length (2.4), not a link marker.
- "24-byte EQ messages": two SET items each. "EQ gain 0 dB" = band ON = 0 plus gain = 0. "Low Shelf" = type 0x83 plus Q = 3.0, both automatic GUI couplings (5.2).
- "44-byte `ea` every 30 s": the refresh GET of HW flags and input mutes (G3).
- "Announcement last 20 bytes unknown": see 1.1 (versions, serial, skin, packet ids, `'Q'`).

## 10. Implementation risks

1. Never send anything from 1.3. The vendor's own discovery fires bootloader resets at units that merely time out, so do not port its scan logic.
2. Commands are edge-triggered pulses. Send each command item once and confirm it from its RSP. Do not use the vendor's 50 × 0.5 s retry for commands, and never put store (2), network apply (14) or password/PIN/name writes in a loop. They most likely write flash.
3. HW status flags must be written read-modify-write with the read-only mask applied (5.3).
4. Do not send FACTORY (opcode 10) items.
5. Use stream reassembly for replies and verify byte 7 against `my_id`; the vendor does neither.
6. Passwords and PIN are readable in plain text over the LAN and all access-right checks are client-side, as far as the client code shows. Treat the network as trusted-only.
7. The key map is not discoverable from the device. Gate writes on the announced skin id `1_10_51` and MODEL_FIRMWARE `0`, and clamp every value to the ranges in 5.2 before sending; the device's behaviour on out-of-range values is unknown.

## 11. Verified on hardware (Sinbosen D4-3500, fw 3.9.3 build 51023, 2026-12-21)

Phased test: passive capture → probe → read-only → single writes with read-back → preset store/recall → full setup apply. Every read, write, store and recall was verified by a fresh read-back session. Findings that differ from or add to the sections above:

1. **Announcements** arrive every ~1 s on UDP 255.255.255.255:50774 from source port 1026, exactly the layout of 1.1 (no MK2 marker, MK2 replies anyway). A host firewall must allow UDP 50774 inbound, or discovery falls back to the TCP probe.
2. **Request size:** a 772-byte request is refused with `DDN` code 2 (n1 = 736, n2 = 767: only 741 bytes taken). Requests above ~740 bytes must not be sent; resending the identical frame only repeats the refusal. dspctl caps requests at 512 bytes.
3. **Reply budget:** the unit answers about 780 bytes of RSPs per reply. Larger GET batches are answered partially or not at all (20 GETs complete, 24 partial, 36 none). dspctl sends at most 16 GETs per request.
4. **PEQ reads return the whole band:** a GET of any member of `(5,·,ch,b)` returns type, freq, Q, gain and on.
5. **Unsolicited RSPs** ride along: e.g. delay/mute/invert of the second input and the link flag `(10,25,1,2)` (channel 1, not 0 as in 5.2), plus (13,37) AMP_READINGS.
6. **Preset slot names:** a GET of `(9,16,n,0)` is answered as `(9,16,n,100)`: the index carries the preset count. Empty slots are answered once per batch with a value whose first byte is 0, followed by the numbers of further empty slots.
7. **Connections:** one controller at a time. After a session ends the unit needs ~1 s before it accepts the next connection, and closing without `DDRESETCONNECTIO` makes it unreliable for several seconds. The first reply on a new connection can take ~200 ms; resending before it arrives drops the connection.
8. **Limiter threshold** values equal the dBu numbers ALLControl displays (Out 1 read back as +3.0 / 300 ms / 5 ms, matching the user's tuning notes).
9. **Status flags** after recall: 0x7501; 0x200 (preset changed) and transiently 0x10 (DSP not synced) appear after edits and clear on recall.
10. **Alignment delay** `(9,8,out,0)` (cm) is audible on top of the speaker delay (user test: ~20 ms clearly out of sync) and is part of a preset: recalling a preset restores its stored value.
11. **Empty preset** (command 26) links In 1+2, In 3+4, Out 1+2 and Out 3+4; a linked pair copies every write onto the partner. Compressor block 0 (`comp.*`) is derived from the limiter (ratio 25.5, hold 0, release = limiter release) and rewritten on recall.
12. **Missing write echoes:** the app occasionally saw writes without an echo during drags; CLI and stress tests (122 rapid writes with meters on) never reproduced it. The client therefore reads such a key back and reports a failure only if the unit holds another value, and the app sends each parameter at most every 50 ms while dragging.
13. **Store needs time** (2026-12-23): the unit echoes the store command (2) before the flash write is done. A recall right after the echo loads the slot's old content (3 of 3 app stores failed this way); waiting 3 s before the recall made 2 of 2 stores verify. `sync::apply_store_verify` waits `STORE_SETTLE`.
14. **No silent slot access** (2026-12-23): no command reads or writes a stored slot's contents; the vendor's "Backup all presets" goes to standby and loads every slot. dspctl syncs presets changed on the device once at connect, with the unit in standby (`library::sync_slots`), merging each slot three-way against the last synced copy (`bases/`); Save stores silently (no recall) and the slot is confirmed on its next load.
15. **Echoed but not done** (2026-12-24): in a connect-time sync the unit echoed the name SET, the store (2) and the load (1) for slot 7 and did none of them: the slot kept its old content and name, and the check passed because the ignored load left the just-written values live. Not reproduced since; cause unknown. A store now counts only when the slot name reads back as written (`sync::store_checked`), and a load only when it replaces a marker written to the current preset name (`sync::load_checked`, 3 attempts). The current preset name `(9,16,0,0)` is RAM: a SET does not rename the slot, and a load replaces it with the slot's name (checked on the real unit).

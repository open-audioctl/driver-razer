# Razer Hammerhead V3 HyperSpeed Wire Protocol Notes

Clean-room summary of the wire protocols implemented by `open-audioctl-razer`.

## 1. Transports & Identification

| Role | Transport | Match Criteria |
|---|---|---|
| 2.4 GHz USB Dongle | USB HID (`/dev/hidraw*`) | `VID 0x1532`, `PID 0x0a61`, `bInterfaceNumber == 3` (Feature Report `0x02`, RACE Reports `0x06`/`0x07`) |
| Bluetooth Earbuds | BLE GATT / RFCOMM SPP | Service UUID `52401523-f97c-7f90-0e7f-6c6f4e36db1c`, write `52401524-…`, notify `52401525-…`, SPP UUID `00000000-0000-0000-0099-AABBCCDDEEFF` (fallback channel 21) |
| USB Charging Case | USB HID (`/dev/hidraw*`) | `VID 0x1532`, `PID 0x0a63` (Output/Input Report ID `0x02` validated before any write) |

## 2. Razer V4 Framing

### USB HID Feature Report (`0x02`, 64 bytes)

- Byte `0`: Report ID `0x02`
- Byte `1`: Status (`0x00` request, `0x02` OK, `0x03` rejected/single-bud, `0x04` timeout, `0x05` unsupported)
- Byte `2`: Transaction prefix (`0x60` earbuds, `0xE0` dongle)
- Byte `6`: Argument length (`0..=53`)
- Byte `7`: Class (`0x00` info, `0x07` power, `0x18` audio)
- Byte `8`: Command (`< 0x80` SET, `>= 0x80` GET)
- Bytes `9..9+len`: Arguments
- Byte `62`: XOR checksum over bytes `3..62`

### BLE GATT Standard Frame (`52401524` write / `52401525` notify)

`[status, tx, 0x00, 0x00, 0x00, len, cls, cmd, args..., xor_crc(bytes[2..]), 0x00]`

### BLE GATT TLV SET Frame (`opcode = 0x02`)

Used to bypass the single-bud TWS filter on `inputSource` (`18/1D`) and stuck-2.4 GHz recovery:

`[0x02, tx, 0x00, 0x00, len_hi, len_lo, cmd, cls, arg_len_lo, arg_len_hi, args..., pad..., xor_crc(bytes[2..]), 0x00]`
where `len = (2 + args.len()).max(4)`.

### Key Commands

| Class/Cmd | Purpose | Payload Notes |
|---|---|---|
| `00/87` | Get firmware version | `tx=0xE0` dongle (4B -> 3-component `a.b.c`); `tx=0x60` earbuds L (`0..4`) + R (`4..8`) -> 3-component `a.b.c` |
| `07/80` | Get earbud battery | `[left_pct, right_pct]` (`>100` means absent/in case) |
| `07/03`, `07/83` | Auto-standby seconds | Big-endian `u16` in `{0, 300, 900, 1800, 2700, 3600}` |
| `07/08`, `07/88` | Auto-sleep toggle | `[0x00, bool]` |
| `18/00`, `18/80` | EQ preset | `0x01` Game, `0x02` Music, `0x03` Movie, `0x1F` Custom |
| `18/01`, `18/81` | 10-band custom EQ | `[0x01, 0x01, b0..b9]` sign-magnitude (`0..=6` positive, `0x81..=0x86` negative) for 31 Hz..16 kHz |
| `18/05`, `18/85` | Bluetooth call DND | `[0x00, bool]` |
| `18/06`, `18/86` | ANC / Ambient / Off | `[0x00, mode, 0x00]` (`0x00` Off, `0x01` ANC, `0x50` Ambient) |
| `18/09`, `18/89` | Bluetooth Gaming Mode | `[0x00, bool]` |
| `18/10`, `18/90` | Voice prompts | `[0x01, 0xFF, bool]` |
| `18/9A` | Active link bitmasks | Request `[0x01]`, reply `[0x01, dongle_mask, bt_mask]` (`1`=L, `2`=R, `3`=both) |
| `18/1D`, `18/9D` | Input source | `0x00` Bluetooth, `0x01` USB 2.4 GHz |
| `18/1E`, `18/9E` | Auto-pause on removal | `[0x00, bool]` |
| `18/9F` | In-ear wear status | `[left_in_ear, right_in_ear]` |
| `18/22`, `18/A2` | Touch gestures | `[0x01, bool]` |

## 3. USB Dongle Airoha RACE HID Relay (`0x06` / `0x07`)

- Output Report `0x06` (62 bytes via `HidTransport::write_report`): `[0x06, chunk_len, recipient, chunk_bytes(1..=59), 0..]`
- Input Report `0x07` (62 bytes via `HidTransport::get_input_report` / `HIDIOCGINPUT`): `[0x07, chunk_len, recipient, chunk_bytes(1..=59), ...]`
- Recipient `0x00` addresses the USB dongle directly (`SingleFotaConfig`); recipients `0x80..=0x83` address the earbuds over the 2.4 GHz RF relay (`run_hid_relay_tws_fota`).

## 4. Charging Case Protocol (`1532:0a63`, Report ID `0x02`)

- 64-byte HID Interrupt OUT/IN reports with `CRC-16/Modbus` (`init=0xFFFF`, reflected poly `0xA001`).
- Control (`0xFB`): `0xF3` Enter Upgrade, `0xF2` Get FW Version (3 components `resp[5..8]`), `0xE1` Exit Upgrade.
- Upgrade flow: Enter Upgrade -> close & wait 500 ms -> reopen -> `0xAA` Handshake (`total_chunks: u16 LE`) -> `0xBB` ACK -> 57-byte `0xCC` data chunks -> `0xDD` intermediate ACK / `0xEE` final ACK (`0xFF` CRC error, `0x11` flash error).

# Link TLV Protocol Specification

**Version:** 1.2
**Date:** 2026-02-11

## 1. Overview

The Link TLV (Type-Length-Value) protocol is a binary framing protocol for
inter-chip communication in the Link hardware system. It provides
self-synchronizing message framing over UART connections between four logical
participants:

- **CTL** -- Host controller (laptop/PC connected via USB-serial)
- **MGMT** -- Management MCU (STM32, routes messages between all other chips)
- **UI** -- User interface MCU (STM32, handles audio I/O and encryption)
- **NET** -- Network MCU (ESP32, handles WiFi and MoQ relay connectivity)

The physical links are:

``` 

                +---UART--> UI <--+
                |                 |
                V                 |
CTL <--UART--> MGMT              UART
                ^                 |
                |                 |
                +---UART--> NET <-+
```

MGMT acts as a central hub. CTL communicates with UI and NET by tunneling
messages through MGMT using ToUi/ToNet and FromUi/FromNet TLV types. MGMT
forwards raw UART data, so TLVs may be fragmented across multiple FromUi/FromNet
messages. CTL maintains per-chip stream buffers and parses complete TLVs using
sync word scanning.

## 2. Frame Format

Every TLV frame on the wire has the following structure:

```
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                     Sync Word (0x4C494E4B)                    |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|         Type (u16 BE)         |         Length (u32 BE)       |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|          (...Length)          |                               |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+                               |
|                         Value (0..640 bytes)                  |
|                             ...                               |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

| Field     | Size    | Encoding   | Description                              |
|-----------|---------|------------|------------------------------------------|
| Sync Word | 4 bytes | Big-endian | Magic value `0x4C494E4B` (ASCII "LINK")  |
| Type      | 2 bytes | Big-endian | Message type code (u16)                  |
| Length    | 4 bytes | Big-endian | Byte length of Value field (0..640)      |
| Value     | 0..640 bytes | Raw    | Message payload                          |

**Constants:**

| Name             | Value  |
|------------------|--------|
| `SYNC_WORD`      | `[0x4C, 0x49, 0x4E, 0x4B]` |
| `HEADER_SIZE`    | 6 (Type + Length)            |
| `MAX_VALUE_SIZE` | 640                          |
| Minimum frame    | 10 bytes (sync + header, empty value) |
| Maximum frame    | 650 bytes (sync + header + 640 value) |

## 3. Sync Word Scanning

The sync word enables receivers to recover framing after non-TLV data such as
bootloader output, as long as non-TLV data isn't interleaved with TLV data. The scanning algorithm is:

```
matched = 0
loop:
    byte = read_one_byte()
    if byte == SYNC_WORD[matched]:
        matched += 1
        if matched == 4:
            // Sync acquired -- read header next
            break
    else:
        matched = 0
        if byte == SYNC_WORD[0]:
            matched = 1
```

After sync is acquired, the receiver reads the 6-byte header, validates the
type and length, then reads `length` bytes of value. Any data before the sync
word is silently discarded.

**Error handling during read:**

| Condition                | Action                              |
|--------------------------|-------------------------------------|
| EOF during sync scan     | Return None (stream ended)          |
| EOF during header read   | Return None                         |
| EOF during value read    | Return None                         |
| Unknown type code        | Return `InvalidType` error          |
| Length > 640             | Return `TooLong` error              |
| I/O error                | Propagate                           |

## 4. Writing

Writers emit the complete frame atomically:

1. Write 4-byte sync word
2. Write 2-byte type (big-endian)
3. Write 4-byte length (big-endian)
4. Write value bytes
5. Flush

A `write_tlv_parts` variant allows writing the value from multiple
non-contiguous slices without intermediate concatenation; the length field is
the sum of all part lengths.

## 5. UART Configuration

| Link        | Baud Rate | Parity | Stop Bits | Flow Control |
|-------------|-----------|--------|-----------|--------------|
| CTL -- MGMT | 1000000   | Even   | 1         | None         |
| MGMT -- UI  | 1000000   | None   | 1         | None         |
| MGMT -- NET | 1000000   | None   | 1         | None         |
| UI -- NET   | 1000000   | Even   | 1         | None         |

The MGMT--UI baud rate is configurable at runtime via `SetUiBaudRate`.
For STM32 bootloader flashing, the MGMT--UI link is temporarily switched
to 115200/8E1 (the STM32 bootloader's fixed configuration).

The CTL--MGMT link uses even parity for compatibility with the STM32
bootloader (115200/8E1), allowing the same physical connection to be used
for both TLV communication and bootloader flashing. The MGMT--UI link uses
no parity for TLV communication. The MGMT--NET link uses no parity to match
the ESP32 bootloader and user firmware.

## 6. Message Types

### MGMT-originated battery reports (CtlToUi::BatteryLevel)

| Value | Name | Payload | Trigger |
|-------|------|---------|---------|
| 0x3B | BatteryLevel | One `u8`, 0–100 percent | After a 100 ms UI boot delay, then every 45 seconds, and after USB disconnection, on EV17 |

These unsolicited messages share the MGMT–UI UART with tunneled CTL commands.
UI accepts valid reports and logs the percentage; no acknowledgment is sent.
MGMT suppresses reports while UI is held in reset or configured for its ROM bootloader.
EV16 has no battery reports because PB0 is an LED output on that board.

On EV17, PB0 is ADC_IN8, connected to a divider with R1 = 10 kΩ from battery
positive to PB0 and R2 = 15 kΩ from PB0 to ground. Thus PB0 sees 60% of battery voltage.
MGMT averages 16 ADC readings and uses factory-calibrated VREFINT readings to
compensate for analog supply variation. The percentage is calculated directly
from PB0 voltage: `round((Vpb0_mV - 2220) / 3)`, clamped to 0–100, without
scaling back to battery voltage. In particular, 2.22 V → 0%, 2.37 V → 50%,
and 2.52 V → 100% (corresponding to battery voltages of 3.7 V, 3.95 V, and 4.2 V).
Like all TLVs, this frame uses a big-endian
type and length: `4C 49 4E 4B 00 3B 00 00 00 01 PP`, where `PP` is the percentage.

### MGMT-originated USB reports (CtlToUi::UsbConnected)

| Value | Name | Payload | Trigger |
|-------|------|---------|---------|
| 0x8E | UsbConnected | One `u8`: 1=connected, 0=disconnected | Initial debounced state, connection changes, and 60 seconds after the last USB report on EV17 |

MGMT samples USB_CC1_DETECT on PA6 (ADC_IN6) and USB_CC2_DETECT on PA7
(ADC_IN7) every 100 ms, averaging 16 readings per channel and compensating with
VREFINT. The battery and CC channels share the same ADC driver.

Detection assumes a USB-C **sink** with standard external 5.1 kΩ Rd pull-downs
and direct CC voltage sensing (no additional divider). The attached voltage
ranges are 0.25–0.61 V (default current), 0.70–1.16 V (1.5 A), and 1.31–2.04 V
(3 A), as documented in the [TI TUSB320LAI datasheet, section 6.5](https://www.ti.com/document-viewer/TUSB320LAI/datasheet/specifications#SLLSEP22936).

Either CC input in 0.20–2.10 V indicates connected. Once connected, the accepted
range widens to 0.15–2.15 V for hysteresis. Two consecutive matching samples
are required for the initial report and each state change, giving approximately
100–200 ms detection latency. Both inputs must be outside the accepted range
to report disconnected. This indicates CC attachment to a source, not USB data
enumeration or a measurement of VBUS.

On a confirmed connected-to-disconnected transition, MGMT sends `UsbConnected=0`,
waits 50 ms for battery voltage to settle, then averages 16 fresh battery and
VREFINT readings and sends `BatteryLevel`. The 50 ms delay starts after the
existing CC sampling/debounce confirms detachment, rather than at physical
unplugging. This extra battery report does not reset the periodic battery schedule.

UI validates and logs the binary payload, without sending an ACK. Reports are
suppressed during UI reset/bootloader operation and refreshed every 60 seconds
so UI can recover the current state after restarting. EV16 retains its PA6/PA7
LED outputs and sends no USB reports.

Example connected frame: `4C 49 4E 4B 00 8E 00 00 00 01 01`.

Each communication direction has its own type enumeration. Types are assigned
as `u16` values using the base offsets below, with sequential numbering from
the base.

CtlToUi and UiToCtl also share the tags from 0x80, so that no tag is used in both
directions between CTL and UI.

### 6.1 CtlToMgmt (0x0X)

Messages from CTL host to MGMT chip.

| Value | Name           | Payload                    | Expected Response (MgmtToCtl) |
|-------|----------------|----------------------------|-------------------------------|
| 0x00  | Ping           | Arbitrary echo data        | Pong                          |
| 0x01  | ToUi           | Tunneled TLV frame(s)      | (forwarded to UI)             |
| 0x02  | ToNet          | Tunneled TLV frame(s)      | (forwarded to NET)            |
| 0x03  | Hello          | 4 bytes (challenge)        | Hello                         |
| 0x04  | SetPin         | 2 bytes (pin, value)       | Ack                           |
| 0x05  | SetUiBaudRate  | 4 bytes (u32 BE baud rate) | Ack                           |
| 0x06  | GetStackInfo   | (empty)                    | StackInfo                     |
| 0x07  | GetBoardVersion | (empty)                   | BoardVersion                  |
| 0x08  | RepaintStack   | (empty)                    | Ack                           |

### 6.2 MgmtToCtl (0x1X)

Messages from MGMT chip to CTL host.

| Value | Name     | Payload                          | Trigger                   |
|-------|----------|----------------------------------|---------------------------|
| 0x10  | Pong     | Echo of Ping data                | Response to Ping          |
| 0x11  | FromUi   | Tunneled byte stream from UI     | UI chip sent data         |
| 0x12  | FromNet  | Tunneled byte stream from NET    | NET chip sent data        |
| 0x13  | Ack      | (empty)                          | Acknowledgment of command |
| 0x14  | Hello    | 4 bytes (challenge XOR b"LINK")  | Response to Hello         |
| 0x15  | StackInfo| JSON-serialized StackInfo    | Response to GetStackInfo  |
| 0x16  | BoardVersion | 1 byte (u8, from the MGMT option bytes) | Response to GetBoardVersion |

### 6.3 CtlToUi (0x2X)

Messages from CTL to UI chip (tunneled through MGMT).

| Value | Name         | Payload                  | Expected Response (UiToCtl) |
|-------|--------------|--------------------------|------------------------------|
| 0x20  | Ping         | Arbitrary echo data      | Pong                         |
| 0x21  | CircularPing | Arbitrary echo data      | (forwarded to NET)           |
| 0x22  | GetVersion   | (empty)                  | Version                      |
| 0x23  | SetVersion   | 4 bytes (u32 BE version) | Ack                          |
| 0x24  | GetSFrameKey | (empty)                  | SFrameKey                    |
| 0x25  | SetSFrameKey | 16 bytes (AES-128 key)   | Ack                          |
| 0x26  | GetLoopback  | (empty)                  | Loopback                     |
| 0x27  | SetLoopback  | 1 byte (UiLoopbackMode)  | Ack                          |
| 0x28  | GetStackInfo | (empty)                  | StackInfo                    |
| 0x29  | RepaintStack | (empty)                  | Ack                          |
| 0x2A  | GetLogsEnabled | (empty)                  | LogsEnabled                  |
| 0x2B  | SetLogsEnabled | 1 byte (0=disabled, 1=enabled) | Ack                          |
| 0x2C  | ClearStorage | (empty)                  | Ack                          |
| 0x2D  | GetVolume    | (empty)                  | Volume                       |
| 0x2E  | SetVolume    | 1 byte (u8 volume)       | Volume (see 7.11)            |
| 0x2F  | AdjVolume    | 2 bytes (AdjDirection, u8 amount) | Volume                       |
| 0x3B  | BatteryLevel | 1 byte (0–100 percent)   | (none, sent by MGMT)         |
| 0x80  | SetExtraRandom | 16 bytes (random data) | Ack                          |
| 0x81  | GetDeviceId  | (empty)                  | DeviceId                     |
| 0x82  | GetMicPreamp | (empty)                  | MicPreamp                    |
| 0x84  | SetAudioTransmitMode | 1 byte (AudioTransmitMode) | Ack                          |
| 0x85  | SetMicPreamp | 1 byte (u8 level)        | MicPreamp (see 7.11)         |
| 0x86  | AdjMicPreamp | 2 bytes (AdjDirection, u8 amount) | MicPreamp                    |
| 0x87  | GetAudioTransmitMode | (empty)                  | AudioTransmitMode            |
| 0x88  | GetAudioReceivedPath | (empty)                  | AudioReceivedPath            |
| 0x89  | SetAudioReceivedPath | 1 byte (UiAudioReceivedPath) | Ack                          |
| 0x8A  | AudioFrame   | 1 byte channel_id + audio | (none)                       |
| 0x8B  | AudioStart   | (empty)                  | (none)                       |
| 0x8C  | AudioEnd     | (empty)                  | (none)                       |
| 0x8D  | BlasterSend  | Test data, up to 640 bytes | Ack                          |
| 0x8E  | UsbConnected | 1 byte (0=disconnected, 1=connected) | (none, sent by MGMT)         |
| 0x8F  | SetDeviceId  | 4 bytes (device ID)      | Ack                          |
| 0x90  | GetExtraRandom | (empty)                | ExtraRandom                  |

### 6.4 UiToCtl (0x3X)

Messages from UI chip to CTL (forwarded through MGMT via MgmtToCtl::FromUi).

| Value | Name         | Payload                       | Trigger                             |
|-------|--------------|-------------------------------|-------------------------------------|
| 0x30  | Pong         | Echo of Ping data             | Response to Ping                    |
| 0x31  | CircularPing | Echo data (forwarded)         | Forwarded from NET via direct link  |
| 0x32  | Version      | 4 bytes (u32 BE version)      | Response to GetVersion              |
| 0x33  | SFrameKey    | 16 bytes (AES-128 key)        | Response to GetSFrameKey            |
| 0x34  | Ack          | (empty)                       | Acknowledgment                      |
| 0x35  | Error        | UTF-8 error message           | Error response to any command       |
| 0x36  | Loopback     | 1 byte (UiLoopbackMode)       | Response to GetLoopback             |
| 0x37  | Log          | UTF-8 log text                | Unsolicited debug log               |
| 0x38  | StackInfo    | JSON-serialized StackInfo | Response to GetStackInfo            |
| 0x39  | LogsEnabled  | 1 byte (0=disabled, 1=enabled) | Response to GetLogsEnabled          |
| 0x3A  | Volume       | 1 byte (u8 volume)            | Response to Get/Set/AdjVolume       |
| 0x3C  | AudioTransmitMode | 1 byte (AudioTransmitMode)    | Response to GetAudioTransmitMode    |
| 0x3D  | AudioReceivedPath | 1 byte (UiAudioReceivedPath)  | Response to GetAudioReceivedPath    |
| 0x3E  | AudioStart   | (empty)                       | Button pressed, when audio goes to CTL |
| 0x3F  | AudioEnd     | (empty)                       | Button released, when audio goes to CTL |
| 0x40  | AudioFrame   | 1 byte channel_id + SFrame ciphertext | Audio sent to CTL                   |
| 0x41  | AudioFrameUnprotected | 1 byte channel_id + media chunk | Audio already decrypted by UI       |
| 0x42  | DeviceId     | 4 bytes (device ID)           | Response to GetDeviceId             |
| 0x43  | ExtraRandom  | 16 bytes (random data)        | Response to GetExtraRandom          |
| 0x83  | MicPreamp    | 1 byte (u8 level)             | Response to Get/Set/AdjMicPreamp    |

### 6.5 CtlToNet (0x4X)

Messages from CTL to NET chip (tunneled through MGMT).

| Value | Name               | Payload                  | Expected Response (NetToCtl) |
|-------|--------------------|--------------------------|------------------------------|
| 0x40  | Ping               | Arbitrary echo data      | Pong                         |
| 0x41  | CircularPing       | Arbitrary echo data      | (forwarded to UI)            |
| 0x42  | AddWifiSsid        | JSON(WifiSsid)       | Ack                          |
| 0x43  | GetWifiSsids       | (empty)                  | WifiSsids                    |
| 0x44  | ClearWifiSsids     | (empty)                  | Ack                          |
| 0x45  | GetRelayUrl        | (empty)                  | RelayUrl                     |
| 0x46  | SetRelayUrl        | UTF-8 URL string         | Ack                          |
| 0x47  | SetLoopback        | 1 byte (NetLoopbackMode) | Ack                          |
| 0x48  | GetLoopback        | (empty)                  | Loopback                     |
| 0x49  | GetLogsEnabled     | (empty)                  | LogsEnabled                  |
| 0x4A  | SetLogsEnabled     | 1 byte (0=disabled, 1=enabled) | Ack                          |
| 0x4B  | ClearStorage       | (empty)                  | Ack                          |
| 0x4C  | GetLanguage        | (empty)                  | Language                     |
| 0x4D  | SetLanguage        | UTF-8 string, e.g. "en-US" | Ack                          |
| 0x4E  | GetChannel         | (empty)                  | Channel                      |
| 0x4F  | SetChannel         | JSON array               | Ack                          |
| 0x50  | GetAi              | (empty)                  | Ai                           |
| 0x51  | SetAi              | JSON object              | Ack                          |
| 0x52  | BlasterSend        | Test data, up to 640 bytes | Ack                          |
| 0x53  | GetBlaster         | (empty)                  | Blaster                      |
| 0x54  | SetBlaster         | 3 bytes (see 7.6)        | Ack                          |
| 0x55  | BurnJtagEfuse      | (empty), IRREVERSIBLE    | Ack                          |
| 0x56  | GetUserId          | (empty)                  | UserId                       |
| 0x57  | SetUserId          | 8 bytes (i64 BE)         | Ack                          |
| 0x58  | GetUserName        | (empty)                  | UserName                     |
| 0x59  | SetUserName        | UTF-8 string             | Ack                          |
| 0x5A  | GetNtpServer       | (empty)                  | NtpServer                    |
| 0x5B  | SetNtpServer       | UTF-8 host name or IP address, up to 253 bytes | Ack                          |

### 6.6 NetToCtl (0x5X)

Messages from NET chip to CTL (forwarded through MGMT via MgmtToCtl::FromNet).

| Value | Name          | Payload                             | Trigger                     |
|-------|---------------|-------------------------------------|-----------------------------|
| 0x50  | Pong          | Echo of Ping data                   | Response to Ping            |
| 0x51  | CircularPing  | Echo data (forwarded)               | Forwarded from UI           |
| 0x52  | WifiSsids     | JSON(Vec\<WifiSsid\>)           | Response to GetWifiSsids    |
| 0x53  | RelayUrl      | UTF-8 URL string                    | Response to GetRelayUrl     |
| 0x54  | Ack           | (empty)                             | Acknowledgment              |
| 0x55  | Error         | UTF-8 error message                 | Error response              |
| 0x56  | Loopback      | 1 byte (NetLoopbackMode)            | Response to GetLoopback     |
| 0x57  | LogsEnabled   | 1 byte (0=disabled, 1=enabled)      | Response to GetLogsEnabled  |
| 0x58  | Language      | UTF-8 string                        | Response to GetLanguage     |
| 0x59  | Channel       | JSON array                          | Response to GetChannel      |
| 0x5A  | Ai            | JSON object                         | Response to GetAi           |
| 0x5B  | Blaster       | 3 bytes (see 7.6)                   | Response to GetBlaster      |
| 0x5C  | UserId        | 8 bytes (i64 BE)                    | Response to GetUserId       |
| 0x5D  | UserName      | UTF-8 string                        | Response to GetUserName     |
| 0x5E  | NtpServer     | UTF-8 host name or IP address       | Response to GetNtpServer    |

`GetNtpServer`, `SetNtpServer` and `NtpServer` are defined in
`ctl/src/handlers/net.rs`, not in `protocol.rs`. An empty server selects the
default of NET. NET uses a new server the next time it boots.

### 6.7 UiToNet (0x6X)

Messages from UI to NET over the direct audio link.

| Value | Name         | Payload                            | Notes      |
|-------|--------------|------------------------------------|------------|
| 0x60  | CircularPing | Arbitrary echo data                | Test/debug |
| 0x61  | AudioFrame   | 1 byte channel_id + SFrame ciphertext | Audio   |
| 0x62  | AudioStart   | (empty)                            | Button pressed; NET ignores this |
| 0x63  | AudioEnd     | (empty)                            | Button released; NET ignores this |

### 6.8 NetToUi (0x7X)

Messages from NET to UI over the direct audio link.

| Value | Name           | Payload                                         | Notes                    |
|-------|----------------|-------------------------------------------------|--------------------------|
| 0x70  | CircularPing   | Arbitrary echo data                              | Test/debug               |
| 0x71  | AudioFrame     | 1 byte channel_id + SFrame ciphertext            | Audio for playback       |
| 0x72  | WifiStatus     | 1 byte (0=disconnected, 1=connected)             | WiFi connection state    |
| 0x73  | MoqStatus      | 1 byte (0=not ready, 1=ready)                    | MoQ session state        |

## 7. Payload Formats

### 7.1 Primitive Types

| Type        | Encoding      | Notes                       |
|-------------|---------------|-----------------------------|
| u8          | 1 byte        |                             |
| u16 BE      | 2 bytes       | Big-endian                  |
| u32 BE      | 4 bytes       | Big-endian                  |
| UTF-8 string| Variable      | No length prefix; length is the TLV Length field |

### 7.2 JSON Serialization

Structured payloads use **JSON** serialization format. This enables easy
interoperability with other implementations (e.g., C++ firmware).

The following types are JSON-serialized:

**WifiSsid:**
```rust
struct WifiSsid {
    ssid: String,      // max 32 bytes
    password: String,   // max 63 bytes
}
```


### 7.3 Hello Handshake

The Hello exchange verifies that a valid Link device is connected.

1. CTL sends `CtlToMgmt::Hello` with a 4-byte random challenge.
2. MGMT XORs each byte with the corresponding byte of `b"LINK"` and replies
   with `MgmtToCtl::Hello` containing the 4-byte result.
3. CTL verifies: `response[i] == challenge[i] ^ b"LINK"[i]` for i in 0..4.

During the Hello exchange, CTL may receive non-Hello TLVs (e.g., NET boot
spam forwarded as FromNet). CTL skips up to 1024 non-Hello TLVs before
giving up.

### 7.4 Ping/Pong

The Ping/Pong exchange verifies connectivity and data integrity on any link.

1. Sender sends Ping with arbitrary data.
2. Receiver echoes the identical data back as Pong.
3. Sender verifies `pong.value == ping.value`.

### 7.5 StackInfo

JSON-serialized `StackInfo` struct:

```rust
#[derive(Serialize, Deserialize)]
struct StackInfo {
    stack_base: u32,
    stack_top: u32,
    stack_size: u32,
    stack_used: u32,
}
```

`stack_free = stack_size - stack_used`

### 7.6 Blaster

3 bytes: `[enabled: u8][blaster_size: i16 BE]`

State of the NET blaster, which sends test data. `enabled` is 0 or 1.

### 7.7 Version

4 bytes, u32 big-endian. Stored in UI chip EEPROM. Semantics are
application-defined.

### 7.8 SFrame Key

16 bytes. The raw AES-128 epoch secret used for SFrame (RFC 9605) audio
encryption. Stored in UI chip EEPROM.

### 7.8.1 Device ID

4 opaque bytes, sent and stored in the order given. Stored in UI chip EEPROM at
offset 4. Reads as `FF FF FF FF` on a blank EEPROM; `ClearStorage` resets it to
zeros. On failure UI replies `Error` with `length` or `eeprom`.

### 7.8.2 Extra Random

16 opaque bytes, sent and stored in the order given. Secret random data that UI
can add to the seed of its random number generator. Stored in UI chip EEPROM.
`ClearStorage` resets it to zeros. On failure UI replies `Error` with `length`
or `eeprom`.

### 7.9 Baud Rate

4 bytes, u32 big-endian. The new baud rate in bits per second.

`SetUiBaudRate` changes the MGMT--UI link unilaterally (MGMT changes both
TX and RX). Used during UI chip flashing to switch to STM32 bootloader
speed (115200) and back. MGMT also selects the parity from the baud rate:
even at 115200, as the bootloader requires, and none at any other rate.

### 7.10 Pin Control (SetPin)

2 bytes: `[pin_id: u8][value: u8]`

**Pin ID (byte 0):**
| Value | Pin        | Description                |
|-------|------------|----------------------------|
| 0     | UiBoot0    | UI chip BOOT0 pin          |
| 1     | UiBoot1    | UI chip BOOT1 pin          |
| 2     | UiRst      | UI chip RST pin            |
| 3     | NetBoot    | NET chip GPIO0/BOOT pin    |
| 4     | NetRst     | NET chip EN/RST pin        |

**Pin Value (byte 1):**
| Value | Name | Description                                        |
|-------|------|----------------------------------------------------|
| 0     | Low  | For BOOT: normal mode; for RST: hold in reset     |
| 1     | High | For BOOT: bootloader mode; for RST: run           |

Response: Ack

### 7.11 Volume and Microphone Preamp

`SetVolume` and `SetMicPreamp` are 1 byte with the new value. `AdjVolume` and
`AdjMicPreamp` are 2 bytes: `[direction: AdjDirection][amount: u8]`.

CTL expects the reply to be `Volume` or `MicPreamp` with the value that is now
in use, and the hactar UI firmware sends that. The UI code in this repo sends
`Ack` for `SetVolume` and `SetMicPreamp` instead, which CTL reports as an
unexpected response.

## 8. Enumerated Value Types

### 8.1 ChannelId (u8)

| Value | Name    | Description                              |
|-------|---------|------------------------------------------|
| 0     | Ptt     | Push-to-talk human voice (button A)      |
| 1     | PttAi   | AI audio channel (button B)              |
| 2     | (reserved) | Chat (not implemented)                |
| 3     | ChatAi  | AI text/JSON responses                   |

### 8.2 MessageType (u8) -- Chunk Layer

| Value | Name       | Description               |
|-------|------------|---------------------------|
| 1     | Media      | Regular audio data        |
| 2     | AiRequest  | Audio to AI               |
| 3     | AiResponse | Response from AI          |

### 8.3 UiLoopbackMode (u8) -- UI Chip

| Value | Name   | Description                                               |
|-------|--------|-----------------------------------------------------------|
| 0     | Off    | Normal operation; audio sent to NET                       |
| 1     | Raw    | Loopback before A-law encoding (stereo PCM to speaker)    |
| 2     | Alaw   | Loopback after A-law encode/decode (no encryption)        |
| 3     | Sframe | Full round-trip: encode, encrypt, decrypt, decode         |

### 8.4 NetLoopbackMode (u8) -- NET Chip

| Value | Name      | Description                                                 |
|-------|-----------|-------------------------------------------------------------|
| 0     | Off       | Normal operation; audio to MoQ relay, filter self-echo        |
| 1     | Raw       | Local bypass; audio from UI sent directly back to UI          |
| 2     | Middleman | Middleman loopback                                          |
| 3     | Moq       | Audio to MoQ relay, do NOT filter self-echo (hear own voice)   |

### 8.5 Pin (u8) -- Pin Identifiers

| Value | Name     | Description             |
|-------|----------|-------------------------|
| 0     | UiBoot0  | UI chip BOOT0 pin       |
| 1     | UiBoot1  | UI chip BOOT1 pin       |
| 2     | UiRst    | UI chip RST pin         |
| 3     | NetBoot  | NET chip GPIO0/BOOT pin |
| 4     | NetRst   | NET chip EN/RST pin     |

### 8.6 PinValue (u8) -- Pin Levels

| Value | Name | Description                                        |
|-------|------|----------------------------------------------------|
| 0     | Low  | For BOOT: normal mode; for RST: hold in reset     |
| 1     | High | For BOOT: bootloader mode; for RST: run           |

### 8.7 AudioTransmitMode (u8) -- UI Chip

| Value | Name | Description                         |
|-------|------|-------------------------------------|
| 0     | Net  | Normal operation; audio sent to NET |
| 1     | Ctl  | Audio sent to CTL via MGMT          |
| 2     | Both | Audio sent to NET and CTL           |

### 8.8 UiAudioReceivedPath (u8) -- UI Chip

| Value | Name       | Description                                    |
|-------|------------|------------------------------------------------|
| 0     | None       | Received audio is dropped                      |
| 1     | Headphones | Received audio is played on the UI (default)   |
| 2     | Ctl        | Received audio is sent to CTL via MGMT         |
| 3     | Both       | Received audio is played and also sent to CTL  |

### 8.9 AdjDirection (u8) -- UI Chip

| Value | Name | Description        |
|-------|------|--------------------|
| 0     | Down | Decrease the value |
| 1     | Up   | Increase the value |

## 9. Audio Frame Format

Audio frames travel over the direct UI--NET link using TLV types
`UiToNet::AudioFrame` (0x61) and `NetToUi::AudioFrame` (0x71).

### 9.1 TLV Value Structure

```
+------------+---------------------------------------------------+
| channel_id | SFrame ciphertext                                 |
| (1 byte)   | (variable)                                        |
+------------+---------------------------------------------------+
```

The SFrame ciphertext is an RFC 9605 frame using the AES_128_GCM_SHA256_128
cipher suite (ID 0x0004). It consists of:

```
+----------------+--------------------+----------+
| SFrame header  | Encrypted payload  | Auth tag |
| (1..17 bytes)  | (variable)         | (16 bytes)|
+----------------+--------------------+----------+
```

The SFrame header encodes a Key ID (KID) and Counter (CTR) using a compact
variable-length encoding defined in RFC 9605 Section 4.3.

The encrypted payload, before encryption, contains a **chunk** with a
message-type-specific header:

**Media chunk** (MessageType::Media = 1):

| Offset | Size | Field        | Encoding | Description         |
|--------|------|--------------|----------|---------------------|
| 0      | 1    | type         | u8       | 1 (Media)           |
| 1      | 1    | last_chunk   | u8       | 0=more, 1=last      |
| 2      | 4    | chunk_length | u32 LE   | Audio data length    |
| 6      | N    | audio_data   | raw      | A-law encoded audio  |

**AiRequest chunk** (MessageType::AiRequest = 2):

| Offset | Size | Field        | Encoding | Description         |
|--------|------|--------------|----------|---------------------|
| 0      | 1    | type         | u8       | 2 (AiRequest)       |
| 1      | 4    | request_id   | u32 LE   | Request identifier   |
| 5      | 1    | last_chunk   | u8       | 0=more, 1=last      |
| 6      | 4    | chunk_length | u32 LE   | Audio data length    |
| 10     | N    | audio_data   | raw      | A-law encoded audio  |

**AiResponse chunk** (MessageType::AiResponse = 3):

| Offset | Size | Field        | Encoding | Description         |
|--------|------|--------------|----------|---------------------|
| 0      | 1    | type         | u8       | 3 (AiResponse)      |
| 1      | 4    | request_id   | u32 LE   | Request identifier   |
| 5      | 1    | content_type | u8       | Content type code    |
| 6      | 1    | last_chunk   | u8       | 0=more, 1=last      |
| 7      | 4    | chunk_length | u32 LE   | Audio data length    |
| 11     | N    | audio_data   | raw      | Audio/content data   |

## 10. Circular Ping

The circular ping tests the full ring of connections: CTL -> MGMT -> chip A ->
chip B -> MGMT -> CTL.

**UI-first path:** CTL sends `CtlToUi::CircularPing` (tunneled via ToUi).
UI forwards to NET via the direct UI--NET link. NET sends
`NetToCtl::CircularPing` to MGMT, which forwards to CTL as FromNet.

**NET-first path:** CTL sends `CtlToNet::CircularPing` (tunneled via ToNet).
NET forwards to UI via the direct NET--UI link. UI sends
`UiToCtl::CircularPing` to MGMT, which forwards to CTL as FromUi.

CTL verifies the payload data matches what was originally sent.

## 11. Reset Sequences

### 11.1 Reset to Bootloader (UI)

1. CTL sends `SetPin(UiBoot0, High)` -- assert BOOT0 high
2. CTL sends `SetPin(UiRst, Low)` -- hold RST low
3. CTL waits ~10ms
4. CTL sends `SetPin(UiRst, High)` -- release RST
5. UI enters STM32 system bootloader
6. CTL can now flash firmware using the STM32 bootloader protocol over the
   same UART (MGMT--UI link, 115200/8E1)
7. After flashing, CTL sends `SetPin(UiBoot0, Low)` then `SetPin(UiRst, Low)`, waits ~10ms,
   then `SetPin(UiRst, High)` to boot into user mode

### 11.2 Reset to Bootloader (NET)

1. CTL sends `SetPin(NetBoot, High)` -- assert GPIO0 high
2. CTL sends `SetPin(NetRst, Low)` -- hold EN/RST low
3. CTL waits ~10ms
4. CTL sends `SetPin(NetRst, High)` -- release EN/RST
5. NET (ESP32) enters ROM bootloader
6. CTL can now flash firmware using espflash/esptool protocol over the
   MGMT--NET UART
7. After flashing, CTL sends `SetPin(NetBoot, Low)` then `SetPin(NetRst, Low)`, waits ~10ms,
   then `SetPin(NetRst, High)` to boot into user firmware

### 11.3 Direct Pin Control

For advanced flashing scenarios, CTL can control pins individually using `SetPin`:

- `SetPin(UiBoot0, Low/High)` -- directly set UI BOOT0 pin level
- `SetPin(UiBoot1, Low/High)` -- directly set UI BOOT1 pin level
- `SetPin(UiRst, Low/High)` -- directly set UI RST pin level
- `SetPin(NetBoot, Low/High)` -- directly set NET GPIO0/BOOT pin level
- `SetPin(NetRst, Low/High)` -- directly set NET EN/RST pin level

SetPin commands receive an Ack response from MGMT.

## 12. Unsolicited Messages

Some messages are sent by chips without a preceding request:

| Message        | Source | Description                |
|----------------|--------|----------------------------|
| UiToCtl::Log   | UI     | Debug log output (UTF-8)   |

CTL must be prepared to receive these at any time. When waiting for a specific
response, CTL should:
- Buffer FromUi/FromNet data for later parsing
- Skip Log messages when waiting for UI command responses

## 13. Error Responses

Both UI and NET can respond with an Error TLV instead of the expected response.
The value is a UTF-8 error message describing the failure. CTL should treat
this as a device error and may display or log the message.

| Direction | Type Value | Name  |
|-----------|-----------|-------|
| UiToCtl   | 0x35      | Error |
| NetToCtl  | 0x55      | Error |

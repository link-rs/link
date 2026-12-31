# Hactar Protocol Alignment Guide

This document tracks the protocol alignment between Link CTL/MGMT and hactar UI/NET firmware.

## Status: ALIGNED

All protocol values and data formats are now aligned between Link and hactar.

The tags from `0x0080` are shared by both directions between MGMT and UI, so that no tag
is used in both.

---

## UI Chip Protocol (MGMT <-> UI)

### Commands (MGMT to UI): `CtlToUi` / `UiMgmtCmd`

| Command | Value | Payload |
|---------|-------|---------|
| Ping | `0x0020` | Arbitrary data |
| CircularPing | `0x0021` | Arbitrary data |
| GetVersion | `0x0022` | None |
| SetVersion | `0x0023` | 4 bytes (u32 BE) |
| GetSFrameKey | `0x0024` | None |
| SetSFrameKey | `0x0025` | 16 bytes |
| GetLoopback | `0x0026` | None |
| SetLoopback | `0x0027` | 1 byte: mode (0=Off, 1=Raw, 2=Alaw, 3=Sframe) |
| GetStackInfo | `0x0028` | None |
| RepaintStack | `0x0029` | None |
| GetLogsEnabled | `0x002A` | None |
| SetLogsEnabled | `0x002B` | 1 byte: 0=disabled, 1=enabled |
| ClearStorage | `0x002C` | None |
| GetVolume | `0x002D` | None |
| SetVolume | `0x002E` | 1 byte: volume |
| AdjVolume | `0x002F` | 2 bytes: direction (0=Down, 1=Up), amount |
| BatteryLevel | `0x003B` | 1 byte: 0 to 100 percent |
| SetExtraRandom | `0x0080` | 16 bytes |
| GetDeviceId | `0x0081` | None |
| GetMicPreamp | `0x0082` | None |
| SetAudioTransmitMode | `0x0084` | 1 byte: mode (0=Net, 1=Ctl, 2=Both) |
| SetMicPreamp | `0x0085` | 1 byte: level |
| AdjMicPreamp | `0x0086` | 2 bytes: direction (0=Down, 1=Up), amount |
| GetAudioTransmitMode | `0x0087` | None |
| GetAudioReceivedPath | `0x0088` | None |
| SetAudioReceivedPath | `0x0089` | 1 byte: path (0=None, 1=Headphones, 2=Ctl, 3=Both) |
| AudioFrame | `0x008A` | `[channel_id: u8]` + audio |
| AudioStart | `0x008B` | None |
| AudioEnd | `0x008C` | None |
| BlasterSend | `0x008D` | Test data, up to 640 bytes |
| UsbConnected | `0x008E` | 1 byte: 0=disconnected, 1=connected |
| SetDeviceId | `0x008F` | 4 bytes |
| GetExtraRandom | `0x0090` | None |

The hactar C++ headers name `AudioReceivedPath` as `AudioReceiveMode`, and do not have
the device ID and extra random messages.

### Responses (UI to MGMT): `UiToCtl` / `UiMgmtResp`

| Response | Value | Payload |
|----------|-------|---------|
| Pong | `0x0030` | Echo data |
| CircularPing | `0x0031` | Echo data |
| Version | `0x0032` | 4 bytes (u32 BE) |
| SFrameKey | `0x0033` | 16 bytes |
| Ack | `0x0034` | None |
| Error | `0x0035` | UTF-8 error string |
| Loopback | `0x0036` | 1 byte: mode |
| Log | `0x0037` | UTF-8 log message |
| StackInfo | `0x0038` | JSON: `{"stack_base":...,"stack_top":...,"stack_size":...,"stack_used":...}` |
| LogsEnabled | `0x0039` | 1 byte: 0=disabled, 1=enabled |
| Volume | `0x003A` | 1 byte: volume |
| AudioTransmitMode | `0x003C` | 1 byte: mode (0=Net, 1=Ctl, 2=Both) |
| AudioReceivedPath | `0x003D` | 1 byte: path (0=None, 1=Headphones, 2=Ctl, 3=Both) |
| AudioStart | `0x003E` | None |
| AudioEnd | `0x003F` | None |
| AudioFrame | `0x0040` | `[channel_id: u8][sframe_header][encrypted_chunk][auth_tag]` |
| AudioFrameUnprotected | `0x0041` | `[channel_id: u8][media_chunk]` |
| DeviceId | `0x0042` | 4 bytes |
| ExtraRandom | `0x0043` | 16 bytes |
| MicPreamp | `0x0083` | 1 byte: level |

---

## NET Chip Protocol (MGMT <-> NET)

### Commands (MGMT to NET): `CtlToNet` / `NetMgmtCmd`

| Command | Value | Payload |
|---------|-------|---------|
| Ping | `0x0040` | Arbitrary data |
| CircularPing | `0x0041` | Arbitrary data |
| AddWifiSsid | `0x0042` | JSON: `{"ssid":"...","password":"..."}` |
| GetWifiSsids | `0x0043` | None |
| ClearWifiSsids | `0x0044` | None |
| GetRelayUrl | `0x0045` | None |
| SetRelayUrl | `0x0046` | UTF-8 URL string |
| SetLoopback | `0x0047` | 1 byte: mode (0=Off, 1=Raw, 2=Middleman, 3=Moq) |
| GetLoopback | `0x0048` | None |
| GetLogsEnabled | `0x0049` | None |
| SetLogsEnabled | `0x004A` | 1 byte: 0=disabled, 1=enabled |
| ClearStorage | `0x004B` | None |
| GetLanguage | `0x004C` | None |
| SetLanguage | `0x004D` | UTF-8 language code |
| GetChannel | `0x004E` | None |
| SetChannel | `0x004F` | JSON array |
| GetAi | `0x0050` | None |
| SetAi | `0x0051` | JSON object |
| BlasterSend | `0x0052` | Test data, up to 640 bytes |
| GetBlaster | `0x0053` | None |
| SetBlaster | `0x0054` | 3 bytes: enabled (u8), blaster size (i16 BE) |
| BurnJtagEfuse | `0x0055` | None (IRREVERSIBLE) |
| GetUserId | `0x0056` | None |
| SetUserId | `0x0057` | 8 bytes (i64 BE) |
| GetUserName | `0x0058` | None |
| SetUserName | `0x0059` | UTF-8 string |
| GetNtpServer | `0x005A` | None |
| SetNtpServer | `0x005B` | UTF-8 host name or IP address, empty for the default |

### Responses (NET to MGMT): `NetToCtl` / `NetMgmtResp`

| Response | Value | Payload |
|----------|-------|---------|
| Pong | `0x0050` | Echo data |
| CircularPing | `0x0051` | Echo data |
| WifiSsids | `0x0052` | JSON: `[{"ssid":"...","password":"..."}, ...]` |
| RelayUrl | `0x0053` | UTF-8 URL string |
| Ack | `0x0054` | None |
| Error | `0x0055` | UTF-8 error string |
| Loopback | `0x0056` | 1 byte: mode |
| LogsEnabled | `0x0057` | 1 byte: 0=disabled, 1=enabled |
| Language | `0x0058` | UTF-8 language code |
| Channel | `0x0059` | JSON array |
| Ai | `0x005A` | JSON object |
| Blaster | `0x005B` | 3 bytes: enabled (u8), blaster size (i16 BE) |
| UserId | `0x005C` | 8 bytes (i64 BE) |
| UserName | `0x005D` | UTF-8 string |
| NtpServer | `0x005E` | UTF-8 host name or IP address |

---

## UI <-> NET Protocol (Direct Audio Link)

### UI to NET: `UiToNet`

| Message | Value | Payload |
|---------|-------|---------|
| CircularPing | `0x0060` | Arbitrary data |
| AudioFrame | `0x0061` | `[channel_id: u8][chunk_header][audio_data]` |
| AudioStart | `0x0062` | None (NET ignores this) |
| AudioEnd | `0x0063` | None (NET ignores this) |

### NET to UI: `NetToUi`

| Message | Value | Payload |
|---------|-------|---------|
| CircularPing | `0x0070` | Arbitrary data |
| AudioFrame | `0x0071` | `[channel_id: u8][chunk_header][audio_data]` |

---

## TLV Frame Format

All communication uses TLV (Type-Length-Value) framing:

```
[SYNC: 4 bytes "LINK"][TYPE: 2 bytes BE][LENGTH: 4 bytes BE][VALUE: LENGTH bytes]
```

- **Sync word**: `0x4C 0x49 0x4E 0x4B` ("LINK" in ASCII)
- **Type**: Big-endian u16
- **Length**: Big-endian u32
- **Value**: Variable-length payload

---

## Testing

```bash
# From the link repo
cd ctl

# Basic connectivity
cargo run -- mgmt ping
cargo run -- ui ping
cargo run -- net ping

# UI commands
cargo run -- ui info
cargo run -- ui loopback get

# NET commands
cargo run -- net wifi list
cargo run -- net wifi add "SSID" "password"
cargo run -- net relay get
```

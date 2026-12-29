//! NET chip command handlers.

use super::Core;
use crate::{
    BlasterPattern, GetSetI64, GetSetNtpServer, GetSetString, LanguageAction, LogsAction,
    NetAction, NetBlasterAction, NetLoopbackAction, PinAction, PinLevel, ResetAction, WifiAction,
};
use indicatif::{ProgressBar, ProgressStyle};
use link::ctl::ProgressCallbacks;
use link::ctl::flash::StdDelay;
use link::{
    CtlToMgmt, HEADER_SIZE, MAX_VALUE_SIZE, MgmtToCtl, NetLoopbackMode, NetToCtl, Pin, PinValue,
    SYNC_WORD, decode_header_bytes, encode_header_bytes,
};
use rand::Rng;
use std::io::Write;
use std::time::Duration;

// Messages that are not in `CtlToNet` and `NetToCtl` of the link crate. These
// follow the last values there, and the NET firmware has the same values in
// mgmt_link_handler.cc.
const GET_NTP_SERVER: u16 = 0x5A;
const SET_NTP_SERVER: u16 = 0x5B;
const NTP_SERVER: u16 = 0x5E;

/// Takes the first complete TLV from a stream of bytes from NET, and anything
/// before it, such as raw log output. Returns `None` if more bytes are needed.
fn take_tlv(stream: &mut Vec<u8>) -> Option<(u16, Vec<u8>)> {
    loop {
        let start = stream
            .windows(SYNC_WORD.len())
            .position(|bytes| bytes == SYNC_WORD)?;
        stream.drain(..start);

        let header = stream.get(SYNC_WORD.len()..SYNC_WORD.len() + HEADER_SIZE)?;
        let (tlv_type, length) = decode_header_bytes(header.try_into().unwrap());
        if length > MAX_VALUE_SIZE {
            // Not a real TLV, so look for the next sync word
            stream.drain(..SYNC_WORD.len());
            continue;
        }

        let value_start = SYNC_WORD.len() + HEADER_SIZE;
        let value = stream.get(value_start..value_start + length)?.to_vec();
        stream.drain(..value_start + length);
        return Some((tlv_type, value));
    }
}

/// Sends a message to NET and returns the value of the `expected` reply.
async fn net_request(
    core: &mut Core,
    tlv_type: u16,
    value: &[u8],
    expected: u16,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut request = SYNC_WORD.to_vec();
    request.extend(encode_header_bytes(tlv_type, value.len()));
    request.extend(value);
    core.write_tlv_raw(CtlToMgmt::ToNet, &request).await?;

    let mut stream = Vec::new();
    loop {
        while let Some((tlv_type, value)) = take_tlv(&mut stream) {
            if tlv_type == expected {
                return Ok(value);
            }
            if tlv_type == NetToCtl::Error as u16 {
                return Err(format!("NET error: {}", String::from_utf8_lossy(&value)).into());
            }
            // Skip others, such as a late reply to a ping
        }
        let tlv = core
            .read_tlv_raw()
            .await?
            .ok_or("connection closed while waiting for NET")?;
        if tlv.tlv_type == MgmtToCtl::FromNet {
            stream.extend_from_slice(&tlv.value);
        }
    }
}

fn blaster_payload(pattern: BlasterPattern, num_bytes: usize) -> Vec<u8> {
    let mut payload = vec![0u8; num_bytes];
    match pattern {
        BlasterPattern::Random => rand::rng().fill(&mut payload[..]),
        BlasterPattern::Fill => payload.fill(0x55),
    }
    payload
}

/// Progress handler for NET chip flashing that wraps an indicatif ProgressBar.
struct FlashProgress {
    pb: ProgressBar,
    verifying: bool,
}

impl FlashProgress {
    fn new() -> Self {
        let pb = ProgressBar::new(0);
        pb.set_style(
            ProgressStyle::default_bar()
                .template("{prefix:>12} [{bar:40.cyan/blue}] {pos}/{len} ({percent}%)")
                .unwrap()
                .progress_chars("#>-"),
        );
        Self {
            pb,
            verifying: false,
        }
    }

    fn finish(self) {
        self.pb.finish_and_clear();
    }
}

impl ProgressCallbacks for FlashProgress {
    fn init(&mut self, _addr: u32, total: usize) {
        if !self.verifying {
            self.pb.set_prefix("Writing");
        }
        self.pb.set_length(total as u64);
        self.pb.set_position(0);
    }

    fn update(&mut self, current: usize) {
        self.pb.set_position(current as u64);
    }

    fn verifying(&mut self) {
        self.verifying = true;
        self.pb.set_prefix("Verifying");
        self.pb.set_position(0);
    }

    fn finish(&mut self, skipped: bool) {
        if skipped {
            self.pb.set_prefix("Skipped");
            self.pb.set_position(self.pb.length().unwrap_or(0));
        }
    }
}

pub async fn handle_net(
    action: NetAction,
    core: &mut Core,
) -> Result<(), Box<dyn std::error::Error>> {
    // Commands that communicate with NET firmware need it to be booted and ready.
    // The NET chip (ESP32-S3) is reset each time MGMT boots, and takes several
    // seconds to initialize (especially if connecting to WiFi).
    let needs_net_firmware = matches!(
        &action,
        NetAction::Ping { .. }
            | NetAction::Wifi { .. }
            | NetAction::RelayUrl { .. }
            | NetAction::NtpServer { .. }
            | NetAction::Loopback { .. }
            | NetAction::Logs { .. }
            | NetAction::Language { .. }
            | NetAction::Channel { .. }
            | NetAction::Ai { .. }
            | NetAction::BlasterSend { .. }
            | NetAction::Blaster { .. }
            | NetAction::ClearStorage
            | NetAction::BurnJtagEfuse { .. }
    );

    if needs_net_firmware {
        // NET chip (ESP32-S3) takes a moment to boot after MGMT releases it from reset.
        if !core.wait_for_net_ready(2).await {
            return Err("NET chip did not respond (is firmware flashed?)".into());
        }
    }

    match action {
        NetAction::Ping { data } => {
            println!("Sending NET ping with data: {}", data);
            core.net_ping(data.as_bytes()).await?;
            println!("Received pong!");
            Ok(())
        }
        NetAction::Info => {
            println!("Querying NET chip info...");
            let info = core
                .get_net_bootloader_info(StdDelay)
                .await
                .map_err(|e| format!("Failed to get bootloader info: {:?}", e))?;

            let dev = &info.device_info;
            let sec = &info.security_info;

            println!("\nNET Bootloader Info");
            println!("===================\n");

            // Device info
            println!("Chip Type:         {:?}", dev.chip);
            if let Some((major, minor)) = dev.revision {
                println!("Chip Revision:     {}.{}", major, minor);
            }
            println!("Crystal Freq:      {:?}", dev.crystal_frequency);
            println!("Flash Size:        {:?}", dev.flash_size);
            if !dev.features.is_empty() {
                println!("Features:          {}", dev.features.join(", "));
            }
            if let Some(ref mac) = dev.mac_address {
                println!("MAC Address:       {}", mac);
            }

            // Security info
            println!("\nSecurity Info:");
            println!("---------------");
            if let Some(chip_id) = sec.chip_id {
                println!("Chip ID:           {} (0x{:04X})", chip_id, chip_id);
            }
            if let Some(eco_ver) = sec.eco_version {
                println!("ECO Version:       {}", eco_ver);
            }
            println!("Security Flags:    0x{:08X}", sec.flags);
            println!("Flash Crypt Count: {}", sec.flash_crypt_cnt);
            println!(
                "Key Purposes:      {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X}",
                sec.key_purposes[0],
                sec.key_purposes[1],
                sec.key_purposes[2],
                sec.key_purposes[3],
                sec.key_purposes[4],
                sec.key_purposes[5],
                sec.key_purposes[6]
            );

            let (secure_boot, flash_encryption) = link::ctl::interpret_esp32_security(sec);
            println!(
                "Secure Boot:       {}",
                if secure_boot { "enabled" } else { "disabled" }
            );
            println!(
                "Flash Encryption:  {}",
                if flash_encryption {
                    "enabled"
                } else {
                    "disabled"
                }
            );

            println!("\nNET chip reset back to user mode.");
            println!("Done!");
            Ok(())
        }
        NetAction::Wifi { action } => match action {
            None => {
                let ssids = core.get_wifi_ssids().await?;
                if ssids.is_empty() {
                    println!("No WiFi networks configured");
                } else {
                    for wifi in ssids {
                        println!("{}\t{}", wifi.ssid, wifi.password);
                    }
                }
                Ok(())
            }
            Some(WifiAction::Add { ssid, password }) => {
                core.add_wifi_ssid(&ssid, &password).await?;
                println!("Added WiFi network: {}", ssid);
                Ok(())
            }
            Some(WifiAction::Clear) => {
                core.clear_wifi_ssids().await?;
                println!("Cleared all WiFi networks");
                Ok(())
            }
        },
        NetAction::RelayUrl { action } => match action.unwrap_or_default() {
            GetSetString::Get => {
                let url = core.get_relay_url().await?;
                println!("{}", url);
                Ok(())
            }
            GetSetString::Set { value } => {
                core.set_relay_url(&value).await?;
                println!("Relay URL set to {}", value);
                Ok(())
            }
        },
        NetAction::NtpServer { action } => match action.unwrap_or_default() {
            GetSetNtpServer::Get => {
                let server = net_request(core, GET_NTP_SERVER, &[], NTP_SERVER).await?;
                if server.is_empty() {
                    println!("Not set, NET uses its default NTP server");
                } else {
                    println!("{}", String::from_utf8(server)?);
                }
                Ok(())
            }
            GetSetNtpServer::Set { value } if !value.is_empty() => {
                let ack = NetToCtl::Ack as u16;
                net_request(core, SET_NTP_SERVER, value.as_bytes(), ack).await?;
                println!("NTP server set to {value}, NET uses it the next time it boots");
                Ok(())
            }
            // An empty name clears it
            GetSetNtpServer::Set { .. } | GetSetNtpServer::Clear => {
                net_request(core, SET_NTP_SERVER, &[], NetToCtl::Ack as u16).await?;
                println!("NTP server cleared, NET uses its default the next time it boots");
                Ok(())
            }
        },
        NetAction::Flash {
            file,
            partition_table,
        } => {
            println!("NET Flash (ESP32) - using espflash");
            println!("===================================\n");

            let firmware = std::fs::read(&file)?;
            println!("Firmware: {} ({} bytes)", file.display(), firmware.len());
            let partition_table_data = if let Some(ref pt) = partition_table {
                println!("Partition table: {}", pt.display());
                println!("  (app address determined by partition table)");
                Some(std::fs::read(pt)?)
            } else {
                println!("Partition table: default (single app at 0x10000)");
                None
            };

            println!("Flashing NET chip...\n");

            let mut progress = FlashProgress::new();
            let result = core
                .flash_net(
                    &firmware,
                    partition_table_data.as_deref(),
                    &mut progress,
                    StdDelay,
                    link::uart_config::HIGH_SPEED.baudrate,
                )
                .await;

            progress.finish();

            match result {
                Ok(()) => {
                    println!("Flash complete!");
                    println!("NET chip reset back to user mode.");
                    Ok(())
                }
                Err(e) => Err(format!("Flash failed: {}", e).into()),
            }
        }
        NetAction::Loopback { mode } => match mode.unwrap_or_default() {
            NetLoopbackAction::Get => {
                let loopback = core.net_get_loopback().await?;
                println!("{}", loopback);
                Ok(())
            }
            NetLoopbackAction::Off => {
                core.net_set_loopback(NetLoopbackMode::Off).await?;
                println!("NET loopback: off (normal PTT)");
                Ok(())
            }
            NetLoopbackAction::Raw => {
                core.net_set_loopback(NetLoopbackMode::Raw).await?;
                println!("NET loopback: raw (local bypass)");
                Ok(())
            }
            NetLoopbackAction::Middleman => {
                core.net_set_loopback(NetLoopbackMode::Middleman).await?;
                println!("NET loopback: middleman");
                Ok(())
            }
            NetLoopbackAction::Moq => {
                core.net_set_loopback(NetLoopbackMode::Moq).await?;
                println!("NET loopback: moq (hear own audio via relay)");
                Ok(())
            }
        },
        NetAction::BlasterSend {
            pattern,
            num_bytes,
            num_repeat,
            time_delay_ms,
        } => {
            let delay = Duration::from_millis(time_delay_ms);
            for i in 0..num_repeat {
                let payload = blaster_payload(pattern, num_bytes as usize);
                core.net_blaster_send(&payload).await?;
                if i + 1 < num_repeat {
                    tokio::time::sleep(delay).await;
                }
            }
            println!(
                "NET blaster sent {} payload(s) of {} byte(s)",
                num_repeat, num_bytes
            );
            Ok(())
        }
        NetAction::Blaster { action } => match action.unwrap_or_default() {
            NetBlasterAction::Get => {
                let (enabled, blaster_size) = core.net_get_blaster().await?;
                println!("{} {}", if enabled { "on" } else { "off" }, blaster_size);
                Ok(())
            }
            NetBlasterAction::Set {
                state,
                blaster_size,
            } => {
                core.net_set_blaster(state.is_on(), blaster_size).await?;
                println!(
                    "NET blaster: {} {}",
                    if state.is_on() { "on" } else { "off" },
                    blaster_size
                );
                Ok(())
            }
        },
        NetAction::Boot {
            action: PinAction::Set { level },
        } => {
            let value = match level {
                PinLevel::High => PinValue::High,
                PinLevel::Low => PinValue::Low,
            };
            core.write_tlv_raw(link::CtlToMgmt::SetPin, &[Pin::NetBoot as u8, value as u8])
                .await?;
            println!("NET BOOT: {:?}", value);
            Ok(())
        }
        NetAction::Rst {
            action: PinAction::Set { level },
        } => {
            let value = match level {
                PinLevel::High => PinValue::High,
                PinLevel::Low => PinValue::Low,
            };
            core.write_tlv_raw(link::CtlToMgmt::SetPin, &[Pin::NetRst as u8, value as u8])
                .await?;
            println!("NET RST: {:?}", value);
            Ok(())
        }
        NetAction::Reset { action } => {
            let delay = |ms| tokio::time::sleep(std::time::Duration::from_millis(ms));
            match action.unwrap_or_default() {
                ResetAction::User => {
                    core.reset_net_to_user(delay).await?;
                    println!("NET chip reset to user mode");
                }
                ResetAction::Bootloader => {
                    core.reset_net_to_bootloader(delay).await?;
                    println!("NET chip reset to bootloader mode");
                }
                ResetAction::Hold => {
                    core.hold_net_reset().await?;
                    println!("NET chip held in reset");
                }
                ResetAction::Release => {
                    core.write_tlv_raw(
                        link::CtlToMgmt::SetPin,
                        &[Pin::NetRst as u8, PinValue::High as u8],
                    )
                    .await?;
                    println!("NET chip released from reset");
                }
            }
            Ok(())
        }
        NetAction::Erase => {
            println!("Erasing NET chip flash...");
            match core.erase_net(StdDelay).await {
                Ok(()) => {
                    println!("Flash erased successfully");
                    Ok(())
                }
                Err(e) => Err(format!("Failed to erase flash: {}", e).into()),
            }
        }
        NetAction::Logs { action } => match action.unwrap_or_default() {
            LogsAction::Get => {
                let enabled = core.net_get_logs_enabled().await?;
                println!("{}", if enabled { "on" } else { "off" });
                Ok(())
            }
            LogsAction::On => {
                core.net_set_logs_enabled(true).await?;
                println!("NET logs: on");
                Ok(())
            }
            LogsAction::Off => {
                core.net_set_logs_enabled(false).await?;
                println!("NET logs: off");
                Ok(())
            }
        },
        NetAction::Language { action } => match action.unwrap_or_default() {
            LanguageAction::Get => {
                let lang = core.net_get_language().await?;
                println!("{}", lang);
                Ok(())
            }
            LanguageAction::Set { lang } => {
                core.net_set_language(&lang.to_string()).await?;
                println!("Language set to {}", lang);
                Ok(())
            }
        },
        NetAction::Channel { action } => match action.unwrap_or_default() {
            GetSetString::Get => {
                let channel = core.net_get_channel().await?;
                println!("{}", channel);
                Ok(())
            }
            GetSetString::Set { value } => {
                core.net_set_channel(&value).await?;
                println!("Channel set");
                Ok(())
            }
        },
        NetAction::Ai { action } => match action.unwrap_or_default() {
            GetSetString::Get => {
                let config = core.net_get_ai().await?;
                println!("{}", config);
                Ok(())
            }
            GetSetString::Set { value } => {
                core.net_set_ai(&value).await?;
                println!("AI config set");
                Ok(())
            }
        },
        NetAction::UserId { action } => match action.unwrap_or_default() {
            GetSetI64::Get => {
                let user_id = core.net_get_user_id().await?;
                println!("{}", user_id);
                Ok(())
            }
            GetSetI64::Set { value } => {
                core.net_set_user_id(value).await?;
                println!("User ID set to {}", value);
                Ok(())
            }
        },
        NetAction::UserName { action } => match action.unwrap_or_default() {
            GetSetString::Get => {
                let user_name = core.net_get_user_name().await?;
                println!("{}", user_name);
                Ok(())
            }
            GetSetString::Set { value } => {
                core.net_set_user_name(&value).await?;
                println!("User name set to {}", value);
                Ok(())
            }
        },
        NetAction::ClearStorage => {
            core.net_clear_storage().await?;
            println!("NET storage cleared");
            Ok(())
        }
        NetAction::BurnJtagEfuse { yes } => {
            if !yes {
                println!("WARNING: This operation is IRREVERSIBLE!");
                println!("It will permanently disable JTAG/USB debugging on this device.");
                println!("");
                print!("Type 'BURN' to confirm: ");
                std::io::stdout().flush()?;

                let mut input = String::new();
                std::io::stdin().read_line(&mut input)?;

                if input.trim() != "BURN" {
                    println!("Aborted.");
                    return Ok(());
                }
            }

            match core.net_burn_jtag_efuse().await {
                Ok(()) => {
                    println!("JTAG/USB disable efuse burned successfully.");
                    Ok(())
                }
                Err(e) => {
                    println!("Failed to burn efuse: {}", e);
                    Err(e.into())
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tlv(tlv_type: u16, value: &[u8]) -> Vec<u8> {
        let header = encode_header_bytes(tlv_type, value.len());
        [&SYNC_WORD[..], &header, value].concat()
    }

    #[test]
    fn take_tlv_skips_logs_and_waits_for_all_bytes() {
        // NET sends logs on the same UART, and MGMT can split a TLV anywhere
        let mut bytes = b"I (12) log LIN".to_vec();
        bytes.extend(tlv(NTP_SERVER, b"pool.ntp.org"));
        let mut stream = Vec::new();
        for byte in &bytes[..bytes.len() - 1] {
            stream.push(*byte);
            assert_eq!(take_tlv(&mut stream), None);
        }
        stream.push(b'g');
        assert_eq!(
            take_tlv(&mut stream),
            Some((NTP_SERVER, b"pool.ntp.org".to_vec()))
        );
        assert!(stream.is_empty());
    }

    #[test]
    fn take_tlv_skips_bad_length_and_leaves_the_next_tlv() {
        let mut stream = SYNC_WORD.to_vec();
        stream.extend(encode_header_bytes(NTP_SERVER, MAX_VALUE_SIZE + 1));
        stream.extend(tlv(NetToCtl::Ack as u16, b""));
        stream.extend(tlv(NTP_SERVER, b"a"));
        assert_eq!(
            take_tlv(&mut stream),
            Some((NetToCtl::Ack as u16, Vec::new()))
        );
        assert_eq!(take_tlv(&mut stream), Some((NTP_SERVER, b"a".to_vec())));
        assert_eq!(take_tlv(&mut stream), None);
    }

    #[test]
    fn ntp_message_values_are_not_used_by_link() {
        assert!(link::CtlToNet::try_from(GET_NTP_SERVER).is_err());
        assert!(link::CtlToNet::try_from(SET_NTP_SERVER).is_err());
        assert!(NetToCtl::try_from(NTP_SERVER).is_err());
    }
}

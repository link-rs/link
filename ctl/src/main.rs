//! CTL - Control interface for the link device
//!
//! CLI mode:  ctl ui ping hello
//! REPL mode: ctl (no args) -> interactive prompt

mod handlers;
mod serial;

use clap::{FromArgMatches, Parser, Subcommand};
use link::ctl::{CtlCore, CtlPort, SetTimeout};
use rand::Rng;
use reedline_repl_rs::clap::ArgMatches;
use reedline_repl_rs::{CallBackMap, Repl};
use serial::TokioSerialPort;
use std::io::Write;
use std::time::Duration;
use tokio_serial::{SerialPortInfo, SerialPortType, SerialStream};

/// Type alias for the CtlCore with tokio-serial port.
pub type Core = CtlCore<TokioSerialPort>;

/// Create a new Core from a TokioSerialPort.
fn new_core(port: TokioSerialPort, trace: bool) -> Core {
    let mut core = CtlCore::new(port);
    if trace {
        core.set_frame_trace(Some(print_frame));
    }
    core
}

/// Format a received MGMT frame as its type, length, and hex payload.
fn format_frame(tlv_type: u16, value: &[u8]) -> String {
    let name = link::MgmtToCtl::try_from(tlv_type)
        .map_or_else(|_| "Unknown".to_string(), |t| format!("{:?}", t));
    format!(
        "[TRACE] {} (0x{:04x}) len={} {}",
        name,
        tlv_type,
        value.len(),
        hex::encode(value)
    )
    .trim_end()
    .to_string()
}

/// Print a received MGMT frame to stderr.
fn print_frame(tlv_type: u16, value: &[u8]) {
    // Commands like `monitor` put the terminal in raw mode, where a bare
    // newline does not return the cursor to the start of the line.
    let raw = std::io::IsTerminal::is_terminal(&std::io::stderr())
        && crossterm::terminal::is_raw_mode_enabled().unwrap_or(false);
    let newline = if raw { "\r\n" } else { "\n" };
    eprint!("{}{}", format_frame(tlv_type, value), newline);
}

#[derive(Parser)]
#[command(name = "ctl")]
#[command(about = "Control interface for the link device", long_about = None)]
struct Cli {
    /// Serial port to connect to (auto-detected if omitted)
    #[arg(short, long)]
    port: Option<String>,

    /// Baud rate for the serial connection
    #[arg(short, long, default_value_t = link::uart_config::HIGH_SPEED.baudrate)]
    baud: u32,

    /// Reset the device when connecting (set false to preserve in-memory state)
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    reset: bool,

    /// Drain pending serial input before communicating with the device
    #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
    drain: bool,

    /// Hex-dump every frame received from the MGMT chip to stderr
    #[arg(long)]
    trace: bool,

    /// Execute a command on a shared connection (repeat to run multiple commands)
    #[arg(long, value_name = "COMMAND", value_parser = parse_command)]
    execute: Vec<Command>,

    #[command(subcommand)]
    command: Option<Command>,
}

impl Cli {
    fn validate(&self) -> Result<(), clap::Error> {
        if !self.execute.is_empty() && self.command.is_some() {
            return Err(clap::Error::raw(
                clap::error::ErrorKind::ArgumentConflict,
                "--execute cannot be combined with a positional command",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Parser)]
#[command(name = "")]
struct ReplCli {
    #[command(subcommand)]
    command: Command,
}

/// Parse a decimal number, or a hex number that starts with 0x, of any number
/// of digits that fits in a u64.
fn parse_number(input: &str) -> Result<u64, String> {
    let hex = input
        .strip_prefix("0x")
        .or_else(|| input.strip_prefix("0X"));
    let (digits, radix) = match hex {
        Some(digits) => (digits, 16),
        None => (input, 10),
    };
    // from_str_radix also allows a leading +
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return Err("expected a decimal number, or a hex number starting with 0x".into());
    }
    u64::from_str_radix(digits, radix).map_err(|_| "number does not fit in 64 bits".into())
}

/// Parse 16 bytes, such as a key, from exactly 32 hex digits. A short value is
/// an error and not padded, as it is most likely a typing mistake.
fn parse_16_bytes(input: &str) -> Result<[u8; 16], String> {
    const DIGITS: usize = 32;
    if let Some(c) = input.chars().find(|c| !c.is_ascii_hexdigit()) {
        return Err(format!(
            "must be exactly {DIGITS} hex digits (16 bytes) with no 0x, but it has the character {c:?}"
        ));
    }
    if input.len() != DIGITS {
        return Err(format!(
            "must be exactly {DIGITS} hex digits (16 bytes), but it has {}",
            input.len()
        ));
    }
    let mut bytes = [0; 16];
    hex::decode_to_slice(input, &mut bytes).map_err(|e| e.to_string())?;
    Ok(bytes)
}

/// Check the host name or IP address of an NTP server. It can be empty, which
/// makes NET use its default server.
fn parse_ntp_server(input: &str) -> Result<String, String> {
    let is_name = input.len() <= 253
        && input
            .strip_suffix('.')
            .unwrap_or(input)
            .split('.')
            .all(|label| {
                (1..=63).contains(&label.len())
                    && label
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            });
    if input.is_empty() || is_name || input.parse::<std::net::IpAddr>().is_ok() {
        Ok(input.into())
    } else {
        Err("expected a host name or IP address, with no port or ntp://".into())
    }
}

fn parse_command(input: &str) -> Result<Command, String> {
    let args = shlex::split(input).ok_or("Unterminated quote or escape in command")?;
    ReplCli::try_parse_from(std::iter::once(String::new()).chain(args))
        .map(|cli| cli.command)
        .map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Subcommand)]
enum Command {
    /// Commands for the MGMT chip
    Mgmt {
        #[command(subcommand)]
        action: MgmtAction,
    },

    /// Commands for the UI chip
    Ui {
        #[command(subcommand)]
        action: UiAction,
    },

    /// Commands for the NET chip
    Net {
        #[command(subcommand)]
        action: NetAction,
    },

    /// Send a hello handshake to verify connectivity
    Hello,

    /// Send a ping that traverses all chips in a circle
    CircularPing {
        /// Send NET-first instead of the default UI-first
        #[arg(short, long)]
        reverse: bool,

        #[arg(default_value = "hello")]
        data: String,
    },

    /// Audio capture and playback via UI chip
    Audio {
        #[command(subcommand)]
        action: AudioAction,
    },

    /// Monitor logs from UI, NET, or both
    Monitor {
        #[arg(value_enum, default_value_t = MonitorTarget::Both)]
        target: MonitorTarget,
        /// Reset the selected chip or chips before monitoring
        #[arg(long)]
        reset: bool,
    },

    /// Exit the REPL
    Exit,

    /// Wait while keeping the serial connection open
    Wait { seconds: u64 },
}

#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
enum MonitorTarget {
    Ui,
    Net,
    #[default]
    Both,
}

#[derive(Debug, Clone, Subcommand)]
enum MgmtAction {
    /// Send a ping to the MGMT chip
    Ping {
        #[arg(default_value = "hello")]
        data: String,
    },
    /// Get MGMT chip firmware info
    Info,
    /// Get the MGMT board version from option bytes
    Board,
    /// Get or set the MGMT DATA0 version option byte
    Version {
        #[command(subcommand)]
        action: Option<GetSetU8>,
    },
    /// Flash firmware to the MGMT chip
    Flash { file: std::path::PathBuf },
    /// Stack usage measurement
    Stack {
        #[command(subcommand)]
        action: Option<StackAction>,
    },
}

#[derive(Debug, Clone, Subcommand)]
enum UiAction {
    /// Send a ping to the UI chip
    Ping {
        #[arg(default_value = "hello")]
        data: String,
    },

    /// Get UI chip firmware info
    Info,

    /// Flash firmware to the UI chip
    Flash {
        file: std::path::PathBuf,
        /// Skip verification after flashing
        #[arg(long)]
        no_verify: bool,
    },

    /// Get or set the UI firmware version field
    Version {
        #[command(subcommand)]
        action: Option<GetSetU32>,
    },

    /// Get or set the SFrame encryption key, 32 hex digits (16 bytes)
    #[command(name = "sframe-key")]
    SFrameKey {
        #[command(subcommand)]
        action: Option<GetSetHex>,
    },

    /// Get or set the extra random data, 32 hex digits (16 bytes)
    #[command(name = "extra-random")]
    ExtraRandom {
        #[command(subcommand)]
        action: Option<GetSetHex>,
    },

    /// Get or set the device ID, a decimal number or a hex number starting with 0x
    #[command(name = "device-id")]
    DeviceId {
        #[command(subcommand)]
        action: Option<GetSetNumber>,
    },

    /// Get or set the UI audio loopback mode
    Loopback {
        #[command(subcommand)]
        action: Option<LoopbackAction>,
    },

    /// Get or set the UI output volume
    Volume {
        #[command(subcommand)]
        action: Option<VolumeAction>,
    },

    /// Get or set the UI microphone preamp
    #[command(name = "mic-preamp")]
    MicPreamp {
        #[command(subcommand)]
        action: Option<VolumeAction>,
    },

    /// Set UI BOOT0 pin
    Boot0 {
        #[command(subcommand)]
        action: PinAction,
    },

    /// Set UI BOOT1 pin
    Boot1 {
        #[command(subcommand)]
        action: PinAction,
    },

    /// Set UI RST pin
    Rst {
        #[command(subcommand)]
        action: PinAction,
    },

    /// Reset the UI chip
    Reset {
        #[command(subcommand)]
        action: Option<ResetAction>,
    },

    /// Stack usage measurement
    Stack {
        #[command(subcommand)]
        action: Option<StackAction>,
    },

    /// Logs enabled control
    Logs {
        #[command(subcommand)]
        action: Option<LogsAction>,
    },

    /// Clear all stored configuration (EEPROM)
    #[command(name = "clear-storage")]
    ClearStorage,

    /// Get or set the audio transmit mode (ctl or net)
    #[command(name = "audio-transmit-mode")]
    AudioTransmitMode {
        #[command(subcommand)]
        action: Option<AudioTransmitModeAction>,
    },

    /// Get or set where NET-received audio is routed
    #[command(name = "audio-received-path")]
    AudioReceivedPath {
        #[command(subcommand)]
        action: Option<AudioReceivedPathAction>,
    },

    /// Blast test payloads at the UI chip
    #[command(name = "blaster-send")]
    BlasterSend {
        #[arg(value_enum)]
        pattern: BlasterPattern,
        #[arg(default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=640))]
        num_bytes: u16,
        #[arg(default_value_t = 1)]
        num_repeat: u32,
        #[arg(default_value_t = 20)]
        time_delay_ms: u64,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum BlasterPattern {
    Random,
    Fill,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum OnOff {
    On,
    Off,
}

impl OnOff {
    fn is_on(self) -> bool {
        matches!(self, Self::On)
    }
}

#[derive(Debug, Clone, Default, Subcommand)]
enum StackAction {
    /// Get stack usage information
    #[default]
    Info,
    /// Repaint the stack with the known pattern
    Repaint,
}

#[derive(Debug, Clone, Default, Subcommand)]
enum LogsAction {
    /// Get logs enabled state
    #[default]
    Get,
    /// Enable logs
    On,
    /// Disable logs
    Off,
}

#[derive(Debug, Clone, Subcommand)]
enum PinAction {
    /// Set pin level
    Set {
        #[arg(value_enum)]
        level: PinLevel,
    },
}

#[derive(Debug, Clone, clap::ValueEnum)]
enum PinLevel {
    High,
    Low,
}

#[derive(Debug, Clone, Default, Subcommand)]
enum ResetAction {
    /// Reset to user mode (normal operation)
    #[default]
    User,
    /// Reset to bootloader mode
    Bootloader,
    /// Hold in reset (RST low)
    Hold,
    /// Release from reset (RST high)
    Release,
}

#[derive(Debug, Clone, Default, Subcommand)]
enum GetSetU32 {
    /// Get the current value
    #[default]
    Get,
    /// Set a new value
    Set { value: u32 },
}

#[derive(Debug, Clone, Default, Subcommand)]
enum GetSetU8 {
    /// Get the current value
    #[default]
    Get,
    /// Set a new value
    Set { value: u8 },
}

#[derive(Debug, Clone, Default, Subcommand)]
enum GetSetI64 {
    /// Get the current value
    #[default]
    Get,
    /// Set a new value
    Set { value: i64 },
}

#[derive(Debug, Clone, Default, Subcommand)]
enum VolumeAction {
    /// Get the current value
    #[default]
    Get,
    /// Set a new value
    Set { value: u8 },
    /// Increase volume by an optional amount
    Up { amount: Option<u8> },
    /// Decrease volume by an optional amount
    Down { amount: Option<u8> },
}

#[derive(Debug, Clone, Default, Subcommand)]
enum GetSetHex {
    /// Get the current value
    #[default]
    Get,
    /// Set a new value, exactly 32 hex digits
    Set {
        #[arg(value_parser = parse_16_bytes)]
        value: [u8; 16],
    },
}

#[derive(Debug, Clone, Default, Subcommand)]
enum GetSetNumber {
    /// Get the current value
    #[default]
    Get,
    /// Set a new value, in decimal or in hex starting with 0x
    Set {
        #[arg(value_parser = parse_number)]
        value: u64,
    },
}

#[derive(Debug, Clone, Default, Subcommand)]
enum NetLoopbackAction {
    /// Get the current loopback mode
    #[default]
    Get,
    /// Normal PTT operation - audio to MoQ, filter self-echo
    Off,
    /// Local bypass - audio directly back to UI (no MoQ)
    Raw,
    /// Middleman loopback
    Middleman,
    /// MoQ loopback - audio to MoQ, hear own audio via relay
    Moq,
}

#[derive(Debug, Clone, Default, Subcommand)]
enum GetSetString {
    /// Get the current value
    #[default]
    Get,
    /// Set a new value
    Set { value: String },
}

#[derive(Debug, Clone, Default, Subcommand)]
enum GetSetNtpServer {
    /// Get the current value
    #[default]
    Get,
    /// Set a new server, used the next time that NET boots
    Set {
        /// Host name or IP address, or "" to use the default server
        #[arg(value_parser = parse_ntp_server)]
        value: String,
    },
    /// Clear the server, so that NET uses its default the next time it boots
    Clear,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Language {
    #[value(name = "en-US")]
    EnUs,
    #[value(name = "es-ES")]
    EsEs,
    #[value(name = "de-DE")]
    DeDe,
    #[value(name = "hi-IN")]
    HiIn,
    #[value(name = "nb-NO")]
    NbNo,
}

impl std::fmt::Display for Language {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Language::EnUs => write!(f, "en-US"),
            Language::EsEs => write!(f, "es-ES"),
            Language::DeDe => write!(f, "de-DE"),
            Language::HiIn => write!(f, "hi-IN"),
            Language::NbNo => write!(f, "nb-NO"),
        }
    }
}

#[derive(Debug, Clone, Default, Subcommand)]
enum LanguageAction {
    #[default]
    Get,
    Set {
        #[arg(value_enum)]
        lang: Language,
    },
}

#[derive(Debug, Clone, Default, Subcommand)]
enum LoopbackAction {
    /// Get the current loopback mode
    #[default]
    Get,
    /// Disable loopback (normal operation)
    Off,
    /// Raw PCM loopback
    Raw,
    /// A-law codec loopback
    Alaw,
    /// SFrame encrypted loopback
    Sframe,
}

#[derive(Debug, Clone, Default, Subcommand)]
enum AudioTransmitModeAction {
    /// Get the current audio transmit mode
    #[default]
    Get,
    /// Route audio to/from CTL for capture/playback testing
    Ctl,
    /// Route audio to/from NET (normal operation)
    Net,
}

#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
enum CaptureTransmitMode {
    #[default]
    Ctl,
    Net,
    Both,
}

#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
enum CaptureReceiveMode {
    Ctl,
    #[default]
    Headphones,
    Both,
}

#[derive(Debug, Clone, Default, Subcommand)]
enum AudioReceivedPathAction {
    /// Get the current received audio path
    #[default]
    Get,
    /// Drop received audio
    None,
    /// Play received audio through headphones
    Headphones,
    /// Forward received audio to CTL
    Ctl,
    /// Forward received audio to CTL and play it locally
    Both,
}

#[derive(Debug, Clone, Subcommand)]
enum AudioAction {
    /// Capture audio from the UI chip
    Capture {
        #[command(subcommand)]
        mode: CaptureMode,
    },
    /// Play audio to the UI chip
    Play {
        #[command(subcommand)]
        mode: PlayMode,
    },
}

#[derive(Debug, Clone, Subcommand)]
enum CaptureMode {
    /// Play captured audio to computer speakers (8kHz mono)
    Live {
        #[arg(long, value_enum, default_value_t)]
        transmit_mode: CaptureTransmitMode,
        #[arg(long, value_enum, default_value_t)]
        receive_mode: CaptureReceiveMode,
    },
    /// Save captured audio to WAV files (8kHz mono 16-bit)
    /// Each PTT press creates a new file: basename_001.wav, basename_002.wav, etc.
    Wav {
        #[arg(long, value_enum, default_value_t)]
        transmit_mode: CaptureTransmitMode,
        #[arg(long, value_enum, default_value_t)]
        receive_mode: CaptureReceiveMode,
        basename: String,
    },
}

#[derive(Debug, Clone, Subcommand)]
enum PlayMode {
    /// Play a WAV file to the device speaker (must be 8kHz mono)
    Wav { file: std::path::PathBuf },
    /// Stream from computer microphone to device speaker (8kHz mono)
    Live,
}

#[derive(Debug, Clone, Subcommand)]
enum NetAction {
    /// Send a ping to the NET chip
    Ping {
        #[arg(default_value = "hello")]
        data: String,
    },

    /// Get NET chip firmware info
    Info,

    /// Flash firmware to the NET chip
    Flash {
        file: std::path::PathBuf,

        /// Path to a custom partition table (CSV or binary).
        /// If not specified, the default partition table is used.
        #[arg(short = 'P', long)]
        partition_table: Option<std::path::PathBuf>,
    },

    /// Manage saved Wi-Fi credentials
    Wifi {
        #[command(subcommand)]
        action: Option<WifiAction>,
    },

    /// Get or set the MoQ relay URL
    #[command(name = "relay-url")]
    RelayUrl {
        #[command(subcommand)]
        action: Option<GetSetString>,
    },

    /// Get or set the NTP server that NET gets the time from
    #[command(name = "ntp-server")]
    NtpServer {
        #[command(subcommand)]
        action: Option<GetSetNtpServer>,
    },

    /// Set loopback mode: off (normal PTT), raw (local bypass), moq (hear own audio via relay)
    Loopback {
        #[command(subcommand)]
        mode: Option<NetLoopbackAction>,
    },

    /// Set NET BOOT pin (GPIO0)
    Boot {
        #[command(subcommand)]
        action: PinAction,
    },

    /// Set NET RST pin (EN)
    Rst {
        #[command(subcommand)]
        action: PinAction,
    },

    /// Reset the NET chip
    Reset {
        #[command(subcommand)]
        action: Option<ResetAction>,
    },

    /// Erase the NET chip's flash
    Erase,

    /// Logs enabled control
    Logs {
        #[command(subcommand)]
        action: Option<LogsAction>,
    },

    /// Language setting
    Language {
        #[command(subcommand)]
        action: Option<LanguageAction>,
    },

    /// Channel configuration (JSON array: ["relay","org","channel","ptt"])
    Channel {
        #[command(subcommand)]
        action: Option<GetSetString>,
    },

    /// AI configuration (JSON object)
    #[command(name = "ai")]
    Ai {
        #[command(subcommand)]
        action: Option<GetSetString>,
    },

    /// User ID
    #[command(name = "user-id")]
    UserId {
        #[command(subcommand)]
        action: Option<GetSetI64>,
    },

    /// User name
    #[command(name = "user-name")]
    UserName {
        #[command(subcommand)]
        action: Option<GetSetString>,
    },

    /// Blast test payloads at the NET chip
    #[command(name = "blaster-send")]
    BlasterSend {
        #[arg(value_enum)]
        pattern: BlasterPattern,
        #[arg(default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=640))]
        num_bytes: u16,
        #[arg(default_value_t = 1)]
        num_repeat: u32,
        #[arg(default_value_t = 20)]
        time_delay_ms: u64,
    },

    /// Get or set NET blaster mode
    Blaster {
        #[command(subcommand)]
        action: Option<NetBlasterAction>,
    },

    /// Clear all stored configuration (NVS)
    #[command(name = "clear-storage")]
    ClearStorage,

    /// Burn JTAG/USB disable efuse (IRREVERSIBLE!)
    #[command(name = "burn-jtag-efuse")]
    BurnJtagEfuse {
        /// Skip confirmation prompt (dangerous!)
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
enum WifiAction {
    /// Add a Wi-Fi network
    Add { ssid: String, password: String },
    /// Clear all saved Wi-Fi credentials
    Clear,
}

#[derive(Debug, Clone, Default, Subcommand)]
enum NetBlasterAction {
    /// Get the current blaster state
    #[default]
    Get,
    /// Set the blaster state
    Set {
        #[arg(value_enum)]
        state: OnOff,
        #[arg(default_value_t = -1, allow_hyphen_values = true)]
        blaster_size: i16,
    },
}

/// Open a serial port with standard settings using tokio-serial.
fn open_serial_port(
    port_name: &str,
    baud: u32,
    reset: bool,
) -> Result<SerialStream, tokio_serial::Error> {
    let builder = tokio_serial::new(port_name, baud).parity(tokio_serial::Parity::Even);
    // DTR drives MGMT reset. Avoid asserting it when preserving device state.
    // Linux drivers may still briefly assert DTR during the underlying open.
    let builder = if reset {
        builder
    } else {
        builder.dtr_on_open(false)
    };
    SerialStream::open(&builder)
}

/// Get available USB serial ports.
fn available_ports() -> Vec<SerialPortInfo> {
    tokio_serial::available_ports()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| matches!(p.port_type, SerialPortType::UsbPort(_)))
        .filter(|p| !p.port_name.starts_with("/dev/tty."))
        .collect()
}

/// Try to connect to a specific port and verify it's a Link device.
/// Returns the Core if successful, None if connection failed or not a Link device.
async fn try_connect(
    port_name: &str,
    baud: u32,
    reset: bool,
    drain: bool,
    trace: bool,
) -> Option<Core> {
    let stream = open_serial_port(port_name, baud, reset).ok()?;
    let port = TokioSerialPort::new(stream);
    let mut core = new_core(port, trace);

    // Ensure MGMT chip is running (not held in reset by DTR)
    let delay_ms = |ms| tokio::time::sleep(Duration::from_millis(ms));
    if reset {
        core.init_port(delay_ms).await;
    }

    drain_buffers(&mut core, drain).await;

    // Set timeout for hello check - needs to be long enough for device initialization
    // (codec init takes ~850ms+ due to VMID capacitor charging and I2S timing)
    core.port_mut()
        .set_timeout(Duration::from_millis(1500))
        .ok()?;

    let challenge: [u8; 4] = rand::rng().random();
    if core.hello(&challenge).await {
        // Restore normal timeout for subsequent operations
        core.port_mut().set_timeout(Duration::from_secs(3)).ok()?;
        Some(core)
    } else {
        None
    }
}

/// Find a Link device among available ports and return a connected Core.
async fn find_link_device(
    baud: u32,
    reset: bool,
    drain: bool,
    trace: bool,
) -> Option<(Core, String)> {
    let all_ports: Vec<_> = available_ports().into_iter().map(|p| p.port_name).collect();

    if all_ports.is_empty() {
        return None;
    }

    println!("Scanning for Link devices...");

    for port_name in &all_ports {
        if let Some(mut core) = try_connect(port_name, baud, reset, drain, trace).await {
            println!("Found Link device on {}", port_name);

            // Wait for MGMT to be fully ready for tunneling
            if !core.wait_for_mgmt_ready(50).await {
                continue; // Try next port
            }

            // Clear any stale data from buffers after hello exchanges
            drain_buffers(&mut core, drain).await;
            return Some((core, port_name.clone()));
        }
    }

    None
}

/// Prompt user to manually select a port and connect.
fn manually_select_port(baud: u32, reset: bool, trace: bool) -> Result<(Core, String), String> {
    let all_ports: Vec<_> = available_ports().into_iter().map(|p| p.port_name).collect();

    if all_ports.is_empty() {
        return Err("No USB serial ports found".to_string());
    }

    println!("No Link devices detected, showing all USB serial ports:");
    for (i, port) in all_ports.iter().enumerate() {
        println!("  {}: {}", i + 1, port);
    }
    print!("Select port [1-{}] (default: 1): ", all_ports.len());
    std::io::stdout().flush().unwrap();

    let mut input = String::new();
    std::io::stdin()
        .read_line(&mut input)
        .map_err(|e| format!("Failed to read input: {}", e))?;

    let trimmed = input.trim();
    let choice: usize = if trimmed.is_empty() {
        1
    } else {
        trimmed.parse().map_err(|_| "Invalid number".to_string())?
    };

    if choice < 1 || choice > all_ports.len() {
        return Err(format!(
            "Please select a number between 1 and {}",
            all_ports.len()
        ));
    }

    let port_name = &all_ports[choice - 1];
    let stream = open_serial_port(port_name, baud, reset)
        .map_err(|e| format!("Failed to open port: {}", e))?;

    let port = TokioSerialPort::new(stream);
    Ok((new_core(port, trace), port_name.clone()))
}

/// Clear protocol buffers and optionally consume serial input until the port is idle.
async fn drain_buffers(core: &mut Core, drain: bool) {
    if drain {
        core.port_mut().drain_port().await;
    }
    core.drain();
}

/// Open a connection to the device
async fn connect(
    port: Option<String>,
    baud: u32,
    auto_detect_link: bool,
    reset: bool,
    drain: bool,
    trace: bool,
) -> Result<(Core, String), Box<dyn std::error::Error>> {
    let delay_ms = |ms| tokio::time::sleep(Duration::from_millis(ms));

    // If user specified a port, connect directly
    if let Some(port_name) = port {
        let stream = open_serial_port(&port_name, baud, reset)?;
        let port = TokioSerialPort::new(stream);
        let mut core = new_core(port, trace);
        if reset {
            core.init_port(delay_ms).await;
        }

        // Clear any stale data from buffers after hello exchanges
        drain_buffers(&mut core, drain).await;

        return Ok((core, port_name));
    }

    if auto_detect_link {
        if let Some((app, port_name)) = find_link_device(baud, reset, drain, trace).await {
            return Ok((app, port_name));
        }
    }

    // Fall back to manual selection (only if stdin is a terminal)
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        return Err("No Link device found".into());
    }
    let (mut core, port_name) = manually_select_port(baud, reset, trace)?;
    if reset {
        core.init_port(delay_ms).await;
    }

    // Clear any stale data from buffers after hello exchanges
    drain_buffers(&mut core, drain).await;

    Ok((core, port_name))
}

async fn dispatch(cmd: Command, core: &mut Core) -> Result<(), Box<dyn std::error::Error>> {
    match cmd {
        Command::Mgmt { action } => handlers::handle_mgmt(action, core).await,
        Command::Ui { action } => handlers::handle_ui(action, core).await,
        Command::Net { action } => handlers::handle_net(action, core).await,
        Command::Hello => {
            let challenge: [u8; 4] = rand::rng().random();
            println!(
                "Sending hello with challenge: {:02x}{:02x}{:02x}{:02x}",
                challenge[0], challenge[1], challenge[2], challenge[3]
            );
            if core.hello(&challenge).await {
                println!("Hello OK!");
            } else {
                println!("Hello failed!");
            }
            Ok(())
        }
        Command::CircularPing { reverse, data } => {
            if reverse {
                println!("Sending NET-first circular ping with data: {}", data);
                core.net_first_circular_ping(data.as_bytes()).await?;
            } else {
                println!("Sending UI-first circular ping with data: {}", data);
                core.ui_first_circular_ping(data.as_bytes()).await?;
            }
            println!("Completed circular ping!");
            Ok(())
        }
        Command::Audio { action } => handlers::handle_audio(action, core).await,
        Command::Monitor { target, reset } => handlers::handle_monitor(target, reset, core).await,
        Command::Wait { seconds } => {
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            Ok(())
        }
        Command::Exit => {
            std::process::exit(0);
        }
    }
}

fn can_auto_detect_link(cmd: &Command) -> bool {
    !matches!(
        cmd,
        Command::Mgmt {
            action: MgmtAction::Flash { .. }
        }
    )
}

fn mgmt_handler(
    args: ArgMatches,
    core: &mut Core,
) -> Result<Option<String>, reedline_repl_rs::Error> {
    let action = MgmtAction::from_arg_matches(&args)
        .map_err(|e| reedline_repl_rs::Error::UnknownCommand(e.to_string()))?;

    if let Err(e) = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(dispatch(Command::Mgmt { action }, core))
    }) {
        eprintln!("Error: {}", e);
    }
    Ok(None)
}

fn ui_handler(
    args: ArgMatches,
    core: &mut Core,
) -> Result<Option<String>, reedline_repl_rs::Error> {
    let action = UiAction::from_arg_matches(&args)
        .map_err(|e| reedline_repl_rs::Error::UnknownCommand(e.to_string()))?;

    if let Err(e) = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(dispatch(Command::Ui { action }, core))
    }) {
        eprintln!("Error: {}", e);
    }
    Ok(None)
}

fn net_handler(
    args: ArgMatches,
    core: &mut Core,
) -> Result<Option<String>, reedline_repl_rs::Error> {
    let action = NetAction::from_arg_matches(&args)
        .map_err(|e| reedline_repl_rs::Error::UnknownCommand(e.to_string()))?;

    if let Err(e) = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(dispatch(Command::Net { action }, core))
    }) {
        eprintln!("Error: {}", e);
    }
    Ok(None)
}

fn hello_handler(
    _args: ArgMatches,
    core: &mut Core,
) -> Result<Option<String>, reedline_repl_rs::Error> {
    if let Err(e) = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(dispatch(Command::Hello, core))
    }) {
        eprintln!("Error: {}", e);
    }
    Ok(None)
}

fn circular_ping_handler(
    args: ArgMatches,
    core: &mut Core,
) -> Result<Option<String>, reedline_repl_rs::Error> {
    let reverse = args.get_flag("reverse");
    let data = args
        .get_one::<String>("data")
        .cloned()
        .unwrap_or_else(|| "hello".to_string());

    if let Err(e) = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current()
            .block_on(dispatch(Command::CircularPing { reverse, data }, core))
    }) {
        eprintln!("Error: {}", e);
    }
    Ok(None)
}

fn audio_handler(
    args: ArgMatches,
    core: &mut Core,
) -> Result<Option<String>, reedline_repl_rs::Error> {
    let action = AudioAction::from_arg_matches(&args)
        .map_err(|e| reedline_repl_rs::Error::UnknownCommand(e.to_string()))?;

    if let Err(e) = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(dispatch(Command::Audio { action }, core))
    }) {
        eprintln!("Error: {}", e);
    }
    Ok(None)
}

fn monitor_handler(
    args: ArgMatches,
    core: &mut Core,
) -> Result<Option<String>, reedline_repl_rs::Error> {
    let target = args
        .get_one::<MonitorTarget>("target")
        .copied()
        .unwrap_or(MonitorTarget::Both);
    let reset = args.get_flag("reset");

    if let Err(e) = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current()
            .block_on(dispatch(Command::Monitor { target, reset }, core))
    }) {
        eprintln!("Error: {}", e);
    }
    Ok(None)
}

fn exit_handler(
    _args: ArgMatches,
    core: &mut Core,
) -> Result<Option<String>, reedline_repl_rs::Error> {
    if let Err(e) = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(dispatch(Command::Exit, core))
    }) {
        eprintln!("Error: {}", e);
    }
    Ok(None)
}

fn wait_handler(
    args: ArgMatches,
    core: &mut Core,
) -> Result<Option<String>, reedline_repl_rs::Error> {
    let seconds = *args.get_one::<u64>("seconds").unwrap();
    if let Err(e) = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(dispatch(Command::Wait { seconds }, core))
    }) {
        eprintln!("Error: {}", e);
    }
    Ok(None)
}

fn run_repl(core: Core, port_name: &str) -> Result<(), reedline_repl_rs::Error> {
    println!("Connected to {} - entering REPL mode", port_name);
    println!("Type 'help' for available commands, 'exit' to quit\n");

    let mut callbacks: CallBackMap<Core, reedline_repl_rs::Error> = CallBackMap::new();
    callbacks.insert("mgmt".to_string(), mgmt_handler);
    callbacks.insert("ui".to_string(), ui_handler);
    callbacks.insert("net".to_string(), net_handler);
    callbacks.insert("hello".to_string(), hello_handler);
    callbacks.insert("circular-ping".to_string(), circular_ping_handler);
    callbacks.insert("audio".to_string(), audio_handler);
    callbacks.insert("monitor".to_string(), monitor_handler);
    callbacks.insert("exit".to_string(), exit_handler);
    callbacks.insert("wait".to_string(), wait_handler);

    let mut repl = Repl::<Core, reedline_repl_rs::Error>::new(core)
        .with_name("ctl")
        .with_version(env!("CARGO_PKG_VERSION"))
        .with_description("Control interface for the link device")
        .with_banner(&format!("Connected to {}", port_name))
        .with_derived::<ReplCli>(callbacks);

    repl.run()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    cli.validate().unwrap_or_else(|e| e.exit());

    let commands = if cli.execute.is_empty() {
        cli.command.into_iter().collect::<Vec<_>>()
    } else {
        cli.execute
    };

    match commands.first() {
        Some(first) => {
            // CLI mode: connect once, run commands in order, exit on the first error.
            let auto_detect_link = can_auto_detect_link(first);
            let (mut core, port_name) = connect(
                cli.port,
                cli.baud,
                auto_detect_link,
                cli.reset,
                cli.drain,
                cli.trace,
            )
            .await?;
            println!("Connected to {} at {} baud", port_name, cli.baud);

            for cmd in commands {
                if let Err(e) = dispatch(cmd, &mut core).await {
                    eprintln!("Error: {}", e);
                    std::process::exit(1);
                }
            }
        }
        None => {
            // REPL mode: connect once, run commands in loop
            let (core, port_name) =
                connect(cli.port, cli.baud, true, cli.reset, cli.drain, cli.trace).await?;
            run_repl(core, &port_name)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_commands_preserve_order_and_quoted_arguments() {
        let cli = Cli::try_parse_from([
            "ctl",
            "--execute",
            "mgmt version set 17",
            "--execute",
            "wait 5",
            "--execute",
            "ui sframe-key get",
            "--execute",
            "net wifi add 'My Network' 'My Password'",
        ])
        .unwrap();
        assert!(matches!(
            cli.execute.as_slice(),
            [
                Command::Mgmt {
                    action: MgmtAction::Version {
                        action: Some(GetSetU8::Set { value: 17 })
                    }
                },
                Command::Wait { seconds: 5 },
                Command::Ui {
                    action: UiAction::SFrameKey {
                        action: Some(GetSetHex::Get)
                    }
                },
                Command::Net {
                    action: NetAction::Wifi {
                        action: Some(WifiAction::Add { ssid, password })
                    }
                }
            ] if ssid == "My Network" && password == "My Password"
        ));
    }

    #[test]
    fn invalid_persistent_commands_are_rejected_before_connecting() {
        for args in [
            vec!["ctl", "--execute", "ui ping", "--execute", "unknown"],
            vec!["ctl", "--execute", "net wifi add 'unterminated"],
            vec!["ctl", "--execute", ""],
            vec!["ctl", "--execute", "ui ping", "ui", "ping"],
        ] {
            assert!(
                Cli::try_parse_from(args)
                    .and_then(|cli| cli.validate())
                    .is_err()
            );
        }
    }

    #[test]
    fn device_id_commands() {
        let cli = Cli::try_parse_from(["ctl", "ui", "device-id", "set", "0x0123abcd"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Ui {
                action: UiAction::DeviceId {
                    action: Some(GetSetNumber::Set { value: 0x0123abcd })
                }
            })
        ));
        // hex digits without 0x must not be guessed to be hex
        assert!(Cli::try_parse_from(["ctl", "ui", "device-id", "set", "0123abcd"]).is_err());
        for args in [
            vec!["ctl", "ui", "device-id"],
            vec!["ctl", "ui", "device-id", "get"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(
                cli.command,
                Some(Command::Ui {
                    action: UiAction::DeviceId {
                        action: None | Some(GetSetNumber::Get)
                    }
                })
            ));
        }
    }

    #[test]
    fn parse_number_decimal_and_hex() {
        for (input, expected) in [
            ("0", 0),
            ("1", 1),
            ("0x1", 1),
            ("00000001", 1),
            ("0x000000000000000000001", 1),
            ("10", 10),
            ("0x10", 16),
            ("0XaBcD", 0xabcd),
            ("18446744073709551615", u64::MAX),
            ("0xffffffffffffffff", u64::MAX),
        ] {
            assert_eq!(parse_number(input), Ok(expected), "{input}");
        }
        for input in [
            "",
            "0x",
            "abcd",
            "-1",
            "+1",
            "0x+1",
            "1.5",
            "18446744073709551616",
            "0x10000000000000000",
        ] {
            assert!(parse_number(input).is_err(), "{input}");
        }
    }

    #[test]
    fn extra_random_commands() {
        let data = "000102030405060708090a0b0c0d0e0f";
        let cli = Cli::try_parse_from(["ctl", "ui", "extra-random", "set", data]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Ui {
                action: UiAction::ExtraRandom {
                    action: Some(GetSetHex::Set { value })
                }
            }) if hex::encode(value) == data
        ));
        assert!(Cli::try_parse_from(["ctl", "ui", "extra-random", "set", &data[1..]]).is_err());
        for args in [
            vec!["ctl", "ui", "extra-random"],
            vec!["ctl", "ui", "extra-random", "get"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(
                cli.command,
                Some(Command::Ui {
                    action: UiAction::ExtraRandom {
                        action: None | Some(GetSetHex::Get)
                    }
                })
            ));
        }
    }

    #[test]
    fn sframe_key_needs_32_hex_digits() {
        let key = "00112233445566778899aabbccddeeFF";
        let cli = Cli::try_parse_from(["ctl", "ui", "sframe-key", "set", key]).unwrap();
        let Some(Command::Ui {
            action:
                UiAction::SFrameKey {
                    action: Some(GetSetHex::Set { value }),
                },
        }) = cli.command
        else {
            panic!("not a set sframe-key command");
        };
        assert_eq!(hex::encode(value), key.to_lowercase());

        for (digits, input) in [
            (0, String::new()),
            (1, "1".into()),
            (31, key[1..].into()),
            (33, format!("{key}0")),
            (34, format!("{key}00")),
        ] {
            let error = parse_16_bytes(&input).unwrap_err();
            assert!(error.contains("exactly 32 hex digits"), "{error}");
            assert!(error.ends_with(&format!("it has {digits}")), "{error}");
        }
        for input in [
            format!("0x{key}"),
            format!("0x{}", &key[2..]),
            key.replace('0', "g"),
            key.replace('0', "\u{e9}"),
            format!("{} ", &key[1..]),
        ] {
            let error = parse_16_bytes(&input).unwrap_err();
            assert!(error.contains("exactly 32 hex digits"), "{error}");
            assert!(error.contains("character"), "{error}");
        }
    }

    #[test]
    fn ntp_server_commands() {
        for server in [
            "time.nist.gov",
            "pool.ntp.org.",
            "localhost",
            "192.0.2.10",
            "2001:db8::1",
            "",
        ] {
            let cli = Cli::try_parse_from(["ctl", "net", "ntp-server", "set", server]).unwrap();
            assert!(matches!(
                cli.command,
                Some(Command::Net {
                    action: NetAction::NtpServer {
                        action: Some(GetSetNtpServer::Set { value })
                    }
                }) if value == server
            ));
        }
        for server in [
            "ntp://time.nist.gov",
            "time.nist.gov:123",
            "[2001:db8::1]",
            "time nist gov",
            "time..gov",
            ".",
            &"a.".repeat(127),
            &"a".repeat(64),
        ] {
            assert!(parse_ntp_server(server).is_err(), "{server}");
        }
        let cli = Cli::try_parse_from(["ctl", "net", "ntp-server", "clear"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Net {
                action: NetAction::NtpServer {
                    action: Some(GetSetNtpServer::Clear)
                }
            })
        ));
        for args in [
            vec!["ctl", "net", "ntp-server"],
            vec!["ctl", "net", "ntp-server", "get"],
        ] {
            assert!(matches!(
                Cli::try_parse_from(args).unwrap().command,
                Some(Command::Net {
                    action: NetAction::NtpServer {
                        action: None | Some(GetSetNtpServer::Get)
                    }
                })
            ));
        }
    }

    #[test]
    fn connection_reset_option() {
        assert!(Cli::try_parse_from(["ctl"]).unwrap().reset);
        assert!(Cli::try_parse_from(["ctl", "--reset=true"]).unwrap().reset);
        assert!(!Cli::try_parse_from(["ctl", "--reset=false"]).unwrap().reset);
        assert!(!Cli::try_parse_from(["ctl"]).unwrap().drain);
        assert!(!Cli::try_parse_from(["ctl", "--drain=false"]).unwrap().drain);
        assert!(Cli::try_parse_from(["ctl", "--drain=true"]).unwrap().drain);

        let cli = Cli::try_parse_from([
            "ctl",
            "--reset=false",
            "--drain=true",
            "--port",
            "/dev/ttyUSB0",
            "ui",
            "sframe-key",
            "get",
        ])
        .unwrap();
        assert!(!cli.reset);
        assert!(cli.drain);
        assert!(matches!(
            cli.command,
            Some(Command::Ui {
                action: UiAction::SFrameKey {
                    action: Some(GetSetHex::Get)
                }
            })
        ));
        assert!(Cli::try_parse_from(["ctl", "--reset=invalid"]).is_err());
        assert!(Cli::try_parse_from(["ctl", "--drain=invalid"]).is_err());
    }

    #[test]
    fn trace_option_and_frame_format() {
        assert!(!Cli::try_parse_from(["ctl"]).unwrap().trace);
        assert!(
            Cli::try_parse_from(["ctl", "--trace", "mgmt", "ping"])
                .unwrap()
                .trace
        );
        assert_eq!(
            format_frame(link::MgmtToCtl::Pong.into(), b"hello"),
            "[TRACE] Pong (0x0010) len=5 68656c6c6f"
        );
        assert_eq!(
            format_frame(link::MgmtToCtl::Ack.into(), &[]),
            "[TRACE] Ack (0x0013) len=0"
        );
    }

    #[test]
    fn monitor_reset_is_independent_of_connection_reset() {
        let cli =
            Cli::try_parse_from(["ctl", "--reset=false", "monitor", "ui", "--reset"]).unwrap();
        assert!(!cli.reset);
        assert!(matches!(
            cli.command,
            Some(Command::Monitor { reset: true, .. })
        ));
    }
}

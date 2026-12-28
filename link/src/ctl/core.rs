//! Core CTL functionality, async-first and generic over port type.
//!
//! This module provides `CtlCore<P>`, which implements all CTL operations
//! as async methods, working with any type implementing `CtlPort`.

extern crate alloc;

use alloc::format;
use alloc::string::String;

use crate::shared::protocol_config::retries::MAX_TLV_SKIP;
use crate::shared::timing::reset::ESP32_RESET_HOLD_MS;
use crate::shared::tlv::{buffer, tunnel};
use crate::shared::{
    AdjDirection, CtlToMgmt, CtlToNet, CtlToUi, HEADER_SIZE, MAX_VALUE_SIZE, MgmtToCtl,
    NetLoopbackMode, NetToCtl, SYNC_WORD, StackInfo, Tlv, UiAudioReceivedPath, UiLoopbackMode,
    UiToCtl, WifiSsid, encode_header_bytes,
};

use super::port::CtlPort;

// ============================================================================
// Error Types
// ============================================================================

/// Errors from CTL operations.
#[derive(Debug)]
pub enum CtlError {
    /// Port I/O error (formatted as string for cross-platform compatibility).
    Port(String),

    /// Received an invalid TLV type.
    InvalidType(u16),

    /// TLV value too long.
    TooLong,

    /// Unexpected end of stream.
    UnexpectedEof,

    /// Received unexpected TLV type (expected vs actual).
    UnexpectedResponse {
        expected: &'static str,
        actual: String,
    },

    /// Data mismatch (e.g., ping/pong data doesn't match).
    DataMismatch,

    /// Invalid response length.
    InvalidLength { expected: usize, actual: usize },

    /// Device returned an error.
    DeviceError(String),

    /// Invalid UTF-8 in response.
    InvalidUtf8,

    /// Invalid data format (deserialization failed).
    InvalidData,

    /// Timeout waiting for response.
    Timeout,
}

pub enum MonitorEvent {
    UiLog(String),
    NetData(Vec<u8>),
}

impl core::fmt::Display for CtlError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            CtlError::Port(e) => write!(f, "port error: {}", e),
            CtlError::InvalidType(t) => write!(f, "invalid TLV type: 0x{:04x}", t),
            CtlError::TooLong => write!(f, "TLV value too long"),
            CtlError::UnexpectedEof => write!(f, "unexpected end of stream"),
            CtlError::UnexpectedResponse { expected, actual } => {
                write!(
                    f,
                    "unexpected response: expected {}, got {}",
                    expected, actual
                )
            }
            CtlError::DataMismatch => write!(f, "data mismatch"),
            CtlError::InvalidLength { expected, actual } => {
                write!(
                    f,
                    "invalid response length: expected {}, got {}",
                    expected, actual
                )
            }
            CtlError::DeviceError(e) => write!(f, "device error: {}", e),
            CtlError::InvalidUtf8 => write!(f, "invalid UTF-8 in response"),
            CtlError::InvalidData => write!(f, "invalid data format"),
            CtlError::Timeout => write!(f, "timeout"),
        }
    }
}

impl CtlError {
    /// Returns true if this error represents a timeout.
    pub fn is_timeout(&self) -> bool {
        match self {
            CtlError::Timeout => true,
            CtlError::Port(msg) => msg.contains("TimedOut") || msg.contains("timeout"),
            _ => false,
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for CtlError {}

// ============================================================================
// CtlCore
// ============================================================================

/// Callback invoked with the raw type and value of each frame received from MGMT.
pub type FrameTrace = fn(tlv_type: u16, value: &[u8]);

/// The core CTL controller, generic over port type.
///
/// This struct provides async methods for communicating with MGMT, UI, and NET
/// chips via the TLV protocol. It works with any type implementing `CtlPort`.
pub struct CtlCore<P: CtlPort> {
    port: Option<P>,
    frame_trace: Option<FrameTrace>,
    mgmt_buffer: Vec<u8>,
    ui_buffer: Vec<u8>,
    net_buffer: Vec<u8>,
}

impl<P: CtlPort> CtlCore<P> {
    /// Create a new CtlCore wrapping the given port.
    pub fn new(port: P) -> Self {
        Self {
            port: Some(port),
            frame_trace: None,
            mgmt_buffer: Vec::new(),
            ui_buffer: Vec::new(),
            net_buffer: Vec::new(),
        }
    }

    /// Set a callback to observe every frame parsed from the MGMT stream.
    ///
    /// Tunneled UI/NET data is reported as the outer `FromUi`/`FromNet` frames.
    pub fn set_frame_trace(&mut self, trace: Option<FrameTrace>) {
        self.frame_trace = trace;
    }

    fn trace_frame<T: Into<u16> + Copy>(&self, tlv: &Tlv<T>) {
        if let Some(trace) = self.frame_trace {
            trace(tlv.tlv_type.into(), &tlv.value);
        }
    }

    /// Get a reference to the underlying port.
    ///
    /// # Panics
    /// Panics if the port has been taken via `take_port()`.
    pub fn port_ref(&self) -> &P {
        self.port.as_ref().expect("port has been taken")
    }

    /// Get a mutable reference to the underlying port.
    ///
    /// # Panics
    /// Panics if the port has been taken via `take_port()`.
    pub fn port_mut(&mut self) -> &mut P {
        self.port.as_mut().expect("port has been taken")
    }

    /// Consume the CtlCore and return the underlying port.
    ///
    /// # Panics
    /// Panics if the port has been taken via `take_port()`.
    pub fn into_inner(self) -> P {
        self.port.expect("port has been taken")
    }

    /// Temporarily take the port out for exclusive use (e.g., for flashing).
    ///
    /// The port must be returned via `put_port()` before using any other CtlCore methods.
    ///
    /// # Panics
    /// Panics if the port has already been taken.
    pub fn take_port(&mut self) -> P {
        self.port.take().expect("port has already been taken")
    }

    /// Return a previously taken port.
    ///
    /// # Panics
    /// Panics if a port is already present (wasn't taken, or was returned twice).
    pub fn put_port(&mut self, port: P) {
        if self.port.is_some() {
            panic!("port is already present");
        }
        self.port = Some(port);
    }

    // ========================================================================
    // Low-level TLV operations
    // ========================================================================

    /// Drain any pending data from buffers.
    ///
    /// This clears both the internal TLV buffers and the port's read buffer.
    pub fn drain(&mut self) {
        self.mgmt_buffer.clear();
        self.ui_buffer.clear();
        self.net_buffer.clear();
        self.port_mut().clear_buffer();
    }

    /// Read a TLV from the MGMT stream using buffered parsing.
    async fn read_tlv<T: TryFrom<u16> + Into<u16> + Copy>(
        &mut self,
    ) -> Result<Option<Tlv<T>>, CtlError> {
        loop {
            if let Some(tlv) = Self::try_parse_tlv_from_buffer::<T>(&mut self.mgmt_buffer)? {
                self.trace_frame(&tlv);
                return Ok(Some(tlv));
            }

            let mut chunk = [0u8; 256];
            let n = match self.port_mut().read(&mut chunk).await {
                Ok(n) => n,
                Err(e) if P::is_timeout(&e) => return Ok(None),
                Err(e) => return Err(CtlError::Port(format!("{:?}", e))),
            };
            if n == 0 {
                return Ok(None);
            }

            let _ = self.mgmt_buffer.extend_from_slice(&chunk[..n]);
        }
    }

    /// Read a TLV from the MGMT stream while tolerating malformed packets.
    ///
    /// Invalid TLV types and oversized packets are skipped byte-by-byte until a
    /// valid sync word and packet are found.
    async fn read_tlv_lossy<T: TryFrom<u16> + Into<u16> + Copy>(
        &mut self,
    ) -> Result<Option<Tlv<T>>, CtlError> {
        loop {
            if let Some(tlv) = Self::try_parse_tlv_from_buffer_lossy::<T>(&mut self.mgmt_buffer)? {
                self.trace_frame(&tlv);
                return Ok(Some(tlv));
            }

            let mut chunk = [0u8; 256];
            let n = match self.port_mut().read(&mut chunk).await {
                Ok(n) => n,
                Err(e) if P::is_timeout(&e) => return Ok(None),
                Err(e) => return Err(CtlError::Port(format!("{:?}", e))),
            };
            if n == 0 {
                return Ok(None);
            }

            let _ = self.mgmt_buffer.extend_from_slice(&chunk[..n]);
        }
    }

    /// Write a TLV to the port with sync word prefix.
    async fn write_tlv<T: Into<u16> + Copy>(
        &mut self,
        tlv_type: T,
        value: &[u8],
    ) -> Result<(), CtlError> {
        let type_val: u16 = tlv_type.into();

        // Build the complete packet
        let total_len = SYNC_WORD.len() + HEADER_SIZE + value.len();
        let mut buf = Vec::new();
        let _ = buf.extend_from_slice(&SYNC_WORD);
        let _ = buf.extend_from_slice(&encode_header_bytes(type_val, value.len()));
        let _ = buf.extend_from_slice(value);

        debug_assert_eq!(buf.len(), total_len);

        self.port_mut()
            .write_all(&buf)
            .await
            .map_err(|e| CtlError::Port(format!("{:?}", e)))?;
        self.port_mut()
            .flush()
            .await
            .map_err(|e| CtlError::Port(format!("{:?}", e)))?;

        Ok(())
    }

    /// Write a tunneled TLV to UI through MGMT.
    async fn write_tlv_ui(&mut self, tlv_type: CtlToUi, value: &[u8]) -> Result<(), CtlError> {
        let inner = tunnel::encode_nested(tlv_type, value);
        self.write_tlv(CtlToMgmt::ToUi, &inner).await
    }

    /// Write a tunneled TLV to NET through MGMT.
    async fn write_tlv_net(&mut self, tlv_type: CtlToNet, value: &[u8]) -> Result<(), CtlError> {
        let inner = tunnel::encode_nested(tlv_type, value);
        self.write_tlv(CtlToMgmt::ToNet, &inner).await
    }

    /// Read a TLV from MGMT, skipping tunneled messages.
    ///
    /// Tunneled data (FromUi/FromNet) is appended to stream buffers for later parsing.
    /// Limited to MAX_TLV_SKIP tunneled messages to prevent infinite looping when
    /// NET/UI data arrives faster than it can be processed (especially in WASM).
    async fn read_tlv_mgmt(&mut self) -> Result<Tlv<MgmtToCtl>, CtlError> {
        for _ in 0..MAX_TLV_SKIP {
            let tlv = self
                .read_tlv::<MgmtToCtl>()
                .await?
                .ok_or(CtlError::UnexpectedEof)?;
            match tlv.tlv_type {
                MgmtToCtl::FromUi => {
                    // Append to UI stream buffer
                    let _ = self.ui_buffer.extend_from_slice(&tlv.value);
                    continue;
                }
                MgmtToCtl::FromNet => {
                    // Append to NET stream buffer
                    let _ = self.net_buffer.extend_from_slice(&tlv.value);
                    continue;
                }
                _ => return Ok(tlv),
            }
        }
        Err(CtlError::Timeout)
    }

    /// Read a TLV from UI tunnel stream.
    ///
    /// The UI tunnel data is treated as a byte stream - TLVs may span multiple
    /// FromUi messages. This method scans for sync words and parses complete TLVs.
    async fn read_tlv_ui(&mut self) -> Result<Tlv<UiToCtl>, CtlError> {
        loop {
            // Try to parse a TLV from the buffer
            if let Some(tlv) = Self::try_parse_tlv_from_buffer::<UiToCtl>(&mut self.ui_buffer)? {
                return Ok(tlv);
            }

            // Need more data - read from wire
            let tlv = self
                .read_tlv::<MgmtToCtl>()
                .await?
                .ok_or(CtlError::UnexpectedEof)?;
            match tlv.tlv_type {
                MgmtToCtl::FromUi => {
                    // Append to UI stream buffer
                    let _ = self.ui_buffer.extend_from_slice(&tlv.value);
                }
                MgmtToCtl::FromNet => {
                    // Append to NET stream buffer
                    let _ = self.net_buffer.extend_from_slice(&tlv.value);
                }
                _ => {
                    // Skip MGMT-level messages (Pong, StackInfo, etc.)
                }
            }
        }
    }

    /// Read a TLV from UI tunnel, skipping Log messages.
    async fn read_tlv_ui_skip_log(&mut self) -> Result<Tlv<UiToCtl>, CtlError> {
        loop {
            let tlv = self.read_tlv_ui().await?;
            if tlv.tlv_type != UiToCtl::Log {
                return Ok(tlv);
            }
            // Skip log messages
        }
    }

    /// Read a TLV from NET tunnel stream.
    ///
    /// The NET tunnel data is treated as a byte stream - TLVs may span multiple
    /// FromNet messages, and non-TLV data (like raw log output) is discarded.
    async fn read_tlv_net(&mut self) -> Result<Tlv<NetToCtl>, CtlError> {
        loop {
            // Try to parse a TLV from the buffer
            if let Some(tlv) = Self::try_parse_tlv_from_buffer::<NetToCtl>(&mut self.net_buffer)? {
                return Ok(tlv);
            }

            // Need more data - read from wire
            let tlv = self
                .read_tlv::<MgmtToCtl>()
                .await?
                .ok_or(CtlError::UnexpectedEof)?;
            match tlv.tlv_type {
                MgmtToCtl::FromNet => {
                    let _ = self.net_buffer.extend_from_slice(&tlv.value);
                }
                MgmtToCtl::FromUi => {
                    let _ = self.ui_buffer.extend_from_slice(&tlv.value);
                }
                _ => {
                    // Skip MGMT-level messages (Pong, StackInfo, etc.)
                }
            }
        }
    }

    /// Try to parse a TLV from a stream buffer.
    ///
    /// Scans for sync word, discarding any non-TLV data (like raw log output).
    /// Returns `Ok(Some(tlv))` if a complete TLV was parsed and consumed from the buffer.
    /// Returns `Ok(None)` if more data is needed.
    /// Returns `Err` on parse errors (invalid type, etc.).
    fn try_parse_tlv_from_buffer<T: TryFrom<u16>>(
        buffer: &mut Vec<u8>,
    ) -> Result<Option<Tlv<T>>, CtlError> {
        // Try to parse using shared buffer utilities
        match buffer::try_parse_from_buffer(buffer) {
            Ok(Some((tlv, consumed))) => {
                // Consume the parsed TLV from buffer
                buffer.copy_within(consumed.., 0);
                buffer.truncate(buffer.len() - consumed);
                Ok(Some(tlv))
            }
            Ok(None) => {
                // No complete TLV yet - check if we should discard garbage
                if let Some(sync_pos) = buffer::find_sync_word(buffer) {
                    // Sync word found - discard garbage before it
                    if sync_pos > 0 {
                        buffer.copy_within(sync_pos.., 0);
                        buffer.truncate(buffer.len() - sync_pos);
                    }
                } else {
                    // No sync word - keep last 3 bytes (partial sync match possible)
                    let keep = buffer.len().min(SYNC_WORD.len() - 1);
                    let start = buffer.len() - keep;
                    buffer.copy_within(start.., 0);
                    buffer.truncate(keep);
                }
                Ok(None)
            }
            Err(buffer::ParseError::InvalidType(raw_type)) => Err(CtlError::InvalidType(raw_type)),
            Err(buffer::ParseError::TooLong) => {
                // Invalid length - discard one byte and retry next time
                buffer.copy_within(1.., 0);
                buffer.truncate(buffer.len() - 1);
                Ok(None)
            }
        }
    }

    /// Try to parse a TLV from a stream buffer while tolerating malformed data.
    fn try_parse_tlv_from_buffer_lossy<T: TryFrom<u16>>(
        buffer: &mut Vec<u8>,
    ) -> Result<Option<Tlv<T>>, CtlError> {
        loop {
            match buffer::try_parse_from_buffer(buffer) {
                Ok(Some((tlv, consumed))) => {
                    buffer.copy_within(consumed.., 0);
                    buffer.truncate(buffer.len() - consumed);
                    return Ok(Some(tlv));
                }
                Ok(None) => {
                    if let Some(sync_pos) = buffer::find_sync_word(buffer) {
                        if sync_pos > 0 {
                            buffer.copy_within(sync_pos.., 0);
                            buffer.truncate(buffer.len() - sync_pos);
                        }
                    } else {
                        let keep = buffer.len().min(SYNC_WORD.len() - 1);
                        let start = buffer.len() - keep;
                        buffer.copy_within(start.., 0);
                        buffer.truncate(keep);
                    }
                    return Ok(None);
                }
                Err(buffer::ParseError::InvalidType(_)) | Err(buffer::ParseError::TooLong) => {
                    if buffer.is_empty() {
                        return Ok(None);
                    }
                    buffer.copy_within(1.., 0);
                    buffer.truncate(buffer.len() - 1);
                }
            }
        }
    }

    // ========================================================================
    // MGMT operations
    // ========================================================================

    /// Initialize DTR/RTS to known good state after opening the serial port.
    ///
    /// On EV16 hardware: DTR→NRST (high=reset), RTS→BOOT0 (high=bootloader).
    /// Setting both low ensures the MGMT chip is running in normal mode.
    /// Waits 100ms for the chip to stabilize after deasserting reset.
    pub async fn init_port<D, F>(&mut self, delay_ms: D)
    where
        D: Fn(u64) -> F,
        F: core::future::Future<Output = ()>,
    {
        let _ = self.port_mut().write_rts(false).await;
        delay_ms(50).await;
        let _ = self.port_mut().write_dtr(false).await;
        delay_ms(200).await;
    }

    /// Send Hello handshake to detect if a valid device is connected.
    ///
    /// Returns true if the device responds correctly with challenge XOR'd with b"LINK".
    ///
    /// Uses `read_tlv()` which scans for sync words byte-by-byte, making it robust
    /// against misaligned data (e.g. NET boot spam that arrives before the first TLV).
    pub async fn hello(&mut self, challenge: &[u8; 4]) -> bool {
        const MAGIC: &[u8; 4] = b"LINK";

        let expected_value: [u8; 4] = [
            challenge[0] ^ MAGIC[0],
            challenge[1] ^ MAGIC[1],
            challenge[2] ^ MAGIC[2],
            challenge[3] ^ MAGIC[3],
        ];

        // Send the Hello request
        if self.write_tlv(CtlToMgmt::Hello, challenge).await.is_err() {
            return false;
        }

        // Read TLV frames using sync word scanning, skipping non-Hello ones
        for _ in 0..MAX_TLV_SKIP {
            match self.read_tlv::<MgmtToCtl>().await {
                Ok(Some(tlv)) => {
                    if tlv.tlv_type == MgmtToCtl::Hello && tlv.value.len() == 4 {
                        return tlv.value.as_slice() == expected_value;
                    }
                    // Skip non-Hello TLVs (e.g. FromNet boot spam)
                }
                Ok(None) | Err(_) => return false,
            }
        }

        false // Too many non-Hello TLVs
    }

    /// Wait for MGMT to be ready by repeatedly trying hello() with short timeouts.
    ///
    /// This is useful after resetting MGMT (e.g., after a baud rate change that
    /// reopens the serial port). Instead of blindly waiting, we actively probe
    /// until MGMT responds or we hit the retry limit.
    ///
    /// Returns true if MGMT responded, false if all retries exhausted.
    pub async fn wait_for_mgmt_ready(&mut self, max_attempts: usize) -> bool
    where
        P: crate::ctl::SetTimeout,
    {
        // Clear any stale data from previous operations
        self.drain();

        // Save the original timeout so we can restore it when done.
        let original_timeout = self.port.as_ref().map(|p| p.timeout());

        // Set timeout for hello attempts - longer than bootloader timeout since
        // MGMT firmware may take a moment to respond after reset
        if let Some(port) = &mut self.port {
            let _ = port.set_timeout(std::time::Duration::from_millis(500));
        }

        for attempt in 1..=max_attempts {
            // Use different challenge each time to avoid matching stale responses
            // within this call (across calls, the drain above handles stale data)
            let attempt_byte = attempt as u8;
            let challenge = [
                attempt_byte,
                !attempt_byte,
                attempt_byte.wrapping_add(1),
                !attempt_byte.wrapping_add(1),
            ];

            if self.hello(&challenge).await {
                // Success! Restore original timeout and return
                if let (Some(port), Some(timeout)) = (&mut self.port, original_timeout) {
                    let _ = port.set_timeout(timeout);
                }
                return true;
            }

            // hello() already has timeout built in, no need for additional delay
        }

        // All attempts failed, restore original timeout
        if let (Some(port), Some(timeout)) = (&mut self.port, original_timeout) {
            let _ = port.set_timeout(timeout);
        }
        false
    }

    /// Wait for the NET chip to be ready by sending pings until one succeeds.
    ///
    /// The NET chip (ESP32-S3) takes several seconds to boot after MGMT releases
    /// it from reset. If WiFi credentials are stored, it may block during WiFi
    /// connection. This method sends multiple pings with short timeouts until
    /// one succeeds or the total timeout expires.
    ///
    /// Returns `true` if NET responded, `false` if timeout expired.
    pub async fn wait_for_net_ready(&mut self, timeout_secs: u64) -> bool
    where
        P: crate::ctl::SetTimeout,
    {
        const PING_TIMEOUT_MS: u64 = 200;

        let original_timeout = self.port.as_ref().map(|p| p.timeout());
        let max_attempts = (timeout_secs * 1000 / PING_TIMEOUT_MS).max(1);

        if let Some(port) = &mut self.port {
            let _ = port.set_timeout(core::time::Duration::from_millis(PING_TIMEOUT_MS));
        }

        for _ in 0..max_attempts {
            // Clear buffers and drain stale data before each attempt
            self.ui_buffer.clear();
            self.net_buffer.clear();
            self.port_mut().drain_port().await;

            if self.net_ping(b"ready").await.is_ok() {
                if let (Some(port), Some(timeout)) = (&mut self.port, original_timeout) {
                    let _ = port.set_timeout(timeout);
                }
                return true;
            }
        }

        if let (Some(port), Some(timeout)) = (&mut self.port, original_timeout) {
            let _ = port.set_timeout(timeout);
        }
        false
    }

    /// Ping the MGMT chip.
    pub async fn mgmt_ping(&mut self, data: &[u8]) -> Result<(), CtlError> {
        self.write_tlv(CtlToMgmt::Ping, data).await?;
        let tlv = self.read_tlv_mgmt().await?;
        if tlv.tlv_type != MgmtToCtl::Pong {
            return Err(CtlError::UnexpectedResponse {
                expected: "Pong",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.as_slice() != data {
            return Err(CtlError::DataMismatch);
        }
        Ok(())
    }

    /// Get MGMT chip stack usage information.
    pub async fn mgmt_get_stack_info(&mut self) -> Result<StackInfo, CtlError> {
        self.write_tlv(CtlToMgmt::GetStackInfo, &[]).await?;
        let tlv = self.read_tlv_mgmt().await?;
        if tlv.tlv_type != MgmtToCtl::StackInfo {
            return Err(CtlError::UnexpectedResponse {
                expected: "StackInfo",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        StackInfo::from_bytes(&tlv.value).ok_or(CtlError::InvalidData)
    }

    /// Get the MGMT board version from the DATA0 option byte.
    pub async fn mgmt_get_board_version(&mut self) -> Result<u8, CtlError> {
        self.write_tlv(CtlToMgmt::GetBoardVersion, &[]).await?;
        let tlv = self.read_tlv_mgmt().await?;
        if tlv.tlv_type != MgmtToCtl::BoardVersion {
            return Err(CtlError::UnexpectedResponse {
                expected: "BoardVersion",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.len() != 1 {
            return Err(CtlError::InvalidLength {
                expected: 1,
                actual: tlv.value.len(),
            });
        }
        Ok(tlv.value[0])
    }

    /// Repaint the MGMT chip stack for future measurement.
    pub async fn mgmt_repaint_stack(&mut self) -> Result<(), CtlError> {
        self.write_tlv(CtlToMgmt::RepaintStack, &[]).await?;
        let tlv = self.read_tlv_mgmt().await?;
        if tlv.tlv_type != MgmtToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Set the UI UART baud rate on the MGMT chip.
    ///
    /// This changes the baud rate between MGMT and UI chips.
    /// The MGMT chip changes both TX and RX baud rates unilaterally.
    pub async fn set_ui_baud_rate(&mut self, baud_rate: u32) -> Result<(), CtlError> {
        self.write_tlv(CtlToMgmt::SetUiBaudRate, &baud_rate.to_be_bytes())
            .await?;
        let tlv = self.read_tlv_mgmt().await?;
        if tlv.tlv_type != MgmtToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Write a raw TLV to the MGMT connection.
    pub async fn write_tlv_raw(
        &mut self,
        tlv_type: CtlToMgmt,
        value: &[u8],
    ) -> Result<(), CtlError> {
        self.write_tlv(tlv_type, value).await
    }

    /// Read a raw TLV from the MGMT connection.
    pub async fn read_tlv_raw(&mut self) -> Result<Option<Tlv<MgmtToCtl>>, CtlError> {
        self.read_tlv().await
    }

    /// Read a raw TLV from the MGMT connection, skipping malformed packets.
    pub async fn read_tlv_raw_lossy(&mut self) -> Result<Option<Tlv<MgmtToCtl>>, CtlError> {
        self.read_tlv_lossy().await
    }

    // ========================================================================
    // UI operations
    // ========================================================================

    /// Ping the UI chip through the MGMT tunnel.
    pub async fn ui_ping(&mut self, data: &[u8]) -> Result<(), CtlError> {
        self.write_tlv_ui(CtlToUi::Ping, data).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::Pong {
            return Err(CtlError::UnexpectedResponse {
                expected: "Pong",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.as_slice() != data {
            return Err(CtlError::DataMismatch);
        }
        Ok(())
    }

    /// Ping the UI chip, skipping everything received before the matching pong.
    ///
    /// Unlike `ui_ping`, late replies to earlier pings are discarded, so none are
    /// left to be mistaken for the reply to the next command. This has no overall
    /// time limit: UI logs keep restarting the port's read timeout, so the caller
    /// must apply one.
    pub async fn ui_ping_sync(&mut self, data: &[u8]) -> Result<(), CtlError> {
        self.write_tlv_ui(CtlToUi::Ping, data).await?;
        loop {
            let tlv = self.read_tlv_ui().await?;
            if tlv.tlv_type == UiToCtl::Pong && tlv.value.as_slice() == data {
                return Ok(());
            }
        }
    }

    pub async fn ping_ui_until_pong(&mut self) -> Result<(), CtlError> {
        let ping_data = b"hello";
        // Need to wait for net to stop dumping logs
        for i in 0..10 {
            println!("Pinging UI until Pong {}/10", i + 1);
            match self.ui_ping(ping_data).await {
                Ok(()) => {
                    return Ok(());
                }
                Err(err) => {
                    println!("Ping failed {err}");
                    continue;
                }
            }
        }

        Err(CtlError::Timeout)
    }

    /// Get the version stored in UI chip EEPROM.
    pub async fn get_version(&mut self) -> Result<u32, CtlError> {
        self.write_tlv_ui(CtlToUi::GetVersion, &[]).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::Version {
            return Err(CtlError::UnexpectedResponse {
                expected: "Version",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.len() != 4 {
            return Err(CtlError::InvalidLength {
                expected: 4,
                actual: tlv.value.len(),
            });
        }
        Ok(u32::from_be_bytes([
            tlv.value[0],
            tlv.value[1],
            tlv.value[2],
            tlv.value[3],
        ]))
    }

    /// Set the version stored in UI chip EEPROM.
    pub async fn set_version(&mut self, version: u32) -> Result<(), CtlError> {
        self.write_tlv_ui(CtlToUi::SetVersion, &version.to_be_bytes())
            .await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get the SFrame key stored in UI chip EEPROM.
    pub async fn get_sframe_key(&mut self) -> Result<[u8; 16], CtlError> {
        self.write_tlv_ui(CtlToUi::GetSFrameKey, &[]).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::SFrameKey {
            return Err(CtlError::UnexpectedResponse {
                expected: "SFrameKey",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.len() != 16 {
            return Err(CtlError::InvalidLength {
                expected: 16,
                actual: tlv.value.len(),
            });
        }
        let mut key = [0u8; 16];
        key.copy_from_slice(&tlv.value);
        Ok(key)
    }

    /// Set the SFrame key stored in UI chip EEPROM.
    ///
    /// The key must be exactly 16 bytes. Returns `InvalidLength` if not.
    pub async fn set_sframe_key(&mut self, key: &[u8]) -> Result<(), CtlError> {
        if key.len() != 16 {
            return Err(CtlError::InvalidLength {
                expected: 16,
                actual: key.len(),
            });
        }
        self.write_tlv_ui(CtlToUi::SetSFrameKey, key).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get the device ID stored in UI chip EEPROM.
    pub async fn get_device_id(&mut self) -> Result<[u8; 4], CtlError> {
        self.write_tlv_ui(CtlToUi::GetDeviceId, &[]).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type == UiToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != UiToCtl::DeviceId {
            return Err(CtlError::UnexpectedResponse {
                expected: "DeviceId",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        <[u8; 4]>::try_from(tlv.value.as_slice()).map_err(|_| CtlError::InvalidLength {
            expected: 4,
            actual: tlv.value.len(),
        })
    }

    /// Set the device ID stored in UI chip EEPROM.
    ///
    /// The device ID must be exactly 4 bytes. Returns `InvalidLength` if not.
    pub async fn set_device_id(&mut self, device_id: &[u8]) -> Result<(), CtlError> {
        if device_id.len() != 4 {
            return Err(CtlError::InvalidLength {
                expected: 4,
                actual: device_id.len(),
            });
        }
        self.write_tlv_ui(CtlToUi::SetDeviceId, device_id).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type == UiToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != UiToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get the extra random data stored in UI chip EEPROM.
    pub async fn get_extra_random(&mut self) -> Result<[u8; 16], CtlError> {
        self.write_tlv_ui(CtlToUi::GetExtraRandom, &[]).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type == UiToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != UiToCtl::ExtraRandom {
            return Err(CtlError::UnexpectedResponse {
                expected: "ExtraRandom",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        <[u8; 16]>::try_from(tlv.value.as_slice()).map_err(|_| CtlError::InvalidLength {
            expected: 16,
            actual: tlv.value.len(),
        })
    }

    /// Set the extra random data stored in UI chip EEPROM.
    pub async fn set_extra_random(&mut self, data: &[u8; 16]) -> Result<(), CtlError> {
        self.write_tlv_ui(CtlToUi::SetExtraRandom, data).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type == UiToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != UiToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Set UI chip loopback mode.
    pub async fn ui_set_loopback(&mut self, mode: UiLoopbackMode) -> Result<(), CtlError> {
        self.write_tlv_ui(CtlToUi::SetLoopback, &[mode as u8])
            .await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type == UiToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != UiToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get UI chip loopback mode.
    pub async fn ui_get_loopback(&mut self) -> Result<UiLoopbackMode, CtlError> {
        self.write_tlv_ui(CtlToUi::GetLoopback, &[]).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::Loopback {
            return Err(CtlError::UnexpectedResponse {
                expected: "Loopback",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        let mode_byte = tlv.value.first().copied().unwrap_or(0);
        Ok(UiLoopbackMode::try_from(mode_byte).unwrap_or(UiLoopbackMode::Off))
    }

    /// Send a blaster payload to the UI chip and wait for an acknowledgment.
    pub async fn ui_blaster_send(&mut self, payload: &[u8]) -> Result<(), CtlError> {
        if payload.len() > MAX_VALUE_SIZE {
            return Err(CtlError::TooLong);
        }

        self.write_tlv_ui(CtlToUi::BlasterSend, payload).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type == UiToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != UiToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get UI chip stack usage information.
    pub async fn ui_get_stack_info(&mut self) -> Result<StackInfo, CtlError> {
        self.write_tlv_ui(CtlToUi::GetStackInfo, &[]).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type == UiToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != UiToCtl::StackInfo {
            return Err(CtlError::UnexpectedResponse {
                expected: "StackInfo",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        StackInfo::from_bytes(&tlv.value).ok_or(CtlError::InvalidData)
    }

    /// Repaint the UI chip stack for future measurement.
    pub async fn ui_repaint_stack(&mut self) -> Result<(), CtlError> {
        self.write_tlv_ui(CtlToUi::RepaintStack, &[]).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type == UiToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != UiToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get UI chip logs enabled state.
    pub async fn ui_get_logs_enabled(&mut self) -> Result<bool, CtlError> {
        self.write_tlv_ui(CtlToUi::GetLogsEnabled, &[]).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::LogsEnabled {
            return Err(CtlError::UnexpectedResponse {
                expected: "LogsEnabled",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        let enabled = tlv.value.first().copied().unwrap_or(0);
        Ok(enabled != 0)
    }

    /// Set UI chip logs enabled state.
    pub async fn ui_set_logs_enabled(&mut self, enabled: bool) -> Result<(), CtlError> {
        self.write_tlv_ui(CtlToUi::SetLogsEnabled, &[enabled as u8])
            .await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Clear all UI chip stored configuration.
    pub async fn ui_clear_storage(&mut self) -> Result<(), CtlError> {
        self.write_tlv_ui(CtlToUi::ClearStorage, &[]).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type == UiToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != UiToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get UI chip output volume.
    pub async fn ui_get_volume(&mut self) -> Result<u8, CtlError> {
        self.write_tlv_ui(CtlToUi::GetVolume, &[]).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::Volume {
            return Err(CtlError::UnexpectedResponse {
                expected: "Volume",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.len() != 1 {
            return Err(CtlError::InvalidLength {
                expected: 1,
                actual: tlv.value.len(),
            });
        }
        Ok(tlv.value[0])
    }

    /// Set UI chip output volume.
    pub async fn ui_set_volume(&mut self, volume: u8) -> Result<u8, CtlError> {
        self.write_tlv_ui(CtlToUi::SetVolume, &[volume]).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::Volume {
            return Err(CtlError::UnexpectedResponse {
                expected: "Volume",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.len() != 1 {
            return Err(CtlError::InvalidLength {
                expected: 1,
                actual: tlv.value.len(),
            });
        }
        Ok(tlv.value[0])
    }

    /// Adjust UI chip output volume and return the updated value.
    pub async fn ui_adjust_volume(
        &mut self,
        direction: AdjDirection,
        amount: u8,
    ) -> Result<u8, CtlError> {
        self.write_tlv_ui(CtlToUi::AdjVolume, &[direction as u8, amount])
            .await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::Volume {
            return Err(CtlError::UnexpectedResponse {
                expected: "Volume",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.len() != 1 {
            return Err(CtlError::InvalidLength {
                expected: 1,
                actual: tlv.value.len(),
            });
        }
        Ok(tlv.value[0])
    }

    /// Get UI chip microphone preamp level.
    pub async fn ui_get_mic_preamp(&mut self) -> Result<u8, CtlError> {
        self.write_tlv_ui(CtlToUi::GetMicPreamp, &[]).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::MicPreamp {
            return Err(CtlError::UnexpectedResponse {
                expected: "MicPreamp",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.len() != 1 {
            return Err(CtlError::InvalidLength {
                expected: 1,
                actual: tlv.value.len(),
            });
        }
        Ok(tlv.value[0])
    }

    /// Set UI chip microphone preamp level.
    pub async fn ui_set_mic_preamp(&mut self, preamp: u8) -> Result<u8, CtlError> {
        self.write_tlv_ui(CtlToUi::SetMicPreamp, &[preamp]).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::MicPreamp {
            return Err(CtlError::UnexpectedResponse {
                expected: "MicPreamp",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.len() != 1 {
            return Err(CtlError::InvalidLength {
                expected: 1,
                actual: tlv.value.len(),
            });
        }
        Ok(tlv.value[0])
    }

    /// Adjust UI chip microphone preamp level and return the updated value.
    pub async fn ui_adjust_mic_preamp(
        &mut self,
        direction: AdjDirection,
        amount: u8,
    ) -> Result<u8, CtlError> {
        self.write_tlv_ui(CtlToUi::AdjMicPreamp, &[direction as u8, amount])
            .await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::MicPreamp {
            return Err(CtlError::UnexpectedResponse {
                expected: "MicPreamp",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.len() != 1 {
            return Err(CtlError::InvalidLength {
                expected: 1,
                actual: tlv.value.len(),
            });
        }
        Ok(tlv.value[0])
    }

    /// Get UI chip audio transmit mode.
    pub async fn ui_get_audio_transmit_mode(
        &mut self,
    ) -> Result<crate::shared::AudioTransmitMode, CtlError> {
        self.write_tlv_ui(CtlToUi::GetAudioTransmitMode, &[])
            .await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::AudioTransmitMode {
            return Err(CtlError::UnexpectedResponse {
                expected: "AudioTransmitMode",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.is_empty() {
            return Err(CtlError::UnexpectedResponse {
                expected: "AudioTransmitMode value",
                actual: "empty".to_string(),
            });
        }
        crate::shared::AudioTransmitMode::try_from(tlv.value[0]).map_err(|_| {
            CtlError::UnexpectedResponse {
                expected: "valid AudioTransmitMode",
                actual: format!("{}", tlv.value[0]),
            }
        })
    }

    /// Set UI chip audio transmit mode.
    pub async fn ui_set_audio_transmit_mode(
        &mut self,
        mode: crate::shared::AudioTransmitMode,
    ) -> Result<(), CtlError> {
        self.write_tlv_ui(CtlToUi::SetAudioTransmitMode, &[mode as u8])
            .await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get UI chip received audio output path.
    pub async fn ui_get_audio_received_path(&mut self) -> Result<UiAudioReceivedPath, CtlError> {
        self.write_tlv_ui(CtlToUi::GetAudioReceivedPath, &[])
            .await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::AudioReceivedPath {
            return Err(CtlError::UnexpectedResponse {
                expected: "AudioReceivedPath",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.is_empty() {
            return Err(CtlError::UnexpectedResponse {
                expected: "AudioReceivedPath value",
                actual: "empty".to_string(),
            });
        }
        UiAudioReceivedPath::try_from(tlv.value[0]).map_err(|_| CtlError::UnexpectedResponse {
            expected: "valid UiAudioReceivedPath",
            actual: format!("{}", tlv.value[0]),
        })
    }

    /// Set UI chip received audio output path.
    pub async fn ui_set_audio_received_path(
        &mut self,
        path: UiAudioReceivedPath,
    ) -> Result<(), CtlError> {
        self.write_tlv_ui(CtlToUi::SetAudioReceivedPath, &[path as u8])
            .await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Send audio start marker to UI chip.
    ///
    /// This signals the start of an audio stream from CTL to UI.
    /// Fire-and-forget, no acknowledgment expected.
    pub async fn ui_send_audio_start(&mut self) -> Result<(), CtlError> {
        self.write_tlv_ui(CtlToUi::AudioStart, &[]).await
    }

    /// Send audio end marker to UI chip.
    ///
    /// This signals the end of an audio stream from CTL to UI.
    /// Fire-and-forget, no acknowledgment expected.
    pub async fn ui_send_audio_end(&mut self) -> Result<(), CtlError> {
        self.write_tlv_ui(CtlToUi::AudioEnd, &[]).await
    }

    /// Send an audio frame to UI chip.
    ///
    /// The frame data should be in the format: channel_id (1 byte) + encrypted chunk.
    /// Fire-and-forget, no acknowledgment expected.
    pub async fn ui_send_audio_frame(&mut self, frame: &[u8]) -> Result<(), CtlError> {
        self.write_tlv_ui(CtlToUi::AudioFrame, frame).await
    }

    /// Set UI chip BOOT0 pin directly.
    pub async fn set_ui_boot0(&mut self, value: crate::shared::PinValue) -> Result<(), CtlError> {
        use crate::shared::Pin;
        self.write_tlv(CtlToMgmt::SetPin, &[Pin::UiBoot0 as u8, value as u8])
            .await?;
        let tlv = self.read_tlv_mgmt().await?;
        if tlv.tlv_type != MgmtToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Set UI chip BOOT1 pin directly.
    pub async fn set_ui_boot1(&mut self, value: crate::shared::PinValue) -> Result<(), CtlError> {
        use crate::shared::Pin;
        self.write_tlv(CtlToMgmt::SetPin, &[Pin::UiBoot1 as u8, value as u8])
            .await?;
        let tlv = self.read_tlv_mgmt().await?;
        if tlv.tlv_type != MgmtToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Set UI chip RST pin directly.
    pub async fn set_ui_rst(&mut self, value: crate::shared::PinValue) -> Result<(), CtlError> {
        use crate::shared::Pin;
        self.write_tlv(CtlToMgmt::SetPin, &[Pin::UiRst as u8, value as u8])
            .await?;
        let tlv = self.read_tlv_mgmt().await?;
        if tlv.tlv_type != MgmtToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Reset the UI chip into bootloader mode using pin control.
    ///
    /// Includes a delay between RST transitions so the STM32 reliably
    /// samples the BOOT pins.
    pub async fn reset_ui_to_bootloader<D, F>(&mut self, delay_ms: D) -> Result<(), CtlError>
    where
        D: Fn(u64) -> F,
        F: core::future::Future<Output = ()>,
    {
        use crate::shared::PinValue;
        use crate::shared::timing::reset::STM32_SIGNAL_TRANSITION_MS;
        // BOOT0=1, BOOT1=0, then RST cycle
        self.set_ui_boot0(PinValue::High).await?;
        self.set_ui_boot1(PinValue::Low).await?;
        self.set_ui_rst(PinValue::Low).await?;
        delay_ms(STM32_SIGNAL_TRANSITION_MS).await;
        self.set_ui_rst(PinValue::High).await
    }

    /// Reset the UI chip into user mode using pin control.
    ///
    /// Includes a delay between RST transitions so the STM32 reliably
    /// samples the BOOT pins.
    pub async fn reset_ui_to_user<D, F>(&mut self, delay_ms: D) -> Result<(), CtlError>
    where
        D: Fn(u64) -> F,
        F: core::future::Future<Output = ()>,
    {
        use crate::shared::PinValue;
        use crate::shared::timing::reset::STM32_SIGNAL_TRANSITION_MS;
        // BOOT0=0, BOOT1=1, then RST cycle
        self.set_ui_boot0(PinValue::Low).await?;
        self.set_ui_boot1(PinValue::High).await?;
        self.set_ui_rst(PinValue::Low).await?;
        delay_ms(STM32_SIGNAL_TRANSITION_MS).await;
        self.set_ui_rst(PinValue::High).await
    }

    /// Hold the UI chip in reset.
    pub async fn hold_ui_reset(&mut self) -> Result<(), CtlError> {
        use crate::shared::PinValue;
        self.set_ui_rst(PinValue::Low).await
    }

    /// Read a log message from the UI chip.
    ///
    /// Returns `Ok(Some(message))` if a Log TLV was received,
    /// `Ok(None)` if a non-Log TLV was received (which is discarded),
    /// or an error if reading failed.
    pub async fn read_ui_log(&mut self) -> Result<Option<String>, CtlError> {
        let tlv = self.read_tlv_ui().await?;
        if tlv.tlv_type == UiToCtl::Log {
            match core::str::from_utf8(&tlv.value) {
                Ok(msg) => Ok(Some(msg.into())),
                Err(_) => Ok(Some(format!("<invalid utf8: {:?}>", tlv.value.as_slice()))),
            }
        } else {
            // Non-log UI TLV - discard it
            Ok(None)
        }
    }

    /// Try to read a log message from the UI chip (non-blocking/timeout-aware).
    ///
    /// Returns `Ok(Some(message))` if a Log TLV was received,
    /// `Ok(None)` if timeout/no data, or if a non-Log TLV was received,
    /// or an error for real I/O failures.
    ///
    /// Use this for polling scenarios where you expect timeouts.
    pub async fn try_read_ui_log(&mut self) -> Result<Option<String>, CtlError> {
        // First, try to parse a TLV from the existing buffer
        if let Some(tlv) = Self::try_parse_tlv_from_buffer_lossy::<UiToCtl>(&mut self.ui_buffer)? {
            if tlv.tlv_type == UiToCtl::Log {
                match core::str::from_utf8(&tlv.value) {
                    Ok(msg) => return Ok(Some(msg.into())),
                    Err(_) => {
                        return Ok(Some(format!("<invalid utf8: {:?}>", tlv.value.as_slice())));
                    }
                }
            }
            // Non-log TLV, discard it and check for more data
        }

        // Need more data - try to read from wire (returns None on timeout)
        let Some(tlv) = self.read_tlv_lossy::<MgmtToCtl>().await? else {
            return Ok(None); // Timeout/no data
        };

        // Append data to appropriate buffer
        match tlv.tlv_type {
            MgmtToCtl::FromUi => {
                let _ = self.ui_buffer.extend_from_slice(&tlv.value);
            }
            MgmtToCtl::FromNet => {
                let _ = self.net_buffer.extend_from_slice(&tlv.value);
            }
            _ => {
                // Skip MGMT-level messages
            }
        }

        // Return None to indicate we got data but not a complete Log TLV yet
        // (caller will call us again in the next iteration)
        Ok(None)
    }

    /// Try to read either a UI log line or raw NET data for monitor mode.
    pub async fn try_read_monitor_event(&mut self) -> Result<Option<MonitorEvent>, CtlError> {
        loop {
            if let Some(tlv) =
                Self::try_parse_tlv_from_buffer_lossy::<UiToCtl>(&mut self.ui_buffer)?
            {
                if tlv.tlv_type == UiToCtl::Log {
                    let msg = match core::str::from_utf8(&tlv.value) {
                        Ok(msg) => msg.into(),
                        Err(_) => format!("<invalid utf8: {:?}>", tlv.value.as_slice()),
                    };
                    return Ok(Some(MonitorEvent::UiLog(msg)));
                }
                continue;
            }

            let Some(tlv) = self.read_tlv_lossy::<MgmtToCtl>().await? else {
                return Ok(None);
            };

            match tlv.tlv_type {
                MgmtToCtl::FromUi => {
                    let _ = self.ui_buffer.extend_from_slice(&tlv.value);
                }
                MgmtToCtl::FromNet => {
                    return Ok(Some(MonitorEvent::NetData(tlv.value.to_vec())));
                }
                _ => {}
            }
        }
    }

    /// Try to read any TLV from the UI chip (non-blocking/timeout-aware).
    ///
    /// Returns `Ok(Some(tlv))` if a complete TLV was received,
    /// `Ok(None)` if timeout/no data available,
    /// or an error for real I/O failures.
    ///
    /// Use this for polling scenarios where you expect timeouts.
    pub async fn try_read_tlv_ui(&mut self) -> Result<Option<Tlv<UiToCtl>>, CtlError> {
        // First, try to parse a TLV from the existing buffer
        if let Some(tlv) = Self::try_parse_tlv_from_buffer::<UiToCtl>(&mut self.ui_buffer)? {
            return Ok(Some(tlv));
        }

        // Need more data - try to read from wire (returns None on timeout)
        let Some(tlv) = self.read_tlv::<MgmtToCtl>().await? else {
            return Ok(None); // Timeout/no data
        };

        // Append data to appropriate buffer
        match tlv.tlv_type {
            MgmtToCtl::FromUi => {
                let _ = self.ui_buffer.extend_from_slice(&tlv.value);
            }
            MgmtToCtl::FromNet => {
                let _ = self.net_buffer.extend_from_slice(&tlv.value);
            }
            _ => {
                // Skip MGMT-level messages
            }
        }

        // Try parsing again after receiving new data
        if let Some(tlv) = Self::try_parse_tlv_from_buffer::<UiToCtl>(&mut self.ui_buffer)? {
            return Ok(Some(tlv));
        }

        // Return None to indicate we got data but not a complete TLV yet
        Ok(None)
    }

    // ========================================================================
    // NET operations
    // ========================================================================

    /// Ping the NET chip through the MGMT tunnel.
    pub async fn net_ping(&mut self, data: &[u8]) -> Result<(), CtlError> {
        self.net_buffer.clear();
        self.write_tlv_net(CtlToNet::Ping, data).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type != NetToCtl::Pong {
            return Err(CtlError::UnexpectedResponse {
                expected: "Pong",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.as_slice() != data {
            return Err(CtlError::DataMismatch);
        }
        Ok(())
    }

    /// Set NET chip loopback mode.
    pub async fn net_set_loopback(&mut self, mode: NetLoopbackMode) -> Result<(), CtlError> {
        self.write_tlv_net(CtlToNet::SetLoopback, &[mode as u8])
            .await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type != NetToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get NET chip loopback mode.
    pub async fn net_get_loopback(&mut self) -> Result<NetLoopbackMode, CtlError> {
        self.write_tlv_net(CtlToNet::GetLoopback, &[]).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type == NetToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("<invalid utf8>");
            return Err(CtlError::DeviceError(format!("GetLoopback: {}", msg)));
        }
        if tlv.tlv_type != NetToCtl::Loopback {
            return Err(CtlError::UnexpectedResponse {
                expected: "Loopback",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        let mode_byte = tlv.value.first().copied().unwrap_or(0);
        Ok(NetLoopbackMode::try_from(mode_byte).unwrap_or(NetLoopbackMode::Off))
    }

    /// Send a blaster payload to the NET chip and wait for an acknowledgment.
    pub async fn net_blaster_send(&mut self, payload: &[u8]) -> Result<(), CtlError> {
        if payload.len() > MAX_VALUE_SIZE {
            return Err(CtlError::TooLong);
        }

        self.write_tlv_net(CtlToNet::BlasterSend, payload).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type == NetToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != NetToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get the NET blaster state.
    pub async fn net_get_blaster(&mut self) -> Result<(bool, i16), CtlError> {
        self.write_tlv_net(CtlToNet::GetBlaster, &[]).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type == NetToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != NetToCtl::Blaster {
            return Err(CtlError::UnexpectedResponse {
                expected: "Blaster",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }

        if tlv.value.len() != 3 {
            return Err(CtlError::InvalidLength {
                expected: 3,
                actual: tlv.value.len(),
            });
        }

        let enabled = tlv.value[0] != 0;
        let blaster_size = i16::from_be_bytes([tlv.value[1], tlv.value[2]]);
        Ok((enabled, blaster_size))
    }

    /// Set the NET blaster state.
    pub async fn net_set_blaster(
        &mut self,
        enabled: bool,
        blaster_size: i16,
    ) -> Result<(), CtlError> {
        let size = blaster_size.to_be_bytes();
        self.write_tlv_net(CtlToNet::SetBlaster, &[enabled as u8, size[0], size[1]])
            .await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type == NetToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != NetToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Add a WiFi SSID and password pair to NET chip storage.
    pub async fn add_wifi_ssid(&mut self, ssid: &str, password: &str) -> Result<(), CtlError> {
        let wifi = WifiSsid {
            ssid: ssid.try_into().map_err(|_| CtlError::TooLong)?,
            password: password.try_into().map_err(|_| CtlError::TooLong)?,
        };
        let mut buf = [0u8; 128];
        let len = serde_json_core::to_slice(&wifi, &mut buf).map_err(|_| CtlError::TooLong)?;
        self.write_tlv_net(CtlToNet::AddWifiSsid, &buf[..len])
            .await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type != NetToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get all WiFi SSIDs from NET chip storage.
    pub async fn get_wifi_ssids(&mut self) -> Result<Vec<WifiSsid>, CtlError> {
        self.write_tlv_net(CtlToNet::GetWifiSsids, &[]).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type != NetToCtl::WifiSsids {
            return Err(CtlError::UnexpectedResponse {
                expected: "WifiSsids",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        serde_json_core::from_slice(&tlv.value)
            .map(|(v, _)| v)
            .map_err(|_| CtlError::InvalidUtf8)
    }

    /// Clear all WiFi SSIDs from NET chip storage.
    pub async fn clear_wifi_ssids(&mut self) -> Result<(), CtlError> {
        self.write_tlv_net(CtlToNet::ClearWifiSsids, &[]).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type != NetToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get the relay URL from NET chip storage.
    pub async fn get_relay_url(&mut self) -> Result<String, CtlError> {
        self.write_tlv_net(CtlToNet::GetRelayUrl, &[]).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type != NetToCtl::RelayUrl {
            return Err(CtlError::UnexpectedResponse {
                expected: "RelayUrl",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        let url_str = core::str::from_utf8(&tlv.value).map_err(|_| CtlError::InvalidUtf8)?;
        url_str.try_into().map_err(|_| CtlError::TooLong)
    }

    /// Set the relay URL in NET chip storage.
    pub async fn set_relay_url(&mut self, url: &str) -> Result<(), CtlError> {
        self.write_tlv_net(CtlToNet::SetRelayUrl, url.as_bytes())
            .await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type != NetToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get NET chip logs enabled state.
    pub async fn net_get_logs_enabled(&mut self) -> Result<bool, CtlError> {
        self.write_tlv_net(CtlToNet::GetLogsEnabled, &[]).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type != NetToCtl::LogsEnabled {
            return Err(CtlError::UnexpectedResponse {
                expected: "LogsEnabled",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        let enabled = tlv.value.first().copied().unwrap_or(0);
        Ok(enabled != 0)
    }

    /// Set NET chip logs enabled state.
    pub async fn net_set_logs_enabled(&mut self, enabled: bool) -> Result<(), CtlError> {
        self.write_tlv_net(CtlToNet::SetLogsEnabled, &[enabled as u8])
            .await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type != NetToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Clear all NET chip stored configuration.
    pub async fn net_clear_storage(&mut self) -> Result<(), CtlError> {
        self.write_tlv_net(CtlToNet::ClearStorage, &[]).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type == NetToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != NetToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get NET chip language setting.
    pub async fn net_get_language(&mut self) -> Result<String, CtlError> {
        self.write_tlv_net(CtlToNet::GetLanguage, &[]).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type != NetToCtl::Language {
            return Err(CtlError::UnexpectedResponse {
                expected: "Language",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        let lang = core::str::from_utf8(&tlv.value).map_err(|_| CtlError::InvalidUtf8)?;
        Ok(lang.into())
    }

    /// Set NET chip language setting.
    pub async fn net_set_language(&mut self, language: &str) -> Result<(), CtlError> {
        self.write_tlv_net(CtlToNet::SetLanguage, language.as_bytes())
            .await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type == NetToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != NetToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get NET chip channel configuration.
    pub async fn net_get_channel(&mut self) -> Result<String, CtlError> {
        self.write_tlv_net(CtlToNet::GetChannel, &[]).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type != NetToCtl::Channel {
            return Err(CtlError::UnexpectedResponse {
                expected: "Channel",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        let channel = core::str::from_utf8(&tlv.value).map_err(|_| CtlError::InvalidUtf8)?;
        Ok(channel.into())
    }

    /// Set NET chip channel configuration.
    pub async fn net_set_channel(&mut self, channel: &str) -> Result<(), CtlError> {
        self.write_tlv_net(CtlToNet::SetChannel, channel.as_bytes())
            .await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type == NetToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != NetToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get NET chip AI configuration.
    pub async fn net_get_ai(&mut self) -> Result<String, CtlError> {
        self.write_tlv_net(CtlToNet::GetAi, &[]).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type != NetToCtl::Ai {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ai",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        let config = core::str::from_utf8(&tlv.value).map_err(|_| CtlError::InvalidUtf8)?;
        Ok(config.into())
    }

    /// Set NET chip AI configuration.
    pub async fn net_set_ai(&mut self, config: &str) -> Result<(), CtlError> {
        self.write_tlv_net(CtlToNet::SetAi, config.as_bytes())
            .await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type == NetToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != NetToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get NET chip user ID.
    pub async fn net_get_user_id(&mut self) -> Result<i64, CtlError> {
        self.write_tlv_net(CtlToNet::GetUserId, &[]).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type != NetToCtl::UserId {
            return Err(CtlError::UnexpectedResponse {
                expected: "UserId",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.len() != 8 {
            return Err(CtlError::InvalidLength {
                expected: 8,
                actual: tlv.value.len(),
            });
        }
        Ok(i64::from_be_bytes(tlv.value.as_slice().try_into().unwrap()))
    }

    /// Set NET chip user ID.
    pub async fn net_set_user_id(&mut self, user_id: i64) -> Result<(), CtlError> {
        self.write_tlv_net(CtlToNet::SetUserId, &user_id.to_be_bytes())
            .await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type == NetToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != NetToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Get NET chip user name.
    pub async fn net_get_user_name(&mut self) -> Result<String, CtlError> {
        self.write_tlv_net(CtlToNet::GetUserName, &[]).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type != NetToCtl::UserName {
            return Err(CtlError::UnexpectedResponse {
                expected: "UserName",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        let user_name = core::str::from_utf8(&tlv.value).map_err(|_| CtlError::InvalidUtf8)?;
        Ok(user_name.into())
    }

    /// Set NET chip user name.
    pub async fn net_set_user_name(&mut self, user_name: &str) -> Result<(), CtlError> {
        self.write_tlv_net(CtlToNet::SetUserName, user_name.as_bytes())
            .await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type == NetToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != NetToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Burn JTAG/USB disable efuse on NET chip (IRREVERSIBLE!).
    ///
    /// This permanently disables JTAG and USB debugging on the ESP32-S3.
    /// Use with extreme caution!
    pub async fn net_burn_jtag_efuse(&mut self) -> Result<(), CtlError> {
        self.write_tlv_net(CtlToNet::BurnJtagEfuse, &[]).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type == NetToCtl::Error {
            let msg = core::str::from_utf8(&tlv.value).unwrap_or("unknown error");
            return Err(CtlError::DeviceError(msg.into()));
        }
        if tlv.tlv_type != NetToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Set NET chip BOOT pin directly.
    pub async fn set_net_boot(&mut self, value: crate::shared::PinValue) -> Result<(), CtlError> {
        use crate::shared::Pin;
        self.write_tlv(CtlToMgmt::SetPin, &[Pin::NetBoot as u8, value as u8])
            .await?;
        let tlv = self.read_tlv_mgmt().await?;
        if tlv.tlv_type != MgmtToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Set NET chip RST pin directly.
    pub async fn set_net_rst(&mut self, value: crate::shared::PinValue) -> Result<(), CtlError> {
        use crate::shared::Pin;
        self.write_tlv(CtlToMgmt::SetPin, &[Pin::NetRst as u8, value as u8])
            .await?;
        let tlv = self.read_tlv_mgmt().await?;
        if tlv.tlv_type != MgmtToCtl::Ack {
            return Err(CtlError::UnexpectedResponse {
                expected: "Ack",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        Ok(())
    }

    /// Reset the NET chip into bootloader mode using pin control.
    ///
    /// Includes 10ms delays between RST transitions to match the ESP32's
    /// reset timing requirements (same delays as the old MGMT-side handler).
    pub async fn reset_net_to_bootloader<D, F>(&mut self, delay_ms: D) -> Result<(), CtlError>
    where
        D: Fn(u64) -> F,
        F: core::future::Future<Output = ()>,
    {
        use crate::shared::PinValue;
        // First power cycle (clean slate)
        self.set_net_rst(PinValue::Low).await?;
        delay_ms(ESP32_RESET_HOLD_MS).await;
        self.set_net_rst(PinValue::High).await?;
        // Set BOOT low for bootloader mode
        self.set_net_boot(PinValue::Low).await?;
        // Second power cycle - ESP32 samples BOOT when RST goes high
        self.set_net_rst(PinValue::Low).await?;
        delay_ms(ESP32_RESET_HOLD_MS).await;
        self.set_net_rst(PinValue::High).await
    }

    /// Reset the NET chip into user mode using pin control.
    ///
    /// Includes a 10ms delay between RST transitions.
    pub async fn reset_net_to_user<D, F>(&mut self, delay_ms: D) -> Result<(), CtlError>
    where
        D: Fn(u64) -> F,
        F: core::future::Future<Output = ()>,
    {
        use crate::shared::PinValue;
        self.set_net_boot(PinValue::High).await?;
        self.set_net_rst(PinValue::Low).await?;
        delay_ms(ESP32_RESET_HOLD_MS).await;
        self.set_net_rst(PinValue::High).await
    }

    /// Hold the NET chip in reset.
    pub async fn hold_net_reset(&mut self) -> Result<(), CtlError> {
        use crate::shared::PinValue;
        self.set_net_rst(PinValue::Low).await
    }

    // ========================================================================
    // Circular ping
    // ========================================================================

    /// Send a circular ping starting from UI (UI -> NET -> MGMT -> CTL).
    pub async fn ui_first_circular_ping(&mut self, data: &[u8]) -> Result<(), CtlError> {
        self.write_tlv_ui(CtlToUi::CircularPing, data).await?;
        let tlv = self.read_tlv_net().await?;
        if tlv.tlv_type != NetToCtl::CircularPing {
            return Err(CtlError::UnexpectedResponse {
                expected: "CircularPing",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.as_slice() != data {
            return Err(CtlError::DataMismatch);
        }
        Ok(())
    }

    /// Send a circular ping starting from NET (NET -> UI -> MGMT -> CTL).
    pub async fn net_first_circular_ping(&mut self, data: &[u8]) -> Result<(), CtlError> {
        self.write_tlv_net(CtlToNet::CircularPing, data).await?;
        let tlv = self.read_tlv_ui_skip_log().await?;
        if tlv.tlv_type != UiToCtl::CircularPing {
            return Err(CtlError::UnexpectedResponse {
                expected: "CircularPing",
                actual: format!("{:?}", tlv.tlv_type),
            });
        }
        if tlv.value.as_slice() != data {
            return Err(CtlError::DataMismatch);
        }
        Ok(())
    }
}

/// Escape non-ASCII bytes as `\xAB` while passing ASCII through.
///
/// ANSI escape sequences are preserved so terminal color output from logs still renders.
pub fn escape_non_ascii(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1B && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            let start = i;
            i += 2;
            while i < bytes.len() {
                let next = bytes[i];
                i += 1;
                if (0x40..=0x7E).contains(&next) {
                    break;
                }
            }
            for &ansi_byte in &bytes[start..i] {
                out.push(ansi_byte as char);
            }
            continue;
        }

        if b.is_ascii() && !b.is_ascii_control() {
            out.push(b as char);
        } else if b == b'\n' {
            out.push('\n');
        } else if b == b'\r' {
            out.push('\r');
        } else if b == b'\t' {
            out.push('\t');
        } else {
            out.push_str(&format!("\\x{:02X}", b));
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::escape_non_ascii;

    #[test]
    fn escape_non_ascii_preserves_ansi_sequences() {
        let bytes = b"plain \x1B[31mred\x1B[0m text";
        assert_eq!(escape_non_ascii(bytes), "plain \x1B[31mred\x1B[0m text");
    }

    #[test]
    fn escape_non_ascii_escapes_non_ansi_control_bytes() {
        let bytes = [0x01, b'A', 0x1B, b'X'];
        assert_eq!(escape_non_ascii(&bytes), "\\x01A\\x1BX");
    }
}

//! UI (User Interface) chip - handles buttons and user interaction.

mod audio;
mod eeprom;
mod log;

// Re-export SFrame from shared
pub use crate::shared::sframe::SFrameState;
// Also use it locally as "sframe" for internal references
use crate::shared::sframe;

pub use audio::{
    AudioError, AudioSystem, ENCODED_FRAME_SIZE, FRAME_SIZE, Frame, STEREO_FRAME_SIZE, StereoFrame,
};
pub use eeprom::Eeprom;
pub use log::{LogMessage, LogSender, MAX_LOG_SIZE};

use crate::info;
use crate::shared::{
    AdjDirection, AudioTransmitMode, Channel, ChannelId, Color, CriticalSectionRawMutex, CtlToUi,
    Led, NetToUi, Sender, StackMonitor, Tlv, UiAudioReceivedPath, UiLoopbackMode, UiToCtl, UiToNet,
    WriteTlv, chunk, read_tlv_loop,
};

/// Board trait for UI chip.
pub trait Board: StackMonitor {}

#[cfg(test)]
impl Board for crate::shared::NoOpBoard {}
use crate::tlv_log;
use embedded_hal::delay::DelayNs;
use embedded_hal::digital::StatefulOutputPin;
use embedded_hal::i2c::I2c;
use embedded_hal_async::digital::Wait;
use embedded_io_async::{Read, Write};
use portable_atomic::{AtomicBool, AtomicU8, Ordering};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Button {
    A,
    B,
}

/// Buffer capacity for audio frames through the event channel.
/// Sized for: audio (160) + chunk header (10) + SFrame header (17) + tag (16) = 203
const AUDIO_BUF_SIZE: usize = 256;

enum Event {
    Mgmt(Tlv<CtlToUi>),
    Net(Tlv<NetToUi>),
    ButtonDown(Button),
    ButtonUp(Button),
    AudioFrame(StereoFrame),
}

#[allow(unreachable_code)]
pub async fn run<W, R, LR, LG, LB, BA, BB, BM, I, D, AS, B>(
    mut to_mgmt: W,
    from_mgmt: R,
    mut to_net: W,
    from_net: R,
    led: (LR, LG, LB),
    button_a: BA,
    button_b: BB,
    button_mic: BM,
    mut i2c: I,
    mut delay: D,
    mut audio_system: AS,
    board: B,
) -> !
where
    W: Write,
    R: Read,
    LR: StatefulOutputPin,
    LG: StatefulOutputPin,
    LB: StatefulOutputPin,
    BA: Wait,
    BB: Wait,
    BM: Wait,
    I: I2c,
    D: DelayNs,
    AS: AudioSystem,
    B: Board,
{
    info!("ui: starting");

    // Initialize LED
    let mut led = Led::new(led.0, led.1, led.2);
    led.set(Color::Green);

    const MAX_QUEUE_DEPTH: usize = 4;
    let channel: Channel<CriticalSectionRawMutex, Event, MAX_QUEUE_DEPTH> = Channel::new();

    let mgmt_read_task = read_tlv_loop(from_mgmt, channel.sender(), Event::Mgmt);
    let net_read_task = read_tlv_loop(from_net, channel.sender(), Event::Net);
    let button_a_task = button_monitor(button_a, Button::A, false, channel.sender());
    let button_b_task = button_monitor(button_b, Button::B, false, channel.sender());
    let button_mic_task = button_monitor(button_mic, Button::A, true, channel.sender());

    // Queue for playback frames (from NET)
    const PLAYBACK_QUEUE_SIZE: usize = 4;
    let playback_channel: Channel<CriticalSectionRawMutex, Frame, PLAYBACK_QUEUE_SIZE> =
        Channel::new();

    // Queue for log messages (to MGMT)
    const LOG_QUEUE_SIZE: usize = 8;
    let log_channel: Channel<CriticalSectionRawMutex, LogMessage, LOG_QUEUE_SIZE> = Channel::new();
    let log_sender = log_channel.sender();

    // Shared loopback mode (atomic for cross-task access)
    let loopback_mode = AtomicU8::new(UiLoopbackMode::Off as u8);

    // Shared logs enabled state
    let logs_enabled = AtomicBool::new(true);

    // Shared volume level (TODO: actually configure the audio system)
    let volume = AtomicU8::new(255);

    // Shared audio routing mode (Net or Ctl)
    let audio_mode = AtomicU8::new(AudioTransmitMode::Net as u8);
    // Shared output path for audio received from NET.
    let audio_received_path = AtomicU8::new(UiAudioReceivedPath::Headphones as u8);
    // Shared microphone preamp level (TODO: actually configure the audio system)
    let mic_preamp = AtomicU8::new(255);

    // Shared button state - true when any button is pressed
    // This allows audio_task to skip sending frames when no button is held
    let button_active = AtomicBool::new(false);

    let handle_task = async {
        info!("ui: ready to handle events");

        // Track which button is currently held (if any)
        let mut active_button: Option<Button> = None;

        // SFrame state for encryption - initialize from EEPROM key at startup
        let mut sframe_state = {
            let mut eeprom = Eeprom::new(&mut i2c, &mut delay);
            let base_key = eeprom.get_sframe_key().unwrap_or([0u8; 16]);
            sframe::SFrameState::new(&base_key, 0)
        };

        loop {
            match channel.receive().await {
                Event::Mgmt(tlv) => {
                    if tlv.tlv_type == CtlToUi::BatteryLevel {
                        if let [level @ 0..=100] = tlv.value.as_slice() {
                            tlv_log!(log_sender, "battery {}%", level);
                        }
                    }
                    if tlv.tlv_type == CtlToUi::UsbConnected {
                        if let [connected @ 0..=1] = tlv.value.as_slice() {
                            tlv_log!(log_sender, "USB connected {}", connected);
                        }
                    }
                    handle_mgmt(
                        tlv,
                        &mut to_mgmt,
                        &mut to_net,
                        &mut i2c,
                        &mut delay,
                        &loopback_mode,
                        &logs_enabled,
                        &volume,
                        &audio_mode,
                        &audio_received_path,
                        &mic_preamp,
                        &mut sframe_state,
                        &playback_channel,
                        &board,
                    )
                    .await
                }
                Event::Net(tlv) => {
                    // Handle audio frames specially - they need decryption
                    if tlv.tlv_type == NetToUi::AudioFrame {
                        // Drop audio from NET when audio-mode=ctl
                        let mode = AudioTransmitMode::try_from(audio_mode.load(Ordering::Relaxed))
                            .unwrap_or(AudioTransmitMode::Net);
                        if mode == AudioTransmitMode::Ctl {
                            continue;
                        }

                        let received_path = UiAudioReceivedPath::try_from(
                            audio_received_path.load(Ordering::Relaxed),
                        )
                        .unwrap_or(UiAudioReceivedPath::Headphones);

                        match received_path {
                            UiAudioReceivedPath::None => continue,
                            UiAudioReceivedPath::Ctl => {
                                to_mgmt
                                    .must_write_tlv(UiToCtl::AudioFrame, &tlv.value)
                                    .await;
                                continue;
                            }
                            UiAudioReceivedPath::Both => {
                                to_mgmt
                                    .must_write_tlv(UiToCtl::AudioFrame, &tlv.value)
                                    .await;
                            }
                            UiAudioReceivedPath::Headphones => {}
                        }

                        // New hactar format: channel_id (1 byte) + encrypted chunk
                        if tlv.value.len() < 2 {
                            continue;
                        }

                        // Extract channel_id (plaintext first byte)
                        let _channel_id = tlv.value[0];

                        // Decrypt the rest (SFrame header + encrypted chunk + auth tag)
                        let mut buf: heapless::Vec<u8, 256> = heapless::Vec::new();
                        let _ = buf.extend_from_slice(&tlv.value[1..]);
                        if sframe_state.unprotect(&[], &mut buf).is_ok() {
                            // Parse chunk to extract audio data
                            if let Some(parsed) = chunk::parse_chunk(&buf) {
                                let audio_data = &buf[parsed.audio_offset
                                    ..parsed.audio_offset + parsed.audio_length];
                                if let Some(frame) = Frame::from_bytes(audio_data) {
                                    playback_channel.send(frame).await;
                                }
                            }
                        }
                    } else if let Some(frame) = handle_net(tlv, &mut to_mgmt).await {
                        playback_channel.send(frame).await;
                    }
                }
                Event::ButtonDown(button) => {
                    info!("ui: button {:?} down", button);
                    tlv_log!(log_sender, "button {:?} down", button);
                    if active_button.is_none() {
                        active_button = Some(button);
                        button_active.store(true, Ordering::Relaxed);

                        // Emit AudioStart to CTL or NET depending on mode
                        let mode = AudioTransmitMode::try_from(audio_mode.load(Ordering::Relaxed))
                            .unwrap_or(AudioTransmitMode::Net);
                        if mode == AudioTransmitMode::Ctl {
                            to_mgmt.must_write_tlv(UiToCtl::AudioStart, &[]).await;
                        } else {
                            to_net.must_write_tlv(UiToNet::AudioStart, &[]).await;
                        }
                    }
                }
                Event::ButtonUp(button) => {
                    info!("ui: button {:?} up", button);
                    tlv_log!(log_sender, "button {:?} up", button);
                    if active_button == Some(button) {
                        active_button = None;
                        button_active.store(false, Ordering::Relaxed);

                        // Emit AudioEnd to CTL or NET depending on mode
                        let mode = AudioTransmitMode::try_from(audio_mode.load(Ordering::Relaxed))
                            .unwrap_or(AudioTransmitMode::Net);
                        if mode == AudioTransmitMode::Ctl {
                            to_mgmt.must_write_tlv(UiToCtl::AudioEnd, &[]).await;
                        } else {
                            to_net.must_write_tlv(UiToNet::AudioEnd, &[]).await;
                        }
                    }
                }
                Event::AudioFrame(rx_stereo) => 'audio: {
                    // rx_stereo contains raw stereo samples from audio_task
                    let Some(button) = active_button else {
                        break 'audio;
                    };

                    let mode = UiLoopbackMode::try_from(loopback_mode.load(Ordering::Relaxed))
                        .unwrap_or(UiLoopbackMode::Off);

                    // Raw loopback is handled in audio_task
                    if mode == UiLoopbackMode::Raw {
                        break 'audio;
                    }

                    // Encode stereo to A-law mono (inlined from encode_into)
                    let mut buf: heapless::Vec<u8, AUDIO_BUF_SIZE> = heapless::Vec::new();
                    rx_stereo.encode_into(&mut buf);

                    // Alaw loopback: play directly (no encryption)
                    if mode == UiLoopbackMode::Alaw {
                        if let Some(frame) = Frame::from_bytes(&buf) {
                            // Log energy levels for debugging (every frame during loopback)
                            tlv_log!(
                                log_sender,
                                "L={} R={} enc={}",
                                rx_stereo.energy_left(),
                                rx_stereo.energy_right(),
                                frame.energy()
                            );
                            playback_channel.send(frame).await;
                        }
                        break 'audio;
                    }

                    // Determine channel based on button
                    let channel_id = match button {
                        Button::A => ChannelId::Ptt,
                        Button::B => ChannelId::PttAi,
                    };

                    // Prepend chunk header in-place based on channel type
                    let header_ok = match channel_id {
                        ChannelId::Ptt => chunk::prepend_media_header(&mut buf, false).is_ok(),
                        ChannelId::PttAi => {
                            // TODO: Track request_id for AI requests
                            chunk::prepend_ai_request_header(&mut buf, 0, false).is_ok()
                        }
                        ChannelId::ChatAi => false, // Not used for audio
                    };
                    if !header_ok {
                        break 'audio;
                    }

                    // Encrypt in-place (prepends SFrame header, appends auth tag)
                    if sframe_state.protect(&[], &mut buf).is_err() {
                        break 'audio;
                    }

                    // SFrame loopback: decrypt and play locally
                    if mode == UiLoopbackMode::Sframe {
                        if sframe_state.unprotect(&[], &mut buf).is_ok() {
                            if let Some(parsed) = chunk::parse_chunk(&buf) {
                                let audio_data = &buf[parsed.audio_offset
                                    ..parsed.audio_offset + parsed.audio_length];
                                if let Some(frame) = Frame::from_bytes(audio_data) {
                                    // XXX(RLB) Same timing comments as above.
                                    embassy_futures::yield_now().await;
                                    playback_channel.send(frame).await;
                                }
                            }
                        }
                        break 'audio;
                    }

                    // Route based on audio mode
                    let audio_routing =
                        AudioTransmitMode::try_from(audio_mode.load(Ordering::Relaxed))
                            .unwrap_or(AudioTransmitMode::Net);
                    let channel_id_byte = [channel_id as u8];

                    if audio_routing == AudioTransmitMode::Ctl {
                        // Send to CTL via MGMT: channel_id (plaintext) + encrypted chunk
                        to_mgmt
                            .must_write_tlv_parts(UiToCtl::AudioFrame, &[&channel_id_byte, &buf])
                            .await;
                    } else {
                        // Send to NET: channel_id (plaintext) + encrypted chunk
                        to_net
                            .must_write_tlv_parts(UiToNet::AudioFrame, &[&channel_id_byte, &buf])
                            .await;
                    }
                }
            }

            // Drain any pending log messages (only send if logs enabled)
            while let Ok(msg) = log_channel.try_receive() {
                if logs_enabled.load(Ordering::Relaxed) {
                    to_mgmt.must_write_tlv(UiToCtl::Log, msg.as_bytes()).await;
                }
            }
        }
    };

    // Audio I/O task: reads from microphone, writes queued playback frames
    let audio_task = async {
        audio_system.start().await;

        // Play a 400Hz stereo square wave for startup
        // Generate stereo tone (interleaved L/R samples)
        let tone_stereo = StereoFrame(core::array::from_fn(|i| {
            const AMPLITUDE: u16 = 0x1ff;
            const FREQ: u16 = 40; // Period in samples (doubled for stereo)
            ((((i / 2) as u16) / (FREQ / 2)) % 2) * AMPLITUDE
        }));
        let mut zero_stereo = StereoFrame::default();
        for _i in 0..25 {
            // 25 frames at 80ms each = 2 seconds
            let _ = audio_system
                .read_write(&tone_stereo, &mut zero_stereo)
                .await;
        }

        // Buffer for raw loopback (previous frame's rx becomes next frame's tx)
        let mut raw_loopback_frame = StereoFrame::default();

        loop {
            let mode = UiLoopbackMode::try_from(loopback_mode.load(Ordering::Relaxed))
                .unwrap_or(UiLoopbackMode::Off);

            // Raw loopback: bypass encode/decode, just echo stereo directly
            if mode == UiLoopbackMode::Raw {
                let mut rx_stereo = StereoFrame::default();
                if audio_system
                    .read_write(&raw_loopback_frame, &mut rx_stereo)
                    .await
                    .is_ok()
                {
                    raw_loopback_frame = rx_stereo;
                }
                continue;
            }

            // Get playback frame if available, otherwise use silence.
            // IMPORTANT: Use non-blocking try_receive() so the I2S read_write
            // timing controls the loop rate. A blocking receive with timeout
            // would add delay ON TOP of the I2S cycle, causing RX overruns.
            let tx_stereo = if let Ok(frame) = playback_channel.try_receive() {
                frame.decode_to_stereo()
            } else {
                StereoFrame::default()
            };

            let mut rx_stereo = StereoFrame::default();

            // Do the I2S read/write cycle
            match audio_system.read_write(&tx_stereo, &mut rx_stereo).await {
                Ok(_) => {
                    // Only send audio frames when a button is pressed
                    if button_active.load(Ordering::Relaxed) {
                        let _ = channel.try_send(Event::AudioFrame(rx_stereo.clone()));
                    }
                }
                Err(_) => {
                    // I2S error - frame dropped
                }
            }

            // Yield to let handle_task process events and populate playback_channel
            // before the next iteration's try_receive()
            // XXX(RLB) This seems necessary, but a bit awkward.  Might only be necessary in
            // loopback mode, so we should re-test once we're more in a PTT frame.
            // embassy_futures::yield_now().await;
        }
    };

    futures::join!(
        mgmt_read_task,
        net_read_task,
        button_a_task,
        button_b_task,
        button_mic_task,
        handle_task,
        audio_task
    );
    unreachable!()
}

async fn button_monitor<'a, B: Wait, const N: usize>(
    mut button: B,
    which: Button,
    active_low: bool,
    sender: Sender<'a, CriticalSectionRawMutex, Event, N>,
) -> ! {
    loop {
        if active_low {
            // Active low: falling edge = press, rising edge = release
            let _ = button.wait_for_falling_edge().await;
            sender.send(Event::ButtonDown(which)).await;
            let _ = button.wait_for_rising_edge().await;
            sender.send(Event::ButtonUp(which)).await;
        } else {
            // Active high: rising edge = press, falling edge = release
            let _ = button.wait_for_rising_edge().await;
            sender.send(Event::ButtonDown(which)).await;
            let _ = button.wait_for_falling_edge().await;
            sender.send(Event::ButtonUp(which)).await;
        }
    }
}

async fn handle_mgmt<M, N, I, D, B, const PLAYBACK_N: usize>(
    tlv: Tlv<CtlToUi>,
    to_mgmt: &mut M,
    to_net: &mut N,
    i2c: &mut I,
    delay: &mut D,
    loopback_mode: &AtomicU8,
    logs_enabled: &AtomicBool,
    volume: &AtomicU8,
    audio_mode: &AtomicU8,
    audio_received_path: &AtomicU8,
    mic_preamp: &AtomicU8,
    sframe_state: &mut sframe::SFrameState,
    playback_channel: &Channel<CriticalSectionRawMutex, Frame, PLAYBACK_N>,
    board: &B,
) where
    M: WriteTlv<UiToCtl>,
    N: WriteTlv<UiToNet>,
    I: I2c,
    D: DelayNs,
    B: Board,
{
    match tlv.tlv_type {
        CtlToUi::BatteryLevel => {
            if let [level @ 0..=100] = tlv.value.as_slice() {
                info!("ui: battery {}%", level);
            }
        }
        CtlToUi::UsbConnected => {
            if let [connected @ 0..=1] = tlv.value.as_slice() {
                info!("ui: USB connected {}", connected);
            }
        }
        CtlToUi::Ping => {
            info!("ui: mgmt ping, sending pong");
            to_mgmt.must_write_tlv(UiToCtl::Pong, &tlv.value).await;
        }
        CtlToUi::CircularPing => {
            info!("ui: mgmt circular ping -> net");
            to_net
                .must_write_tlv(UiToNet::CircularPing, &tlv.value)
                .await;
        }
        CtlToUi::GetVersion => {
            info!("ui: get version");
            let mut eeprom = Eeprom::new(i2c, delay);
            let Ok(version) = eeprom.get_version() else {
                info!("ui: failed to read version from EEPROM");
                return;
            };
            let value = version.to_be_bytes();
            to_mgmt.must_write_tlv(UiToCtl::Version, &value).await;
        }
        CtlToUi::SetVersion => {
            info!("ui: set version");
            if tlv.value.len() != 4 {
                info!("ui: invalid version length: {}", tlv.value.len());
                to_mgmt.must_write_tlv(UiToCtl::Error, b"length").await;
                return;
            }
            let version =
                u32::from_be_bytes([tlv.value[0], tlv.value[1], tlv.value[2], tlv.value[3]]);
            let mut eeprom = Eeprom::new(i2c, delay);
            if eeprom.set_version(version).is_err() {
                info!("ui: failed to write version to EEPROM");
                to_mgmt.must_write_tlv(UiToCtl::Error, b"eeprom").await;
                return;
            }
            to_mgmt.must_write_tlv(UiToCtl::Ack, &[]).await;
        }
        CtlToUi::GetSFrameKey => {
            info!("ui: get sframe key");
            let mut eeprom = Eeprom::new(i2c, delay);
            let Ok(key) = eeprom.get_sframe_key() else {
                info!("ui: failed to read sframe key from EEPROM");
                return;
            };
            to_mgmt.must_write_tlv(UiToCtl::SFrameKey, &key).await;
        }
        CtlToUi::SetSFrameKey => {
            info!("ui: set sframe key");
            if tlv.value.len() != 16 {
                info!("ui: invalid sframe key length: {}", tlv.value.len());
                to_mgmt.must_write_tlv(UiToCtl::Error, b"length").await;
                return;
            }
            let mut key = [0u8; 16];
            key.copy_from_slice(&tlv.value[..16]);
            let mut eeprom = Eeprom::new(i2c, delay);
            if eeprom.set_sframe_key(&key).is_err() {
                info!("ui: failed to write sframe key to EEPROM");
                to_mgmt.must_write_tlv(UiToCtl::Error, b"eeprom").await;
                return;
            }
            // Derive new key material and reset counter
            sframe_state.reset(&key, 0);
            to_mgmt.must_write_tlv(UiToCtl::Ack, &[]).await;
        }
        CtlToUi::GetDeviceId => {
            info!("ui: get device id");
            let mut eeprom = Eeprom::new(i2c, delay);
            let Ok(device_id) = eeprom.get_device_id() else {
                info!("ui: failed to read device id from EEPROM");
                to_mgmt.must_write_tlv(UiToCtl::Error, b"eeprom").await;
                return;
            };
            to_mgmt.must_write_tlv(UiToCtl::DeviceId, &device_id).await;
        }
        CtlToUi::SetDeviceId => {
            info!("ui: set device id");
            let Ok(device_id) = <[u8; 4]>::try_from(tlv.value.as_slice()) else {
                info!("ui: invalid device id length: {}", tlv.value.len());
                to_mgmt.must_write_tlv(UiToCtl::Error, b"length").await;
                return;
            };
            let mut eeprom = Eeprom::new(i2c, delay);
            if eeprom.set_device_id(&device_id).is_err() {
                info!("ui: failed to write device id to EEPROM");
                to_mgmt.must_write_tlv(UiToCtl::Error, b"eeprom").await;
                return;
            }
            to_mgmt.must_write_tlv(UiToCtl::Ack, &[]).await;
        }
        // The extra random data is secret. Never log it.
        CtlToUi::GetExtraRandom => {
            info!("ui: get extra random");
            let mut eeprom = Eeprom::new(i2c, delay);
            let Ok(data) = eeprom.get_extra_random() else {
                info!("ui: failed to read extra random from EEPROM");
                to_mgmt.must_write_tlv(UiToCtl::Error, b"eeprom").await;
                return;
            };
            to_mgmt.must_write_tlv(UiToCtl::ExtraRandom, &data).await;
        }
        CtlToUi::SetExtraRandom => {
            info!("ui: set extra random");
            let Ok(data) = <[u8; 16]>::try_from(tlv.value.as_slice()) else {
                info!("ui: invalid extra random length: {}", tlv.value.len());
                to_mgmt.must_write_tlv(UiToCtl::Error, b"length").await;
                return;
            };
            let mut eeprom = Eeprom::new(i2c, delay);
            if eeprom.set_extra_random(&data).is_err() {
                info!("ui: failed to write extra random to EEPROM");
                to_mgmt.must_write_tlv(UiToCtl::Error, b"eeprom").await;
                return;
            }
            to_mgmt.must_write_tlv(UiToCtl::Ack, &[]).await;
        }
        CtlToUi::SetLoopback => {
            let mode_byte = tlv.value.first().copied().unwrap_or(0);
            let mode = UiLoopbackMode::try_from(mode_byte).unwrap_or(UiLoopbackMode::Off);
            info!("ui: set loopback = {:?}", mode);
            loopback_mode.store(mode as u8, Ordering::Relaxed);
            to_mgmt.must_write_tlv(UiToCtl::Ack, &[]).await;
        }
        CtlToUi::GetLoopback => {
            let mode = loopback_mode.load(Ordering::Relaxed);
            info!("ui: get loopback = {}", mode);
            to_mgmt.must_write_tlv(UiToCtl::Loopback, &[mode]).await;
        }
        CtlToUi::BlasterSend => {
            info!("ui: blaster send ({} bytes)", tlv.value.len());
            to_mgmt.must_write_tlv(UiToCtl::Ack, &[]).await;
        }
        CtlToUi::GetStackInfo => {
            info!("ui: get stack info");
            use crate::shared::StackInfo;
            let range = board.stack();
            let base = range.end as u32;
            let top = range.start as u32;
            let size = board.stack_size();
            let used = size.saturating_sub(board.stack_painted());
            let info = StackInfo {
                stack_base: base,
                stack_top: top,
                stack_size: size,
                stack_used: used,
            };
            let mut buf = [0u8; 128];
            if let Some(serialized) = info.to_bytes(&mut buf) {
                to_mgmt.must_write_tlv(UiToCtl::StackInfo, serialized).await;
            }
        }
        CtlToUi::RepaintStack => {
            info!("ui: repaint stack");
            board.repaint_stack();
            to_mgmt.must_write_tlv(UiToCtl::Ack, &[]).await;
        }
        CtlToUi::GetLogsEnabled => {
            info!("ui: get logs enabled");
            let enabled = logs_enabled.load(Ordering::Relaxed);
            to_mgmt
                .must_write_tlv(UiToCtl::LogsEnabled, &[enabled as u8])
                .await;
        }
        CtlToUi::SetLogsEnabled => {
            let enabled = tlv.value.first().copied().unwrap_or(1) != 0;
            info!("ui: set logs enabled = {}", enabled);
            logs_enabled.store(enabled, Ordering::Relaxed);
            to_mgmt.must_write_tlv(UiToCtl::Ack, &[]).await;
        }
        CtlToUi::ClearStorage => {
            info!("ui: clear storage");
            // Clear all EEPROM-stored configuration
            let mut eeprom = Eeprom::new(i2c, delay);
            if eeprom.clear().is_err() {
                info!("ui: failed to clear EEPROM");
                to_mgmt.must_write_tlv(UiToCtl::Error, b"eeprom").await;
                return;
            }
            // Reset SFrame state to cleared key
            sframe_state.reset(&[0x00; 16], 0);
            to_mgmt.must_write_tlv(UiToCtl::Ack, &[]).await;
        }
        CtlToUi::GetVolume => {
            info!("ui: get volume");
            let vol = volume.load(Ordering::Relaxed);
            to_mgmt.must_write_tlv(UiToCtl::Volume, &[vol]).await;
        }
        CtlToUi::SetVolume => {
            let vol = tlv.value.first().copied().unwrap_or(255);
            info!("ui: set volume = {}", vol);
            volume.store(vol, Ordering::Relaxed);
            to_mgmt.must_write_tlv(UiToCtl::Ack, &[]).await;
        }
        CtlToUi::GetAudioTransmitMode => {
            info!("ui: get audio transmit mode");
            let mode = audio_mode.load(Ordering::Relaxed);
            to_mgmt
                .must_write_tlv(UiToCtl::AudioTransmitMode, &[mode])
                .await;
        }
        CtlToUi::SetAudioTransmitMode => {
            let mode_byte = tlv.value.first().copied().unwrap_or(0);
            let mode = AudioTransmitMode::try_from(mode_byte).unwrap_or(AudioTransmitMode::Net);
            info!("ui: set audio transmit mode = {:?}", mode);
            audio_mode.store(mode as u8, Ordering::Relaxed);
            to_mgmt.must_write_tlv(UiToCtl::Ack, &[]).await;
        }
        CtlToUi::GetAudioReceivedPath => {
            info!("ui: get audio received path");
            let path = audio_received_path.load(Ordering::Relaxed);
            to_mgmt
                .must_write_tlv(UiToCtl::AudioReceivedPath, &[path])
                .await;
        }
        CtlToUi::SetAudioReceivedPath => {
            let path_byte = tlv
                .value
                .first()
                .copied()
                .unwrap_or(UiAudioReceivedPath::Headphones as u8);
            let path =
                UiAudioReceivedPath::try_from(path_byte).unwrap_or(UiAudioReceivedPath::Headphones);
            info!("ui: set audio received path = {:?}", path);
            audio_received_path.store(path as u8, Ordering::Relaxed);
            to_mgmt.must_write_tlv(UiToCtl::Ack, &[]).await;
        }
        CtlToUi::AudioFrame => {
            // Audio frame from CTL - only process when audio-mode=ctl
            let mode = AudioTransmitMode::try_from(audio_mode.load(Ordering::Relaxed))
                .unwrap_or(AudioTransmitMode::Net);
            if mode != AudioTransmitMode::Ctl {
                // Drop audio from CTL when not in ctl mode
                return;
            }

            // Format: channel_id (1 byte) + encrypted chunk
            if tlv.value.len() < 2 {
                return;
            }

            // Extract channel_id (plaintext first byte) - unused for playback
            let _channel_id = tlv.value[0];

            // Decrypt the rest (SFrame header + encrypted data + auth tag)
            let mut buf: heapless::Vec<u8, 256> = heapless::Vec::new();
            if buf.extend_from_slice(&tlv.value[1..]).is_err() {
                return;
            }
            if sframe_state.unprotect(&[], &mut buf).is_ok() {
                // Parse chunk to extract audio data
                if let Some(parsed) = chunk::parse_chunk(&buf) {
                    let audio_data =
                        &buf[parsed.audio_offset..parsed.audio_offset + parsed.audio_length];
                    if let Some(frame) = Frame::from_bytes(audio_data) {
                        playback_channel.send(frame).await;
                    }
                }
            }
        }
        CtlToUi::AudioStart | CtlToUi::AudioEnd => {
            // Audio stream markers from CTL - could be used for UI feedback
            // (e.g., LED indication). For now, silently ignore.
        }
        CtlToUi::AdjVolume => {
            if tlv.value.len() != 2 {
                info!(
                    "ui: invalid adjust volume payload length: {}",
                    tlv.value.len()
                );
                to_mgmt.must_write_tlv(UiToCtl::Error, b"volume").await;
                return;
            }

            let Ok(direction) = AdjDirection::try_from(tlv.value[0]) else {
                info!("ui: invalid adjust volume direction: {}", tlv.value[0]);
                to_mgmt.must_write_tlv(UiToCtl::Error, b"volume").await;
                return;
            };

            let amount = tlv.value[1];
            let current = volume.load(Ordering::Relaxed);
            let next = match direction {
                AdjDirection::Down => current.saturating_sub(amount),
                AdjDirection::Up => current.saturating_add(amount),
            };
            volume.store(next, Ordering::Relaxed);
            to_mgmt.must_write_tlv(UiToCtl::Volume, &[next]).await;
        }
        CtlToUi::GetMicPreamp => {
            let preamp = mic_preamp.load(Ordering::Relaxed);
            info!("ui: get mic preamp = {}", preamp);
            to_mgmt.must_write_tlv(UiToCtl::MicPreamp, &[preamp]).await;
        }
        CtlToUi::SetMicPreamp => {
            if tlv.value.len() != 1 {
                info!(
                    "ui: invalid set mic preamp payload length: {}",
                    tlv.value.len()
                );
                to_mgmt.must_write_tlv(UiToCtl::Error, b"mic-preamp").await;
                return;
            }

            let preamp = tlv.value[0];
            info!("ui: set mic preamp = {}", preamp);
            mic_preamp.store(preamp, Ordering::Relaxed);
            to_mgmt.must_write_tlv(UiToCtl::Ack, &[]).await;
        }
        CtlToUi::AdjMicPreamp => {
            if tlv.value.len() != 2 {
                info!(
                    "ui: invalid adjust mic preamp payload length: {}",
                    tlv.value.len()
                );
                to_mgmt.must_write_tlv(UiToCtl::Error, b"mic-preamp").await;
                return;
            }

            let Ok(direction) = AdjDirection::try_from(tlv.value[0]) else {
                info!("ui: invalid adjust mic preamp direction: {}", tlv.value[0]);
                to_mgmt.must_write_tlv(UiToCtl::Error, b"mic-preamp").await;
                return;
            };

            let amount = tlv.value[1];
            let current = mic_preamp.load(Ordering::Relaxed);
            let next = match direction {
                AdjDirection::Down => current.saturating_sub(amount),
                AdjDirection::Up => current.saturating_add(amount),
            };
            mic_preamp.store(next, Ordering::Relaxed);
            to_mgmt.must_write_tlv(UiToCtl::MicPreamp, &[next]).await;
        }
    }
}

async fn handle_net<M>(tlv: Tlv<NetToUi>, to_mgmt: &mut M) -> Option<Frame>
where
    M: WriteTlv<UiToCtl>,
{
    match tlv.tlv_type {
        NetToUi::CircularPing => {
            info!("ui: net circular ping -> mgmt");
            to_mgmt
                .must_write_tlv(UiToCtl::CircularPing, &tlv.value)
                .await;
            None
        }
        NetToUi::AudioFrame => {
            if let Some(frame) = Frame::from_bytes(&tlv.value) {
                Some(frame)
            } else {
                info!("ui: invalid audio frame size: {}", tlv.value.len());
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::mocks::{MockDelay, mock_i2c_with_eeprom};
    use crate::shared::{Tlv, Value};

    /// Mock writer that captures TLVs
    struct MockTlvWriter {
        written: std::vec::Vec<(UiToCtl, std::vec::Vec<u8>)>,
    }

    impl MockTlvWriter {
        fn new() -> Self {
            Self {
                written: std::vec::Vec::new(),
            }
        }
    }

    impl WriteTlv<UiToCtl> for MockTlvWriter {
        type Error = ();

        async fn write_tlv(&mut self, tlv_type: UiToCtl, value: &[u8]) -> Result<(), ()> {
            self.written.push((tlv_type, value.to_vec()));
            Ok(())
        }
    }

    /// Dummy writer for to_net (not used in EEPROM tests)
    struct DummyNetWriter;

    impl WriteTlv<UiToNet> for DummyNetWriter {
        type Error = ();

        async fn write_tlv(&mut self, _: UiToNet, _: &[u8]) -> Result<(), ()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn tlv_get_version() {
        let mut to_mgmt = MockTlvWriter::new();
        let mut to_net = DummyNetWriter;
        let mut i2c = mock_i2c_with_eeprom();
        let mut delay = MockDelay;

        // Set a known version
        {
            let mut eeprom = Eeprom::new(&mut i2c, &mut delay);
            eeprom.set_version(0xaabbccdd).unwrap();
        }

        // Create GetVersion TLV
        let tlv = Tlv {
            tlv_type: CtlToUi::GetVersion,
            value: Value::new(),
        };

        let loopback_mode = AtomicU8::new(UiLoopbackMode::Off as u8);
        let logs_enabled = AtomicBool::new(true);
        let volume = AtomicU8::new(255);
        let audio_mode = AtomicU8::new(AudioTransmitMode::Net as u8);
        let audio_received_path = AtomicU8::new(UiAudioReceivedPath::Headphones as u8);
        let playback_channel: Channel<CriticalSectionRawMutex, Frame, 4> = Channel::new();
        let mic_preamp = AtomicU8::new(255);
        let mut sframe_state = sframe::SFrameState::new(&[0u8; 16], 0);
        handle_mgmt(
            tlv,
            &mut to_mgmt,
            &mut to_net,
            &mut i2c,
            &mut delay,
            &loopback_mode,
            &logs_enabled,
            &volume,
            &audio_mode,
            &audio_received_path,
            &mic_preamp,
            &mut sframe_state,
            &playback_channel,
            &crate::shared::NoOpBoard,
        )
        .await;

        assert_eq!(to_mgmt.written.len(), 1);
        assert_eq!(to_mgmt.written[0].0, UiToCtl::Version);
        // Version 0xaabbccdd sent as big-endian bytes
        assert_eq!(to_mgmt.written[0].1, &[0xaa, 0xbb, 0xcc, 0xdd]);
    }

    #[tokio::test]
    async fn tlv_set_version() {
        let mut to_mgmt = MockTlvWriter::new();
        let mut to_net = DummyNetWriter;
        let mut i2c = mock_i2c_with_eeprom();
        let mut delay = MockDelay;

        // Create SetVersion TLV with version 0x11223344 (big-endian bytes)
        let mut value: Value = Value::new();
        value.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]).unwrap();
        let tlv = Tlv {
            tlv_type: CtlToUi::SetVersion,
            value,
        };

        let loopback_mode = AtomicU8::new(UiLoopbackMode::Off as u8);
        let logs_enabled = AtomicBool::new(true);
        let volume = AtomicU8::new(255);
        let audio_mode = AtomicU8::new(AudioTransmitMode::Net as u8);
        let audio_received_path = AtomicU8::new(UiAudioReceivedPath::Headphones as u8);
        let playback_channel: Channel<CriticalSectionRawMutex, Frame, 4> = Channel::new();
        let mic_preamp = AtomicU8::new(255);
        let mut sframe_state = sframe::SFrameState::new(&[0u8; 16], 0);
        handle_mgmt(
            tlv,
            &mut to_mgmt,
            &mut to_net,
            &mut i2c,
            &mut delay,
            &loopback_mode,
            &logs_enabled,
            &volume,
            &audio_mode,
            &audio_received_path,
            &mic_preamp,
            &mut sframe_state,
            &playback_channel,
            &crate::shared::NoOpBoard,
        )
        .await;

        // Verify version was set and Ack was sent
        assert_eq!(to_mgmt.written.len(), 1);
        assert_eq!(to_mgmt.written[0].0, UiToCtl::Ack);
        let mut eeprom = Eeprom::new(&mut i2c, &mut delay);
        assert_eq!(eeprom.get_version().unwrap(), 0x11223344);
    }

    #[tokio::test]
    async fn tlv_get_sframe_key() {
        let mut to_mgmt = MockTlvWriter::new();
        let mut to_net = DummyNetWriter;
        let mut i2c = mock_i2c_with_eeprom();
        let mut delay = MockDelay;

        // Set a known key
        let key = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        {
            let mut eeprom = Eeprom::new(&mut i2c, &mut delay);
            eeprom.set_sframe_key(&key).unwrap();
        }

        // Create GetSFrameKey TLV
        let tlv = Tlv {
            tlv_type: CtlToUi::GetSFrameKey,
            value: Value::new(),
        };

        let loopback_mode = AtomicU8::new(UiLoopbackMode::Off as u8);
        let logs_enabled = AtomicBool::new(true);
        let volume = AtomicU8::new(255);
        let audio_mode = AtomicU8::new(AudioTransmitMode::Net as u8);
        let audio_received_path = AtomicU8::new(UiAudioReceivedPath::Headphones as u8);
        let playback_channel: Channel<CriticalSectionRawMutex, Frame, 4> = Channel::new();
        let mic_preamp = AtomicU8::new(255);
        let mut sframe_state = sframe::SFrameState::new(&[0u8; 16], 0);
        handle_mgmt(
            tlv,
            &mut to_mgmt,
            &mut to_net,
            &mut i2c,
            &mut delay,
            &loopback_mode,
            &logs_enabled,
            &volume,
            &audio_mode,
            &audio_received_path,
            &mic_preamp,
            &mut sframe_state,
            &playback_channel,
            &crate::shared::NoOpBoard,
        )
        .await;

        assert_eq!(to_mgmt.written.len(), 1);
        assert_eq!(to_mgmt.written[0].0, UiToCtl::SFrameKey);
        assert_eq!(to_mgmt.written[0].1, &key);
    }

    #[tokio::test]
    async fn tlv_set_sframe_key() {
        let mut to_mgmt = MockTlvWriter::new();
        let mut to_net = DummyNetWriter;
        let mut i2c = mock_i2c_with_eeprom();
        let mut delay = MockDelay;

        // Create SetSFrameKey TLV
        let key = [
            0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
            0x99, 0x00,
        ];
        let mut value: Value = Value::new();
        value.extend_from_slice(&key).unwrap();
        let tlv = Tlv {
            tlv_type: CtlToUi::SetSFrameKey,
            value,
        };

        let loopback_mode = AtomicU8::new(UiLoopbackMode::Off as u8);
        let logs_enabled = AtomicBool::new(true);
        let volume = AtomicU8::new(255);
        let audio_mode = AtomicU8::new(AudioTransmitMode::Net as u8);
        let audio_received_path = AtomicU8::new(UiAudioReceivedPath::Headphones as u8);
        let playback_channel: Channel<CriticalSectionRawMutex, Frame, 4> = Channel::new();
        let mic_preamp = AtomicU8::new(255);
        let mut sframe_state = sframe::SFrameState::new(&[0u8; 16], 0);
        handle_mgmt(
            tlv,
            &mut to_mgmt,
            &mut to_net,
            &mut i2c,
            &mut delay,
            &loopback_mode,
            &logs_enabled,
            &volume,
            &audio_mode,
            &audio_received_path,
            &mic_preamp,
            &mut sframe_state,
            &playback_channel,
            &crate::shared::NoOpBoard,
        )
        .await;

        // Verify key was set and Ack was sent
        assert_eq!(to_mgmt.written.len(), 1);
        assert_eq!(to_mgmt.written[0].0, UiToCtl::Ack);
        let mut eeprom = Eeprom::new(&mut i2c, &mut delay);
        assert_eq!(eeprom.get_sframe_key().unwrap(), key);
    }

    #[tokio::test]
    async fn tlv_blaster_send_returns_ack() {
        let mut to_mgmt = MockTlvWriter::new();
        let mut to_net = DummyNetWriter;
        let mut i2c = mock_i2c_with_eeprom();
        let mut delay = MockDelay;

        let tlv = Tlv {
            tlv_type: CtlToUi::BlasterSend,
            value: Value::from_slice(&[0x55; 32]).unwrap(),
        };

        let loopback_mode = AtomicU8::new(UiLoopbackMode::Off as u8);
        let logs_enabled = AtomicBool::new(true);
        let volume = AtomicU8::new(255);
        let audio_mode = AtomicU8::new(AudioTransmitMode::Net as u8);
        let audio_received_path = AtomicU8::new(UiAudioReceivedPath::Headphones as u8);
        let playback_channel: Channel<CriticalSectionRawMutex, Frame, 4> = Channel::new();
        let mic_preamp = AtomicU8::new(255);
        let mut sframe_state = sframe::SFrameState::new(&[0u8; 16], 0);
        handle_mgmt(
            tlv,
            &mut to_mgmt,
            &mut to_net,
            &mut i2c,
            &mut delay,
            &loopback_mode,
            &logs_enabled,
            &volume,
            &audio_mode,
            &audio_received_path,
            &mic_preamp,
            &mut sframe_state,
            &playback_channel,
            &crate::shared::NoOpBoard,
        )
        .await;

        assert_eq!(to_mgmt.written.len(), 1);
        assert_eq!(to_mgmt.written[0].0, UiToCtl::Ack);
    }

    #[tokio::test]
    async fn tlv_set_version_invalid_length() {
        let mut to_mgmt = MockTlvWriter::new();
        let mut to_net = DummyNetWriter;
        let mut i2c = mock_i2c_with_eeprom();
        let mut delay = MockDelay;

        // Create SetVersion TLV with only 2 bytes (invalid)
        let mut value: Value = Value::new();
        value.extend_from_slice(&[0x11, 0x22]).unwrap();
        let tlv = Tlv {
            tlv_type: CtlToUi::SetVersion,
            value,
        };

        let loopback_mode = AtomicU8::new(UiLoopbackMode::Off as u8);
        let logs_enabled = AtomicBool::new(true);
        let volume = AtomicU8::new(255);
        let audio_mode = AtomicU8::new(AudioTransmitMode::Net as u8);
        let audio_received_path = AtomicU8::new(UiAudioReceivedPath::Headphones as u8);
        let playback_channel: Channel<CriticalSectionRawMutex, Frame, 4> = Channel::new();
        let mic_preamp = AtomicU8::new(255);
        let mut sframe_state = sframe::SFrameState::new(&[0u8; 16], 0);
        handle_mgmt(
            tlv,
            &mut to_mgmt,
            &mut to_net,
            &mut i2c,
            &mut delay,
            &loopback_mode,
            &logs_enabled,
            &volume,
            &audio_mode,
            &audio_received_path,
            &mic_preamp,
            &mut sframe_state,
            &playback_channel,
            &crate::shared::NoOpBoard,
        )
        .await;

        // Version should remain default (0xffffffff) and Error should be sent
        assert_eq!(to_mgmt.written.len(), 1);
        assert_eq!(to_mgmt.written[0].0, UiToCtl::Error);
        let mut eeprom = Eeprom::new(&mut i2c, &mut delay);
        assert_eq!(eeprom.get_version().unwrap(), 0xffffffff);
    }

    #[tokio::test]
    async fn tlv_set_sframe_key_invalid_length() {
        let mut to_mgmt = MockTlvWriter::new();
        let mut to_net = DummyNetWriter;
        let mut i2c = mock_i2c_with_eeprom();
        let mut delay = MockDelay;

        // Create SetSFrameKey TLV with only 8 bytes (invalid)
        let mut value: Value = Value::new();
        value.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        let tlv = Tlv {
            tlv_type: CtlToUi::SetSFrameKey,
            value,
        };

        let loopback_mode = AtomicU8::new(UiLoopbackMode::Off as u8);
        let logs_enabled = AtomicBool::new(true);
        let volume = AtomicU8::new(255);
        let audio_mode = AtomicU8::new(AudioTransmitMode::Net as u8);
        let audio_received_path = AtomicU8::new(UiAudioReceivedPath::Headphones as u8);
        let playback_channel: Channel<CriticalSectionRawMutex, Frame, 4> = Channel::new();
        let mic_preamp = AtomicU8::new(255);
        let mut sframe_state = sframe::SFrameState::new(&[0u8; 16], 0);
        handle_mgmt(
            tlv,
            &mut to_mgmt,
            &mut to_net,
            &mut i2c,
            &mut delay,
            &loopback_mode,
            &logs_enabled,
            &volume,
            &audio_mode,
            &audio_received_path,
            &mic_preamp,
            &mut sframe_state,
            &playback_channel,
            &crate::shared::NoOpBoard,
        )
        .await;

        // Key should remain default (0xff) and Error should be sent
        assert_eq!(to_mgmt.written.len(), 1);
        assert_eq!(to_mgmt.written[0].0, UiToCtl::Error);
        let mut eeprom = Eeprom::new(&mut i2c, &mut delay);
        assert_eq!(eeprom.get_sframe_key().unwrap(), [0xff; 16]);
    }

    #[tokio::test]
    async fn tlv_set_device_id_invalid_length() {
        let mut to_mgmt = MockTlvWriter::new();
        let mut to_net = DummyNetWriter;
        let mut i2c = mock_i2c_with_eeprom();
        let mut delay = MockDelay;

        // Create SetDeviceId TLV with only 3 bytes (invalid)
        let mut value: Value = Value::new();
        value.extend_from_slice(&[1, 2, 3]).unwrap();
        let tlv = Tlv {
            tlv_type: CtlToUi::SetDeviceId,
            value,
        };

        let loopback_mode = AtomicU8::new(UiLoopbackMode::Off as u8);
        let logs_enabled = AtomicBool::new(true);
        let volume = AtomicU8::new(255);
        let audio_mode = AtomicU8::new(AudioTransmitMode::Net as u8);
        let audio_received_path = AtomicU8::new(UiAudioReceivedPath::Headphones as u8);
        let playback_channel: Channel<CriticalSectionRawMutex, Frame, 4> = Channel::new();
        let mic_preamp = AtomicU8::new(255);
        let mut sframe_state = sframe::SFrameState::new(&[0u8; 16], 0);
        handle_mgmt(
            tlv,
            &mut to_mgmt,
            &mut to_net,
            &mut i2c,
            &mut delay,
            &loopback_mode,
            &logs_enabled,
            &volume,
            &audio_mode,
            &audio_received_path,
            &mic_preamp,
            &mut sframe_state,
            &playback_channel,
            &crate::shared::NoOpBoard,
        )
        .await;

        // Device ID should remain default (0xff) and Error should be sent
        assert_eq!(to_mgmt.written.len(), 1);
        assert_eq!(to_mgmt.written[0].0, UiToCtl::Error);
        assert_eq!(to_mgmt.written[0].1, b"length");
        let mut eeprom = Eeprom::new(&mut i2c, &mut delay);
        assert_eq!(eeprom.get_device_id().unwrap(), [0xff; 4]);
    }

    #[tokio::test]
    async fn tlv_get_audio_received_path() {
        let mut to_mgmt = MockTlvWriter::new();
        let mut to_net = DummyNetWriter;
        let mut i2c = mock_i2c_with_eeprom();
        let mut delay = MockDelay;

        let tlv = Tlv {
            tlv_type: CtlToUi::GetAudioReceivedPath,
            value: Value::new(),
        };

        let loopback_mode = AtomicU8::new(UiLoopbackMode::Off as u8);
        let logs_enabled = AtomicBool::new(true);
        let volume = AtomicU8::new(255);
        let audio_mode = AtomicU8::new(AudioTransmitMode::Net as u8);
        let audio_received_path = AtomicU8::new(UiAudioReceivedPath::Ctl as u8);
        let playback_channel: Channel<CriticalSectionRawMutex, Frame, 4> = Channel::new();
        let mic_preamp = AtomicU8::new(255);
        let mut sframe_state = sframe::SFrameState::new(&[0u8; 16], 0);
        handle_mgmt(
            tlv,
            &mut to_mgmt,
            &mut to_net,
            &mut i2c,
            &mut delay,
            &loopback_mode,
            &logs_enabled,
            &volume,
            &audio_mode,
            &audio_received_path,
            &mic_preamp,
            &mut sframe_state,
            &playback_channel,
            &crate::shared::NoOpBoard,
        )
        .await;

        assert_eq!(to_mgmt.written.len(), 1);
        assert_eq!(to_mgmt.written[0].0, UiToCtl::AudioReceivedPath);
        assert_eq!(to_mgmt.written[0].1, &[UiAudioReceivedPath::Ctl as u8]);
    }

    #[tokio::test]
    async fn tlv_set_audio_received_path() {
        let mut to_mgmt = MockTlvWriter::new();
        let mut to_net = DummyNetWriter;
        let mut i2c = mock_i2c_with_eeprom();
        let mut delay = MockDelay;

        let mut value: Value = Value::new();
        value
            .extend_from_slice(&[UiAudioReceivedPath::None as u8])
            .unwrap();
        let tlv = Tlv {
            tlv_type: CtlToUi::SetAudioReceivedPath,
            value,
        };

        let loopback_mode = AtomicU8::new(UiLoopbackMode::Off as u8);
        let logs_enabled = AtomicBool::new(true);
        let volume = AtomicU8::new(255);
        let audio_mode = AtomicU8::new(AudioTransmitMode::Net as u8);
        let audio_received_path = AtomicU8::new(UiAudioReceivedPath::Headphones as u8);
        let playback_channel: Channel<CriticalSectionRawMutex, Frame, 4> = Channel::new();
        let mic_preamp = AtomicU8::new(255);
        let mut sframe_state = sframe::SFrameState::new(&[0u8; 16], 0);
        handle_mgmt(
            tlv,
            &mut to_mgmt,
            &mut to_net,
            &mut i2c,
            &mut delay,
            &loopback_mode,
            &logs_enabled,
            &volume,
            &audio_mode,
            &audio_received_path,
            &mic_preamp,
            &mut sframe_state,
            &playback_channel,
            &crate::shared::NoOpBoard,
        )
        .await;

        assert_eq!(to_mgmt.written.len(), 1);
        assert_eq!(to_mgmt.written[0].0, UiToCtl::Ack);
        assert_eq!(
            audio_received_path.load(Ordering::Relaxed),
            UiAudioReceivedPath::None as u8
        );
    }
}

#[cfg(test)]
mod audio_streaming_tests {
    use super::*;
    use crate::shared::NoOpBoard;
    use crate::shared::ReadTlv;
    use crate::shared::mocks::{
        ControllableButton, MockAudioStream, MockButton, MockDelay, mock_i2c_with_eeprom,
        mock_led_pins,
    };
    use embedded_io_adapters::futures_03::FromFutures;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    type Reader = FromFutures<async_ringbuffer::Reader>;
    type Writer = FromFutures<async_ringbuffer::Writer>;

    fn channel() -> (Writer, Reader) {
        const BUFFER_CAPACITY: usize = 4096;
        let (w, r) = async_ringbuffer::ring_buffer(BUFFER_CAPACITY);
        (FromFutures::new(w), FromFutures::new(r))
    }

    /// Collector for TLVs received from the UI chip on NET interface.
    /// Routes frames to frames_a (Ptt) or frames_b (PttAi) based on channel_id.
    /// Also tracks AudioStart/AudioEnd events.
    struct TlvCollector {
        frames_a: Arc<Mutex<Vec<Vec<u8>>>>,
        frames_b: Arc<Mutex<Vec<Vec<u8>>>>,
        audio_starts: Arc<Mutex<Vec<()>>>,
        audio_ends: Arc<Mutex<Vec<()>>>,
    }

    impl TlvCollector {
        fn new() -> Self {
            Self {
                frames_a: Arc::new(Mutex::new(Vec::new())),
                frames_b: Arc::new(Mutex::new(Vec::new())),
                audio_starts: Arc::new(Mutex::new(Vec::new())),
                audio_ends: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn frames_a(&self) -> Arc<Mutex<Vec<Vec<u8>>>> {
            self.frames_a.clone()
        }

        fn frames_b(&self) -> Arc<Mutex<Vec<Vec<u8>>>> {
            self.frames_b.clone()
        }

        fn audio_starts(&self) -> Arc<Mutex<Vec<()>>> {
            self.audio_starts.clone()
        }

        fn audio_ends(&self) -> Arc<Mutex<Vec<()>>> {
            self.audio_ends.clone()
        }

        async fn collect_from(&self, mut reader: Reader) {
            use crate::shared::{ChannelId, Tlv};
            loop {
                let result: Result<Option<Tlv<UiToNet>>, _> = reader.read_tlv().await;
                if let Ok(Some(tlv)) = result {
                    match tlv.tlv_type {
                        UiToNet::AudioFrame => {
                            if let Some(&channel_id) = tlv.value.first() {
                                let payload = tlv.value[1..].to_vec();
                                match ChannelId::try_from(channel_id) {
                                    Ok(ChannelId::Ptt) => {
                                        self.frames_a.lock().unwrap().push(payload);
                                    }
                                    Ok(ChannelId::PttAi) => {
                                        self.frames_b.lock().unwrap().push(payload);
                                    }
                                    _ => {}
                                }
                            }
                        }
                        UiToNet::AudioStart => {
                            self.audio_starts.lock().unwrap().push(());
                        }
                        UiToNet::AudioEnd => {
                            self.audio_ends.lock().unwrap().push(());
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn button_a_sends_audio_frame_a() {
        let (ui_to_mgmt, _mgmt_from_ui) = channel();
        let (_mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, net_from_ui) = channel();
        let (_net_to_ui, ui_from_net) = channel();

        let (button_a, button_a_ctrl) = ControllableButton::new();

        let collector = TlvCollector::new();
        let frames_a = collector.frames_a();

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                button_a,
                MockButton,
                MockButton,
                mock_i2c_with_eeprom(),
                MockDelay,
                MockAudioStream::new(),
                NoOpBoard,
            ) => unreachable!(),
            _ = collector.collect_from(net_from_ui) => unreachable!(),
            _ = async {
                // Wait for startup tone to complete (50 frames × 5ms = 250ms)
                tokio::time::sleep(Duration::from_millis(300)).await;

                // Press button A
                button_a_ctrl.press().await;

                // Wait for at least 2 audio frames (5ms each + margin)
                tokio::time::sleep(Duration::from_millis(100)).await;

                // Release button A
                button_a_ctrl.release().await;

                // Wait a bit to ensure no more frames after release
                tokio::time::sleep(Duration::from_millis(30)).await;
            } => {}
        }

        // Should have received at least 2 AudioFrameA TLVs while button was held
        let frames = frames_a.lock().unwrap();
        assert!(
            frames.len() >= 2,
            "Expected at least 2 frames, got {}",
            frames.len()
        );

        // Each frame should be 183-184 bytes:
        // 6 (chunk header) + 160 (A-law audio) + 1-2 (SFrame header) + 16 (auth tag)
        // SFrame header size varies: 1 byte when counter < 8, 2 bytes when counter >= 8
        for frame in frames.iter() {
            assert!(
                frame.len() >= 183 && frame.len() <= 184,
                "Frame should be 183-184 bytes (encrypted chunk), got {}",
                frame.len()
            );
        }
    }

    #[tokio::test]
    async fn mic_button_sends_audio_frame_a() {
        let (ui_to_mgmt, _mgmt_from_ui) = channel();
        let (_mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, net_from_ui) = channel();
        let (_net_to_ui, ui_from_net) = channel();

        let (button_mic, button_mic_ctrl) = ControllableButton::new();

        let collector = TlvCollector::new();
        let frames_a = collector.frames_a();
        let frames_b = collector.frames_b();

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                MockButton,
                MockButton,
                button_mic,
                mock_i2c_with_eeprom(),
                MockDelay,
                MockAudioStream::new(),
                NoOpBoard,
            ) => unreachable!(),
            _ = collector.collect_from(net_from_ui) => unreachable!(),
            _ = async {
                // Wait for startup tone to complete (50 frames × 5ms = 250ms)
                tokio::time::sleep(Duration::from_millis(300)).await;

                // Press mic button (active-low)
                button_mic_ctrl.press_active_low().await;

                // Wait for at least 2 audio frames
                tokio::time::sleep(Duration::from_millis(100)).await;

                // Release mic button (active-low)
                button_mic_ctrl.release_active_low().await;

                // Wait a bit
                tokio::time::sleep(Duration::from_millis(30)).await;
            } => {}
        }

        // Mic button should send AudioFrameA (same as button A)
        let frames = frames_a.lock().unwrap();
        assert!(
            frames.len() >= 2,
            "Expected at least 2 AudioFrameA frames from mic button, got {}",
            frames.len()
        );

        // Should have no AudioFrameB
        assert_eq!(
            frames_b.lock().unwrap().len(),
            0,
            "Mic button should not send AudioFrameB"
        );
    }

    #[tokio::test]
    async fn button_b_sends_audio_frame_b() {
        let (ui_to_mgmt, _mgmt_from_ui) = channel();
        let (_mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, net_from_ui) = channel();
        let (_net_to_ui, ui_from_net) = channel();

        let (button_b, button_b_ctrl) = ControllableButton::new();

        let collector = TlvCollector::new();
        let frames_b = collector.frames_b();

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                MockButton,
                button_b,
                MockButton,
                mock_i2c_with_eeprom(),
                MockDelay,
                MockAudioStream::new(),
                NoOpBoard,
            ) => unreachable!(),
            _ = collector.collect_from(net_from_ui) => unreachable!(),
            _ = async {
                // Wait for startup tone to complete (50 frames × 5ms = 250ms)
                tokio::time::sleep(Duration::from_millis(300)).await;

                // Press button B
                button_b_ctrl.press().await;

                // Wait for at least 2 audio frames
                tokio::time::sleep(Duration::from_millis(100)).await;

                // Release button B
                button_b_ctrl.release().await;

                // Wait a bit
                tokio::time::sleep(Duration::from_millis(30)).await;
            } => {}
        }

        // Should have received AudioFrameB TLVs (PttAi channel)
        let frames = frames_b.lock().unwrap();
        assert!(
            frames.len() >= 2,
            "Expected at least 2 frames, got {}",
            frames.len()
        );

        // Each frame should be 187-188 bytes:
        // 10 (AIRequest chunk header) + 160 (A-law audio) + 1-2 (SFrame header) + 16 (auth tag)
        // SFrame header size varies: 1 byte when counter < 8, 2 bytes when counter >= 8
        for frame in frames.iter() {
            assert!(
                frame.len() >= 187 && frame.len() <= 188,
                "Frame should be 187-188 bytes (encrypted AIRequest chunk), got {}",
                frame.len()
            );
        }
    }

    #[tokio::test]
    async fn no_audio_when_button_not_pressed() {
        let (ui_to_mgmt, _mgmt_from_ui) = channel();
        let (_mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, net_from_ui) = channel();
        let (_net_to_ui, ui_from_net) = channel();

        let collector = TlvCollector::new();
        let frames_a = collector.frames_a();
        let frames_b = collector.frames_b();

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                MockButton,
                MockButton,
                MockButton,
                mock_i2c_with_eeprom(),
                MockDelay,
                MockAudioStream::new(),
                NoOpBoard,
            ) => unreachable!(),
            _ = collector.collect_from(net_from_ui) => unreachable!(),
            _ = async {
                // Wait for startup tone + extra time without pressing any button
                tokio::time::sleep(Duration::from_millis(350)).await;
            } => {}
        }

        // Should have received no audio frames
        assert_eq!(frames_a.lock().unwrap().len(), 0, "Should have no A frames");
        assert_eq!(frames_b.lock().unwrap().len(), 0, "Should have no B frames");
    }

    #[tokio::test]
    async fn audio_stops_after_button_release() {
        let (ui_to_mgmt, _mgmt_from_ui) = channel();
        let (_mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, net_from_ui) = channel();
        let (_net_to_ui, ui_from_net) = channel();

        let (button_a, button_a_ctrl) = ControllableButton::new();

        let collector = TlvCollector::new();
        let frames_a = collector.frames_a();

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                button_a,
                MockButton,
                MockButton,
                mock_i2c_with_eeprom(),
                MockDelay,
                MockAudioStream::new(),
                NoOpBoard,
            ) => unreachable!(),
            _ = collector.collect_from(net_from_ui) => unreachable!(),
            _ = async {
                // Wait for startup tone to complete
                tokio::time::sleep(Duration::from_millis(300)).await;

                // Press button A briefly
                button_a_ctrl.press().await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                button_a_ctrl.release().await;

                // Record frame count after release
                tokio::time::sleep(Duration::from_millis(20)).await;
                let count_after_release = frames_a.lock().unwrap().len();

                // Wait more and verify no new frames
                tokio::time::sleep(Duration::from_millis(100)).await;
                let count_later = frames_a.lock().unwrap().len();

                assert_eq!(
                    count_after_release, count_later,
                    "No new frames should arrive after button release"
                );
            } => {}
        }
    }

    #[tokio::test]
    async fn first_button_controls_when_both_pressed() {
        let (ui_to_mgmt, _mgmt_from_ui) = channel();
        let (_mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, net_from_ui) = channel();
        let (_net_to_ui, ui_from_net) = channel();

        let (button_a, button_a_ctrl) = ControllableButton::new();
        let (button_b, button_b_ctrl) = ControllableButton::new();

        let collector = TlvCollector::new();
        let frames_a = collector.frames_a();
        let frames_b = collector.frames_b();

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                button_a,
                button_b,
                MockButton,
                mock_i2c_with_eeprom(),
                MockDelay,
                MockAudioStream::new(),
                NoOpBoard,
            ) => unreachable!(),
            _ = collector.collect_from(net_from_ui) => unreachable!(),
            _ = async {
                // Wait for startup tone to complete
                tokio::time::sleep(Duration::from_millis(300)).await;

                // Press button A first
                button_a_ctrl.press().await;
                tokio::time::sleep(Duration::from_millis(30)).await;

                // Now press button B while A is still held
                button_b_ctrl.press().await;
                tokio::time::sleep(Duration::from_millis(50)).await;

                // Release button B (should have no effect since A was first)
                button_b_ctrl.release().await;
                tokio::time::sleep(Duration::from_millis(30)).await;

                // Release button A
                button_a_ctrl.release().await;
                tokio::time::sleep(Duration::from_millis(30)).await;
            } => {}
        }

        // Should have received only AudioFrameA TLVs (first button controls)
        let a_frames = frames_a.lock().unwrap();
        let b_frames = frames_b.lock().unwrap();

        assert!(
            a_frames.len() >= 2,
            "Expected AudioFrameA frames, got {}",
            a_frames.len()
        );
        assert_eq!(
            b_frames.len(),
            0,
            "Should have no AudioFrameB frames when A was pressed first"
        );
    }

    /// Helper to encrypt a frame for testing in hactar format.
    /// Returns: channel_id (1 byte) + encrypted chunk (SFrame header + encrypted data + auth tag)
    fn encrypt_frame_for_test(
        frame: &crate::ui::Frame,
        sframe: &mut sframe::SFrameState,
    ) -> heapless::Vec<u8, 256> {
        use crate::shared::{ChannelId, chunk};

        // Serialize frame into chunk format
        let mut chunk_buf = [0u8; 200];
        let chunk_len = chunk::serialize_media_chunk(frame.as_bytes(), false, &mut chunk_buf);

        // Encrypt the chunk
        let mut encrypted: heapless::Vec<u8, 256> = heapless::Vec::new();
        encrypted
            .extend_from_slice(&chunk_buf[..chunk_len])
            .unwrap();
        sframe.protect(&[], &mut encrypted).unwrap();

        // Build output: channel_id (plaintext) + encrypted chunk
        let mut out: heapless::Vec<u8, 256> = heapless::Vec::new();
        out.push(ChannelId::Ptt as u8).unwrap();
        out.extend_from_slice(&encrypted).unwrap();
        out
    }

    #[tokio::test]
    async fn net_audio_frame_plays_out() {
        use crate::shared::mocks::CapturingAudioStream;
        use crate::shared::{MIN_START_LEVEL, WriteTlv};
        use audio_codec_algorithms::{decode_alaw, encode_alaw};

        let (ui_to_mgmt, _mgmt_from_ui) = channel();
        let (_mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, _net_from_ui) = channel();
        let (mut net_to_ui, ui_from_net) = channel();

        let (audio_stream, written_frames) = CapturingAudioStream::new();

        // Create SFrame state with default EEPROM key (all 0xFF, not zeros)
        let mut sframe_state = sframe::SFrameState::new(&[0xff; 16], 0);

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                MockButton,
                MockButton,
                MockButton,
                mock_i2c_with_eeprom(),
                MockDelay,
                audio_stream,
                NoOpBoard,
            ) => unreachable!(),
            _ = async {
                // Wait for startup tone to complete (50 frames × 5ms = 250ms)
                tokio::time::sleep(Duration::from_millis(300)).await;

                // Send enough frames to fill jitter buffer past MIN_START_LEVEL
                for _ in 0..MIN_START_LEVEL {
                    let padding_frame = crate::ui::Frame::default();
                    let encrypted = encrypt_frame_for_test(&padding_frame, &mut sframe_state);
                    net_to_ui
                        .write_tlv(crate::shared::NetToUi::AudioFrame, &encrypted)
                        .await
                        .unwrap();
                }

                // Create a test frame with known A-law encoded data
                // Use encode_alaw to get predictable decoded values
                let mut test_frame = crate::ui::Frame::default();
                test_frame.0[0] = encode_alaw(1000);  // Encode known PCM values
                test_frame.0[1] = encode_alaw(2000);
                test_frame.0[159] = encode_alaw(3000); // Last sample in 160-byte frame

                // Encrypt and send the audio frame from NET to UI
                let encrypted = encrypt_frame_for_test(&test_frame, &mut sframe_state);
                net_to_ui
                    .write_tlv(crate::shared::NetToUi::AudioFrame, &encrypted)
                    .await
                    .unwrap();

                // Wait for the frames to be processed and played
                tokio::time::sleep(Duration::from_millis(200)).await;
            } => {}
        }

        // Verify the frame was played out
        let frames = written_frames.lock().unwrap();
        assert!(
            frames.len() >= 1,
            "Expected at least 1 playback frame, got {}",
            frames.len()
        );

        // After decode, stereo frame has L/R pairs: stereo[0]=L0, stereo[1]=R0, stereo[2]=L1, ...
        // So frame.0[i] (A-law) -> stereo.0[i*2] and stereo.0[i*2+1] (both same decoded value)
        let expected_0 = decode_alaw(encode_alaw(1000)) as u16;
        let expected_1 = decode_alaw(encode_alaw(2000)) as u16;
        let expected_last = decode_alaw(encode_alaw(3000)) as u16;

        // Find our test frame (check stereo positions)
        let found = frames
            .iter()
            .any(|f| f.0[0] == expected_0 && f.0[2] == expected_1 && f.0[159 * 2] == expected_last);
        assert!(found, "Test frame should have been played out");
    }

    #[tokio::test]
    async fn multiple_net_audio_frames_play_in_order() {
        use crate::shared::mocks::CapturingAudioStream;
        use crate::shared::{MIN_START_LEVEL, WriteTlv};
        use audio_codec_algorithms::{decode_alaw, encode_alaw};

        let (ui_to_mgmt, _mgmt_from_ui) = channel();
        let (_mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, _net_from_ui) = channel();
        let (mut net_to_ui, ui_from_net) = channel();

        let (audio_stream, written_frames) = CapturingAudioStream::new();

        // Create SFrame state with default EEPROM key (all 0xFF, not zeros)
        let mut sframe_state = sframe::SFrameState::new(&[0xff; 16], 0);

        // Pre-compute expected decoded values for markers 1000, 2000, 3000
        let markers: Vec<(u8, u16)> = (0..3)
            .map(|i| {
                let pcm_value = 1000 + i * 1000;
                let alaw = encode_alaw(pcm_value);
                let decoded = decode_alaw(alaw) as u16;
                (alaw, decoded)
            })
            .collect();

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                MockButton,
                MockButton,
                MockButton,
                mock_i2c_with_eeprom(),
                MockDelay,
                audio_stream,
                NoOpBoard,
            ) => unreachable!(),
            _ = async {
                // Wait for startup tone to complete (50 frames × 5ms = 250ms)
                tokio::time::sleep(Duration::from_millis(300)).await;

                // Send padding frames to fill jitter buffer past MIN_START_LEVEL
                for _ in 0..MIN_START_LEVEL {
                    let padding_frame = crate::ui::Frame::default();
                    let encrypted = encrypt_frame_for_test(&padding_frame, &mut sframe_state);
                    net_to_ui
                        .write_tlv(crate::shared::NetToUi::AudioFrame, &encrypted)
                        .await
                        .unwrap();
                }

                // Send multiple frames with distinct A-law markers
                for (alaw, _) in &markers {
                    let mut frame = crate::ui::Frame::default();
                    frame.0[0] = *alaw;
                    let encrypted = encrypt_frame_for_test(&frame, &mut sframe_state);
                    net_to_ui
                        .write_tlv(crate::shared::NetToUi::AudioFrame, &encrypted)
                        .await
                        .unwrap();
                    // Small delay between sends
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }

                // Wait for all frames to be processed
                tokio::time::sleep(Duration::from_millis(200)).await;
            } => {}
        }

        // Verify frames were played
        let frames = written_frames.lock().unwrap();

        // Get expected decoded values
        let expected_values: Vec<u16> = markers.iter().map(|(_, decoded)| *decoded).collect();

        // Find our test frames (filter by matching any of our expected decoded values)
        // Check stereo.0[0] which is the left channel of the first sample
        let test_frames: Vec<_> = frames
            .iter()
            .filter(|f| expected_values.contains(&f.0[0]))
            .collect();

        assert!(
            test_frames.len() >= 3,
            "Expected at least 3 playback frames, got {}",
            test_frames.len()
        );

        // Verify order (frames should arrive in sequence)
        for (i, frame) in test_frames.iter().enumerate() {
            assert_eq!(
                frame.0[0], expected_values[i],
                "Frame {} should have decoded value {}, got {}",
                i, expected_values[i], frame.0[0]
            );
        }
    }

    #[tokio::test]
    async fn net_audio_frame_forwards_to_ctl_when_received_path_ctl() {
        use crate::shared::mocks::CapturingAudioStream;
        use crate::shared::{MIN_START_LEVEL, WriteTlv};
        use audio_codec_algorithms::decode_alaw;

        let (ui_to_mgmt, mgmt_from_ui) = channel();
        let (mut mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, _net_from_ui) = channel();
        let (mut net_to_ui, ui_from_net) = channel();

        let (audio_stream, written_frames) = CapturingAudioStream::new();
        let mut sframe_state = sframe::SFrameState::new(&[0xff; 16], 0);
        let expected_forwarded = std::sync::Arc::new(std::sync::Mutex::new(None::<Vec<u8>>));
        let expected_forwarded_task = expected_forwarded.clone();
        let mgmt_collector = MgmtTlvCollector::new();
        let expected_playback_sample = decode_alaw(0x5a) as u16;

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                MockButton,
                MockButton,
                MockButton,
                mock_i2c_with_eeprom(),
                MockDelay,
                audio_stream,
                NoOpBoard,
            ) => unreachable!(),
            _ = mgmt_collector.collect_from(mgmt_from_ui) => unreachable!(),
            _ = async {
                tokio::time::sleep(Duration::from_millis(300)).await;

                mgmt_to_ui
                    .write_tlv(CtlToUi::SetAudioReceivedPath, &[UiAudioReceivedPath::Ctl as u8])
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;

                for _ in 0..MIN_START_LEVEL {
                    let padding_frame = crate::ui::Frame::default();
                    let encrypted = encrypt_frame_for_test(&padding_frame, &mut sframe_state);
                    net_to_ui
                        .write_tlv(crate::shared::NetToUi::AudioFrame, &encrypted)
                        .await
                        .unwrap();
                }

                let mut test_frame = crate::ui::Frame::default();
                test_frame.0[0] = 0x5a;
                let encrypted = encrypt_frame_for_test(&test_frame, &mut sframe_state);
                *expected_forwarded_task.lock().unwrap() = Some(encrypted.to_vec());
                net_to_ui
                    .write_tlv(crate::shared::NetToUi::AudioFrame, &encrypted)
                    .await
                    .unwrap();

                tokio::time::sleep(Duration::from_millis(200)).await;
            } => {}
        }

        let forwarded = mgmt_collector.audio_frames.lock().unwrap();
        assert!(
            !forwarded.is_empty(),
            "NET audio should be forwarded to CTL when received path=ctl"
        );
        assert_eq!(
            forwarded.last().unwrap(),
            expected_forwarded.lock().unwrap().as_ref().unwrap()
        );
        let found_locally = written_frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f.0[0] == expected_playback_sample);
        assert!(
            !found_locally,
            "Forwarded NET audio should not also play out locally"
        );
    }

    #[tokio::test]
    async fn net_audio_frame_drops_when_received_path_none() {
        use crate::shared::mocks::CapturingAudioStream;
        use crate::shared::{MIN_START_LEVEL, WriteTlv};
        use audio_codec_algorithms::{decode_alaw, encode_alaw};

        let (ui_to_mgmt, mgmt_from_ui) = channel();
        let (mut mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, _net_from_ui) = channel();
        let (mut net_to_ui, ui_from_net) = channel();

        let (audio_stream, written_frames) = CapturingAudioStream::new();
        let mut sframe_state = sframe::SFrameState::new(&[0xff; 16], 0);
        let mgmt_collector = MgmtTlvCollector::new();
        let test_alaw = encode_alaw(4321);
        let expected_decoded = decode_alaw(test_alaw) as u16;

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                MockButton,
                MockButton,
                MockButton,
                mock_i2c_with_eeprom(),
                MockDelay,
                audio_stream,
                NoOpBoard,
            ) => unreachable!(),
            _ = mgmt_collector.collect_from(mgmt_from_ui) => unreachable!(),
            _ = async {
                tokio::time::sleep(Duration::from_millis(300)).await;

                mgmt_to_ui
                    .write_tlv(CtlToUi::SetAudioReceivedPath, &[UiAudioReceivedPath::None as u8])
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;

                for _ in 0..MIN_START_LEVEL + 1 {
                    let mut test_frame = crate::ui::Frame::default();
                    test_frame.0[0] = test_alaw;
                    let encrypted = encrypt_frame_for_test(&test_frame, &mut sframe_state);
                    net_to_ui
                        .write_tlv(crate::shared::NetToUi::AudioFrame, &encrypted)
                        .await
                        .unwrap();
                }

                tokio::time::sleep(Duration::from_millis(200)).await;
            } => {}
        }

        let found_locally = written_frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f.0[0] == expected_decoded);
        assert!(
            !found_locally,
            "Dropped NET audio should not play out locally"
        );
        assert!(
            mgmt_collector.audio_frames.lock().unwrap().is_empty(),
            "Dropped NET audio should not be forwarded to CTL"
        );
    }

    #[tokio::test]
    async fn net_audio_frame_forwards_and_plays_when_received_path_both() {
        use crate::shared::mocks::CapturingAudioStream;
        use crate::shared::{MIN_START_LEVEL, WriteTlv};
        use audio_codec_algorithms::decode_alaw;

        let (ui_to_mgmt, mgmt_from_ui) = channel();
        let (mut mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, _net_from_ui) = channel();
        let (mut net_to_ui, ui_from_net) = channel();

        let (audio_stream, written_frames) = CapturingAudioStream::new();
        let mut sframe_state = sframe::SFrameState::new(&[0xff; 16], 0);
        let expected_forwarded = std::sync::Arc::new(std::sync::Mutex::new(None::<Vec<u8>>));
        let expected_forwarded_task = expected_forwarded.clone();
        let mgmt_collector = MgmtTlvCollector::new();
        let expected_playback_sample = decode_alaw(0x5a) as u16;

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                MockButton,
                MockButton,
                MockButton,
                mock_i2c_with_eeprom(),
                MockDelay,
                audio_stream,
                NoOpBoard,
            ) => unreachable!(),
            _ = mgmt_collector.collect_from(mgmt_from_ui) => unreachable!(),
            _ = async {
                tokio::time::sleep(Duration::from_millis(300)).await;

                mgmt_to_ui
                    .write_tlv(CtlToUi::SetAudioReceivedPath, &[UiAudioReceivedPath::Both as u8])
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;

                for _ in 0..MIN_START_LEVEL {
                    let padding_frame = crate::ui::Frame::default();
                    let encrypted = encrypt_frame_for_test(&padding_frame, &mut sframe_state);
                    net_to_ui
                        .write_tlv(crate::shared::NetToUi::AudioFrame, &encrypted)
                        .await
                        .unwrap();
                }

                let mut test_frame = crate::ui::Frame::default();
                test_frame.0[0] = 0x5a;
                let encrypted = encrypt_frame_for_test(&test_frame, &mut sframe_state);
                *expected_forwarded_task.lock().unwrap() = Some(encrypted.to_vec());
                net_to_ui
                    .write_tlv(crate::shared::NetToUi::AudioFrame, &encrypted)
                    .await
                    .unwrap();

                tokio::time::sleep(Duration::from_millis(200)).await;
            } => {}
        }

        let forwarded = mgmt_collector.audio_frames.lock().unwrap();
        assert!(
            !forwarded.is_empty(),
            "NET audio should be forwarded to CTL when received path=both"
        );
        assert_eq!(
            forwarded.last().unwrap(),
            expected_forwarded.lock().unwrap().as_ref().unwrap()
        );
        let found_locally = written_frames
            .lock()
            .unwrap()
            .iter()
            .any(|f| f.0[0] == expected_playback_sample);
        assert!(
            found_locally,
            "NET audio should also play locally when received path=both"
        );
    }

    /// Collector for TLVs on the MGMT interface (CTL path).
    /// Captures AudioStart, AudioEnd, and AudioFrame TLVs.
    struct MgmtTlvCollector {
        audio_starts: Arc<Mutex<Vec<()>>>,
        audio_ends: Arc<Mutex<Vec<()>>>,
        audio_frames: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl MgmtTlvCollector {
        fn new() -> Self {
            Self {
                audio_starts: Arc::new(Mutex::new(Vec::new())),
                audio_ends: Arc::new(Mutex::new(Vec::new())),
                audio_frames: Arc::new(Mutex::new(Vec::new())),
            }
        }

        async fn collect_from(&self, mut reader: Reader) {
            use crate::shared::Tlv;
            loop {
                let result: Result<Option<Tlv<UiToCtl>>, _> = reader.read_tlv().await;
                if let Ok(Some(tlv)) = result {
                    match tlv.tlv_type {
                        UiToCtl::AudioStart => {
                            self.audio_starts.lock().unwrap().push(());
                        }
                        UiToCtl::AudioEnd => {
                            self.audio_ends.lock().unwrap().push(());
                        }
                        UiToCtl::AudioFrame => {
                            self.audio_frames.lock().unwrap().push(tlv.value.to_vec());
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn audio_mode_ctl_sends_to_mgmt() {
        use crate::shared::WriteTlv;
        use crate::shared::mocks::InjectableAudioStream;

        let (ui_to_mgmt, mgmt_from_ui) = channel();
        let (mut mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, net_from_ui) = channel();
        let (_net_to_ui, ui_from_net) = channel();

        let (button_a, button_a_ctrl) = ControllableButton::new();
        let (audio_stream, inject_queue, _captured) = InjectableAudioStream::new();

        let mgmt_collector = MgmtTlvCollector::new();
        let net_collector = TlvCollector::new();
        let net_frames = net_collector.frames_a();

        // Pre-load some distinctive audio samples into the mic queue
        {
            let mut queue = inject_queue.lock().unwrap();
            for i in 0..5 {
                let mut frame = StereoFrame::default();
                frame.0[0] = 1000 + i * 100; // Distinctive values
                frame.0[1] = 1000 + i * 100;
                queue.push_back(frame);
            }
        }

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                button_a,
                MockButton,
                MockButton,
                mock_i2c_with_eeprom(),
                MockDelay,
                audio_stream,
                NoOpBoard,
            ) => unreachable!(),
            _ = mgmt_collector.collect_from(mgmt_from_ui) => unreachable!(),
            _ = net_collector.collect_from(net_from_ui) => unreachable!(),
            _ = async {
                // Wait for startup tone
                tokio::time::sleep(Duration::from_millis(300)).await;

                // Set audio mode to CTL
                mgmt_to_ui
                    .write_tlv(CtlToUi::SetAudioTransmitMode, &[AudioTransmitMode::Ctl as u8])
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;

                // Press button A
                button_a_ctrl.press().await;

                // Wait for audio frames
                tokio::time::sleep(Duration::from_millis(150)).await;

                // Release button A
                button_a_ctrl.release().await;

                tokio::time::sleep(Duration::from_millis(50)).await;
            } => {}
        }

        // Verify: AudioStart sent to MGMT
        assert_eq!(
            mgmt_collector.audio_starts.lock().unwrap().len(),
            1,
            "Should have exactly 1 AudioStart on MGMT"
        );

        // Verify: AudioEnd sent to MGMT
        assert_eq!(
            mgmt_collector.audio_ends.lock().unwrap().len(),
            1,
            "Should have exactly 1 AudioEnd on MGMT"
        );

        // Verify: AudioFrames sent to MGMT (not NET)
        let mgmt_frames = mgmt_collector.audio_frames.lock().unwrap();
        assert!(
            mgmt_frames.len() >= 2,
            "Should have at least 2 AudioFrames on MGMT, got {}",
            mgmt_frames.len()
        );

        // Verify: No audio frames sent to NET
        let net_frame_count = net_frames.lock().unwrap().len();
        assert_eq!(
            net_frame_count, 0,
            "Should have 0 AudioFrames on NET when mode=ctl, got {}",
            net_frame_count
        );
    }

    #[tokio::test]
    async fn audio_mode_net_sends_to_net() {
        use crate::shared::WriteTlv;
        use crate::shared::mocks::InjectableAudioStream;

        let (ui_to_mgmt, mgmt_from_ui) = channel();
        let (mut mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, net_from_ui) = channel();
        let (_net_to_ui, ui_from_net) = channel();

        let (button_a, button_a_ctrl) = ControllableButton::new();
        let (audio_stream, inject_queue, _captured) = InjectableAudioStream::new();

        let mgmt_collector = MgmtTlvCollector::new();
        let net_collector = TlvCollector::new();
        let net_frames = net_collector.frames_a();

        // Pre-load audio samples
        {
            let mut queue = inject_queue.lock().unwrap();
            for i in 0..5 {
                let mut frame = StereoFrame::default();
                frame.0[0] = 2000 + i * 100;
                frame.0[1] = 2000 + i * 100;
                queue.push_back(frame);
            }
        }

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                button_a,
                MockButton,
                MockButton,
                mock_i2c_with_eeprom(),
                MockDelay,
                audio_stream,
                NoOpBoard,
            ) => unreachable!(),
            _ = mgmt_collector.collect_from(mgmt_from_ui) => unreachable!(),
            _ = net_collector.collect_from(net_from_ui) => unreachable!(),
            _ = async {
                // Wait for startup tone
                tokio::time::sleep(Duration::from_millis(300)).await;

                // Explicitly set audio mode to NET (should be default, but be explicit)
                mgmt_to_ui
                    .write_tlv(CtlToUi::SetAudioTransmitMode, &[AudioTransmitMode::Net as u8])
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;

                // Press button A
                button_a_ctrl.press().await;

                // Wait for audio frames
                tokio::time::sleep(Duration::from_millis(150)).await;

                // Release button A
                button_a_ctrl.release().await;

                tokio::time::sleep(Duration::from_millis(50)).await;
            } => {}
        }

        // Verify: No AudioStart/AudioEnd on MGMT when mode=net
        assert_eq!(
            mgmt_collector.audio_starts.lock().unwrap().len(),
            0,
            "Should have 0 AudioStart on MGMT when mode=net"
        );
        assert_eq!(
            mgmt_collector.audio_ends.lock().unwrap().len(),
            0,
            "Should have 0 AudioEnd on MGMT when mode=net"
        );

        // Verify: No AudioFrames on MGMT
        assert_eq!(
            mgmt_collector.audio_frames.lock().unwrap().len(),
            0,
            "Should have 0 AudioFrames on MGMT when mode=net"
        );

        // Verify: AudioFrames sent to NET
        let net_frame_count = net_frames.lock().unwrap().len();
        assert!(
            net_frame_count >= 2,
            "Should have at least 2 AudioFrames on NET, got {}",
            net_frame_count
        );

        // Verify: AudioStart/AudioEnd sent to NET
        assert_eq!(
            net_collector.audio_starts().lock().unwrap().len(),
            1,
            "Should have 1 AudioStart on NET when mode=net"
        );
        assert_eq!(
            net_collector.audio_ends().lock().unwrap().len(),
            1,
            "Should have 1 AudioEnd on NET when mode=net"
        );
    }

    #[tokio::test]
    async fn audio_from_ctl_plays_when_mode_ctl() {
        use crate::shared::mocks::CapturingAudioStream;
        use crate::shared::{MIN_START_LEVEL, WriteTlv};
        use audio_codec_algorithms::{decode_alaw, encode_alaw};

        let (ui_to_mgmt, _mgmt_from_ui) = channel();
        let (mut mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, _net_from_ui) = channel();
        let (_net_to_ui, ui_from_net) = channel();

        let (audio_stream, written_frames) = CapturingAudioStream::new();

        // Use default EEPROM key (0xFF)
        let mut sframe_state = sframe::SFrameState::new(&[0xff; 16], 0);

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                MockButton,
                MockButton,
                MockButton,
                mock_i2c_with_eeprom(),
                MockDelay,
                audio_stream,
                NoOpBoard,
            ) => unreachable!(),
            _ = async {
                // Wait for startup tone
                tokio::time::sleep(Duration::from_millis(300)).await;

                // Set audio mode to CTL
                mgmt_to_ui
                    .write_tlv(CtlToUi::SetAudioTransmitMode, &[AudioTransmitMode::Ctl as u8])
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;

                // Send padding frames to fill jitter buffer
                for _ in 0..MIN_START_LEVEL {
                    let padding_frame = crate::ui::Frame::default();
                    let encrypted = encrypt_frame_for_test(&padding_frame, &mut sframe_state);
                    mgmt_to_ui
                        .write_tlv(CtlToUi::AudioFrame, &encrypted)
                        .await
                        .unwrap();
                }

                // Send test frame with known audio
                let mut test_frame = crate::ui::Frame::default();
                test_frame.0[0] = encode_alaw(5000);
                let encrypted = encrypt_frame_for_test(&test_frame, &mut sframe_state);
                mgmt_to_ui
                    .write_tlv(CtlToUi::AudioFrame, &encrypted)
                    .await
                    .unwrap();

                // Wait for processing
                tokio::time::sleep(Duration::from_millis(200)).await;
            } => {}
        }

        // Verify: Frame was played out
        let frames = written_frames.lock().unwrap();
        let expected_decoded = decode_alaw(encode_alaw(5000)) as u16;
        let found = frames.iter().any(|f| f.0[0] == expected_decoded);
        assert!(found, "Test frame from CTL should have been played out");
    }

    #[tokio::test]
    async fn audio_from_ctl_drops_when_mode_net() {
        use crate::shared::mocks::CapturingAudioStream;
        use crate::shared::{MIN_START_LEVEL, WriteTlv};
        use audio_codec_algorithms::{decode_alaw, encode_alaw};

        let (ui_to_mgmt, _mgmt_from_ui) = channel();
        let (mut mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, _net_from_ui) = channel();
        let (_net_to_ui, ui_from_net) = channel();

        let (audio_stream, written_frames) = CapturingAudioStream::new();
        let mut sframe_state = sframe::SFrameState::new(&[0xff; 16], 0);

        // Use a distinctive value that won't appear in startup tone
        let test_alaw = encode_alaw(6000);
        let expected_decoded = decode_alaw(test_alaw) as u16;

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                MockButton,
                MockButton,
                MockButton,
                mock_i2c_with_eeprom(),
                MockDelay,
                audio_stream,
                NoOpBoard,
            ) => unreachable!(),
            _ = async {
                // Wait for startup tone
                tokio::time::sleep(Duration::from_millis(300)).await;

                // Audio mode is NET by default - do NOT change it

                // Send frames from CTL (should be dropped)
                for _ in 0..MIN_START_LEVEL + 2 {
                    let mut frame = crate::ui::Frame::default();
                    frame.0[0] = test_alaw;
                    let encrypted = encrypt_frame_for_test(&frame, &mut sframe_state);
                    mgmt_to_ui
                        .write_tlv(CtlToUi::AudioFrame, &encrypted)
                        .await
                        .unwrap();
                }

                // Wait for processing
                tokio::time::sleep(Duration::from_millis(200)).await;
            } => {}
        }

        // Verify: Our distinctive audio should NOT appear in output
        // (startup tone creates frames, but our test frames should be dropped)
        let frames = written_frames.lock().unwrap();
        let found_our_audio = frames.iter().any(|f| f.0[0] == expected_decoded);
        assert!(
            !found_our_audio,
            "Audio from CTL with value {} should be dropped when mode=net",
            expected_decoded
        );
    }

    #[tokio::test]
    async fn audio_from_net_drops_when_mode_ctl() {
        use crate::shared::mocks::CapturingAudioStream;
        use crate::shared::{MIN_START_LEVEL, WriteTlv};
        use audio_codec_algorithms::{decode_alaw, encode_alaw};

        let (ui_to_mgmt, _mgmt_from_ui) = channel();
        let (mut mgmt_to_ui, ui_from_mgmt) = channel();
        let (ui_to_net, _net_from_ui) = channel();
        let (mut net_to_ui, ui_from_net) = channel();

        let (audio_stream, written_frames) = CapturingAudioStream::new();
        let mut sframe_state = sframe::SFrameState::new(&[0xff; 16], 0);

        // Use a distinctive value that won't appear in startup tone
        let test_alaw = encode_alaw(7000);
        let expected_decoded = decode_alaw(test_alaw) as u16;

        tokio::select! {
            _ = run(
                ui_to_mgmt,
                ui_from_mgmt,
                ui_to_net,
                ui_from_net,
                mock_led_pins(),
                MockButton,
                MockButton,
                MockButton,
                mock_i2c_with_eeprom(),
                MockDelay,
                audio_stream,
                NoOpBoard,
            ) => unreachable!(),
            _ = async {
                // Wait for startup tone
                tokio::time::sleep(Duration::from_millis(300)).await;

                // Set audio mode to CTL
                mgmt_to_ui
                    .write_tlv(CtlToUi::SetAudioTransmitMode, &[AudioTransmitMode::Ctl as u8])
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;

                // Send frames from NET (should be dropped when mode=ctl)
                for _ in 0..MIN_START_LEVEL + 2 {
                    let mut frame = crate::ui::Frame::default();
                    frame.0[0] = test_alaw;
                    let encrypted = encrypt_frame_for_test(&frame, &mut sframe_state);
                    net_to_ui
                        .write_tlv(crate::shared::NetToUi::AudioFrame, &encrypted)
                        .await
                        .unwrap();
                }

                // Wait for processing
                tokio::time::sleep(Duration::from_millis(200)).await;
            } => {}
        }

        // Verify: Our distinctive audio should NOT appear in output
        // (startup tone creates frames, but our test frames should be dropped)
        let frames = written_frames.lock().unwrap();
        let found_our_audio = frames.iter().any(|f| f.0[0] == expected_decoded);
        assert!(
            !found_our_audio,
            "Audio from NET with value {} should be dropped when mode=ctl",
            expected_decoded
        );
    }
}

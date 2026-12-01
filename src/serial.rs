use std::io;

use prost::Message;

use crate::crypto::ChannelKey;
use crate::meshtastic_proto;
use crate::serial_framing::{self, FrameReader};

const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const FRAME_WRITE_DEADLINE: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(100)
} else {
    std::time::Duration::from_secs(5)
};

#[derive(Debug)]
pub enum FrameWriteError {
    /// No byte of the frame reached the port; the stream is intact.
    Dropped(io::Error),
    /// The frame was cut short; the stream is out of sync with the radio.
    Truncated(io::Error),
}

impl std::fmt::Display for FrameWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dropped(e) => write!(f, "frame dropped: {e}"),
            Self::Truncated(e) => write!(f, "frame truncated: {e}"),
        }
    }
}

impl std::error::Error for FrameWriteError {}

impl From<FrameWriteError> for io::Error {
    fn from(e: FrameWriteError) -> Self {
        match e {
            FrameWriteError::Dropped(e) | FrameWriteError::Truncated(e) => e,
        }
    }
}

/// Write a whole frame, riding out write timeouts until the write deadline has passed.
/// Gives up without writing anything only if the first byte cannot be written.
pub fn write_frame(
    serial: &mut dyn serialport::SerialPort,
    frame: &[u8],
) -> Result<(), FrameWriteError> {
    let give_up = std::time::Instant::now() + FRAME_WRITE_DEADLINE;
    let mut written = 0;
    while written < frame.len() {
        let err = match serial.write(&frame[written..]) {
            Ok(0) => io::Error::new(io::ErrorKind::WriteZero, "serial port accepted no bytes"),
            Ok(n) => {
                written += n;
                continue;
            }
            Err(e) => e,
        };
        let transient = matches!(
            err.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        );
        if transient && std::time::Instant::now() < give_up {
            continue;
        }
        return Err(if written == 0 {
            FrameWriteError::Dropped(err)
        } else {
            FrameWriteError::Truncated(err)
        });
    }
    Ok(())
}

pub enum RadioFrame {
    Packet(meshtastic_proto::MeshPacket),
    Rebooted,
    Other,
}

pub fn decode_frame(payload: &[u8]) -> RadioFrame {
    match meshtastic_proto::FromRadio::decode(payload) {
        Ok(from_radio) => match from_radio.payload_variant {
            Some(meshtastic_proto::from_radio::PayloadVariant::Packet(p)) => RadioFrame::Packet(p),
            Some(meshtastic_proto::from_radio::PayloadVariant::Rebooted(true)) => RadioFrame::Rebooted,
            Some(_) => {
                log::debug!("ignoring non-packet FromRadio variant");
                RadioFrame::Other
            }
            None => RadioFrame::Other,
        },
        Err(e) => {
            log::warn!("failed to decode FromRadio: {e}");
            RadioFrame::Other
        }
    }
}

/// Wrap a MeshPacket in ToRadio, frame it, and write to the serial port.
pub fn write_packet(
    serial: &mut dyn serialport::SerialPort,
    packet: meshtastic_proto::MeshPacket,
) -> Result<(), FrameWriteError> {
    let to_radio = meshtastic_proto::ToRadio {
        payload_variant: Some(meshtastic_proto::to_radio::PayloadVariant::Packet(packet)),
    };
    let payload = to_radio.encode_to_vec();
    let frame = serial_framing::frame_payload(&payload);
    write_frame(serial, &frame)
}

#[derive(Debug, Clone, Default)]
pub struct RadioInfo {
    pub my_node_num: u32,
    pub modem_preset: i32,
    pub use_preset: bool,
    pub region: i32,
    pub channels: Vec<meshtastic_proto::Channel>,
    pub mqtt: Option<meshtastic_proto::module_config::MqttConfig>,
}

impl RadioInfo {
    pub fn channel_keys(&self) -> Vec<ChannelKey> {
        self.channels
            .iter()
            .filter_map(|ch| {
                let settings = ch.settings.as_ref()?;
                let name = crate::crypto::channel_display_name(
                    &settings.name,
                    self.use_preset,
                    self.modem_preset,
                );
                Some(crate::crypto::channel_key_from_proto(
                    ch.index as u32,
                    &name,
                    &settings.psk,
                ))
            })
            .collect()
    }
}

/// Perform the serial handshake with the default 30-second timeout.
pub fn handshake(serial: &mut dyn serialport::SerialPort) -> io::Result<RadioInfo> {
    handshake_with_timeout(serial, HANDSHAKE_TIMEOUT)
}

/// Perform the serial handshake: send want_config_id and wait for matching config_complete_id.
/// Captures MyNodeInfo, LoRa modem preset, and Channel messages sent by the radio during the config dump.
pub fn handshake_with_timeout(
    serial: &mut dyn serialport::SerialPort,
    timeout: std::time::Duration,
) -> io::Result<RadioInfo> {
    run_handshake(serial, timeout, None)
}

/// Time limits for probing a port that may not hold a Meshtastic radio.
#[derive(Debug, Clone, Copy)]
pub struct ProbeTimeouts {
    /// How long to wait for the first valid FromRadio frame before giving up on the port.
    pub first_frame: std::time::Duration,
    /// How often to resend the same want_config_id request until the first frame arrives.
    pub resend: std::time::Duration,
    /// Limit for the whole handshake once the port has answered.
    pub total: std::time::Duration,
}

pub const PROBE_TIMEOUTS: ProbeTimeouts = ProbeTimeouts {
    first_frame: std::time::Duration::from_secs(6),
    resend: std::time::Duration::from_secs(2),
    total: HANDSHAKE_TIMEOUT,
};

/// Perform the handshake on a port that may not hold a Meshtastic radio.
/// Writes only the want_config_id request. Gives up after `first_frame` unless
/// the port sends a frame that decodes as a Meshtastic FromRadio message
/// (an echo of the request does not count).
pub fn probe(
    serial: &mut dyn serialport::SerialPort,
    timeouts: ProbeTimeouts,
) -> io::Result<RadioInfo> {
    run_handshake(serial, timeouts.total, Some(timeouts))
}

fn run_handshake(
    serial: &mut dyn serialport::SerialPort,
    timeout: std::time::Duration,
    probe: Option<ProbeTimeouts>,
) -> io::Result<RadioInfo> {
    let config_id: u32 = rand::random();
    log::info!("starting handshake with want_config_id={config_id}");

    let to_radio = meshtastic_proto::ToRadio {
        payload_variant: Some(
            meshtastic_proto::to_radio::PayloadVariant::WantConfigId(config_id),
        ),
    };
    let request = to_radio.encode_to_vec();
    let frame = serial_framing::frame_payload(&request);
    write_frame(serial, &frame)?;

    let start = std::time::Instant::now();
    let deadline = start + timeout;
    let mut heard = probe.is_none();
    let mut next_resend = probe.map(|p| start + p.resend);
    let mut reader = FrameReader::new();
    let mut buf = [0u8; 1];
    let mut info = RadioInfo {
        use_preset: true,
        ..Default::default()
    };
    let mut my_node_num: Option<u32> = None;

    loop {
        let now = std::time::Instant::now();
        if now > deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "handshake timed out waiting for config_complete_id",
            ));
        }
        if let (false, Some(p)) = (heard, probe) {
            if now > start + p.first_frame {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no Meshtastic reply",
                ));
            }
            if next_resend.is_some_and(|t| now >= t) {
                log::debug!("no reply yet, resending want_config_id={config_id}");
                write_frame(serial, &frame)?;
                next_resend = Some(now + p.resend);
            }
        }

        match serial.read(&mut buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "serial port closed during handshake",
                ));
            }
            Ok(_) => {
                if let Some(payload) = reader.feed(buf[0]) {
                    match meshtastic_proto::FromRadio::decode(payload.as_slice()) {
                        Ok(from_radio)
                            if !heard
                                && (payload == request || from_radio.payload_variant.is_none()) =>
                        {
                            log::debug!("probe: ignoring frame that is not a Meshtastic reply");
                        }
                        Ok(from_radio) => {
                            heard = true;
                            if let Some(variant) = from_radio.payload_variant {
                                match variant {
                                    meshtastic_proto::from_radio::PayloadVariant::ConfigCompleteId(id) => {
                                        if id == config_id {
                                            let node_num = my_node_num.ok_or_else(|| {
                                                io::Error::new(
                                                    io::ErrorKind::InvalidData,
                                                    "handshake completed without receiving MyNodeInfo",
                                                )
                                            })?;
                                            info.my_node_num = node_num;
                                            for ck in info.channel_keys() {
                                                log::info!(
                                                    "channel {}: name={:?} hash={} key_len={}",
                                                    ck.index,
                                                    ck.name,
                                                    ck.hash,
                                                    ck.key.len(),
                                                );
                                            }
                                            log::info!(
                                                "handshake complete, node_num={node_num:#010x}, modem_preset={}, captured {} channel(s)",
                                                info.modem_preset,
                                                info.channels.len()
                                            );
                                            return Ok(info);
                                        }
                                        log::warn!("config_complete_id mismatch: got {id}, expected {config_id}");
                                    }
                                    meshtastic_proto::from_radio::PayloadVariant::MyInfo(info) => {
                                        log::info!("received MyNodeInfo: node_num={:#010x}", info.my_node_num);
                                        my_node_num = Some(info.my_node_num);
                                    }
                                    meshtastic_proto::from_radio::PayloadVariant::Config(config) => {
                                        if let Some(meshtastic_proto::config::PayloadVariant::Lora(lora)) = config.payload_variant {
                                            info.modem_preset = lora.modem_preset;
                                            info.use_preset = lora.use_preset;
                                            info.region = lora.region;
                                            log::info!(
                                                "received LoRa config: modem_preset={} use_preset={}",
                                                lora.modem_preset,
                                                lora.use_preset
                                            );
                                        }
                                    }
                                    meshtastic_proto::from_radio::PayloadVariant::ModuleConfig(mc) => {
                                        if let Some(meshtastic_proto::module_config::PayloadVariant::Mqtt(mqtt)) = mc.payload_variant {
                                            log::info!(
                                                "received MQTT config: enabled={} proxy_to_client_enabled={}",
                                                mqtt.enabled,
                                                mqtt.proxy_to_client_enabled
                                            );
                                            info.mqtt = Some(mqtt);
                                        }
                                    }
                                    meshtastic_proto::from_radio::PayloadVariant::Rebooted(true) => {
                                        log::info!("radio rebooted during handshake, resending want_config_id");
                                        info = RadioInfo {
                                            use_preset: true,
                                            ..Default::default()
                                        };
                                        my_node_num = None;
                                        write_frame(serial, &frame)?;
                                    }
                                    meshtastic_proto::from_radio::PayloadVariant::Channel(ch) => {
                                        // Role 0 = DISABLED, 1 = PRIMARY, 2 = SECONDARY
                                        if (ch.role == 1 || ch.role == 2) && ch.settings.is_some() {
                                            info.channels.push(ch);
                                        }
                                    }
                                    _ => {
                                        log::debug!("handshake: ignoring non-config FromRadio");
                                    }
                                }
                            }
                        }
                        Err(e) if !heard => {
                            log::debug!("probe: failed to decode FromRadio: {e}");
                        }
                        Err(e) => {
                            log::warn!("handshake: failed to decode FromRadio: {e}");
                        }
                    }
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::TimedOut => continue,
            Err(e) => return Err(e),
        }
    }
}

pub fn wait_for_reboot(
    serial: &mut dyn serialport::SerialPort,
    timeout: std::time::Duration,
) -> io::Result<bool> {
    let deadline = std::time::Instant::now() + timeout;
    let mut reader = FrameReader::new();
    let mut buf = [0u8; 256];
    while std::time::Instant::now() < deadline {
        match serial.read(&mut buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "serial port closed",
                ));
            }
            Ok(n) => {
                for frame in reader.feed_bytes(&buf[..n]) {
                    if matches!(decode_frame(&frame), RadioFrame::Rebooted) {
                        return Ok(true);
                    }
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::TimedOut => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

/// Send an admin set_channel command to the local node over serial.
/// This installs or updates a channel on the Meshtastic device.
pub fn send_set_channel(
    serial: &mut dyn serialport::SerialPort,
    my_node_num: u32,
    channel: meshtastic_proto::Channel,
) -> io::Result<()> {
    send_admin(
        serial,
        my_node_num,
        meshtastic_proto::admin_message::PayloadVariant::SetChannel(channel),
    )
}

pub fn send_set_mqtt_config(
    serial: &mut dyn serialport::SerialPort,
    my_node_num: u32,
    mqtt: meshtastic_proto::module_config::MqttConfig,
) -> io::Result<()> {
    send_admin(
        serial,
        my_node_num,
        meshtastic_proto::admin_message::PayloadVariant::SetModuleConfig(
            meshtastic_proto::ModuleConfig {
                payload_variant: Some(meshtastic_proto::module_config::PayloadVariant::Mqtt(mqtt)),
            },
        ),
    )
}

fn send_admin(
    serial: &mut dyn serialport::SerialPort,
    my_node_num: u32,
    variant: meshtastic_proto::admin_message::PayloadVariant,
) -> io::Result<()> {
    let admin_msg = meshtastic_proto::AdminMessage {
        session_passkey: vec![],
        payload_variant: Some(variant),
    };
    let admin_bytes = admin_msg.encode_to_vec();

    let data = meshtastic_proto::Data {
        portnum: meshtastic_proto::PortNum::AdminApp.into(),
        payload: admin_bytes,
        want_response: false,
        ..Default::default()
    };

    let packet = meshtastic_proto::MeshPacket {
        to: my_node_num,
        channel: 0,
        payload_variant: Some(
            meshtastic_proto::mesh_packet::PayloadVariant::Decoded(data),
        ),
        ..Default::default()
    };

    Ok(write_packet(serial, packet)?)
}

pub fn write_mqtt_proxy(
    serial: &mut dyn serialport::SerialPort,
    envelope: meshtastic_proto::ServiceEnvelope,
) -> Result<(), FrameWriteError> {
    let topic = format!("msh/2/e/{}/{}", envelope.channel_id, envelope.gateway_id);
    let to_radio = meshtastic_proto::ToRadio {
        payload_variant: Some(
            meshtastic_proto::to_radio::PayloadVariant::MqttClientProxyMessage(
                meshtastic_proto::MqttClientProxyMessage {
                    topic,
                    retained: false,
                    payload_variant: Some(
                        meshtastic_proto::mqtt_client_proxy_message::PayloadVariant::Data(
                            envelope.encode_to_vec(),
                        ),
                    ),
                },
            ),
        ),
    };
    let frame = serial_framing::frame_payload(&to_radio.encode_to_vec());
    write_frame(serial, &frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serial_framing;
    use crate::test_util::MockSerialPort;
    use serialport::SerialPort as _;

    fn make_mesh_packet(id: u32) -> meshtastic_proto::MeshPacket {
        meshtastic_proto::MeshPacket {
            id,
            from: 0x1234,
            to: 0xFFFFFFFF,
            channel: 0,
            ..Default::default()
        }
    }

    fn decode_packet(payload: &[u8]) -> Option<meshtastic_proto::MeshPacket> {
        match decode_frame(payload) {
            RadioFrame::Packet(p) => Some(p),
            _ => None,
        }
    }


    fn channel(index: i32, role: i32, name: &str, psk: &[u8]) -> meshtastic_proto::Channel {
        meshtastic_proto::Channel {
            index,
            role,
            settings: Some(meshtastic_proto::ChannelSettings {
                name: name.to_string(),
                psk: psk.to_vec(),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn test_channel_keys_use_preset_name() {
        let info = RadioInfo {
            my_node_num: 1,
            modem_preset: 0,
            use_preset: true,
            region: 1,
            channels: vec![channel(0, 1, "", &[1]), channel(1, 2, "AREDN", &[0x82])],
            mqtt: None,
        };
        let keys = info.channel_keys();
        assert_eq!(keys[0].name, "LongFast");
        assert_eq!(keys[0].hash, 8);
        assert_eq!(keys[1].name, "AREDN");
        assert_eq!(keys[1].index, 1);
    }


    #[test]
    fn test_wait_for_reboot() {
        let mock = MockSerialPort::new();
        let mut port = mock.try_clone().unwrap();
        let rebooted = meshtastic_proto::FromRadio {
            id: 0,
            payload_variant: Some(meshtastic_proto::from_radio::PayloadVariant::Rebooted(true)),
        };
        mock.inject_read_data(b"\x00\xffboot log text\r\n");
        mock.inject_read_data(&serial_framing::frame_payload(&rebooted.encode_to_vec()));
        assert!(wait_for_reboot(&mut *port, std::time::Duration::from_secs(2)).unwrap());
    }

    #[test]
    fn test_wait_for_reboot_timeout() {
        let mut port: Box<dyn serialport::SerialPort> = Box::new(MockSerialPort::new());
        assert!(!wait_for_reboot(&mut *port, std::time::Duration::from_millis(300)).unwrap());
    }


    #[test]
    fn test_decode_frame_rebooted() {
        let from_radio = meshtastic_proto::FromRadio {
            id: 0,
            payload_variant: Some(meshtastic_proto::from_radio::PayloadVariant::Rebooted(true)),
        };
        assert!(matches!(
            decode_frame(&from_radio.encode_to_vec()),
            RadioFrame::Rebooted
        ));
    }

    #[test]
    fn test_decode_packet_valid() {
        let packet = make_mesh_packet(42);
        let from_radio = meshtastic_proto::FromRadio {
            id: 0,
            payload_variant: Some(
                meshtastic_proto::from_radio::PayloadVariant::Packet(packet.clone()),
            ),
        };
        let bytes = from_radio.encode_to_vec();
        let result = decode_packet(&bytes);
        assert!(result.is_some());
        let decoded = result.unwrap();
        assert_eq!(decoded.id, 42);
        assert_eq!(decoded.from, 0x1234);
        assert_eq!(decoded.to, 0xFFFFFFFF);
    }

    #[test]
    fn test_decode_packet_non_packet_variant() {
        let from_radio = meshtastic_proto::FromRadio {
            id: 0,
            payload_variant: Some(
                meshtastic_proto::from_radio::PayloadVariant::ConfigCompleteId(123),
            ),
        };
        let bytes = from_radio.encode_to_vec();
        assert!(decode_packet(&bytes).is_none());
    }

    #[test]
    fn test_decode_packet_empty_payload() {
        let from_radio = meshtastic_proto::FromRadio {
            id: 0,
            payload_variant: None,
        };
        let bytes = from_radio.encode_to_vec();
        assert!(decode_packet(&bytes).is_none());
    }

    #[test]
    fn test_decode_packet_malformed() {
        assert!(decode_packet(&[0xFF, 0xFE, 0xFD, 0xFC]).is_none());
        assert!(decode_packet(&[]).is_none());
    }

    // --- write_packet tests ---

    #[test]
    fn test_write_packet_roundtrip() {
        let packet = make_mesh_packet(0xDEAD);
        let mut mock = MockSerialPort::new();

        write_packet(&mut mock, packet).unwrap();

        let written = mock.take_written();
        // Should be a framed ToRadio: [0x94, 0xC3, len_hi, len_lo, payload...]
        assert!(written.len() >= 4);
        assert_eq!(written[0], 0x94);
        assert_eq!(written[1], 0xC3);

        // Unframe
        let mut reader = serial_framing::FrameReader::new();
        let frames = reader.feed_bytes(&written);
        assert_eq!(frames.len(), 1);

        // Decode ToRadio
        let to_radio = meshtastic_proto::ToRadio::decode(frames[0].as_slice()).unwrap();
        match to_radio.payload_variant {
            Some(meshtastic_proto::to_radio::PayloadVariant::Packet(p)) => {
                assert_eq!(p.id, 0xDEAD);
                assert_eq!(p.from, 0x1234);
                assert_eq!(p.to, 0xFFFFFFFF);
            }
            other => panic!("expected Packet variant, got {other:?}"),
        }
    }

    fn expected_frame(id: u32) -> Vec<u8> {
        let to_radio = meshtastic_proto::ToRadio {
            payload_variant: Some(meshtastic_proto::to_radio::PayloadVariant::Packet(
                make_mesh_packet(id),
            )),
        };
        serial_framing::frame_payload(&to_radio.encode_to_vec())
    }

    #[test]
    fn test_write_frame_completes_after_partial_writes_and_timeouts() {
        use crate::test_util::WriteStep::{Accept, TimeOut};
        let mut mock = MockSerialPort::new();
        mock.script_writes([Accept(3), TimeOut, TimeOut, Accept(2), TimeOut]);

        write_packet(&mut mock, make_mesh_packet(7)).unwrap();

        assert_eq!(mock.take_written(), expected_frame(7));
    }

    #[test]
    fn test_write_frame_timeout_before_first_byte_drops_frame() {
        let mut mock = MockSerialPort::new();
        mock.stall_writes();

        let err = write_frame(&mut mock, &expected_frame(8)).unwrap_err();

        assert!(matches!(err, FrameWriteError::Dropped(_)));
        assert!(mock.take_written().is_empty());
    }

    #[test]
    fn test_write_frame_timeout_mid_frame_is_truncated() {
        use crate::test_util::WriteStep::Accept;
        let mut mock = MockSerialPort::new();
        mock.script_writes([Accept(5)]);
        mock.stall_writes();

        let err = write_frame(&mut mock, &expected_frame(9)).unwrap_err();

        assert!(matches!(err, FrameWriteError::Truncated(_)));
        assert_eq!(mock.take_written().len(), 5);
    }

    // --- handshake tests ---

    #[test]
    fn test_handshake_success() {
        let mock = MockSerialPort::new();
        // Clone for handshake to use; original retains access to shared buffers
        let mut mock_clone = mock.try_clone().unwrap();

        let handle = std::thread::spawn(move || {
            handshake_with_timeout(&mut *mock_clone, std::time::Duration::from_secs(5))
        });

        // Wait for the handshake to write the ToRadio
        let mut written = Vec::new();
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            written = mock.take_written();
            if !written.is_empty() {
                break;
            }
        }
        assert!(!written.is_empty(), "handshake should have written ToRadio");

        // Decode the written ToRadio to get the config_id
        let mut reader = serial_framing::FrameReader::new();
        let frames = reader.feed_bytes(&written);
        assert_eq!(frames.len(), 1);
        let to_radio = meshtastic_proto::ToRadio::decode(frames[0].as_slice()).unwrap();
        let config_id = match to_radio.payload_variant {
            Some(meshtastic_proto::to_radio::PayloadVariant::WantConfigId(id)) => id,
            other => panic!("expected WantConfigId, got {other:?}"),
        };

        // Inject MyNodeInfo
        let my_info = meshtastic_proto::FromRadio {
            id: 0,
            payload_variant: Some(
                meshtastic_proto::from_radio::PayloadVariant::MyInfo(
                    meshtastic_proto::MyNodeInfo {
                        my_node_num: 0xABCD,
                        ..Default::default()
                    },
                ),
            ),
        };
        mock.inject_read_data(&serial_framing::frame_payload(&my_info.encode_to_vec()));

        // Inject matching ConfigCompleteId response
        let response = meshtastic_proto::FromRadio {
            id: 0,
            payload_variant: Some(
                meshtastic_proto::from_radio::PayloadVariant::ConfigCompleteId(config_id),
            ),
        };
        let response_bytes = response.encode_to_vec();
        let framed_response = serial_framing::frame_payload(&response_bytes);
        mock.inject_read_data(&framed_response);

        let result = handle.join().unwrap();
        assert!(result.is_ok(), "handshake should succeed: {result:?}");
    }

    #[test]
    fn test_handshake_ignores_non_config() {
        let mock = MockSerialPort::new();
        let mut mock_clone = mock.try_clone().unwrap();

        let handle = std::thread::spawn(move || {
            handshake_with_timeout(&mut *mock_clone, std::time::Duration::from_secs(5))
        });

        // Wait for write
        let mut written = Vec::new();
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            written = mock.take_written();
            if !written.is_empty() {
                break;
            }
        }
        assert!(!written.is_empty());

        let mut reader = serial_framing::FrameReader::new();
        let frames = reader.feed_bytes(&written);
        let to_radio = meshtastic_proto::ToRadio::decode(frames[0].as_slice()).unwrap();
        let config_id = match to_radio.payload_variant {
            Some(meshtastic_proto::to_radio::PayloadVariant::WantConfigId(id)) => id,
            other => panic!("expected WantConfigId, got {other:?}"),
        };

        // First inject a non-config response (Packet variant)
        let noise = meshtastic_proto::FromRadio {
            id: 0,
            payload_variant: Some(
                meshtastic_proto::from_radio::PayloadVariant::Packet(make_mesh_packet(99)),
            ),
        };
        mock.inject_read_data(&serial_framing::frame_payload(&noise.encode_to_vec()));

        // Inject MyNodeInfo
        let my_info = meshtastic_proto::FromRadio {
            id: 0,
            payload_variant: Some(
                meshtastic_proto::from_radio::PayloadVariant::MyInfo(
                    meshtastic_proto::MyNodeInfo {
                        my_node_num: 0xABCD,
                        ..Default::default()
                    },
                ),
            ),
        };
        mock.inject_read_data(&serial_framing::frame_payload(&my_info.encode_to_vec()));

        // Small delay, then inject the correct response
        std::thread::sleep(std::time::Duration::from_millis(100));
        let response = meshtastic_proto::FromRadio {
            id: 0,
            payload_variant: Some(
                meshtastic_proto::from_radio::PayloadVariant::ConfigCompleteId(config_id),
            ),
        };
        mock.inject_read_data(&serial_framing::frame_payload(&response.encode_to_vec()));

        let result = handle.join().unwrap();
        assert!(result.is_ok(), "handshake should succeed: {result:?}");
    }

    fn wait_for_want_config(mock: &MockSerialPort) -> u32 {
        for _ in 0..100 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            let written = mock.take_written();
            if written.is_empty() {
                continue;
            }
            let mut reader = serial_framing::FrameReader::new();
            let frames = reader.feed_bytes(&written);
            let to_radio = meshtastic_proto::ToRadio::decode(frames[0].as_slice()).unwrap();
            match to_radio.payload_variant {
                Some(meshtastic_proto::to_radio::PayloadVariant::WantConfigId(id)) => return id,
                other => panic!("expected WantConfigId, got {other:?}"),
            }
        }
        panic!("handshake never wrote want_config_id");
    }

    fn inject(mock: &MockSerialPort, variant: meshtastic_proto::from_radio::PayloadVariant) {
        let fr = meshtastic_proto::FromRadio {
            id: 0,
            payload_variant: Some(variant),
        };
        mock.inject_read_data(&serial_framing::frame_payload(&fr.encode_to_vec()));
    }

    #[test]
    fn test_handshake_resends_after_reboot() {
        use meshtastic_proto::from_radio::PayloadVariant as V;
        let mock = MockSerialPort::new();
        let mut mock_clone = mock.try_clone().unwrap();
        let handle = std::thread::spawn(move || {
            handshake_with_timeout(&mut *mock_clone, std::time::Duration::from_secs(5))
        });

        let first = wait_for_want_config(&mock);
        inject(&mock, V::MyInfo(meshtastic_proto::MyNodeInfo {
            my_node_num: 0x1111,
            ..Default::default()
        }));
        inject(&mock, V::Rebooted(true));
        let second = wait_for_want_config(&mock);
        assert_eq!(first, second, "should re-send the same request");

        inject(&mock, V::MyInfo(meshtastic_proto::MyNodeInfo {
            my_node_num: 0xABCD,
            ..Default::default()
        }));
        inject(&mock, V::ConfigCompleteId(second));

        let info = handle.join().unwrap().expect("handshake should succeed");
        assert_eq!(info.my_node_num, 0xABCD);
    }

    #[test]
    fn test_handshake_timeout() {
        let mock = MockSerialPort::new();
        let mut mock_boxed: Box<dyn serialport::SerialPort> = Box::new(mock);

        // Use a very short timeout
        let result =
            handshake_with_timeout(&mut *mock_boxed, std::time::Duration::from_secs(1));
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}

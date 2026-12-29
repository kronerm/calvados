//! Typed AACP packets and their nom decoders, one module per opcode.

pub mod audio_source;
pub mod battery_info;
pub mod connected_devices;
pub mod connection_history;
pub mod control_command;
pub mod conversation_awareness;
pub mod crash_log;
pub mod device_information;
pub mod device_status;
pub mod ear_detection;
pub mod eq_data;
pub mod frame;
pub mod heart_rate;
pub mod proximity_keys;
pub mod smart_routing;
pub mod stem_press;
pub mod uplink;

use nom::{IResult, Parser as _, combinator::map};

use crate::MacAddress;

pub use audio_source::{Activity, AudioSource};
pub use battery_info::{BatteryComponent, BatteryInfo, ChargingStatus, Level};
pub use connection_history::{ConnectionHistory, HistoryEvent, LinkChange};
pub use control_command::{ControlCommand, ControlId, Cycle, ListeningModes, NoiseControlMode};
pub use crash_log::CrashLog;
pub use device_status::{Bud, DeviceConnectionStatus, DeviceRole, PrimaryBud};
pub use ear_detection::{EarDetection, EarStatus};
pub use eq_data::EqData;
pub use proximity_keys::{KeyType, ProximityKey};
pub use smart_routing::{Routing, RoutingResponse};
pub use stem_press::{StemPress, StemPressType};
pub use uplink::Uplink;

/// nom parser for a `TryFromPrimitive` byte enum; fails on unknown bytes.
pub(crate) fn byte<T: TryFrom<u8>>(input: &[u8]) -> IResult<&[u8], T> {
    nom::combinator::map_opt(nom::number::complete::u8, |b| T::try_from(b).ok()).parse(input)
}

/// nom parser for a 6-byte MAC stored least-significant octet first.
pub(crate) fn reversed_mac(input: &[u8]) -> IResult<&[u8], MacAddress> {
    map(nom::bytes::complete::take(6usize), |b: &[u8]| {
        from_reversed(b.try_into().expect("take(6)"))
    })
    .parse(input)
}

/// A MAC from bytes least-significant octet first, as most fields carry it.
pub(crate) fn from_reversed(mut bytes: [u8; 6]) -> MacAddress {
    bytes.reverse();
    MacAddress::new(bytes)
}

/// `mac`'s bytes least-significant octet first.
pub(crate) fn to_reversed(mac: MacAddress) -> [u8; 6] {
    let mut bytes = mac.to_array();
    bytes.reverse();
    bytes
}

/// The handshake's answer, `01 00 04 00 [status 2 LE]`: 0x85 the channel
/// already has a session, 0x68 no session free [rkof 0x6caba-0x6caca].
#[derive(Debug, Clone, Copy)]
pub enum HandshakeStatus {
    Accepted,
    Refused(u16),
}

/// One decoded AACP packet.
#[derive(Debug, Clone)]
pub enum Packet {
    HandshakeAck(HandshakeStatus),
    AudioSource(AudioSource),
    Battery(Vec<BatteryInfo>),
    ConnectedDevices(Vec<MacAddress>),
    ConnectionHistory(ConnectionHistory),
    Control(ControlCommand),
    /// The pods' saved crash logs (opcode 0x17, class 0x400).
    CrashLog(CrashLog),
    ConversationAwareness(u8),
    DeviceConnection(DeviceConnectionStatus),
    DeviceInformation(device_information::DeviceInformation),
    EarDetection(EarDetection),
    Eq(EqData),
    NoiseLevel(u8),
    PrimaryBud(PrimaryBud),
    ProximityKeys(Vec<proximity_keys::ProximityKey>),
    RoutingResponse(RoutingResponse),
    /// RTBuddy sensor data (opcode 0x17, class 0x100000).
    Sensor(heart_rate::Sensor),
    StemPress(StemPress),
    /// The microphone uplink (opcode 0x58).
    Uplink(Uplink),
    /// One UARP message (opcode 0x4F; [`crate::uarp`]).
    Uarp(Vec<u8>),
    Opaque(Opaque),
}

/// Known or unknown opcode whose payload we don't decode.
#[derive(Clone)]
pub struct Opaque {
    pub opcode: u16,
    pub payload: Vec<u8>,
}

/// `0x2b, 96 bytes: 01 55 …`: the opcode in hex and a short prefix (the full
/// bytes are in the `aacp_raw` trace).
impl std::fmt::Debug for Opaque {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.opcode == heart_rate::OPCODE && self.payload.starts_with(&heart_rate::CLASS) {
            return f.write_str("sensor");
        }
        const SHOWN: usize = 16;
        let (shown, more) = (
            &self.payload[..self.payload.len().min(SHOWN)],
            self.payload.len() > SHOWN,
        );
        write!(
            f,
            "{:#04x}, {} bytes: {:?}",
            self.opcode,
            self.payload.len(),
            HexDump(shown)
        )?;
        if more {
            f.write_str(" …")?;
        }
        Ok(())
    }
}

/// Bytes as space-separated hex, `01 55 00`.
pub struct HexDump<'a>(pub &'a [u8]);

impl std::fmt::Debug for HexDump<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A datagram can bundle readings or a case ticket with other frames.
        for frame in self.0.windows(10) {
            match frame {
                [4, 0, 4, 0, 0x17, 0, 0, 0, 16, 0] => return f.write_str("sensor data omitted"),
                [4, 0, 4, 0, 0x4f, 0, _, _, 0, 0x1b] => return f.write_str("<UARP relay>"),
                _ => {}
            }
        }
        self.0.iter().enumerate().try_for_each(|(i, b)| match i {
            0 => write!(f, "{b:02x}"),
            _ => write!(f, " {b:02x}"),
        })
    }
}

impl Packet {
    /// Decode one complete frame. `None` if it isn't an AACP frame at all.
    pub fn parse(frame: &[u8]) -> Option<Self> {
        match frame.split_first_chunk::<4>()? {
            (&frame::HANDSHAKE_ACK_MAGIC, rest) => {
                let status = rest
                    .first_chunk::<2>()
                    .map_or(0, |s| u16::from_le_bytes(*s));
                Some(Self::HandshakeAck(match status {
                    0 => HandshakeStatus::Accepted,
                    status => HandshakeStatus::Refused(status),
                }))
            }
            (&frame::DATA_MAGIC, rest) => {
                let (opcode, body) = rest.split_first_chunk::<2>()?;
                let opcode = u16::from_le_bytes(*opcode);
                Some(Self::parse_body(opcode, body).map_or_else(
                    |_| {
                        Self::Opaque(Opaque {
                            opcode,
                            payload: body.to_vec(),
                        })
                    },
                    |(_, packet)| packet,
                ))
            }
            _ => None,
        }
    }

    fn parse_body(opcode: u16, body: &[u8]) -> IResult<&[u8], Self> {
        match opcode {
            audio_source::OPCODE => map(audio_source::parse, Self::AudioSource).parse(body),
            battery_info::OPCODE => map(battery_info::parse, Self::Battery).parse(body),
            connected_devices::OPCODE => {
                map(connected_devices::parse, Self::ConnectedDevices).parse(body)
            }
            connection_history::OPCODE => {
                map(connection_history::parse, Self::ConnectionHistory).parse(body)
            }
            control_command::OPCODE => map(control_command::parse, Self::Control).parse(body),
            conversation_awareness::OPCODE => {
                map(conversation_awareness::parse, Self::ConversationAwareness).parse(body)
            }
            device_status::CONNECTION_OPCODE => {
                map(device_status::parse_connection, Self::DeviceConnection).parse(body)
            }
            device_status::NOISE_LEVEL_OPCODE => {
                map(device_status::parse_noise_level, Self::NoiseLevel).parse(body)
            }
            device_status::PRIMARY_BUD_OPCODE => {
                map(device_status::parse_primary_bud, Self::PrimaryBud).parse(body)
            }
            device_information::OPCODE => {
                map(device_information::parse, Self::DeviceInformation).parse(body)
            }
            ear_detection::OPCODE => map(ear_detection::parse, Self::EarDetection).parse(body),
            proximity_keys::OPCODE => map(proximity_keys::parse, Self::ProximityKeys).parse(body),
            eq_data::OPCODE => map(eq_data::parse, Self::Eq).parse(body),
            smart_routing::RESPONSE_OPCODE => {
                map(smart_routing::parse_response, Self::RoutingResponse).parse(body)
            }
            stem_press::OPCODE => map(stem_press::parse, Self::StemPress).parse(body),
            heart_rate::OPCODE if body.starts_with(&heart_rate::CLASS) => {
                map(heart_rate::parse, Self::Sensor).parse(body)
            }
            crash_log::OPCODE => map(crash_log::parse, Self::CrashLog).parse(body),
            crate::uarp::OPCODE => map(crate::uarp::parse_frame, Self::Uarp).parse(body),
            uplink::OPCODE => map(uplink::parse, Self::Uplink).parse(body),
            _ => Err(nom::Err::Error(nom::error::Error::new(
                body,
                nom::error::ErrorKind::Switch,
            ))),
        }
    }
}

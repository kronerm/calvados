//! Pro 3 heart rate over the sensor class of 0x17 (RTBuddy SensorDataWX).
//! The HID descriptors identify the service that reports it.

use nom::{
    IResult, Parser as _,
    bytes::complete::tag,
    combinator::{all_consuming, map_opt},
    multi::length_data,
    number::complete::le_u16,
};

use super::frame::data_frame;

pub const OPCODE: u16 = 0x17;
pub(super) const CLASS: [u8; 4] = 0x100000u32.to_le_bytes();

/// One live reading, never part of the display state or a debug dump.
#[derive(Clone, Copy)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct Sample(pub u8);

impl std::fmt::Debug for Sample {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sample")
    }
}

#[derive(Clone, Debug)]
pub struct Sensor {
    pub(crate) seq: u32,
    pub(crate) stream: u32,
    pub(crate) event: Event,
}

#[derive(Clone, Debug)]
pub(crate) enum Event {
    /// Service ID and whether its layout is the one we read.
    Descriptors(Vec<(u8, bool)>),
    Ack(u8),
    Report(u8, Option<Sample>),
}

pub fn parse(input: &[u8]) -> IResult<&[u8], Sensor> {
    let (input, _) = tag(CLASS.as_slice())(input)?;
    all_consuming(map_opt(length_data(le_u16), sensor)).parse(input)
}

// The two protobuf wire types used here. Both sequence and length can
// take more than one byte.
fn varint(bytes: &mut &[u8]) -> Option<u32> {
    let mut value = 0u64;
    for shift in (0..35).step_by(7) {
        let byte = *bytes.split_off_first()?;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 128 {
            return value.try_into().ok();
        }
    }
    None
}

enum Field<'a> {
    Number(u32),
    Bytes(&'a [u8]),
}

fn field<'a>(bytes: &mut &'a [u8]) -> Option<(u32, Field<'a>)> {
    let key = varint(bytes)?;
    let value = match key & 7 {
        0 => Field::Number(varint(bytes)?),
        2 => {
            let len = varint(bytes)? as usize;
            Field::Bytes(bytes.split_off(..len)?)
        }
        _ => return None,
    };
    (key >= 8).then_some((key >> 3, value))
}

fn sensor(mut bytes: &[u8]) -> Option<Sensor> {
    let mut seq = None;
    let mut stream = 0;
    let mut event = None;
    let mut descriptors = Vec::new();
    while !bytes.is_empty() {
        match field(&mut bytes)? {
            (1, Field::Number(n)) if seq.is_none() => seq = Some(n),
            (1, _) => return None,
            (2, Field::Number(n)) => stream = n,
            (kind @ (5 | 7 | 9), Field::Bytes(mut message)) => {
                let mut service = None;
                let mut payload = &[][..];
                while !message.is_empty() {
                    match field(&mut message)? {
                        (1, Field::Number(n)) if service.is_none() => {
                            service = Some(u8::try_from(n).ok()?)
                        }
                        (1, _) => return None,
                        (2, Field::Bytes(b)) if kind == 5 => payload = b,
                        (3, Field::Bytes(b)) if kind == 7 => payload = b,
                        _ => {}
                    }
                }
                let id = service?;
                match kind {
                    5 => descriptors.push((id, is_heart_rate(payload) == Some(true))),
                    7 if event.is_none() => event = Some(Event::Report(id, sample(payload))),
                    9 if event.is_none() => event = Some(Event::Ack(id)),
                    _ => return None,
                }
            }
            _ => {}
        }
    }
    if !descriptors.is_empty() {
        if event.is_some() {
            return None;
        }
        event = Some(Event::Descriptors(descriptors));
    }
    Some(Sensor {
        seq: seq?,
        stream,
        event: event?,
    })
}

// Flat OSSerializeBinary dictionary. Lengths exclude padding and the
// high bit marks the last object in its container.
fn item<'a>(bytes: &mut &'a [u8]) -> Option<(u8, &'a [u8])> {
    let word = u32::from_le_bytes(*bytes.split_off(..4)?.first_chunk()?);
    let kind = (word >> 24) as u8 & 0x7f;
    let size = (word & 0xffffff) as usize;
    let len = match kind {
        4 if size <= 64 => 8,
        8..=10 => size,
        11 if size <= 1 => 0,
        _ => return None,
    };
    let data = &bytes.split_off(..len.next_multiple_of(4))?[..len];
    Some((
        kind,
        data.strip_suffix(&[0])
            .filter(|_| matches!(kind, 8 | 9))
            .unwrap_or(data),
    ))
}

fn is_heart_rate(bytes: &[u8]) -> Option<bool> {
    let mut bytes = bytes.strip_prefix(&[0xd3, 0, 0, 0])?;
    let header = u32::from_le_bytes(*bytes.split_off(..4)?.first_chunk()?);
    if header >> 24 & 0x7f != 1 {
        return None;
    }
    let mut properties = std::collections::BTreeMap::new();
    for _ in 0..(header & 0xffffff) {
        let (8 | 9, key) = item(&mut bytes)? else {
            return None;
        };
        if properties.insert(key, item(&mut bytes)?).is_some() {
            return None;
        }
    }
    let get = |key: &[u8]| properties.get(key).copied();
    let name = get(b"HeartRateService").xor(get(b"AccessoryService"));
    Some(
        bytes.is_empty()
            && matches!(name, Some((8 | 9, b"HeartRate")))
            && get(b"VendorID") == Some((4, &1452u64.to_le_bytes()))
            && get(b"MaxReportSize") == Some((4, &601u64.to_le_bytes()))
            && matches!(get(b"ReportDescriptor"), Some((10,hid)) if heart_layout(hid)),
    )
}

// 9B47. Usage page Sensors, biological heart rate, report 1. Only
// interpret the flags and trailer on the layout we measured.
fn heart_layout(hid: &[u8]) -> bool {
    use sha2::{Digest, Sha256};
    const LAYOUT: [u8; 32] = [
        0xa7, 0x3c, 0x1e, 0x53, 0x9e, 0xdb, 0xd2, 0xe2, 0xeb, 0xfe, 0x97, 0xab, 0x9f, 0x65, 0x59,
        0x18, 0x9f, 0xd1, 0x79, 0xaa, 0x9f, 0x2b, 0xe7, 0x40, 0x7e, 0x7c, 0x2f, 0xa0, 0x42, 0x9c,
        0x30, 0x5f,
    ];
    hid.len() == 126 && Sha256::digest(hid)[..] == LAYOUT
}

fn sample(bytes: &[u8]) -> Option<Sample> {
    // The first few reports while acquiring contact fail these checks.
    (bytes.len() == 18
        && (30..=220).contains(&bytes[1])
        && bytes[2] & 0x80 != 0
        && matches!(bytes[15..], [0x10, 0, 0] | [0x20, 0 | 0x80, 0]))
    .then(|| Sample(bytes[1]))
}

/// A request for all descriptors (field 4), or a reporting period in µs
/// (field 8, service 84, setting 2). A period of zero stops it.
pub(crate) fn request(seq: &mut u8, period: Option<u32>) -> Vec<u8> {
    *seq = *seq % 126 + 1;
    let mut body = Vec::with_capacity(21);
    body.extend(CLASS);
    body.extend([if period.is_some() { 15 } else { 4 }, 0, 8, *seq]);
    if let Some(period) = period {
        body.extend([0x42, 11, 8, 84, 16, 2, 26, 5, 1]);
        body.extend(period.to_le_bytes());
    } else {
        body.extend([0x22, 0]);
    }
    data_frame(OPCODE, &body)
}

//! The microphone uplink (opcode 0x58): the pods' microphone as AAC-ELD
//! over AACP, next to an untouched A2DP stream, so recording needs no
//! headset profile. Layouts from LibrePods' pull request 655 and
//! superultrainc/pods (docs/features.md).
//!
//! `[subtype 2 LE]`: 0 control (`[len 2 LE]` + body), 1 audio (14 bytes
//! nobody reads, then units `[stamp 4 LE] [len 1]` + one access unit each).

use nom::{
    IResult, Parser as _,
    bytes::complete::take,
    combinator::{all_consuming, map, rest},
    multi::{length_data, many0},
    number::complete::{le_u16, le_u32, u8},
};

use super::frame::data_frame;

pub const OPCODE: u16 = 0x58;

const CONTROL: u16 = 0;
const AUDIO: u16 = 1;
/// Opcode's header, the subtype and an audio frame's 14 opaque bytes.
const AUDIO_HEADER: usize = 6 + 2 + 14;
/// A unit's stamp and length byte.
const UNIT_PREFIX: usize = 5;

/// The decoder's configuration for the units (an `AudioSpecificConfig`):
/// ER AAC-ELD, mono, 480-sample frames, declared as 48 kHz. The pods fill
/// a frame every 7.5 ms, so the samples are at [`RATE`].
pub const CONFIG: [u8; 4] = [0xf8, 0xe6, 0x30, 0x00];
/// The decoded samples' rate: 480 per 7.5 ms unit.
pub const RATE: u32 = 64_000;
pub const SAMPLES_PER_UNIT: usize = 480;

/// One coded frame of the microphone.
#[derive(Clone)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct Unit {
    /// 180 ticks per unit (Inferred: a 24 kHz clock).
    pub stamp: u32,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for Unit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {} bytes", self.stamp, self.data.len())
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub enum Uplink {
    /// Usually four units, every 30 ms.
    Audio(Vec<Unit>),
    /// The pods' answer to a start or a stop; not read further.
    Control(Vec<u8>),
}

fn unit(input: &[u8]) -> IResult<&[u8], Unit> {
    map((le_u32, length_data(u8)), |(stamp, data): (_, &[u8])| {
        Unit {
            stamp,
            data: data.to_vec(),
        }
    })
    .parse(input)
}

pub fn parse(input: &[u8]) -> IResult<&[u8], Uplink> {
    let (input, subtype) = le_u16(input)?;
    match subtype {
        AUDIO => {
            let (input, _) = take(14usize)(input)?;
            map(all_consuming(many0(unit)), Uplink::Audio).parse(input)
        }
        CONTROL => map(length_data(le_u16), |body: &[u8]| {
            Uplink::Control(body.to_vec())
        })
        .parse(input),
        _ => map(rest, |body: &[u8]| Uplink::Control(body.to_vec())).parse(input),
    }
}

/// A whole frame's length, from its start: an audio frame's payload can
/// hold the frame magic by chance, so it's walked unit by unit, to the
/// buffer's end or to a magic at a unit's start. `None`: more bytes needed.
pub(crate) fn frame_length(frame: &[u8], is_magic: impl Fn(&[u8]) -> bool) -> Option<usize> {
    let subtype = u16::from_le_bytes(*frame.get(6..8)?.first_chunk()?);
    match subtype {
        AUDIO => {
            let mut at = AUDIO_HEADER;
            loop {
                let rest = frame.get(at..)?;
                if rest.is_empty() || rest.get(..4).is_some_and(&is_magic) {
                    return Some(at);
                }
                at += UNIT_PREFIX + usize::from(*rest.get(UNIT_PREFIX - 1)?);
            }
        }
        _ => {
            let length = u16::from_le_bytes(*frame.get(8..10)?.first_chunk()?);
            Some(10 + usize::from(length))
        }
    }
}

/// Start the uplink (as PR 655 sends it; the body isn't understood). The
/// pods answer with [`super::Activity::MIC`] in their audio source, then
/// audio frames.
pub fn start() -> Vec<u8> {
    let body = [0x00, 0x01, 0x82, 0x00, 0x00, 0x00, 0x04, 0x96, 0x00];
    control(&body)
}

/// Stop it. The end of the uplink can break a running A2DP stream, which
/// a restart of the stream mends.
pub fn stop() -> Vec<u8> {
    control(&[0x03, 0x01])
}

fn control(body: &[u8]) -> Vec<u8> {
    let length = u16::try_from(body.len()).expect("a short body");
    data_frame(
        OPCODE,
        &[&CONTROL.to_le_bytes()[..], &length.to_le_bytes(), body].concat(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aacp::frame::DATA_MAGIC;

    #[test]
    fn start_and_stop_are_the_known_bytes() {
        assert_eq!(
            hex::encode(start()),
            "04000400580000000900000182000000049600"
        );
        assert_eq!(hex::encode(stop()), "040004005800000002000301");
    }

    fn audio(units: &[(u32, &[u8])]) -> Vec<u8> {
        let units = units.iter().flat_map(|(stamp, data)| {
            [&stamp.to_le_bytes()[..], &[data.len() as u8], data].concat()
        });
        let body = [1, 0].into_iter().chain([0xaa; 14]).chain(units);
        data_frame(OPCODE, &body.collect::<Vec<_>>())
    }

    #[test]
    fn audio_units() {
        let frame = audio(&[(180, &[1, 2, 3]), (360, &[])]);
        let (_, parsed) = parse(&frame[6..]).unwrap();
        let unit = |stamp, data: &[u8]| Unit {
            stamp,
            data: data.to_vec(),
        };
        assert_eq!(
            parsed,
            Uplink::Audio(vec![unit(180, &[1, 2, 3]), unit(360, &[])])
        );
    }

    #[test]
    fn a_frame_ends_at_a_unit_boundary_not_at_magic_inside_one() {
        let is_magic = |bytes: &[u8]| bytes == DATA_MAGIC;
        let frame = audio(&[(180, &DATA_MAGIC), (360, &[9; 70])]);
        assert_eq!(frame_length(&frame, is_magic), Some(frame.len()));
        let two = [&frame[..], &stop()].concat();
        assert_eq!(frame_length(&two, is_magic), Some(frame.len()));
        assert_eq!(frame_length(&frame[..frame.len() - 1], is_magic), None);
        assert_eq!(frame_length(&start(), is_magic), Some(start().len()));
    }
}

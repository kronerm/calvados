//! A3122 behind the primary. Keep both asset directions and the case's
//! message counter separate from the offer holding the bud across lid close.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use crate::firmware::ExactVersion;
use crate::superbinary::{
    Package,
    rap::{Request, Rose},
};
use crate::uarp::{Message, Received, running_version_query};

const IMAGE: u16 = 7;
const TICKET: u16 = 1;
/// 242 bytes inside the relay, less the header and Data Response fields.
const CHUNK: u16 = 224;
const INVALID: &str = "unexpected case response";

type Result<T> = std::result::Result<T, &'static str>;

pub(super) struct Case {
    package: Package,
    rose: Rose,
    phase: Phase,
    id: u16,
    version: bool,
    model: bool,
    protocol: bool,
    incoming: Option<Incoming>,
    image: Missing,
}

enum Phase {
    Holding,
    Waiting,
    Discovering,
    Offered,
    Serving,
    Request(Arc<Request>),
    Signing(Arc<Request>),
    Reply(Vec<u8>),
    Ticket { bytes: Vec<u8>, missing: Missing },
    Confirmed,
    Staged,
    Applying,
    Accepted,
    Failed(&'static str),
}

/// Reads can overlap and arrive out of order, even in the ticket header.
struct Missing(Vec<Range<u32>>);

impl Missing {
    fn new(range: Range<u32>) -> Self {
        Self(std::iter::once(range).collect())
    }

    fn served(&mut self, data: Range<u32>) -> Result<()> {
        let mut split = None;
        self.0.retain_mut(|gap| {
            if gap.end <= data.start || data.end <= gap.start {
                return true;
            }
            if data.start <= gap.start {
                gap.start = data.end;
            } else {
                if data.end < gap.end {
                    split = Some(data.end..gap.end);
                }
                gap.end = data.start;
            }
            gap.start < gap.end
        });
        self.0.extend(split);
        (self.0.len() <= 64).then_some(()).ok_or(INVALID)
    }

    fn complete(&self) -> bool {
        self.0.is_empty()
    }
}

// No device identifiers, nonces, ticket or auxiliary data.
impl fmt::Debug for Case {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Case")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

fn word(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

fn envelope(message: &[u8]) -> Result<(u16, &[u8])> {
    let (header, body) = message.split_first_chunk::<6>().ok_or(INVALID)?;
    if word(&header[2..]) as usize != body.len() {
        return Err(INVALID);
    }
    Ok((word(header), body))
}

/// A message for downstream 1 only.
fn command(kind: u16, id: u16, body: &[u8]) -> Vec<u8> {
    let header = [kind, body.len() as u16, id].map(u16::to_be_bytes);
    [header.as_flattened(), body].concat()
}

fn ticket_offer(size: usize) -> Vec<u8> {
    [
        b"IM4M".as_slice(),
        &2u16.to_be_bytes(),
        &TICKET.to_be_bytes(),
        &[0; 16],
        &(size as u32).to_be_bytes(),
        &1u16.to_be_bytes(),
    ]
    .concat()
}

/// A case can also offer metrics or a crash report while we serve the
/// image. Read one bounded asset at a time, never retain those reports.
struct Incoming {
    offer: [u8; 30],
    size: usize,
    bytes: Vec<u8>,
}

impl Incoming {
    fn new(body: &[u8]) -> Result<Self> {
        let offer: [u8; 30] = body.try_into().map_err(|_| INVALID)?;
        let size = u32::from_be_bytes(offer[24..28].try_into().unwrap()) as usize;
        let known = match (&offer[..4], word(&offer[4..]), word(&offer[28..])) {
            (b"IM4M", 2, 1) | (b"MTIC", 10, 1..) => size >= 84,
            (b"CRSH", 0x8a, 1) => size > 0,
            _ => false,
        };
        if !known || size > 16 * 1024 || word(&offer[6..]) == 0 {
            return Err(INVALID);
        }
        Ok(Self {
            offer,
            size,
            bytes: Vec::with_capacity(size),
        })
    }

    fn header(&self) -> [u8; 8] {
        let offset = self.bytes.len();
        let wanted = CHUNK.min((self.size - offset) as u16);
        let mut header = [0; 8];
        header[..2].copy_from_slice(&self.offer[6..8]);
        header[2..6].copy_from_slice(&(offset as u32).to_be_bytes());
        header[6..].copy_from_slice(&wanted.to_be_bytes());
        header
    }

    fn append(&mut self, body: &[u8]) -> Result<()> {
        let (header, data) = body.split_first_chunk::<12>().ok_or(INVALID)?;
        if word(header) != 0
            || header[2..10] != self.header()
            || data.is_empty()
            || data.len() > word(&header[8..]) as usize
            || data.len() != word(&header[10..]) as usize
        {
            return Err(INVALID);
        }
        self.bytes.extend_from_slice(data);
        Ok(())
    }

    fn receipt(&self) -> [u8; 4] {
        [self.offer[6], self.offer[7], 0, 1]
    }
}

impl Case {
    pub(super) fn new(package: Package) -> Option<Self> {
        let rose = Rose::of(&package)?;
        Some(Self {
            image: Missing::new(rose.data.clone()),
            package,
            rose,
            phase: Phase::Holding,
            id: 0,
            version: false,
            model: false,
            protocol: false,
            incoming: None,
        })
    }

    pub(super) fn status(&self) -> (&'static str, &'static str) {
        let text = match self.phase {
            Phase::Holding => "waiting for the primary, keep the lid open",
            Phase::Waiting => "close the lid now and leave the case plugged in",
            Phase::Discovering => "checking the case",
            Phase::Offered => "offering the case firmware",
            Phase::Serving => "sending the case firmware",
            Phase::Request(_) | Phase::Signing(_) => "asking Apple to sign the case firmware",
            Phase::Reply(_) | Phase::Ticket { .. } => "sending Apple's ticket",
            Phase::Confirmed => "waiting for the case to stage the image",
            Phase::Staged | Phase::Applying => "applying the staged case firmware",
            Phase::Accepted => return ("case-accepted", "the case accepted Apply"),
            Phase::Failed(reason) => return ("failed", reason),
        };
        ("case", text)
    }

    pub(super) fn acknowledge(&mut self) {
        if matches!(self.phase, Phase::Holding) {
            self.phase = Phase::Waiting;
        }
    }

    pub(super) fn active(&self) -> bool {
        !matches!(self.phase, Phase::Accepted | Phase::Failed(_))
    }

    pub(super) fn staged(&self) -> bool {
        matches!(self.phase, Phase::Staged)
    }

    pub(super) fn failed(&mut self, error: &'static str) {
        self.incoming = None;
        self.phase = Phase::Failed(if matches!(self.phase, Phase::Applying) {
            "Apply was not confirmed, check the case version before retrying"
        } else {
            error
        });
    }

    pub(super) fn withdraw(&mut self) -> Option<Vec<u8>> {
        matches!(
            self.phase,
            Phase::Offered
                | Phase::Serving
                | Phase::Request(_)
                | Phase::Signing(_)
                | Phase::Reply(_)
                | Phase::Ticket { .. }
                | Phase::Confirmed
        )
        .then(|| Message::Rescind { asset: IMAGE }.encode(self.next()))
    }

    fn next(&mut self) -> u16 {
        self.id = self.id.wrapping_add(1).max(1);
        self.id
    }

    pub(super) fn begin(&mut self) -> Result<Vec<Vec<u8>>> {
        if !matches!(self.phase, Phase::Waiting) {
            return Err("the case relay changed");
        }
        self.phase = Phase::Discovering;
        let mut query = running_version_query().to_vec();
        self.id = 4;
        query.push(command(3, self.id, &2u32.to_be_bytes()));
        Ok(query)
    }

    fn discover(&mut self, kind: u16, body: &[u8]) -> Result<Vec<Vec<u8>>> {
        match (kind, body) {
            (0, []) => {}
            (2, [0, 0, 0, 5 | 6] | [0, 0, 0, 6, 0, 0]) => self.protocol = true,
            // Tag 2 on 8B34 identifies the product only by name. The user
            // also confirmed A3122 and the primary reported A3063 or A3064.
            (4, [0, 0, 0, 0, 0, 2, 0, 0, 0, n, name @ ..])
                if name.len() == *n as usize
                    && matches!(name, b"A3122" | b"AirPods Charging Case") =>
            {
                self.model = true
            }
            (4, [0, 0, 0, 0, 0, 5, 0, 0, 0, 16, rest @ ..]) if rest.len() == 16 => {
                let active = ExactVersion::from_be_bytes(rest.first_chunk().unwrap());
                if active.major == 0 || rest[12..] != [0; 4] || active >= self.package.version() {
                    return Err("no newer firmware for this case");
                }
                self.version = true;
            }
            _ => return Err("unrecognised case or protocol"),
        }
        if self.model && self.version && self.protocol {
            self.phase = Phase::Offered;
            let id = self.next();
            Ok(vec![self.package.offer(IMAGE).encode(id)])
        } else {
            Ok(Vec::new())
        }
    }

    pub(super) fn received(&mut self, message: &[u8]) -> Result<Vec<Vec<u8>>> {
        let (kind, body) = envelope(message)?;
        match kind {
            0 | 2 | 4 if matches!(self.phase, Phase::Discovering) => self.discover(kind, body),
            5 => self.offer(body),
            7 => self.data(body),
            0x0f => {
                let input = self.incoming.take().ok_or(INVALID)?;
                if input.bytes.len() != input.size || body != input.receipt() {
                    return Err(INVALID);
                }
                Ok(Vec::new())
            }
            0x0d => {
                self.phase = match std::mem::replace(&mut self.phase, Phase::Waiting) {
                    Phase::Offered if self.package.offer(IMAGE).encode(0)[6..] == *body => {
                        Phase::Serving
                    }
                    Phase::Reply(bytes) if ticket_offer(bytes.len()) == body => Phase::Ticket {
                        missing: Missing::new(0..bytes.len() as u32),
                        bytes,
                    },
                    other => {
                        self.phase = other;
                        return Err("the case didn't echo the offer");
                    }
                };
                Ok(Vec::new())
            }
            6 if body.len() == 8 => self.serve(message),
            9 if body.len() == 4 => {
                let asset = word(body);
                let flags = word(&body[2..]);
                self.phase = match &self.phase {
                    Phase::Ticket { .. } if asset == TICKET && flags != 1 => {
                        Phase::Failed("the case declined the ticket")
                    }
                    Phase::Serving | Phase::Confirmed if asset == IMAGE && flags != 1 => {
                        Phase::Failed("the case declined the firmware")
                    }
                    Phase::Ticket { missing, .. }
                        if asset == TICKET && flags == 1 && missing.complete() =>
                    {
                        Phase::Confirmed
                    }
                    Phase::Confirmed
                        if asset == IMAGE
                            && flags == 1
                            && self.image.complete()
                            && self.incoming.is_none() =>
                    {
                        Phase::Staged
                    }
                    _ => return Err("incomplete or out-of-order staging"),
                };
                Ok(vec![
                    Message::ProcessingAck { asset, flags }.encode(self.next()),
                ])
            }
            0x0b if matches!(self.phase, Phase::Applying) => {
                if body != [0, 0, 0, 1] {
                    return Err("the case didn't accept Apply");
                }
                self.phase = Phase::Accepted;
                Ok(Vec::new())
            }
            _ => Err(INVALID),
        }
    }

    fn offer(&mut self, body: &[u8]) -> Result<Vec<Vec<u8>>> {
        if !matches!(
            self.phase,
            Phase::Discovering | Phase::Offered | Phase::Serving
        ) {
            return Err(INVALID);
        }
        let id = self.next();
        let ack = command(0x0d, id, body);
        if let Some(input) = &self.incoming {
            return (body == input.offer).then_some(vec![ack]).ok_or(INVALID);
        }
        let input = Incoming::new(body)?;
        if input.offer.starts_with(b"IM4M") && !matches!(self.phase, Phase::Serving) {
            return Err(INVALID);
        }
        let chunk = command(6, self.next(), &input.header());
        self.incoming = Some(input);
        Ok(vec![ack, chunk])
    }

    fn data(&mut self, body: &[u8]) -> Result<Vec<Vec<u8>>> {
        let input = self.incoming.as_mut().ok_or(INVALID)?;
        input.append(body)?;
        if input.bytes.len() < input.size {
            let header = input.header();
            return Ok(vec![command(6, self.next(), &header)]);
        }
        if input.offer.starts_with(b"IM4M") {
            let input = self.incoming.take().unwrap();
            let request = Request::parse(input.bytes, IMAGE, &self.rose)
                .ok_or("the Rap request doesn't match the case firmware")?;
            self.phase = Phase::Request(Arc::new(request));
            return Ok(Vec::new());
        }
        if input.offer.starts_with(b"MTIC")
            && !Package::metrics(&input.bytes, word(&input.offer[28..]))
        {
            return Err(INVALID);
        }
        let receipt = input.receipt();
        Ok(vec![command(9, self.next(), &receipt)])
    }

    fn serve(&mut self, message: &[u8]) -> Result<Vec<Vec<u8>>> {
        let Some(Received::DataRequest {
            asset,
            offset,
            length,
        }) = Received::parse(message)
        else {
            return Err(INVALID);
        };
        let id = self.next();
        let size = length.min(CHUNK);
        let (data, missing) = match (&mut self.phase, asset) {
            (Phase::Serving | Phase::Confirmed, IMAGE) => (
                self.package.read(offset, size).ok_or(INVALID)?,
                &mut self.image,
            ),
            (Phase::Ticket { bytes, missing }, TICKET) => {
                let rest = bytes.get(offset as usize..).ok_or(INVALID)?;
                (&rest[..rest.len().min(size as usize)], missing)
            }
            _ => return Err(INVALID),
        };
        if data.is_empty() {
            return Err(INVALID);
        }
        missing.served(offset..offset + data.len() as u32)?;
        Ok(vec![
            Message::DataResponse {
                status: 0,
                asset,
                offset,
                requested: length,
                data,
            }
            .encode(id),
        ])
    }

    pub(super) fn take_request(&mut self) -> Option<Arc<Request>> {
        let Phase::Request(request) = &self.phase else {
            return None;
        };
        let request = request.clone();
        self.phase = Phase::Signing(request.clone());
        Some(request)
    }

    pub(super) fn expects(&self, request: &Arc<Request>) -> bool {
        matches!(&self.phase, Phase::Signing(active) if Arc::ptr_eq(active, request))
    }

    pub(super) fn signed(
        &mut self,
        request: &Arc<Request>,
        ticket: Option<Vec<u8>>,
    ) -> Result<Vec<Vec<u8>>> {
        let bytes = ticket
            .and_then(|ticket| request.reply(&ticket))
            .ok_or("no ticket from Apple")?;
        let offer = command(5, self.next(), &ticket_offer(bytes.len()));
        self.phase = Phase::Reply(bytes);
        Ok(vec![offer])
    }

    /// Run on the next tick, after the staging ack has gone out.
    pub(super) fn apply(&mut self) -> Result<Vec<Vec<u8>>> {
        if !self.staged() {
            return Err(INVALID);
        }
        self.phase = Phase::Applying;
        Ok(vec![command(0x0a, self.next(), &[])])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::superbinary::tests::package_bytes;
    use sha2::{Digest as _, Sha384};

    #[test]
    fn reads_need_not_be_in_order() {
        let mut missing = Missing::new(0..300);
        for read in [0..44, 84..94, 44..84, 84..94, 100..400] {
            missing.served(read).unwrap();
        }
        assert!(!missing.complete());
        missing.served(80..110).unwrap();
        assert!(missing.complete());
    }

    fn field(tag: u8, value: &[u8]) -> Vec<u8> {
        [
            &[0x88, 0xb2, 0x91, tag][..],
            &(value.len() as u32).to_be_bytes(),
            value,
        ]
        .concat()
    }

    /// Three small components, in reverse order in the case's request.
    fn fixture() -> (Package, Vec<u8>) {
        let mut bytes = package_bytes();
        let mut rose = vec![0; 96];
        rose[32..40].copy_from_slice(b"rkosftab");
        rose[40] = 3;
        let mut metadata = [field(0, &1u32.to_be_bytes()), field(3, b"Rap")].concat();
        let mut rows = Vec::new();
        for (i, (tag, name)) in [
            (b"rkos", "RTKitOS"),
            (b"sbd1", "SoftwareBinaryDsp1"),
            (b"icnf", "RTKitIOConfig"),
        ]
        .into_iter()
        .enumerate()
        {
            let at = 48 + 16 * i;
            let offset = (rose.len() as u32).to_le_bytes();
            rose[at..at + 4].copy_from_slice(tag);
            rose[at + 4..at + 8].copy_from_slice(&offset);
            rose[at + 8] = 4;
            rose.extend(tag);
            let row = field(
                0x10,
                &[
                    field(0x11, tag),
                    field(0x12, name.as_bytes()),
                    field(0x13, &Sha384::digest(tag)),
                    field(0x14, &[0, 2]),
                    field(0x15, &[0, 1]),
                    field(0x16, &[0, 1]),
                    field(0x17, &[0, 1]),
                ]
                .concat(),
            );
            metadata.extend(&row);
            rows.push(row);
        }
        let put = |buf: &mut Vec<u8>, at: usize, section: &[u8]| {
            let start = (buf.len() as u32).to_be_bytes();
            buf[at..at + 4].copy_from_slice(&start);
            buf[at + 4..at + 8].copy_from_slice(&(section.len() as u32).to_be_bytes());
            buf.extend(section);
            let len = (buf.len() as u32).to_be_bytes();
            buf[8..12].copy_from_slice(&len);
        };
        bytes[48..52].copy_from_slice(b"ROSE");
        put(&mut bytes, 68, &metadata);
        put(&mut bytes, 76, &rose);
        let mut request = vec![0; 84];
        request[3] = 2;
        request[7] = 44;
        request[39] = 44;
        request[43] = 40;
        request[47] = 40;
        request[48..52].copy_from_slice(b"IM4M");
        put(&mut request, 28, &field(2, &IMAGE.to_be_bytes()));
        rows.reverse();
        let mut fields = [
            field(1, b"ROSE"),
            field(3, b"Rap"),
            field(6, &[7; 8]),
            field(7, &[8; 8]),
            field(8, &[9; 32]),
            rows.concat(),
        ]
        .concat();
        for tag in [4, 5, 9, 10, 11] {
            fields.extend(field(tag, &1u32.to_be_bytes()));
        }
        put(&mut request, 68, &fields);
        (Package::parse(bytes).unwrap(), request)
    }

    #[test]
    fn the_ticket_belongs_to_the_offered_image() {
        let (package, bytes) = fixture();
        let rose = Rose::of(&package).unwrap();
        assert!(Request::parse(bytes.clone(), IMAGE + 1, &rose).is_none());
        let mut other = bytes.clone();
        let digest = Sha384::digest(b"rkos");
        let at = other
            .windows(digest.len())
            .position(|w| w == digest.as_slice())
            .unwrap();
        other[at] ^= 1;
        assert!(Request::parse(other, IMAGE, &rose).is_none());
        let request = Request::parse(bytes.clone(), IMAGE, &rose).unwrap();
        assert!(request.reply(&[]).is_none());
        let reply = request.reply(b"ticket").unwrap();
        assert_eq!(&reply[bytes.len()..], b"ticket");
        assert_eq!(&reply[76..80], &(bytes.len() as u32).to_be_bytes());
    }

    #[test]
    fn the_case_on_9b47_extends_the_version_reply() {
        let mut case = Case::new(fixture().0).unwrap();
        case.acknowledge();
        case.begin().unwrap();
        let reply = [0, 0, 0, 6, 0, 0];
        assert!(case.discover(2, &reply[..5]).is_err());
        assert!(case.discover(2, &[0, 0, 0, 6, 0, 1]).is_err());
        assert!(case.discover(2, &reply).unwrap().is_empty());
        assert!(case.protocol);
    }

    #[test]
    fn only_a_staged_case_gets_apply_once() {
        let (package, bytes) = fixture();
        let mut case = Case::new(package).unwrap();
        assert!(case.begin().is_err());
        case.acknowledge();
        case.begin().unwrap();
        case.discover(2, &[0, 0, 0, 5]).unwrap();
        case.discover(
            4,
            &[0, 0, 0, 0, 0, 2, 0, 0, 0, 5, b'A', b'3', b'1', b'2', b'2'],
        )
        .unwrap();
        let mut version = vec![0, 0, 0, 0, 0, 5, 0, 0, 0, 16];
        version.extend([8u32, 1, 34, 0].into_iter().flat_map(u32::to_be_bytes));
        let offer = case.discover(4, &version).unwrap();
        case.received(&command(13, 1, &offer[0][6..])).unwrap();
        let read = |asset: u16, at: u32| {
            command(
                6,
                1,
                &[
                    &asset.to_be_bytes()[..],
                    &at.to_be_bytes(),
                    &CHUNK.to_be_bytes(),
                ]
                .concat(),
            )
        };
        case.received(&read(IMAGE, case.rose.data.start)).unwrap();
        case.received(&command(5, 2, &ticket_offer(bytes.len())))
            .unwrap();
        for (i, data) in bytes.chunks(CHUNK.into()).enumerate() {
            case.received(
                &Message::DataResponse {
                    status: 0,
                    asset: TICKET,
                    offset: i as u32 * u32::from(CHUNK),
                    requested: data.len() as u16,
                    data,
                }
                .encode(3),
            )
            .unwrap();
        }
        let request = case.take_request().unwrap();
        assert!(case.take_request().is_none());
        let offer = case.signed(&request, Some(b"ticket".to_vec())).unwrap();
        case.received(&command(13, 4, &offer[0][6..])).unwrap();
        assert!(case.apply().is_err());
        for at in (0..bytes.len() + 6).step_by(CHUNK.into()) {
            case.received(&read(TICKET, at as u32)).unwrap();
        }
        case.received(&command(9, 6, &[0, 1, 0, 1])).unwrap();
        assert!(case.apply().is_err());
        let ack = case.received(&command(9, 7, &[0, 7, 0, 1])).unwrap();
        assert_eq!(word(&ack[0]), 15);
        assert_eq!(word(&case.apply().unwrap()[0]), 10);
        assert!(case.apply().is_err());
        case.received(&command(11, 8, &[0, 0, 0, 1])).unwrap();
        assert_eq!(case.status().0, "case-accepted");
    }
}

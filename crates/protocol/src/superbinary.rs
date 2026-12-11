//! A UARP SuperBinary (`firmware.uarp` in Apple's asset), checked the way
//! the pods check it before they stage anything (docs/uarp.md §4), so a
//! broken download is never offered. Big-endian throughout.

use std::fmt;
use std::ops::Range;

use sha2::{Digest as _, Sha256};

use crate::firmware::ExactVersion;
use crate::uarp::Message;

/// Format, header length, binary length, version (4 × u32), metadata
/// (offset, length), payload headers (offset, length).
const HEADER_LEN: u32 = 0x2c;
/// The newest format the pods take.
const MAX_FORMAT: u32 = 4;
/// Header length, tag, version (4 × u32), metadata and data (offset, length).
const PAYLOAD_HEADER_LEN: u32 = 0x28;
/// The buds' firmware table: the only payload they stage.
const FTAB: [u8; 4] = *b"FTAB";
/// Metadata TLV: the payload's SHA-256.
const DIGEST: u32 = 0xCCD2_8107;

/// A checked SuperBinary, ready to offer.
#[derive(Clone)]
pub struct Package {
    bytes: Vec<u8>,
    version: ExactVersion,
    /// The header's binary length: what's offered and served.
    length: u32,
    payloads: Vec<Payload>,
    /// Index of the firmware table, whose position varies between images.
    ftab_index: usize,
}

/// The bytes aren't: 16 MB.
impl fmt::Debug for Package {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Package")
            .field("version", &self.version)
            .field("length", &self.length)
            .field("payloads", &self.payloads.len())
            .field("ftab", &self.ftab())
            .finish_non_exhaustive()
    }
}

/// Why a SuperBinary isn't offered.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub enum PackageError {
    TooShort,
    Format(u32),
    HeaderLength(u32),
    /// The header claims more than the file holds.
    Length(u32),
    /// A range past the binary length.
    Range(&'static str),
    PayloadHeaderLength,
    MetadataTlv,
    NoFtab,
    NoDigest,
    DigestMismatch,
}

impl fmt::Display for PackageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort => f.write_str("too short for a SuperBinary"),
            Self::Format(format) => write!(f, "unknown SuperBinary format {format}"),
            Self::HeaderLength(len) => write!(f, "header length {len:#x}, not 0x2c"),
            Self::Length(len) => write!(f, "binary length {len} past the file's end"),
            Self::Range(what) => write!(f, "{what} past the binary's end"),
            Self::PayloadHeaderLength => f.write_str("incomplete or unsupported payload header"),
            Self::MetadataTlv => f.write_str("a metadata entry past its range"),
            Self::NoFtab => f.write_str("no FTAB payload"),
            Self::NoDigest => f.write_str("FTAB has no SHA-256"),
            Self::DigestMismatch => f.write_str("FTAB doesn't match its SHA-256"),
        }
    }
}

impl std::error::Error for PackageError {}

fn be32(bytes: &[u8], at: u32) -> Option<u32> {
    let at = usize::try_from(at).ok()?;
    let word = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(word.try_into().ok()?))
}

/// `(offset, length)` at `at`, as a range within `limit`.
fn range(
    bytes: &[u8],
    at: u32,
    limit: u32,
    what: &'static str,
) -> Result<Range<u32>, PackageError> {
    let (start, len) = be32(bytes, at)
        .zip(be32(bytes, at + 4))
        .ok_or(PackageError::TooShort)?;
    start
        .checked_add(len)
        .filter(|&end| end <= limit)
        .map(|end| start..end)
        .ok_or(PackageError::Range(what))
}

fn slice<'a>(bytes: &'a [u8], range: &Range<u32>) -> &'a [u8] {
    // Ranges are checked against the binary length, within the file.
    &bytes[range.start as usize..range.end as usize]
}

/// One payload header.
#[derive(Clone, Debug)]
struct Payload {
    at: u32,
    tag: [u8; 4],
    metadata: Range<u32>,
    data: Range<u32>,
}

/// Metadata entries `[type 4] [length 4] [value]`.
fn tlvs(metadata: &[u8]) -> Result<Vec<(u32, &[u8])>, PackageError> {
    let mut entries = Vec::new();
    let mut rest = metadata;
    while !rest.is_empty() {
        let (head, tail) = rest
            .split_first_chunk::<8>()
            .ok_or(PackageError::MetadataTlv)?;
        let [kind, len] =
            [0, 4].map(|at| u32::from_be_bytes(head[at..at + 4].try_into().unwrap_or_default()));
        let len = usize::try_from(len).map_err(|_| PackageError::MetadataTlv)?;
        let (value, tail) = tail
            .split_at_checked(len)
            .ok_or(PackageError::MetadataTlv)?;
        entries.push((kind, value));
        rest = tail;
    }
    Ok(entries)
}

impl Package {
    /// Check `bytes` (a whole `firmware.uarp`) as the pods would, and
    /// `FTAB` against its digest.
    pub fn parse(bytes: Vec<u8>) -> Result<Self, PackageError> {
        let word = |at| be32(&bytes, at).ok_or(PackageError::TooShort);
        let format = word(0)?;
        if format > MAX_FORMAT {
            return Err(PackageError::Format(format));
        }
        let header_len = word(4)?;
        if header_len != HEADER_LEN {
            return Err(PackageError::HeaderLength(header_len));
        }
        let length = word(8)?;
        if usize::try_from(length).map_or(true, |len| len > bytes.len()) || length < HEADER_LEN {
            return Err(PackageError::Length(length));
        }
        let version =
            ExactVersion::from_be_bytes(bytes[12..].first_chunk().ok_or(PackageError::TooShort)?);
        range(&bytes, 28, length, "metadata")?;
        let headers = range(&bytes, 36, length, "payload headers")?;
        let table_len = headers.end - headers.start;
        if !table_len.is_multiple_of(PAYLOAD_HEADER_LEN) {
            return Err(PackageError::PayloadHeaderLength);
        }
        u16::try_from(table_len / PAYLOAD_HEADER_LEN)
            .map_err(|_| PackageError::Range("payload count"))?;
        let payloads = (headers.start..headers.end)
            .step_by(PAYLOAD_HEADER_LEN as usize)
            .map(|at| {
                if word(at)? != PAYLOAD_HEADER_LEN {
                    return Err(PackageError::PayloadHeaderLength);
                }
                Ok(Payload {
                    at,
                    tag: bytes[at as usize + 4..at as usize + 8]
                        .try_into()
                        .map_err(|_| PackageError::TooShort)?,
                    metadata: range(&bytes, at + 24, length, "payload metadata")?,
                    data: range(&bytes, at + 32, length, "payload data")?,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let ftab_index = payloads
            .iter()
            .position(|payload| payload.tag == FTAB)
            .ok_or(PackageError::NoFtab)?;
        let ftab = &payloads[ftab_index];
        let digest = tlvs(slice(&bytes, &ftab.metadata))?
            .into_iter()
            .find_map(|(kind, value)| (kind == DIGEST).then_some(value))
            .ok_or(PackageError::NoDigest)?;
        if Sha256::digest(slice(&bytes, &ftab.data)).as_slice() != digest {
            return Err(PackageError::DigestMismatch);
        }
        Ok(Self {
            version,
            length,
            payloads,
            ftab_index,
            bytes,
        })
    }

    /// Find a single nonempty tagged payload whose bytes are exclusively its own.
    /// This is required before attributing a stock range to a signed component.
    pub(crate) fn isolated_payload(&self, tag: [u8; 4]) -> Option<Range<u32>> {
        let mut matches = self.payloads.iter().filter(|payload| payload.tag == tag);
        let selected = matches.next()?;
        let data = &selected.data;
        if matches.next().is_some() || data.is_empty() {
            return None;
        }
        let overlaps = |other: &Range<u32>| {
            !other.is_empty() && data.start < other.end && other.start < data.end
        };
        let headers = range(&self.bytes, 36, self.length, "payload headers").ok()?;
        let metadata = range(&self.bytes, 28, self.length, "metadata").ok()?;
        if headers.start < HEADER_LEN
            || overlaps(&(0..HEADER_LEN))
            || overlaps(&headers)
            || overlaps(&metadata)
            || self.payloads.iter().any(|payload| {
                overlaps(&payload.metadata)
                    || (payload.at != selected.at && overlaps(&payload.data))
            })
        {
            return None;
        }
        Some(data.clone())
    }

    /// Payloads that require Apple signing during a case transfer. The earbuds
    /// only consume FTAB; their update path need not inspect other payloads.
    pub fn case_ticket_requirements(&self) -> Result<Vec<([u8; 4], &str)>, PackageError> {
        let mut required = Vec::new();
        for payload in &self.payloads {
            let mut personalize = None;
            let mut prefix = None;
            for (kind, value) in tlvs(slice(&self.bytes, &payload.metadata))? {
                match kind {
                    0x88B2_9100 if personalize.is_none() => {
                        let word = value.try_into().map_err(|_| PackageError::MetadataTlv)?;
                        personalize = Some(u32::from_be_bytes(word) != 0);
                    }
                    0x88B2_9103 if prefix.is_none() => {
                        prefix = Some(
                            std::str::from_utf8(value).map_err(|_| PackageError::MetadataTlv)?,
                        );
                    }
                    0x88B2_9100 | 0x88B2_9103 => return Err(PackageError::MetadataTlv),
                    _ => {}
                }
            }
            if personalize == Some(true) {
                let prefix = prefix
                    .filter(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric()))
                    .ok_or(PackageError::MetadataTlv)?;
                required.push((payload.tag, prefix));
            }
        }
        Ok(required)
    }

    /// The same package claiming the next release, for a case probe when
    /// nothing newer exists: the pods take only a newer offer, and compare
    /// `FTAB`'s own version too (docs/case.md). Never stageable: at the
    /// end they require the image's `bver` to match the offer.
    pub fn bumped(mut self) -> Self {
        self.version.release += 1;
        let release = 12 + 8;
        self.bytes[release..release + 4].copy_from_slice(&self.version.release.to_be_bytes());
        let last = self.payloads[self.ftab_index].at as usize + 8 + 12;
        let word = be32(&self.bytes, last as u32).expect("a checked payload header");
        self.bytes[last..last + 4].copy_from_slice(&word.wrapping_add(1).to_be_bytes());
        self
    }

    /// The SuperBinary's version, e.g. `9.0.348`.
    pub fn version(&self) -> ExactVersion {
        self.version
    }

    /// Asset Available for it as `asset`: the header's version bytes,
    /// binary length and payload count.
    pub fn offer(&self, asset: u16) -> Message<'static> {
        Message::Offer {
            asset,
            version: *self.bytes[12..].first_chunk().expect("a checked header"),
            length: self.length,
            payloads: self.payloads.len() as u16, // checked by parse
        }
    }

    /// The whole file, as parsed.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Where `FTAB`'s data lies: the bulk of a transfer, and its progress.
    pub fn ftab(&self) -> Range<u32> {
        self.payloads[self.ftab_index].data.clone()
    }

    /// Up to `length` bytes at `offset`, cut at the binary's end; `None`
    /// past it.
    pub fn read(&self, offset: u32, length: u16) -> Option<&[u8]> {
        let end = offset.saturating_add(length.into()).min(self.length);
        (offset <= self.length).then(|| slice(&self.bytes, &(offset..end)))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const AUCH_DATA: &[u8] = b"sound";
    const TRAILER: &[u8] = b"trailer";
    const FTAB_DATA: &[u8] = b"rkosftab and the buds' images";

    /// A small SuperBinary like 9A348's: a sound, then FTAB with its
    /// digest and `0xCCD28112` = 1, then 7 trailing bytes past the binary
    /// length (Apple's files have some).
    pub(crate) fn package_bytes() -> Vec<u8> {
        package_bytes_with(FTAB_DATA)
    }

    #[test]
    fn case_ticket_metadata_is_scoped_to_its_payload() {
        fn with_metadata(entries: &[(u32, &[u8])]) -> Package {
            let mut raw = package_bytes();
            let start = raw.len() as u32;
            for (tag, value) in entries {
                raw.extend_from_slice(&tag.to_be_bytes());
                raw.extend_from_slice(&(value.len() as u32).to_be_bytes());
                raw.extend_from_slice(value);
            }
            let end = raw.len() as u32;
            raw[8..12].copy_from_slice(&end.to_be_bytes());
            let at = HEADER_LEN as usize + 24;
            raw[at..at + 4].copy_from_slice(&start.to_be_bytes());
            raw[at + 4..at + 8].copy_from_slice(&(end - start).to_be_bytes());
            Package::parse(raw).unwrap()
        }
        let required = (0x88B2_9100, &1u32.to_be_bytes()[..]);
        let prefix = (0x88B2_9103, &b"Rap"[..]);
        assert_eq!(
            with_metadata(&[required, prefix])
                .case_ticket_requirements()
                .unwrap(),
            vec![(*b"AUCH", "Rap")]
        );
        assert!(
            with_metadata(&[prefix])
                .case_ticket_requirements()
                .unwrap()
                .is_empty()
        );
        for invalid in [
            vec![required],
            vec![required, required, prefix],
            vec![required, prefix, prefix],
            vec![(0x88B2_9100, &[1][..]), prefix],
        ] {
            assert!(matches!(
                with_metadata(&invalid).case_ticket_requirements(),
                Err(PackageError::MetadataTlv)
            ));
        }
    }

    /// The same with `ftab` as FTAB's data.
    pub(crate) fn package_bytes_with(ftab: &[u8]) -> Vec<u8> {
        package_bytes_with_payload(b"AUCH", AUCH_DATA, ftab)
    }

    /// A synthetic first payload followed by an FTAB with a valid digest.
    pub(crate) fn package_bytes_with_payload(tag: &[u8; 4], data: &[u8], ftab: &[u8]) -> Vec<u8> {
        let payloads = 2u32;
        let headers_at = HEADER_LEN;
        let metadata_at = headers_at + payloads * PAYLOAD_HEADER_LEN;
        let ftab_metadata = [
            &DIGEST.to_be_bytes()[..],
            &32u32.to_be_bytes(),
            &Sha256::digest(ftab),
            &0xCCD2_8112u32.to_be_bytes(),
            &2u32.to_be_bytes(),
            &[0, 1],
        ]
        .concat();
        let metadata_len = ftab_metadata.len() as u32;
        let data_at = metadata_at + metadata_len;
        let ftab_at = data_at + data.len() as u32;
        let length = ftab_at + ftab.len() as u32;
        let be = |words: &[u32]| {
            words
                .iter()
                .flat_map(|w| w.to_be_bytes())
                .collect::<Vec<_>>()
        };
        let payload = |tag: &[u8; 4], version: [u32; 4], metadata: [u32; 2], data: [u32; 2]| {
            [
                &PAYLOAD_HEADER_LEN.to_be_bytes()[..],
                tag,
                &be(&version),
                &be(&metadata),
                &be(&data),
            ]
            .concat()
        };
        [
            be(&[
                3,
                HEADER_LEN,
                length,
                9,
                0,
                348,
                0,
                metadata_at,
                0,
                headers_at,
            ]),
            be(&[payloads * PAYLOAD_HEADER_LEN]),
            payload(
                tag,
                [0, 0, 3, 3],
                [metadata_at, 0],
                [data_at, data.len() as u32],
            ),
            payload(
                b"FTAB",
                [90, 224_854_016, 26_214_400, 6807],
                [metadata_at, metadata_len],
                [ftab_at, ftab.len() as u32],
            ),
            ftab_metadata,
            data.to_vec(),
            ftab.to_vec(),
            TRAILER.to_vec(),
        ]
        .concat()
    }

    pub(crate) fn package() -> Package {
        Package::parse(package_bytes()).unwrap()
    }

    /// Its binary length: without the trailer.
    pub(crate) fn package_length() -> u32 {
        u32::try_from(package_bytes().len() - TRAILER.len()).unwrap()
    }

    #[test]
    fn a_bumped_package_claims_the_next_release() {
        let bumped = package().bumped();
        assert_eq!(bumped.version().to_string(), "9.0.349");
        let Message::Offer { version, .. } = bumped.offer(1) else {
            panic!("an offer");
        };
        assert_eq!(version[..], bumped.bytes()[12..28]);
        let reparsed = Package::parse(bumped.bytes().to_vec()).unwrap();
        assert_eq!(
            reparsed.version(),
            bumped.version(),
            "FTAB's digest still holds"
        );
        let ftab_version = bumped.payloads[bumped.ftab_index].at as usize + 8;
        assert_eq!(
            be32(bumped.bytes(), ftab_version as u32 + 12),
            Some(6808),
            "FTAB's own last version word"
        );
    }

    #[test]
    fn a_superbinary_is_checked_and_read() {
        let bytes = package_bytes();
        let package = package();
        assert_eq!(package.version().to_string(), "9.0.348");
        let Message::Offer {
            asset: 1,
            version,
            length,
            payloads: 2,
        } = package.offer(1)
        else {
            panic!("an offer of asset 1, two payloads");
        };
        assert_eq!(version[..], bytes[12..28]);
        assert_eq!(length, package_length());
        let ftab = package.ftab();
        assert_eq!(&bytes[ftab.start as usize..ftab.end as usize], FTAB_DATA);
        assert_eq!(package.read(0, 4), Some(&[0, 0, 0, 3][..]));
        let end = package_length();
        assert_eq!(
            package.read(end - 2, 475),
            Some(&FTAB_DATA[FTAB_DATA.len() - 2..])
        );
        assert_eq!(package.read(end, 4), Some(&[][..]));
        assert_eq!(package.read(end + 1, 4), None);
        assert_eq!(package.read(u32::MAX, u16::MAX), None);
    }

    #[test]
    fn broken_superbinaries_are_refused() {
        let parse = |edit: &dyn Fn(&mut Vec<u8>)| {
            let mut bytes = package_bytes();
            edit(&mut bytes);
            Package::parse(bytes).err()
        };
        let set = |at: usize, word: u32| {
            move |bytes: &mut Vec<u8>| {
                bytes[at..at + 4].copy_from_slice(&word.to_be_bytes());
            }
        };
        assert_eq!(parse(&|_| {}), None);
        assert_eq!(parse(&set(0, 5)), Some(PackageError::Format(5)));
        assert_eq!(parse(&set(4, 0x30)), Some(PackageError::HeaderLength(0x30)));
        assert_eq!(
            parse(&set(8, u32::MAX)),
            Some(PackageError::Length(u32::MAX))
        );
        assert_eq!(
            parse(&set(40, 0x1000)),
            Some(PackageError::Range("payload headers"))
        );
        assert_eq!(
            parse(&set(0x2c + 0x28 + 4, u32::from_be_bytes(*b"STFC"))),
            Some(PackageError::NoFtab)
        );
        // A partial record after FTAB used to be silently dropped from the offer.
        assert_eq!(
            parse(&set(40, 2 * PAYLOAD_HEADER_LEN + 1)),
            Some(PackageError::PayloadHeaderLength)
        );
        assert_eq!(
            parse(&set(HEADER_LEN as usize, PAYLOAD_HEADER_LEN - 4)),
            Some(PackageError::PayloadHeaderLength)
        );
        // FTAB's data one byte longer than the binary.
        let ftab_len_at = 0x2c + 0x28 + 36;
        let len = u32::try_from(FTAB_DATA.len()).unwrap();
        assert_eq!(
            parse(&set(ftab_len_at, len + 1)),
            Some(PackageError::Range("payload data"))
        );
        assert_eq!(
            parse(&|bytes| {
                let at = bytes.len() - TRAILER.len() - 1;
                bytes[at] ^= 1;
            }),
            Some(PackageError::DigestMismatch)
        );
        // FTAB's metadata cut to its first entry's header.
        let metadata_len_at = 0x2c + 0x28 + 28;
        assert_eq!(
            parse(&set(metadata_len_at, 8)),
            Some(PackageError::MetadataTlv)
        );
        assert_eq!(
            parse(&set(metadata_len_at, 0)),
            Some(PackageError::NoDigest)
        );
        assert_eq!(
            Package::parse(vec![0; 3]).err(),
            Some(PackageError::TooShort)
        );
    }
}

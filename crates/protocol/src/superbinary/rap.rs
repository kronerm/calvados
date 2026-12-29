//! The case asks for a Rap ticket in a one-payload IM4M SuperBinary.
//! Bind it to the ROSE components in the offered package before asking
//! Apple. The reply is the same envelope with the ticket as payload data.

use std::collections::BTreeMap;
use std::ops::Range;

use sha2::{Digest as _, Sha384};

use super::{HEADER_LEN, PAYLOAD_HEADER_LEN, Package, be32, range, slice, tlvs};

type Fields<'a> = BTreeMap<u32, &'a [u8]>;
type Measurements = BTreeMap<&'static str, [u8; 48]>;

/// The three entries in ROSE's rkosftab and their manifest names.
const PARTS: [(&[u8; 4], &str); 3] = [
    (b"rkos", "Rap,RTKitOS"),
    (b"sbd1", "Rap,SoftwareBinaryDsp1"),
    (b"icnf", "Rap,RTKitIOConfig"),
];

#[derive(Debug)]
pub(crate) struct Rose {
    pub data: Range<u32>,
    measured: Measurements,
}

/// The fields common to the stock and requested measurements. Only the
/// component rows repeat, and their order differs between the two.
fn fields(bytes: &[u8]) -> Option<(Fields<'_>, Measurements)> {
    let mut fields = Fields::new();
    let mut measured = Measurements::new();
    for (tag, value) in tlvs(bytes).ok()? {
        if tag != 0x88b2_9110 {
            fields.insert(tag, value).is_none().then_some(())?;
            continue;
        }
        let mut row = Fields::new();
        for (key, item) in tlvs(value).ok()? {
            row.insert(key, item).is_none().then_some(())?;
        }
        let id = row.remove(&0x88b2_9111)?;
        let (_, name) = PARTS.iter().find(|(tag, _)| id == *tag)?;
        let digest = row.remove(&0x88b2_9113)?.try_into().ok()?;
        // ESEC and EPRO follow the device's modes. The case returns
        // their presence markers byte-swapped. Trusted is big-endian.
        if row.remove(&0x88b2_9112)? != name.strip_prefix("Rap,")?.as_bytes()
            || row.remove(&0x88b2_9114)? != [0, 2]
            || !matches!(row.remove(&0x88b2_9115)?, [0, 1] | [1, 0])
            || !matches!(row.remove(&0x88b2_9116)?, [0, 1] | [1, 0])
            || row.remove(&0x88b2_9117)? != [0, 1]
            || !row.is_empty()
            || measured.insert(*name, digest).is_some()
        {
            return None;
        }
    }
    (measured.len() == PARTS.len()).then_some((fields, measured))
}

impl Rose {
    pub(crate) fn of(package: &Package) -> Option<Self> {
        let mut payloads = package.payloads.iter().filter(|p| p.tag == *b"ROSE");
        let rose = payloads.next()?;
        let (mut meta, measured) = fields(slice(package.bytes(), &rose.metadata))?;
        let bytes = slice(package.bytes(), &rose.data);
        if payloads.next().is_some()
            || meta.remove(&0x88b2_9100)? != 1u32.to_be_bytes()
            || meta.remove(&0x88b2_9103)? != b"Rap"
            || !meta.is_empty()
            || bytes.get(32..40)? != b"rkosftab"
        {
            return None;
        }
        let word = |bytes: &[u8]| Some(u32::from_le_bytes(bytes.try_into().ok()?) as usize);
        let count = word(bytes.get(40..44)?)?;
        let directory = bytes.get(48..)?.get(..count.checked_mul(16)?)?;
        for (tag, name) in PARTS {
            let mut rows = directory
                .as_chunks::<16>()
                .0
                .iter()
                .filter(|row| row[..4] == *tag);
            let row = rows.next()?;
            let start = word(&row[4..8])?;
            let length = word(&row[8..12])?;
            let data = bytes.get(start..)?.get(..length)?;
            if rows.next().is_some() || Sha384::digest(data).as_slice() != measured[name] {
                return None;
            }
        }
        Some(Self {
            data: rose.data.clone(),
            measured,
        })
    }
}

/// One case's request. Never logged or cached.
pub struct Request {
    pub ecid: u64,
    pub nonce: [u8; 32],
    pub board: u32,
    pub chip: u32,
    pub domain: u32,
    pub security: bool,
    pub production: bool,
    pub live_nonce: Option<bool>,
    pub components: Measurements,
    template: Vec<u8>,
    data_field: usize,
}

impl Request {
    pub(crate) fn parse(bytes: Vec<u8>, parent: u16, rose: &Rose) -> Option<Self> {
        let (length, rows) = Package::headers(&bytes).ok()?;
        let [row] = rows.as_slice() else { return None };
        let common = range(&bytes, 28, length, "metadata").ok()?;
        let mut sections = [
            0..HEADER_LEN,
            row.at..row.at + PAYLOAD_HEADER_LEN,
            common.clone(),
            row.metadata.clone(),
        ];
        sections.sort_by_key(|r| r.start);
        if !matches!(be32(&bytes, 0)?, 2 | 3)
            || length as usize != bytes.len()
            || sections.windows(2).any(|s| s[0].end > s[1].start)
            || row.tag != *b"IM4M"
            || !row.data.is_empty()
            || !matches!(tlvs(slice(&bytes, &common)).ok()?.as_slice(),
                [(0x88b2_9102, id)] if *id == parent.to_be_bytes())
        {
            return None;
        }
        let (mut meta, components) = fields(slice(&bytes, &row.metadata))?;
        let ecid = u64::from_be_bytes(meta.remove(&0x88b2_9106)?.try_into().ok()?);
        let raw = u64::from_be_bytes(meta.remove(&0x88b2_9107)?.try_into().ok()?);
        let nonce: [u8; 32] = meta.remove(&0x88b2_9108)?.try_into().ok()?;
        if components != rose.measured
            || meta.remove(&0x88b2_9101)? != b"ROSE"
            || meta.remove(&0x88b2_9103)? != b"Rap"
            || ecid == 0 || nonce == [0; 32]
            // Both byte orders of the diagnostic nonce.
            || matches!(raw, 0 | 0x1234_5678_9876_5432 | 0x7856_3412_3254_7698)
        {
            return None;
        }
        let live_nonce = match meta.remove(&0x88b2_9118) {
            Some([0]) => Some(false),
            Some([1]) => Some(true),
            None => None,
            _ => return None,
        };
        let mut word = |tag| Some(u32::from_be_bytes(meta.remove(&tag)?.try_into().ok()?));
        let flag = |value| match value {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        };
        let board = word(0x88b2_9104)?;
        let chip = word(0x88b2_9105)?;
        let domain = word(0x88b2_9109)?;
        let security = flag(word(0x88b2_910a)?)?;
        let production = flag(word(0x88b2_910b)?)?;
        if meta.iter().any(|(key, value)| {
            !matches!(key, 0x88b2_910c | 0x88b2_910e | 0x88b2_910f) || value.len() != 4
        }) {
            return None;
        }
        Some(Self {
            ecid,
            nonce,
            board,
            chip,
            domain,
            security,
            production,
            live_nonce,
            components,
            template: bytes,
            data_field: row.at as usize + 32,
        })
    }

    pub(crate) fn reply(&self, ticket: &[u8]) -> Option<Vec<u8>> {
        if ticket.is_empty() || ticket.len() > 1 << 20 {
            return None;
        }
        let mut bytes = self.template.clone();
        let start = u32::try_from(bytes.len()).ok()?;
        let size = u32::try_from(ticket.len()).ok()?;
        bytes[8..12].copy_from_slice(&start.checked_add(size)?.to_be_bytes());
        let at = self.data_field;
        bytes[at..at + 4].copy_from_slice(&start.to_be_bytes());
        bytes[at + 4..at + 8].copy_from_slice(&size.to_be_bytes());
        bytes.extend_from_slice(ticket);
        Some(bytes)
    }
}

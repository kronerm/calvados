//! Offline replay of the single-payload ROSE request/response file format.
//! CoreUARP (25G76) sets each pending payload's data from its TSS ticket,
//! then serializes that same SuperBinary. The parent asset ID is protocol
//! metadata. A match does not authenticate a ticket or bind it to a device.

use std::{collections::BTreeSet, io::Read};

use anyhow::{Context as _, Result, ensure};

use protocol::uarp::{CASE, Message, Received, case_transfer::Im4mReceiver};

use super::read_rap_ticket;

const HEADER: usize = 44;
const ROW: usize = 40;
const METADATA: usize = HEADER + ROW;
const MAX_ASSET: usize = 1 << 20;
const COMPONENT: u32 = 0x88b2_9110;

/// Only byte counts cross the offline replay boundary.
pub struct RapReplay {
    pub ticket_bytes: usize,
    pub reply_bytes: usize,
}

/// Insert a parsed Rap ticket into the original dynamic IM4M request asset.
///
/// The request must belong to `parent` and match the supported one-payload
/// ROSE layout. This validates framing and personalization fields, but cannot
/// authenticate the ticket or establish that a device will accept it. The
/// caller must bind both inputs to the same live case session.
pub fn build_rap_reply(request: impl Read, response: impl Read, parent: u16) -> Result<Vec<u8>> {
    let mut template = Vec::new();
    request
        .take(MAX_ASSET as u64 + 1)
        .read_to_end(&mut template)?;
    ensure!(template.len() <= MAX_ASSET, "request asset too large");
    let ticket = read_rap_ticket(response)?;
    fill_template(template, &ticket, parent)
}

/// Simulate the host file transformation with a saved request and TSS reply.
/// Neither input is transmitted, and the reconstructed asset stays in memory.
pub fn replay_rap_reply(request: impl Read, response: impl Read, parent: u16) -> Result<RapReplay> {
    let reply = build_rap_reply(request, response, parent)?;
    let ticket_bytes = sections(&reply)?.data.len();
    simulate_delivery(&reply, parent)?;
    Ok(RapReplay {
        ticket_bytes,
        reply_bytes: reply.len(),
    })
}

// Only in-memory endpoints participate. The simulated accessory uses the
// existing dynamic-asset receiver with the two roles reversed. A successful
// replay establishes framing and byte delivery, not real case acceptance.
fn simulate_delivery(reply: &[u8], parent: u16) -> Result<()> {
    fn relay(inner: &[u8], id: u16) -> Vec<u8> {
        Message::Relay {
            downstream: CASE,
            message: inner,
        }
        .encode(id)
    }
    fn inner(packet: &[u8]) -> Result<&[u8]> {
        match Received::parse(packet) {
            Some(Received::Relayed {
                downstream: CASE,
                message,
            }) => Ok(message),
            _ => anyhow::bail!("unexpected replay endpoint"),
        }
    }

    // Allocate a different host-to-case asset ID for the response. The
    // descriptor is synthetic; re-use the template's four version words.
    let asset = if parent == 1 { 2u16 } else { 1u16 };
    let descriptor = [
        &b"IM4M"[..],
        &2u16.to_be_bytes(),
        &asset.to_be_bytes(),
        &reply[12..28],
        &(reply.len() as u32).to_be_bytes(),
        &1u16.to_be_bytes(),
    ]
    .concat();
    let offer = [&[0, 5, 0, 30, 0, 1][..], &descriptor].concat();
    let mut peer = Im4mReceiver::default();
    let ack = peer
        .receive_case(&relay(&offer, 31), 1, 21)
        .context("response offer declined in replay")?;
    let ack = inner(&ack)?;
    ensure!(
        matches!(Received::parse(ack), Some(Received::OfferAck { asset: id }) if id == asset)
            && ack.get(6..) == Some(descriptor.as_slice()),
        "incorrect response offer echo"
    );

    let mut delivered = 0;
    for id in 2u16..=u16::MAX {
        let request = peer
            .request_body_range(242, id, id.wrapping_add(20))?
            .context("missing response range request")?;
        let Some(Received::DataRequest {
            asset: requested_asset,
            offset,
            length,
        }) = Received::parse(inner(&request)?)
        else {
            anyhow::bail!("invalid replay range request");
        };
        ensure!(
            asset == requested_asset && offset as usize == delivered && length > 0,
            "unexpected replay range"
        );
        let end = delivered + usize::from(length);
        let chunk = reply
            .get(delivered..end)
            .context("replay range exceeds response")?;
        let response = Message::DataResponse {
            status: 0,
            asset,
            offset,
            requested: length,
            data: chunk,
        }
        .encode(id);
        peer.receive_case(
            &relay(&response, id.wrapping_add(30)),
            id.wrapping_add(1),
            id.wrapping_add(21),
        );
        delivered = end;
        if delivered == reply.len() {
            break;
        }
    }
    let (_, received) = peer.take_body().context("incomplete replay response")?;
    ensure!(
        received == reply,
        "received response differs from the template replay"
    );
    Ok(())
}

fn word(bytes: &[u8], at: usize) -> usize {
    u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
}

struct Sections<'a> {
    asset_metadata: &'a [u8],
    payload_metadata: &'a [u8],
    data: &'a [u8],
}

/// Support contiguous v2/v3 headers, payload row, asset/payload metadata, and
/// a final data section. Refuse unaccounted/padded or overlapping sections
/// rather than relocating opaque contents when the ticket changes the size.
fn sections(bytes: &[u8]) -> Result<Sections<'_>> {
    ensure!(
        bytes.len() >= METADATA
            && matches!(word(bytes, 0), 2 | 3)
            && word(bytes, 4) == HEADER
            && word(bytes, 8) == bytes.len()
            && word(bytes, 36) == HEADER
            && word(bytes, 40) == ROW
            && word(bytes, HEADER) == ROW
            && &bytes[48..52] == b"IM4M",
        "unsupported IM4M SuperBinary header"
    );
    let asset_at = word(bytes, 28);
    let asset_len = word(bytes, 32);
    let payload_at = METADATA
        .checked_add(asset_len)
        .context("invalid metadata length")?;
    ensure!(
        (asset_at == METADATA || (asset_len == 0 && asset_at == 0))
            && word(bytes, 68) == payload_at,
        "unsupported IM4M metadata layout"
    );
    let end = payload_at
        .checked_add(word(bytes, 72))
        .context("invalid metadata length")?;
    let data_len = word(bytes, 80);
    let data_at = word(bytes, 76);
    ensure!(
        (data_at == end || (data_len == 0 && data_at == 0))
            && end.checked_add(data_len) == Some(bytes.len()),
        "unsupported IM4M payload layout"
    );
    Ok(Sections {
        asset_metadata: &bytes[METADATA..payload_at],
        payload_metadata: &bytes[payload_at..end],
        data: &bytes[end..],
    })
}

fn field<'a>(input: &mut &'a [u8]) -> Result<(u32, &'a [u8])> {
    ensure!(input.len() >= 8, "truncated metadata field");
    let tag = u32::from_be_bytes(input[..4].try_into().unwrap());
    let (value, rest) = input[8..]
        .split_at_checked(word(input, 4))
        .context("truncated metadata value")?;
    *input = rest;
    Ok((tag, value))
}

fn component(mut fields: &[u8]) -> Result<[u8; 4]> {
    let mut tag = None;
    let mut name = None;
    let mut digest = None;
    let mut seen = BTreeSet::new();
    while !fields.is_empty() {
        let (key, value) = field(&mut fields)?;
        ensure!(seen.insert(key), "duplicate component field");
        match key {
            0x88b2_9111 => tag = Some(value),
            0x88b2_9112 => name = Some(value),
            0x88b2_9113 => digest = Some(value),
            _ => {}
        }
    }
    let tag: [u8; 4] = tag
        .and_then(|v| v.try_into().ok())
        .context("missing component tag")?;
    let expected: &[u8] = match &tag {
        b"rkos" => b"RTKitOS",
        b"sbd1" => b"SoftwareBinaryDsp1",
        b"icnf" => b"RTKitIOConfig",
        _ => anyhow::bail!("unsupported ROSE component"),
    };
    ensure!(
        name == Some(expected) && digest.is_some_and(|v| v.len() == 48),
        "invalid ROSE component measurement"
    );
    Ok(tag)
}

fn check_template(parts: &Sections<'_>, parent: u16) -> Result<()> {
    ensure!(
        parts.data.is_empty(),
        "expected a request with an empty payload"
    );
    let mut asset = parts.asset_metadata;
    let (tag, value) = field(&mut asset)?;
    ensure!(
        asset.is_empty() && tag == 0x88b2_9102 && value == parent.to_be_bytes(),
        "invalid ROSE parent asset metadata"
    );
    let mut payload = parts.payload_metadata;
    let mut seen = BTreeSet::new();
    let mut measured = BTreeSet::new();
    while !payload.is_empty() {
        let (tag, value) = field(&mut payload)?;
        if tag == COMPONENT {
            ensure!(
                measured.insert(component(value)?),
                "duplicate measured component"
            );
            continue;
        }
        ensure!(seen.insert(tag), "duplicate payload metadata");
        let valid = match tag {
            0x88b2_9101 => value == b"ROSE",
            // The parent belongs exclusively to asset metadata.
            0x88b2_9102 => false,
            0x88b2_9103 => value == b"Rap",
            0x88b2_9104 | 0x88b2_9105 | 0x88b2_9109 => value.len() == 4,
            0x88b2_910a | 0x88b2_910b => matches!(value, [0, 0, 0, 0 | 1]),
            0x88b2_9106 => value.len() == 8 && value != [0; 8],
            0x88b2_9107 => !value.is_empty(),
            // Ticket-name variants, a preexisting manifest, and opaque ECIDData
            // are outside this numeric-ECID, plain Rap response profile.
            0x88b2_9125 | 0x88b2_9126 | 0x88b2_9130 | 0x88b2_9135 => false,
            _ => true,
        };
        ensure!(valid, "unsupported ROSE personalization metadata");
    }
    ensure!(
        [0x88b2_9101, 0x88b2_9103, 0x88b2_9106, 0x88b2_9107]
            .iter()
            .all(|tag| seen.contains(tag))
            && measured.len() == 3,
        "incomplete ROSE request metadata"
    );
    Ok(())
}

fn fill_template(mut template: Vec<u8>, ticket: &[u8], parent: u16) -> Result<Vec<u8>> {
    check_template(&sections(&template)?, parent)?;
    let start = u32::try_from(template.len())?;
    let size = u32::try_from(ticket.len())?;
    let total = start.checked_add(size).context("reply too large")?;
    ensure!(
        total as usize <= MAX_ASSET,
        "reply exceeds offline peer size limit"
    );
    template[8..12].copy_from_slice(&total.to_be_bytes());
    template[76..80].copy_from_slice(&start.to_be_bytes());
    template[80..84].copy_from_slice(&size.to_be_bytes());
    template.extend_from_slice(ticket);
    ensure!(
        sections(&template)?.data == ticket,
        "invalid reconstructed response"
    );
    Ok(template)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tlv(tag: u32, value: &[u8]) -> Vec<u8> {
        [
            &tag.to_be_bytes()[..],
            &(value.len() as u32).to_be_bytes(),
            value,
        ]
        .concat()
    }

    fn metadata() -> Vec<u8> {
        let mut bytes = [
            tlv(0x88b2_9101, b"ROSE"),
            tlv(0x88b2_9103, b"Rap"),
            tlv(0x88b2_9106, &71u64.to_be_bytes()),
            tlv(0x88b2_9107, b"private-challenge"),
        ]
        .concat();
        for (tag, name) in [
            (b"rkos", b"RTKitOS".as_slice()),
            (b"sbd1", b"SoftwareBinaryDsp1"),
            (b"icnf", b"RTKitIOConfig"),
        ] {
            bytes.extend(tlv(
                COMPONENT,
                &[
                    tlv(0x88b2_9111, tag),
                    tlv(0x88b2_9112, name),
                    tlv(0x88b2_9113, &[0xaa; 48]),
                ]
                .concat(),
            ));
        }
        bytes
    }

    // An independent encoder for both the empty input and the expected output.
    fn encoded(common: &[u8], payload: &[u8], data: &[u8]) -> Vec<u8> {
        let asset_at = 84u32;
        let payload_at = asset_at + common.len() as u32;
        let data_at = payload_at + payload.len() as u32;
        let size = data_at + data.len() as u32;
        let header = [
            3u32,
            44,
            size,
            1,
            2,
            3,
            4,
            asset_at,
            common.len() as u32,
            44,
            40,
        ]
        .map(u32::to_be_bytes)
        .concat();
        let row = [
            40u32,
            u32::from_be_bytes(*b"IM4M"),
            5,
            6,
            7,
            8,
            payload_at,
            payload.len() as u32,
            data_at,
            data.len() as u32,
        ]
        .map(u32::to_be_bytes)
        .concat();
        [header.as_slice(), &row, common, payload, data].concat()
    }

    #[test]
    fn supplied_ticket_becomes_payload_data_and_all_metadata_survives() {
        let common = tlv(0x88b2_9102, &[0, 7]);
        let fields = metadata();
        let ticket = b"private-ticket";
        let expected = encoded(&common, &fields, ticket);
        let mut request = encoded(&common, &fields, &[]);
        for empty_offset in [0u32, request.len() as u32] {
            request[76..80].copy_from_slice(&empty_offset.to_be_bytes());
            assert_eq!(fill_template(request.clone(), ticket, 7).unwrap(), expected);
        }
        // The A3122 uses v2 with a zero data offset for its empty request.
        let mut v2_request = request.clone();
        v2_request[0..4].copy_from_slice(&2u32.to_be_bytes());
        v2_request[76..80].copy_from_slice(&0u32.to_be_bytes());
        let mut v2_expected = expected.clone();
        v2_expected[0..4].copy_from_slice(&2u32.to_be_bytes());
        assert_eq!(fill_template(v2_request, ticket, 7).unwrap(), v2_expected);
        let xml =
            b"<plist><dict><key>Rap,Ticket</key><data>cHJpdmF0ZS10aWNrZXQ=</data></dict></plist>";
        assert_eq!(
            build_rap_reply(request.as_slice(), xml.as_slice(), 7).unwrap(),
            expected
        );
        let report = replay_rap_reply(request.as_slice(), xml.as_slice(), 7).unwrap();
        assert_eq!(
            (report.ticket_bytes, report.reply_bytes),
            (ticket.len(), expected.len())
        );
        let denied = b"STATUS=94&MESSAGE=DENIED&REQUEST_STRING=private-ticket";
        let err = replay_rap_reply(request.as_slice(), denied.as_slice(), 7)
            .err()
            .unwrap()
            .to_string();
        assert_eq!(err, "unsuccessful or malformed TSS envelope");
    }

    #[test]
    fn inconsistent_duplicate_or_ambiguous_templates_are_rejected() {
        let fields = metadata();
        let common = tlv(0x88b2_9102, &[0, 7]);
        let request = encoded(&common, &fields, &[]);
        assert!(fill_template(request.clone(), b"x", 8).is_err());
        for invalid_asset in [
            Vec::new(),
            tlv(0x88b2_9102, &[0, 8]),
            tlv(0x88b2_9102, &[7]),
            tlv(0x120, b"instance metadata"),
            [common.clone(), common.clone()].concat(),
            [common.clone(), tlv(0x120, b"extra metadata")].concat(),
        ] {
            assert!(fill_template(encoded(&invalid_asset, &fields, &[]), b"x", 7).is_err());
        }
        assert!(fill_template(encoded(&common, &fields, b"old ticket"), b"x", 7).is_err());
        for pos in [0, 4, 8, 28, 32, 36, 40, 44, 48, 68, 72, 76, 80] {
            let mut bad = request.clone();
            bad[pos..pos + 4].copy_from_slice(&u32::MAX.to_be_bytes());
            assert!(fill_template(bad, b"x", 7).is_err(), "offset {pos}");
        }
        assert!(fill_template(request[..request.len() - 1].to_vec(), b"x", 7).is_err());
        for extra in [
            tlv(0x88b2_9102, &[0, 7]),
            tlv(0x88b2_9104, &[0; 8]),
            tlv(0x88b2_910a, &[0, 0, 0, 2]),
            tlv(0x88b2_9125, &[0; 4]),
            tlv(0x88b2_9126, &[0; 4]),
            tlv(0x88b2_9130, b"existing ticket"),
            tlv(0x88b2_9135, &[0; 8]),
        ] {
            let bad = encoded(&common, &[fields.clone(), extra.clone()].concat(), &[]);
            assert!(fill_template(bad, b"x", 7).is_err());
        }
        for (needle, replacement) in [(0x88b2_9107u32, 0x88b2_9108u32), (0x88b2_9106, 0x88b2_91ee)]
        {
            let mut bad = fields.clone();
            let at = bad
                .windows(4)
                .position(|w| w == needle.to_be_bytes())
                .unwrap();
            bad[at..at + 4].copy_from_slice(&replacement.to_be_bytes());
            assert!(fill_template(encoded(&common, &bad, &[]), b"x", 7).is_err());
        }
        let large = vec![0u8; MAX_ASSET + 1];
        assert!(replay_rap_reply(large.as_slice(), [].as_slice(), 7).is_err());
    }
}

//! Offline case-relay fixtures. No transport, service, network or device I/O.
use std::io::{Cursor, Read};

use protocol::superbinary::Package;
use protocol::uarp::case_relay::CaseRelay;
use protocol::uarp::{CASE, Message, Received};
use sha2::{Digest, Sha256};

// Apple's _Measurement-SHA256 for the complete A3122 9B47 ZIP, not the
// A3064 ZIP with the same build and SupportedProductTypes.
const CASE_ZIP_SHA256: &str = "3ad0de779ca60540795e96388d29193ff7963be3f24b832d2cb711b2a5046201";
const ASSET: u16 = 1;
// An inner-message budget for this simulation. The observed Pro 2 tunnel
// uses 0xf2; an A3063/A3122 transfer limit has not been measured.
const INNER_MTU: usize = 0xf2;
const RESPONSE_OVERHEAD: usize = 6 + 12;

fn wrap(inner: &[u8], downstream: u16, id: u16) -> Vec<u8> {
    Message::Relay {
        downstream,
        message: inner,
    }
    .encode(id)
}

fn case_message(packet: &[u8]) -> Option<&[u8]> {
    match Received::parse(packet)? {
        Received::Relayed {
            downstream: CASE,
            message,
        } => Some(message),
        _ => None,
    }
}

#[test]
fn captured_discovery_reports_the_case_protocol() {
    // Inner response from downstream 1, with a synthetic outer message ID.
    let captured = [0, 2, 0, 4, 0, 2, 0, 0, 0, 5];
    let packet = wrap(&captured, CASE, 40);
    assert!(matches!(
        Received::parse(case_message(&packet).unwrap()),
        Some(Received::VersionResponse {
            status: 0,
            version: 5
        })
    ));
    assert!(case_message(&wrap(&captured, 2, 40)).is_none());
    assert!(case_message(&captured).is_none());
    assert!(Received::parse(&captured[..9]).is_none());
    let refused = [0, 2, 0, 4, 0, 2, 0, 1, 0, 5];
    assert!(matches!(
        Received::parse(&refused),
        Some(Received::VersionResponse { status: 1, .. })
    ));
}

// The simulated accessory pulls one range. Build the request independently
// of the sender so that the test also checks the wire layout and byte order.
fn request(id: u16, asset: u16, offset: u32, length: u16) -> Vec<u8> {
    [
        &[0, 6, 0, 8][..],
        &id.to_be_bytes(),
        &asset.to_be_bytes(),
        &offset.to_be_bytes(),
        &length.to_be_bytes(),
    ]
    .concat()
}

#[test]
#[ignore = "set A3122_9B47_ZIP to the unmodified Apple case archive"]
fn replay_real_case_archive() {
    let path = std::env::var_os("A3122_9B47_ZIP").expect("missing A3122_9B47_ZIP");
    let zip = std::fs::read(path).expect("read local case archive");
    assert_eq!(
        hex::encode(Sha256::digest(&zip)),
        CASE_ZIP_SHA256,
        "wrong case archive"
    );
    let mut archive = zip::ZipArchive::new(Cursor::new(zip)).unwrap();
    let mut raw = Vec::new();
    archive
        .by_name("AssetData/Firmware.acsw/firmware.uarp")
        .unwrap()
        .read_to_end(&mut raw)
        .unwrap();
    let package = Package::parse(raw).unwrap();
    assert_eq!(package.version().to_string(), "9.1.47");
    assert_eq!(
        package.case_ticket_requirements().unwrap(),
        vec![(*b"ROSE", "Rap")]
    );
    use protocol::uarp::case_transfer::{CannotOffer, CaseTransfer};
    assert!(matches!(
        CaseTransfer::offer(&package, ASSET, INNER_MTU as u16, 4, 17),
        Err(CannotOffer::TicketRequired(tag)) if tag == *b"ROSE"
    ));
    let offer = package.offer(ASSET);
    let framed = wrap(&offer.encode(3), CASE, 17);
    let inner = case_message(&framed).unwrap();
    assert_eq!(&inner[..2], &5u16.to_be_bytes());
    assert_eq!(&inner[12..14], &ASSET.to_be_bytes());
    let Message::Offer {
        length, payloads, ..
    } = offer
    else {
        unreachable!()
    };
    assert_eq!(payloads, 19);
    assert_eq!(length, 17_881_231);
    let relay = CaseRelay::new(&package, ASSET, INNER_MTU as u16).unwrap();
    let end = usize::try_from(length).unwrap();
    let mut offset = 0usize;
    let mut responses = 0u32;
    while offset < end {
        let start = u32::try_from(offset).unwrap();
        let wanted = 475u16;
        // Each endpoint counts independently, skipping zero on rollover.
        let id = |initial: u32| ((responses + initial - 1) % u32::from(u16::MAX) + 1) as u16;
        let packet = wrap(&request(id(3), ASSET, start, wanted), CASE, id(6));
        let inner_id = id(4);
        let outer_id = id(18);
        let response = relay.data_reply(&packet, inner_id, outer_id).unwrap();
        assert_eq!(&response[..2], &0x1bu16.to_be_bytes());
        assert_eq!(
            &response[4..8],
            &[outer_id.to_be_bytes(), CASE.to_be_bytes()].concat()
        );
        let inner = case_message(&response).unwrap();
        let served = (end - offset).min(INNER_MTU - RESPONSE_OVERHEAD);
        assert_eq!(inner.len(), RESPONSE_OVERHEAD + served);
        assert_eq!(&inner[..2], &7u16.to_be_bytes());
        assert_eq!(
            usize::from(u16::from_be_bytes([inner[2], inner[3]])),
            inner.len() - 6
        );
        assert_eq!(&inner[4..8], &[inner_id.to_be_bytes(), [0, 0]].concat());
        assert_eq!(&inner[8..10], &ASSET.to_be_bytes());
        assert_eq!(&inner[10..14], &start.to_be_bytes());
        assert_eq!(&inner[14..16], &wanted.to_be_bytes());
        assert_eq!(
            usize::from(u16::from_be_bytes([inner[16], inner[17]])),
            served
        );
        assert_eq!(
            &inner[RESPONSE_OVERHEAD..],
            &package.bytes()[offset..offset + served]
        );
        offset += served;
        responses += 1;
    }
    // A repeat or backward seek must return bytes from the requested offset.
    let first = request(1, ASSET, 0, 44);
    let retry = relay.data_reply(&wrap(&first, CASE, 20), 8, 21).unwrap();
    assert_eq!(
        &case_message(&retry).unwrap()[RESPONSE_OVERHEAD..],
        &package.bytes()[..44]
    );
    assert!(relay.data_reply(&first, 1, 1).is_none());
    assert!(relay.data_reply(&wrap(&first, 2, 1), 1, 1).is_none());
    for req in [request(1, 2, 0, 44), request(1, ASSET, length + 1, 44)] {
        let packet = relay.data_reply(&wrap(&req, CASE, 1), 2, 3).unwrap();
        let inner = case_message(&packet).unwrap();
        assert_eq!(&inner[6..8], &0x11u16.to_be_bytes());
        assert_eq!(inner.len(), RESPONSE_OVERHEAD);
    }
    println!(
        "A3122 9B47: {payloads} payloads, {offset} bytes checked in {responses} simulated replies"
    );
}

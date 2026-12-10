//! The Python fixture supplies only stock bytes, synthetic identity fields and
//! a worker fixed to loopback TLS. This test never opens a Bluetooth adapter.
use std::collections::VecDeque;
use std::fs;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use protocol::aacp::{Packet, device_status, frame::data_frame};
use protocol::protocol::parse_datagram;
use protocol::uarp::case_transfer::Phase;
use protocol::uarp::{self, CASE, Message, Received};
use tokio::time::{sleep, timeout};

use super::{Completion, Order, Outcome, RapBridge, SIGN_KEEPALIVE};

fn test_path(name: &str) -> PathBuf {
    std::env::var_os(name)
        .expect("missing offline test fixture")
        .into()
}

/// A local sequenced-packet link uses the same AACP frames as the daemon's
/// socket, with the case side supplied by this test rather than Bluetooth.
struct VirtualCase {
    bridge: RapBridge,
    host: UnixDatagram,
    case: UnixDatagram,
    host_id: u16,
    case_id: u16,
}

impl VirtualCase {
    fn new(bridge: RapBridge) -> Self {
        let (host, case) = UnixDatagram::pair().unwrap();
        Self {
            bridge,
            host,
            case,
            host_id: 10,
            case_id: 10,
        }
    }

    fn receive_case(&mut self, frame: &[u8]) -> Vec<Vec<u8>> {
        self.case.send(frame).unwrap();
        let mut buffer = [0; 4096];
        let len = self.host.recv(&mut buffer).unwrap();
        let packets = parse_datagram(&buffer[..len]);
        assert_eq!(packets.len(), 1);
        let id = &mut self.host_id;
        self.bridge.receive(&packets[0], || {
            *id = id.wrapping_add(1).max(1);
            Some(*id)
        })
    }

    fn case_message(&mut self, kind: u16, fields: &[u8]) -> Vec<Vec<u8>> {
        self.case_id = self.case_id.wrapping_add(1).max(1);
        let inner = message(kind, self.case_id, fields);
        let outer = Message::Relay {
            downstream: CASE,
            message: &inner,
        }
        .encode(self.case_id);
        self.receive_case(&uarp::frame(&outer))
    }

    fn send_host(&mut self, frame: &[u8]) {
        self.host.send(frame).unwrap();
        self.bridge.sent(frame);
        let mut buffer = [0; 4096];
        let len = self.case.recv(&mut buffer).unwrap();
        assert_eq!(frame, &buffer[..len]);
    }

    fn poll(&mut self) -> (Option<Outcome>, Vec<Vec<u8>>) {
        let id = &mut self.host_id;
        self.bridge.poll(|| {
            *id = id.wrapping_add(1).max(1);
            Some(*id)
        })
    }

    fn abort(&mut self) -> Vec<Vec<u8>> {
        let id = &mut self.host_id;
        self.bridge.abort(|| {
            *id = id.wrapping_add(1).max(1);
            Some(*id)
        })
    }
}

fn message(kind: u16, id: u16, fields: &[u8]) -> Vec<u8> {
    [
        &kind.to_be_bytes()[..],
        &(fields.len() as u16).to_be_bytes(),
        &id.to_be_bytes(),
        fields,
    ]
    .concat()
}

fn inner(frame: &[u8]) -> Vec<u8> {
    let packets = parse_datagram(frame);
    let [Packet::Uarp(bytes)] = packets.as_slice() else {
        panic!("expected one UARP frame")
    };
    let Some(Received::Relayed {
        downstream: CASE,
        message,
    }) = Received::parse(bytes)
    else {
        panic!("expected case relay")
    };
    message.to_vec()
}

fn word16(bytes: &[u8]) -> u16 {
    u16::from_be_bytes(bytes.try_into().unwrap())
}

fn word32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().unwrap())
}

fn data_response(harness: &mut VirtualCase, asset: u16, offset: u32, length: u16, expected: &[u8]) {
    let request = [
        &asset.to_be_bytes()[..],
        &offset.to_be_bytes(),
        &length.to_be_bytes(),
    ]
    .concat();
    let frames = harness.case_message(6, &request);
    let [frame] = frames.as_slice() else {
        panic!("expected one stock data response")
    };
    harness.send_host(frame);
    let returned = inner(frame);
    assert_eq!(word16(&returned[..2]), 7);
    let fields = &returned[6..];
    assert_eq!(word16(&fields[..2]), 0);
    assert_eq!(word16(&fields[2..4]), asset);
    assert_eq!(word32(&fields[4..8]), offset);
    assert_eq!(word16(&fields[8..10]), length);
    assert_eq!(word16(&fields[10..12]) as usize, expected.len());
    assert_eq!(&fields[12..], expected);
}

fn identify_case(harness: &mut VirtualCase) -> Vec<Vec<u8>> {
    let primary = data_frame(device_status::PRIMARY_BUD_OPCODE, &[1, 0, 1, 1]);
    assert!(harness.receive_case(&primary).is_empty());
    // The virtual primary has accepted the separate, capped A3064 hold.
    harness.bridge.note_hold_status(true);
    let version_query = message(3, 3, &5u32.to_be_bytes());
    harness.send_host(&uarp::frame(
        &Message::Relay {
            downstream: CASE,
            message: &version_query,
        }
        .encode(3),
    ));
    let query = message(3, 4, &2u32.to_be_bytes());
    harness.send_host(&uarp::frame(
        &Message::Relay {
            downstream: CASE,
            message: &query,
        }
        .encode(4),
    ));
    let model = [
        &0u16.to_be_bytes()[..],
        &2u32.to_be_bytes(),
        &5u32.to_be_bytes(),
        b"A3122",
    ]
    .concat();
    assert!(harness.case_message(4, &model).is_empty());
    let version = [
        &0u16.to_be_bytes()[..],
        &5u32.to_be_bytes(),
        &16u32.to_be_bytes(),
        &8u32.to_be_bytes(),
        &1u32.to_be_bytes(),
        &34u32.to_be_bytes(),
        &0u32.to_be_bytes(),
    ]
    .concat();
    harness.case_message(4, &version)
}

fn identify_case_by_running_version(harness: &mut VirtualCase, running: [u32; 4]) -> Vec<Vec<u8>> {
    let primary = data_frame(device_status::PRIMARY_BUD_OPCODE, &[1, 0, 1, 1]);
    assert!(harness.receive_case(&primary).is_empty());
    harness.bridge.note_hold_status(true);
    for (index, query) in uarp::running_version_query().into_iter().enumerate() {
        harness.send_host(&uarp::frame(
            &Message::Relay {
                downstream: CASE,
                message: &query,
            }
            .encode((index + 1) as u16),
        ));
    }
    let model_query = message(3, 4, &2u32.to_be_bytes());
    harness.send_host(&uarp::frame(
        &Message::Relay {
            downstream: CASE,
            message: &model_query,
        }
        .encode(4),
    ));
    // The case can answer Sync after both information requests have gone out.
    assert!(harness.case_message(0, &[]).is_empty());
    let words = running.map(u32::to_be_bytes);
    let version = [
        &0u16.to_be_bytes()[..],
        &5u32.to_be_bytes(),
        &16u32.to_be_bytes(),
        words.as_flattened(),
    ]
    .concat();
    harness.case_message(4, &version)
}

#[tokio::test]
#[ignore = "run with tools/firmware/rose/run-offline.sh and the pinned Apple case ZIP"]
async fn daemon_session_over_loopback() {
    fn path(name: &str) -> PathBuf {
        std::env::var_os(name)
            .expect("missing offline test fixture")
            .into()
    }
    let dir = path("CALVADOS_RAP_TEST_DIR");
    let mut bridge = RapBridge::for_test(
        path("A3122_9B47_ZIP"),
        dir.join("lib/calvados/rap/loopback_worker.py"),
        path("CALVADOS_RAP_TEST_BUILDER"),
    );
    let (host, case) = UnixDatagram::pair().unwrap();
    let mut receive_buffer = [0; 2048];
    let mut exchange = |direction: &str, bytes: &[u8]| match direction {
        "rx" => {
            case.send(bytes).unwrap();
            let n = host.recv(&mut receive_buffer).unwrap();
            let packets = parse_datagram(&receive_buffer[..n]);
            assert_eq!(packets.len(), 1);
            assert!(bridge.receive(&packets[0], || Some(1)).is_empty());
        }
        "tx" => {
            assert_eq!(host.send(bytes).unwrap(), bytes.len());
            bridge.sent(bytes);
            let n = case.recv(&mut receive_buffer).unwrap();
            assert!(bytes == &receive_buffer[..n]);
        }
        _ => panic!("invalid test direction"),
    };
    exchange(
        "rx",
        &data_frame(device_status::PRIMARY_BUD_OPCODE, &[1, 0, 1, 1]),
    );
    exchange(
        "rx",
        &data_frame(device_status::PRIMARY_BUD_OPCODE, &[1, 0, 1, 0]),
    );
    for line in fs::read_to_string(dir.join("case.trace")).unwrap().lines() {
        let (direction, message) = line.split_once(' ').unwrap();
        exchange(direction, &uarp::frame(&hex::decode(message).unwrap()));
    }

    let order = fs::read_to_string(dir.join("order")).unwrap();
    assert!(
        matches!(
            (bridge.order(), order.as_str()),
            (Some(Order::Im4mFirst), "im4m-first")
                | (Some(Order::RoseDataFirst), "rose-first")
                | (None, "unknown")
        ),
        "order must follow an actual matching request and successful data write"
    );

    let outcome = fs::read_to_string(dir.join("expected")).unwrap();
    match outcome.trim() {
        "ticket" | "refused" => {
            let actual = timeout(Duration::from_secs(8), async {
                loop {
                    if let (Some(result), frames) = bridge.poll(|| Some(1)) {
                        assert!(frames.is_empty());
                        break result;
                    }
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("missing worker result");
            assert!(matches!(
                (actual, outcome.trim()),
                (Outcome::TssResponse, "ticket") | (Outcome::Refused, "refused")
            ));
            assert!(
                bridge.poll(|| Some(1)).0.is_none(),
                "worker result delivered twice"
            );
        }
        "revoked" => {
            // The test server signals only after receiving the complete POST.
            // Retire that specific link before the server may write its reply.
            timeout(Duration::from_secs(8), async {
                while !dir.join("post-received").exists() {
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the request did not reach the TLS fixture");
            bridge.end();
            fs::write(dir.join("link-closed"), []).unwrap();
            assert!(
                bridge.poll(|| Some(1)).0.is_none(),
                "stale ticket on closed link"
            );
        }
        "no-request" => {
            assert!(bridge.poll(|| Some(1)).0.is_none());
            bridge.end();
        }
        _ => panic!("unknown expected result"),
    }
}

#[tokio::test]
#[ignore = "run with tools/firmware/rose/run-offline.sh and the pinned Apple case ZIP"]
async fn daemon_case_update_over_loopback() {
    let dir = test_path("CALVADOS_RAP_TEST_DIR");
    let archive = test_path("A3122_9B47_ZIP");
    let package = firmware_fetch::a3122_9b47_archive(&archive).unwrap();
    let challenge = fs::read(dir.join("challenge.uarp")).unwrap();
    let tss_response = fs::read(dir.join("tss-response.bin")).unwrap();
    let expected_reply =
        firmware_fetch::build_rap_reply(challenge.as_slice(), tss_response.as_slice(), 7).unwrap();
    let offsets: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("stock-offsets.json")).unwrap()).unwrap();
    let offset = |tag: &str| u32::try_from(offsets[tag].as_u64().unwrap()).unwrap();
    let order = fs::read_to_string(dir.join("order")).unwrap();
    let rose_first = order == "rose-first";
    assert!(rose_first || order == "im4m-first");
    let expected_outcome = fs::read_to_string(dir.join("active-outcome")).unwrap();
    assert!(matches!(expected_outcome.as_str(), "ticket" | "refused"));

    let mut harness = VirtualCase::new(RapBridge::for_update_test(
        archive,
        dir.join("lib/calvados/rap/loopback_worker.py"),
        test_path("CALVADOS_RAP_TEST_BUILDER"),
    ));
    let offers = identify_case_by_running_version(&mut harness, [8, 1, 34, 0]);
    let [firmware_offer] = offers.as_slice() else {
        panic!("case sender did not offer 9B47")
    };
    harness.send_host(firmware_offer);
    let offered = inner(firmware_offer);
    assert_eq!(word16(&offered[..2]), 5);
    assert_eq!(word16(&offered[6 + 4..6 + 6]), 1);
    assert_eq!(word16(&offered[6 + 6..6 + 8]), 7);
    assert_eq!(&offered[6..], &package.offer(7).encode(1)[6..]);

    // The version answer triggered the stock offer while the model query was
    // still pending. A late status-zero, 21-byte inner reply must not revoke
    // that offer, even if its string is not `A3122`.
    let late_model = [
        &0u16.to_be_bytes()[..],
        &2u32.to_be_bytes(),
        &5u32.to_be_bytes(),
        b"OTHER",
    ]
    .concat();
    assert_eq!(late_model.len() + 6, 21);
    assert!(harness.case_message(4, &late_model).is_empty());
    assert!(harness.bridge.case.is_some());
    assert!(harness.case_message(13, &offered[6..]).is_empty());

    // Use real bytes and offsets from the pinned stock archive. The first
    // 206-byte ROSE request and its immediate successor were observed on A3122;
    // the 206-byte limit was a diagnostic stop, not an image boundary.
    for tag in ["BAPP", "NERF"] {
        let start = offset(tag);
        data_response(&mut harness, 7, start, 64, package.read(start, 64).unwrap());
    }
    let rose = offset("ROSE");
    let rose_end = offset("ROSE_END");
    assert_eq!(rose_end - rose, 896_868);
    let read_stock_rose = |harness: &mut VirtualCase| {
        let mut at = rose;
        while at < rose_end {
            let count = (rose_end - at).min(206) as u16;
            data_response(harness, 7, at, count, package.read(at, count).unwrap());
            at += u32::from(count);
        }
    };
    if rose_first {
        read_stock_rose(&mut harness);
    }

    // The accessory can offer its challenge either before or after the stock
    // ROSE body. The host must echo the descriptor and pull its full body.
    let challenge_descriptor = [
        &b"IM4M"[..],
        &2u16.to_be_bytes(),
        &9u16.to_be_bytes(),
        &[0u8; 16],
        &(challenge.len() as u32).to_be_bytes(),
        &1u16.to_be_bytes(),
    ]
    .concat();
    let mut frames: VecDeque<_> = harness.case_message(5, &challenge_descriptor).into();
    let mut echoed_challenge = false;
    let mut pulled_challenge = 0usize;
    while let Some(frame) = frames.pop_front() {
        harness.send_host(&frame);
        let sent = inner(&frame);
        match word16(&sent[..2]) {
            13 => {
                assert_eq!(&sent[6..], challenge_descriptor);
                echoed_challenge = true;
            }
            6 => {
                let fields = &sent[6..];
                assert_eq!(word16(&fields[..2]), 9);
                let at = word32(&fields[2..6]) as usize;
                let count = word16(&fields[6..8]) as usize;
                assert_eq!(at, pulled_challenge);
                let bytes = &challenge[at..at + count];
                let response = [
                    &0u16.to_be_bytes()[..],
                    &9u16.to_be_bytes(),
                    &(at as u32).to_be_bytes(),
                    &(count as u16).to_be_bytes(),
                    &(count as u16).to_be_bytes(),
                    bytes,
                ]
                .concat();
                frames.extend(harness.case_message(7, &response));
                pulled_challenge += count;
            }
            kind => panic!("unexpected host IM4M request type {kind}"),
        }
    }
    assert!(echoed_challenge);
    assert_eq!(pulled_challenge, challenge.len());
    if !rose_first {
        read_stock_rose(&mut harness);
    }
    assert_eq!(
        harness.bridge.order(),
        Some(if rose_first {
            Order::RoseDataFirst
        } else {
            Order::Im4mFirst
        })
    );

    // Keep the production relay active while the local TSS fixture holds its
    // reply. Force the timer due instead of sleeping five seconds in a test.
    harness.bridge.transfer.as_mut().unwrap().last_keepalive = Instant::now() - SIGN_KEEPALIVE;
    let (outcome, keepalives) = harness.poll();
    assert!(outcome.is_none());
    let [keepalive] = keepalives.as_slice() else {
        panic!("missing signing keepalive")
    };
    harness.send_host(keepalive);
    let query = inner(keepalive);
    assert_eq!(word16(&query[..2]), 3);
    assert_eq!(&query[6..], &5u32.to_be_bytes());
    fs::write(dir.join("keepalive-seen"), []).unwrap();

    let (status, ticket_offer) = timeout(Duration::from_secs(8), async {
        loop {
            let (outcome, frames) = harness.poll();
            if let Some(outcome) = outcome {
                break (outcome, frames);
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("TSS reply did not reach case sender");
    if expected_outcome == "refused" {
        assert_eq!(status, Outcome::Refused);
        let [rescind] = ticket_offer.as_slice() else {
            panic!("missing refusal rescind")
        };
        let message = inner(rescind);
        assert_eq!(word16(&message[..2]), 0x0c);
        assert_eq!(&message[6..], &7u16.to_be_bytes());
        harness.send_host(rescind);
        assert_eq!(
            harness.bridge.take_terminal(),
            Some(Completion::Transfer(Phase::Interrupted))
        );
        return;
    }
    assert_eq!(status, Outcome::TicketOffered);
    let [ticket_offer] = ticket_offer.as_slice() else {
        panic!("missing host IM4M offer")
    };
    harness.send_host(ticket_offer);
    let ticket = inner(ticket_offer);
    assert_eq!(word16(&ticket[..2]), 5);
    let descriptor = &ticket[6..];
    assert_eq!(&descriptor[..4], b"IM4M");
    assert_eq!(word16(&descriptor[4..6]), 2);
    let reply_asset = word16(&descriptor[6..8]);
    assert_ne!(reply_asset, 7);
    assert_eq!(word32(&descriptor[24..28]) as usize, expected_reply.len());
    assert!(harness.case_message(13, descriptor).is_empty());

    let mut received = Vec::new();
    while received.len() < expected_reply.len() {
        let at = received.len();
        let count = (expected_reply.len() - at).min(206) as u16;
        let request = [
            &reply_asset.to_be_bytes()[..],
            &(at as u32).to_be_bytes(),
            &count.to_be_bytes(),
        ]
        .concat();
        let frames = harness.case_message(6, &request);
        let [frame] = frames.as_slice() else {
            panic!("missing ticket range response")
        };
        harness.send_host(frame);
        let response = inner(frame);
        assert_eq!(word16(&response[..2]), 7);
        assert_eq!(word16(&response[6..8]), 0);
        assert_eq!(word16(&response[8..10]), reply_asset);
        assert_eq!(word32(&response[10..14]) as usize, at);
        assert_eq!(word16(&response[14..16]), count);
        assert_eq!(word16(&response[16..18]), count);
        received.extend_from_slice(&response[18..]);
    }
    assert_eq!(received, expected_reply);
    let staged = [&reply_asset.to_be_bytes()[..], &1u16.to_be_bytes()].concat();
    let frames = harness.case_message(9, &staged);
    let [ack] = frames.as_slice() else {
        panic!("missing ticket processing ACK")
    };
    harness.send_host(ack);
    assert_eq!(word16(&inner(ack)[..2]), 15);
    assert!(harness.bridge.case.as_ref().unwrap().rose_unlocked());
    // A repeat read still returns the exact stock bytes after the ticket.
    data_response(
        &mut harness,
        7,
        rose + 206,
        64,
        package.read(rose + 206, 64).unwrap(),
    );

    // The case's parent completion must be echoed on the same connection
    // before the daemon can release the separate earbud hold.
    let parent_staged = [&7u16.to_be_bytes()[..], &1u16.to_be_bytes()].concat();
    let frames = harness.case_message(9, &parent_staged);
    let [ack, apply] = frames.as_slice() else {
        panic!("missing parent ACK followed by Apply")
    };
    let reply = inner(ack);
    assert_eq!(word16(&reply[..2]), 0x0f);
    assert_eq!(&reply[6..], parent_staged);
    harness.send_host(ack);
    assert_eq!(word16(&inner(apply)[..2]), 0x0a);
    assert_eq!(word16(&inner(apply)[2..4]), 0);
    assert_eq!(word16(&inner(apply)[4..6]), word16(&reply[4..6]) + 1);
    harness.send_host(apply);
    assert!(harness.bridge.take_terminal().is_none());
    let apply_response = harness.case_message(0x0b, &[0, 0, 0, 0]);
    assert!(apply_response.is_empty());
    assert_eq!(
        harness.bridge.take_terminal(),
        Some(Completion::Apply(
            protocol::uarp::case_apply::ApplyResponse {
                status: 0,
                flags: 0,
            }
        ))
    );
    assert!(harness.case_message(0x0b, &[0, 0, 0, 0]).is_empty());
}

#[tokio::test]
#[ignore = "run with tools/firmware/rose/run-offline.sh and the pinned Apple case ZIP"]
async fn daemon_case_abort_over_loopback() {
    let dir = test_path("CALVADOS_RAP_TEST_DIR");
    let mut harness = VirtualCase::new(RapBridge::for_update_test(
        test_path("A3122_9B47_ZIP"),
        dir.join("lib/calvados/rap/loopback_worker.py"),
        test_path("CALVADOS_RAP_TEST_BUILDER"),
    ));
    let offers = identify_case(&mut harness);
    let [offer] = offers.as_slice() else {
        panic!("missing stock case offer")
    };
    harness.send_host(offer);
    let offered = inner(offer);
    let descriptor = &offered[6..];
    assert!(harness.case_message(13, descriptor).is_empty());

    // The daemon must send the case parent Rescind on this link before the
    // caller cancels its separate earbud hold. The virtual link preserves the
    // ordering of actual AACP frames and then rejects any later case pull.
    let frames = harness.abort();
    let [rescind] = frames.as_slice() else {
        panic!("missing case rescind")
    };
    harness.send_host(rescind);
    let message = inner(rescind);
    assert_eq!(word16(&message[..2]), 0x0c);
    assert_eq!(&message[6..], &7u16.to_be_bytes());
    assert!(!harness.bridge.active());
    assert!(harness.bridge.case.is_none());
    assert!(
        harness
            .case_message(
                6,
                &[
                    &7u16.to_be_bytes()[..],
                    &0u32.to_be_bytes(),
                    &64u16.to_be_bytes()
                ]
                .concat()
            )
            .is_empty()
    );
}

#[test]
#[ignore = "run with tools/firmware/rose/run-offline.sh and the pinned Apple case ZIP"]
fn case_offer_requires_an_older_running_version_on_this_relay() {
    let archive = test_path("A3122_9B47_ZIP");
    let make = || {
        VirtualCase::new(RapBridge::for_update_test(
            archive.clone(),
            PathBuf::new(),
            PathBuf::new(),
        ))
    };

    let mut current = make();
    assert!(identify_case_by_running_version(&mut current, [9, 1, 47, 0]).is_empty());
    assert_eq!(
        current.bridge.take_terminal(),
        Some(Completion::NoUpgrade("9.1.47".parse().unwrap()))
    );
    assert!(current.bridge.case.is_none());

    let mut newer = make();
    assert!(identify_case_by_running_version(&mut newer, [9, 1, 48, 0]).is_empty());
    assert_eq!(
        newer.bridge.take_terminal(),
        Some(Completion::NoUpgrade("9.1.48".parse().unwrap()))
    );

    let mut older = make();
    assert_eq!(
        identify_case_by_running_version(&mut older, [8, 1, 34, 0]).len(),
        1
    );
    assert!(
        older
            .bridge
            .config
            .attempted
            .load(std::sync::atomic::Ordering::Acquire)
    );
    let mut reconnect =
        VirtualCase::new(RapBridge::new(std::sync::Arc::clone(&older.bridge.config)));
    reconnect.bridge.hold_started = true;
    reconnect.bridge.hold_acknowledged = true;
    assert!(identify_case_by_running_version(&mut reconnect, [8, 1, 34, 0]).is_empty());
}

#[test]
#[ignore = "run with tools/firmware/rose/run-offline.sh and the pinned Apple case ZIP"]
fn losing_the_case_endpoint_while_apply_is_pending_is_not_success() {
    let mut harness = VirtualCase::new(RapBridge::for_update_test(
        test_path("A3122_9B47_ZIP"),
        PathBuf::new(),
        PathBuf::new(),
    ));
    let primary = data_frame(device_status::PRIMARY_BUD_OPCODE, &[1, 0, 1, 1]);
    assert!(harness.receive_case(&primary).is_empty());
    let package = std::sync::Arc::clone(&harness.bridge.config.package);
    let (case, _) =
        protocol::uarp::case_transfer::CaseTransfer::offer_rap_owned(package, 7, 242, 5, 6)
            .unwrap();
    harness.bridge.case = Some(case);
    harness.bridge.apply.request(6, 7).unwrap();
    let removed = message(0x19, 8, &CASE.to_be_bytes());
    assert!(harness.receive_case(&uarp::frame(&removed)).is_empty());
    assert_eq!(
        harness.bridge.take_terminal(),
        Some(Completion::ApplyUnconfirmed)
    );
}

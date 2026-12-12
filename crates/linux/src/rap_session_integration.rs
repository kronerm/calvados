//! The Python fixture supplies only stock bytes, synthetic identity fields and
//! a worker fixed to loopback TLS. This test never opens a Bluetooth adapter.
use std::collections::VecDeque;
use std::fs;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use protocol::aacp::{Bud, Packet, PrimaryBud, device_status, frame::data_frame};
use protocol::engine::{Effect, Engine};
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

    fn handle_packets(
        &mut self,
        engine: &mut Engine,
        packets: Vec<Packet>,
        at: Instant,
    ) -> Vec<Effect> {
        crate::handle_packets(
            engine,
            Some(&mut self.bridge),
            &mut Default::default(),
            packets,
            at,
        )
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

    fn write_uarp(&mut self, engine: &mut Engine, effects: &[Effect]) {
        for effect in effects {
            if let Effect::Send(frame) = effect
                && let Some(message) = crate::rose_trace::sent_uarp(frame)
            {
                self.send_host(frame);
                engine.case_message_sent(message);
            }
        }
    }

    fn settle_without_offer(&mut self, engine: &mut Engine, now: Instant) {
        let effects = engine.tick(now);
        assert!(bud_offer(&effects).is_none());
        self.write_uarp(engine, &effects);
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
    let frame = stock_reply(harness, asset, offset, length, expected);
    harness.send_host(&frame);
}

fn stock_reply(
    harness: &mut VirtualCase,
    asset: u16,
    offset: u32,
    length: u16,
    expected: &[u8],
) -> Vec<u8> {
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
    let returned = inner(frame);
    assert_eq!(word16(&returned[..2]), 7);
    let fields = &returned[6..];
    assert_eq!(word16(&fields[..2]), 0);
    assert_eq!(word16(&fields[2..4]), asset);
    assert_eq!(word32(&fields[4..8]), offset);
    assert_eq!(word16(&fields[8..10]), length);
    assert_eq!(word16(&fields[10..12]) as usize, expected.len());
    assert_eq!(&fields[12..], expected);
    frames.into_iter().next().unwrap()
}

fn query_case(harness: &mut VirtualCase) {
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
}

fn model_reply(harness: &mut VirtualCase, status: u16, name: &[u8]) -> Vec<Vec<u8>> {
    let fields = [
        &status.to_be_bytes()[..],
        &2u32.to_be_bytes(),
        &(name.len() as u32).to_be_bytes(),
        name,
    ]
    .concat();
    harness.case_message(4, &fields)
}

fn running_fields(running: [u32; 4]) -> Vec<u8> {
    let words = running.map(u32::to_be_bytes);
    [
        &0u16.to_be_bytes()[..],
        &5u32.to_be_bytes(),
        &16u32.to_be_bytes(),
        words.as_flattened(),
    ]
    .concat()
}

fn running_reply(harness: &mut VirtualCase, running: [u32; 4]) -> Vec<Vec<u8>> {
    harness.case_message(4, &running_fields(running))
}
fn identify_case(harness: &mut VirtualCase) -> Vec<Vec<u8>> {
    query_case(harness);
    assert!(model_reply(harness, 0, b"A3122").is_empty());
    running_reply(harness, [8, 1, 34, 0])
}

fn identify_case_by_running_version(harness: &mut VirtualCase, running: [u32; 4]) -> Vec<Vec<u8>> {
    query_case(harness);
    assert!(running_reply(harness, running).is_empty());
    model_reply(harness, 1, b"")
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
        "order must follow a successful, byte-verified stock write"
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
    assert!(matches!(
        expected_outcome.as_str(),
        "ticket" | "ticket-rejected" | "refused"
    ));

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
        // A request which ends exactly at ROSE contains no ROSE bytes. The
        // next read crosses that boundary with a single stock ROSE byte.
        let start = rose - 1;
        data_response(harness, 7, start, 1, package.read(start, 1).unwrap());
        assert!(!harness.bridge.transfer.as_ref().unwrap().rose_sent);
        let crossing = stock_reply(harness, 7, start, 2, package.read(start, 2).unwrap());
        // Both replies queue before the transport performs either write.
        let repeat = stock_reply(harness, 7, start, 1, package.read(start, 1).unwrap());
        assert!(!harness.bridge.transfer.as_ref().unwrap().rose_sent);
        harness.send_host(&crossing);
        assert!(harness.bridge.transfer.as_ref().unwrap().rose_sent);
        harness.send_host(&repeat);
        let mut at = rose + 1;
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
    if expected_outcome == "ticket-rejected" {
        // The signer succeeded, but the case denied the dynamic asset.
        let rejected = [&reply_asset.to_be_bytes()[..], &0x0202u16.to_be_bytes()].concat();
        let frames = harness.case_message(9, &rejected);
        let [ack, rescind] = frames.as_slice() else {
            panic!("expected ticket ACK then parent rescind")
        };
        assert_eq!(word16(&inner(ack)[..2]), 0x0f);
        assert_eq!(&inner(ack)[6..], rejected);
        assert_eq!(word16(&inner(rescind)[..2]), 0x0c);
        assert_eq!(&inner(rescind)[6..], &7u16.to_be_bytes());
        harness.send_host(ack);
        harness.send_host(rescind);
        assert_eq!(
            harness.bridge.take_terminal(),
            Some(Completion::TicketRejected(0x0202))
        );
        assert!(
            harness
                .case_message(6, &[0, 7, 0, 0, 0, 0, 0, 64])
                .is_empty()
        );
        assert!(harness.abort().is_empty());
        return;
    }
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
    assert!(harness.case_message(0x0b, &[0, 0, 0, 1]).is_empty());
    assert!(
        harness.bridge.take_terminal().is_none(),
        "only the ACK was sent"
    );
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
    let make = || {
        VirtualCase::new(RapBridge::for_update_test(
            test_path("A3122_9B47_ZIP"),
            dir.join("lib/calvados/rap/loopback_worker.py"),
            test_path("CALVADOS_RAP_TEST_BUILDER"),
        ))
    };
    let mut harness = make();
    let offers = identify_case(&mut harness);
    let [offer] = offers.as_slice() else {
        panic!("missing stock case offer")
    };
    harness.send_host(offer);
    let offered = inner(offer);
    let descriptor = &offered[6..];
    assert!(harness.case_message(13, descriptor).is_empty());

    // Duplicate echoes, unserved requests and keepalive replies cannot
    // prolong a stalled transfer. A successful new range can.
    let near = Instant::now() + Duration::from_secs(3);
    harness.bridge.transfer.as_mut().unwrap().deadline = near;
    assert!(harness.case_message(13, descriptor).is_empty());
    for _ in 0..3 {
        assert!(running_reply(&mut harness, [8, 1, 34, 0]).is_empty());
    }
    let request = [
        &7u16.to_be_bytes()[..],
        &0u32.to_be_bytes(),
        &4u16.to_be_bytes(),
    ]
    .concat();
    let replies = harness.case_message(6, &request);
    assert_eq!(harness.bridge.transfer.as_ref().unwrap().deadline, near);
    harness.send_host(&replies[0]);
    let extended = harness.bridge.transfer.as_ref().unwrap().deadline;
    assert!(extended > near);
    let replies = harness.case_message(6, &request);
    harness.send_host(&replies[0]);
    assert_eq!(harness.bridge.transfer.as_ref().unwrap().deadline, extended);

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
    // A status reply arriving at the deadline cannot revive the transfer.
    let mut expired = make();
    let offers = identify_case(&mut expired);
    expired.send_host(&offers[0]);
    expired.bridge.transfer.as_mut().unwrap().deadline = Instant::now();
    assert!(running_reply(&mut expired, [8, 1, 34, 0]).is_empty());
    let (outcome, frames) = expired.poll();
    assert_eq!(outcome, Some(Outcome::Refused));
    assert_eq!(word16(&inner(&frames[0])[..2]), 0x0c);
    assert!(!expired.bridge.active());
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

    for version_first in [false, true] {
        for (status, name, eligible) in [
            (0, b"A3122\0".as_slice(), true),
            (0, b"AirPods Pro", true),
            (0, b"AirPods Charging Case", true),
            (1, b"", true),
            (0, b"OTHER", false),
            (0, b"A2968", false),
            (0, b"A3122\0garbage", false),
        ] {
            let mut harness = make();
            query_case(&mut harness);
            let frames = if version_first {
                assert!(running_reply(&mut harness, [8, 1, 34, 0]).is_empty());
                model_reply(&mut harness, status, name)
            } else {
                assert!(model_reply(&mut harness, status, name).is_empty());
                running_reply(&mut harness, [8, 1, 34, 0])
            };
            assert_eq!(
                frames.len(),
                usize::from(eligible),
                "model {name:?}, version_first={version_first}"
            );
            assert!(harness.poll().1.is_empty());
            if !eligible {
                assert_eq!(
                    harness.bridge.take_terminal(),
                    Some(Completion::WrongCaseModel),
                    "the daemon must release the earbud hold"
                );
                assert!(
                    harness
                        .bridge
                        .config
                        .attempted
                        .load(std::sync::atomic::Ordering::Acquire)
                );
            }
        }
    }
    let mut silent = make();
    query_case(&mut silent);
    assert!(running_reply(&mut silent, [8, 1, 34, 0]).is_empty());
    assert!(silent.bridge.active());
    assert!(silent.poll().1.is_empty());
    // Advance the query deadline without sending another accessory packet.
    silent.bridge.model = super::CaseModel::Pending(Instant::now());
    assert_eq!(silent.poll().1.len(), 1);
    // A conflicting late reply still stops any further firmware data.
    assert!(model_reply(&mut silent, 0, b"A2968").is_empty());
    let (outcome, frames) = silent.poll();
    assert_eq!(outcome, Some(Outcome::Refused));
    assert_eq!(word16(&inner(&frames[0])[..2]), 0x0c);
    assert!(!silent.bridge.active());

    let mut clarified = make();
    query_case(&mut clarified);
    assert!(model_reply(&mut clarified, 0, b"AirPods Pro").is_empty());
    assert!(model_reply(&mut clarified, 0, b"A2968").is_empty());
    assert!(running_reply(&mut clarified, [8, 1, 34, 0]).is_empty());
    assert!(!clarified.bridge.active());
    assert_eq!(
        clarified.bridge.take_terminal(),
        Some(Completion::WrongCaseModel)
    );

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
fn case_denial_is_terminal_with_uarp_5_or_6_in_either_identity_order() {
    let path = test_path("A3122_9B47_ZIP");
    for protocol_version in [5, 6] {
        for version_first in [true, false] {
            for current in [true, false] {
                let mut h = VirtualCase::new(RapBridge::for_update_test(
                    path.clone(),
                    PathBuf::new(),
                    PathBuf::new(),
                ));
                query_case(&mut h);
                assert!(h.case_message(2, &[0, 0, 0, protocol_version]).is_empty());
                let version = if current {
                    [9, 1, 47, 0]
                } else {
                    [8, 1, 34, 0]
                };
                let replies = if version_first {
                    assert!(running_reply(&mut h, version).is_empty());
                    model_reply(&mut h, 0, b"AirPods Charging Case")
                } else {
                    assert!(model_reply(&mut h, 0, b"AirPods Charging Case").is_empty());
                    running_reply(&mut h, version)
                };
                if current {
                    assert!(replies.is_empty());
                    assert_eq!(
                        h.bridge.take_terminal(),
                        Some(Completion::NoUpgrade("9.1.47".parse().unwrap()))
                    );
                    continue;
                }
                assert_eq!(replies.len(), 1);
                h.send_host(&replies[0]);
                let offer = inner(&replies[0]);
                assert!(h.case_message(13, &offer[6..]).is_empty());
                let denied = h.case_message(9, &[0, 7, 2, 2]);
                assert_eq!(denied.len(), 1);
                let ack = inner(&denied[0]);
                assert_eq!(word16(&ack[..2]), 15);
                assert_eq!(&ack[6..], &[0, 7, 2, 2]);
                h.send_host(&denied[0]);
                assert_eq!(
                    h.bridge.take_terminal(),
                    Some(Completion::Transfer(Phase::Rejected(0x0202)))
                );
                assert!(h.case_message(6, &[0, 7, 0, 0, 0, 0, 0, 44]).is_empty());
                assert!(h.poll().1.is_empty());
            }
        }
    }
}

// A queued frame can still be discarded. Once Apply reaches the transport,
// a lost response leaves the installation outcome unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Checkpoint {
    Discovery,
    Model,
    OfferQueued,
    OfferSent,
    OfferEchoed,
    DataQueued,
    DataSent,
    TicketProcessed,
    Staged,
    StageAckSent,
    ApplySent,
}

fn advance_to(h: &mut VirtualCase, point: Checkpoint) -> Option<Completion> {
    use Checkpoint::*;
    let interrupted = Some(Completion::Transfer(Phase::Interrupted));
    match point {
        TicketProcessed | Staged | StageAckSent | ApplySent => {
            ready_to_stage(h);
            if point == TicketProcessed {
                return interrupted;
            }
            let frames = h.case_message(9, &[0, 7, 0, 1]);
            let [ack, apply] = frames.as_slice() else {
                panic!("expected staging acknowledgement and Apply")
            };
            if point != Staged {
                h.send_host(ack);
            }
            if point == ApplySent {
                h.send_host(apply);
                return Some(Completion::ApplyUnconfirmed);
            }
            Some(Completion::Transfer(Phase::Staged))
        }
        Discovery | Model | OfferQueued | OfferSent | OfferEchoed | DataQueued | DataSent => {
            query_case(h);
            if point == Discovery {
                return None;
            }
            assert!(model_reply(h, 0, b"AirPods Charging Case").is_empty());
            if point == Model {
                return None;
            }
            let frames = running_reply(h, [8, 1, 34, 0]);
            let [offer] = frames.as_slice() else {
                panic!("expected one case offer")
            };
            if point != OfferQueued {
                h.send_host(offer);
            }
            if matches!(point, OfferEchoed | DataQueued | DataSent) {
                assert!(h.case_message(13, &inner(offer)[6..]).is_empty());
            }
            if matches!(point, DataQueued | DataSent) {
                let package = std::sync::Arc::clone(&h.bridge.config.package);
                let reply = stock_reply(h, 7, 0, 44, package.read(0, 44).unwrap());
                if point == DataSent {
                    h.send_host(&reply);
                }
            }
            interrupted
        }
    }
}

#[test]
#[ignore = "run with tools/firmware/rose/run-offline.sh and the pinned Apple case ZIP"]
fn losing_the_route_discards_pending_frames_and_preserves_the_last_confirmed_state() {
    use Checkpoint::*;
    #[derive(Debug)]
    enum Loss {
        Disconnect,
        Removal,
        Sync,
        PrimaryChange,
    }
    let archive = test_path("A3122_9B47_ZIP");
    for point in [
        Discovery,
        Model,
        OfferQueued,
        OfferSent,
        OfferEchoed,
        DataQueued,
        DataSent,
        TicketProcessed,
        Staged,
        StageAckSent,
        ApplySent,
    ] {
        for loss in [
            Loss::Disconnect,
            Loss::Removal,
            Loss::Sync,
            Loss::PrimaryChange,
        ] {
            let mut h = VirtualCase::new(RapBridge::for_update_test(
                archive.clone(),
                PathBuf::new(),
                PathBuf::new(),
            ));
            let expected = advance_to(&mut h, point);
            match loss {
                Loss::Disconnect => h.bridge.end(),
                Loss::Removal => {
                    let removed = message(0x19, 40, &CASE.to_be_bytes());
                    assert!(h.receive_case(&uarp::frame(&removed)).is_empty());
                }
                Loss::Sync => assert!(h.case_message(0, &[]).is_empty()),
                Loss::PrimaryChange => {
                    let changed = data_frame(device_status::PRIMARY_BUD_OPCODE, &[2, 0, 1, 1]);
                    assert!(h.receive_case(&changed).is_empty());
                }
            }
            assert!(
                h.bridge.case.is_none() && h.bridge.transfer.is_none(),
                "{point:?} {loss:?}"
            );
            // Late data, staging and Apply messages belong to the old route.
            assert!(h.case_message(6, &[0, 7, 0, 0, 0, 0, 0, 44]).is_empty());
            assert!(h.case_message(9, &[0, 7, 0, 1]).is_empty());
            assert!(h.case_message(11, &[0, 0, 0, 0]).is_empty());
            assert!(h.poll().1.is_empty());
            assert_eq!(h.bridge.take_terminal(), expected, "{point:?} {loss:?}");
        }
    }
}

fn controller_config() -> std::sync::Arc<super::Config> {
    std::sync::Arc::new(
        super::Config::new_case_update(
            bluer::Address([2; 6]),
            &test_path("A3122_9B47_ZIP"),
            &test_path("A3064_9B47_ZIP"),
        )
        .unwrap(),
    )
}

fn bud_information(model: Option<&str>) -> Packet {
    bud_information_on(model, "91.123.4")
}

fn bud_information_on(model: Option<&str>, revision: &str) -> Packet {
    Packet::DeviceInformation(protocol::aacp::device_information::DeviceInformation {
        name: None,
        model: model.map(str::to_owned),
        firmware: Some(revision.into()),
    })
}

fn primary_bud(bud: Bud) -> Packet {
    Packet::PrimaryBud(PrimaryBud {
        bud,
        active: false,
        peer: true,
    })
}

fn bud_offer(effects: &[Effect]) -> Option<&[u8]> {
    effects.iter().find_map(|effect| {
        let Effect::Send(frame) = effect else {
            return None;
        };
        let message = crate::rose_trace::sent_uarp(frame)?;
        message.starts_with(&5u16.to_be_bytes()).then_some(message)
    })
}

/// Replay the open case's startup burst, with a new bridge for this connection.
fn attach_controller(
    config: &std::sync::Arc<super::Config>,
    engine: &mut Engine,
    at: Instant,
    model: Option<&str>,
) -> VirtualCase {
    use protocol::aacp::{
        BatteryComponent, BatteryInfo, ChargingStatus, EarDetection, EarStatus, HandshakeStatus,
    };
    let mut harness = VirtualCase::new(RapBridge::new(std::sync::Arc::clone(config)));
    engine.connected(protocol::MacAddress::new(config.peer.0), at);
    engine.set_case_model_query(true);
    let mut packets = vec![
        Packet::HandshakeAck(HandshakeStatus::Accepted),
        Packet::ConnectedDevices(vec![engine.local_mac().unwrap()]),
        Packet::EarDetection(EarDetection {
            primary: EarStatus::InCase,
            secondary: EarStatus::InCase,
        }),
        Packet::Battery(
            [
                BatteryComponent::Left,
                BatteryComponent::Right,
                BatteryComponent::Case,
            ]
            .into_iter()
            .map(|component| BatteryInfo {
                component,
                level: 40,
                status: Some(ChargingStatus::Charging),
            })
            .collect(),
        ),
    ];
    if model.is_some() {
        packets.push(bud_information(model));
    }
    packets.push(primary_bud(Bud::Left));
    harness.handle_packets(engine, packets, at);
    harness
}

fn controller_engine() -> Engine {
    Engine::new(Some(protocol::MacAddress::new([3; 6])), Default::default())
}

fn gatt_identity(harness: &mut VirtualCase, model: &str, firmware: &str) {
    harness
        .bridge
        .accept_gatt_identity(Ok(crate::gatt_identity::Identity {
            model: model.to_owned(),
            firmware: firmware.to_owned(),
        }));
}

fn primary_8b41() -> Packet {
    Packet::Uarp(message(4, 17, &running_fields([8, 1, 41, 0])))
}

#[derive(Clone, Copy)]
enum Report {
    Dis,
    PrimaryTag5,
}

impl Report {
    fn deliver(self, harness: &mut VirtualCase, engine: &mut Engine, now: Instant) -> Vec<Effect> {
        match self {
            Self::Dis => {
                gatt_identity(harness, "A3065", "81.123.4");
                harness.bridge.maybe_start_hold(engine, now)
            }
            Self::PrimaryTag5 => harness.handle_packets(engine, vec![primary_8b41()], now),
        }
    }
}

const REPORT_ORDERS: [(Report, Report); 2] = [
    (Report::Dis, Report::PrimaryTag5),
    (Report::PrimaryTag5, Report::Dis),
];

#[test]
#[ignore = "requires both pinned stock archives"]
fn case_controller_uses_live_gatt_and_primary_version_without_device_information() {
    for (first, second) in REPORT_ORDERS {
        let config = controller_config();
        let mut engine = controller_engine();
        let at = Instant::now();
        let mut harness = attach_controller(&config, &mut engine, at, None);
        let settled = at + Duration::from_secs(30);
        let query = engine.tick(settled);
        assert!(query.iter().any(|effect| matches!(effect, Effect::Send(frame)
            if crate::rose_trace::sent_uarp(frame).is_some_and(|message|
                message.starts_with(&3u16.to_be_bytes()) && message[6..] == 5u32.to_be_bytes()
            )
        )));
        assert!(bud_offer(&query).is_none());
        harness.write_uarp(&mut engine, &query);
        let first = first.deliver(&mut harness, &mut engine, settled);
        assert!(bud_offer(&first).is_none());
        harness.write_uarp(&mut engine, &first);
        let effects = second.deliver(&mut harness, &mut engine, settled);
        assert!(engine.state().firmware.model.is_none());
        assert!(engine.state().firmware.reported.is_none());
        let offer = bud_offer(&effects).expect("same-role DIS and primary tag 5 allow the hold");
        let buds = config.buds.as_ref().unwrap();
        assert_eq!(&offer[6..], &buds.clone().bumped().offer(1).encode(1)[6..]);
        let ftab = buds.ftab();
        let cap = ftab.start + (ftab.end - ftab.start) / 100 * 10;
        let request = [
            &1u16.to_be_bytes()[..],
            &(cap - 4).to_be_bytes(),
            &8u16.to_be_bytes(),
        ]
        .concat();
        let replies = harness.handle_packets(
            &mut engine,
            vec![
                Packet::Uarp(message(13, 30, &offer[6..])),
                Packet::Uarp(message(6, 31, &request)),
            ],
            settled,
        );
        let served = replies
            .iter()
            .find_map(|effect| match effect {
                Effect::Send(frame) => crate::rose_trace::sent_uarp(frame)
                    .filter(|m| m.starts_with(&7u16.to_be_bytes())),
                _ => None,
            })
            .expect("primary received the remaining four bytes up to the cap");
        assert_eq!(
            &served[18..],
            &buds.bytes()[(cap - 4) as usize..cap as usize]
        );
        assert!(harness.bridge.hold_acknowledged);

        let discovery = harness.handle_packets(
            &mut engine,
            vec![Packet::Uarp(message(0x17, 32, &CASE.to_be_bytes()))],
            settled,
        );
        harness.write_uarp(&mut engine, &discovery);
        assert!(model_reply(&mut harness, 0, b"A3122").is_empty());
        let offers = running_reply(&mut harness, [8, 0, 357, 0]);
        let [case_offer] = offers.as_slice() else {
            panic!("expected one offer on the case relay")
        };
        let case_offer = inner(case_offer);
        assert_eq!(word16(&case_offer[..2]), 5);
        assert_eq!(&case_offer[6..], &config.package.offer(7).encode(1)[6..]);
    }
}

#[test]
#[ignore = "requires both pinned stock archives"]
fn case_controller_refuses_conflicting_or_downstream_identity() {
    let config = controller_config();
    for (model, revision, packet) in [
        ("A3048", "81.123.4", primary_8b41()),
        ("A3065", "91.123.4", primary_8b41()),
        (
            "A3065",
            "81.123.4",
            Packet::Uarp(
                Message::Relay {
                    downstream: CASE,
                    message: &message(4, 17, &running_fields([8, 1, 41, 0])),
                }
                .encode(17),
            ),
        ),
    ] {
        let at = Instant::now();
        let mut engine = controller_engine();
        let mut harness = attach_controller(&config, &mut engine, at, None);
        let settled = at + Duration::from_secs(30);
        harness.settle_without_offer(&mut engine, settled);
        gatt_identity(&mut harness, model, revision);
        let effects = harness.handle_packets(&mut engine, vec![packet], settled);
        assert!(bud_offer(&effects).is_none());
        assert!(!harness.bridge.hold_started);
    }
}

#[test]
#[ignore = "requires both pinned stock archives"]
fn case_controller_requires_a_written_query_and_a_well_formed_tag_5() {
    let config = controller_config();
    let mut engine = controller_engine();
    let at = Instant::now();
    let mut harness = attach_controller(&config, &mut engine, at, None);
    gatt_identity(&mut harness, "A3065", "81.123.4");
    let settled = at + Duration::from_secs(30);
    let queued = harness.handle_packets(
        &mut engine,
        vec![primary_bud(Bud::Left), primary_8b41()],
        settled,
    );
    assert!(bud_offer(&queued).is_none());
    assert!(engine.relay_primary_version().is_none());
    harness.write_uarp(&mut engine, &queued);
    let complete = running_fields([8, 1, 41, 0]);
    let mut short = complete.clone();
    short[6..10].copy_from_slice(&12u32.to_be_bytes());
    let trailing = [&complete[..], &[0]].concat();
    let mut outside_payload = message(4, 17, &complete);
    outside_payload.push(0);
    for malformed in [
        message(4, 17, &short),
        message(4, 17, &trailing),
        outside_payload,
    ] {
        let effects = harness.handle_packets(&mut engine, vec![Packet::Uarp(malformed)], settled);
        assert!(bud_offer(&effects).is_none());
        assert!(engine.relay_primary_version().is_none());
    }
    let effects = harness.handle_packets(&mut engine, vec![primary_8b41()], settled);
    assert!(bud_offer(&effects).is_some());
}

#[test]
#[ignore = "requires both pinned stock archives"]
fn case_controller_checks_native_revision_even_without_a_native_model() {
    let config = controller_config();
    let mut engine = controller_engine();
    let at = Instant::now();
    let mut harness = attach_controller(&config, &mut engine, at, None);
    let settled = at + Duration::from_secs(30);
    harness.settle_without_offer(&mut engine, settled);
    harness.handle_packets(
        &mut engine,
        vec![bud_information_on(None, "81.123.5"), primary_8b41()],
        settled,
    );
    assert!(engine.relay_primary_version().is_some());
    let effects = Report::Dis.deliver(&mut harness, &mut engine, settled);
    assert!(bud_offer(&effects).is_none());
    assert!(!harness.bridge.hold_started);
}

#[test]
#[ignore = "requires both pinned stock archives"]
fn case_controller_invalidates_gatt_and_primary_version_on_route_change() {
    let config = controller_config();
    for reconnect in [true, false] {
        for (first, second) in REPORT_ORDERS {
            let mut engine = controller_engine();
            let at = Instant::now();
            let mut harness = attach_controller(&config, &mut engine, at, None);
            let first_settled = at + Duration::from_secs(30);
            harness.settle_without_offer(&mut engine, first_settled);
            let effects = first.deliver(&mut harness, &mut engine, first_settled);
            assert!(bud_offer(&effects).is_none());
            harness.write_uarp(&mut engine, &effects);
            let changed = first_settled + Duration::from_secs(5);
            if reconnect {
                engine.disconnected(first_settled);
                engine.cancel_update();
                harness = attach_controller(&config, &mut engine, changed, None);
            } else {
                harness.handle_packets(&mut engine, vec![primary_bud(Bud::Right)], changed);
            }
            if matches!(first, Report::PrimaryTag5) {
                // A buffered reply can precede the new role's first query.
                let buffered = harness.handle_packets(&mut engine, vec![primary_8b41()], changed);
                assert!(bud_offer(&buffered).is_none());
                assert!(engine.relay_primary_version().is_none());
            }
            let settled = changed + Duration::from_secs(30);
            harness.settle_without_offer(&mut engine, settled);
            let effects = second.deliver(&mut harness, &mut engine, settled);
            assert!(bud_offer(&effects).is_none());
            assert!(!harness.bridge.hold_started);
            harness.write_uarp(&mut engine, &effects);
            let effects = first.deliver(&mut harness, &mut engine, settled);
            assert!(bud_offer(&effects).is_some());
        }
    }
}

#[test]
#[ignore = "requires both pinned stock archives"]
fn case_controller_prefers_the_native_primary_report() {
    let config = controller_config();
    for (native, gatt, supported) in [("A3048", "A3065", false), ("A3064", "A3048", true)] {
        let at = Instant::now();
        let mut engine = controller_engine();
        let mut harness = attach_controller(&config, &mut engine, at, None);
        gatt_identity(&mut harness, gatt, "81.123.4");
        let settled = at + Duration::from_secs(30);
        harness.settle_without_offer(&mut engine, settled);
        let effects = harness.handle_packets(
            &mut engine,
            vec![bud_information_on(Some(native), "81.123.4"), primary_8b41()],
            settled,
        );
        assert_eq!(bud_offer(&effects).is_some(), supported);
        assert_eq!(engine.state().firmware.model.as_deref(), Some(native));
    }
}

#[test]
#[ignore = "requires both pinned stock archives"]
fn case_controller_retires_gatt_hold_and_queued_data_on_native_conflict() {
    let config = controller_config();
    let mut engine = controller_engine();
    let at = Instant::now();
    let mut harness = attach_controller(&config, &mut engine, at, None);
    let settled = at + Duration::from_secs(30);
    harness.settle_without_offer(&mut engine, settled);
    let effects = Report::Dis.deliver(&mut harness, &mut engine, settled);
    harness.write_uarp(&mut engine, &effects);
    let effects = Report::PrimaryTag5.deliver(&mut harness, &mut engine, settled);
    let offer = bud_offer(&effects).expect("A3065 hold offered");
    let replies = harness.handle_packets(
        &mut engine,
        vec![
            Packet::Uarp(message(13, 30, &offer[6..])),
            Packet::Uarp(message(6, 31, &[0, 1, 0, 0, 0, 0, 0, 4])),
            bud_information_on(Some("A3048"), "81.123.4"),
        ],
        settled,
    );
    let sent: Vec<_> = replies
        .iter()
        .filter_map(|effect| match effect {
            Effect::Send(frame) => crate::rose_trace::sent_uarp(frame).map(|m| word16(&m[..2])),
            _ => None,
        })
        .collect();
    assert!(
        !sent.contains(&7),
        "queued stock bytes survived a conflicting native report"
    );
    assert!(sent.contains(&0x0c), "the primary hold was not rescinded");
    assert!(config.attempted.load(std::sync::atomic::Ordering::Acquire));
    assert!(!harness.bridge.hold_acknowledged);
    assert!(
        bud_offer(&harness.handle_packets(
            &mut engine,
            vec![bud_information(Some("A3065"))],
            settled
        ))
        .is_none()
    );
}

#[test]
#[ignore = "requires both pinned stock archives"]
fn case_controller_drops_an_unfinished_read_when_the_primary_changes() {
    let config = controller_config();
    let mut engine = controller_engine();
    let at = Instant::now();
    let mut harness = attach_controller(&config, &mut engine, at, None);
    let (guard, mut dropped) = tokio::sync::oneshot::channel::<()>();
    harness.bridge.dis = super::DisLookup::Reading(Box::pin(async move {
        let _guard = guard;
        std::future::pending().await
    }));
    harness.handle_packets(&mut engine, vec![primary_bud(Bud::Right)], at);
    assert!(matches!(
        dropped.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    ));
}

#[test]
#[ignore = "requires both pinned stock archives"]
fn case_controller_waits_for_the_reconnected_primary_to_report_its_model() {
    let config = controller_config();
    for fresh_model in ["A3065", "A3048"] {
        let mut engine = controller_engine();
        let at = Instant::now();
        let first = attach_controller(&config, &mut engine, at, Some("A3065"));
        assert!(first.bridge.hold_started);
        engine.disconnected(at);
        engine.cancel_update();

        let back_at = at + Duration::from_secs(5);
        let mut back = attach_controller(&config, &mut engine, back_at, None);
        assert_eq!(engine.state().firmware.model.as_deref(), Some("A3065"));
        let settled = back_at + Duration::from_secs(30);
        assert!(bud_offer(&engine.tick(settled)).is_none());
        for model in [None, Some(fresh_model)] {
            let effects = back.handle_packets(&mut engine, vec![bud_information(model)], settled);
            assert_eq!(
                bud_offer(&effects).is_some(),
                model == Some("A3065"),
                "{model:?}"
            );
        }
    }
}

#[test]
#[ignore = "requires both pinned stock archives"]
fn case_controller_waits_for_the_new_primary_after_a_role_switch() {
    let config = controller_config();
    for offer_sent in [false, true] {
        let mut engine = controller_engine();
        let at = Instant::now();
        let mut harness = attach_controller(&config, &mut engine, at, Some("A3065"));
        assert!(harness.bridge.hold_started);
        let switch = if offer_sent {
            let settled = at + Duration::from_secs(30);
            assert!(bud_offer(&engine.tick(settled)).is_some());
            settled
        } else {
            at
        };
        let effects = harness.handle_packets(&mut engine, vec![primary_bud(Bud::Right)], switch);
        assert!(bud_offer(&effects).is_none());
        assert_eq!(engine.state().firmware.model.as_deref(), Some("A3065"));
        assert!(!harness.bridge.hold_started);

        let settled = switch + Duration::from_secs(30);
        assert!(bud_offer(&engine.tick(settled)).is_none());
        let effects =
            harness.handle_packets(&mut engine, vec![bud_information(Some("A3065"))], settled);
        assert!(bud_offer(&effects).is_some());
    }
}

#[test]
#[ignore = "requires both pinned stock archives"]
fn case_controller_cancel_disarms_live_and_disconnected_sessions() {
    for cancel_live in [true, false] {
        let config = controller_config();
        let mut engine = controller_engine();
        let at = Instant::now();
        let mut harness = attach_controller(&config, &mut engine, at, Some("A3064"));
        assert!(harness.bridge.hold_started);
        assert!(harness.bridge.case.is_none());
        if cancel_live {
            crate::cancel_update(&mut engine, Some(&config), Some(&mut harness.bridge), at);
        }
        engine.disconnected(at);
        engine.cancel_update(); // The daemon always releases the old session's hold on link loss.
        if !cancel_live {
            crate::cancel_update(&mut engine, Some(&config), None, at);
        }
        let mut back = attach_controller(
            &config,
            &mut engine,
            at + Duration::from_secs(30),
            Some("A3064"),
        );
        assert!(
            !back.bridge.hold_started,
            "cancelled invocation must not offer again"
        );
        assert!(identify_case(&mut back).is_empty());
    }
}

/// Process the stock parent's staging after the virtual case accepts a synthetic
/// ticket. The only traffic in this test is sent over the local socket pair.
fn ready_to_stage(harness: &mut VirtualCase) {
    let offer = identify_case(harness);
    let [offer] = offer.as_slice() else {
        panic!("expected the stock case offer")
    };
    assert!(harness.case_message(13, &inner(offer)[6..]).is_empty());
    assert_eq!(harness.case_message(6, &[0, 7, 0, 0, 0, 0, 0, 10]).len(), 1);
    let mut body = vec![0; 84];
    for (offset, value) in [
        (0, 3u32),
        (4, 44),
        (8, 84),
        (36, 44),
        (40, 40),
        (44, 40),
        (68, 84),
        (76, 84),
    ] {
        body[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
    }
    body[48..52].copy_from_slice(b"IM4M");
    let descriptor = [
        &b"IM4M"[..],
        &[0, 2, 0, 9],
        &[0; 16],
        &84u32.to_be_bytes(),
        &[0, 1],
    ]
    .concat();
    assert_eq!(harness.case_message(5, &descriptor).len(), 2);
    let response = Message::DataResponse {
        status: 0,
        asset: 9,
        offset: 0,
        requested: 84,
        data: &body,
    }
    .encode(10);
    assert!(harness.case_message(7, &response[6..]).is_empty());
    let (challenge, mut reply) = harness.bridge.challenge.take().unwrap();
    reply.extend_from_slice(b"test");
    reply[8..12].copy_from_slice(&88u32.to_be_bytes());
    reply[80..84].copy_from_slice(&4u32.to_be_bytes());
    let ticket = harness
        .bridge
        .case
        .as_mut()
        .unwrap()
        .begin_rap_reply(challenge, reply, 50)
        .unwrap();
    assert!(
        harness
            .case_message(13, &inner(&uarp::frame(&ticket))[6..])
            .is_empty()
    );
    assert_eq!(harness.case_message(6, &[0, 1, 0, 0, 0, 0, 0, 88]).len(), 1);
    assert_eq!(harness.case_message(9, &[0, 1, 0, 1]).len(), 1);
    assert!(harness.bridge.case.as_ref().unwrap().rose_unlocked());
}

#[test]
#[ignore = "requires both pinned stock archives"]
fn case_controller_batch_sends_staged_replies_only_on_the_original_route() {
    let config = controller_config();
    for (model, remove) in [
        ("A3064", false),
        ("A3064", true),
        ("A3065", false),
        ("A3065", true),
    ] {
        config
            .attempted
            .store(false, std::sync::atomic::Ordering::Release);
        let mut engine = controller_engine();
        let at = Instant::now();
        let mut harness = attach_controller(&config, &mut engine, at, Some(model));
        let settled = at + Duration::from_secs(30);
        let effects = engine.tick(settled);
        let offer = bud_offer(&effects).expect("expected the primary earbud hold offer");
        let ftab = config.buds.as_ref().unwrap().ftab();
        let cap = ftab.start + (ftab.end - ftab.start) / 100 * 10;
        let request = [
            &1u16.to_be_bytes()[..],
            &cap.to_be_bytes(),
            &4u16.to_be_bytes(),
        ]
        .concat();
        harness.handle_packets(
            &mut engine,
            vec![
                Packet::Uarp(message(13, 30, &offer[6..])),
                Packet::Uarp(message(6, 31, &request)),
            ],
            settled,
        );
        assert!(engine.case_relay_hold_ready());
        assert!(harness.bridge.hold_acknowledged, "{model}");
        ready_to_stage(&mut harness);
        let staged = Message::Relay {
            downstream: CASE,
            message: &message(9, 201, &[0, 7, 0, 1]),
        }
        .encode(202);
        let mut datagram = uarp::frame(&staged);
        // A 0x0B in this same datagram predates the queued Apply.
        let stale = Message::Relay {
            downstream: CASE,
            message: &message(0x0b, 202, &[0, 0, 0, 1]),
        }
        .encode(203);
        datagram.extend(uarp::frame(&stale));
        if remove {
            datagram.extend(uarp::frame(&message(0x19, 203, &CASE.to_be_bytes())));
        }
        let effects = harness.handle_packets(&mut engine, parse_datagram(&datagram), settled);
        let sent: Vec<_> = effects
            .iter()
            .filter_map(|effect| {
                let Effect::Send(frame) = effect else {
                    return None;
                };
                let Some(Received::Relayed {
                    downstream: CASE,
                    message,
                }) = Received::parse(crate::rose_trace::sent_uarp(frame)?)
                else {
                    return None;
                };
                Some(word16(&message[..2]))
            })
            .collect();
        if remove {
            assert!(harness.bridge.case.is_none());
            assert!(sent.is_empty(), "queued ACK and Apply outlived their route");
        } else {
            assert_eq!(sent, [0x0f, 0x0a]);
            assert!(engine.case_relay_hold_ready());
            assert!(!harness.bridge.apply.awaiting_response());
            harness.write_uarp(&mut engine, &effects);
            assert!(harness.bridge.apply.awaiting_response());
        }
    }
}

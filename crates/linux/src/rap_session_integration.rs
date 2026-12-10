//! The Python fixture supplies only stock bytes, synthetic identity fields and
//! a worker fixed to loopback TLS. This test never opens a Bluetooth adapter.
use std::fs;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::time::Duration;

use protocol::aacp::{device_status, frame::data_frame};
use protocol::protocol::parse_datagram;
use protocol::uarp;
use tokio::time::{sleep, timeout};

use super::{Order, Outcome, RapBridge};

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
            bridge.receive(&packets[0]);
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
                    if let Some(result) = bridge.poll() {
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
            assert!(bridge.poll().is_none(), "worker result delivered twice");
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
            assert!(bridge.poll().is_none(), "stale ticket on closed link");
        }
        "no-request" => {
            assert!(bridge.poll().is_none());
            bridge.end();
        }
        _ => panic!("unknown expected result"),
    }
}

//! Read only the primary Device Information service over paired BR/EDR
//! when BlueZ resolves the peer without exporting any GATT services.
//! Bluetooth Core, Vol 3, Part F, §§3.4.3.3–4 and 3.4.4.1–2.

use anyhow::{Result, ensure};
use bluer::{
    Address,
    AddressType::BrEdr,
    Device,
    l2cap::{Socket, SocketAddr},
};

use super::{DEVICE_INFORMATION, FIRMWARE_REVISION, Identity, MODEL_NUMBER};

const ATT_PSM: u16 = 0x001f;
const PRIMARY_SERVICE: u16 = 0x2800;
const FIND_BY_TYPE_VALUE: u8 = 0x06;
const READ_BY_TYPE: u8 = 0x08;

pub(super) async fn read(device: &Device, local: Address) -> Result<Identity> {
    ensure!(local != Address::any(), "unknown AACP adapter");
    let socket = Socket::new_seq_packet()?;
    socket.bind(SocketAddr::new(local, BrEdr, 0))?;
    super::check_peer(device).await?;
    let mut channel = socket
        .connect(SocketAddr::new(device.address(), BrEdr, ATT_PSM))
        .await?;
    crate::bluez::wait_l2cap_established(&channel).await?;
    let id = discover(&mut channel).await?;
    super::check_peer(device).await?;
    Ok(id)
}

trait Bearer {
    async fn exchange(&mut self, request: &[u8]) -> Result<Vec<u8>>;
}

impl Bearer for bluer::l2cap::SeqPacket {
    async fn exchange(&mut self, request: &[u8]) -> Result<Vec<u8>> {
        ensure!(
            self.send(request).await? == request.len(),
            "short ATT write"
        );
        let mut buffer = vec![0; self.recv_mtu()?];
        let n = self.recv(&mut buffer).await?;
        // A value filling the PDU might be a prefix. Both expected strings
        // fit comfortably in a single BR/EDR response.
        ensure!(n < buffer.len(), "possibly truncated ATT response");
        buffer.truncate(n);
        Ok(buffer)
    }
}

async fn discover(link: &mut impl Bearer) -> Result<Identity> {
    let (start, end) = service(link).await?;
    let (model_handle, model) = field(link, start + 1, end, MODEL_NUMBER).await?;
    let (firmware_handle, firmware) = field(link, start + 1, end, FIRMWARE_REVISION).await?;
    ensure!(model_handle != firmware_handle, "DIS values share a handle");
    Identity::parse(&model, &firmware)
}

fn request(op: u8, start: u16, end: u16, uuid: u16) -> Vec<u8> {
    let mut bytes = vec![op];
    for word in [start, end, uuid] {
        bytes.extend(word.to_le_bytes());
    }
    bytes
}

// A single result can be just the first page. Require Attribute Not Found
// for the rest of the range, correlated to the exact request we sent.
async fn expect_end(link: &mut impl Bearer, mut query: Vec<u8>, last: u16, end: u16) -> Result<()> {
    if last < end {
        let [lo, hi] = (last + 1).to_le_bytes();
        query[1..3].copy_from_slice(&[lo, hi]);
        let reply = link.exchange(&query).await?;
        // On 9B47 a Read By Type continuation for 0x0048..=0x004e
        // returned Attribute Not Found at the end of the service.
        let [end_lo, end_hi] = end.to_le_bytes();
        ensure!(
            reply == [0x01, query[0], lo, hi, 0x0a]
                || (query[0] == READ_BY_TYPE
                    && reply == [0x01, READ_BY_TYPE, end_lo, end_hi, 0x0a]),
            "ambiguous or incomplete DIS discovery"
        );
    }
    Ok(())
}

async fn service(link: &mut impl Bearer) -> Result<(u16, u16)> {
    let mut query = request(FIND_BY_TYPE_VALUE, 1, u16::MAX, PRIMARY_SERVICE);
    query.extend(DEVICE_INFORMATION.to_le_bytes());
    let reply = link.exchange(&query).await?;
    let &[0x07, a, b, c, d] = reply.as_slice() else {
        anyhow::bail!("expected one primary DIS range");
    };
    let start = u16::from_le_bytes([a, b]);
    let end = u16::from_le_bytes([c, d]);
    ensure!(start > 0 && start < end, "invalid DIS range");
    expect_end(link, query, end, u16::MAX).await?;
    Ok((start, end))
}

async fn field(link: &mut impl Bearer, start: u16, end: u16, uuid: u16) -> Result<(u16, Vec<u8>)> {
    let query = request(READ_BY_TYPE, start, end, uuid);
    let reply = link.exchange(&query).await?;
    let &[0x09, len, lo, hi, ref value @ ..] = reply.as_slice() else {
        anyhow::bail!("missing DIS field {uuid:04x}");
    };
    let handle = u16::from_le_bytes([lo, hi]);
    ensure!(
        (start..=end).contains(&handle)
            && usize::from(len) == value.len() + 2
            && !value.is_empty()
            && len < 255,
        "invalid or ambiguous DIS field {uuid:04x}"
    );
    expect_end(link, query, handle, end).await?;
    Ok((handle, value.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct Script(VecDeque<(Vec<u8>, Vec<u8>)>);

    impl Bearer for Script {
        async fn exchange(&mut self, request: &[u8]) -> Result<Vec<u8>> {
            let (expected, reply) = self.0.pop_front().expect("unexpected ATT request");
            assert_eq!(request, expected);
            Ok(reply)
        }
    }

    fn script(model: &[u8; 5]) -> Script {
        // Synthetic handles above 255. Firmware precedes the model on the peer.
        let rev = b"91.3431046004000000.29";
        Script(VecDeque::from([
            (
                vec![6, 1, 0, 255, 255, 0, 0x28, 10, 0x18],
                vec![7, 1, 2, 8, 2],
            ),
            (
                vec![6, 9, 2, 255, 255, 0, 0x28, 10, 0x18],
                vec![1, 6, 9, 2, 10],
            ),
            (
                vec![8, 2, 2, 8, 2, 0x24, 0x2a],
                [&[9, 7, 7, 2][..], model].concat(),
            ),
            (vec![8, 8, 2, 8, 2, 0x24, 0x2a], vec![1, 8, 8, 2, 10]),
            (
                vec![8, 2, 2, 8, 2, 0x26, 0x2a],
                [&[9, rev.len() as u8 + 2, 3, 2][..], rev].concat(),
            ),
            (vec![8, 4, 2, 8, 2, 0x26, 0x2a], vec![1, 8, 4, 2, 10]),
        ]))
    }

    #[tokio::test]
    async fn scopes_both_reads_to_one_service_and_checks_each_tail() {
        for model in [b"A3063", b"A3064", b"A3065"] {
            let mut link = script(model);
            let id = discover(&mut link).await.unwrap();
            assert_eq!(id.model.as_bytes(), model);
            assert_eq!(id.firmware, "91.3431046004000000.29");
            assert!(link.0.is_empty());
        }
    }

    #[tokio::test]
    async fn read_by_type_can_report_the_last_handle_of_the_service() {
        let mut link = Script(VecDeque::from([(
            vec![8, 0x48, 0, 0x4e, 0, 0x24, 0x2a],
            vec![1, 8, 0x4e, 0, 10],
        )]));
        let query = request(READ_BY_TYPE, 0x40, 0x4e, MODEL_NUMBER);
        expect_end(&mut link, query, 0x47, 0x4e).await.unwrap();
        assert!(link.0.is_empty());
    }

    #[tokio::test]
    async fn stops_on_ambiguous_ranges_or_incomplete_reads() {
        for (index, bad) in [
            (0, vec![7, 0, 0, 8, 2]),
            (0, vec![7, 9, 2, 8, 2]),
            (0, vec![7, 1, 2, 8, 2, 9, 2, 12, 2]),
            (1, vec![7, 9, 2, 12, 2]),
            (1, vec![1, 6, 9, 2, 5]),
            (2, b"\x09\x07\x09\x02A3063".to_vec()),
            (2, b"\x09\x07\x03\x02A3063\x07\x02A3064".to_vec()),
            (2, b"\x09\x07\x07\x02A30".to_vec()),
            (3, b"\x09\x07\x08\x02A3064".to_vec()),
            (4, vec![]),
            (1, vec![1, 6, 255, 255, 10]),
            (5, vec![1, 8, 3, 2, 10]),
            (5, vec![1, 8, 6, 2, 10]),
            (5, vec![1, 8, 8, 2, 5]),
            (5, vec![1, 6, 4, 2, 10]),
        ] {
            let mut link = script(b"A3063");
            link.0[index].1 = bad;
            assert!(discover(&mut link).await.is_err());
            assert_eq!(link.0.len(), 5 - index);
        }
    }

    #[tokio::test]
    async fn never_wraps_the_last_handle() {
        let mut link = Script(VecDeque::from([
            (
                vec![6, 1, 0, 255, 255, 0, 0x28, 10, 0x18],
                vec![7, 250, 255, 255, 255],
            ),
            (
                vec![8, 251, 255, 255, 255, 0x24, 0x2a],
                b"\x09\x07\xff\xffA3064".to_vec(),
            ),
        ]));
        let (start, end) = service(&mut link).await.unwrap();
        assert_eq!(
            field(&mut link, start + 1, end, MODEL_NUMBER)
                .await
                .unwrap()
                .0,
            u16::MAX
        );
        assert!(link.0.is_empty());
    }
}

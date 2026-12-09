//! An outbound firmware asset and an independently offered inbound IM4M on an
//! already negotiated case session. The transport owns the outer sequence and
//! discards this session on timeout or link loss.

mod body;
pub use body::BodyReadError;

use super::case_relay::CaseRelay;
use super::{CASE, HEADER_LEN, Message, Processing, Received, ReceivedType, Sent};
use crate::superbinary::{Package, PackageError};

#[derive(Debug)]
pub enum CannotOffer {
    InvalidPackage(PackageError),
    TicketRequired([u8; 4]),
    InvalidMessageBudget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    AwaitingEcho,
    Serving,
    Staged,
    Rejected(u16),
    Interrupted,
}

/// A case-originated offer for one dynamic asset tagged IM4M. The descriptor
/// identifies the offer; its contents can only be verified from the asset body.
/// The wire fields are tag (4), flags (2), ID (2), version (16), size (4)
/// and payload count (2). Keep them intact for the acknowledgement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Im4mOffer([u8; 30]);

impl Im4mOffer {
    /// Recognize a single complete inner UARP message, after the caller has
    /// checked its direction and downstream endpoint.
    pub fn parse_inner(inner: &[u8]) -> Option<Self> {
        let (kind, fields) = exact_message(inner)?;
        if kind != Sent::AssetAvailable as u16 {
            return None;
        }
        Self::from_fields(fields)
    }

    fn from_fields(fields: &[u8]) -> Option<Self> {
        const DYNAMIC: u16 = 1 << 1;
        let offer = Self(fields.try_into().ok()?);
        let flags = u16::from_be_bytes([offer.0[4], offer.0[5]]);
        let payloads = u16::from_be_bytes([offer.0[28], offer.0[29]]);
        (&offer.0[..4] == b"IM4M" && flags & DYNAMIC != 0 && offer.length() != 0 && payloads == 1)
            .then_some(offer)
    }

    /// Asset ID in the case-to-controller direction.
    pub fn asset(&self) -> u16 {
        u16::from_be_bytes([self.0[6], self.0[7]])
    }

    /// Byte count advertised by the case.
    pub fn length(&self) -> u32 {
        u32::from_be_bytes([self.0[24], self.0[25], self.0[26], self.0[27]])
    }
}

/// Receives IM4M offers on one negotiated case endpoint, including when the
/// controller has no asset of its own to offer. Body reads are opt-in.
#[derive(Default)]
pub struct Im4mReceiver {
    pending: Option<Im4mOffer>,
    last_withdrawal: Option<Withdrawal>,
    body: body::BodyRead,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Withdrawal {
    message_id: u16,
    asset: u16,
}

impl Im4mReceiver {
    /// The acknowledged descriptor until withdrawal or the end of the session.
    pub fn pending(&self) -> Option<Im4mOffer> {
        self.pending
    }

    /// Discard endpoint state on removal, reconnection or primary switch.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Accept one complete incoming inner message from the identified case.
    /// The caller validates the relay's endpoint and commits its next inner
    /// sequence ID only when this returns a reply to send.
    pub fn receive_inner(&mut self, inner: &[u8], reply_id: u16) -> Option<Vec<u8>> {
        let (kind, fields) = exact_message(inner)?;
        let ack = match kind {
            k if k == Sent::AssetAvailable as u16 => {
                let offer = Im4mOffer::from_fields(fields)?;
                // A retry gets the same descriptor echo. A different offer
                // must wait for the first one to be withdrawn.
                if self.pending.is_some_and(|pending| pending != offer) {
                    return None;
                }
                self.pending = Some(offer);
                Sent::AssetAvailableAck
            }
            k if k == Sent::Rescind as u16 => {
                let asset = u16::from_be_bytes(fields.try_into().ok()?);
                let withdrawal = Withdrawal {
                    message_id: u16::from_be_bytes([inner[4], inner[5]]),
                    asset,
                };
                // Re-echo the last exact retry without applying it to a new
                // offer. A fresh wildcard applies to the current offer.
                if self.last_withdrawal != Some(withdrawal) {
                    let pending = self.pending?;
                    if asset != u16::MAX && asset != pending.asset() {
                        return None;
                    }
                    self.pending = None;
                    self.body = body::BodyRead::default();
                    self.last_withdrawal = Some(withdrawal);
                }
                Sent::RescindAck
            }
            k if k == Sent::DataResponse as u16 => {
                self.body.receive(self.pending?, fields);
                return None;
            }
            k if k == Sent::Sync as u16 && fields.is_empty() => {
                self.reset();
                return None;
            }
            _ => return None,
        };
        Some(super::message(ack, reply_id, fields))
    }
}

pub struct CaseTransfer<'a> {
    relay: CaseRelay<'a>,
    offer: Vec<u8>,
    phase: Phase,
    inner_id: u16,
    inner_mtu: u16,
    served_data: bool,
    connected: bool,
    im4m: Im4mReceiver,
}

impl<'a> CaseTransfer<'a> {
    /// Called only after identification, protocol discovery and a version
    /// check. Both IDs are the next unused IDs of their respective sessions.
    pub fn offer(
        package: &'a Package,
        asset: u16,
        inner_mtu: u16,
        inner_id: u16,
        outer_id: u16,
    ) -> Result<(Self, Vec<u8>), CannotOffer> {
        if let Some((tag, _)) = package
            .case_ticket_requirements()
            .map_err(CannotOffer::InvalidPackage)?
            .first()
        {
            return Err(CannotOffer::TicketRequired(*tag));
        }
        let offer = package.offer(asset).encode(inner_id);
        if offer.len() > usize::from(inner_mtu) {
            return Err(CannotOffer::InvalidMessageBudget);
        }
        let relay =
            CaseRelay::new(package, asset, inner_mtu).ok_or(CannotOffer::InvalidMessageBudget)?;
        let packet = wrap(&offer, outer_id);
        Ok((
            Self {
                relay,
                offer,
                phase: Phase::AwaitingEcho,
                inner_id,
                inner_mtu,
                served_data: false,
                connected: true,
                im4m: Im4mReceiver::default(),
            },
            packet,
        ))
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// The incoming descriptor acknowledged on this session, until the case
    /// withdraws it or the connection ends.
    pub fn pending_im4m(&self) -> Option<Im4mOffer> {
        self.im4m.pending()
    }

    /// Opt in to reading the accepted case-originated offer. Requests share
    /// the controller's existing inner sequence with outbound firmware replies.
    pub fn request_im4m_range(&mut self, outer_id: u16) -> Result<Option<Vec<u8>>, BodyReadError> {
        let id = self.inner_id.wrapping_add(1).max(1);
        let packet = self.im4m.request_body_range(self.inner_mtu, id, outer_id)?;
        if packet.is_some() {
            self.inner_id = id;
        }
        Ok(packet)
    }

    pub fn take_im4m_body(&mut self) -> Option<(Im4mOffer, Vec<u8>)> {
        self.im4m.take_body()
    }

    /// Keep a terminal result, but never carry an in-progress transfer over
    /// a reconnection, a primary switch or a timeout.
    pub fn disconnect(&mut self) {
        self.connected = false;
        self.im4m.reset();
        if matches!(self.phase, Phase::AwaitingEcho | Phase::Serving) {
            self.phase = Phase::Interrupted;
        }
    }

    /// Consume exactly one whole outer message. An offer acknowledgement
    /// echoes all offer fields. An acknowledgement alone does not mean staged.
    pub fn receive(&mut self, packet: &[u8], outer_id: u16) -> Option<Vec<u8>> {
        if !self.connected {
            return None;
        }
        let (kind, body) = exact_message(packet)?;
        if case_route_reset(kind, body) {
            self.disconnect();
            return None;
        }
        if kind != Sent::DownstreamRelay as u16 || body.get(..2)? != CASE.to_be_bytes() {
            return None;
        }
        let inner = body.get(2..)?;
        let (kind, fields) = exact_message(inner)?;
        let received = Received::parse(inner)?;
        let reply_id = self.inner_id.wrapping_add(1).max(1);
        let reply = match received {
            Received::OfferAck { .. }
                if self.phase == Phase::AwaitingEcho && fields == &self.offer[HEADER_LEN..] =>
            {
                self.phase = Phase::Serving;
                None
            }
            Received::DataRequest {
                asset,
                offset,
                length,
            } if self.phase == Phase::Serving && fields.len() == 8 => {
                let reply = self.relay.data_reply(packet, reply_id, outer_id)?;
                if asset == self.relay.asset
                    && length != 0
                    && self
                        .relay
                        .package
                        .read(offset, 1)
                        .is_some_and(|s| !s.is_empty())
                {
                    self.served_data = true;
                }
                Some(reply)
            }
            Received::Processing { asset, flags }
                if asset == self.relay.asset && fields.len() == 4 =>
            {
                let next = match Processing::of(flags) {
                    Processing::Staged if self.served_data => Phase::Staged,
                    Processing::Rejected(_, _) => Phase::Rejected(flags),
                    _ => {
                        self.disconnect();
                        return None;
                    }
                };
                if !matches!(self.phase, Phase::Serving | Phase::AwaitingEcho) && self.phase != next
                {
                    return None;
                }
                self.phase = next;
                let reply = Message::ProcessingAck { asset, flags }.encode(reply_id);
                Some(wrap(&reply, outer_id))
            }
            // A fresh sync invalidates previously negotiated per-session state.
            _ if kind == Sent::Sync as u16 && fields.is_empty() => {
                self.disconnect();
                None
            }
            _ => self
                .im4m
                .receive_inner(inner, reply_id)
                .map(|inner| wrap(&inner, outer_id)),
        };
        if reply.is_some() {
            self.inner_id = reply_id;
        }
        reply
    }
}

// A new announcement, a removal, or a fresh sync on the parent invalidates
// the previous route, even when the numeric endpoint or asset ID is reused.
fn case_route_reset(kind: u16, fields: &[u8]) -> bool {
    (kind == Sent::Sync as u16 && fields.is_empty())
        || ((kind == ReceivedType::DownstreamAdded as u16 || kind == 0x19)
            && fields == CASE.to_be_bytes())
}

fn wrap(inner: &[u8], outer_id: u16) -> Vec<u8> {
    Message::Relay {
        downstream: CASE,
        message: inner,
    }
    .encode(outer_id)
}

fn exact_message(packet: &[u8]) -> Option<(u16, &[u8])> {
    let (kind, body) = super::split(packet)?;
    (HEADER_LEN + body.len() == packet.len()).then_some((kind, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::superbinary::tests::{package, package_bytes_with_payload};

    fn packet(kind: u16, fields: &[u8]) -> Vec<u8> {
        packet_with_id(kind, fields, 1)
    }

    fn packet_with_id(kind: u16, fields: &[u8], id: u16) -> Vec<u8> {
        let header = [kind, fields.len() as u16, id]
            .map(u16::to_be_bytes)
            .concat();
        [header, fields.to_vec()].concat()
    }

    fn im4m_descriptor(asset: u16) -> Vec<u8> {
        [
            &b"IM4M"[..],
            &2u16.to_be_bytes(),
            &asset.to_be_bytes(),
            &[0xa5; 16],
            &256u32.to_be_bytes(),
            &1u16.to_be_bytes(),
        ]
        .concat()
    }

    #[test]
    fn case_can_offer_im4m_without_a_firmware_transfer() {
        let fields = im4m_descriptor(3);
        let offer = packet(5, &fields);
        let mut rx = Im4mReceiver::default();
        assert_eq!(
            rx.receive_inner(&offer, 17),
            Some(packet_with_id(0x0d, &fields, 17))
        );
        assert_eq!(rx.pending(), Im4mOffer::parse_inner(&offer));
        assert!(rx.receive_inner(&packet(0, &[]), 18).is_none());
        assert_eq!(rx.pending(), None);
    }

    #[test]
    fn im4m_offer_is_independent_of_the_rose_prefix_and_firmware_phase() {
        #[derive(Clone, Copy)]
        enum Step {
            Echo,
            Im4m,
            Prefix,
            Stage,
        }
        use Step::*;

        let rose: Vec<u8> = (0..=255).collect();
        let image = Package::parse(package_bytes_with_payload(b"ROSE", &rose, b"ftab")).unwrap();
        let offset = image
            .bytes()
            .windows(rose.len())
            .position(|w| w == rose)
            .unwrap() as u32;
        // The case and host deliberately choose the same asset ID.
        let asset = 7u16;
        let descriptor = im4m_descriptor(asset);
        let offer = packet(5, &descriptor);
        let parsed = Im4mOffer::parse_inner(&offer).unwrap();
        assert_eq!((parsed.asset(), parsed.length()), (asset, 256));

        for steps in [
            [Im4m, Echo, Prefix, Stage],
            [Echo, Im4m, Prefix, Stage],
            [Echo, Prefix, Im4m, Stage],
            [Echo, Prefix, Stage, Im4m],
        ] {
            let (mut tx, fw_offer) = CaseTransfer::offer(&image, asset, 242, 40, 100).unwrap();
            let mut next_inner = 41;
            for (step, outer_id) in steps.into_iter().zip(101..) {
                match step {
                    Echo => {
                        let echo = packet(0x0d, &fw_offer[8 + HEADER_LEN..]);
                        assert!(tx.receive(&wrap(&echo, 3), outer_id).is_none());
                        assert_eq!(tx.phase(), Phase::Serving);
                    }
                    Im4m => {
                        let phase = tx.phase();
                        assert_eq!(
                            tx.receive(&wrap(&offer, 9), outer_id),
                            Some(wrap(
                                &packet_with_id(0x0d, &descriptor, next_inner),
                                outer_id
                            ))
                        );
                        next_inner += 1;
                        assert_eq!(tx.pending_im4m(), Some(parsed));
                        let body = (0..=255).rev().collect::<Vec<u8>>();
                        let mut offset = 0;
                        while let Some(pull) = tx.request_im4m_range(outer_id + 100).unwrap() {
                            let Received::Relayed {
                                downstream: CASE,
                                message,
                            } = Received::parse(&pull).unwrap()
                            else {
                                panic!("expected case relay")
                            };
                            let Some(Received::DataRequest {
                                asset: req_asset,
                                offset: start,
                                length,
                            }) = Received::parse(message)
                            else {
                                panic!("expected range request")
                            };
                            assert_eq!((req_asset, start as usize), (asset, offset));
                            assert_eq!(&message[4..6], &next_inner.to_be_bytes());
                            next_inner += 1;
                            let end = offset + usize::from(length);
                            let reply = Message::DataResponse {
                                status: 0,
                                asset,
                                offset: start,
                                requested: length,
                                data: &body[offset..end],
                            };
                            assert!(
                                tx.receive(&wrap(&reply.encode(22), 6), outer_id + 101)
                                    .is_none()
                            );
                            offset = end;
                        }
                        assert_eq!(tx.take_im4m_body(), Some((parsed, body)));
                        assert!(tx.take_im4m_body().is_none());
                        assert_eq!(tx.phase(), phase);
                    }
                    Prefix => {
                        let request = [
                            &asset.to_be_bytes()[..],
                            &offset.to_be_bytes(),
                            &206u16.to_be_bytes(),
                        ]
                        .concat();
                        let reply = Message::DataResponse {
                            status: 0,
                            asset,
                            offset,
                            requested: 206,
                            data: &rose[..206],
                        };
                        assert_eq!(
                            tx.receive(&wrap(&packet(6, &request), 4), outer_id),
                            Some(wrap(&reply.encode(next_inner), outer_id))
                        );
                        next_inner += 1;
                    }
                    Stage => {
                        assert!(
                            tx.receive(&wrap(&packet(9, &[0, 7, 0, 1]), 5), outer_id)
                                .is_some()
                        );
                        next_inner += 1;
                        assert_eq!(tx.phase(), Phase::Staged);
                    }
                }
            }
            assert_eq!(tx.pending_im4m(), Some(parsed));
            assert_eq!(tx.phase(), Phase::Staged);
        }
    }

    #[test]
    fn only_a_complete_case_offer_can_create_a_pending_descriptor() {
        let image = package();
        let (mut tx, _) = CaseTransfer::offer(&image, 7, 242, 1, 1).unwrap();
        let fields = im4m_descriptor(3);
        let inner = packet(5, &fields);
        let mut trailing = inner.clone();
        trailing.push(0);
        for malformed in [
            packet(0x0d, &fields),
            packet(5, &fields[..29]),
            trailing,
            packet(5, &[fields.as_slice(), &[0]].concat()),
            inner[..inner.len() - 1].to_vec(),
        ] {
            assert!(Im4mOffer::parse_inner(&malformed).is_none());
            assert!(tx.receive(&wrap(&malformed, 1), 2).is_none());
        }
        for (start, value) in [
            (0, &b"CRSH"[..]),
            (4, &[0, 1]),
            (24, &[0; 4]),
            (28, &[0, 2]),
        ] {
            let mut bad = fields.clone();
            bad[start..start + value.len()].copy_from_slice(value);
            assert!(tx.receive(&wrap(&packet(5, &bad), 1), 2).is_none());
        }
        let wrong_route = Message::Relay {
            downstream: CASE + 1,
            message: &inner,
        }
        .encode(1);
        assert!(tx.receive(&wrong_route, 2).is_none());
        assert!(tx.receive(&inner, 2).is_none());
        assert_eq!(tx.pending_im4m(), None);
        assert_eq!(tx.phase(), Phase::AwaitingEcho);
    }

    #[test]
    fn pending_offers_are_reacknowledged_but_never_replaced_in_place() {
        let image = package();
        let (mut tx, _) = CaseTransfer::offer(&image, 3, 242, u16::MAX, 1).unwrap();
        let descriptor = im4m_descriptor(3);
        let offer = packet(5, &descriptor);
        let parsed = Im4mOffer::parse_inner(&offer).unwrap();
        for id in 1..=2 {
            assert_eq!(
                tx.receive(&wrap(&offer, 9), 12),
                Some(wrap(&packet_with_id(0x0d, &descriptor, id), 12))
            );
        }
        let mut conflict = descriptor.clone();
        conflict[9] ^= 1;
        let newer = packet(5, &im4m_descriptor(4));
        for inner in [
            packet(5, &conflict),
            newer.clone(),
            packet(0x0c, &[4]),
            packet(0x0c, &[0, 4]),
        ] {
            assert!(tx.receive(&wrap(&inner, 1), 13).is_none());
            assert_eq!(tx.pending_im4m(), Some(parsed));
        }
        assert_eq!(
            tx.receive(&wrap(&packet(0x0c, &[0, 3]), 1), 14),
            Some(wrap(&packet_with_id(0x10, &[0, 3], 3), 14))
        );
        assert_eq!(tx.pending_im4m(), None);
        assert!(tx.receive(&wrap(&newer, 1), 15).is_some());
        assert_eq!(tx.pending_im4m().unwrap().asset(), 4);
        assert_eq!(tx.phase(), Phase::AwaitingEcho);
        tx.disconnect();
        assert_eq!(tx.pending_im4m(), None);
        assert!(tx.receive(&wrap(&offer, 1), 16).is_none());
    }

    #[test]
    fn scoped_withdrawals_reacknowledge_a_retry_without_dropping_a_new_offer() {
        let offer = packet(5, &im4m_descriptor(3));
        for asset in [3u16, u16::MAX] {
            let fields = asset.to_be_bytes();
            let withdrawal = packet_with_id(0x0c, &fields, 8);
            let fresh = packet_with_id(0x0c, &fields, 10);
            let mut rx = Im4mReceiver::default();
            assert!(rx.receive_inner(&withdrawal, 50).is_none());
            assert!(rx.receive_inner(&offer, 50).is_some());
            // This ID might belong to another diagnostic on the same endpoint.
            assert!(rx.receive_inner(&packet(0x0c, &[0, 4]), 51).is_none());
            for id in 51..=52 {
                assert_eq!(
                    rx.receive_inner(&withdrawal, id),
                    Some(packet_with_id(0x10, &fields, id))
                );
                assert_eq!(rx.pending(), None);
            }
            assert!(rx.receive_inner(&fresh, 53).is_none());
            assert!(rx.receive_inner(&offer, 53).is_some());
            assert_eq!(
                rx.receive_inner(&withdrawal, 54),
                Some(packet_with_id(0x10, &fields, 54))
            );
            assert_eq!(rx.pending().unwrap().asset(), 3);
            assert_eq!(
                rx.receive_inner(&fresh, 55),
                Some(packet_with_id(0x10, &fields, 55))
            );
            assert_eq!(rx.pending(), None);
            rx.reset();
            assert!(rx.receive_inner(&fresh, 56).is_none());
        }
    }

    #[test]
    fn only_a_matching_echo_enables_pulls_and_only_processing_confirms_staging() {
        let image = package();
        let (mut tx, offer) = CaseTransfer::offer(&image, 7, 242, u16::MAX, 15).unwrap();
        let mut echo = offer[8..].to_vec();
        echo[..2].copy_from_slice(&0x0du16.to_be_bytes());
        let request = wrap(&packet(6, &[0, 7, 0, 0, 0, 0, 0, 3]), 17);
        let staged = wrap(&packet(9, &[0, 7, 0, 1]), 20);
        assert!(tx.receive(&request, 16).is_none());
        let mut wrong = echo.clone();
        wrong[15] ^= 1;
        tx.receive(&wrap(&wrong, 1), 16);
        assert_eq!(tx.phase(), Phase::AwaitingEcho);
        assert!(tx.receive(&wrap(&echo, 2), 16).is_none());
        assert_eq!(tx.phase(), Phase::Serving);
        let mut trailing = request.clone();
        trailing.push(0);
        assert!(tx.receive(&trailing, 16).is_none());
        let reply = tx.receive(&request, 16).unwrap();
        assert_eq!(&reply[12..14], &1u16.to_be_bytes());
        assert_eq!(&reply[26..], &image.bytes()[..3]);
        assert_eq!(&tx.receive(&request, 17).unwrap()[26..], &reply[26..]);
        assert!(tx.receive(&staged, 18).is_some());
        assert_eq!(tx.phase(), Phase::Staged);
        assert!(tx.receive(&request, 19).is_none());
        assert!(tx.receive(&staged, 20).is_some());
        tx.disconnect();
        assert_eq!(tx.phase(), Phase::Staged);
        assert!(tx.receive(&staged, 21).is_none());
    }

    #[test]
    fn refusal_and_loss_are_terminal() {
        let image = package();
        let start = || CaseTransfer::offer(&image, 7, 242, 4, 17).unwrap().0;
        let mut tx = start();
        let denied = wrap(&packet(9, &[0, 7, 2, 2]), 1);
        assert!(tx.receive(&denied, 18).is_some());
        assert_eq!(tx.phase(), Phase::Rejected(0x0202));
        tx.disconnect();
        assert_eq!(tx.phase(), Phase::Rejected(0x0202));
        for cause in [
            packet(0x19, &CASE.to_be_bytes()),
            packet(0x17, &CASE.to_be_bytes()),
            packet(0, &[]),
            wrap(&packet(0, &[]), 4),
        ] {
            let mut tx = start();
            tx.receive(&cause, 16);
            assert_eq!(tx.phase(), Phase::Interrupted);
            assert!(tx.receive(&denied, 18).is_none());
        }
        let mut tx = start();
        assert!(
            tx.receive(&wrap(&packet(9, &[0, 7, 0, 1]), 1), 18)
                .is_none()
        );
        assert_eq!(tx.phase(), Phase::Interrupted);
    }
}

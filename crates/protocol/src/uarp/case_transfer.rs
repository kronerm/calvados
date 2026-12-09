//! One asset on an already negotiated downstream case session. The transport
//! owns the outer sequence and discards this session on timeout or link loss.

use super::case_relay::CaseRelay;
use super::{CASE, HEADER_LEN, Message, Processing, Received, Sent};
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

pub struct CaseTransfer<'a> {
    relay: CaseRelay<'a>,
    offer: Vec<u8>,
    phase: Phase,
    inner_id: u16,
    served_data: bool,
    connected: bool,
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
                served_data: false,
                connected: true,
            },
            packet,
        ))
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// Keep a terminal result, but never carry an in-progress transfer over
    /// a reconnection, a primary switch or a timeout.
    pub fn disconnect(&mut self) {
        self.connected = false;
        if matches!(self.phase, Phase::AwaitingEcho | Phase::Serving) {
            self.phase = Phase::Interrupted;
        }
    }

    fn next_id(&mut self) -> u16 {
        self.inner_id = self.inner_id.wrapping_add(1).max(1);
        self.inner_id
    }

    /// Consume exactly one whole outer message. An offer acknowledgement
    /// echoes all offer fields. An acknowledgement alone does not mean staged.
    pub fn receive(&mut self, packet: &[u8], outer_id: u16) -> Option<Vec<u8>> {
        if !self.connected {
            return None;
        }
        let (kind, body) = exact_message(packet)?;
        if kind == 0x19 && body == CASE.to_be_bytes() {
            self.disconnect();
            return None;
        }
        if kind != Sent::DownstreamRelay as u16 || body.get(..2)? != CASE.to_be_bytes() {
            return None;
        }
        let inner = body.get(2..)?;
        let (kind, fields) = exact_message(inner)?;
        let received = Received::parse(inner)?;
        match received {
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
                let id = self.next_id();
                let reply = self.relay.data_reply(packet, id, outer_id)?;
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
                let reply = Message::ProcessingAck { asset, flags }.encode(self.next_id());
                Some(wrap(&reply, outer_id))
            }
            _ if kind == Sent::AssetAvailable as u16 && fields.starts_with(b"IM4M") => {
                self.disconnect();
                None
            }
            // A fresh sync invalidates previously negotiated per-session state.
            _ if kind == Sent::Sync as u16 && fields.is_empty() => {
                self.disconnect();
                None
            }
            _ => None,
        }
    }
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
    use crate::superbinary::tests::package;

    fn packet(kind: u16, fields: &[u8]) -> Vec<u8> {
        let header = [kind, fields.len() as u16, 1]
            .map(u16::to_be_bytes)
            .concat();
        [header, fields.to_vec()].concat()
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
        for cause in [packet(0x19, &CASE.to_be_bytes()), wrap(&packet(0, &[]), 4)] {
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

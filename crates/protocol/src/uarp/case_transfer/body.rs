//! Read an accessory-originated dynamic asset on a negotiated case session.
//! One outstanding range allows a short response without guessing its extent.

use super::{Im4mOffer, Im4mReceiver, case_route_reset, exact_message, wrap};
use crate::uarp::{self, CASE, DATA_RESPONSE_FIELDS, HEADER_LEN, MAX_MESSAGE, Sent};

/// A SuperBinary with one payload needs a 44-byte header and a 40-byte
/// payload descriptor. Cap incoming assets at the offline inspector's limit.
const SUPPORTED_SIZE: std::ops::RangeInclusive<u32> = 84..=1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyReadError {
    UnsupportedSize,
    InvalidMessageBudget,
    InvalidResponse,
    AccessoryStatus(u16),
}

impl std::fmt::Display for BodyReadError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedSize => out.write_str("unsupported IM4M asset size"),
            Self::InvalidMessageBudget => out.write_str("insufficient case message budget"),
            Self::InvalidResponse => out.write_str("invalid IM4M range response"),
            Self::AccessoryStatus(status) => write!(out, "case returned UARP status {status}"),
        }
    }
}

impl std::error::Error for BodyReadError {}

#[derive(Default)]
pub(super) struct BodyRead {
    data: Vec<u8>,
    outstanding: Option<u16>,
    state: ReadState,
}

#[derive(Default)]
enum ReadState {
    #[default]
    Reading,
    Complete,
    Delivered,
    Failed(BodyReadError),
}

impl Im4mReceiver {
    /// Handle one complete inbound outer UARP message. Only downstream 1
    /// can offer this body or supply its bytes. The returned packet, if any,
    /// is an acknowledgement; reading the body is a separate caller action.
    /// Drop or reset the receiver on physical link loss or primary switch.
    pub fn receive_case(&mut self, packet: &[u8], inner_id: u16, outer_id: u16) -> Option<Vec<u8>> {
        let (kind, fields) = exact_message(packet)?;
        if case_route_reset(kind, fields) {
            self.reset();
            return None;
        }
        if kind != Sent::DownstreamRelay as u16 || fields.get(..2)? != CASE.to_be_bytes() {
            return None;
        }
        self.receive_inner(&fields[2..], inner_id)
            .map(|ack| wrap(&ack, outer_id))
    }

    /// Build the next range request for the acknowledged offer, or retry the
    /// outstanding range. Only advance the session's message IDs for a packet
    /// the transport actually sends. Calling after completion yields `None`.
    pub fn request_body_range(
        &mut self,
        inner_mtu: u16,
        inner_id: u16,
        outer_id: u16,
    ) -> Result<Option<Vec<u8>>, BodyReadError> {
        let Some(offer) = self.pending else {
            return Ok(None);
        };
        match self.body.state {
            ReadState::Complete | ReadState::Delivered => return Ok(None),
            ReadState::Failed(e) => return Err(e),
            ReadState::Reading => (),
        }
        if !SUPPORTED_SIZE.contains(&offer.length()) {
            return Err(BodyReadError::UnsupportedSize);
        }
        let offset = self.body.data.len() as u32;
        // The negotiated inner budget and outer relay each include a header.
        let budget = usize::from(inner_mtu).min(MAX_MESSAGE - HEADER_LEN - 2);
        let capacity = budget.saturating_sub(HEADER_LEN + DATA_RESPONSE_FIELDS) as u16;
        let remaining = offer.length() - offset;
        let length = self
            .body
            .outstanding
            .unwrap_or(u32::from(capacity).min(remaining) as u16);
        if length == 0 || length > capacity {
            return Err(BodyReadError::InvalidMessageBudget);
        }
        self.body.outstanding = Some(length);
        let fields = [
            &offer.asset().to_be_bytes()[..],
            &offset.to_be_bytes(),
            &length.to_be_bytes(),
        ]
        .concat();
        Ok(Some(wrap(
            &uarp::message(Sent::DataRequest, inner_id, &fields),
            outer_id,
        )))
    }

    /// Return the complete opaque body and its descriptor once. This does
    /// not identify the payload inside or authenticate signing inputs.
    pub fn take_body(&mut self) -> Option<(Im4mOffer, Vec<u8>)> {
        let offer = self.pending?;
        if !matches!(self.body.state, ReadState::Complete) {
            return None;
        }
        self.body.state = ReadState::Delivered;
        Some((offer, std::mem::take(&mut self.body.data)))
    }
}

impl BodyRead {
    pub(super) fn receive(&mut self, offer: Im4mOffer, fields: &[u8]) {
        let Some(requested) = self.outstanding else {
            return;
        };
        // Status, asset, offset, and echoed requested count identify a
        // response independently of the accessory's own message sequence.
        let Some((head, tail)) = fields.split_first_chunk::<10>() else {
            return;
        };
        let status = u16::from_be_bytes([head[0], head[1]]);
        let asset = u16::from_be_bytes([head[2], head[3]]);
        let offset = u32::from_be_bytes([head[4], head[5], head[6], head[7]]);
        let echoed = u16::from_be_bytes([head[8], head[9]]);
        if asset != offer.asset() || offset != self.data.len() as u32 || echoed != requested {
            return;
        }
        self.outstanding = None;
        if status != 0 {
            self.fail(BodyReadError::AccessoryStatus(status));
            return;
        }
        let Some((count, bytes)) = tail.split_first_chunk::<2>() else {
            self.fail(BodyReadError::InvalidResponse);
            return;
        };
        let actual = u16::from_be_bytes(*count);
        if actual == 0 || actual > requested || usize::from(actual) != bytes.len() {
            self.fail(BodyReadError::InvalidResponse);
            return;
        }
        self.data.extend_from_slice(bytes);
        if self.data.len() == offer.length() as usize {
            self.state = ReadState::Complete;
        }
    }

    fn fail(&mut self, error: BodyReadError) {
        self.data.clear();
        self.state = ReadState::Failed(error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uarp::{Message, Received};

    fn offer(length: u32) -> Vec<u8> {
        let fields = [
            &b"IM4M"[..],
            &[0, 2, 0, 7],
            &[0; 16],
            &length.to_be_bytes(),
            &[0, 1],
        ]
        .concat();
        wrap(&uarp::message(Sent::AssetAvailable, 9, &fields), 12)
    }

    fn reply(status: u16, asset: u16, offset: u32, requested: u16, data: &[u8]) -> Vec<u8> {
        wrap(
            &Message::DataResponse {
                status,
                asset,
                offset,
                requested,
                data,
            }
            .encode(88),
            41,
        )
    }

    fn pull(rx: &mut Im4mReceiver, mtu: u16) -> Result<Option<(u32, u16)>, BodyReadError> {
        let Some(pkt) = rx.request_body_range(mtu, 22, 33)? else {
            return Ok(None);
        };
        let expected = Received::parse(&pkt);
        let Some(Received::Relayed {
            downstream: CASE,
            message,
        }) = expected
        else {
            panic!("expected case relay")
        };
        let Some(Received::DataRequest {
            asset: 7,
            offset,
            length,
        }) = Received::parse(message)
        else {
            panic!("expected data request")
        };
        Ok(Some((offset, length)))
    }

    #[test]
    fn short_and_late_replies_only_advance_the_requested_range() {
        let body = (0..100u8).collect::<Vec<_>>();
        let mut rx = Im4mReceiver::default();
        assert_eq!(pull(&mut rx, 100), Ok(None));
        let offered = offer(100);
        assert!(rx.receive_case(&offered, 1, 2).is_some());
        // Data arriving before the opt-in request has no owner.
        rx.receive_case(&reply(0, 7, 0, 64, &body[..64]), 1, 2);
        assert_eq!(pull(&mut rx, 82), Ok(Some((0, 64))));
        for foreign in [
            reply(0, 8, 0, 64, &[1]),
            reply(0, 7, 1, 64, &[1]),
            reply(0, 7, 0, 63, &[1]),
        ] {
            rx.receive_case(&foreign, 1, 2);
        }
        let first = reply(0, 7, 0, 64, &body[..11]);
        let mut other_route = first.clone();
        other_route[7] = 2;
        for bad in [
            &first[8..],
            other_route.as_slice(),
            &[first.as_slice(), &[0]].concat(),
        ] {
            rx.receive_case(bad, 1, 2);
        }
        assert!(rx.receive_case(&offered, 1, 2).is_some()); // identical retry
        assert_eq!(pull(&mut rx, 82), Ok(Some((0, 64))));
        rx.receive_case(&first, 1, 2);
        assert_eq!(pull(&mut rx, 82), Ok(Some((11, 64))));
        rx.receive_case(&first, 1, 2); // late retransmission
        rx.receive_case(&reply(0, 7, 11, 64, &body[11..75]), 1, 2);
        assert_eq!(pull(&mut rx, 82), Ok(Some((75, 25))));
        rx.receive_case(&reply(0, 7, 75, 25, &body[75..]), 1, 2);
        assert_eq!(pull(&mut rx, 82), Ok(None));
        assert_eq!(rx.take_body().unwrap().1, body);
        assert!(rx.take_body().is_none());
        assert_eq!(pull(&mut rx, 82), Ok(None));
    }

    #[test]
    fn sees_status_errors_but_never_returns_a_partial_or_malformed_body() {
        // With MTU 38 a 20-byte response fits. Each correlated failure leaves
        // the reader terminal until reset or a new offer after withdrawal.
        let mut wrong_count = reply(0, 7, 0, 20, &[0; 20]);
        wrong_count[25] = 19;
        for (msg, error) in [
            (reply(7, 7, 0, 20, &[]), BodyReadError::AccessoryStatus(7)),
            (reply(0, 7, 0, 20, &[]), BodyReadError::InvalidResponse),
            (reply(0, 7, 0, 20, &[0; 21]), BodyReadError::InvalidResponse),
            (wrong_count, BodyReadError::InvalidResponse),
        ] {
            let mut rx = Im4mReceiver::default();
            rx.receive_case(&offer(84), 1, 2);
            assert_eq!(pull(&mut rx, 38), Ok(Some((0, 20))));
            rx.receive_case(&msg, 1, 2);
            assert_eq!(pull(&mut rx, 38), Err(error));
            assert!(rx.take_body().is_none());
        }
    }

    #[test]
    fn reception_is_limited_by_both_message_budgets_and_the_offer() {
        let mut rx = Im4mReceiver::default();
        for size in [83, (1 << 20) + 1] {
            rx.receive_case(&offer(size), 1, 2);
            assert_eq!(pull(&mut rx, 242), Err(BodyReadError::UnsupportedSize));
            rx.reset();
        }
        rx.receive_case(&offer(1 << 20), 1, 2);
        assert_eq!(pull(&mut rx, 18), Err(BodyReadError::InvalidMessageBudget));
        assert_eq!(
            pull(&mut rx, u16::MAX),
            Ok(Some((0, (MAX_MESSAGE - 8 - 18) as u16)))
        );
        assert_eq!(pull(&mut rx, 200), Err(BodyReadError::InvalidMessageBudget));
    }

    #[test]
    fn removals_sync_and_withdrawals_clear_the_body_before_and_after_completion() {
        let removed = [0, 0x19, 0, 2, 0, 1, 0, 1].to_vec();
        let added = [0, 0x17, 0, 2, 0, 1, 0, 1].to_vec();
        let sync = uarp::message(Sent::Sync, 11, &[]);
        for stop in [
            removed,
            added,
            sync.clone(),
            wrap(&sync, 5),
            wrap(&uarp::message(Sent::Rescind, 20, &[0, 7]), 4),
            wrap(&uarp::message(Sent::Rescind, 20, &[0xff, 0xff]), 4),
        ] {
            for n in [8, 84] {
                let mut rx = Im4mReceiver::default();
                rx.receive_case(&offer(84), 1, 2);
                assert_eq!(pull(&mut rx, 242), Ok(Some((0, 84))));
                let stale = reply(0, 7, 0, 84, &vec![1; n]);
                rx.receive_case(&stale, 1, 2);
                rx.receive_case(&stop, 1, 2);
                assert_eq!(pull(&mut rx, 242), Ok(None));
                assert!(rx.take_body().is_none());
                rx.receive_case(&offer(84), 1, 2);
                rx.receive_case(&stale, 1, 2);
                assert_eq!(pull(&mut rx, 242), Ok(Some((0, 84))));
                assert!(rx.take_body().is_none());
            }
        }
    }
}

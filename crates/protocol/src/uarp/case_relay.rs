//! Serve range requests for a single case asset in memory. Selecting and
//! authenticating the case, making the offer and driving a transport belong
//! to the caller. The Linux and Android engines do not start a case transfer.

use super::{
    CASE, DATA_RESPONSE_FIELDS, HEADER_LEN, MAX_MESSAGE, Message, Received, UNKNOWN_ASSET,
};
use crate::superbinary::Package;

/// The package and asset ID must be the ones accepted by downstream 1.
/// Each request supplies its own offset, so a repeated pull returns the same
/// bytes. The parent and child sessions have separate message ID sequences.
pub struct CaseRelay<'a> {
    pub(super) package: &'a Package,
    pub(super) asset: u16,
    max_data: u16,
}

impl<'a> CaseRelay<'a> {
    /// `inner_mtu` includes the inner UARP header. The outer AACP-carried
    /// UARP message also needs room for the relay header and downstream ID.
    pub fn new(package: &'a Package, asset: u16, inner_mtu: u16) -> Option<Self> {
        let outer_capacity = MAX_MESSAGE - HEADER_LEN - 2;
        let capacity = usize::from(inner_mtu).min(outer_capacity);
        let max_data = capacity.checked_sub(HEADER_LEN + DATA_RESPONSE_FIELDS)?;
        (max_data > 0).then_some(Self {
            package,
            asset,
            max_data: u16::try_from(max_data).ok()?,
        })
    }

    /// A complete outer UARP message in, a complete outer UARP message out.
    /// Ignore direct messages and other endpoints, even for the same asset ID.
    pub fn data_reply(&self, packet: &[u8], inner_id: u16, outer_id: u16) -> Option<Vec<u8>> {
        let Received::Relayed {
            downstream: CASE,
            message,
        } = Received::parse(packet)?
        else {
            return None;
        };
        let Received::DataRequest {
            asset,
            offset,
            length,
        } = Received::parse(message)?
        else {
            return None;
        };
        let data = if asset == self.asset {
            self.package.read(offset, length.min(self.max_data))
        } else {
            None
        };
        let response = Message::DataResponse {
            status: if data.is_some() { 0 } else { UNKNOWN_ASSET },
            asset,
            offset,
            requested: length,
            data: data.unwrap_or_default(),
        }
        .encode(inner_id);
        Some(
            Message::Relay {
                downstream: CASE,
                message: &response,
            }
            .encode(outer_id),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::superbinary::tests::package;

    #[test]
    fn only_a_pull_from_the_case_gets_a_reply() {
        let package = package();
        let relay = CaseRelay::new(&package, 1, 242).unwrap();
        // Asset 1, offset 1, three bytes requested.
        let pull = [0, 6, 0, 8, 0, 1, 0, 1, 0, 0, 0, 1, 0, 3];
        let packet = |downstream| {
            Message::Relay {
                downstream,
                message: &pull,
            }
            .encode(10)
        };
        assert!(relay.data_reply(&pull, 11, 12).is_none());
        assert!(relay.data_reply(&packet(2), 11, 12).is_none());
        let reply = relay.data_reply(&packet(CASE), 11, 12).unwrap();
        let expected = Message::DataResponse {
            status: 0,
            asset: 1,
            offset: 1,
            requested: 3,
            data: &package.bytes()[1..4],
        }
        .encode(11);
        assert_eq!(
            reply,
            Message::Relay {
                downstream: CASE,
                message: &expected
            }
            .encode(12)
        );
    }

    #[test]
    fn both_message_budgets_leave_room_for_their_headers() {
        let package = package();
        assert!(CaseRelay::new(&package, 1, 18).is_none());
        assert_eq!(CaseRelay::new(&package, 1, 19).unwrap().max_data, 1);
        assert_eq!(CaseRelay::new(&package, 1, 242).unwrap().max_data, 224);
        assert_eq!(CaseRelay::new(&package, 1, u16::MAX).unwrap().max_data, 981);
    }
}

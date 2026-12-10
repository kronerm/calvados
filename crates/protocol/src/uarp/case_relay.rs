//! Serve range requests for a single case asset in memory. Selecting and
//! authenticating the case, making the offer and driving a transport belong
//! to the caller. The Linux and Android engines do not start a case transfer.

use super::{
    CASE, DATA_RESPONSE_FIELDS, HEADER_LEN, MAX_MESSAGE, Message, Received, UNKNOWN_ASSET,
};
use crate::superbinary::Package;
use std::{ops::Range, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeferredRange {
    pub asset: u16,
    pub offset: u32,
    pub length: u16,
}

impl std::fmt::Display for DeferredRange {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            out,
            "ROSE range {}+{} waits for the session's Rap ticket",
            self.offset, self.length
        )
    }
}

impl std::error::Error for DeferredRange {}

enum PackageStorage<'a> {
    Borrowed(&'a Package),
    Owned(Arc<Package>),
}

struct RoseGate {
    data: Range<u32>,
    prefix_end: u32,
    unlocked: bool,
}

/// The package and asset ID must be the ones accepted by downstream 1.
/// Each request supplies its own offset, so a repeated pull returns the same
/// bytes. The parent and child sessions have separate message ID sequences.
pub struct CaseRelay<'a> {
    package: PackageStorage<'a>,
    pub(super) asset: u16,
    max_data: u16,
    rose: Option<RoseGate>,
}

impl<'a> CaseRelay<'a> {
    /// `inner_mtu` includes the inner UARP header. The outer AACP-carried
    /// UARP message also needs room for the relay header and downstream ID.
    pub fn new(package: &'a Package, asset: u16, inner_mtu: u16) -> Option<Self> {
        Self::build(PackageStorage::Borrowed(package), asset, inner_mtu)
    }

    pub(super) fn owned(
        package: Arc<Package>,
        asset: u16,
        inner_mtu: u16,
    ) -> Option<CaseRelay<'static>> {
        CaseRelay::build(PackageStorage::Owned(package), asset, inner_mtu)
    }

    fn build(package: PackageStorage<'a>, asset: u16, inner_mtu: u16) -> Option<Self> {
        let outer_capacity = MAX_MESSAGE - HEADER_LEN - 2;
        let capacity = usize::from(inner_mtu).min(outer_capacity);
        let max_data = capacity.checked_sub(HEADER_LEN + DATA_RESPONSE_FIELDS)?;
        (max_data > 0).then_some(Self {
            package,
            asset,
            max_data: u16::try_from(max_data).ok()?,
            rose: None,
        })
    }

    pub(super) fn package(&self) -> &Package {
        match &self.package {
            PackageStorage::Borrowed(package) => package,
            PackageStorage::Owned(package) => package,
        }
    }

    /// Limit pre-ticket reads to a prefix of the original ROSE payload.
    /// A full-length prefix still requires the Rap response before staging.
    pub(super) fn gate_rose(&mut self, data: Range<u32>, prefix: u32) -> bool {
        let Some(prefix_end) = data.start.checked_add(prefix) else {
            return false;
        };
        if prefix == 0 || prefix_end > data.end {
            return false;
        }
        self.rose = Some(RoseGate {
            data,
            prefix_end,
            unlocked: false,
        });
        true
    }

    pub(super) fn unlock_rose(&mut self) {
        if let Some(rose) = &mut self.rose {
            rose.unlocked = true;
        }
    }

    pub(super) fn rose_unlocked(&self) -> bool {
        self.rose.as_ref().is_none_or(|rose| rose.unlocked)
    }

    pub(super) fn data_capacity(&self) -> u16 {
        self.max_data
    }

    /// A complete outer UARP message in, a complete outer UARP message out.
    /// Ignore direct messages and other endpoints, even for the same asset ID.
    pub fn data_reply(&self, packet: &[u8], inner_id: u16, outer_id: u16) -> Option<Vec<u8>> {
        self.data_reply_checked(packet, inner_id, outer_id)
            .ok()
            .flatten()
    }

    /// A range beyond the permitted stock ROSE prefix is an explicit hold,
    /// not an unknown asset or an implicit withdrawal. The caller decides
    /// whether to wait for a ticket or end the session.
    pub fn data_reply_checked(
        &self,
        packet: &[u8],
        inner_id: u16,
        outer_id: u16,
    ) -> Result<Option<Vec<u8>>, DeferredRange> {
        let Some(Received::Relayed {
            downstream: CASE,
            message,
        }) = Received::parse(packet)
        else {
            return Ok(None);
        };
        let Some(Received::DataRequest {
            asset,
            offset,
            length,
        }) = Received::parse(message)
        else {
            return Ok(None);
        };
        let mut allowed = length.min(self.max_data);
        if let Some(rose) = &self.rose
            && !rose.unlocked
            && asset == self.asset
        {
            if (rose.prefix_end..rose.data.end).contains(&offset) {
                return Err(DeferredRange {
                    asset,
                    offset,
                    length,
                });
            }
            // A short response is valid UARP. It prevents a request that
            // straddles a restricted prefix from receiving more ROSE data.
            if offset < rose.prefix_end {
                allowed = allowed.min(u16::try_from(rose.prefix_end - offset).unwrap_or(u16::MAX));
            }
        }
        let data = if asset == self.asset {
            self.package().read(offset, allowed)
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
        Ok(Some(
            Message::Relay {
                downstream: CASE,
                message: &response,
            }
            .encode(outer_id),
        ))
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

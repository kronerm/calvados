use nom::{IResult, Parser as _, bytes::complete::tag, multi::length_count, number::complete::u8};

use num_enum::TryFromPrimitive;

pub const OPCODE: u16 = 0x04;

#[derive(Debug, Clone, Copy, TryFromPrimitive)]
#[cfg_attr(test, derive(PartialEq, Eq))]
#[repr(u8)]
pub enum BatteryComponent {
    Right = 0x02,
    Left = 0x04,
    Case = 0x08,
}

#[derive(Debug, Clone, Copy, TryFromPrimitive)]
#[cfg_attr(test, derive(PartialEq, Eq))]
#[repr(u8)]
pub enum ChargingStatus {
    NotCharging = 0x00,
    Charging = 0x01,
    Discharging = 0x02,
    /// Component absent; its level is meaningless.
    Disconnected = 0x04,
}

/// A battery level in percent.
pub type Level = deranged::RangedU8<0, 100>;

#[derive(Debug, Clone, Copy)]
pub struct BatteryInfo {
    pub component: BatteryComponent,
    /// `None` out of range: `0xFF` came for a charging bud (Pro 3, 9B47).
    pub level: Option<Level>,
    /// `None` for an unrecognised status byte.
    pub status: Option<ChargingStatus>,
}

#[cfg(test)]
impl BatteryInfo {
    pub(crate) fn new(component: BatteryComponent, level: u8, status: ChargingStatus) -> Self {
        Self {
            component,
            level: level.try_into().ok(),
            status: Some(status),
        }
    }
}

/// `[component] 01 [level] [status] 01`; `None` for an unknown component.
fn entry(input: &[u8]) -> IResult<&[u8], Option<BatteryInfo>> {
    (u8, tag(&[0x01][..]), u8, u8, tag(&[0x01][..]))
        .map(|(component, _, level, status, _)| {
            Some(BatteryInfo {
                component: component.try_into().ok()?,
                level: level.try_into().ok(),
                status: status.try_into().ok(),
            })
        })
        .parse(input)
}

/// `[count] (entry) * count`
pub fn parse(input: &[u8]) -> IResult<&[u8], Vec<BatteryInfo>> {
    length_count(u8, entry)
        .map(|entries| entries.into_iter().flatten().collect())
        .parse(input)
}

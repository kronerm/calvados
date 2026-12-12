//! Read the paired device's Device Information on an established BlueZ link.

use anyhow::{Context, Result, ensure};
use bluer::{Device, UuidExt};
use protocol::firmware::Version;

mod att;

const DEVICE_INFORMATION: u16 = 0x180a;
const MODEL_NUMBER: u16 = 0x2a24;
const FIRMWARE_REVISION: u16 = 0x2a26;

#[derive(Debug)]
pub(super) struct Identity {
    pub model: String,
    pub firmware: String,
}

async fn check_peer(device: &Device) -> Result<()> {
    ensure!(
        device.is_paired().await? && device.is_connected().await?,
        "GATT peer must be paired and connected"
    );
    Ok(())
}

pub(super) async fn read(
    device: &Device,
    local: std::io::Result<bluer::Address>,
) -> Result<Identity> {
    check_peer(device).await?;
    // A paired Classic link can answer DIS while ServicesResolved stays
    // false. Give BlueZ a chance to finish first. Never retry a rejected
    // or ambiguous service read over another transport.
    let services = match tokio::time::timeout(std::time::Duration::from_secs(5), device.services())
        .await
    {
        Ok(result) => result?,
        Err(_) if !device.is_services_resolved().await? => {
            tracing::info!(target: "calvados::rap", "BlueZ services still unresolved, trying paired BR/EDR ATT");
            return att::read(device, local.context("AACP adapter unavailable")?).await;
        }
        Err(_) => anyhow::bail!("BlueZ service enumeration timed out"),
    };
    if services.is_empty() {
        tracing::info!(target: "calvados::rap", "BlueZ resolved no GATT services, reading DIS over BR/EDR ATT");
        return att::read(device, local.context("AACP adapter unavailable")?).await;
    }
    let mut information = None;
    for service in services {
        if service.uuid().await?.as_u16() == Some(DEVICE_INFORMATION) && service.primary().await? {
            ensure!(
                information.replace(service).is_none(),
                "multiple primary Device Information services"
            );
        }
    }
    let service = information.context("primary Device Information service missing")?;
    let (mut model, mut firmware) = (None, None);
    for characteristic in service.characteristics().await? {
        let (slot, name) = match characteristic.uuid().await?.as_u16() {
            Some(MODEL_NUMBER) => (&mut model, "Model Number"),
            Some(FIRMWARE_REVISION) => (&mut firmware, "Firmware Revision"),
            _ => continue,
        };
        ensure!(
            slot.replace(characteristic).is_none(),
            "multiple DIS {name} characteristics"
        );
    }
    let model = model.context("DIS Model Number missing")?;
    let firmware = firmware.context("DIS Firmware Revision missing")?;
    let model = model.read().await.context("reading DIS Model Number")?;
    let firmware = firmware
        .read()
        .await
        .context("reading DIS Firmware Revision")?;
    Identity::parse(&model, &firmware)
}

impl Identity {
    fn parse(model: &[u8], firmware: &[u8]) -> Result<Self> {
        let model = model.strip_suffix(&[0]).unwrap_or(model);
        ensure!(
            matches!(model, [b'A', digits @ ..] if digits.len() == 4 && digits.iter().all(u8::is_ascii_digit)),
            "invalid DIS Model Number"
        );
        let firmware = firmware.strip_suffix(&[0]).unwrap_or(firmware);
        let firmware = std::str::from_utf8(firmware).context("invalid DIS Firmware Revision")?;
        // Apple reports <major><minor>.<SourceVersion>.<BuildVersion> on DIS.
        let mut fields = firmware.split('.');
        ensure!(
            fields.clone().count() == 3
                && fields
                    .all(|field| !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit()))
                && Version::of_running(firmware).is_some(),
            "invalid DIS Firmware Revision"
        );
        Ok(Self {
            model: std::str::from_utf8(model)?.to_owned(),
            firmware: firmware.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_complete_strings_and_one_trailing_nul() {
        for (model, firmware) in [
            (&b"A3065"[..], &b"91.3431046004000000.29"[..]),
            (b"A3065\0", b"91.3431046004000000.29\0"),
        ] {
            let identity = Identity::parse(model, firmware).unwrap();
            assert_eq!(identity.model, "A3065");
            assert_eq!(identity.firmware, "91.3431046004000000.29");
        }
        assert!(Identity::parse(b"A3048", b"100.1.2").is_ok());
    }

    #[test]
    fn rejects_partial_malformed_or_ambiguous_values() {
        for model in [
            &b""[..],
            b"A306",
            b"A30650",
            b"a3065",
            b"A306x",
            b"A3065 ",
            b" A3065",
            b"A30\0",
            b"A3065\0\0",
            b"A3065\0A3064",
            b"A306\xff",
        ] {
            assert!(Identity::parse(model, b"91.1.2").is_err(), "{model:?}");
        }
        for firmware in [
            &b""[..],
            b"9B47",
            b"9.1.47",
            b"9.1.47.0",
            b"91",
            b"91.1",
            b"91..2",
            b"91.1.",
            b"91.1.2.3",
            b"91.+1.2",
            b"91.1.2x",
            b"91.1.2 ",
            b"91.1.2\0\0",
            b"91.1.2\0x",
            b"91.1.\xff",
            b"999999999999.1.2",
        ] {
            assert!(Identity::parse(b"A3065", firmware).is_err(), "{firmware:?}");
        }
    }
}

//! Apple's MobileAsset names the accessory firmware bundle and its image in
//! two property lists. The ZIP directory order is immaterial.
use std::io::{Cursor, Read, Seek};

use anyhow::{Context as _, Result, ensure};
use plist::Value;
use zip::{ZipArchive, result::ZipError};

const PLIST_LIMIT: u64 = 1 << 20;

fn member<R: Read + Seek>(zip: &mut ZipArchive<R>, path: &str, limit: u64) -> Result<Vec<u8>> {
    let file = zip.by_name(path)?;
    let size = file.size();
    ensure!(size <= limit, "{path} exceeds its size limit");
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(size + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 == size, "unexpected size for {path}");
    Ok(bytes)
}

pub(super) fn plist<R: Read + Seek>(zip: &mut ZipArchive<R>, path: &str) -> Result<Value> {
    let bytes = member(zip, path, PLIST_LIMIT)?;
    Ok(Value::from_reader(Cursor::new(bytes))?)
}

// Keep accepting packages without naming metadata. Only absence selects the historical
// name; malformed metadata and missing declared members remain errors.
fn info<R: Read + Seek>(zip: &mut ZipArchive<R>, path: &str) -> Result<plist::Dictionary> {
    match plist(zip, path) {
        Ok(value) => value
            .into_dictionary()
            .with_context(|| format!("invalid {path}")),
        Err(err) if matches!(err.downcast_ref::<ZipError>(), Some(ZipError::FileNotFound)) => {
            Ok(plist::Dictionary::new())
        }
        Err(err) => Err(err),
    }
}

fn filename<'a>(field: Option<&'a Value>, default: &'a str) -> Result<&'a str> {
    let Some(value) = field else {
        return Ok(default);
    };
    let name = value
        .as_string()
        .context("expected a firmware member name")?;
    ensure!(
        !matches!(name, "" | "." | "..") && !name.contains(['/', '\\', '\0']),
        "invalid firmware member name"
    );
    Ok(name)
}

pub(super) fn bundle_path<R: Read + Seek>(zip: &mut ZipArchive<R>) -> Result<String> {
    let outer = info(zip, "Info.plist")?;
    let properties = outer
        .get("MobileAssetProperties")
        .map(|value| {
            value
                .as_dictionary()
                .context("invalid MobileAssetProperties")
        })
        .transpose()?;
    let bundle = filename(
        properties.and_then(|fields| fields.get("FirmwareBundle")),
        "Firmware.acsw",
    )?;
    Ok(format!("AssetData/{bundle}"))
}

pub(super) fn image<R: Read + Seek>(zip: &mut ZipArchive<R>) -> Result<Vec<u8>> {
    let bundle = bundle_path(zip)?;
    let inner = info(zip, &format!("{bundle}/Info.plist"))?;
    let name = filename(inner.get("FirmwareImageFile"), "firmware.uarp")?;
    member(zip, &format!("{bundle}/{name}"), super::DOWNLOAD_LIMIT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::{SimpleFileOptions, ZipWriter};

    fn zip(entries: &[(&str, &[u8])]) -> ZipArchive<Cursor<Vec<u8>>> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (path, data) in entries {
            writer
                .start_file(*path, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(data).unwrap();
        }
        ZipArchive::new(writer.finish().unwrap()).unwrap()
    }

    #[test]
    fn follows_both_bundle_declarations_over_the_legacy_path() {
        let outer = br#"<plist><dict><key>MobileAssetProperties</key><dict><key>FirmwareBundle</key><string>AirPods.acsw</string></dict></dict></plist>"#;
        let info = |name| {
            format!(
                "<plist><dict><key>FirmwareImageFile</key><string>{name}</string></dict></plist>"
            )
        };
        let archive = |name| {
            zip(&[
                ("AssetData/Firmware.acsw/firmware.uarp", b"legacy"),
                ("AssetData/AirPods.acsw/stock.bin", b"declared"),
                ("AssetData/AirPods.acsw/Info.plist", info(name).as_bytes()),
                ("Info.plist", outer),
            ])
        };
        assert_eq!(image(&mut archive("stock.bin")).unwrap(), b"declared");
        for name in ["missing", "../Firmware.acsw/firmware.uarp", ""] {
            assert!(image(&mut archive(name)).is_err());
        }
        let mut legacy = zip(&[("AssetData/Firmware.acsw/firmware.uarp", b"legacy")]);
        assert_eq!(image(&mut legacy).unwrap(), b"legacy");
    }
}

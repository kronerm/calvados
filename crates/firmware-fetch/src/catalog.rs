//! Apple's firmware catalog: where each model's is, and its current release.

use protocol::firmware::{ExactVersion, Release};

/// Models of one product: the catalog serves some and refuses others (403),
/// and the served ones carry the same build. Served first.
const PRODUCTS: &[&[&str]] = &[
    // AirPods Pro 2 (USB-C): right bud, case, left bud (403).
    &["A3048", "A2968", "A3047"],
    // AirPods Pro 3 buds: A3063's catalog returns 403. The case has a separate asset.
    &["A3064", "A3063"],
];

/// The models to ask the catalog for, in order, for pods reporting `model`
/// (the primary bud's): its product's, or just itself when unknown.
pub fn models(model: &str) -> Vec<String> {
    // A3065 shares the A3064 catalog. Hardware support remains unverified.
    if model == "A3065" {
        return vec!["A3064".to_owned()];
    }
    PRODUCTS
        .iter()
        .find(|models| models.contains(&model))
        .map_or_else(
            || vec![model.to_owned()],
            |models| models.iter().map(|&m| m.to_owned()).collect(),
        )
}

pub fn url(model: &str) -> String {
    format!(
        "https://mesu.apple.com/assets/com_apple_MobileAsset_UARP_{model}/com_apple_MobileAsset_UARP_{model}.xml"
    )
}

/// The newest release among the catalog's assets.
pub fn parse(xml: &[u8]) -> Option<Release> {
    let catalog = plist::Value::from_reader_xml(xml).ok()?;
    catalog
        .as_dictionary()?
        .get("Assets")?
        .as_array()?
        .iter()
        .filter_map(asset_release)
        .max_by_key(|release| release.version)
}

fn asset_release(asset: &plist::Value) -> Option<Release> {
    let fields = asset.as_dictionary()?;
    let text = |key| fields.get(key)?.as_string();
    let number = |key| fields.get(key)?.as_unsigned_integer();
    let build = text("Build")?;
    let major = number("FirmwareVersionMajor")?.try_into().ok()?;
    let minor = number("FirmwareVersionMinor")?;
    let release = number("FirmwareVersionRelease")?.try_into().ok()?;
    let version = match u32::try_from(minor) {
        Ok(minor) => ExactVersion {
            major,
            minor,
            release,
        },
        Err(_) if text("DeviceName") == Some("A3064") && release == 0 => {
            pro_3_version(major, build)?
        }
        Err(_) => return None,
    };
    Some(Release {
        version,
        build: build.to_owned(),
        package: text("__BaseURL")
            .zip(text("__RelativePath"))
            .map(|(base, path)| format!("{base}{path}")),
        // A malformed digest must not silently turn into an unchecked download.
        archive_sha256: match fields.get("_Measurement-SHA256") {
            Some(value) => Some(value.as_data()?.try_into().ok()?),
            None => None,
        },
        id: None,
    })
}

/// A3064's catalog encodes 9.1 as 91 and puts a source version in the minor
/// field. The build supplies the release number only if its train agrees
/// with the packed version (91 and 9B47 give 9.1.47).
fn pro_3_version(packed: u32, build: &str) -> Option<ExactVersion> {
    let major = packed / 10;
    let minor = packed % 10;
    let train = char::from(b'A' + minor as u8);
    let release = build.strip_prefix(&format!("{major}{train}"))?;
    if !release.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(ExactVersion {
        major,
        minor,
        release: release.parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use protocol::firmware::Firmware;

    use super::*;

    #[test]
    fn a_product_asks_its_served_models_first() {
        assert_eq!(models("A3047"), ["A3048", "A2968", "A3047"]);
        assert_eq!(models("A3063"), ["A3064", "A3063"]);
        assert_eq!(models("A3064"), models("A3063"));
        assert_eq!(models("A3065"), ["A3064"]);
        assert_eq!(models("A3122"), ["A3122"]);
        assert_eq!(models("A9999"), ["A9999"]);
        assert_eq!(
            url("A3048"),
            "https://mesu.apple.com/assets/com_apple_MobileAsset_UARP_A3048/com_apple_MobileAsset_UARP_A3048.xml"
        );
    }

    #[test]
    fn pro_3_catalog_uses_the_build_for_the_release_number() {
        // Fields used from the A3064 9B47 asset, with a placeholder download URL.
        let xml = r#"<plist version="1.0"><dict><key>Assets</key><array><dict>
            <key>DeviceName</key><string>A3064</string>
            <key>_Measurement-SHA256</key><data>y/4agmOPvJpS8PBUtzC7wVj88QdFpoyw3HBWIu0emyo=</data>
            <key>Build</key><string>9B47</string>
            <key>FirmwareVersionMajor</key><integer>91</integer>
            <key>FirmwareVersionMinor</key><integer>3431000029700000</integer>
            <key>FirmwareVersionRelease</key><integer>0</integer>
            <key>__BaseURL</key><string>https://example.invalid/</string>
            <key>__RelativePath</key><string>A3064.zip</string>
            </dict></array></dict></plist>"#;
        let latest = parse(xml.as_bytes()).unwrap();
        assert_eq!(
            hex::encode(latest.archive_sha256.unwrap()),
            "cbfe1a82638fbc9a52f0f054b730bbc158fcf10745a68cb0dc705622ed1e9b2a"
        );
        assert!(
            parse(
                xml.replace("y/4agmOPvJpS8PBUtzC7wVj88QdFpoyw3HBWIu0emyo=", "AA==")
                    .as_bytes()
            )
            .is_none()
        );
        assert_eq!(latest.to_string(), "9.1.47 (9B47)");
        assert_eq!(
            latest.package.as_deref(),
            Some("https://example.invalid/A3064.zip")
        );
        let running = Firmware {
            reported: Some("81.2675000075000000.6589".into()),
            ..Firmware::default()
        };
        assert!(latest.is_newer_than(&running));
        for invalid in ["9A47", "9B47a", "9B", "9B+47", "9B4294967296"] {
            assert!(parse(xml.replace("9B47", invalid).as_bytes()).is_none());
        }
        assert!(parse(xml.replace("A3064", "A3048").as_bytes()).is_none());
    }

    #[test]
    fn the_catalog_names_the_current_release() {
        // Trimmed from A3048's, Oct 27 2026.
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>AssetType</key>
	<string>com.apple.MobileAsset.UARP.A3048</string>
	<key>Assets</key>
	<array>
		<dict>
			<key>Build</key>
			<string>9A348</string>
			<key>DeviceName</key>
			<string>A3048</string>
			<key>FirmwareVersionBuild</key>
			<integer>0</integer>
			<key>FirmwareVersionMajor</key>
			<integer>9</integer>
			<key>FirmwareVersionMinor</key>
			<integer>0</integer>
			<key>FirmwareVersionRelease</key>
			<integer>348</integer>
			<key>_IsZipStreamable</key>
			<true/>
			<key>__BaseURL</key>
			<string>https://updates.cdn-apple.com/MobileAssets2026/patches/082-16653/28D7B0C9-CA9C-4B3C-A8EE-41715E2763E6/</string>
			<key>__RelativePath</key>
			<string>com_apple_MobileAsset_UARP_A3048/5d0896d881bbc7e321f89b4ada11b31cf8b5569c.zip</string>
			<key>_Measurement</key>
			<data>
			H8K8Ux39hMcp8/BfHdUxejV7SV8=
			</data>
		</dict>
	</array>
</dict>
</plist>"#;
        let release = parse(xml).unwrap();
        assert_eq!(release.to_string(), "9.0.348 (9A348)");
        assert_eq!(
            release.package.as_deref(),
            Some(
                "https://updates.cdn-apple.com/MobileAssets2026/patches/082-16653/28D7B0C9-CA9C-4B3C-A8EE-41715E2763E6/com_apple_MobileAsset_UARP_A3048/5d0896d881bbc7e321f89b4ada11b31cf8b5569c.zip"
            )
        );
        let reported = |raw: &str| Firmware {
            reported: Some(raw.into()),
            ..Firmware::default()
        };
        assert!(release.is_newer_than(&reported("71.2256000021000000.6663")));
        assert!(!release.is_newer_than(&reported("90.3431000025000000.6807")));
        assert!(parse(b"<html>Forbidden</html>").is_none());
        assert!(
            parse(br#"<plist version="1.0"><dict><key>Assets</key><array/></dict></plist>"#)
                .is_none()
        );
    }
}

//! Apple's firmware catalog: where each model's is, and its current release.

use protocol::firmware::{Asset, ExactVersion, Release, Version};

/// Models of one product: the catalog serves some and refuses others (403),
/// and the served ones carry the same build. Served first.
const PRODUCTS: &[&[&str]] = &[
    // AirPods Pro 2 (USB-C): right bud, case, left bud (403).
    &["A3048", "A2968", "A3047"],
    // AirPods Pro 3's buds: A3063 gets a 403 (PR #2).
    &["A3064", "A3063"],
];

/// The models to ask the catalog for, in order, for pods reporting `model`
/// (the primary bud's): its product's, or just itself when unknown.
pub fn models(model: &str) -> Vec<String> {
    // A3065 shares the Pro 3 catalog. Only the lookup has been checked.
    let model = if model == "A3065" { "A3064" } else { model };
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

/// The newest of the catalog's `Assets` (an XML plist; there's one).
pub fn parse(xml: &[u8], model: &str) -> Option<Release> {
    let catalog = plist::Value::from_reader_xml(xml).ok()?;
    catalog
        .as_dictionary()?
        .get("Assets")?
        .as_array()?
        .iter()
        .filter_map(|asset| {
            let asset = asset.as_dictionary()?;
            let number = |key| asset.get(key)?.as_unsigned_integer();
            let text = |key| asset.get(key)?.as_string();
            if text("DeviceName")? != model {
                return None;
            }
            let sha256 = match asset.get("_Measurement-SHA256") {
                Some(value) => Some(value.as_data()?.try_into().ok()?),
                None => None,
            };
            let build = text("Build")?;
            let major = number("FirmwareVersionMajor")?;
            // The Pro 3 buds' catalog has the pods' own form instead (9B47:
            // major 91, a source version as the minor, release 0): then
            // the build names the release, if it agrees with that major.
            let version = match u32::try_from(number("FirmwareVersionMinor")?) {
                Ok(minor) => ExactVersion {
                    major: major.try_into().ok()?,
                    minor,
                    release: number("FirmwareVersionRelease")?.try_into().ok()?,
                },
                Err(_) => ExactVersion::of_build(build).filter(|version| {
                    Version::of_running(&major.to_string()) == Some(version.major_minor())
                })?,
            };
            Some(Release {
                package: text("__BaseURL")
                    .zip(text("__RelativePath"))
                    .map(|(base, path)| Asset {
                        model: model.to_owned(),
                        url: format!("{base}{path}"),
                        sha256,
                    }),
                version,
                build: build.to_owned(),
                id: None,
            })
        })
        .max_by_key(|release| release.version)
}

#[cfg(test)]
mod tests {
    use protocol::firmware::Firmware;

    use super::*;

    #[test]
    fn a_product_asks_its_served_models_first() {
        assert_eq!(models("A3065"), models("A3064"));
        assert_eq!(models("A3047"), ["A3048", "A2968", "A3047"]);
        assert_eq!(models("A3063"), ["A3064", "A3063"]);
        assert_eq!(models("A9999"), ["A9999"]);
        assert_eq!(
            url("A3048"),
            "https://mesu.apple.com/assets/com_apple_MobileAsset_UARP_A3048/com_apple_MobileAsset_UARP_A3048.xml"
        );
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
        assert!(parse(xml, "A3064").is_none());
        let release = parse(xml, "A3048").unwrap();
        assert_eq!(release.to_string(), "9.0.348 (9A348)");
        assert_eq!(release.package.as_ref().unwrap().sha256, None);
        let short = std::str::from_utf8(xml)
            .unwrap()
            .replace("_Measurement", "_Measurement-SHA256");
        assert!(parse(short.as_bytes(), "A3048").is_none());
        let measured = short.replace(
            "H8K8Ux39hMcp8/BfHdUxejV7SV8=",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        );
        assert_eq!(
            parse(measured.as_bytes(), "A3048")
                .unwrap()
                .package
                .unwrap()
                .sha256,
            Some([0; 32])
        );
        assert_eq!(
            release.package.as_ref().map(|asset| asset.url.as_str()),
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
        // A3064's (AirPods Pro 3), Dec 2026: the fields used.
        let pro_3 = |build: &str| {
            parse(
                format!(
                    r#"<plist version="1.0"><dict><key>Assets</key><array><dict>
                    <key>Build</key><string>{build}</string>
                    <key>DeviceName</key><string>A3064</string>
                    <key>FirmwareVersionMajor</key><integer>91</integer>
                    <key>FirmwareVersionMinor</key><integer>3431000029700000</integer>
                    <key>FirmwareVersionRelease</key><integer>0</integer>
                    </dict></array></dict></plist>"#
                )
                .as_bytes(),
                "A3064",
            )
        };
        let release = pro_3("9B47").unwrap();
        assert_eq!(release.to_string(), "9.1.47 (9B47)");
        assert!(release.is_newer_than(&reported("81.2675000075000000.6589")));
        assert!(!release.is_newer_than(&reported("91.3431046004000000.29")));
        assert!(
            ["9A47", "9B", "B47", "9B+47", "9b47"]
                .into_iter()
                .all(|build| pro_3(build).is_none()),
            "a build that isn't 9.1's"
        );
        assert!(parse(b"<html>Forbidden</html>", "A3048").is_none());
        assert!(
            parse(
                br#"<plist version="1.0"><dict><key>Assets</key><array/></dict></plist>"#,
                "A3048"
            )
            .is_none()
        );
    }
}

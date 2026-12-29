//! Apple's firmware catalog and the release's package, shared by both
//! platforms (`protocol` stays sans-IO): [`Catalog`] remembers what each
//! product's last check found and when, [`Client`] does the blocking
//! requests, on whatever thread the platform runs them.

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use protocol::firmware::{Asset, BuildId, Release};
use protocol::superbinary::Package;
use sha2::{Digest as _, Sha256};

mod catalog;
mod rap;
pub use rap::ticket;

const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const TIMEOUT: Duration = Duration::from_secs(30);
/// For the package: 11 MB zipped for 9A348.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const DOWNLOAD_LIMIT: u64 = 256 * 1024 * 1024;

/// The checks so far, by product (its models, as asked); owned by the
/// platform's loop.
#[derive(Default)]
pub struct Catalog {
    checked: HashMap<Vec<String>, Checked>,
}

struct Checked {
    at: Instant,
    /// Kept from an earlier check when the latest one failed.
    release: Option<Release>,
}

impl Catalog {
    /// The models to ask for (with [`Client::release`]) when `model`'s
    /// product wasn't checked within a day; counted as checked from `now`.
    pub fn due(&mut self, model: &str, now: Instant) -> Option<Vec<String>> {
        let models = catalog::models(model);
        match self.checked.get_mut(&models) {
            Some(checked) if now.duration_since(checked.at) < CHECK_INTERVAL => return None,
            Some(checked) => checked.at = now,
            None => {
                let checked = Checked {
                    at: now,
                    release: None,
                };
                self.checked.insert(models.clone(), checked);
            }
        }
        Some(models)
    }

    /// A check's result; `None` keeps what an earlier one found.
    pub fn found(&mut self, models: Vec<String>, release: Option<Release>) {
        if let Some(checked) = self.checked.get_mut(&models) {
            checked.release = release.or(checked.release.take());
        }
    }

    pub fn latest(&self, model: &str) -> Option<&Release> {
        self.checked.get(&catalog::models(model))?.release.as_ref()
    }
}

/// Blocking HTTPS (rustls, ring, bundled roots); cheap to clone into a
/// worker thread.
#[derive(Clone)]
pub struct Client(ureq::Agent);

impl Default for Client {
    fn default() -> Self {
        Self(
            ureq::Agent::config_builder()
                .timeout_global(Some(TIMEOUT))
                .build()
                .into(),
        )
    }
}

impl Client {
    /// The current release from the first of `models` the catalog answers
    /// for (it refuses some).
    pub fn release(&self, models: &[String]) -> Option<Release> {
        for model in models {
            match self.release_of(model) {
                Ok(Some(release)) => {
                    tracing::info!(%model, %release, "firmware catalog");
                    return Some(release);
                }
                Ok(None) => tracing::info!(%model, "firmware catalog: no release in the answer"),
                Err(e) => tracing::info!(%model, "firmware catalog: {e:#}"),
            }
        }
        tracing::info!(?models, "firmware catalog: no answer");
        None
    }

    fn release_of(&self, model: &str) -> Result<Option<Release>, ureq::Error> {
        let body = self
            .0
            .get(catalog::url(model))
            .call()?
            .body_mut()
            .read_to_vec()?;
        Ok(catalog::parse(&body, model).map(|mut release| {
            release.id = release.package.as_ref().and_then(|asset| {
                self.build_id(&asset.url)
                    .inspect_err(|e| tracing::info!(%model, "the package's build: {e:#}"))
                    .ok()
            });
            release
        }))
    }

    /// The package's build from its `version.plist`, read with range
    /// requests: the zip's directory and that file, a few KB of 11 MB.
    fn build_id(&self, url: &str) -> anyhow::Result<BuildId> {
        let length = self
            .0
            .head(url)
            .call()?
            .headers()
            .get("content-length")
            .and_then(|length| length.to_str().ok()?.parse().ok())
            .context("no length")?;
        let zip = Ranges {
            agent: &self.0,
            url,
            length,
            at: 0,
            start: 0,
            bytes: Vec::new(),
        };
        let mut archive = zip::ZipArchive::new(zip)?;
        let (_, bundle) = bundle(&mut archive)?;
        let plist = info(&mut archive, &format!("{bundle}/version.plist"))?;
        let text = |key| plist.get(key)?.as_string();
        let (source, build) = text("SourceVersion")
            .zip(text("BuildVersion"))
            .context("no SourceVersion or BuildVersion")?;
        Ok(BuildId::new(source, build))
    }

    /// `release`'s package from [`Self::package`], logged; `None` when it
    /// couldn't be had.
    pub fn fetch(&self, release: &Release, cache: Option<&Path>) -> Option<Package> {
        cache
            .context("no cache directory")
            .and_then(|cache| self.package(release, cache))
            .inspect(|package| tracing::info!(?package, "firmware package ready"))
            .inspect_err(|e| tracing::warn!(%release, "firmware package: {e:#}"))
            .ok()
    }

    /// Only for an explicit case update. The case and buds use the same
    /// build name but different archives.
    pub fn fetch_case(&self, buds: &Release, cache: Option<&Path>) -> Option<Package> {
        let case = self.release(&["A3122".into()])?;
        let asset = case.package.as_ref()?;
        if asset.model != "A3122"
            || asset.sha256.is_none()
            || case.build != buds.build
            || case.version != buds.version
        {
            tracing::warn!("no matching A3122 package");
            return None;
        }
        self.fetch(&case, cache)
    }

    /// Cache the whole zip by its catalog digest. Both generations of buds
    /// and the Pro 3 case have a 9B47 with a different image.
    fn package(&self, release: &Release, cache: &Path) -> anyhow::Result<Package> {
        let asset = release
            .package
            .as_ref()
            .context("the catalog names no package")?;
        let path = asset
            .sha256
            .map(|hash| cache.join(format!("{}.zip", hex::encode(hash))));
        if let Some(path) = &path
            && let Ok(zip) = std::fs::read(path)
            && let Ok(package) = checked(&zip, asset, release)
        {
            tracing::info!(path = %path.display(), "firmware package from the cache");
            return Ok(package);
        }
        let url = &asset.url;
        tracing::info!(%url, "downloading the firmware package");
        let zip = self
            .0
            .get(url)
            .config()
            .timeout_global(Some(DOWNLOAD_TIMEOUT))
            .build()
            .call()?
            .body_mut()
            .with_config()
            .limit(DOWNLOAD_LIMIT)
            .read_to_vec()?;
        let package = checked(&zip, asset, release)?;
        if let Some(path) = path
            && let Err(e) = store(&path, &zip)
        {
            tracing::warn!(path = %path.display(), "caching the firmware package: {e}");
        }
        Ok(package)
    }
}

/// A remote file read with HTTP range requests.
struct Ranges<'a> {
    agent: &'a ureq::Agent,
    url: &'a str,
    length: u64,
    at: u64,
    start: u64,
    bytes: Vec<u8>,
}

impl Read for Ranges<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.at >= self.length || buf.is_empty() {
            return Ok(0);
        }
        // The directory and both plists usually fit in one read at the end.
        // Keep it across the zip reader's seeks.
        if !(self.start..self.start + self.bytes.len() as u64).contains(&self.at) {
            const WINDOW: u64 = 4096;
            let start = self.at.min(self.length.saturating_sub(WINDOW));
            let end = start.saturating_add(WINDOW).min(self.length) - 1;
            let mut response = self
                .agent
                .get(self.url)
                .header("Range", &format!("bytes={start}-{end}"))
                .call()
                .map_err(io::Error::other)?;
            let range = format!("bytes {start}-{end}/{}", self.length);
            if response.status() != 206
                || response
                    .headers()
                    .get("content-range")
                    .is_none_or(|s| !s.as_bytes().eq_ignore_ascii_case(range.as_bytes()))
            {
                return Err(io::Error::other("wrong range for the firmware zip"));
            }
            let length = end - start + 1;
            let bytes = response
                .body_mut()
                .with_config()
                .limit(length + 1) // leave room for the EOF check
                .read_to_vec()
                .map_err(io::Error::other)?;
            if bytes.len() as u64 != length {
                return Err(io::Error::other("wrong range length for the firmware zip"));
            }
            self.start = start;
            self.bytes = bytes;
        }
        let read = (&self.bytes[(self.at - self.start) as usize..]).read(buf)?;
        self.at += read as u64;
        Ok(read)
    }
}

impl Seek for Ranges<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let at = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(by) => self.length.checked_add_signed(by),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
        };
        self.at = at.ok_or_else(|| io::Error::other("seek out of range"))?;
        Ok(self.at)
    }
}

fn info<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    path: &str,
) -> anyhow::Result<plist::Dictionary> {
    let bytes = member(zip, path, 1 << 20)?;
    plist::Value::from_reader(io::Cursor::new(bytes))?
        .into_dictionary()
        .context("expected a property list")
}

fn member<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    path: &str,
    limit: u64,
) -> anyhow::Result<Vec<u8>> {
    let file = zip.by_name(path)?;
    let size = file.size();
    anyhow::ensure!(size <= limit, "firmware member too large");
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(size + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 == size, "wrong firmware member size");
    Ok(bytes)
}

fn name<'a>(info: &'a plist::Dictionary, key: &str) -> anyhow::Result<&'a str> {
    info.get(key)
        .and_then(plist::Value::as_string)
        .filter(|s| !matches!(*s, "" | "." | "..") && !s.contains(['/', '\\', '\0']))
        .context("invalid firmware member name")
}

fn bundle<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
) -> anyhow::Result<(plist::Dictionary, String)> {
    let outer = info(zip, "Info.plist")?;
    let fields = outer
        .get("MobileAssetProperties")
        .and_then(plist::Value::as_dictionary)
        .context("missing MobileAssetProperties")?;
    let path = format!("AssetData/{}", name(fields, "FirmwareBundle")?);
    Ok((outer, path))
}

fn checked(zip: &[u8], asset: &Asset, release: &Release) -> anyhow::Result<Package> {
    if let Some(hash) = asset.sha256 {
        anyhow::ensure!(
            Sha256::digest(zip).as_slice() == hash,
            "wrong archive digest"
        );
    }
    let mut archive = zip::ZipArchive::new(io::Cursor::new(zip))?;
    let (outer, bundle) = bundle(&mut archive)?;
    let fields = outer["MobileAssetProperties"]
        .as_dictionary()
        .context("no asset")?;
    let inner = info(&mut archive, &format!("{bundle}/Info.plist"))?;
    let model = &asset.model;
    anyhow::ensure!(
        name(&outer, "CFBundleIdentifier")? == format!("com.apple.MobileAsset.UARP.{model}")
            && name(fields, "DeviceName")? == model
            && name(fields, "Build")? == release.build
            && name(&inner, "CFBundleIdentifier")?
                == format!("com.apple.accessory.updater.payload.{model}"),
        "wrong firmware bundle"
    );
    let image = name(&inner, "FirmwareImageFile")?;
    let bytes = member(&mut archive, &format!("{bundle}/{image}"), DOWNLOAD_LIMIT)?;
    let package = Package::from_asset(bytes, asset)?;
    anyhow::ensure!(
        package.version() == release.version,
        "the package is {}, not {}",
        package.version(),
        release.version
    );
    Ok(package)
}

/// Written aside, then renamed: never a half package under the name.
fn store(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let partial = path.with_extension("part");
    path.parent().map_or(Ok(()), std::fs::create_dir_all)?;
    std::fs::write(&partial, bytes)?;
    std::fs::rename(&partial, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Against Apple's servers: `cargo test -p firmware-fetch -- --ignored`.
    #[test]
    #[ignore]
    fn the_live_release_names_its_build() {
        let release = Client::default().release(&["A3048".into()]).unwrap();
        let id = release.id.clone().expect("read from version.plist");
        println!("{release}: {id:?}");
    }

    #[test]
    fn a_product_is_checked_once_a_day() {
        let mut catalog = Catalog::default();
        let now = Instant::now();
        let models = catalog.due("A3047", now).unwrap();
        assert_eq!(models, ["A3048", "A2968", "A3047"]);
        // Same product, other model.
        assert!(
            catalog
                .due("A3048", now + Duration::from_secs(60))
                .is_none()
        );
        assert!(catalog.latest("A3048").is_none());
        assert!(catalog.due("A3048", now + CHECK_INTERVAL).is_some());
    }
}

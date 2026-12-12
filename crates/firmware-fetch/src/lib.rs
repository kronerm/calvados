//! Apple's firmware catalog and the release's package, shared by both
//! platforms (`protocol` stays sans-IO): [`Catalog`] remembers what each
//! product's last check found and when, [`Client`] does the blocking
//! requests, on whatever thread the platform runs them.

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use protocol::firmware::{BuildId, Release};
use protocol::superbinary::Package;
use sha2::{Digest as _, Sha256};

mod archive;
mod catalog;
mod rap;
pub use rap::{RapReplay, build_rap_reply, read_rap_ticket, replay_rap_reply};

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
        Ok(catalog::parse(&body).map(|mut release| {
            release.id = release.package.as_deref().and_then(|url| {
                self.build_id(url)
                    .inspect_err(|e| tracing::info!(%url, "the package's build: {e:#}"))
                    .ok()
            });
            release
        }))
    }

    /// Read the ZIP directory and the plists needed to identify the build.
    /// The range cache lasts only for this lookup. Installation still checks
    /// the complete archive against the catalog digest when available.
    fn build_id(&self, url: &str) -> anyhow::Result<BuildId> {
        let length = self
            .0
            .head(url)
            .call()?
            .headers()
            .get("content-length")
            .and_then(|length| length.to_str().ok()?.parse().ok())
            .context("no length")?;
        let zip = Ranges::new(length, |start, end| {
            let response = self
                .0
                .get(url)
                .header("Range", &format!("bytes={start}-{}", end - 1))
                .call()?;
            partial(response, start, end, length)
        });
        let mut archive = zip::ZipArchive::new(zip)?;
        let bundle = archive::bundle_path(&mut archive)?;
        let plist = archive::plist(&mut archive, &format!("{bundle}/version.plist"))?;
        let text = |key| plist.as_dictionary()?.get(key)?.as_string();
        let (source, build) = text("SourceVersion")
            .zip(text("BuildVersion"))
            .context("no SourceVersion or BuildVersion")?;
        Ok(BuildId::new(source, build))
    }

    /// Fetch or read the release's package from the cache. Returns `None` if
    /// the download, archive verification or SuperBinary validation fails.
    pub fn fetch(&self, release: &Release, cache: Option<&Path>) -> Option<Package> {
        cache
            .context("no cache directory")
            .and_then(|cache| self.package(release, cache))
            .inspect(|package| tracing::info!(?package, "firmware package ready"))
            .inspect_err(|e| tracing::warn!(%release, "firmware package: {e:#}"))
            .ok()
    }

    /// Reuse only a ZIP whose full hash matches this catalog entry.
    fn package(&self, release: &Release, cache: &Path) -> anyhow::Result<Package> {
        let path = release
            .archive_sha256
            .map(|digest| cache.join(format!("{}.zip", hex::encode(digest))));
        if let Some(path) = &path
            && let Ok(zip) = std::fs::read(path)
            && let Ok(package) = checked_zip(&zip, release)
        {
            tracing::info!(path = %path.display(), "firmware package from the cache");
            return Ok(package);
        }
        let url = release
            .package
            .as_deref()
            .context("the catalog names no package")?;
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
        let package = checked_zip(&zip, release)?;
        if let Some(path) = path
            && let Err(e) = store(&path, &zip)
        {
            tracing::warn!(path = %path.display(), "caching the firmware package: {e}");
        }
        Ok(package)
    }
}

/// Verify the server returned the requested half-open range before caching it.
fn partial(
    mut response: ureq::http::Response<ureq::Body>,
    start: u64,
    end: u64,
    length: u64,
) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(response.status() == 206, "expected a partial response");
    let expected = format!("bytes {start}-{}/{length}", end - 1);
    let range = response
        .headers()
        .get("Content-Range")
        .context("missing Content-Range")?;
    anyhow::ensure!(
        range.as_bytes().eq_ignore_ascii_case(expected.as_bytes()),
        "unexpected Content-Range"
    );
    // Reserve one byte for the EOF check. ureq errors on the read after its limit.
    Ok(response
        .body_mut()
        .with_config()
        .limit(end - start + 1)
        .read_to_vec()?)
}

/// The ZIP reader seeks repeatedly within the central directory. Keep a
/// window across seeks, aligned to EOF for the directory and nearby plists.
struct Ranges<F> {
    fetch: F,
    length: u64,
    at: u64,
    start: u64,
    bytes: Vec<u8>,
}

impl<F> Ranges<F> {
    fn new(length: u64, fetch: F) -> Self {
        Self {
            fetch,
            length,
            at: 0,
            start: 0,
            bytes: Vec::new(),
        }
    }
}

impl<F: FnMut(u64, u64) -> anyhow::Result<Vec<u8>>> Read for Ranges<F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.at >= self.length || buf.is_empty() {
            return Ok(0);
        }
        if !(self.start..self.start + self.bytes.len() as u64).contains(&self.at) {
            const WINDOW: u64 = 4096;
            let start = self.at.min(self.length.saturating_sub(WINDOW));
            let end = self.length.min(start + WINDOW);
            let bytes = (self.fetch)(start, end).map_err(io::Error::other)?;
            if bytes.len() as u64 != end - start {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "incorrect range length",
                ));
            }
            self.start = start;
            self.bytes = bytes;
        }
        let offset = (self.at - self.start) as usize;
        let read = (&self.bytes[offset..]).read(buf)?;
        self.at += read as u64;
        Ok(read)
    }
}

impl<F> Seek for Ranges<F> {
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

/// Open the exact Apple case archive used in the A3122 9B47 hardware study.
/// The A3064 manifest names the same product and release. Verify the catalog
/// measurement before trusting ZIP sizes or payload metadata.
pub fn a3122_9b47_archive(path: &Path) -> anyhow::Result<Package> {
    verified_archive(
        path,
        12_531_641,
        "3ad0de779ca60540795e96388d29193ff7963be3f24b832d2cb711b2a5046201",
    )
}

/// The corresponding original A3064 9B47 archive is used only to hold the
/// primary earbud's link while the separate A3122 transfer runs.
pub fn a3064_9b47_archive(path: &Path) -> anyhow::Result<Package> {
    verified_archive(
        path,
        12_531_705,
        "cbfe1a82638fbc9a52f0f054b730bbc158fcf10745a68cb0dc705622ed1e9b2a",
    )
}

fn verified_archive(path: &Path, size: u64, measurement: &str) -> anyhow::Result<Package> {
    use sha2::{Digest, Sha256};

    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(size + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 == size && format!("{:x}", Sha256::digest(&bytes)) == measurement,
        "archive does not match Apple's 9B47 catalog measurement"
    );
    Ok(Package::parse(unzip(&bytes)?)?)
}

/// `bytes` as `release`'s package, checked.
fn checked(bytes: Vec<u8>, release: &Release) -> anyhow::Result<Package> {
    let package = Package::parse(bytes)?;
    anyhow::ensure!(
        package.version() == release.version,
        "the package is {}, not {}",
        package.version(),
        release.version
    );
    Ok(package)
}

fn checked_zip(zip: &[u8], release: &Release) -> anyhow::Result<Package> {
    if let Some(expected) = release.archive_sha256 {
        let actual: [u8; 32] = Sha256::digest(zip).into();
        anyhow::ensure!(actual == expected, "ZIP differs from the catalog");
    }
    checked(unzip(zip)?, release)
}

fn unzip(zip: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip))?;
    archive::image(&mut archive)
}

/// Concurrent downloads each get a private temporary file. Readers see a
/// complete archive even if one of the writers exits early.
fn store(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let directory = path.parent().expect("cache file has a parent");
    std::fs::create_dir_all(directory)?;
    let mut partial = tempfile::NamedTempFile::new_in(directory)?;
    partial.write_all(bytes)?;
    partial.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_matching_partial_response_can_fill_the_window() {
        let reply = |status: u16, range: &str| {
            ureq::http::Response::builder()
                .status(status)
                .header("Content-Range", range)
                .body(ureq::Body::builder().data(b"abcd".to_vec()))
                .unwrap()
        };
        let read = |response| partial(response, 4, 8, 8);
        assert_eq!(read(reply(206, "bytes 4-7/8")).unwrap(), b"abcd");
        assert!(read(reply(200, "bytes 4-7/8")).is_err());
        assert!(read(reply(206, "bytes 0-3/8")).is_err());
        assert!(read(reply(206, "bytes 4-7/9")).is_err());
    }

    #[test]
    fn zip_seeks_reuse_the_tail_and_can_read_earlier_members() {
        let data = (0..10000).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        let mut requests = Vec::new();
        let mut reader = Ranges::new(data.len() as u64, |start, end| {
            requests.push((start, end));
            Ok(data[start as usize..end as usize].to_vec())
        });
        let mut buf = [0; 32];
        for at in [9950, 9000, 8032, 0, 4090] {
            reader.seek(SeekFrom::Start(at)).unwrap();
            reader.read_exact(&mut buf).unwrap();
            assert_eq!(buf, data[at as usize..at as usize + buf.len()]);
        }
        reader.seek(SeekFrom::End(0)).unwrap();
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
        assert_eq!(requests, [(5904, 10000), (0, 4096), (4096, 8192)]);
    }

    #[test]
    fn a_short_range_is_not_cached() {
        let mut first = true;
        let mut reader = Ranges::new(4, |start, end| {
            assert_eq!((start, end), (0, 4));
            Ok(if std::mem::take(&mut first) {
                vec![1]
            } else {
                vec![2; 4]
            })
        });
        let mut buf = [0; 4];
        assert_eq!(
            reader.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        reader.read_exact(&mut buf).unwrap();
        assert_eq!(buf, [2; 4]);
    }

    #[test]
    fn checks_the_catalog_digest_before_opening_the_zip() {
        let bytes = b"invalid ZIP";
        let mut release = Release {
            build: "9B47".into(),
            version: "9.1.47".parse().unwrap(),
            package: None,
            id: None,
            archive_sha256: Some([0; 32]),
        };
        assert_eq!(
            checked_zip(bytes, &release).unwrap_err().to_string(),
            "ZIP differs from the catalog"
        );
        release.archive_sha256 = Some(Sha256::digest(bytes).into());
        // A matching digest reaches the ZIP reader, which rejects this fixture.
        assert!(
            checked_zip(bytes, &release)
                .unwrap_err()
                .is::<zip::result::ZipError>()
        );
    }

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

//! One selected Bluetooth connection for the A3122 diagnostic or the explicit
//! stock case update. The signer has no handle to BlueZ or the AACP socket.
use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use protocol::aacp::{BatteryInfo, Bud, ChargingStatus, Packet};
use protocol::engine::{Effect, Engine};
use protocol::firmware::{ExactVersion, Version};
use protocol::superbinary::Package;
use protocol::uarp::{
    self,
    case_apply::{ApplyResponse, CaseApply},
    case_transfer::{CaseTransfer, Im4mOffer, Phase, validated_rap_range},
};
use protocol::update::Refusal;
use serde_json::{Value, json};

use crate::gatt_identity::{self, Identity};
use crate::rose_trace::{Direction, Observer, sent_uarp};

const MODEL_WAIT: Duration = Duration::from_secs(2);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const APPLY_TIMEOUT: Duration = Duration::from_secs(30);
const SIGN_KEEPALIVE: Duration = Duration::from_secs(5);
const TRANSFER_LOG_STEP: u64 = 256 * 1024;
const MAX_RESPONSE: usize = 1 << 20;
const MAX_DATAGRAM: usize = 16 * 1024;

/// A one-shot local diagnostic. The real challenge includes device identifiers,
/// so the path must be explicit and the new file accessible only to its owner.
fn capture_im4m_challenge(path: &Path, body: &[u8]) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "capture path is not absolute",
        ));
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(body)?;
    file.sync_all()
}

fn signer_failure_stage(code: u8) -> Option<&'static str> {
    match code {
        b'C' => Some("IM4M capture"),
        b'P' => Some("IM4M parameter parsing"),
        b'B' => Some("Rap request construction"),
        b'T' => Some("Apple TSS request"),
        b'V' => Some("Rap response validation"),
        _ => None,
    }
}

pub(super) struct Config {
    pub peer: bluer::Address,
    update_case: bool,
    archive: PathBuf,
    buds: Option<Package>,
    package: Arc<Package>,
    worker: PathBuf,
    builder: PathBuf,
    descriptor: [u8; 30],
    rose: std::ops::Range<u32>,
    /// One explicit firmware attempt per daemon invocation, even if the case
    /// reattaches before its running version changes.
    attempted: AtomicBool,
}

impl Config {
    pub fn new(peer: bluer::Address, archive: &Path) -> Result<Self> {
        Self::with_mode(peer, archive, None, false)
    }

    pub fn new_case_update(peer: bluer::Address, archive: &Path, buds: &Path) -> Result<Self> {
        let buds = firmware_fetch::a3064_9b47_archive(buds)?;
        Self::with_mode(peer, archive, Some(buds), true)
    }

    fn with_mode(
        peer: bluer::Address,
        archive: &Path,
        buds: Option<Package>,
        update_case: bool,
    ) -> Result<Self> {
        let rap = helper_dir()?;
        let archive = archive.canonicalize()?;
        let package = firmware_fetch::a3122_9b47_archive(&archive)?;
        let descriptor = package.offer(0).encode(0)[6..].try_into()?;
        let rose =
            validated_rap_range(&package).context("unsupported case personalization layout")?;
        Ok(Self {
            peer,
            update_case,
            archive,
            buds,
            package: Arc::new(package),
            worker: rap.join("daemon_signer.py"),
            builder: rap.join("rose-builder"),
            descriptor,
            rose,
            attempted: AtomicBool::new(false),
        })
    }

    pub fn selects(&self, address: bluer::Address, paired: bool) -> bool {
        paired && self.peer == address
    }

    pub fn updates_case(&self) -> bool {
        self.update_case
    }

    /// Cancel this daemon invocation even when the selected link is down.
    pub fn cancel_update(&self) {
        self.attempted.store(true, Ordering::Release);
    }
}

fn helper_dir() -> Result<PathBuf> {
    let executable = std::env::current_exe()?;
    let prefix = executable
        .parent()
        .and_then(Path::parent)
        .context("calvados executable is not in a bin directory")?;
    Ok(prefix.join("lib/calvados/rap"))
}

pub(super) fn check_runtime() -> Result<()> {
    let worker = helper_dir()?.join("daemon_signer.py");
    let (mut child, _socket) = spawn_worker(&worker, ["--check-runtime"])
        .context("starting the isolated Python case signing helper")?;
    let status = child.wait()?;
    if !status.success() {
        let failed = match status.code() {
            Some(3) => "installed Apple root certificate",
            Some(4) => "curl with HTTPS support",
            Some(5) => "rose-builder or its shared libraries",
            _ => "isolated Python helpers or controller authentication",
        };
        anyhow::bail!("case signing preflight failed: {failed} ({status})");
    }
    Ok(())
}

fn spawn_worker(
    worker: &Path,
    args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>,
) -> Result<(Child, UnixDatagram)> {
    let mut fds = [-1; 2];
    // SAFETY: socketpair writes exactly two new descriptors on success.
    let rc = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: each endpoint is owned once; the process APIs below preserve
    // close-on-exec for everything except the child's designated stdin.
    let (socket, input) = unsafe {
        (
            UnixDatagram::from_raw_fd(fds[0]),
            OwnedFd::from_raw_fd(fds[1]),
        )
    };
    socket.set_nonblocking(true)?;
    let child = Command::new("/usr/bin/python3")
        .args(["-I", "-B"])
        .arg(worker)
        .args(args)
        .env_clear()
        .process_group(0)
        .stdin(Stdio::from(input))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok((child, socket))
}

struct Worker {
    child: Child,
    socket: UnixDatagram,
    response: Option<(usize, Vec<u8>)>,
    ready_response: Option<Vec<u8>>,
    failure_stage: Option<&'static str>,
}

impl Worker {
    fn new(config: &Config, parent: u16) -> Result<Self> {
        let (child, socket) = spawn_worker(
            &config.worker,
            [
                config.archive.as_os_str(),
                parent.to_string().as_ref(),
                config.builder.as_os_str(),
            ],
        )?;
        Ok(Self {
            child,
            socket,
            response: None,
            ready_response: None,
            failure_stage: None,
        })
    }

    fn send(&self, event: Value, bytes: &[u8]) -> Result<()> {
        ensure!(bytes.len() <= 7_000, "oversized case message");
        let record = serde_json::to_vec(&json!({"event":event, "wire":hex::encode(bytes)}))?;
        ensure!(record.len() <= 16_384, "oversized worker message");
        ensure!(
            self.socket.send(&record)? == record.len(),
            "short worker write"
        );
        Ok(())
    }

    fn result(&mut self) -> Result<Option<Vec<u8>>> {
        if let Some(response) = self.ready_response.take() {
            return Ok(Some(response));
        }
        let mut buf = [0; MAX_DATAGRAM + 1];
        loop {
            let len = match self.socket.recv(&mut buf) {
                Ok(0) => anyhow::bail!("signer closed before complete response"),
                Ok(len) => len,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e.into()),
            };
            ensure!(len <= MAX_DATAGRAM, "oversized signer record");
            let (kind, chunk) = buf[..len].split_first().context("empty signer record")?;
            match (*kind, &mut self.response) {
                (b'F', _) if chunk.is_empty() => anyhow::bail!("signer refused"),
                (b'F', _) if chunk.len() == 1 => {
                    let stage =
                        signer_failure_stage(chunk[0]).context("unknown signer failure stage")?;
                    self.failure_stage = Some(stage);
                    anyhow::bail!("signer refused during {stage}");
                }
                (b'R', slot @ None) if chunk.len() >= 5 => {
                    let total = u32::from_be_bytes(chunk[..4].try_into()?) as usize;
                    let first = &chunk[4..];
                    ensure!(
                        0 < total
                            && total <= MAX_RESPONSE
                            && !first.is_empty()
                            && first.len() <= total,
                        "invalid signer response length"
                    );
                    *slot = Some((total, first.to_vec()));
                }
                (b'C', Some((total, received))) if !chunk.is_empty() => {
                    ensure!(
                        received.len() + chunk.len() <= *total,
                        "signer response overflow"
                    );
                    received.extend_from_slice(chunk);
                }
                _ => anyhow::bail!("invalid signer response record"),
            }
            if self
                .response
                .as_ref()
                .is_some_and(|(total, bytes)| bytes.len() == *total)
            {
                return Ok(self.response.take().map(|(_, bytes)| bytes));
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Only this owner reaps the child, so its PID cannot have been reused.
        // Include any outstanding curl or native-builder subprocess.
        unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Order {
    Im4mFirst,
    RoseDataFirst,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    TssResponse,
    TicketOffered,
    Refused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Completion {
    Transfer(Phase),
    TicketRejected(u16),
    WrongCaseModel,
    Apply(ApplyResponse),
    ApplyUnconfirmed,
    NoUpgrade(ExactVersion),
}

// A read may straddle a payload boundary. Use the actual returned count
// when attributing an observed response to ROSE.
fn overlaps_rose(offset: u32, length: u16, rose: &std::ops::Range<u32>) -> bool {
    length > 0 && offset < rose.end && u64::from(offset) + u64::from(length) > u64::from(rose.start)
}

struct Transfer {
    parent: u16,
    descriptor: [u8; 30],
    descriptor_echoed: bool,
    first_range_logged: bool,
    bytes_sent: u64,
    served: BTreeMap<u64, u64>,
    next_report: u64,
    asset: Option<u16>,
    rose_sent: bool,
    order: Option<Order>,
    deadline: Instant,
    last_keepalive: Instant,
    worker: Option<Worker>,
}

#[derive(Clone, Copy, Default)]
enum CaseModel {
    #[default]
    NotQueried,
    Pending(Instant),
    Confirmed,
    Unavailable,
    Rejected,
}

impl CaseModel {
    fn response(success: bool, value: &[u8]) -> Self {
        if !success {
            return Self::Unavailable;
        }
        let value = value.strip_suffix(&[0]).unwrap_or(value);
        if !value.iter().all(|byte| matches!(byte, b' '..=b'~')) {
            return Self::Rejected;
        }
        let name = std::str::from_utf8(value).expect("ASCII model name").trim();
        if name == "A3122" {
            return Self::Confirmed;
        }
        // Tag 2 is a display name on some firmware. These names do not
        // distinguish a case model; an explicit different identity does.
        match name.to_ascii_lowercase().as_str() {
            ""
            | "unknown"
            | "unavailable"
            | "not available"
            | "n/a"
            | "case"
            | "charging case"
            | "airpods"
            | "airpods charging case"
            | "airpods pro"
            | "airpods pro 3"
            | "airpods pro case"
            | "airpods pro charging case"
            | "airpods pro 3 case"
            | "airpods pro 3 charging case" => Self::Unavailable,
            _ => Self::Rejected,
        }
    }

    fn permits_update(self, now: Instant) -> bool {
        match self {
            Self::Confirmed | Self::Unavailable => true,
            Self::Pending(until) => now >= until,
            Self::NotQueried | Self::Rejected => false,
        }
    }
}

#[derive(Clone, Copy)]
enum StaleRoute {
    Primary,
    Case,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HoldWait {
    PrimaryRole,
    DeviceInformation,
    PrimaryVersion,
    RevisionMismatch,
    Refused(Refusal),
}

impl std::fmt::Display for HoldWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PrimaryRole => f.write_str("waiting for the AACP primary earbud role"),
            Self::DeviceInformation => {
                f.write_str("waiting for the earbud model in AACP Device Information (0x1D)")
            }
            Self::PrimaryVersion => {
                f.write_str("waiting for the primary's active UARP version (tag 5)")
            }
            Self::RevisionMismatch => {
                f.write_str("GATT revision disagrees with the primary's firmware")
            }
            Self::Refused(Refusal::WrongModel) => {
                f.write_str("the reported primary model is unsupported for the A3122 relay")
            }
            Self::Refused(reason) => std::fmt::Display::fmt(reason, f),
        }
    }
}

// Only the case reported discharging when USB-C was unplugged. A
// disconnected entry can hold a cached percentage, even at 100%.
fn power_warning(case: Option<BatteryInfo>) -> Option<&'static str> {
    match case
        .filter(|info| info.level <= 100)
        .and_then(|info| info.status)
    {
        Some(ChargingStatus::Charging) => None,
        Some(ChargingStatus::Discharging) => Some("case last reported discharging"),
        Some(ChargingStatus::NotCharging) => Some("case last reported not charging"),
        _ => Some("case power status unavailable"),
    }
}

type DisRead = futures_util::future::BoxFuture<'static, Result<Identity>>;

#[derive(Default)]
enum DisLookup {
    #[default]
    Idle,
    Reading(DisRead),
    Ready(Identity),
    Unavailable,
}

pub(super) struct RapBridge {
    config: Arc<Config>,
    observer: Observer,
    primary: Option<Bud>,
    // The engine keeps the last model for display across short reconnects.
    // A hold needs a model reported on this link by the current primary.
    primary_model_reported: bool,
    native_revision: Option<String>,
    dis: DisLookup,
    model: CaseModel,
    version_queried: bool,
    transfer: Option<Transfer>,
    case: Option<CaseTransfer<'static>>,
    challenge: Option<(Im4mOffer, Vec<u8>)>,
    apply: CaseApply,
    case_running: Option<ExactVersion>,
    hold_started: bool,
    last_hold_wait: Option<HoldWait>,
    hold_acknowledged: bool,
    stale_route: Option<StaleRoute>,
    terminal: Option<Completion>,
    abort_pending: bool,
}

impl RapBridge {
    pub fn new(config: Arc<Config>) -> Self {
        Self {
            config,
            observer: Observer::default(),
            primary: None,
            primary_model_reported: false,
            native_revision: None,
            dis: DisLookup::Idle,
            model: CaseModel::NotQueried,
            version_queried: false,
            transfer: None,
            case: None,
            challenge: None,
            apply: CaseApply::default(),
            case_running: None,
            hold_started: false,
            last_hold_wait: None,
            hold_acknowledged: false,
            stale_route: None,
            terminal: None,
            abort_pending: false,
        }
    }

    #[cfg(test)]
    pub(super) fn for_test(archive: PathBuf, worker: PathBuf, builder: PathBuf) -> Self {
        let mut config = Config::new(bluer::Address([1; 6]), &archive).unwrap();
        config.worker = worker;
        config.builder = builder;
        Self::new(Arc::new(config))
    }

    /// Owned by this route: disconnect, a role change or native identification
    /// drops the in-flight read. BlueZ can take time to resolve its services.
    pub fn gatt_read(
        &mut self,
        device: &bluer::Device,
        stream: &bluer::l2cap::SeqPacket,
    ) -> Option<&mut DisRead> {
        if !self.config.update_case
            || self.primary.is_none()
            || self.primary_model_reported
            || self.hold_started
            || self.config.attempted.load(Ordering::Acquire)
        {
            return None;
        }
        if matches!(self.dis, DisLookup::Idle) {
            let device = device.clone();
            let local = stream.as_ref().local_addr().map(|addr| addr.addr);
            self.dis = DisLookup::Reading(Box::pin(async move {
                tokio::time::timeout(Duration::from_secs(30), gatt_identity::read(&device, local))
                    .await
                    .context("GATT identity read timed out")?
            }));
        }
        match &mut self.dis {
            DisLookup::Reading(future) => Some(future),
            _ => None,
        }
    }

    pub fn accept_gatt_identity(&mut self, result: Result<Identity>) {
        if self.primary.is_none() || self.primary_model_reported {
            return;
        }
        self.dis = match result {
            Ok(id) => {
                tracing::info!(target: "calvados::rap", model = %id.model, revision = %id.firmware, "read paired earbud Device Information over GATT");
                DisLookup::Ready(id)
            }
            Err(error) => {
                tracing::info!(target: "calvados::rap", %error, "GATT identity unavailable; waiting for AACP Device Information (0x1D)");
                DisLookup::Unavailable
            }
        };
    }

    /// Retire the GATT-authorized offer if the primary later contradicts it.
    /// Discard frames queued for it earlier in the same datagram before cancel.
    pub fn rejects_gatt_hold(&mut self, packet: &Packet) -> bool {
        let DisLookup::Ready(id) = &self.dis else {
            return false;
        };
        if !self.hold_started {
            return false;
        }
        let conflicts = match packet {
            Packet::DeviceInformation(info) => {
                info.model.as_ref().is_some_and(|m| m != &id.model)
                    || info.firmware.as_ref().is_some_and(|v| v != &id.firmware)
            }
            Packet::Uarp(bytes) => uarp::active_version_reply(bytes).is_some_and(|version| {
                Version::of_running(&id.firmware) != Some(version.major_minor())
            }),
            _ => false,
        };
        if conflicts {
            tracing::warn!(target: "calvados::rap", "primary identification conflicts with GATT; cancelling the case session");
            self.config.cancel_update();
            self.stale_route = Some(StaleRoute::Primary);
            self.dis = DisLookup::Unavailable;
        }
        conflicts
    }

    /// Begin the bounded hold with the A3064 package verified at startup.
    pub fn maybe_start_hold(&mut self, engine: &mut Engine, now: Instant) -> Vec<Effect> {
        if !self.config.update_case
            || self.config.attempted.load(Ordering::Acquire)
            || self.hold_started
        {
            return Vec::new();
        }
        let Some(package) = self.config.buds.as_ref() else {
            return Vec::new();
        };
        let Some(side) = self.primary else {
            return self.wait_for_hold(HoldWait::PrimaryRole);
        };
        let start = if self.primary_model_reported {
            engine.start_case_relay_hold(package, now)
        } else if let DisLookup::Ready(id) = &self.dis {
            if self
                .native_revision
                .as_ref()
                .is_some_and(|native| native != &id.firmware)
            {
                return self.wait_for_hold(HoldWait::RevisionMismatch);
            }
            if engine.relay_primary_version().is_none() {
                self.wait_for_hold(HoldWait::PrimaryVersion);
                return engine.request_relay_primary_version(now);
            }
            let Some(train) = Version::of_running(&id.firmware) else {
                return self.wait_for_hold(HoldWait::RevisionMismatch);
            };
            match engine.start_gatt_case_relay_hold(package, &id.model, train, now) {
                Err(Refusal::VersionUnknown) => {
                    return self.wait_for_hold(HoldWait::RevisionMismatch);
                }
                result => result,
            }
        } else {
            return self.wait_for_hold(HoldWait::DeviceInformation);
        };
        match start {
            Ok(effects) => {
                self.hold_started = true;
                if let Some(reason) = power_warning(engine.state().battery.case) {
                    tracing::warn!(target: "calvados::rap", reason, "check USB-C power before closing the case");
                }
                let (model, source) = match &self.dis {
                    DisLookup::Ready(id) if !self.primary_model_reported => {
                        (Some(id.model.as_str()), "GATT DIS + primary UARP")
                    }
                    _ => (engine.state().firmware.model.as_deref(), "AACP"),
                };
                tracing::info!(
                    target: "calvados::rap",
                    ?side, model, source, package = "A3064",
                    "earbud link hold offered, waiting for the primary's acknowledgement"
                );
                effects
            }
            Err(reason) => self.wait_for_hold(HoldWait::Refused(reason)),
        }
    }

    fn wait_for_hold(&mut self, wait: HoldWait) -> Vec<Effect> {
        if self.last_hold_wait != Some(wait) {
            tracing::info!(target: "calvados::rap", reason = %wait, "waiting to start the primary earbud hold");
            self.last_hold_wait = Some(wait);
        }
        Vec::new()
    }

    pub fn note_hold_status(&mut self, ready: bool) {
        if self.hold_acknowledged && !ready {
            self.hold_acknowledged = false;
            if self.case.is_some() {
                self.invalidate_case_frames();
                self.fail_active();
                tracing::info!(target: "calvados::rap", "earbud hold ended before the case transfer completed");
            } else {
                self.end();
            }
            return;
        }
        if self.hold_started && !self.hold_acknowledged && ready {
            self.hold_acknowledged = true;
            tracing::info!(target: "calvados::rap", "earbud hold accepted and capped, case may now be closed");
        }
    }

    #[cfg(test)]
    pub(super) fn for_update_test(archive: PathBuf, worker: PathBuf, builder: PathBuf) -> Self {
        let mut config = Config::with_mode(bluer::Address([1; 6]), &archive, None, true).unwrap();
        config.worker = worker;
        config.builder = builder;
        let mut bridge = Self::new(Arc::new(config));
        // The virtual primary starts with an accepted hold. Engine and Updater
        // cover construction and limits of the actual A3064 hold separately.
        bridge.hold_started = true;
        bridge.hold_acknowledged = true;
        bridge
    }

    pub fn active(&self) -> bool {
        self.transfer.is_some() || self.abort_pending || self.awaiting_case_offer()
    }

    fn awaiting_case_offer(&self) -> bool {
        self.config.update_case
            && self.hold_acknowledged
            && self.case.is_none()
            && self.case_running.is_some()
            && !self.config.attempted.load(Ordering::Acquire)
            && !matches!(self.model, CaseModel::NotQueried | CaseModel::Rejected)
    }

    pub fn take_terminal(&mut self) -> Option<Completion> {
        self.terminal.take()
    }

    fn invalidate_case_frames(&mut self) {
        self.stale_route.get_or_insert(StaleRoute::Case);
    }

    /// Drop earlier replies for a route invalidated later in the same datagram.
    pub fn discard_stale(&mut self, queued: &mut Vec<Effect>) {
        let Some(stale) = self.stale_route.take() else {
            return;
        };
        queued.retain(|effect| {
            let Effect::Send(frame) = effect else {
                return true;
            };
            let Some(message) = sent_uarp(frame) else {
                return true;
            };
            match stale {
                StaleRoute::Primary => false,
                StaleRoute::Case => {
                    !matches!(
                        uarp::Received::parse(message),
                        Some(uarp::Received::Relayed {
                            downstream: uarp::CASE,
                            ..
                        })
                    ) && !matches!(message, [0, 0x18, 0, 2, _, _, 0, 1])
                }
            }
        });
    }

    /// Withdraw this controller's uncompleted case offer on the live relay.
    /// The caller sends these frames before withdrawing the separate bud hold.
    pub fn abort(&mut self, mut next_outer_id: impl FnMut() -> Option<u16>) -> Vec<Vec<u8>> {
        if self.apply.awaiting_response() {
            // Once Apply was sent, a rescind cannot make its outcome known.
            self.end();
            return Vec::new();
        }
        let frame = self
            .case
            .as_mut()
            .and_then(|case| next_outer_id().and_then(|id| case.rescind(id)))
            .map(|message| uarp::frame(&message));
        self.end();
        frame.into_iter().collect()
    }

    pub fn end(&mut self) {
        if self.config.update_case
            && let Some(case) = self.case.as_ref()
        {
            let outcome = if self.apply.awaiting_response() {
                tracing::warn!(target: "calvados::rap", "A3122 Apply response not observed; installed version remains unknown");
                Completion::ApplyUnconfirmed
            } else {
                let phase = match case.phase() {
                    Phase::Staged => Phase::Staged,
                    Phase::Rejected(flags) => Phase::Rejected(flags),
                    _ => Phase::Interrupted,
                };
                Completion::Transfer(phase)
            };
            self.terminal.get_or_insert(outcome);
        }
        self.transfer = None;
        self.case = None;
        self.challenge = None;
        self.apply = CaseApply::default();
        self.case_running = None;
        self.abort_pending = false;
        self.model = CaseModel::NotQueried;
        self.version_queried = false;
        self.observer = Observer::default();
    }

    fn fail_active(&mut self) {
        if self.apply.awaiting_response() {
            self.end();
            return;
        }
        if self.config.update_case && self.case.is_some() {
            // A live route can still receive a stock-parent rescind on the
            // next loop tick. Keep it until the controller has sent that.
            self.transfer = None;
            self.challenge = None;
            self.model = CaseModel::NotQueried;
            self.version_queried = false;
            self.observer = Observer::default();
            self.abort_pending = true;
        } else {
            self.end();
        }
    }

    /// Handle one packet from this selected AACP connection. Returned frames
    /// use the owner's outer UARP sequence and must be sent on the same link.
    pub fn receive(
        &mut self,
        packet: &Packet,
        mut next_outer_id: impl FnMut() -> Option<u16>,
    ) -> Vec<Vec<u8>> {
        match packet {
            Packet::DeviceInformation(info) => {
                if let Some(revision) = &info.firmware {
                    self.native_revision = Some(revision.clone());
                }
                if info.model.is_some() {
                    self.primary_model_reported = true;
                    if !self.hold_started {
                        self.dis = DisLookup::Idle;
                    }
                }
                Vec::new()
            }
            Packet::PrimaryBud(role) => {
                // The active bit also toggles while the same bud holds the
                // role. The engine tracks the bud identity across that toggle.
                let primary = Some(role.bud);
                if self.primary != primary {
                    tracing::info!(target: "calvados::rap", previous = ?self.primary, current = ?primary, "selected primary identity changed");
                    self.stale_route = Some(StaleRoute::Primary);
                    self.end();
                    // The initial model and role reports can arrive in either order.
                    if self.primary.is_some() {
                        self.primary_model_reported = false;
                        self.native_revision = None;
                        self.dis = DisLookup::Idle;
                        self.hold_started = false;
                    }
                    self.primary = primary;
                    self.last_hold_wait = None;
                    self.hold_acknowledged = false;
                }
                Vec::new()
            }
            Packet::Uarp(bytes) => {
                let parsed = uarp::Received::parse(bytes);
                // Topology changes apply even during cancellation or Apply.
                let route_control = match parsed {
                    Some(
                        uarp::Received::Other { kind: 0 | 0x19 }
                        | uarp::Received::DownstreamAdded { .. },
                    ) => true,
                    Some(uarp::Received::Relayed {
                        downstream: uarp::CASE,
                        message,
                    }) => matches!(
                        uarp::Received::parse(message),
                        Some(uarp::Received::Other { kind: 0 })
                    ),
                    _ => false,
                };
                if route_control {
                    self.observe(Direction::Rx, bytes);
                    return Vec::new();
                }
                if self.abort_pending {
                    return Vec::new();
                }
                if self
                    .transfer
                    .as_ref()
                    .is_some_and(|flow| Instant::now() >= flow.deadline)
                {
                    self.fail_active();
                    return Vec::new();
                }
                let message = match parsed {
                    Some(uarp::Received::Relayed {
                        downstream: uarp::CASE,
                        message,
                    }) => Some(message),
                    _ => None,
                };
                if message.is_some_and(|inner| inner.starts_with(&4u16.to_be_bytes())) {
                    // Information replies also arrive during signing and Apply.
                    // A late model answer can still retire the route.
                    self.observe(Direction::Rx, bytes);
                    return self.case_offer(next_outer_id).into_iter().collect();
                }
                let relayed_case = message.is_some();
                if relayed_case && let Some(response) = self.apply.receive(bytes) {
                    // A 0x0B needs no outgoing message ID. Do not lose its
                    // result when the relay has already stopped allocating IDs.
                    self.terminal = Some(Completion::Apply(response));
                    self.end();
                    return Vec::new();
                }
                let had_case = self.case.is_some();
                let mut frames = Vec::new();
                let mut terminal = None;
                let mut abort_requested = false;
                if relayed_case
                    && let Some(case) = self.case.as_mut()
                    && let Some(outer_id) = next_outer_id()
                {
                    let previous = (case.phase(), case.rap_reply_phase());
                    match case.receive_checked(bytes, outer_id) {
                        Ok(Some(reply)) => frames.push(uarp::frame(&reply)),
                        Ok(None) => {}
                        Err(range) => tracing::info!(
                            target: "calvados::rap", ?range,
                            "ROSE range deferred until a Rap ticket is staged"
                        ),
                    }
                    if let Some(Phase::Rejected(flags)) = case.rap_reply_phase() {
                        // The case rejected the ticket. Keep its processing ACK
                        // ahead of the parent rescind and drop earlier queued data.
                        self.invalidate_case_frames();
                        self.terminal = Some(Completion::TicketRejected(flags));
                        frames.extend(self.abort(&mut next_outer_id));
                        return frames;
                    }
                    if previous != (case.phase(), case.rap_reply_phase())
                        && let Some(flow) = self.transfer.as_mut()
                    {
                        flow.deadline = Instant::now() + IDLE_TIMEOUT;
                    }
                    // The case may offer MTIC before it pulls the stock
                    // asset. Preserve ACK-before-read ordering on one link.
                    if case.auxiliary_ready()
                        && let Some(id) = next_outer_id()
                        && let Some(request) = case.next_auxiliary_message(id)
                    {
                        frames.push(uarp::frame(&request));
                    }
                    if let Some(challenge) = case.take_im4m_body() {
                        if self.config.update_case
                            && let Some(path) = std::env::var_os("CALVADOS_RAP_CAPTURE")
                            && let Err(error) =
                                capture_im4m_challenge(Path::new(&path), &challenge.1)
                        {
                            tracing::warn!(
                                target: "calvados::rap", kind = ?error.kind(),
                                "private IM4M diagnostic capture unavailable"
                            );
                        }
                        self.challenge = Some(challenge);
                        if let Some(flow) = self.transfer.as_mut() {
                            flow.last_keepalive = Instant::now();
                            flow.deadline = Instant::now() + IDLE_TIMEOUT;
                        }
                        tracing::info!(target: "calvados::rap", "complete IM4M challenge received");
                    } else if case.pending_im4m().is_some()
                        && self.challenge.is_none()
                        && let Some(id) = next_outer_id()
                    {
                        match case.request_im4m_range(id) {
                            Ok(Some(request)) => {
                                // Only an accepted offer or a validated chunk releases the next read.
                                if let Some(flow) = self.transfer.as_mut() {
                                    flow.deadline = Instant::now() + IDLE_TIMEOUT;
                                }
                                frames.push(uarp::frame(&request));
                            }
                            Ok(None) => {}
                            Err(_) => abort_requested = true,
                        }
                    }
                    if self.apply.awaiting_response() && !case.connected() {
                        terminal = Some(Completion::ApplyUnconfirmed);
                    } else {
                        terminal = match case.phase() {
                            Phase::Staged if !self.apply.started() => {
                                // The preceding parent ProcessingAck is already
                                // first in `frames`; Apply follows on this link.
                                match next_outer_id()
                                    .and_then(|id| case.apply_staged(&mut self.apply, id))
                                {
                                    Some(request) => {
                                        frames.push(uarp::frame(&request));
                                        tracing::info!(target: "calvados::rap", "A3122 Apply Staged Assets queued after parent ProcessingAck");
                                        None
                                    }
                                    None => Some(Completion::Transfer(Phase::Staged)),
                                }
                            }
                            phase @ (Phase::Rejected(_) | Phase::Interrupted) => {
                                Some(Completion::Transfer(phase))
                            }
                            _ => None,
                        };
                    }
                }
                if abort_requested {
                    frames.extend(self.abort(&mut next_outer_id));
                    return frames;
                }
                if let Some(outcome) = terminal {
                    // Replies precede terminal cleanup on this same link.
                    self.terminal = Some(outcome);
                    self.end();
                    return frames;
                }
                if relayed_case && self.apply.started() {
                    // The signer observer is finished at parent Staged; only
                    // the one Apply response or a route reset matters now.
                    return frames;
                }
                self.observe(Direction::Rx, bytes);
                if self.abort_pending {
                    return Vec::new();
                }
                if !had_case {
                    frames.extend(self.case_offer(&mut next_outer_id));
                }
                frames
            }
            _ => Vec::new(),
        }
    }

    fn case_offer(&mut self, mut next_outer_id: impl FnMut() -> Option<u16>) -> Option<Vec<u8>> {
        if !self.awaiting_case_offer() || !self.model.permits_update(Instant::now()) {
            return None;
        }
        let running = self.case_running?;
        if running >= self.config.package.version() {
            self.terminal = Some(Completion::NoUpgrade(running));
            self.end();
            return None;
        }
        let outer_id = next_outer_id()?;
        match CaseTransfer::offer_rap_owned(Arc::clone(&self.config.package), 7, 242, 5, outer_id) {
            Ok((case, offer)) => {
                self.config.attempted.store(true, Ordering::Release);
                self.case = Some(case);
                tracing::info!(target: "calvados::rap", model_confirmed = matches!(self.model, CaseModel::Confirmed), %running, "stock 9B47 offered on the selected case relay");
                Some(uarp::frame(&offer))
            }
            Err(_) => {
                tracing::warn!(target: "calvados::rap", "cannot offer verified case package");
                self.end();
                None
            }
        }
    }

    pub fn sent(&mut self, frame: &[u8]) {
        if let Some(bytes) = sent_uarp(frame) {
            if self.apply.mark_sent(bytes)
                && let Some(flow) = self.transfer.as_mut()
            {
                flow.deadline = Instant::now() + APPLY_TIMEOUT;
            }
            self.observe(Direction::Tx, bytes);
        }
    }

    pub fn poll(
        &mut self,
        mut next_outer_id: impl FnMut() -> Option<u16>,
    ) -> (Option<Outcome>, Vec<Vec<u8>>) {
        if self.apply.awaiting_response() {
            if self
                .transfer
                .as_ref()
                .is_some_and(|flow| Instant::now() >= flow.deadline)
            {
                self.end();
            }
            return (None, Vec::new());
        }
        if self.abort_pending {
            return (Some(Outcome::Refused), self.abort(&mut next_outer_id));
        }
        let Some(flow) = self.transfer.as_mut() else {
            return (None, self.case_offer(next_outer_id).into_iter().collect());
        };
        if Instant::now() >= flow.deadline {
            return (Some(Outcome::Refused), self.abort(&mut next_outer_id));
        }
        let result = match flow.worker.as_mut() {
            Some(worker) => worker.result(),
            None => Ok(None),
        };
        let response = match result {
            Ok(Some(response)) => response,
            Ok(None) => {
                let ticket_pending = self
                    .case
                    .as_ref()
                    .and_then(CaseTransfer::rap_reply_phase)
                    .is_some_and(|phase| matches!(phase, Phase::AwaitingEcho | Phase::Serving));
                if self.config.update_case
                    && (self.challenge.is_some() || ticket_pending)
                    && flow.last_keepalive.elapsed() >= SIGN_KEEPALIVE
                    && let Some(id) = next_outer_id()
                    && let Some(message) = self.case.as_mut().and_then(|case| case.keepalive(id))
                {
                    flow.last_keepalive = Instant::now();
                    return (None, vec![uarp::frame(&message)]);
                }
                return (None, Vec::new());
            }
            Err(error) => {
                tracing::warn!(target: "calvados::rap", reason = %error, "A3122 signer stopped");
                return (Some(Outcome::Refused), self.abort(&mut next_outer_id));
            }
        };
        if !self.config.update_case {
            self.end();
            return (Some(Outcome::TssResponse), Vec::new());
        }
        let Some((offer, body)) = self.challenge.take() else {
            return (Some(Outcome::Refused), self.abort(&mut next_outer_id));
        };
        let Some(outer_id) = next_outer_id() else {
            return (Some(Outcome::Refused), self.abort(&mut next_outer_id));
        };
        let reply =
            firmware_fetch::build_rap_reply(body.as_slice(), response.as_slice(), flow.parent)
                .and_then(|bytes| {
                    self.case
                        .as_mut()
                        .context("case session ended before Rap reply")?
                        .begin_rap_reply(offer, bytes, outer_id)
                        .map_err(|error| anyhow::anyhow!("Rap reply state: {error:?}"))
                });
        match reply {
            Ok(packet) => {
                // The worker is no longer needed once its bounded response
                // has been turned into an offer owned by this case session.
                if let Some(flow) = self.transfer.as_mut() {
                    flow.worker = None;
                    flow.deadline = Instant::now() + IDLE_TIMEOUT;
                    flow.last_keepalive = Instant::now();
                }
                (Some(Outcome::TicketOffered), vec![uarp::frame(&packet)])
            }
            Err(_) => (Some(Outcome::Refused), self.abort(&mut next_outer_id)),
        }
    }

    #[cfg(test)]
    pub(super) fn order(&self) -> Option<Order> {
        self.transfer.as_ref()?.order
    }

    fn observe(&mut self, direction: Direction, bytes: &[u8]) {
        if self.primary.is_none() {
            return;
        }
        let Ok(event) = self.observer.report(direction, bytes) else {
            self.fail_active();
            return;
        };
        let kind = event["event"].as_str().unwrap_or("");
        let route = event["endpoint"].as_u64();
        if matches!(kind, "endpoint-added" | "endpoint-removed") && event["child"] == 1 {
            tracing::info!(target: "calvados::rap", kind, "A3122 relay endpoint transition");
        }
        if kind == "sync" && matches!(route, None | Some(1)) {
            if route == Some(1) && direction == Direction::Rx {
                tracing::info!(target: "calvados::rap", kind, length = bytes.len(), "A3122 discovery response");
            }
            // The case's response to the initial Sync can arrive after all
            // discovery requests were sent. It does not end that discovery.
            if route.is_none() || self.case.is_some() || self.transfer.is_some() {
                if direction == Direction::Rx {
                    if route.is_none() {
                        self.stale_route = Some(StaleRoute::Primary);
                    } else {
                        self.invalidate_case_frames();
                    }
                }
                self.end();
            }
            return;
        }
        if matches!(kind, "endpoint-added" | "endpoint-removed") && event["child"] == 1 {
            self.invalidate_case_frames();
            self.end();
            return;
        }
        if self
            .transfer
            .as_ref()
            .is_some_and(|f| Instant::now() >= f.deadline)
        {
            self.fail_active();
            return;
        }
        if route != Some(1) {
            return;
        }
        let tx = direction == Direction::Tx;
        if !tx && matches!(kind, "protocol-version" | "accessory-info") {
            let field = event["field"].as_u64();
            if kind != "accessory-info" || matches!(field, Some(2 | 5)) {
                tracing::info!(target: "calvados::rap", kind, ?field, status = ?event["status"], length = bytes.len(), "A3122 discovery response");
            }
        }
        if tx && kind == "info-request" && self.case.is_none() && self.transfer.is_none() {
            if event["field"] == 5 {
                self.version_queried = true;
                tracing::info!(target: "calvados::rap", "A3122 running-version query sent");
                return;
            }
            if event["field"] == 2 {
                if matches!(self.model, CaseModel::NotQueried) {
                    self.model = CaseModel::Pending(Instant::now() + MODEL_WAIT);
                }
                tracing::info!(target: "calvados::rap", "A3122 model query sent");
                return;
            }
        }
        if !tx
            && kind == "accessory-info"
            && event["field"] == 2
            && !matches!(self.model, CaseModel::NotQueried | CaseModel::Rejected)
        {
            // report() has already checked the complete relayed information record.
            let model =
                CaseModel::response(event["status"] == 0, bytes.get(24..).unwrap_or_default());
            if !matches!(
                (self.model, model),
                (CaseModel::Confirmed, CaseModel::Unavailable)
            ) {
                self.model = model;
            }
            if matches!(self.model, CaseModel::Rejected) {
                if self.config.update_case && self.case.is_none() {
                    // There is no case asset to withdraw yet, but the primary
                    // must not stay held until the 30-minute relay limit.
                    self.config.cancel_update();
                    self.terminal = Some(Completion::WrongCaseModel);
                    self.end();
                    return;
                }
                tracing::warn!(target: "calvados::rap", "case model response does not match the selected A3122 relay");
                if self.case.is_some() || self.transfer.is_some() {
                    self.invalidate_case_frames();
                    self.fail_active();
                }
            }
            return;
        }
        if !tx
            && self.config.update_case
            && self.version_queried
            && kind == "accessory-info"
            && event["field"] == 5
            && event["status"] == 0
            && let Some(words) = event["words"].as_array()
            && let [major, minor, release, _build] = words.as_slice()
            && let (Some(major), Some(minor), Some(release)) =
                (major.as_u64(), minor.as_u64(), release.as_u64())
            && let (Ok(major), Ok(minor), Ok(release)) = (
                u32::try_from(major),
                u32::try_from(minor),
                u32::try_from(release),
            )
            && major > 0
        {
            // A3122 has answered the active-version query on this selected
            // endpoint even when it does not implement the model-name tag.
            let running = ExactVersion {
                major,
                minor,
                release,
            };
            self.case_running = Some(running);
            self.version_queried = false;
            tracing::info!(target: "calvados::rap", %running, "running version received on the selected case relay");
            return;
        }
        if !(matches!(self.model, CaseModel::Confirmed)
            || (self.config.update_case
                && self.case.is_some()
                && self.model.permits_update(Instant::now())))
        {
            return;
        }
        let asset = event["asset"]
            .as_u64()
            .and_then(|id| u16::try_from(id).ok());
        if tx && kind == "offer" && !event["dynamic"].as_bool().unwrap_or(false) {
            let Some(parent) = asset else { return };
            let mut descriptor = self.config.descriptor;
            descriptor[6..8].copy_from_slice(&parent.to_be_bytes());
            if !bytes.ends_with(&descriptor) {
                self.fail_active();
                return;
            }
            if self.transfer.is_none() {
                let Ok(worker) = Worker::new(&self.config, parent) else {
                    tracing::warn!(target:"calvados::rap", "cannot start case signing worker");
                    self.fail_active();
                    return;
                };
                self.transfer = Some(Transfer {
                    parent,
                    descriptor,
                    descriptor_echoed: false,
                    first_range_logged: false,
                    bytes_sent: 0,
                    served: Default::default(),
                    next_report: TRANSFER_LOG_STEP,
                    asset: None,
                    rose_sent: false,
                    order: None,
                    deadline: Instant::now() + IDLE_TIMEOUT,
                    last_keepalive: Instant::now(),
                    worker: Some(worker),
                });
            }
        }
        if let Some(flow) = self.transfer.as_mut()
            && !flow.observe(event, bytes, tx, asset, &self.config)
        {
            self.fail_active();
        }
    }
}

impl Transfer {
    /// Remember the union of successfully sent byte ranges per asset. The
    /// case can request sections out of order or repeat any previous read.
    fn newly_served(&mut self, asset: u16, offset: u64, length: u64) -> bool {
        if length == 0 {
            return false;
        }
        let mut start = (u64::from(asset) << 32) + offset;
        let mut end = start + length;
        if let Some((&previous, &until)) = self.served.range(..=start).next_back() {
            if until >= end {
                return false;
            }
            if until >= start {
                self.served.remove(&previous);
                start = previous;
            }
        }
        while let Some((&next, &until)) = self.served.range(start..=end).next() {
            self.served.remove(&next);
            end = end.max(until);
        }
        self.served.insert(start, end);
        true
    }

    fn send_worker(&mut self, event: Value, bytes: &[u8]) -> bool {
        let Some(worker) = self.worker.as_mut() else {
            return true;
        };
        if worker.send(event, bytes).is_ok() {
            return true;
        }
        // A failure record can already be queued when the worker closes its
        // socket. Read it once before this transfer drops the worker.
        match worker.result() {
            Ok(Some(response)) => {
                // The worker may have finished signing and closed its receive
                // side before this event was sent. Poll must still receive it.
                worker.ready_response = Some(response);
                true
            }
            _ => {
                if let Some(stage) = worker.failure_stage {
                    tracing::warn!(target: "calvados::rap", stage, "A3122 signer stopped");
                } else {
                    tracing::warn!(target: "calvados::rap", "A3122 signer IPC send failed");
                }
                false
            }
        }
    }

    /// Return false whenever an event invalidates the association. Only the
    /// dynamic request's frames and its parent descriptor may cross the pipe.
    fn observe(
        &mut self,
        event: Value,
        bytes: &[u8],
        tx: bool,
        asset: Option<u16>,
        config: &Config,
    ) -> bool {
        let kind = event["event"].as_str().unwrap_or("");
        let parent = asset == Some(self.parent);
        let child = asset.is_some() && asset == self.asset;
        if kind == "rescind" && (asset == Some(u16::MAX) || (tx && parent) || (!tx && child)) {
            tracing::info!(target: "calvados::rap", tx, "A3122 transfer asset withdrawn");
            return false;
        }
        if !tx && parent && kind == "processing" && matches!(event["outcome"].as_u64(), Some(1..=4))
        {
            tracing::info!(target: "calvados::rap", outcome = ?event["outcome"], reason = ?event["reason"], "A3122 reported terminal firmware processing status");
            return false;
        }
        if tx
            && kind == "range-response"
            && event["status"] == 0
            && let (Some(asset), Some(offset), Some(actual)) =
                (asset, event["offset"].as_u64(), event["actual"].as_u64())
            && self.newly_served(asset, offset, actual)
        {
            self.deadline = Instant::now() + IDLE_TIMEOUT;
        }
        let send = match (tx, kind) {
            (true, "offer") if event["dynamic"] == false => {
                if !parent || !bytes.ends_with(&self.descriptor) {
                    return false;
                }
                return self.send_worker(event, bytes);
            }
            (false, "offer-echo") if parent => {
                if !bytes.ends_with(&self.descriptor) {
                    return false;
                }
                if !self.descriptor_echoed {
                    self.deadline = Instant::now() + IDLE_TIMEOUT;
                    tracing::info!(target: "calvados::rap", "A3122 acknowledged the stock firmware descriptor");
                }
                self.descriptor_echoed = true;
                true
            }
            _ if !self.descriptor_echoed => return true,
            (false, "offer") if event["tag"] == "IM4M" && event["dynamic"] == true => {
                if self.asset.is_some() && !child {
                    return false;
                }
                if self.asset.is_none() {
                    self.deadline = Instant::now() + IDLE_TIMEOUT;
                    if self.rose_sent {
                        self.order = Some(Order::RoseDataFirst);
                        tracing::info!(target:"calvados::rap","IM4M offered after the verified ROSE response");
                    } else {
                        tracing::info!(target:"calvados::rap","IM4M offered before any verified ROSE response");
                    }
                }
                self.asset = asset;
                true
            }
            (false, "offer") if child => return false,
            (false, "range-request") if parent => {
                if !self.first_range_logged {
                    self.first_range_logged = true;
                    tracing::info!(target: "calvados::rap", offset = ?event["offset"], requested = ?event["requested"], "A3122 first stock range requested");
                }
                false
            }
            (true, "range-response") if parent => {
                if event["status"] == 0 {
                    self.bytes_sent = self
                        .bytes_sent
                        .saturating_add(event["actual"].as_u64().unwrap_or(0));
                    if self.bytes_sent >= self.next_report {
                        tracing::info!(target: "calvados::rap", bytes_sent = self.bytes_sent, "A3122 stock data sent, including retries");
                        self.next_report = self.bytes_sent.saturating_add(TRANSFER_LOG_STEP);
                    }
                }
                // Multiple pulls can arrive before the first reply is sent.
                // Attribute bytes on the validated outbound response itself.
                if !self.rose_sent
                    && event["status"] == 0
                    && let Some(offset) =
                        event["offset"].as_u64().and_then(|n| u32::try_from(n).ok())
                    && let Some(actual) =
                        event["actual"].as_u64().and_then(|n| u16::try_from(n).ok())
                    && overlaps_rose(offset, actual, &config.rose)
                    && let Some(stock) = config.package.read(offset, actual)
                    && stock.len() == usize::from(actual)
                    && bytes.ends_with(stock)
                {
                    self.rose_sent = true;
                    tracing::info!(target:"calvados::rap",offset, actual, "controller sent verified ROSE data");
                    if self.asset.is_some() {
                        self.order = Some(Order::Im4mFirst);
                        tracing::info!(target:"calvados::rap","IM4M offered before the verified ROSE response");
                    }
                }
                false
            }
            (true, "offer-echo" | "range-request") | (false, "range-response") if child => true,
            _ => false,
        };
        if send {
            return self.send_worker(event, bytes);
        }
        true
    }
}

#[cfg(test)]
#[path = "rap_session_integration.rs"]
mod integration;

#[cfg(test)]
mod diagnostic_tests {
    use super::{Transfer, Worker, capture_im4m_challenge, signer_failure_stage};
    use serde_json::json;
    use std::fs;
    use std::io;
    use std::net::Shutdown;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::UnixDatagram;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    #[test]
    fn case_power_advice_ignores_cached_and_invalid_levels() {
        use protocol::aacp::{BatteryComponent, BatteryInfo, ChargingStatus::*};

        let advice = |level, status| {
            super::power_warning(Some(BatteryInfo {
                component: BatteryComponent::Case,
                level,
                status,
            }))
        };
        let unknown = super::power_warning(None);
        assert!(unknown.is_some());
        assert_eq!(advice(100, Some(Disconnected)), unknown);
        assert_eq!(advice(255, Some(Charging)), unknown);
        assert_eq!(advice(100, None), unknown);
        assert_eq!(
            advice(100, Some(Discharging)),
            Some("case last reported discharging")
        );
        assert!(advice(100, Some(NotCharging)).is_some());
        assert_eq!(advice(100, Some(Charging)), None);
    }

    #[test]
    fn challenge_capture_is_private_and_never_overwrites() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("calvados-im4m-{}-{unique}", std::process::id()));
        let body = b"synthetic challenge";
        capture_im4m_challenge(&path, body).unwrap();
        assert_eq!(fs::read(&path).unwrap(), body);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            capture_im4m_challenge(&path, b"other").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            capture_im4m_challenge(std::path::Path::new("relative"), body)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn signer_stage_codes_are_fixed() {
        for code in b"CPBTV" {
            assert!(signer_failure_stage(*code).is_some());
        }
        assert_eq!(signer_failure_stage(b'X'), None);
    }

    #[test]
    fn queued_ticket_survives_an_ipc_send_failure() {
        let (socket, peer) = UnixDatagram::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        let ticket = b"synthetic ticket";
        let record = [&b"R"[..], &(ticket.len() as u32).to_be_bytes(), ticket].concat();
        peer.send(&record).unwrap();
        socket.shutdown(Shutdown::Write).unwrap();

        let child = Command::new("/usr/bin/python3")
            .args(["-I", "-c", "import time; time.sleep(30)"])
            .process_group(0)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let worker = Worker {
            child,
            socket,
            response: None,
            ready_response: None,
            failure_stage: None,
        };
        let mut transfer = Transfer {
            parent: 1,
            descriptor: [0; 30],
            descriptor_echoed: true,
            first_range_logged: false,
            bytes_sent: 0,
            served: Default::default(),
            next_report: 1,
            asset: None,
            rose_sent: false,
            order: None,
            deadline: Instant::now(),
            last_keepalive: Instant::now(),
            worker: Some(worker),
        };
        assert!(
            transfer
                .worker
                .as_ref()
                .unwrap()
                .send(json!({}), b"x")
                .is_err()
        );
        assert!(transfer.send_worker(json!({}), b"x"));
        assert_eq!(
            transfer.worker.as_mut().unwrap().result().unwrap(),
            Some(ticket.to_vec())
        );
        peer.send(b"FP").unwrap();
        assert!(!transfer.send_worker(json!({}), b"x"));
        assert_eq!(
            transfer.worker.as_ref().unwrap().failure_stage,
            Some("IM4M parameter parsing")
        );
    }
}

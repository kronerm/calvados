//! Updating the buds' firmware over UARP, sans-IO: [`Updater`] offers a
//! checked [`Package`] and serves what the primary bud asks for until it
//! reports the image staged; [`check`] says whether to start at all.
//!
//! The earbud updater stops at staging. With both buds docked and the lid
//! closed, the case copies the image to the other bud and installs both
//! (docs/sibling-and-case.md). Only the separate A3122 case transfer uses
//! [`crate::uarp::case_apply`].

use std::fmt;
use std::time::{Duration, Instant};

use crate::firmware::{ExactVersion, Release};
use crate::state::DeviceState;
use crate::superbinary::Package;
use crate::uarp::{MAX_DATA, Message, Processing, Received, Rejection, UNKNOWN_ASSET};

/// Our offer's asset id, as the GATT tool (since removed) used.
const ASSET: u16 = 1;

/// No request for this long (or no transfer starting this long after the
/// offer): rescind. The pods keep no timeout of their own.
pub(crate) const WATCHDOG: Duration = Duration::from_secs(60);

/// The pods acknowledge an offer at once; silence means another host holds
/// their UARP (one per link, the first to send any).
const OFFER_ANSWER: Duration = Duration::from_secs(10);

/// A case probe or relay hold serves this much of `FTAB` at most, so it
/// cannot stage an earbud image.
const PROBE_CAP: u32 = 10;

/// A case probe ends by this long after it started, if not before.
const PROBE_LIMIT: Duration = Duration::from_secs(3 * 60);

/// An explicit case relay has longer to complete the separate case update.
/// The parent offer is withdrawn at this limit even if the caller disappears.
const CASE_RELAY_LIMIT: Duration = Duration::from_secs(30 * 60);

/// How long a dropped transport may stay down before giving up.
const INTERRUPTED_WAIT: Duration = Duration::from_secs(5 * 60);

/// Transport drops in a row (without a request served in between) taken
/// before giving up.
const DROPS: u8 = 3;

/// What an offer is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Goal {
    /// Stage the image, for the case to install.
    Install,
    /// Keep the primary connected while the case reports its version
    /// (docs/case.md). Serve at most 10% of FTAB and withdraw the offer
    /// on the case reply or after three minutes, whichever comes first.
    ProbeCase,
    /// Keep the primary linked while a separately managed case transfer runs.
    /// The same 10% FTAB cap prevents staging the earbud offer.
    HoldCaseRelay,
}

/// Where an update stands, local or a peer's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateStatus {
    /// Fetching the package (the platform's part).
    Downloading,
    /// Offered, or about to be; nothing asked for yet.
    Offered,
    /// The pods acknowledged the offer, asked for nothing yet: they decide
    /// at once when charging in an open case, else defer.
    Deferred,
    /// Estimated from the furthest FTAB offset served on this connection.
    Transferring {
        percent: u8,
    },
    /// The transport dropped: offered again (the pods continue where they
    /// were) once it's back.
    Interrupted {
        percent: u8,
    },
    /// Fully staged on the primary: close the lid.
    Staged,
    /// The pods run it.
    Done(ExactVersion),
    Failed(Failure),
}

impl UpdateStatus {
    /// The host can still cancel this operation.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Downloading
                | Self::Offered
                | Self::Deferred
                | Self::Transferring { .. }
                | Self::Interrupted { .. }
        )
    }

    /// A new operation must wait for this host or the case to finish.
    pub fn is_pending(self) -> bool {
        !matches!(self, Self::Done(_) | Self::Failed(_))
    }

    /// As D-Bus and `calvados watch` name it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Downloading => "downloading",
            Self::Offered => "offered",
            Self::Deferred => "deferred",
            Self::Transferring { .. } => "transferring",
            Self::Interrupted { .. } => "interrupted",
            Self::Staged => "staged",
            Self::Done(_) => "done",
            Self::Failed(_) => "failed",
        }
    }

    /// Of `FTAB`, transferred.
    pub fn percent(self) -> u8 {
        match self {
            Self::Transferring { percent } | Self::Interrupted { percent } => percent,
            Self::Staged | Self::Done(_) => 100,
            _ => 0,
        }
    }

    /// The failure's reason, or the version done; empty otherwise.
    pub fn detail(self) -> String {
        match self {
            Self::Failed(failure) => failure.to_string(),
            Self::Done(version) => version.to_string(),
            _ => String::new(),
        }
    }
}

/// Why an update ended without staging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The package couldn't be fetched or didn't check out.
    Download,
    /// Things changed while downloading.
    Refused(Refusal),
    /// The pods' processing notification, with its reason.
    Rejected(Rejection, u8),
    /// The transfer watchdog expired before the first data request.
    NotStarted,
    /// The transfer watchdog expired between data requests.
    Stalled,
    /// The transport kept dropping, or stayed down.
    Lost,
    Cancelled,
    /// The offer timed out without a reply.
    NoAnswer,
    /// A case probe ran out of time without the case coming through.
    NoCase,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Download => f.write_str("the download failed"),
            Self::Refused(refusal) => write!(f, "{refusal}"),
            Self::Rejected(Rejection::Denied, reason) => {
                write!(f, "declined (reason {reason}); reopen the case and retry")
            }
            Self::Rejected(Rejection::Abandoned, reason) => {
                write!(f, "abandoned (reason {reason})")
            }
            Self::Rejected(Rejection::Corrupt, reason) => {
                write!(f, "found corrupt (reason {reason})")
            }
            Self::NotStarted => f.write_str("never started; reopen the case and retry"),
            Self::Stalled => f.write_str("the transfer stalled"),
            Self::Lost => f.write_str("the connection was lost"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::NoAnswer => f.write_str(
                "the AirPods didn't answer: another device may hold their update \
                 channel; disconnect it and retry",
            ),
            Self::NoCase => f.write_str("the case never came through"),
        }
    }
}

/// Why an update isn't started; the values are its code in [`crate::news`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, num_enum::TryFromPrimitive, num_enum::IntoPrimitive,
)]
#[repr(u8)]
pub enum Refusal {
    NotConnected = 0,
    /// No release known for the pods yet (the platform's catalog check).
    NoRelease,
    /// This host already updates them.
    Running,
    /// Another host updates them (its [`crate::news::News`]).
    PeerRunning,
    NotInCase,
    /// Neither the exact nor the reported running firmware is known.
    VersionUnknown,
    /// They run it already, or newer (the pods refuse downgrades anyway).
    NotNewer,
    /// The selected peer is not a supported AirPods Pro 3 earbud.
    WrongModel,
}

impl Refusal {
    /// Something the user can do about it (connect, put the buds in the
    /// case, wait for the version): worth showing. Not when there's nothing
    /// to update, or an update already runs.
    pub fn is_actionable(self) -> bool {
        matches!(
            self,
            Self::NotConnected | Self::NotInCase | Self::VersionUnknown
        )
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotConnected => "the AirPods aren't connected",
            Self::NoRelease => "no firmware release known for these AirPods yet",
            Self::Running => "an update is already running",
            Self::PeerRunning => "another device is updating the AirPods",
            Self::NotInCase => "put both AirPods in the case, and keep the lid open",
            Self::VersionUnknown => "the AirPods' firmware version isn't known yet",
            Self::NotNewer => "the AirPods already run this firmware or a newer one",
            Self::WrongModel => "the selected AirPods are not Pro 3",
        })
    }
}

impl std::error::Error for Refusal {}

/// Whether pods in `state` take `release`: both buds in the open case (an
/// AACP session reports their ears) and `release` newer than what they run
/// ([`Firmware::older_than`]). Power is the pods' call: they defer an offer
/// until the case charges.
///
/// [`Firmware::older_than`]: crate::firmware::Firmware::older_than
pub fn check(state: &DeviceState, release: &Release) -> Result<(), Refusal> {
    let newer = state
        .firmware
        .older_than(release)
        .ok_or(Refusal::VersionUnknown)?;
    match (state.in_case(), newer) {
        (false, _) => Err(Refusal::NotInCase),
        (true, false) => Err(Refusal::NotNewer),
        (true, true) => Ok(()),
    }
}

/// See [`Updater::watch`].
fn watched(limit: Option<Instant>, holding: bool, at: Instant) -> Instant {
    match (limit, holding) {
        (Some(limit), true) => limit,
        (Some(limit), false) => limit.min(at),
        (None, _) => at,
    }
}

/// What an [`Updater`] asks for.
#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub enum Output {
    /// Send this UARP message, after the ones before.
    Write(Vec<u8>),
    /// The status changed.
    Status(UpdateStatus),
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    Offered,
    Deferred,
    Transferring,
    Staged,
    Done(ExactVersion),
    Failed(Failure),
}

/// Whether UARP may be sent: the session's settled (the engine decides).
#[derive(Debug, Clone, Copy)]
enum Transport {
    /// Not up yet.
    Opening,
    Up,
    /// Was up, dropped.
    Lost,
}

/// One update of one pair: report the transport with [`Updater::up`] and
/// [`Updater::down`], feed it the pods' messages and [`Updater::tick`] at
/// [`Updater::next_wake`], perform the [`Output`]s.
#[derive(Debug)]
pub struct Updater {
    package: Package,
    goal: Goal,
    /// A probe's end.
    limit: Option<Instant>,
    /// A probe withholds data now.
    holding: bool,
    /// The current transport echoed this offer (separate from data pulls).
    offer_acked: bool,
    phase: Phase,
    transport: Transport,
    next_id: u16,
    /// When the watchdog fires, while active.
    deadline: Instant,
    /// Transport drops since the last request served.
    drops: u8,
    /// Furthest FTAB byte served on the current transport.
    position: u32,
    /// Keep the previous estimate through reconnection until the first FTAB read.
    resuming: bool,
    /// When the pods must have answered the offer by.
    answer_by: Option<Instant>,
}

impl Updater {
    pub fn new(package: Package, goal: Goal, now: Instant) -> Self {
        tracing::info!(version = %package.version(), ?goal, "firmware update: starting");
        let limit = match goal {
            Goal::ProbeCase => Some(now + PROBE_LIMIT),
            Goal::HoldCaseRelay => Some(now + CASE_RELAY_LIMIT),
            Goal::Install => None,
        };
        Self {
            package,
            goal,
            limit,
            holding: false,
            offer_acked: false,
            phase: Phase::Offered,
            transport: Transport::Opening,
            next_id: 1,
            deadline: limit.map_or(now + WATCHDOG, |limit| limit.min(now + WATCHDOG)),
            drops: 0,
            position: 0,
            resuming: false,
            answer_by: None,
        }
    }

    pub fn version(&self) -> ExactVersion {
        self.package.version()
    }

    pub fn goal(&self) -> Goal {
        self.goal
    }

    /// The earbud has asked up to the cap, and its offer is still active.
    pub fn case_relay_hold_ready(&self) -> bool {
        self.goal == Goal::HoldCaseRelay
            && self.holding
            && self.offer_acked
            && matches!(self.phase, Phase::Deferred | Phase::Transferring)
            && matches!(self.transport, Transport::Up)
    }

    /// The watchdog's next deadline, never past a probe's end; held data
    /// waits for the end only.
    fn watch(&mut self, at: Instant) {
        self.deadline = watched(self.limit, self.holding, at);
    }

    pub fn status(&self) -> UpdateStatus {
        let ftab = self.package.ftab();
        let size = u64::from(ftab.end - ftab.start).max(1);
        let percent = u8::try_from(u64::from(self.position) * 100 / size).unwrap_or(100);
        match (self.phase, self.transport) {
            (Phase::Offered | Phase::Deferred | Phase::Transferring, Transport::Lost) => {
                UpdateStatus::Interrupted { percent }
            }
            (Phase::Offered, _) => UpdateStatus::Offered,
            (Phase::Deferred, _) => UpdateStatus::Deferred,
            (Phase::Transferring, _) => UpdateStatus::Transferring { percent },
            (Phase::Staged, _) => UpdateStatus::Staged,
            (Phase::Done(version), _) => UpdateStatus::Done(version),
            (Phase::Failed(failure), _) => UpdateStatus::Failed(failure),
        }
    }

    /// Whether it may send.
    pub fn is_up(&self) -> bool {
        matches!(self.transport, Transport::Up)
    }

    /// When [`Self::tick`] is due.
    pub fn next_wake(&self) -> Option<Instant> {
        let deadline = self
            .answer_by
            .map_or(self.deadline, |at| at.min(self.deadline));
        self.status().is_active().then_some(deadline)
    }

    /// UARP may be sent (again): offer. Re-offering the identical package
    /// within the pods' boot continues where they were (docs/update-host.md).
    pub fn up(&mut self, now: Instant) -> Vec<Output> {
        if !self.status().is_active() {
            return Vec::new();
        }
        tracing::info!(
            resume = matches!(self.transport, Transport::Lost),
            "firmware update: offering"
        );
        self.change(|updater| {
            updater.transport = Transport::Up;
            updater.offer_acked = false;
            updater.next_id = 1;
            updater.watch(now + WATCHDOG);
            updater.answer_by = Some(now + OFFER_ANSWER);
            if let Phase::Deferred = updater.phase {
                updater.phase = Phase::Offered;
            }
            let offer = updater.package.offer(ASSET);
            [Message::Sync, Message::VersionDiscovery, offer]
                .into_iter()
                .map(|message| updater.encode(message))
                .collect()
        })
    }

    /// The session dropped or the primary changed. Retire a case relay hold;
    /// ordinary updates can resume when UARP becomes available again.
    pub fn down(&mut self, now: Instant) -> Vec<Output> {
        if !self.status().is_active() {
            self.transport = Transport::Lost;
            return Vec::new();
        }
        self.answer_by = None;
        self.change(|updater| {
            updater.drops += 1;
            updater.transport = Transport::Lost;
            updater.resuming = true;
            // A relay hold belongs to one primary. The case controller checks
            // the next primary's identity before creating a new hold.
            match updater.goal == Goal::HoldCaseRelay || updater.drops > DROPS {
                true => updater.phase = Phase::Failed(Failure::Lost),
                false => updater.deadline = now + INTERRUPTED_WAIT,
            }
            tracing::info!(drops = updater.drops, "firmware update: transport down");
            Vec::new()
        })
    }

    /// A message from the pods.
    pub fn received(&mut self, message: &[u8], now: Instant) -> Vec<Output> {
        let Some(received) = Received::parse(message) else {
            tracing::warn!(
                len = message.len(),
                "firmware update: malformed UARP message"
            );
            return Vec::new();
        };
        self.answer_by = None;
        self.change(|updater| updater.handle(received, now))
    }

    fn handle(&mut self, received: Received, now: Instant) -> Vec<Vec<u8>> {
        let active = self.status().is_active();
        match received {
            Received::OfferAck { asset: ASSET } => {
                tracing::info!("firmware update: offer acknowledged");
                self.offer_acked = true;
                if let Phase::Offered = self.phase {
                    self.phase = Phase::Deferred;
                }
                Vec::new()
            }
            Received::DataRequest {
                asset,
                offset,
                length,
            } if active => self.serve(asset, offset, length, now).into_iter().collect(),
            Received::Processing { asset, flags } => {
                let ack = self.encode(Message::ProcessingAck { asset, flags });
                let outcome = Processing::of(flags);
                tracing::info!(asset, ?outcome, "firmware update: processing notification");
                let unexpected_stage = self.goal == Goal::HoldCaseRelay
                    && asset == ASSET
                    && active
                    && matches!(outcome, Processing::Staged);
                self.phase = match (asset, outcome, active) {
                    (ASSET, Processing::Staged, true) if self.goal != Goal::HoldCaseRelay => {
                        Phase::Staged
                    }
                    (ASSET, Processing::Staged, true) => Phase::Failed(Failure::Stalled),
                    (ASSET, Processing::Rejected(rejection, reason), true) => {
                        Phase::Failed(Failure::Rejected(rejection, reason))
                    }
                    _ => self.phase,
                };
                if unexpected_stage {
                    // This should be unreachable with the FTAB cap, but a
                    // surprising result must not leave the bud asset offered.
                    vec![ack, self.encode(Message::Rescind { asset: ASSET })]
                } else {
                    vec![ack]
                }
            }
            other => {
                tracing::debug!(?other, "firmware update: received");
                Vec::new()
            }
        }
    }

    /// What's asked, from the package, as much as fits a message (the
    /// pods ask on from where it ends); an unknown asset or an offset past
    /// the end gets [`UNKNOWN_ASSET`] (the pods then abandon). Case holds
    /// leave requests at or past their cap unanswered.
    fn serve(&mut self, asset: u16, offset: u32, length: u16, now: Instant) -> Option<Vec<u8>> {
        let ftab = self.package.ftab();
        let cap = ftab.start + (ftab.end - ftab.start) / 100 * PROBE_CAP;
        // Only a real install may read the entire firmware table.
        let capped = self.goal != Goal::Install && asset == ASSET;
        if capped && offset >= cap {
            if !self.holding {
                tracing::info!(offset, "case relay: holding, nothing more served");
                self.holding = true;
                self.watch(now);
            }
            return None;
        }
        let id = self.take_id();
        let data = match asset {
            ASSET => {
                let length = length.min(MAX_DATA);
                let length = if capped {
                    length.min(u16::try_from(cap - offset).unwrap_or(u16::MAX))
                } else {
                    length
                };
                self.package.read(offset, length)
            }
            _ => None,
        };
        let Some(data) = data else {
            tracing::warn!(
                asset,
                offset,
                length,
                "firmware update: request for nothing we have"
            );
            return Some(
                Message::DataResponse {
                    status: UNKNOWN_ASSET,
                    asset,
                    offset,
                    requested: length,
                    data: &[],
                }
                .encode(id),
            );
        };
        if ftab.contains(&offset) && !data.is_empty() {
            // A retry can read behind the high-water mark. Only a reconnect
            // can start a new transfer at an earlier offset.
            let end = offset.saturating_add(data.len() as u32).min(ftab.end) - ftab.start;
            self.position = if self.resuming {
                end
            } else {
                self.position.max(end)
            };
            self.resuming = false;
        }
        if capped && offset.saturating_add(data.len() as u32) >= cap {
            self.holding = true;
        }
        if let Phase::Offered | Phase::Deferred = self.phase {
            tracing::info!(offset, length, "firmware update: the pods started pulling");
            self.phase = Phase::Transferring;
        }
        self.deadline = watched(self.limit, self.holding, now + WATCHDOG);
        self.drops = 0;
        Some(
            Message::DataResponse {
                status: 0,
                asset,
                offset,
                requested: length,
                data,
            }
            .encode(id),
        )
    }

    /// The watchdog: nothing asked for in time (rescinded), or the
    /// transport stayed down.
    pub fn tick(&mut self, now: Instant) -> Vec<Output> {
        if let Some(at) = self.answer_by
            && self.status().is_active()
            && now >= at
        {
            tracing::warn!("firmware update: the pods don't answer");
            self.answer_by = None;
            return self.change(|updater| updater.fail(Failure::NoAnswer));
        }
        if !self.status().is_active() || now < self.deadline {
            return Vec::new();
        }
        if self.limit.is_some_and(|limit| now >= limit) {
            tracing::info!("case probe: time's up");
            return self.change(|updater| updater.fail(Failure::NoCase));
        }
        let failure = match (self.phase, self.transport) {
            (_, Transport::Lost) => Failure::Lost,
            (Phase::Transferring, _) => Failure::Stalled,
            _ => Failure::NotStarted,
        };
        tracing::warn!(%failure, "firmware update: giving up");
        self.change(|updater| updater.fail(failure))
    }

    /// Withdraw the offer.
    pub fn cancel(&mut self) -> Vec<Output> {
        if !self.status().is_active() {
            return Vec::new();
        }
        tracing::info!("firmware update: cancelled");
        self.change(|updater| updater.fail(Failure::Cancelled))
    }

    /// The pods' running firmware, learned anew: once it's the staged one,
    /// done.
    pub fn running(&mut self, running: ExactVersion) -> Vec<Output> {
        match self.phase {
            Phase::Staged if running >= self.package.version() => {
                tracing::info!(%running, "firmware update: done");
                self.change(|updater| {
                    updater.phase = Phase::Done(running);
                    Vec::new()
                })
            }
            _ => Vec::new(),
        }
    }

    /// Rescind (when the transport's up) and fail.
    fn fail(&mut self, failure: Failure) -> Vec<Vec<u8>> {
        self.phase = Phase::Failed(failure);
        match self.transport {
            Transport::Up => vec![self.encode(Message::Rescind { asset: ASSET })],
            Transport::Opening | Transport::Lost => Vec::new(),
        }
    }

    fn take_id(&mut self) -> u16 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn encode(&mut self, message: Message<'_>) -> Vec<u8> {
        message.encode(self.take_id())
    }

    /// Run `step` (returning whole messages), then the writes and, if the
    /// status changed, the new one.
    fn change(&mut self, step: impl FnOnce(&mut Self) -> Vec<Vec<u8>>) -> Vec<Output> {
        let before = self.status();
        let messages = step(self);
        let after = self.status();
        let writes = match self.transport {
            Transport::Up => messages.into_iter().map(Output::Write).collect(),
            Transport::Opening | Transport::Lost => Vec::new(),
        };
        if after != before {
            tracing::info!(status = ?after, "firmware update");
        }
        writes
            .into_iter()
            .chain((after != before).then_some(Output::Status(after)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aacp::{
        BatteryComponent, BatteryInfo, ChargingStatus, EarDetection, EarStatus, Packet,
    };
    use crate::superbinary::tests::{package, package_bytes, package_bytes_with, package_length};
    use crate::uarp;

    fn now() -> Instant {
        static NOW: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
        *NOW
    }

    /// A message from the pods.
    fn from_pods(kind: u16, id: u16, payload: &[u8]) -> Vec<u8> {
        let len = u16::try_from(payload.len()).unwrap();
        [
            &kind.to_be_bytes()[..],
            &len.to_be_bytes(),
            &id.to_be_bytes(),
            payload,
        ]
        .concat()
    }

    fn request(offset: u32, length: u16) -> Vec<u8> {
        from_pods(
            6,
            9,
            &[
                &1u16.to_be_bytes()[..],
                &offset.to_be_bytes(),
                &length.to_be_bytes(),
            ]
            .concat(),
        )
    }

    fn processing(flags: u16) -> Vec<u8> {
        from_pods(
            9,
            9,
            &[&1u16.to_be_bytes()[..], &flags.to_be_bytes()].concat(),
        )
    }

    /// The writes' messages, by type.
    fn kinds(outputs: &[Output]) -> Vec<u16> {
        outputs
            .iter()
            .filter_map(|output| match output {
                Output::Write(write) => Some(u16::from_be_bytes([write[0], write[1]])),
                Output::Status(_) => None,
            })
            .collect()
    }

    fn statuses(outputs: &[Output]) -> Vec<UpdateStatus> {
        outputs
            .iter()
            .filter_map(|output| match output {
                Output::Status(status) => Some(*status),
                Output::Write(_) => None,
            })
            .collect()
    }

    /// The data of a data response write.
    fn served(outputs: &[Output]) -> Vec<u8> {
        outputs
            .iter()
            .find_map(|output| match output {
                Output::Write(write) if write[0..2] == [0, 7] => Some(write[18..].to_vec()),
                _ => None,
            })
            .unwrap()
    }

    /// The pods' acknowledgement of the offer.
    fn offer_ack() -> Vec<u8> {
        from_pods(0x0d, 9, &[0, 0, 0, 0, 0, 1, 0, 1])
    }

    fn started() -> Updater {
        let mut updater = Updater::new(package(), Goal::Install, now());
        updater.up(now());
        updater
    }

    #[test]
    fn a_whole_update_serves_exactly_what_is_asked_and_never_applies() {
        let bytes = package_bytes();
        let ftab = package().ftab();
        let mut updater = Updater::new(package(), Goal::Install, now());
        assert_eq!(updater.status(), UpdateStatus::Offered);
        let mut sent = Vec::new();
        let offered = updater.up(now());
        assert_eq!(kinds(&offered), [0x00, 0x01, 0x05]);
        sent.extend(offered);
        // The offer acknowledged: deferred until the first request.
        let mut echo = [0; 30];
        echo[7] = 1;
        let ack = from_pods(0x0d, 1, &echo);
        assert_eq!(
            statuses(&updater.received(&ack, now())),
            [UpdateStatus::Deferred]
        );
        // Header, metadata, then FTAB in two halves, the last one cut at
        // the binary's end.
        let half = (ftab.end - ftab.start) / 2;
        for (offset, length) in [
            (0, 0x2c),
            (0x2c, 0x28),
            (ftab.start, half as u16),
            (ftab.start + half, 475),
        ] {
            let outputs = updater.received(&request(offset, length), now());
            let end = (offset as usize + usize::from(length)).min(package_length() as usize);
            assert_eq!(served(&outputs), bytes[offset as usize..end]);
            sent.extend(outputs);
        }
        assert_eq!(
            updater.status(),
            UpdateStatus::Transferring { percent: 100 }
        );
        let staged = updater.received(&processing(0x0001), now());
        assert_eq!(kinds(&staged), [0x0f]);
        assert_eq!(statuses(&staged), [UpdateStatus::Staged]);
        sent.extend(staged);
        assert!(!kinds(&sent).contains(&0x0a), "never an apply");
        assert!(!kinds(&sent).contains(&0x0c), "a staged image stays");
        assert_eq!(updater.next_wake(), None);
        assert_eq!(updater.tick(now() + WATCHDOG * 10), []);
        // Once the case applied it, the pods run it.
        assert_eq!(updater.running("9.0.347".parse().unwrap()), []);
        let done = updater.running("9.0.348".parse().unwrap());
        assert_eq!(
            statuses(&done),
            [UpdateStatus::Done("9.0.348".parse().unwrap())]
        );
    }

    #[test]
    fn a_retry_preserves_progress_until_the_transport_restarts() {
        let start = package().ftab().start;
        let mut updater = started();
        let first = request(start, 4);
        let bytes = served(&updater.received(&first, now()));
        updater.received(&request(start + 4, 4), now());
        let progress = updater.status();
        let retry = updater.received(&first, now());
        assert_eq!(served(&retry), bytes);
        assert!(statuses(&retry).is_empty());
        assert_eq!(updater.status(), progress);

        // A new connection can restart at an earlier offset. Keep showing
        // the previous estimate until the new primary asks for FTAB data.
        updater.down(now());
        updater.up(now());
        updater.received(&request(0, 4), now());
        updater.received(&request(start, 0), now());
        assert_eq!(updater.status(), progress);
        updater.received(&first, now());
        assert_eq!(updater.status(), UpdateStatus::Transferring { percent: 13 });
    }

    #[test]
    fn progress_counts_ftab_only() {
        let ftab = package().ftab();
        let mut updater = started();
        updater.received(&request(0, 0x2c), now());
        assert_eq!(updater.status(), UpdateStatus::Transferring { percent: 0 });
        let quarter = u16::try_from((ftab.end - ftab.start) / 4).unwrap();
        let outputs = updater.received(&request(ftab.start, quarter), now());
        assert_eq!(
            statuses(&outputs),
            [UpdateStatus::Transferring { percent: 24 }]
        );
        // No change, no status.
        let outputs = updater.received(&request(0, 1), now());
        assert_eq!(statuses(&outputs), []);
    }

    #[test]
    fn unknown_assets_and_offsets_get_a_status() {
        let mut updater = started();
        let past = package_length() + 1;
        let outputs = updater.received(&request(past, 4), now());
        let write = match &outputs[0] {
            Output::Write(write) => write.clone(),
            Output::Status(_) => panic!("a write first"),
        };
        assert_eq!(write[6..8], UNKNOWN_ASSET.to_be_bytes());
        let other = from_pods(6, 9, &[0, 2, 0, 0, 0, 0, 0, 4]);
        let outputs = updater.received(&other, now());
        assert_eq!(kinds(&outputs), [0x07]);
        assert_eq!(
            updater.status(),
            UpdateStatus::Offered,
            "nothing served yet"
        );
    }

    #[test]
    fn the_pods_verdicts() {
        for (flags, failure) in [
            (0x0202, Failure::Rejected(Rejection::Denied, 2)),
            (0x0803, Failure::Rejected(Rejection::Abandoned, 8)),
            (0x0004, Failure::Rejected(Rejection::Corrupt, 0)),
        ] {
            let mut updater = started();
            let outputs = updater.received(&processing(flags), now());
            assert_eq!(kinds(&outputs), [0x0f], "acknowledged, nothing rescinded");
            assert_eq!(statuses(&outputs), [UpdateStatus::Failed(failure)]);
        }
        // Another asset's notification is only acknowledged.
        let mut updater = started();
        let other = from_pods(9, 9, &[0, 2, 0, 1]);
        assert_eq!(kinds(&updater.received(&other, now())), [0x0f]);
        assert_eq!(updater.status(), UpdateStatus::Offered);
    }

    #[test]
    fn a_case_probe_never_stages() {
        let ftab = package().ftab();
        let mut updater = Updater::new(package(), Goal::ProbeCase, now());
        updater.up(now());
        updater.received(&offer_ack(), now());
        assert_eq!(updater.next_wake(), Some(now() + WATCHDOG));
        // Headers and the first tenth of FTAB are served.
        assert_eq!(kinds(&updater.received(&request(0, 0x2c), now())), [0x07]);
        let cap = ftab.start + (ftab.end - ftab.start) / 100 * PROBE_CAP;
        let below = request(cap - 4, 4);
        assert_eq!(served(&updater.received(&below, now())).len(), 4);
        let crossing = request(cap - 3, 100);
        assert_eq!(served(&updater.received(&crossing, now())).len(), 3);
        // Past that, nothing; the probe holds until its end, not the watchdog.
        let later = now() + WATCHDOG / 2;
        assert_eq!(kinds(&updater.received(&request(cap, 4), later)), []);
        assert_eq!(
            kinds(&updater.received(&request(ftab.end - 4, 4), later)),
            []
        );
        assert_eq!(updater.next_wake(), Some(now() + PROBE_LIMIT));
        assert_eq!(updater.tick(now() + WATCHDOG * 2), []);
        let outputs = updater.tick(now() + PROBE_LIMIT);
        assert_eq!(kinds(&outputs), [0x0c], "rescinded");
        assert_eq!(statuses(&outputs), [UpdateStatus::Failed(Failure::NoCase)]);
    }

    #[test]
    fn case_relay_hold_never_stages_the_buds_and_outlives_the_probe() {
        let image = Package::parse(package_bytes_with(&vec![0x42; 2_000])).unwrap();
        let ftab = image.ftab();
        let cap = ftab.start + (ftab.end - ftab.start) / 100 * PROBE_CAP;
        let mut updater = Updater::new(image.bumped(), Goal::HoldCaseRelay, now());
        assert_eq!(kinds(&updater.up(now())), [0x00, 0x01, 0x05]);
        assert!(!updater.case_relay_hold_ready());

        // A data pull without the offer echo cannot establish the lid hold.
        let early = updater.received(&request(cap - 3, 100), now());
        assert_eq!(served(&early).len(), 3, "a crossing pull stops at the cap");
        assert!(!updater.case_relay_hold_ready());
        updater.received(&offer_ack(), now());
        assert!(updater.case_relay_hold_ready());
        assert!(updater.received(&request(cap, 100), now()).is_empty());
        assert_eq!(updater.next_wake(), Some(now() + CASE_RELAY_LIMIT));
        assert!(updater.tick(now() + WATCHDOG * 2).is_empty());

        // Even a surprising processing notice cannot mark the earbuds staged.
        let unexpected = updater.received(&processing(1), now());
        assert_eq!(kinds(&unexpected), [0x0f, 0x0c]);
        assert_eq!(
            statuses(&unexpected),
            [UpdateStatus::Failed(Failure::Stalled)]
        );
        assert!(!updater.case_relay_hold_ready());

        let mut updater = Updater::new(package().bumped(), Goal::HoldCaseRelay, now());
        updater.up(now());
        updater.received(&offer_ack(), now());
        assert_eq!(kinds(&updater.cancel()), [0x0c]);
        assert_eq!(updater.status(), UpdateStatus::Failed(Failure::Cancelled));
    }

    #[test]
    fn the_watchdog_rescinds() {
        let mut updater = started();
        updater.received(&offer_ack(), now());
        assert_eq!(updater.next_wake(), Some(now() + WATCHDOG));
        assert_eq!(updater.tick(now() + WATCHDOG / 2), []);
        let outputs = updater.tick(now() + WATCHDOG);
        assert_eq!(kinds(&outputs), [0x0c]);
        assert_eq!(
            statuses(&outputs),
            [UpdateStatus::Failed(Failure::NotStarted)]
        );

        // Silence from the start: another host holds the pods' UARP.
        let mut updater = started();
        assert_eq!(updater.next_wake(), Some(now() + OFFER_ANSWER));
        let outputs = updater.tick(now() + OFFER_ANSWER);
        assert_eq!(kinds(&outputs), [0x0c]);
        assert_eq!(
            statuses(&outputs),
            [UpdateStatus::Failed(Failure::NoAnswer)]
        );

        let mut updater = started();
        let later = now() + WATCHDOG / 2;
        updater.received(&request(0, 0x2c), later);
        assert_eq!(updater.next_wake(), Some(later + WATCHDOG));
        let outputs = updater.tick(later + WATCHDOG);
        assert_eq!(kinds(&outputs), [0x0c]);
        assert_eq!(statuses(&outputs), [UpdateStatus::Failed(Failure::Stalled)]);
        // Ended: nothing more is served.
        assert_eq!(updater.received(&request(0, 4), later), []);
    }

    #[test]
    fn a_dropped_transport_resumes_with_the_same_offer() {
        let ftab = package().ftab();
        let mut updater = started();
        updater.received(&request(ftab.start, 4), now());
        let outputs = updater.down(now());
        assert_eq!(
            statuses(&outputs),
            [UpdateStatus::Interrupted { percent: 13 }]
        );
        assert_eq!(kinds(&outputs), []);
        // Back: Sync, version, the identical offer, still transferring.
        let first = Updater::new(package(), Goal::Install, now()).up(now());
        let again = updater.up(now());
        assert_eq!(kinds(&again), [0x00, 0x01, 0x05]);
        assert_eq!(again[..3], first[..3]);
        assert_eq!(updater.status(), UpdateStatus::Transferring { percent: 13 });
        // Drops without a request in between: given up after a few.
        let outputs = (0..=DROPS)
            .flat_map(|_| updater.down(now()))
            .collect::<Vec<_>>();
        assert_eq!(
            statuses(&outputs).last(),
            Some(&UpdateStatus::Failed(Failure::Lost))
        );
        // Down for too long, too.
        let mut updater = started();
        updater.down(now());
        assert_eq!(updater.next_wake(), Some(now() + INTERRUPTED_WAIT));
        let outputs = updater.tick(now() + INTERRUPTED_WAIT);
        assert_eq!(statuses(&outputs), [UpdateStatus::Failed(Failure::Lost)]);
        assert_eq!(kinds(&outputs), [], "no transport to rescind on");
    }

    #[test]
    fn only_unfinished_transfers_are_offered_again() {
        let bytes = package_bytes();
        let ftab = package().ftab();
        let steps = [
            offer_ack(),
            request(0, 44),
            request(ftab.start, 4),
            request(ftab.start + 4, 4),
            request(ftab.end - 4, 4),
        ];
        // Drop the link after the offer, then after each successive reply.
        for prefix in 0..=steps.len() {
            let mut updater = Updater::new(package(), Goal::Install, now());
            let offer = updater.up(now());
            for message in &steps[..prefix] {
                updater.received(message, now());
            }
            assert!(kinds(&updater.down(now())).is_empty());
            let again = updater.up(now());
            assert_eq!(kinds(&again), [0, 1, 5]);
            assert_eq!(again[..3], offer[..3]);
            let offset = ftab.start + 2;
            let data = served(&updater.received(&request(offset, 4), now()));
            assert_eq!(data, bytes[offset as usize..offset as usize + 4]);
            assert!(updater.running(updater.version()).is_empty());
            assert!(matches!(
                updater.status(),
                UpdateStatus::Transferring { .. }
            ));
        }

        for flags in [1, 3] {
            let mut updater = started();
            updater.received(&processing(flags), now());
            updater.down(now());
            assert!(updater.up(now()).is_empty());
            let version = updater.version();
            if flags == 1 {
                assert_eq!(updater.status(), UpdateStatus::Staged);
                updater.running(version);
                assert_eq!(updater.status(), UpdateStatus::Done(version));
            } else {
                assert!(updater.running(version).is_empty());
                assert!(matches!(updater.status(), UpdateStatus::Failed(_)));
            }
        }
    }

    #[test]
    fn cancelling_rescinds_once() {
        let mut updater = started();
        let outputs = updater.cancel();
        assert_eq!(kinds(&outputs), [0x0c]);
        assert_eq!(
            statuses(&outputs),
            [UpdateStatus::Failed(Failure::Cancelled)]
        );
        assert_eq!(updater.cancel(), []);
        let mut updater = Updater::new(package(), Goal::Install, now());
        assert_eq!(kinds(&updater.cancel()), [], "no transport yet");
    }

    #[test]
    fn large_requests_are_served_as_far_as_a_message_goes() {
        let large = Package::parse(package_bytes_with(&[7; 4096])).unwrap();
        let mut updater = Updater::new(large, Goal::Install, now());
        updater.up(now());
        let outputs = updater.received(&request(0, u16::MAX), now());
        let Output::Write(response) = &outputs[0] else {
            panic!("a response");
        };
        assert_eq!(response.len(), uarp::MAX_MESSAGE);
        assert_eq!(
            response[14..16],
            u16::MAX.to_be_bytes(),
            "the request echoed"
        );
        assert_eq!(response[16..18], uarp::MAX_DATA.to_be_bytes());
    }

    #[test]
    fn nothing_is_sent_while_down() {
        let mut updater = Updater::new(package(), Goal::Install, now());
        assert_eq!(kinds(&updater.received(&request(0, 4), now())), []);
        updater.up(now());
        updater.down(now());
        assert!(!updater.is_up());
        assert_eq!(kinds(&updater.received(&request(0, 4), now())), []);
        assert_eq!(kinds(&updater.cancel()), []);
    }

    fn state(left: EarStatus, case: ChargingStatus, reported: &str) -> DeviceState {
        let mut state = DeviceState::default();
        state.apply(&Packet::EarDetection(EarDetection {
            primary: left,
            secondary: EarStatus::InCase,
        }));
        state.apply(&Packet::Battery(vec![BatteryInfo::new(
            BatteryComponent::Case,
            50,
            case,
        )]));
        state.firmware.reported = Some(reported.into());
        state
    }

    #[test]
    fn preconditions() {
        const OLD: &str = "71.2256000021000000.6663";
        let version = "9.0.348".parse().unwrap();
        let release = &Release {
            version,
            build: "9A348".into(),
            package: None,
            archive_sha256: None,
            id: None,
        };
        let ready = state(EarStatus::InCase, ChargingStatus::Charging, OLD);
        assert_eq!(check(&ready, release), Ok(()));
        let worn = state(EarStatus::InEar, ChargingStatus::Charging, OLD);
        assert_eq!(check(&worn, release), Err(Refusal::NotInCase));
        let unplugged = state(EarStatus::InCase, ChargingStatus::Discharging, OLD);
        assert_eq!(check(&unplugged, release), Ok(()), "the pods defer, not us");
        let same = state(
            EarStatus::InCase,
            ChargingStatus::Charging,
            "90.3431000025000000.6807",
        );
        assert_eq!(
            check(&same, release),
            Err(Refusal::NotNewer),
            "same major.minor"
        );
        let mut exact = same.clone();
        exact.firmware.exact = "9.0.300".parse().ok();
        assert_eq!(check(&exact, release), Ok(()), "exactly older");
        exact.firmware.exact = Some(version);
        assert_eq!(check(&exact, release), Err(Refusal::NotNewer));
        let mut unknown = ready;
        unknown.firmware.reported = None;
        assert_eq!(check(&unknown, release), Err(Refusal::VersionUnknown));
    }
}

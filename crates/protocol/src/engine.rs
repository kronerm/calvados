//! Sans-IO engine shared by both platforms: feed it the link's lifecycle,
//! packets, local playback, nearby advertisements and the time; perform the
//! returned [`Effect`]s in order, and call [`Engine::tick`] at
//! [`Engine::next_wake`].

use std::collections::BTreeMap;
use std::fmt;
use std::time::{Duration, Instant};

use crate::MacAddress;
use crate::aacp::heart_rate;
use crate::aacp::{
    Activity, AudioSource, ControlCommand, ControlId, CrashLog, Cycle, DeviceRole, EarDetection,
    HandshakeStatus, KeyType, NoiseControlMode, Packet, Routing, RoutingResponse, Uplink,
    crash_log, uplink,
};
use crate::ble;
use crate::firmware::{ExactVersion, Firmware, Release};
use crate::news::News;
use crate::pod_settings::PodSetting;
use crate::protocol::{
    self, handshake, hijack_sequence, request_notifications, session_setup_frames, set_cycle,
    set_noise_control, set_ownership,
};
use crate::settings::{Setting, Settings};
use crate::state::DeviceState;
use crate::superbinary::Package;
use crate::uarp::{self, Message, Received};
use crate::update::{self, Failure, Goal, Output, Refusal, UpdateStatus, Updater};

/// How long after the handshake, and after each retry, the startup is
/// checked ([`Engine::check_startup`]).
const STARTUP_WAIT: Duration = Duration::from_secs(2);

/// The startup check asks again at most this many times.
const STARTUP_RETRIES: u8 = 3;

/// How long a disconnection may last for the next session with the same pods
/// to start from the last one's display state ([`Engine::connected`]); a
/// primary bud handing over is back within ~6 s.
const CARRY_OVER: Duration = Duration::from_secs(60);

/// After the pods drop while not stowed, connect them this long after the
/// drop and after each attempt (a primary handover takes ~3 s), this many
/// times. Also the least gap between two connects for nearby pods (both buds
/// advertise).
const REDIAL_GAP: Duration = Duration::from_secs(3);
const REDIAL_ATTEMPTS: u8 = 3;

/// How long after a confirmed take, and after each restart,
/// [`Engine::check_stream`] runs. A healthy take streams within ~0.7 s.
const STREAM_WAIT: Duration = Duration::from_secs(1);

/// [`Engine::check_stream`] restarts at most this many times per take: a
/// restart doesn't always get a START out (docs/ownership.md).
const STREAM_RESTARTS: u8 = 10;

/// How long a start of the microphone uplink waits for audio before it's
/// sent again (superultrainc/pods measured answers up to 0.6 s).
const MIC_START_WAIT: Duration = Duration::from_millis(1500);
const MIC_START_TRIES: u8 = 3;
/// How long the uplink runs on after the last recorder left.
const MIC_LINGER: Duration = Duration::from_secs(10);

/// How long a claim waits for the pods' `OwnsConnection = 1`. They answer
/// only when the owner changes, and a host that connected first owns them
/// unannounced [rkof 0xd8618-0xd8650]; confirmations came in 73-437 ms.
const CLAIM_WAIT: Duration = Duration::from_secs(1);

/// How long UARP waits after a connect or a primary change.
const UARP_SETTLE: Duration = Duration::from_secs(5);

/// Progress is told the other hosts in steps of this many percent.
const TOLD_STEP: u8 = 1;

/// Audio ownership.
#[derive(Debug, Clone, Copy, Default)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub enum Ownership {
    #[default]
    Idle,
    /// Take requested, until the firmware confirms.
    Claiming(Handoff),
    /// We hold the audio: the firmware confirmed it, we're streaming, or
    /// we're the only host. Leaving it drops the ear pause and the stream
    /// watch with it.
    Owning(Held),
}

/// The handoff from the other hosts, while claiming.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub enum Handoff {
    /// No other host known yet: sent once one is.
    Pending,
    /// Sent then; unanswered for [`CLAIM_WAIT`], we already owned them.
    Sent { at: Instant },
}

/// What goes with holding the audio.
#[derive(Debug, Clone, Copy, Default)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct Held {
    playback: Playback,
    stream: Stream,
}

/// Our playback while we hold the audio.
#[derive(Debug, Clone, Copy, Default)]
#[cfg_attr(test, derive(PartialEq, Eq))]
enum Playback {
    #[default]
    AsIs,
    /// The ear rule paused it: resume once both buds are back in.
    EarPaused,
}

/// Our A2DP stream after a confirmed take, for [`Engine::check_stream`].
#[derive(Debug, Clone, Copy, Default)]
#[cfg_attr(test, derive(PartialEq, Eq))]
enum Stream {
    #[default]
    Unwatched,
    /// Not reported streaming yet; restarted this many times, checked at
    /// `check`.
    Awaited { restarts: u8, check: Instant },
}

impl Ownership {
    /// Holding or claiming the link.
    pub fn is_held(self) -> bool {
        !matches!(self, Self::Idle)
    }
}

impl fmt::Display for Ownership {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Idle => "not-owning",
            Self::Claiming(_) => "claiming",
            Self::Owning(_) => "owning",
        })
    }
}

/// What plays on this host, as the platform last reported it (a call over
/// media). Its starts take the audio; a bud going into an ear while it plays
/// can too ([`Engine::ear_take`]).
#[derive(Debug, Clone, Copy, Default)]
pub enum LocalAudio {
    #[default]
    Silent,
    Media,
    Call,
}

/// What the pods last said about who owns the connection. They tell a host
/// only when the owner changes (the last host to write `OwnsConnection = 1`
/// wins at once; writing 0 hands it to the other: docs/firmware.md), so a
/// claim while they count us as owner gets no answer.
#[derive(Debug, Clone, Copy, Default)]
enum PodsOwner {
    Us,
    #[default]
    NotUs,
}

#[derive(Debug, Clone)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub enum Effect {
    /// Send raw AACP bytes.
    Send(Vec<u8>),
    /// Route audio here: connect the A2DP sink and let the OS stream to it.
    RouteAudio,
    /// Stop streaming to the pods (keep the link), so the device that owns
    /// the audio keeps it. Also the platform's default when the pods connect.
    ReleaseAudio,
    /// The session is dead (the pods never answered): close the AACP
    /// connection, report [`Engine::disconnected`], and open a new one.
    Reconnect,
    /// Connect (page) the pods: they're nearby, or dropped unexpectedly.
    /// A no-op if they already are.
    ConnectPods(MacAddress),
    /// Restart the A2DP stream: it didn't start after a take (a start sent
    /// while the pods were still switching gets lost, or the pods' remote
    /// suspend stays in place).
    RestartStream,
    /// The local MAC was learned from the pods; persist it.
    LearnedLocalMac(MacAddress),
    /// One of the pods' proximity keys, as sent: the IRK (least significant
    /// byte first) recognises their BLE advertisement, the encryption key
    /// decrypts its case level ([`crate::ble`]). Persist it, keyed by pods
    /// and kind, for [`Engine::nearby`].
    LearnedKey {
        pods: MacAddress,
        kind: KeyType,
        key: [u8; 16],
    },
    /// Pause local media playback (a bud left an ear).
    Pause,
    /// Resume the playback [`Effect::Pause`] paused.
    Resume,
    /// The microphone's coded frames, in order ([`uplink::CONFIG`]).
    Mic(Vec<uplink::Unit>),
    /// Only for the client that requested it.
    HeartRate(heart_rate::Sample),
    /// Lower this host's media volume: the user started speaking with
    /// Conversation Awareness on, while we play.
    Duck,
    /// Restore the volume [`Effect::Duck`] lowered.
    Unduck,
    /// One bud's saved crash logs, as sent ([`crash_log::records`]): keep
    /// them, as `pods`' and `bud`'s (1 or 2).
    CrashLog {
        pods: MacAddress,
        bud: u8,
        data: Vec<u8>,
    },
}

/// What we know of this host's MAC, needed for the peer hijack.
#[derive(Debug, Clone, Copy, Default)]
enum LocalMac {
    #[default]
    Unknown,
    /// The session's first announced host: the pods announce the new
    /// connection, us, first (every capture). Used, not persisted.
    Inferred(MacAddress),
    /// Configured, or confirmed by being the only host.
    Known(MacAddress),
}

impl LocalMac {
    fn get(self) -> Option<MacAddress> {
        match self {
            Self::Unknown => None,
            Self::Inferred(mac) | Self::Known(mac) => Some(mac),
        }
    }
}

#[derive(Debug, Default)]
pub struct Engine {
    settings: Settings,
    local_mac: LocalMac,
    link: Link,
    /// The session's state; after it, kept for display and the next one.
    state: DeviceState,
    local_audio: LocalAudio,
    /// A program records from the pods' microphone ([`Engine::record`]).
    recording: bool,
    /// This host's firmware update; kept across sessions with the same pods.
    update: Option<Update>,
    /// The pods whose crash logs this run kept: fetching doesn't clear
    /// them, and they're announced again every session.
    crash_logs_kept: Option<MacAddress>,
    /// The last pods' firmware, kept past [`CARRY_OVER`]: the pods serve
    /// UARP to one host per link, the first to ask, so the exact version is
    /// asked only while unknown (or after the pods report another build).
    firmware_known: Option<(MacAddress, Firmware)>,
    /// The catalog's latest release for the pods: their `0x1D` build
    /// matching it tells the exact version without UARP.
    latest: Option<Release>,
}

/// The AACP session.
#[derive(Debug)]
enum Link {
    Up(Session),
    /// After the last session (`None`: never up), and the last connect we
    /// asked for.
    Down {
        last: Option<Ended>,
        dial: Option<Dial>,
    },
}

impl Default for Link {
    fn default() -> Self {
        Self::Down {
            last: None,
            dial: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Ended {
    pods: MacAddress,
    at: Instant,
}

/// An [`Effect::ConnectPods`] (or the drop that schedules the first), and
/// how many redials are left after it.
#[derive(Debug, Clone, Copy)]
struct Dial {
    at: Instant,
    redials: u8,
}

/// The microphone uplink in this session ([`crate::aacp::uplink`]).
#[derive(Debug, Clone, Copy, Default)]
#[cfg_attr(test, derive(PartialEq, Eq))]
enum Mic {
    #[default]
    Stopped,
    /// Start sent, no audio yet; sent again at `check`, a few times.
    Starting { tries: u8, check: Instant },
    /// Audio comes. `until`: nobody records any more; stopped then, unless
    /// somebody does again.
    Running { until: Option<Instant> },
    /// The pods never answered the starts: not again until asked anew.
    Failed,
}

#[derive(Debug, Default)]
enum HeartRate {
    #[default]
    Off,
    Discovering,
    Requested(Subscription),
}

#[derive(Debug)]
struct Subscription {
    service: u8,
    stream: u32,
    last: u32,
    ack: SensorAck,
}

#[derive(Debug)]
enum SensorAck {
    Waiting,
    EarlyReport(u32),
    Retried,
    Received,
}

/// What lives as long as one AACP session.
#[derive(Debug)]
struct Session {
    pods: MacAddress,
    ownership: Ownership,
    pods_owner: PodsOwner,
    startup: Startup,
    uarp: Uarp,
    /// The update status last told the other hosts.
    told: Option<UpdateStatus>,
    crash_logs: CrashLogs,
    /// Our volume is lowered for Conversation Awareness.
    ducked: bool,
    mic: Mic,
    sensor_seq: u8,
    heart_rate: HeartRate,
}

impl Session {
    fn sensor_request(&mut self, period: Option<u32>) -> Effect {
        Effect::Send(heart_rate::request(&mut self.sensor_seq, period))
    }

    fn new(pods: MacAddress, now: Instant) -> Self {
        Self {
            pods,
            ownership: Ownership::Idle,
            pods_owner: PodsOwner::NotUs,
            startup: Startup {
                phase: Phase::Sent,
                retries: 0,
                check: Some(now + STARTUP_WAIT),
            },
            uarp: Uarp {
                hold: Some(now + UARP_SETTLE),
                query: VersionQuery::Due,
                id: 0,
            },
            told: None,
            crash_logs: CrashLogs::Quiet,
            ducked: false,
            mic: Mic::Stopped,
            sensor_seq: 0,
            heart_rate: HeartRate::Off,
        }
    }
}

/// This session's startup: how far the pods have answered, how often it
/// was asked again, and when it's checked next (`None`: not again).
#[derive(Debug, Clone, Copy)]
struct Startup {
    phase: Phase,
    retries: u8,
    check: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    /// Handshake sent, no ack: sessions opened right after the pods boot
    /// can stay silent.
    Sent,
    /// Acked, and nothing else since. Once the pods sent nothing more for 53
    /// minutes (Oct 18 13:36:54), not even a noise mode's echo, where a new
    /// connection worked at once.
    Acked,
    /// Answering since the ack (the settings half can take ~20-35 s:
    /// docs/session-start.md).
    Answering,
}

/// The pods' saved crash logs in this session: asked for once announced
/// and the session settled, as UARP waits for, then collected per bud.
#[derive(Debug)]
enum CrashLogs {
    Quiet,
    Announced,
    Requested(BTreeMap<u8, Vec<u8>>),
    Done,
}

/// UARP in this session.
#[derive(Debug, Clone, Copy)]
struct Uarp {
    /// None before this: right after a connect or a primary change (a UARP
    /// frame reaching a bud that isn't primary aborts it).
    hold: Option<Instant>,
    query: VersionQuery,
    /// For the engine's own messages (the updater counts its own).
    id: u16,
}

/// The session's running-version query.
#[derive(Debug, Clone, Copy)]
enum VersionQuery {
    Due,
    Sent,
    /// Its answer, for hosts that join.
    Answered(ExactVersion),
}

/// This host's firmware update.
#[derive(Debug)]
enum Update {
    /// The platform fetches the package for this release.
    Downloading(Release, Goal),
    Running(Updater),
    /// Ended before it ran.
    Failed(Failure),
}

impl Update {
    /// Done or failed (a refusal included): nothing left to resume.
    fn is_over(&self) -> bool {
        matches!(
            self.status(),
            UpdateStatus::Done(_) | UpdateStatus::Failed(_)
        )
    }

    fn status(&self) -> UpdateStatus {
        match self {
            Self::Downloading(..) => UpdateStatus::Downloading,
            Self::Running(updater) => updater.status(),
            Self::Failed(failure) => UpdateStatus::Failed(*failure),
        }
    }
}

impl Engine {
    pub fn new(local_mac: Option<MacAddress>, settings: Settings) -> Self {
        Self {
            settings,
            local_mac: local_mac.map_or(LocalMac::Unknown, LocalMac::Known),
            ..Self::default()
        }
    }

    pub fn settings(&self) -> Settings {
        self.settings
    }

    /// Change a setting; the platform stores it.
    pub fn set(&mut self, setting: Setting, enabled: bool) {
        tracing::info!(?setting, enabled, "setting changed");
        self.settings.set(setting, enabled);
    }

    /// An AACP session is up.
    pub fn is_connected(&self) -> bool {
        matches!(self.link, Link::Up(_))
    }

    pub fn state(&self) -> &DeviceState {
        &self.state
    }

    pub fn ownership(&self) -> Ownership {
        self.session().map_or(Ownership::Idle, |s| s.ownership)
    }

    pub fn local_mac(&self) -> Option<MacAddress> {
        self.local_mac.get()
    }

    fn session(&self) -> Option<&Session> {
        match &self.link {
            Link::Up(session) => Some(session),
            Link::Down { .. } => None,
        }
    }

    fn session_mut(&mut self) -> Option<&mut Session> {
        match &mut self.link {
            Link::Up(session) => Some(session),
            Link::Down { .. } => None,
        }
    }

    /// The pods of the current or last session.
    fn pods(&self) -> Option<MacAddress> {
        match &self.link {
            Link::Up(session) => Some(session.pods),
            Link::Down { last, .. } => last.map(|last| last.pods),
        }
    }

    fn set_ownership(&mut self, ownership: Ownership) {
        if let Some(session) = self.session_mut() {
            session.ownership = ownership;
        }
    }

    /// An AACP session with `pods` opened: starts it from scratch but for a
    /// known local MAC and, for the same pods within [`CARRY_OVER`], the
    /// display state ([`DeviceState::carried_over`]). Sends the handshake.
    pub fn connected(&mut self, pods: MacAddress, now: Instant) -> Vec<Effect> {
        let same = self.pods() == Some(pods);
        let recent = match &self.link {
            Link::Up(_) => true,
            Link::Down { last, .. } => {
                last.is_some_and(|last| now.saturating_duration_since(last.at) <= CARRY_OVER)
            }
        };
        let carry_over = same && recent;
        tracing::info!(%pods, carry_over, "session opened, handshaking");
        if let LocalMac::Inferred(_) = self.local_mac {
            self.local_mac = LocalMac::Unknown;
        }
        self.state = match carry_over {
            true => self.state.carried_over(),
            false => DeviceState::default(),
        };
        if let Some((_, firmware)) = self
            .firmware_known
            .as_ref()
            .filter(|(known, _)| *known == pods)
            && self.state.firmware.exact.is_none()
        {
            self.state.firmware = firmware.clone();
        }
        // A running or staged update carries on once the session settles;
        // one that's over (done, failed, refused) has been seen and makes way
        // for the firmware.
        self.update = self
            .update
            .take()
            .filter(|update| same && !update.is_over());
        self.link = Link::Up(Session::new(pods, now));
        vec![Effect::Send(handshake())]
    }

    /// The AACP session ended. Unless both buds were put away (the case
    /// closing), the drop was unexpected: the pods page back only the host
    /// that last had the audio, and the OS doesn't retry soon (BlueZ: not
    /// after a primary bud handing over; Android: never), so redial.
    pub fn disconnected(&mut self, now: Instant) {
        let Some(pods) = self.session().map(|session| session.pods) else {
            return;
        };
        let redial = self.settings.auto_connect && !self.state.is_stowed();
        tracing::info!(redial, "session ended");
        self.firmware_known = Some((pods, self.state.firmware.clone()));
        self.link = Link::Down {
            last: Some(Ended { pods, at: now }),
            dial: redial.then_some(Dial {
                at: now,
                redials: REDIAL_ATTEMPTS,
            }),
        };
        // Nothing to tell anyone without a session.
        if let Some(updater) = self.updater() {
            updater.down(now);
        }
    }

    /// An Apple proximity pairing advertisement from `address`, with its
    /// manufacturer data (from the type byte). From pods of ours (by `keys`):
    /// take the case's level from it, and connect them unless connected or
    /// put away (lid closed, the advertising bud in the case; they advertise
    /// while charging).
    pub fn nearby(
        &mut self,
        address: [u8; 6],
        advertisement: &[u8],
        keys: impl IntoIterator<Item = (MacAddress, ble::PodsKeys)>,
        now: Instant,
    ) -> Vec<Effect> {
        let Some((pods, keys)) = ble::identify(address, keys) else {
            return Vec::new();
        };
        tracing::debug!(
            %pods,
            hosts = ?ble::Proximity::parse(advertisement).and_then(ble::Proximity::hosts),
            data = ?crate::aacp::HexDump(advertisement),
            "our pods advertising"
        );
        if self.pods().is_none_or(|ours| ours == pods) {
            let level = keys
                .encryption
                .and_then(|key| ble::case_level(advertisement, &key));
            if let Some(level) = level {
                self.state.advertised_case_level(level);
            }
        }
        let Link::Down { dial, .. } = self.link else {
            return Vec::new();
        };
        if !self.settings.auto_connect || dial.is_some_and(|dial| now < dial.at + REDIAL_GAP) {
            return Vec::new();
        }
        let proximity = ble::Proximity::parse(advertisement);
        if proximity.is_some_and(|proximity| !proximity.out()) {
            tracing::debug!(%pods, ?proximity, "pods nearby, in the closed case");
            return Vec::new();
        }
        tracing::info!(%pods, ?proximity, "pods nearby: connecting");
        self.dial(pods, now, dial.map_or(0, |dial| dial.redials))
    }

    /// Connect `pods` now, with this many redials left.
    fn dial(&mut self, pods: MacAddress, now: Instant, redials: u8) -> Vec<Effect> {
        if let Link::Down { dial, .. } = &mut self.link {
            *dial = Some(Dial { at: now, redials });
        }
        vec![Effect::ConnectPods(pods)]
    }

    /// When [`Engine::tick`] has something to do next.
    pub fn next_wake(&self) -> Option<Instant> {
        let session = self.session().map(|session| {
            let stream = match session.ownership {
                Ownership::Owning(Held {
                    stream: Stream::Awaited { check, .. },
                    ..
                }) => Some(check),
                _ => None,
            };
            let claim = match session.ownership {
                Ownership::Claiming(Handoff::Sent { at }) => Some(at + CLAIM_WAIT),
                _ => None,
            };
            let uarp = session.uarp.hold.filter(|_| {
                self.uarp_waits() || matches!(session.crash_logs, CrashLogs::Announced)
            });
            let mic = match session.mic {
                Mic::Starting { check, .. } => Some(check),
                Mic::Running { until } => until,
                Mic::Stopped | Mic::Failed => None,
            };
            [session.startup.check, stream, claim, uarp, mic]
        });
        let update = match &self.update {
            Some(Update::Running(updater)) => updater.next_wake(),
            _ => None,
        };
        session
            .into_iter()
            .flatten()
            .chain([self.redial_at(), update])
            .flatten()
            .min()
    }

    /// Run what's due by `now`.
    pub fn tick(&mut self, now: Instant) -> Vec<Effect> {
        let due = |at: Option<Instant>| at.is_some_and(|at| at <= now);
        let startup = match due(self.session().and_then(|s| s.startup.check)) {
            true => self.check_startup(now),
            false => Vec::new(),
        };
        let claim = self.check_claim(now);
        let stream = self.check_stream(now);
        let redial = match due(self.redial_at()) {
            true => self.redial(now),
            false => Vec::new(),
        };
        let update = self.with_updater(|updater| updater.tick(now));
        let uarp = self.settle_uarp(now);
        let crash_logs = self.ask_crash_logs(now);
        let mic = self.check_mic(now);
        startup
            .into_iter()
            .chain(mic)
            .chain(claim)
            .chain(stream)
            .chain(redial)
            .chain(update)
            .chain(uarp)
            .chain(crash_logs)
            .collect()
    }

    fn redial_at(&self) -> Option<Instant> {
        match self.link {
            Link::Down {
                dial: Some(Dial { at, redials: 1.. }),
                ..
            } if self.settings.auto_connect => Some(at + REDIAL_GAP),
            _ => None,
        }
    }

    fn redial(&mut self, now: Instant) -> Vec<Effect> {
        let Link::Down {
            last: Some(last),
            dial: Some(dial),
        } = self.link
        else {
            return Vec::new();
        };
        // `Instant` stops during a suspend: a long `since_drop` is one.
        tracing::info!(
            pods = %last.pods,
            since_drop = ?now.saturating_duration_since(last.at),
            "pods dropped unexpectedly: connecting"
        );
        self.dial(last.pods, now, dial.redials.saturating_sub(1))
    }

    /// Set the noise control mode; the pods echo it back.
    pub fn set_noise_mode(&mut self, mode: NoiseControlMode) -> Vec<Effect> {
        if !self.is_connected() {
            return Vec::new();
        }
        tracing::info!(?mode, "setting the noise mode");
        vec![Effect::Send(set_noise_control(mode))]
    }

    /// Set the modes press and hold cycles through. The pods never report
    /// it, so it's shown as set and told the other hosts.
    pub fn set_cycle(&mut self, cycle: Cycle) -> Vec<Effect> {
        if !self.is_connected() {
            return Vec::new();
        }
        tracing::info!(?cycle, "setting the press-and-hold cycle");
        self.state.cycle = Some(cycle);
        std::iter::once(Effect::Send(set_cycle(cycle)))
            .chain(self.tell(News::Cycle(cycle)))
            .collect()
    }

    /// Set one of the pods' settings; shown once they report it.
    pub fn set_pod(&mut self, setting: PodSetting, raw: u8) -> Vec<Effect> {
        if !self.is_connected() || setting.text(raw).is_none() {
            return Vec::new();
        }
        tracing::info!(?setting, raw, "setting the pods' setting");
        // The pods report a change to the other hosts only.
        self.state.pods.reported(setting.id(), raw);
        let off = setting == PodSetting::ConversationAwareness && raw != 1;
        std::iter::once(Effect::Send(protocol::control(
            setting.id(),
            [raw, 0, 0, 0],
        )))
        .chain(off.then(|| self.unduck()).flatten())
        .collect()
    }

    /// Rename the pods (at most 32 bytes); they report the new name.
    pub fn rename(&mut self, name: &str) -> Vec<Effect> {
        let name = name.trim();
        if !self.is_connected() || name.is_empty() || name.len() > 32 {
            return Vec::new();
        }
        tracing::info!(name, "renaming the pods");
        // The pods tell no host until their next settings burst.
        self.state.name = Some(name.to_owned());
        std::iter::once(Effect::Send(protocol::rename(name)))
            .chain(self.tell(News::Name(name.to_owned())))
            .collect()
    }

    /// Conversation Awareness' level (0x4B): 1-2 the user started speaking,
    /// 6, 8, 9 back to normal (LibrePods). Ducks only media playing here.
    fn conversation(&mut self, level: u8) -> Vec<Effect> {
        if !self.state.pods.is_on(PodSetting::ConversationAwareness) {
            return Vec::new();
        }
        let playing = self
            .our_activity()
            .is_some_and(|activity| activity.contains(Activity::MEDIA));
        match level {
            1 | 2 if playing => match self.session_mut() {
                Some(session) if !session.ducked => {
                    session.ducked = true;
                    tracing::info!(level, "speaking: ducking");
                    vec![Effect::Duck]
                }
                _ => Vec::new(),
            },
            6 | 8 | 9 => self.unduck().into_iter().collect(),
            _ => Vec::new(),
        }
    }

    /// Restore a ducked volume, once.
    fn unduck(&mut self) -> Option<Effect> {
        let session = self.session_mut()?;
        std::mem::take(&mut session.ducked).then(|| {
            tracing::info!("restoring the volume");
            Effect::Unduck
        })
    }

    pub fn handle(&mut self, packet: Packet, now: Instant) -> Vec<Effect> {
        if let Some(session) = self.session_mut()
            && let Phase::Acked = session.startup.phase
            && !matches!(packet, Packet::HandshakeAck(_))
        {
            session.startup.phase = Phase::Answering;
        }
        let previous_ears = self.state.ear_detection;
        let previous_primary = self.state.primary_bud;
        let was_stowed = self.state.is_stowed();
        let was_in_case = self.state.in_case();
        self.state.apply(&packet);
        let learned = self.learn_local_mac(&packet).map(Effect::LearnedLocalMac);
        let reaction = match packet {
            // The firmware's word on who owns the link is final.
            Packet::Control(ControlCommand {
                id: ControlId::OwnsConnection,
                value: [owns, ..],
            }) => {
                tracing::info!(owns = owns != 0, was = %self.ownership(), "firmware ownership");
                let (owner, reaction) = match owns {
                    0 => (PodsOwner::NotUs, self.release()),
                    _ => (PodsOwner::Us, self.confirm(now)),
                };
                if let Some(session) = self.session_mut() {
                    session.pods_owner = owner;
                }
                reaction
            }
            Packet::AudioSource(source) => self
                .stale_uplink(source)
                .into_iter()
                .chain(self.track_audio_source(source))
                .collect(),
            Packet::ProximityKeys(keys) => keys
                .iter()
                .filter_map(|key| {
                    Some(Effect::LearnedKey {
                        pods: self.pods()?,
                        kind: key.kind,
                        key: key.data.as_slice().try_into().ok()?,
                    })
                })
                .collect(),
            // The rest of the setup goes out only now (see
            // [`session_setup_frames`]); a retried handshake's ack resends it.
            Packet::HandshakeAck(HandshakeStatus::Refused(status)) => {
                // Not ours: the startup check reconnects.
                tracing::warn!(status = format_args!("{status:#x}"), "handshake refused");
                Vec::new()
            }
            Packet::HandshakeAck(HandshakeStatus::Accepted) => {
                if let Some(session) = self.session_mut()
                    && let Phase::Sent = session.startup.phase
                {
                    session.startup.phase = Phase::Acked;
                    session.startup.retries = 0;
                }
                session_setup_frames()
                    .into_iter()
                    .map(Effect::Send)
                    .collect()
            }
            Packet::EarDetection(ears) => {
                let media = self.ear_media(previous_ears, ears);
                // Taken out of the case: what waited for it.
                let alone = match was_stowed && !self.state.is_stowed() {
                    true => self.take_if_alone(),
                    false => Vec::new(),
                };
                // Both put in the case: let go, so playing here again comes
                // out of this host's own speakers, as on iOS.
                let put_away = match !was_in_case && self.state.in_case() {
                    true => self
                        .stop_heart_rate()
                        .into_iter()
                        .chain(self.release())
                        .collect(),
                    false => Vec::new(),
                };
                let worn = match !previous_ears.is_some_and(EarDetection::any_in_ear)
                    && ears.any_in_ear()
                {
                    true => self.ear_take(now),
                    false => Vec::new(),
                };
                media
                    .into_iter()
                    .chain(alone)
                    .chain(put_away)
                    .chain(worn)
                    .collect()
            }
            // Only when the hosts change: a list (a host joined) or a host
            // leaving, not the per-device updates of a burst.
            Packet::ConnectedDevices(_) => {
                let take = self.take_if_alone();
                take.into_iter().chain(self.share()).collect()
            }
            Packet::DeviceConnection(device)
                if matches!(device.role, DeviceRole::Host) && !device.connected =>
            {
                self.take_if_alone()
            }
            Packet::RoutingResponse(RoutingResponse {
                kind: Routing::YieldRequest,
                ..
            }) => self.yield_audio(),
            Packet::RoutingResponse(RoutingResponse {
                kind: Routing::PeerMedia { streaming },
                from,
            }) => {
                tracing::info!(?from, streaming, "peer reports its playback");
                Vec::new()
            }
            Packet::PrimaryBud(primary) if previous_primary != Some(primary.bud) => {
                self.primary_changes(now)
            }
            Packet::Uarp(message) => self.uarp_received(&message, now),
            Packet::Uplink(Uplink::Audio(units)) => self.mic_audio(units),
            Packet::Uplink(Uplink::Control(body)) => {
                tracing::debug!(body = ?crate::aacp::HexDump(&body), "mic: the pods' answer");
                Vec::new()
            }
            Packet::DeviceInformation(_) => self.identify(),
            Packet::ConversationAwareness(level) => self.conversation(level),
            Packet::CrashLog(log) => self.crash_log(log),
            Packet::Sensor(sensor) => self.sensor(sensor),
            Packet::RoutingResponse(RoutingResponse {
                kind: Routing::News(news),
                from,
            }) => {
                tracing::info!(?from, ?news, "news from another calvados host");
                match news {
                    News::Firmware(exact) => self.running_firmware(exact),
                    // Kept by the state, for display.
                    News::Update(_) | News::Cycle(_) | News::Name(_) => Vec::new(),
                }
            }
            Packet::RoutingResponse(RoutingResponse {
                kind: Routing::HijackDeclined,
                ..
            }) => {
                tracing::info!("audio handoff declined");
                self.set_ownership(Ownership::Idle);
                vec![Effect::ReleaseAudio]
            }
            _ => Vec::new(),
        };
        let handoff = self.notify_peers(now);
        let uarp = self.settle_uarp(now);
        let crash_logs = self.ask_crash_logs(now);
        let mic = self.check_mic(now);
        learned
            .into_iter()
            .chain(reaction)
            .chain(mic)
            .chain(handoff)
            .chain(uarp)
            .chain(crash_logs)
            .collect()
    }

    /// Nobody else is connected to the pods: take the audio. There's no peer
    /// to hand off from, so nothing is sent to the firmware. Not while the
    /// buds are in the case (or their ears not known yet): pods connected in
    /// the case took the audio from other headphones; taking them out does.
    fn take_if_alone(&mut self) -> Vec<Effect> {
        let alone = self
            .local_mac
            .get()
            .is_some_and(|local| self.state.sole_host() == Some(local));
        if !alone || self.ownership().is_held() || self.state.is_stowed() {
            return Vec::new();
        }
        tracing::info!("only device connected to the pods: taking audio");
        self.own();
        vec![Effect::RouteAudio]
    }

    /// [`STARTUP_WAIT`] after the handshake, and again after each check
    /// that asked for something. Without an ack, gives up on the session
    /// ([`Effect::Reconnect`]): a handshake again on the same channel only
    /// gets "already open" (docs/session-start.md), a new one answers at
    /// once. Acked but without battery, requests notifications again, a few
    /// times.
    fn check_startup(&mut self, now: Instant) -> Vec<Effect> {
        // Live: carried-over levels don't count as this session's burst.
        let live = self.state.battery.is_live();
        let Some(startup) = self.session_mut().map(|session| &mut session.startup) else {
            return Vec::new();
        };
        // What to ask again, why, and whether to give up on the session
        // once asked enough.
        let (frame, missing, gives_up) = match (startup.phase, live) {
            (Phase::Sent, _) => {
                startup.check = None;
                tracing::warn!("no handshake ack: reconnecting");
                return vec![Effect::Reconnect];
            }
            (Phase::Acked, _) => (
                request_notifications(),
                "nothing since the handshake ack",
                true,
            ),
            (Phase::Answering, false) => (
                request_notifications(),
                "no battery since the handshake",
                false,
            ),
            (Phase::Answering, true) => {
                startup.check = None;
                return Vec::new();
            }
        };
        if startup.retries >= STARTUP_RETRIES {
            startup.check = None;
            if !gives_up {
                return Vec::new();
            }
            tracing::warn!(missing, "the pods never answered: reconnecting");
            return vec![Effect::Reconnect];
        }
        tracing::info!(missing, "asking the pods again");
        startup.retries += 1;
        startup.check = Some(now + STARTUP_WAIT);
        vec![Effect::Send(frame)]
    }

    /// What plays here now; its starts take the audio (a call's also over
    /// media already playing).
    pub fn local_audio(&mut self, audio: LocalAudio, now: Instant) -> Vec<Effect> {
        let before = std::mem::replace(&mut self.local_audio, audio);
        match (before, audio) {
            (LocalAudio::Call, _)
            | (_, LocalAudio::Silent)
            | (LocalAudio::Media, LocalAudio::Media) => Vec::new(),
            (_, LocalAudio::Call) => self.call_started(now),
            (LocalAudio::Silent, LocalAudio::Media) => self.media_started(now),
        }
    }

    /// Whether a program records from the pods' microphone. Started once
    /// the session answers; kept [`MIC_LINGER`] past the last recorder, so
    /// recordings close together share a start.
    pub fn record(&mut self, recording: bool, now: Instant) -> Vec<Effect> {
        self.recording = recording;
        self.check_mic(now)
    }

    fn wearing(&self) -> bool {
        let Some((left, right)) = self.state.ears() else {
            return false;
        };
        let battery = &self.state.battery;
        [(left, battery.left), (right, battery.right)]
            .into_iter()
            .any(|(ear, reading)| {
                matches!(ear, crate::aacp::EarStatus::InEar)
                    && reading.is_some_and(|r| {
                        !matches!(r.status, Some(crate::aacp::ChargingStatus::Disconnected))
                    })
            })
    }

    /// Discover on demand, even on an already open link.
    pub fn start_heart_rate(&mut self) -> Result<Effect, &'static str> {
        let firmware = &self.state.firmware;
        if !matches!(firmware.model.as_deref(), Some("A3063" | "A3064"))
            || !firmware.version().is_some_and(|v| v.major == 9)
        {
            return Err("heart rate needs AirPods Pro 3 running firmware 9");
        }
        if !self.wearing() {
            return Err("put at least one AirPod in your ear");
        }
        let session = self.session_mut().ok_or("the AirPods aren't connected")?;
        if !matches!(session.heart_rate, HeartRate::Off) {
            return Err("heart rate is already in use");
        }
        session.heart_rate = HeartRate::Discovering;
        Ok(session.sensor_request(None))
    }

    pub fn monitoring_heart_rate(&self) -> bool {
        self.session()
            .is_some_and(|s| !matches!(s.heart_rate, HeartRate::Off))
    }

    pub fn stop_heart_rate(&mut self) -> Vec<Effect> {
        let Some(session) = self.session_mut() else {
            return Vec::new();
        };
        match std::mem::take(&mut session.heart_rate) {
            HeartRate::Requested(_) => vec![session.sensor_request(Some(0))],
            _ => Vec::new(),
        }
    }

    fn sensor(&mut self, sensor: heart_rate::Sensor) -> Vec<Effect> {
        use heart_rate::{Event, Sensor};
        let Sensor { seq, stream, event } = sensor;
        let wearing = self.wearing();
        let Some(session) = self.session_mut() else {
            return Vec::new();
        };
        match (&mut session.heart_rate, event) {
            (HeartRate::Discovering, Event::Descriptors(list)) => {
                let mut ids = list.iter().filter_map(|&(id, valid)| valid.then_some(id));
                let Some(service) = ids.next() else {
                    return Vec::new();
                };
                if !wearing
                    || ids.next().is_some()
                    || list.contains(&(service, false))
                    || !(1..128).contains(&service)
                {
                    return self.stop_heart_rate();
                }
                session.heart_rate = HeartRate::Requested(Subscription {
                    service,
                    stream,
                    last: seq,
                    ack: SensorAck::Waiting,
                });
                return vec![session.sensor_request(Some(1_000_000))];
            }
            (HeartRate::Requested(s), Event::Descriptors(list)) if s.stream == stream => {
                if list.contains(&(s.service, false))
                    || list.iter().any(|&(id, valid)| valid && id != s.service)
                {
                    return self.stop_heart_rate();
                }
            }
            (HeartRate::Requested(s), Event::Ack(id))
                if id == s.service && (stream == 0 || stream == s.stream) && seq > s.last =>
            {
                s.ack = SensorAck::Received;
                s.last = seq;
            }
            (HeartRate::Requested(s), Event::Report(id, reading))
                if id == s.service && stream == s.stream && seq > s.last =>
            {
                match s.ack {
                    SensorAck::Received => {
                        s.last = seq;
                        if wearing && let Some(sample) = reading {
                            return vec![Effect::HeartRate(sample)];
                        }
                    }
                    // The reports can start without the reply. Ask once more.
                    SensorAck::Waiting => s.ack = SensorAck::EarlyReport(seq),
                    SensorAck::EarlyReport(first) if seq > first && wearing => {
                        s.ack = SensorAck::Retried;
                        return vec![session.sensor_request(Some(1_000_000))];
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// Stop the streams the pods would otherwise keep running.
    pub fn closing(&mut self) -> Vec<Effect> {
        let mut effects = self.stop_heart_rate();
        let Some(session) = self.session_mut() else {
            return Vec::new();
        };
        if matches!(
            std::mem::take(&mut session.mic),
            Mic::Starting { .. } | Mic::Running { .. }
        ) {
            effects.push(Effect::Send(uplink::stop()));
        }
        effects
    }

    /// The pods run an uplink for us that we don't: left from a session
    /// that ended without a stop (they keep it across a reconnect, and the
    /// other host then gets no audio: Dec 25). Stop it, once per report.
    fn stale_uplink(&mut self, source: AudioSource) -> Vec<Effect> {
        let ours = self.local_mac.get() == Some(source.mac) && source.kind.contains(Activity::MIC);
        let stopped = self
            .session()
            .is_some_and(|session| matches!(session.mic, Mic::Stopped | Mic::Failed));
        if !(ours && stopped) {
            return Vec::new();
        }
        tracing::warn!("mic: the pods run an uplink for us that we didn't start: stopping it");
        vec![Effect::Send(uplink::stop())]
    }

    /// Start, start again or stop the uplink, as due.
    fn check_mic(&mut self, now: Instant) -> Vec<Effect> {
        let streaming = self.streaming_here();
        // The pods give the audio to the host that starts the uplink
        // (Dec 25: a start on standby cut the phone's stream 0.8 s later),
        // so only while it's ours; and nobody speaks into buds in the case.
        let ours = matches!(self.ownership(), Ownership::Owning(_)) && !self.state.in_case();
        let recording = self.recording && ours;
        let Some(session) = self.session_mut() else {
            return Vec::new();
        };
        let answering = matches!(session.startup.phase, Phase::Answering);
        let start = |tries| {
            tracing::info!(tries, "mic: starting the uplink");
            let check = now + MIC_START_WAIT;
            (Mic::Starting { tries, check }, vec![uplink::start()])
        };
        let (mic, frames) = match session.mic {
            Mic::Stopped if recording && answering => start(1),
            Mic::Starting { .. } if !recording => (Mic::Stopped, vec![uplink::stop()]),
            Mic::Starting { tries, check } if check <= now && tries >= MIC_START_TRIES => {
                tracing::warn!("mic: the pods never sent audio");
                (Mic::Failed, vec![uplink::stop()])
            }
            Mic::Starting { tries, check } if check <= now => start(tries + 1),
            Mic::Running { .. } if !ours => {
                tracing::info!("mic: stopping the uplink: the audio isn't here");
                (Mic::Stopped, vec![uplink::stop()])
            }
            Mic::Running { until: None } if !recording => {
                let until = Some(now + MIC_LINGER);
                (Mic::Running { until }, Vec::new())
            }
            Mic::Running { until: Some(_) } if recording => {
                (Mic::Running { until: None }, Vec::new())
            }
            Mic::Running { until: Some(until) } if until <= now => {
                tracing::info!("mic: stopping the uplink");
                (Mic::Stopped, vec![uplink::stop()])
            }
            Mic::Failed if !recording => (Mic::Stopped, Vec::new()),
            mic => (mic, Vec::new()),
        };
        let stopped = matches!(session.mic, Mic::Running { .. }) && matches!(mic, Mic::Stopped);
        session.mic = mic;
        // The uplink's end can break the A2DP stream: start it anew.
        let restart = (stopped && streaming).then_some(Effect::RestartStream);
        frames
            .into_iter()
            .map(Effect::Send)
            .chain(restart)
            .collect()
    }

    /// The pods' microphone audio: the uplink runs. Unasked (after a stop,
    /// or another session's), it's dropped.
    fn mic_audio(&mut self, units: Vec<uplink::Unit>) -> Vec<Effect> {
        let recording = self.recording;
        let Some(session) = self.session_mut() else {
            return Vec::new();
        };
        match session.mic {
            Mic::Starting { tries, .. } => {
                tracing::info!(tries, "mic: audio comes");
                session.mic = Mic::Running { until: None };
            }
            Mic::Running { .. } => {}
            Mic::Stopped | Mic::Failed => return Vec::new(),
        }
        match recording {
            true => vec![Effect::Mic(units)],
            false => Vec::new(),
        }
    }

    /// The user asks for the audio here, with nothing playing yet (a game,
    /// whose sound no player announces). Whatever the other host plays and
    /// whether automatic switching is on: it's asked for.
    pub fn take_audio(&mut self, now: Instant) -> Vec<Effect> {
        if self.session().is_none() {
            return Vec::new();
        }
        tracing::info!("take: asked for");
        self.take(now)
    }

    /// Media started playing on this host: take the audio, like Apple's
    /// automatic switching. Not while the other host is on a call, nor before
    /// the pods have said what's playing (a session without the state burst).
    fn media_started(&mut self, now: Instant) -> Vec<Effect> {
        if !self.may_switch() || self.buds_in_case() {
            return Vec::new();
        }
        match self.state.audio_source {
            Some(source) if !source.kind.contains(Activity::CALL) => {
                tracing::info!(?source, "auto-take: media started here");
                self.take(now)
            }
            source => {
                tracing::info!(
                    ?source,
                    "media started, not taking: a call, or nothing known"
                );
                Vec::new()
            }
        }
    }

    /// A call started on this host (answered or placed): take the audio. A
    /// call wins over whatever the other host plays.
    fn call_started(&mut self, now: Instant) -> Vec<Effect> {
        if !self.may_switch() || self.buds_in_case() {
            return Vec::new();
        }
        tracing::info!("auto-take: call started here");
        self.take(now)
    }

    /// A bud went into an ear while something plays here and we don't hold
    /// the audio: take it, by what plays on each host. A call wins over
    /// media; with the same on both, the host the pods count as owner keeps
    /// it, so exactly one host takes (two racing is when the pods rebooted).
    fn ear_take(&mut self, now: Instant) -> Vec<Effect> {
        if !self.may_switch() {
            return Vec::new();
        }
        let (Some(local), Some(source)) = (self.local_mac.get(), self.state.audio_source) else {
            return Vec::new();
        };
        let theirs = match source.mac == local {
            true => LocalAudio::Silent,
            false if source.kind.contains(Activity::CALL) => LocalAudio::Call,
            false if source.kind.contains(Activity::MEDIA) => LocalAudio::Media,
            false => LocalAudio::Silent,
        };
        let take = match (self.local_audio, theirs) {
            (LocalAudio::Silent, _) | (LocalAudio::Media, LocalAudio::Call) => false,
            (LocalAudio::Call, LocalAudio::Media) | (_, LocalAudio::Silent) => true,
            (LocalAudio::Media, LocalAudio::Media) | (LocalAudio::Call, LocalAudio::Call) => self
                .session()
                .is_some_and(|session| matches!(session.pods_owner, PodsOwner::Us)),
        };
        tracing::info!(here = ?self.local_audio, there = ?theirs, take, "a bud went into an ear");
        if take { self.take(now) } else { Vec::new() }
    }

    /// Both buds in the case: nobody would hear them, so audio started here
    /// stays here, as on iOS.
    fn buds_in_case(&self) -> bool {
        let in_case = self.state.in_case();
        if in_case {
            tracing::info!("not taking: both buds are in the case");
        }
        in_case
    }

    /// Automatic switching is on, and there's a session whose audio we don't
    /// hold, or whose take the pods haven't confirmed yet (see [`Self::take`]).
    fn may_switch(&self) -> bool {
        self.settings.auto_switch
            && self.session().is_some_and(|session| {
                matches!(
                    session.ownership,
                    Ownership::Idle | Ownership::Claiming(Handoff::Sent { .. })
                )
            })
    }

    /// Claim the audio, for media or a call starting here. A handoff the pods
    /// never confirmed is sent again: once they didn't answer at all (Oct 9
    /// 18:22:52) though the other host got it and paused, and the same
    /// request a minute later worked.
    fn take(&mut self, now: Instant) -> Vec<Effect> {
        match self.ownership() {
            Ownership::Owning(_) | Ownership::Claiming(Handoff::Pending) => return Vec::new(),
            Ownership::Claiming(Handoff::Sent { .. }) => {
                tracing::info!("the pods never confirmed the take: handing off again");
            }
            Ownership::Idle => {}
        }
        // Without our MAC there's no handoff to send, so a claim could never
        // complete: just route the audio here.
        if self.local_mac.get().is_none() {
            tracing::warn!("local MAC unknown: routing audio without a handoff");
            return vec![Effect::RouteAudio];
        }
        self.set_ownership(Ownership::Claiming(Handoff::Pending));
        // With a handoff out, the audio is routed once the pods confirm it
        // ([`Engine::confirm`]): a stream started while they switch hosts
        // rebooted them (every reboot was a take that streamed first).
        let handoff = self.notify_peers(now);
        if handoff.is_empty() {
            if !matches!(self.ownership(), Ownership::Owning(_)) {
                tracing::info!("no other host known yet: the handoff waits for one");
            }
            return vec![Effect::RouteAudio];
        }
        // Still the owner for the pods (another host streamed without
        // claiming): they won't confirm, so route now; the handoff still
        // pauses the other host.
        if self
            .session()
            .is_some_and(|session| matches!(session.pods_owner, PodsOwner::Us))
        {
            tracing::info!("the pods count us as owner already: routing now");
            self.own();
            return handoff.into_iter().chain([Effect::RouteAudio]).collect();
        }
        handoff
    }

    /// The pods confirmed our ownership. After a handoff, route the audio
    /// now; re-routed on every take, since after a yield the pods suspend our
    /// A2DP stream.
    fn confirm(&mut self, now: Instant) -> Vec<Effect> {
        // Unasked, the arbiter picked us (a host joined or left, a primary
        // switch): not audio here.
        let Ownership::Claiming(handoff) = self.ownership() else {
            return Vec::new();
        };
        // Nothing plays here (a take asked for): no stream to wait for.
        let silent = matches!(self.local_audio, LocalAudio::Silent);
        let stream = match silent || self.streaming_here() {
            true => Stream::Unwatched,
            false => Stream::Awaited {
                restarts: 0,
                check: now + STREAM_WAIT,
            },
        };
        self.set_ownership(Ownership::Owning(Held {
            playback: Playback::AsIs,
            stream,
        }));
        match handoff {
            Handoff::Sent { .. } => vec![Effect::RouteAudio],
            Handoff::Pending => Vec::new(),
        }
    }

    /// [`CLAIM_WAIT`] after a claim the pods didn't answer: they already
    /// counted us as owner, so take it as confirmed (Nov 7 22:17:25, media
    /// silent for 12 s until the other host took over).
    fn check_claim(&mut self, now: Instant) -> Vec<Effect> {
        let Ownership::Claiming(Handoff::Sent { at }) = self.ownership() else {
            return Vec::new();
        };
        if now < at + CLAIM_WAIT {
            return Vec::new();
        }
        tracing::info!("no answer to the claim: the pods count us as owner already");
        if let Some(session) = self.session_mut() {
            session.pods_owner = PodsOwner::Us;
        }
        self.confirm(now)
    }

    /// [`STREAM_WAIT`] after a confirmed take: restarts the stream if the
    /// pods still don't report us streaming, and checks again, a few times.
    /// Healthy takes are left alone: a restart cuts a running stream.
    fn check_stream(&mut self, now: Instant) -> Vec<Effect> {
        let streaming = self.streaming_here();
        let source = self.state.audio_source;
        let Some(Session {
            ownership: Ownership::Owning(Held { stream, .. }),
            mic,
            ..
        }) = self.session_mut()
        else {
            return Vec::new();
        };
        let Stream::Awaited { restarts, check } = *stream else {
            return Vec::new();
        };
        if now < check {
            return Vec::new();
        }
        // While the uplink runs the pods didn't name media started under
        // it (Dec 25: six restarts, each cutting the stream): wait it out.
        if matches!(mic, Mic::Starting { .. } | Mic::Running { .. }) {
            *stream = Stream::Awaited {
                restarts,
                check: now + STREAM_WAIT,
            };
            return Vec::new();
        }
        if streaming {
            *stream = Stream::Unwatched;
            return Vec::new();
        }
        if restarts >= STREAM_RESTARTS {
            tracing::warn!("still not streaming after {restarts} restarts: giving up");
            *stream = Stream::Unwatched;
            return Vec::new();
        }
        tracing::info!(
            ?source,
            "not streaming since the take: restarting the stream"
        );
        *stream = Stream::Awaited {
            restarts: restarts + 1,
            check: now + STREAM_WAIT,
        };
        vec![Effect::RestartStream]
    }

    /// Enter `Owning`, keeping what goes with it if already there.
    fn own(&mut self) {
        if !matches!(self.ownership(), Ownership::Owning(_)) {
            self.set_ownership(Ownership::Owning(Held::default()));
        }
    }

    /// iOS-like automatic pause: a bud leaving an ear while we play media
    /// pauses; both back in resumes, if we paused. Both out forgets the pause.
    fn ear_media(&mut self, previous: Option<EarDetection>, now: EarDetection) -> Option<Effect> {
        let Ownership::Owning(held) = self.ownership() else {
            return None;
        };
        let was_both_in = previous.is_some_and(EarDetection::both_in_ear);
        let (playback, effect) = match (held.playback, was_both_in, now.both_in_ear()) {
            // Playing media here means we own it: `AudioSource` naming us did that.
            (_, true, false)
                if self
                    .our_activity()
                    .is_some_and(|a| a.contains(Activity::MEDIA)) =>
            {
                match now.any_in_ear() {
                    true => (Playback::EarPaused, Some(Effect::Pause)),
                    false => (Playback::AsIs, Some(Effect::Pause)),
                }
            }
            (Playback::EarPaused, false, true) => (Playback::AsIs, Some(Effect::Resume)),
            (Playback::EarPaused, _, _) if !now.any_in_ear() => (Playback::AsIs, None),
            (playback, _, _) => (playback, None),
        };
        self.set_ownership(Ownership::Owning(Held { playback, ..held }));
        effect
    }

    /// What the firmware reports playing here, when it names this host the
    /// source.
    fn our_activity(&self) -> Option<Activity> {
        let local = self.local_mac.get()?;
        self.state
            .audio_source
            .filter(|source| source.mac == local)
            .map(|source| source.kind)
    }

    /// The firmware reports this host as the source of media or a call: our
    /// stream started (a call's goes over SCO, which needs no restart).
    fn streaming_here(&self) -> bool {
        self.our_activity().is_some_and(Activity::is_playing)
    }

    /// Mirror the firmware's reported audio source in the displayed ownership.
    /// Display-only: nothing is sent to the firmware.
    /// Another device becoming the source while we hold the audio is losing
    /// it: the pods switch to a host that starts streaming, and the revoke
    /// (`OwnsConnection = 0`) only follows. Nothing is sent; they've switched.
    fn track_audio_source(&mut self, source: AudioSource) -> Vec<Effect> {
        if !source
            .kind
            .difference(Activity::CALL | Activity::MEDIA | Activity::MIC)
            .is_empty()
        {
            tracing::info!(?source, "audio source with unnamed activity bits");
        }
        let Some(local) = self.local_mac.get() else {
            return Vec::new();
        };
        if source.is_active(local) {
            self.own();
            return Vec::new();
        }
        match (source.kind.is_playing(), self.ownership()) {
            (false, _) | (_, Ownership::Idle | Ownership::Claiming(_)) => Vec::new(),
            (true, Ownership::Owning(_)) => {
                tracing::info!(peer = %source.mac, "another device took the audio");
                self.set_ownership(Ownership::Idle);
                self.unduck()
                    .into_iter()
                    .chain([Effect::ReleaseAudio])
                    .collect()
            }
        }
    }

    /// A peer takes the audio: release, and stop local playback even when we
    /// don't hold it (playing without a take, e.g. right after an app
    /// restart). Playing on, the OS restarts its suspended stream after a few
    /// seconds and the pods switch back to us, bare.
    fn yield_audio(&mut self) -> Vec<Effect> {
        match self.ownership().is_held() {
            true => self.release(),
            false => {
                tracing::info!("yield request while not holding the audio: pausing");
                vec![Effect::ReleaseAudio]
            }
        }
    }

    /// Give up the audio here, once; repeats are no-ops. Nothing to the
    /// pods: a 0 hands their ownership to the other host, which after a
    /// yield or their own 0 has it already, and after the case made it the
    /// one they page.
    fn release(&mut self) -> Vec<Effect> {
        if !self.ownership().is_held() {
            return Vec::new();
        }
        tracing::info!("releasing the audio here");
        self.set_ownership(Ownership::Idle);
        self.unduck()
            .into_iter()
            .chain([Effect::ReleaseAudio])
            .collect()
    }

    /// Infer the local MAC from the session's first host announcement or, on
    /// a fresh connect, the history's just-connected host, and confirm it
    /// (returned, to persist) once we're the only host.
    fn learn_local_mac(&mut self, packet: &Packet) -> Option<MacAddress> {
        const JUST_CONNECTED: Duration = Duration::from_secs(2);
        let announced = match packet {
            Packet::ConnectionHistory(history) => history
                .just_connected_host(JUST_CONNECTED)
                .map(|mac| (mac, "host that just connected")),
            Packet::DeviceConnection(device)
                if device.connected && matches!(device.role, DeviceRole::Host) =>
            {
                Some((device.mac, "first host announced"))
            }
            _ => None,
        };
        match (announced, self.local_mac, self.state.hosts.as_deref()) {
            (Some((mac, source)), LocalMac::Unknown, None) => {
                tracing::info!(%mac, source, "local MAC inferred");
                self.local_mac = LocalMac::Inferred(mac);
            }
            // The device list must contain the inferred MAC.
            (_, LocalMac::Inferred(mac), Some(hosts)) if !hosts.contains(&mac) => {
                tracing::warn!(%mac, "inferred local MAC not among the hosts, dropped");
                self.local_mac = LocalMac::Unknown;
            }
            _ => {}
        }
        // With nothing playing, the pods' `AudioSource` names whoever asked
        // [rkof 0x875aa-0x875ce]; a change with nothing playing names nobody.
        let (mac, source) = match packet {
            Packet::AudioSource(AudioSource { mac, kind }) if kind.is_empty() && !mac.is_nil() => {
                (*mac, "named by the pods")
            }
            _ => (self.state.sole_host()?, "the only host"),
        };
        (!matches!(self.local_mac, LocalMac::Known(known) if known == mac)).then(|| {
            tracing::info!(%mac, source, "learned local MAC");
            self.local_mac = LocalMac::Known(mac);
            mac
        })
    }

    /// While claiming, once a peer is known, assert ownership and hijack each
    /// peer. Never a bare ownership claim without a peer to take from.
    fn notify_peers(&mut self, now: Instant) -> Vec<Effect> {
        let (Ownership::Claiming(Handoff::Pending), Some(local)) =
            (self.ownership(), self.local_mac.get())
        else {
            return Vec::new();
        };
        let peers = self.state.peers_except(local).collect::<Vec<_>>();
        if peers.is_empty() {
            // Alone: nobody to take it from, so it's ours unasked.
            if self.state.sole_host() == Some(local) {
                tracing::info!("the only host: nothing to hand off");
                self.own();
            }
            return Vec::new();
        }
        tracing::info!(?peers, "handing the audio off from the other hosts");
        self.set_ownership(Ownership::Claiming(Handoff::Sent { at: now }));
        std::iter::once(set_ownership(true))
            .chain(
                peers
                    .into_iter()
                    .flat_map(|peer| hijack_sequence(local, peer)),
            )
            .map(Effect::Send)
            .collect()
    }

    /// This host's firmware update, if there was one with these pods.
    pub fn update_status(&self) -> Option<UpdateStatus> {
        self.update.as_ref().map(Update::status)
    }

    fn updater(&mut self) -> Option<&mut Updater> {
        match &mut self.update {
            Some(Update::Running(updater)) => Some(updater),
            _ => None,
        }
    }

    /// Run `f` on the running update, if any, and turn its outputs into
    /// effects.
    fn with_updater(&mut self, f: impl FnOnce(&mut Updater) -> Vec<Output>) -> Vec<Effect> {
        let outputs = self.updater().map(f).unwrap_or_default();
        self.updated(outputs)
    }

    /// Start updating the pods to the catalog's `release`: checks, then
    /// asks for its package ([`Engine::package`]).
    pub fn prepare_update(
        &mut self,
        release: Option<Release>,
        goal: Goal,
    ) -> Result<Vec<Effect>, Refusal> {
        let release = self.may_update(release, goal).inspect_err(|&refusal| {
            // Shown as the update's status on both UIs, like a failure, when
            // there's something to do about it; not over a running update,
            // nor told to peers (it's ours).
            if refusal.is_actionable() {
                self.update = Some(Update::Failed(Failure::Refused(refusal)));
            }
        })?;
        tracing::info!(%release, ?goal, "firmware update: fetching the package");
        self.latest = Some(release.clone());
        self.update = Some(Update::Downloading(release, goal));
        if let Some(session) = self.session_mut() {
            session.told = None;
        }
        Ok(self.tell_update(UpdateStatus::Downloading))
    }

    fn may_update(&self, release: Option<Release>, goal: Goal) -> Result<Release, Refusal> {
        if !self.is_connected() {
            return Err(Refusal::NotConnected);
        }
        let release = release.ok_or(Refusal::NoRelease)?;
        if self.update_status().is_some_and(UpdateStatus::is_active) {
            return Err(Refusal::Running);
        }
        self.may_start(&release, goal).map(|()| release)
    }

    /// What may change while the package downloads. A case probe takes
    /// the latest release even when the pods run it ([`Package::bumped`]).
    fn may_start(&self, release: &Release, goal: Goal) -> Result<(), Refusal> {
        let peer_running = self
            .state
            .peer_update
            .is_some_and(|peer| peer.status.is_active());
        if !self.is_connected() {
            Err(Refusal::NotConnected)
        } else if peer_running {
            Err(Refusal::PeerRunning)
        } else {
            match (update::check(&self.state, release), goal) {
                (Err(Refusal::NotNewer), Goal::ProbeCase) => Ok(()),
                (checked, _) => checked,
            }
        }
    }

    /// The package [`Engine::prepare_update`] asked for, `None` when it
    /// couldn't be had: checked again, then offered.
    pub fn package(&mut self, package: Option<Package>, now: Instant) -> Vec<Effect> {
        let Some(Update::Downloading(release, goal)) = &self.update else {
            return Vec::new();
        };
        let (release, goal) = (release.clone(), *goal);
        let started = package
            .filter(|package| {
                let matches = package.version() == release.version;
                if !matches {
                    tracing::warn!(release = %release, package = %package.version(), "firmware update: not the release's package");
                }
                matches
            })
            .ok_or(Failure::Download)
            .and_then(|package| {
                self.may_start(&release, goal)
                    .map_err(Failure::Refused)
                    .map(|()| package)
            })
            .map(|package| match goal {
                Goal::ProbeCase if self.state.firmware.older_than(&release) != Some(true) => {
                    let bumped = package.bumped();
                    tracing::info!(offered = %bumped.version(), "case probe: nothing newer, offering the latest as the next release");
                    bumped
                }
                _ => package,
            });
        match started {
            Ok(package) => {
                self.update = Some(Update::Running(Updater::new(package, goal, now)));
                let told = self.tell_update(UpdateStatus::Offered);
                told.into_iter().chain(self.settle_uarp(now)).collect()
            }
            Err(failure) => {
                tracing::warn!(%failure, "firmware update: not started");
                self.update = Some(Update::Failed(failure));
                self.tell_update(UpdateStatus::Failed(failure))
            }
        }
    }

    /// Withdraw the update.
    pub fn cancel_update(&mut self) -> Vec<Effect> {
        if let Some(Update::Downloading(..)) = self.update {
            self.update = Some(Update::Failed(Failure::Cancelled));
            return self.tell_update(UpdateStatus::Failed(Failure::Cancelled));
        }
        self.with_updater(Updater::cancel)
    }

    /// UARP may be sent: a settled session (acked, the state half of the
    /// burst in, the primary known) and no connect or primary change fresh.
    fn uarp_ready(&self, now: Instant) -> bool {
        self.session().is_some_and(|session| {
            matches!(session.startup.phase, Phase::Answering)
                && session.uarp.hold.is_none_or(|hold| now >= hold)
        }) && self.state.battery.is_live()
            && self.state.primary_bud.is_some()
    }

    /// Something to send once UARP may be, in this session: the update to
    /// offer, or the version query, only when nothing else tells it (no
    /// `0x1D`) or a staged update waits for the new version, and only while
    /// no other host is connected. The pods serve UARP to the first host
    /// that sends any, until its link drops.
    fn uarp_waits(&self) -> bool {
        let (offer, staged) = match &self.update {
            Some(Update::Running(updater)) => (
                updater.status().is_active() && !updater.is_up(),
                matches!(updater.status(), UpdateStatus::Staged),
            ),
            _ => (false, false),
        };
        let firmware = &self.state.firmware;
        let ask = firmware.exact.is_none()
            && (staged || firmware.reported.is_none())
            && self.state.sole_host().is_some();
        offer
            || self
                .session()
                .is_some_and(|session| matches!(session.uarp.query, VersionQuery::Due) && ask)
    }

    /// Once UARP may be sent: offer (or resume) the update, else ask for
    /// the running version, once a session.
    fn settle_uarp(&mut self, now: Instant) -> Vec<Effect> {
        let Some(session) = self.session_mut() else {
            return Vec::new();
        };
        // Over: it mustn't stay a wake-up.
        session.uarp.hold = session.uarp.hold.filter(|&hold| now < hold);
        if !self.uarp_ready(now) || !self.uarp_waits() {
            return Vec::new();
        }
        if self
            .updater()
            .is_some_and(|updater| updater.status().is_active())
        {
            return self.with_updater(|updater| updater.up(now));
        }
        tracing::info!("asking the pods for their exact firmware");
        if let Some(session) = self.session_mut() {
            session.uarp.query = VersionQuery::Sent;
        }
        uarp::running_version_query()
            .iter()
            .map(|message| Effect::Send(uarp::frame(message)))
            .collect()
    }

    /// Ask for the crash logs the pods announced, once a session, when UARP
    /// could be sent and no update runs.
    fn ask_crash_logs(&mut self, now: Instant) -> Vec<Effect> {
        let updating = self
            .updater()
            .is_some_and(|updater| updater.status().is_active());
        if updating || !self.uarp_ready(now) {
            return Vec::new();
        }
        let Some(session) = self.session_mut() else {
            return Vec::new();
        };
        let CrashLogs::Announced = session.crash_logs else {
            return Vec::new();
        };
        tracing::info!("asking the pods for their crash logs");
        session.crash_logs = CrashLogs::Requested(BTreeMap::new());
        vec![Effect::Send(crash_log::request())]
    }

    /// A crash-log frame: the announcement, a part, or the end, after which
    /// each bud's logs are kept and their messages logged.
    fn crash_log(&mut self, log: CrashLog) -> Vec<Effect> {
        let kept = self.crash_logs_kept;
        let Some(session) = self.session_mut() else {
            return Vec::new();
        };
        let pods = session.pods;
        let kept = kept == Some(pods);
        match (&mut session.crash_logs, log) {
            (logs, CrashLog::Saved(cores)) => {
                tracing::info!(?cores, kept, "the pods hold crash logs");
                if let CrashLogs::Quiet = logs
                    && !kept
                {
                    *logs = CrashLogs::Announced;
                }
                Vec::new()
            }
            (CrashLogs::Requested(buds), CrashLog::Chunk { bud, data, .. }) => {
                buds.entry(bud).or_default().extend(data);
                Vec::new()
            }
            (logs @ CrashLogs::Requested(_), end @ (CrashLog::End | CrashLog::Aborted)) => {
                let CrashLogs::Requested(buds) = std::mem::replace(logs, CrashLogs::Done) else {
                    return Vec::new();
                };
                match (end, buds.is_empty()) {
                    (CrashLog::Aborted, _) => tracing::info!("crash logs: the pods aborted"),
                    // Also how a transfer ends that the pods gave up on: a
                    // chunk too big for the channel, retried for 3 s.
                    (_, true) => tracing::info!("crash logs: none came"),
                    (_, false) => tracing::info!(buds = buds.len(), "crash logs received"),
                }
                if !buds.is_empty() {
                    self.crash_logs_kept = Some(pods);
                }
                buds.into_iter()
                    .map(|(bud, data)| {
                        crash_log::records(&data).iter().for_each(|record| {
                            tracing::info!(
                                bud,
                                kind = format_args!("{:#x}", record.kind),
                                message = record.message.as_deref().unwrap_or_default(),
                                "pod crash log"
                            );
                        });
                        Effect::CrashLog { pods, bud, data }
                    })
                    .collect()
            }
            (logs, log) => {
                tracing::debug!(?logs, ?log, "crash log frame unasked for");
                Vec::new()
            }
        }
    }

    /// Hold UARP until the new primary settles. Its sensor IDs and sequence can change.
    fn primary_changes(&mut self, now: Instant) -> Vec<Effect> {
        if let Some(session) = self.session_mut() {
            session.uarp.hold = Some(now + UARP_SETTLE);
        }
        let mut effects = self.with_updater(|updater| {
            if !updater.is_up() {
                return Vec::new();
            }
            tracing::info!("the primary bud changes: the update waits");
            updater.down(now)
        });
        if self.monitoring_heart_rate() {
            effects.extend(self.stop_heart_rate());
            effects.extend(self.start_heart_rate());
        }
        effects
    }

    /// A UARP message from the pods: the running version, a downstream
    /// endpoint (acknowledged, as a controller does), or the update's.
    /// Their own offers (e.g. a dynamic `MTIC` asset) go unanswered.
    fn uarp_received(&mut self, message: &[u8], now: Instant) -> Vec<Effect> {
        match Received::parse(message) {
            Some(Received::RunningVersion(exact)) => {
                if let Some(session) = self.session_mut() {
                    session.uarp.query = VersionQuery::Answered(exact);
                }
                self.running_firmware(exact)
                    .into_iter()
                    .chain(self.tell(News::Firmware(exact)))
                    .collect()
            }
            Some(Received::DownstreamAdded { id }) if self.uarp_ready(now) => {
                tracing::info!(id, "UARP: downstream endpoint added");
                let Some(session) = self.session_mut() else {
                    return Vec::new();
                };
                session.uarp.id = session.uarp.id.wrapping_add(1);
                let ack = Message::DownstreamAddedAck { id }.encode(session.uarp.id);
                // The case tunnels through the primary only while we hold the
                // pods across a lid close: ask its version (docs/case.md).
                let query = (id == uarp::CASE)
                    .then(uarp::running_version_query)
                    .into_iter()
                    .flatten()
                    .map(|message| {
                        session.uarp.id = session.uarp.id.wrapping_add(1);
                        Message::Relay {
                            downstream: id,
                            message: &message,
                        }
                        .encode(session.uarp.id)
                    });
                std::iter::once(ack)
                    .chain(query)
                    .map(|message| Effect::Send(uarp::frame(&message)))
                    .collect()
            }
            Some(Received::Relayed {
                downstream,
                message,
            }) => {
                let received = Received::parse(message);
                match received {
                    Some(Received::RunningVersion(exact)) if downstream == uarp::CASE => {
                        tracing::info!(%exact, "UARP: the case's firmware");
                    }
                    received => tracing::info!(
                        downstream,
                        ?received,
                        message = ?crate::aacp::HexDump(message),
                        "UARP: from downstream"
                    ),
                }
                // The version query's last answer ends a probe.
                let answered = matches!(
                    received,
                    Some(Received::RunningVersion(_) | Received::Other { kind: 4 })
                );
                let probing = self
                    .updater()
                    .is_some_and(|updater| matches!(updater.goal(), Goal::ProbeCase));
                if downstream == uarp::CASE && answered && probing {
                    tracing::info!("case probe: the case answered");
                    return self.cancel_update();
                }
                Vec::new()
            }
            received => {
                if self.updater().is_none() {
                    tracing::debug!(?received, "UARP: not for us");
                }
                self.with_updater(|updater| updater.received(message, now))
            }
        }
    }

    /// The catalog's latest release for the pods (a check's result): the
    /// exact version when they run it.
    pub fn release_known(&mut self, release: Release) -> Vec<Effect> {
        self.latest = Some(release);
        self.identify()
    }

    /// The exact version from the reported build when it's the latest
    /// release's: no UARP needed (the pods serve it to one host only).
    fn identify(&mut self) -> Vec<Effect> {
        match &self.latest {
            Some(release)
                if self.state.firmware.exact.is_none() && self.state.firmware.runs(release) =>
            {
                let exact = release.version;
                tracing::info!(%exact, "the reported build is the latest release");
                self.running_firmware(exact)
                    .into_iter()
                    .chain(self.tell(News::Firmware(exact)))
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// The exact running version, from our query or a peer's news; ends a
    /// staged update once it's the new one.
    fn running_firmware(&mut self, exact: ExactVersion) -> Vec<Effect> {
        if self.state.firmware.exact != Some(exact) {
            tracing::info!(%exact, "running firmware");
            self.state.firmware.exact = Some(exact);
        }
        self.with_updater(|updater| updater.running(exact))
    }

    /// The updater's outputs as effects: its messages, then for a new
    /// status the news.
    fn updated(&mut self, outputs: Vec<Output>) -> Vec<Effect> {
        outputs
            .into_iter()
            .flat_map(|output| match output {
                Output::Write(message) => vec![Effect::Send(uarp::frame(&message))],
                Output::Status(status) => self.tell_update(status),
            })
            .collect()
    }

    /// Tell the other hosts, on a change of state or every [`TOLD_STEP`] %.
    fn tell_update(&mut self, status: UpdateStatus) -> Vec<Effect> {
        let step = |status: UpdateStatus| (status.name(), status.percent() / TOLD_STEP);
        let Some(session) = self.session_mut() else {
            return Vec::new();
        };
        if session.told.is_some_and(|told| step(told) == step(status)) {
            return Vec::new();
        }
        session.told = Some(status);
        self.tell(News::Update(status))
    }

    /// What a host joining should know: the exact firmware we know, our
    /// update, and the cycle if known.
    fn share(&self) -> Vec<Effect> {
        let queried = self.session().and_then(|session| match session.uarp.query {
            VersionQuery::Answered(exact) => Some(exact),
            // Asked in an earlier session.
            VersionQuery::Due => self.state.firmware.exact,
            VersionQuery::Sent => None,
        });
        queried
            .map(News::Firmware)
            .into_iter()
            .chain(self.update_status().map(News::Update))
            .chain(self.state.cycle.map(News::Cycle))
            .flat_map(|news| self.tell(news))
            .collect()
    }

    /// `news` for every other host connected to the pods; calvados ones
    /// understand it, Apple's ignore it (Inferred: it isn't their format).
    fn tell(&self, news: News) -> Vec<Effect> {
        let (Some(local), Some(hosts)) = (self.local_mac.get(), &self.state.hosts) else {
            return Vec::new();
        };
        hosts
            .iter()
            .filter(|&&host| host != local)
            .map(|&host| Effect::Send(protocol::news(host, &news)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aacp::device_information::DeviceInformation;
    use crate::aacp::{Bud, EarStatus};
    use crate::protocol::parse_datagram;

    const LOCAL: &str = "02:11:22:33:44:55";
    const PEER: &str = "02:66:77:88:99:aa";
    /// `ConnectedDevices` listing PEER and LOCAL.
    const CONNECTED_DEVICES: &[u8] = &[
        0x04, 0x00, 0x04, 0x00, 0x2e, 0x00, 0x01, 0x00, 0x02, 0x02, 0x66, 0x77, 0x88, 0x99, 0xaa,
        0x02, 0x04, 0x02, 0x11, 0x22, 0x33, 0x44, 0x55, 0x02, 0x06,
    ];

    /// `ConnectedDevices` listing LOCAL alone.
    const LOCAL_ALONE: &[u8] = &[
        0x04, 0x00, 0x04, 0x00, 0x2e, 0x00, 0x01, 0x00, 0x01, 0x02, 0x11, 0x22, 0x33, 0x44, 0x55,
        0x02, 0x06,
    ];

    fn mac(s: &str) -> MacAddress {
        s.parse().unwrap()
    }

    const PODS: &str = "ec:46:54:22:7b:cd";

    /// When every test happens, unless it says otherwise.
    fn now() -> Instant {
        static NOW: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
        *NOW
    }

    /// An open session with PODS, with `local` known.
    fn session(local: Option<MacAddress>) -> Engine {
        let mut e = Engine::new(local, Settings::default());
        e.connected(mac(PODS), now());
        e
    }

    fn engine() -> Engine {
        session(Some(mac(LOCAL)))
    }

    /// The session with PODS drops at `now()`, and a new one opens `after`.
    fn reconnect(e: &mut Engine, after: Duration) {
        e.disconnected(now());
        e.connected(mac(PODS), now() + after);
    }

    fn feed(engine: &mut Engine, bytes: &[u8]) -> Vec<Effect> {
        feed_at(engine, bytes, now())
    }

    fn feed_at(engine: &mut Engine, bytes: &[u8], at: Instant) -> Vec<Effect> {
        parse_datagram(bytes)
            .into_iter()
            .flat_map(|packet| engine.handle(packet, at))
            .collect()
    }

    fn source(mac: MacAddress, kind: Activity) -> Packet {
        Packet::AudioSource(AudioSource { mac, kind })
    }

    fn sends(fx: &[Effect]) -> usize {
        fx.iter().filter(|e| matches!(e, Effect::Send(_))).count()
    }

    /// A peer's 0x11 "SetOwnershipToFalse".
    fn yield_frame() -> Vec<u8> {
        routing_frame(b"audioRoutingSetOwnershipToFalse")
    }

    /// A routing frame from PEER, relayed by the pods (0x11).
    fn routing_frame(body: &[u8]) -> Vec<u8> {
        [
            &[
                0x04, 0x00, 0x04, 0x00, 0x11, 0x00, 0xaa, 0x99, 0x88, 0x77, 0x66, 0x02,
            ][..],
            &(body.len() as u16).to_le_bytes(),
            body,
        ]
        .concat()
    }

    fn released() -> Vec<Effect> {
        vec![Effect::ReleaseAudio]
    }

    #[test]
    fn no_bare_claim_without_a_peer() {
        let mut e = engine();
        assert_eq!(e.take(now()), vec![Effect::RouteAudio]);
        assert!(e.ownership().is_held());
    }

    #[test]
    fn take_without_local_mac_only_routes() {
        let mut e = session(None);
        feed(&mut e, CONNECTED_DEVICES);
        assert_eq!(e.take(now()), vec![Effect::RouteAudio]);
        assert_eq!(
            e.ownership(),
            Ownership::Idle,
            "no claim that can't complete"
        );
    }

    #[test]
    fn take_with_peer_sends_targeted_hijack() {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        let fx = e.take(now());
        assert_eq!(fx[0], Effect::Send(set_ownership(true)));
        assert_eq!(sends(&fx), 4);
        assert!(
            !fx.contains(&Effect::RouteAudio),
            "no stream before the pods confirm"
        );
        assert_eq!(feed(&mut e, &set_ownership(true)), [Effect::RouteAudio]);
    }

    #[test]
    fn peer_learned_while_claiming_triggers_hijack() {
        let mut e = engine();
        e.take(now());
        assert_eq!(sends(&feed(&mut e, CONNECTED_DEVICES)), 4);
        assert!(matches!(
            e.ownership(),
            Ownership::Claiming(Handoff::Sent { .. })
        ));
    }

    #[test]
    fn an_unanswered_claim_routes_after_the_wait() {
        // Nov 7 22:17:25: we connected first, so the pods owned us already.
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        assert_eq!(sends(&e.take(now())), 4);
        assert_eq!(e.next_wake(), Some(now() + CLAIM_WAIT));
        assert!(e.tick(now() + CLAIM_WAIT / 2).is_empty());
        assert_eq!(e.tick(now() + CLAIM_WAIT), [Effect::RouteAudio]);
        assert!(matches!(e.ownership(), Ownership::Owning(_)));
        let later = e.tick(now() + CLAIM_WAIT * 2);
        assert!(
            !later.iter().any(|e| matches!(e, Effect::RouteAudio)),
            "once"
        );
    }

    #[test]
    fn an_unasked_grant_is_not_audio_here() {
        // Nov 6 13:49:38, after the other host put its buds away.
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.handle(source(mac(PEER), Activity::MEDIA), now());
        assert!(feed(&mut e, &set_ownership(true)).is_empty());
        assert!(matches!(e.ownership(), Ownership::Idle));
        let take = e.media_started(now());
        assert!(
            take.iter().any(|e| matches!(e, Effect::RouteAudio)),
            "owned: at once"
        );
    }

    #[test]
    fn second_take_is_a_noop() {
        let mut e = engine();
        e.take(now());
        assert!(e.take(now()).is_empty());
    }

    #[test]
    fn re_take_after_yield_routes_again() {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.take(now());
        feed(&mut e, &yield_frame());
        assert!(!e.ownership().is_held());
        e.take(now());
        assert!(feed(&mut e, &set_ownership(true)).contains(&Effect::RouteAudio));
    }

    #[test]
    fn ear_detection_produces_no_effects() {
        let mut e = engine();
        e.take(now());
        feed(&mut e, &set_ownership(true));
        assert!(matches!(
            e.ownership(),
            Ownership::Owning(Held {
                playback: Playback::AsIs,
                ..
            })
        ));
        let ear = Packet::EarDetection(EarDetection {
            primary: EarStatus::InEar,
            secondary: EarStatus::NotInEar,
        });
        assert!(e.handle(ear, now()).is_empty());
    }

    #[test]
    fn a_confirmed_take_watches_the_stream_once() {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.take(now());
        assert_eq!(feed(&mut e, &set_ownership(true)), [Effect::RouteAudio]);
        assert!(
            feed(&mut e, &set_ownership(true)).is_empty(),
            "already owning"
        );
    }

    #[test]
    fn a_yield_pauses_even_without_holding_the_audio() {
        let mut e = engine();
        assert_eq!(feed(&mut e, &yield_frame()), [Effect::ReleaseAudio]);
        assert_eq!(e.ownership(), Ownership::Idle);
    }

    #[test]
    fn a_stream_that_starts_is_left_alone() {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.take(now());
        feed(&mut e, &set_ownership(true));
        e.handle(source(mac(LOCAL), Activity::MEDIA), now());
        assert!(e.check_stream(now()).is_empty());
    }

    #[test]
    fn a_call_here_needs_no_stream_restart() {
        // Captured Oct 7 16:03: a call take, the pods naming us the call's
        // source; the check restarted 10 times.
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.call_started(now());
        feed(&mut e, &set_ownership(true));
        playing(&mut e, Activity::CALL);
        let at = e.next_wake().expect("the startup check at least");
        assert!(
            !e.tick(at + Duration::from_secs(2))
                .contains(&Effect::RestartStream)
        );
    }

    #[test]
    fn a_take_asked_for_claims_and_waits_for_no_stream() {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.set(Setting::AutoSwitch, false);
        assert_eq!(sends(&e.take_audio(now())), 4);
        assert_eq!(feed(&mut e, &set_ownership(true)), [Effect::RouteAudio]);
        assert!(matches!(e.ownership(), Ownership::Owning(_)));
        assert!(e.take_audio(now()).is_empty(), "held already");
        let restarted = std::iter::from_fn(|| {
            let at = e.next_wake()?;
            Some(e.tick(at))
        })
        .take(30)
        .any(|fx| fx.contains(&Effect::RestartStream));
        assert!(!restarted);
    }

    /// A session past its startup, on standby.
    fn standby() -> Engine {
        use crate::aacp::{BatteryComponent, ChargingStatus};
        let mut e = engine();
        e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), now());
        e.handle(
            battery(BatteryComponent::Left, ChargingStatus::NotCharging),
            now(),
        );
        feed(&mut e, CONNECTED_DEVICES);
        e
    }

    /// The same holding the audio, as the microphone needs.
    fn answering() -> Engine {
        let mut e = standby();
        e.take(now());
        feed(&mut e, &set_ownership(true));
        e
    }

    #[test]
    fn an_uplink_left_running_is_stopped() {
        let mut e = standby();
        let fx = e.handle(source(mac(LOCAL), Activity::MIC), now());
        assert_eq!(fx, [Effect::Send(uplink::stop())]);
        let mut e = answering();
        e.record(true, now());
        let fx = e.handle(source(mac(LOCAL), Activity::MIC), now());
        assert!(!fx.contains(&Effect::Send(uplink::stop())), "ours: {fx:?}");
        assert_eq!(e.closing(), [Effect::Send(uplink::stop())]);
        assert!(e.closing().is_empty());
    }

    #[test]
    fn the_uplink_runs_only_while_the_audio_is_here() {
        let mut e = standby();
        assert!(e.record(true, now()).is_empty(), "it would take the audio");
        e.take(now());
        let fx = feed(&mut e, &set_ownership(true));
        assert!(fx.contains(&Effect::Send(uplink::start())), "{fx:?}");
        e.handle(mic_frame(0), now());
        let fx = feed(&mut e, &set_ownership(false));
        assert!(fx.contains(&Effect::Send(uplink::stop())), "{fx:?}");
    }

    // Two services in one message. Only the second has the 9B47 heart
    // rate layout. The report below is synthetic.
    fn heart_rate_descriptors() -> Vec<u8> {
        hex::decode(concat!(
            "040004001700000010001301080110012a09081312056f746865722a8102081412fc01d3000000",
            "040000011000000848656172745261746553657276696365090000094865617274526174650000",
            "00100000085265706f727444657363726970746f727e00000a05200916a10185010a0e031427ff",
            "ffff7f75209501b1020ab80426ff007508950181020615ff0a200195017508810226ff7f0615ff",
            "0a210195017510810275089501150125021a04012a050181000600ff0923a1001500240615ff09",
            "04950875088102060aff09129504750881028502060aff091396580275088102c0c000000d0000",
            "084d61785265706f727453697a650000002000000459020000000000000800000856656e646f72",
            "494420000004ac05000000000000",
        ))
        .unwrap()
    }

    fn pro3() -> Engine {
        let mut e = engine();
        e.state
            .firmware
            .reported(Some("A3064".into()), Some("91.3431046004000000.29".into()));
        feed(
            &mut e,
            &hex::decode("040004000800010001010400040004000104015002010400040006000002").unwrap(),
        );
        e
    }

    #[test]
    fn heart_rate_only_on_request_after_the_right_ack_and_while_worn() {
        let mut e = pro3();
        let descriptors = heart_rate_descriptors();
        let ack = hex::decode("040004001700000010000800080210014a020814").unwrap();
        let mut report = hex::decode(
            "040004001700000010001c00080310013a1608141a12004980000000000000000000000000100000",
        )
        .unwrap();
        let bundled = [&ack[..], &report].concat();
        assert_eq!(
            format!("{:?}", crate::aacp::HexDump(&bundled)),
            "sensor data omitted"
        );
        assert!(!format!("{:?}", parse_datagram(&report)).contains("73"));
        let send = |hex| Effect::Send(hex::decode(hex).unwrap());
        assert!(feed(&mut e, &descriptors).is_empty());
        assert_eq!(
            e.start_heart_rate().unwrap(),
            send("04000400170000001000040008012200")
        );
        assert!(e.start_heart_rate().is_err());
        assert_eq!(
            feed(&mut e, &descriptors),
            [send(
                "040004001700000010000f000802420b085410021a050140420f00"
            )]
        );
        assert!(feed(&mut e, &report).is_empty());
        feed(&mut e, &ack);
        assert_eq!(
            feed(&mut e, &report),
            [Effect::HeartRate(heart_rate::Sample(73))]
        );
        assert!(feed(&mut e, &report).is_empty());
        e.handle(ears(NotInEar, InCase), now());
        report[13] += 1;
        assert!(feed(&mut e, &report).is_empty());
        e.handle(ears(InEar, InCase), now());
        report[13] += 1;
        assert_eq!(
            feed(&mut e, &report),
            [Effect::HeartRate(heart_rate::Sample(73))]
        );
        assert_eq!(
            e.closing(),
            [send(
                "040004001700000010000f000803420b085410021a050100000000"
            )]
        );
        report[13] += 1;
        assert!(feed(&mut e, &ack).is_empty() && feed(&mut e, &report).is_empty());
    }

    #[test]
    fn heart_rate_retries_once_if_reports_arrive_without_the_ack() {
        let mut e = pro3();
        e.start_heart_rate().unwrap();
        feed(&mut e, &heart_rate_descriptors());
        let report = |seq| {
            Packet::Sensor(heart_rate::Sensor {
                seq,
                stream: 1,
                event: heart_rate::Event::Report(20, Some(heart_rate::Sample(73))),
            })
        };
        assert!(e.handle(report(2), now()).is_empty());
        assert!(e.handle(report(2), now()).is_empty());
        assert_eq!(sends(&e.handle(report(3), now())), 1);
        assert!(e.handle(report(4), now()).is_empty());
        feed(
            &mut e,
            &hex::decode("040004001700000010000800080510014a020814").unwrap(),
        );
        assert_eq!(
            e.handle(report(6), now()),
            [Effect::HeartRate(heart_rate::Sample(73))]
        );
    }

    #[test]
    fn heart_rate_cancels_during_startup_and_does_not_follow_a_reconnect() {
        let mut e = pro3();
        let mut descriptors = heart_rate_descriptors();
        e.start_heart_rate().unwrap();
        descriptors[100] ^= 1;
        assert!(feed(&mut e, &descriptors).is_empty());
        assert!(e.stop_heart_rate().is_empty());
        descriptors[100] ^= 1;
        assert!(feed(&mut e, &descriptors).is_empty());
        e.start_heart_rate().unwrap();
        assert_eq!(sends(&feed(&mut e, &descriptors)), 1);
        assert_eq!(sends(&e.stop_heart_rate()), 1);
        assert!(e.stop_heart_rate().is_empty());
        e.start_heart_rate().unwrap();
        reconnect(&mut e, Duration::from_secs(1));
        assert!(!e.monitoring_heart_rate());
        assert!(feed(&mut e, &descriptors).is_empty());
        assert!(e.start_heart_rate().is_err());
    }

    #[test]
    fn a_new_primary_needs_its_own_heart_rate_service_and_ack() {
        let mut e = pro3();
        let mut descriptors = heart_rate_descriptors();
        e.start_heart_rate().unwrap();
        feed(&mut e, &descriptors);
        feed(
            &mut e,
            &hex::decode("040004001700000010000800080210014a020814").unwrap(),
        );
        // Both in, then the right bud takes over.
        feed(
            &mut e,
            &hex::decode("04000400040002040150020102015002010400040006000000").unwrap(),
        );
        assert_eq!(
            sends(&feed(&mut e, &hex::decode("04000400080002000101").unwrap())),
            2
        );
        let late = heart_rate::Sensor {
            seq: 3,
            stream: 1,
            event: heart_rate::Event::Report(20, Some(heart_rate::Sample(73))),
        };
        assert!(e.handle(Packet::Sensor(late), now()).is_empty());
        descriptors[15] = 3;
        assert_eq!(sends(&feed(&mut e, &descriptors)), 1);
        assert!(feed(&mut e, &descriptors).is_empty());
    }

    fn mic_frame(stamp: u32) -> Packet {
        Packet::Uplink(Uplink::Audio(vec![uplink::Unit {
            stamp,
            data: vec![0, 0],
        }]))
    }

    #[test]
    fn recording_starts_the_uplink_and_its_end_stops_it_later() {
        let mut e = answering();
        assert_eq!(e.record(true, now()), [Effect::Send(uplink::start())]);
        assert!(matches!(
            e.handle(mic_frame(0), now())[..],
            [Effect::Mic(_)]
        ));
        assert!(e.record(false, now()).is_empty(), "lingers");
        assert!(e.handle(mic_frame(180), now()).is_empty(), "nobody records");
        assert!(e.record(true, now()).is_empty(), "still running");
        e.record(false, now());
        let stop = e.tick(now() + MIC_LINGER);
        assert_eq!(stop, [Effect::Send(uplink::stop())]);
        assert!(e.handle(mic_frame(360), now()).is_empty(), "a late frame");
    }

    #[test]
    fn an_unanswered_start_is_sent_a_few_times() {
        let mut e = answering();
        e.record(true, now());
        let starts = (1..=10)
            .map(|n| e.tick(now() + MIC_START_WAIT * n))
            .filter(|fx| fx.contains(&Effect::Send(uplink::start())))
            .count();
        assert_eq!(starts, usize::from(MIC_START_TRIES) - 1);
        e.record(false, now());
        assert_eq!(e.record(true, now()), [Effect::Send(uplink::start())]);
    }

    #[test]
    fn no_stream_restart_while_the_uplink_runs() {
        let mut e = answering();
        e.record(true, now());
        e.handle(mic_frame(0), now());
        e.local_audio = LocalAudio::Media;
        e.take(now());
        feed(&mut e, &set_ownership(true));
        let restarted = (1..=5)
            .flat_map(|n| e.tick(now() + STREAM_WAIT * n))
            .any(|fx| matches!(fx, Effect::RestartStream));
        assert!(!restarted);
    }

    #[test]
    fn a_stopped_uplink_restarts_a_stream_playing_here() {
        let mut e = answering();
        e.take(now());
        feed(&mut e, &set_ownership(true));
        e.handle(source(mac(LOCAL), Activity::MEDIA), now());
        e.record(true, now());
        e.handle(mic_frame(0), now());
        e.record(false, now());
        let fx = e.tick(now() + MIC_LINGER);
        assert_eq!(fx, [Effect::Send(uplink::stop()), Effect::RestartStream]);
    }

    #[test]
    fn a_take_asked_for_needs_a_session() {
        let mut e = engine();
        e.disconnected(now());
        assert!(e.take_audio(now()).is_empty());
    }

    #[test]
    fn a_stalled_stream_is_restarted_a_few_times() {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.local_audio = LocalAudio::Media;
        e.take(now());
        feed(&mut e, &set_ownership(true));
        let checks = std::iter::from_fn(|| {
            let at = e.next_wake()?;
            Some((at, e.tick(at)))
        })
        .take(30)
        .collect::<Vec<_>>();
        // The unanswered handshake's checks happen among them.
        let restarts = checks
            .iter()
            .filter(|(_, fx)| fx.iter().any(|fx| matches!(fx, Effect::RestartStream)))
            .map(|(at, _)| (*at - now()).as_secs())
            .collect::<Vec<_>>();
        assert_eq!(restarts, (1..=STREAM_RESTARTS as u64).collect::<Vec<_>>());
        assert_eq!(e.next_wake(), None, "gave up");
    }

    #[test]
    fn no_restart_after_losing_the_audio() {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.take(now());
        feed(&mut e, &set_ownership(true));
        feed(&mut e, &set_ownership(false));
        assert!(e.check_stream(now()).is_empty());
    }

    #[test]
    fn firmware_revocation_yields_once() {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.take(now());
        feed(&mut e, &set_ownership(true));
        assert_eq!(feed(&mut e, &set_ownership(false)), released());
        assert!(feed(&mut e, &set_ownership(false)).is_empty());
    }

    #[test]
    fn yield_request_yields_once() {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.take(now());
        assert_eq!(feed(&mut e, &yield_frame()), released());
        assert_eq!(
            feed(&mut e, &yield_frame()),
            [Effect::ReleaseAudio],
            "pauses again, no second ownership release"
        );
        assert!(feed(&mut e, &set_ownership(false)).is_empty());
    }

    #[test]
    fn a_pod_setting_set_here_shows_at_once() {
        let mut e = engine();
        assert_eq!(e.set_pod(PodSetting::VolumeSwipeLength, 2).len(), 1);
        assert_eq!(e.state.pods.get(PodSetting::VolumeSwipeLength), Some(2));
        assert_eq!(e.rename(" Pods ").len(), 1);
        assert_eq!(e.state.name.as_deref(), Some("Pods"));
    }

    #[test]
    fn conversation_awareness_ducks_our_media_while_speaking() {
        use crate::aacp::ControlCommand;
        let mut e = engine();
        let ca = |on: u8| {
            Packet::Control(ControlCommand {
                id: crate::aacp::ControlId::ConversationAwareness,
                value: [on, 0, 0, 0],
            })
        };
        let speaking = |level| Packet::ConversationAwareness(level);
        e.handle(source(mac(LOCAL), Activity::MEDIA), now());
        assert!(e.handle(speaking(1), now()).is_empty(), "off: nothing");
        e.handle(ca(1), now());
        assert_eq!(e.handle(speaking(1), now()), vec![Effect::Duck]);
        assert!(e.handle(speaking(2), now()).is_empty(), "once");
        assert_eq!(e.handle(speaking(8), now()), vec![Effect::Unduck]);
        assert!(e.handle(speaking(9), now()).is_empty());
        // Ducked, then the audio goes elsewhere: restored with the release.
        e.handle(speaking(1), now());
        assert_eq!(
            e.handle(source(mac(PEER), Activity::MEDIA), now()),
            vec![Effect::Unduck, Effect::ReleaseAudio]
        );
        // Not playing here: nothing to duck.
        assert!(e.handle(speaking(1), now()).is_empty());
        // Turning it off while ducked restores.
        e.handle(source(mac(LOCAL), Activity::MEDIA), now());
        assert_eq!(e.handle(speaking(1), now()), vec![Effect::Duck]);
        let fx = e.set_pod(PodSetting::ConversationAwareness, 2);
        assert_eq!(fx.len(), 2);
        assert!(matches!(fx[1], Effect::Unduck));
    }

    #[test]
    fn audio_source_naming_us_counts_as_owning() {
        let mut e = engine();
        e.handle(source(mac(PEER), Activity::MEDIA), now());
        assert_eq!(e.ownership(), Ownership::Idle);
        e.handle(source(mac(LOCAL), Activity::empty()), now());
        assert_eq!(e.ownership(), Ownership::Idle);
        assert!(
            e.handle(source(mac(LOCAL), Activity::MEDIA), now())
                .is_empty()
        );
        assert!(matches!(
            e.ownership(),
            Ownership::Owning(Held {
                playback: Playback::AsIs,
                ..
            })
        ));
        // Another device streaming: the pods switched to it, we lost the audio.
        assert_eq!(
            e.handle(source(mac(PEER), Activity::CALL), now()),
            vec![Effect::ReleaseAudio]
        );
        assert_eq!(e.ownership(), Ownership::Idle);
        // The revoke that follows (captured 30 ms later) releases nothing more.
        assert!(feed(&mut e, &set_ownership(false)).is_empty());
    }

    #[test]
    fn audio_source_does_not_cancel_a_claim() {
        let mut e = engine();
        e.take(now());
        e.handle(source(mac(PEER), Activity::MEDIA), now());
        assert!(e.ownership().is_held());
    }

    fn ears(primary: EarStatus, secondary: EarStatus) -> Packet {
        Packet::EarDetection(EarDetection { primary, secondary })
    }

    fn playing(e: &mut Engine, kind: Activity) {
        e.handle(source(mac(LOCAL), kind), now());
    }

    use EarStatus::{InCase, InEar, NotInEar};

    #[test]
    fn bud_out_pauses_and_back_in_resumes() {
        let mut e = engine();
        e.handle(ears(InEar, InEar), now());
        playing(&mut e, Activity::MEDIA);
        assert_eq!(e.handle(ears(InEar, NotInEar), now()), vec![Effect::Pause]);
        assert_eq!(e.handle(ears(InEar, InEar), now()), vec![Effect::Resume]);
        // Still playing here: the next removal pauses again.
        assert_eq!(e.handle(ears(NotInEar, InEar), now()), vec![Effect::Pause]);
    }

    #[test]
    fn another_device_streaming_forgets_an_ear_pause() {
        let mut e = engine();
        e.handle(ears(InEar, InEar), now());
        playing(&mut e, Activity::MEDIA);
        assert_eq!(e.handle(ears(InEar, NotInEar), now()), vec![Effect::Pause]);
        assert!(matches!(
            e.ownership(),
            Ownership::Owning(Held {
                playback: Playback::EarPaused,
                ..
            })
        ));
        e.handle(source(mac(PEER), Activity::MEDIA), now());
        assert!(e.handle(ears(InEar, InEar), now()).is_empty(), "no resume");
    }

    #[test]
    fn reconnects_without_an_ack() {
        let mut e = engine();
        assert_eq!(e.check_startup(now()), [Effect::Reconnect]);
        let mut e = engine();
        e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), now());
        assert_eq!(
            e.check_startup(now()),
            [Effect::Send(request_notifications())]
        );
    }

    #[test]
    fn reports_both_proximity_keys() {
        let mut e = engine();
        let irk: [u8; 16] = std::array::from_fn(|i| i as u8);
        let body = [
            &[0x02, 0x01, 0x00, 0x10, 0x00][..],
            &irk,
            &[0x04, 0x00, 0x10, 0x00],
            &[0xee; 16],
        ]
        .concat();
        let frame = [&[0x04, 0x00, 0x04, 0x00, 0x31, 0x00][..], &body].concat();
        assert_eq!(
            feed(&mut e, &frame),
            [
                Effect::LearnedKey {
                    pods: mac(PODS),
                    kind: KeyType::Irk,
                    key: irk
                },
                Effect::LearnedKey {
                    pods: mac(PODS),
                    kind: KeyType::EncryptionKey,
                    key: [0xee; 16]
                }
            ]
        );
    }

    #[test]
    fn the_cycle_is_shown_as_set_until_reported_or_updated() {
        use crate::aacp::{ListeningModes, NoiseControlMode};
        let report = |firmware: &str| {
            Packet::DeviceInformation(DeviceInformation {
                firmware: Some(firmware.into()),
                ..Default::default()
            })
        };
        let two = Cycle::OFFERED.toggled(NoiseControlMode::Adaptive).unwrap();
        let mut idle = Engine::new(None, Settings::default());
        assert!(idle.set_cycle(two).is_empty(), "nothing without a session");
        let mut e = engine();
        e.handle(report("1.0"), now());
        assert_eq!(e.state().cycle, None, "unknown until set");
        assert_eq!(e.set_cycle(two), [Effect::Send(protocol::set_cycle(two))]);
        assert_eq!(e.state().cycle, Some(two));
        // A report wins.
        let others = ListeningModes::TRANSPARENCY | ListeningModes::ADAPTIVE;
        e.handle(
            Packet::Control(ControlCommand {
                id: ControlId::ListeningModeConfigs,
                value: [others.bits(), 0, 0, 0],
            }),
            now(),
        );
        assert_eq!(e.state().cycle, Cycle::new(others));
        // Kept over a reconnect, as shown.
        e.disconnected(now());
        e.connected(mac(PODS), now() + Duration::from_secs(1));
        assert_eq!(e.state().cycle, Cycle::new(others));
        assert!(e.handle(report("1.0"), now()).is_empty());
        // Updated pods start from the default again.
        e.handle(report("2.0"), now());
        assert_eq!(e.state().cycle, None);
    }

    #[test]
    fn takes_the_case_level_from_the_advertisement() {
        use aes::cipher::{BlockEncrypt, KeyInit};
        // The Core spec's sample IRK and address (see `ble`).
        let mut irk = 0xec0234a357c8ad05341010a60a397d9b_u128.to_be_bytes();
        irk.reverse();
        let address = [0x70, 0x81, 0x94, 0x0d, 0xfb, 0xaa];
        let encryption = [0x42; 16];
        let mut block = [0u8; 16];
        block[3] = 0x80 | 57;
        let mut block = block.into();
        aes::Aes128::new(&encryption.into()).encrypt_block(&mut block);
        let advertisement = [&[crate::ble::PROXIMITY_PAIRING][..], &[0; 8], &block[..]].concat();
        let keys = || {
            let keys = crate::ble::PodsKeys {
                irk,
                encryption: Some(encryption),
            };
            [(mac(PODS), keys)]
        };
        let mut e = engine();
        e.handle(
            Packet::Battery(vec![crate::aacp::BatteryInfo::new(
                crate::aacp::BatteryComponent::Case,
                60,
                crate::aacp::ChargingStatus::Disconnected,
            )]),
            now(),
        );
        assert!(
            e.nearby(address, &advertisement, keys(), now()).is_empty(),
            "connected"
        );
        let case = e.state().battery.case.unwrap();
        assert_eq!(case.level.get(), 57);
        assert!(matches!(
            case.status,
            Some(crate::aacp::ChargingStatus::Disconnected)
        ));
    }

    #[test]
    fn the_setup_follows_the_handshake_ack() {
        let mut e = engine();
        let setup = session_setup_frames().map(Effect::Send);
        assert_eq!(
            e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), now()),
            setup
        );
    }

    #[test]
    fn a_reset_keeps_what_is_shown_but_asks_for_the_burst_again() {
        let mut e = engine();
        e.handle(
            Packet::Battery(vec![crate::aacp::BatteryInfo::new(
                crate::aacp::BatteryComponent::Left,
                70,
                crate::aacp::ChargingStatus::Discharging,
            )]),
            now(),
        );
        feed(
            &mut e,
            &crate::protocol::set_noise_control(crate::aacp::NoiseControlMode::Transparency),
        );
        feed(&mut e, CONNECTED_DEVICES);
        let mut long_gone = Engine {
            state: e.state.clone(),
            ..engine()
        };
        reconnect(&mut long_gone, CARRY_OVER + Duration::from_secs(1));
        assert!(long_gone.state().battery.is_empty(), "too long ago");
        let mut other_pods = Engine {
            state: e.state.clone(),
            ..engine()
        };
        other_pods.disconnected(now());
        other_pods.connected(mac(PEER), now());
        assert!(other_pods.state().battery.is_empty(), "other pods");
        reconnect(&mut e, Duration::from_secs(6));
        let state = e.state();
        assert!(matches!(
            state.noise_mode,
            Some(crate::aacp::NoiseControlMode::Transparency)
        ));
        let left = state.battery.left.expect("carried over");
        assert_eq!(left.level.get(), 70);
        assert!(!state.battery.is_live(), "last known only");
        assert!(state.hosts.is_none(), "routing starts afresh");
        e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), now());
        assert_eq!(
            e.check_startup(now()),
            [Effect::Send(request_notifications())],
            "carried levels aren't this session's burst"
        );
    }

    fn battery(
        component: crate::aacp::BatteryComponent,
        status: crate::aacp::ChargingStatus,
    ) -> Packet {
        Packet::Battery(vec![crate::aacp::BatteryInfo::new(component, 80, status)])
    }

    /// When the redials after a drop at `now()` come.
    fn redials(e: &mut Engine) -> Vec<u64> {
        std::iter::from_fn(|| {
            let at = e.next_wake()?;
            let fx = e.tick(at);
            assert_eq!(fx, [Effect::ConnectPods(mac(PODS))]);
            Some((at - now()).as_secs())
        })
        .collect()
    }

    #[test]
    fn redials_after_an_unexpected_drop() {
        use crate::aacp::{BatteryComponent::*, Bud, ChargingStatus::*, PrimaryBud};
        let mut e = engine();
        e.handle(
            Packet::PrimaryBud(PrimaryBud {
                bud: Bud::Right,
                active: false,
                peer: true,
            }),
            now(),
        );
        // Captured Oct 4 17:14: the other bud asleep in the case, then the
        // primary into the case as that one came out: its live battery
        // report, but no ear report yet.
        e.handle(ears(InEar, EarStatus::Disconnected), now());
        e.handle(ears(InCase, EarStatus::Disconnected), now());
        e.handle(battery(Left, Discharging), now());
        e.disconnected(now());
        assert_eq!(redials(&mut e), [3, 6, 9]);
        // Back: no more redials, and none while the session is up.
        let mut e = engine();
        e.handle(ears(InEar, InEar), now());
        e.disconnected(now());
        e.connected(mac(PODS), now() + Duration::from_secs(1));
        let fx = e.tick(now() + Duration::from_secs(5));
        assert!(!fx.iter().any(|fx| matches!(fx, Effect::ConnectPods(_))));
    }

    #[test]
    fn no_redial_once_stowed_or_without_auto_connect() {
        use crate::aacp::{BatteryComponent::*, Bud, ChargingStatus::*, PrimaryBud};
        let mut e = engine();
        e.handle(
            Packet::PrimaryBud(PrimaryBud {
                bud: Bud::Left,
                active: false,
                peer: true,
            }),
            now(),
        );
        e.handle(battery(Right, Disconnected), now());
        e.handle(ears(InCase, EarStatus::Disconnected), now());
        e.disconnected(now());
        assert_eq!(e.next_wake(), None, "the case closed");
        let mut e = engine();
        e.set(Setting::AutoConnect, false);
        e.handle(ears(InEar, InEar), now());
        e.disconnected(now());
        assert_eq!(e.next_wake(), None);
    }

    #[test]
    fn nearby_pods_are_connected_once_per_gap() {
        // The Core spec's sample (see `ble`).
        let mut irk = 0xec0234a357c8ad05341010a60a397d9b_u128.to_be_bytes();
        irk.reverse();
        let address = [0x70, 0x81, 0x94, 0x0d, 0xfb, 0xaa];
        let keys = || {
            let keys = crate::ble::PodsKeys {
                irk,
                encryption: None,
            };
            [(mac(PODS), keys)]
        };
        let mut e = Engine::new(None, Settings::default());
        assert!(
            e.nearby([0x40, 1, 2, 3, 4, 5], &[], keys(), now())
                .is_empty(),
            "a stranger"
        );
        assert_eq!(
            e.nearby(address, &[], keys(), now()),
            [Effect::ConnectPods(mac(PODS))]
        );
        assert!(
            e.nearby(address, &[], keys(), now()).is_empty(),
            "the other bud"
        );
        let later = now() + REDIAL_GAP;
        assert_eq!(
            e.nearby(address, &[], keys(), later),
            [Effect::ConnectPods(mac(PODS))]
        );
        e.connected(mac(PODS), later);
        assert!(
            e.nearby(address, &[], keys(), later + REDIAL_GAP)
                .is_empty(),
            "connected"
        );
        e.disconnected(later);
        e.set(Setting::AutoConnect, false);
        assert!(
            e.nearby(address, &[], keys(), later + REDIAL_GAP)
                .is_empty()
        );
    }

    #[test]
    fn no_switching_without_auto_switch_or_a_session() {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.set(Setting::AutoSwitch, false);
        assert!(e.call_started(now()).is_empty());
        e.set(Setting::AutoSwitch, true);
        e.disconnected(now());
        assert!(e.call_started(now()).is_empty());
    }

    #[test]
    fn a_session_silent_after_the_ack_reconnects() {
        // Captured Oct 18 13:36:54: the ack, then nothing for 53 minutes.
        let mut e = engine();
        e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), now());
        (0..STARTUP_RETRIES).for_each(|_| {
            assert_eq!(
                e.check_startup(now()),
                [Effect::Send(request_notifications())]
            );
        });
        assert_eq!(e.check_startup(now()), [Effect::Reconnect]);
        // Answering but holding the state half back: keeps waiting.
        let mut e = engine();
        e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), now());
        e.handle(
            Packet::DeviceInformation(DeviceInformation {
                name: Some("AirPods Pro".into()),
                ..Default::default()
            }),
            now(),
        );
        (0..STARTUP_RETRIES).for_each(|_| {
            e.check_startup(now());
        });
        assert!(e.check_startup(now()).is_empty());
    }

    #[test]
    fn a_refused_handshake_reconnects() {
        // Oct 28: the channel already had a session, then silence.
        let ack = hex::decode("01000400850001000300000000000000").unwrap();
        let mut e = engine();
        assert!(e.handle(Packet::parse(&ack).unwrap(), now()).is_empty());
        assert_eq!(e.check_startup(now()), [Effect::Reconnect]);
    }

    #[test]
    fn rerequests_notifications_only_without_battery() {
        let mut e = engine();
        e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), now());
        // Only the settings half.
        e.handle(
            Packet::DeviceInformation(DeviceInformation {
                name: Some("AirPods Pro".into()),
                ..Default::default()
            }),
            now(),
        );
        (0..STARTUP_RETRIES).for_each(|_| {
            assert_eq!(
                e.check_startup(now()),
                [Effect::Send(request_notifications())]
            );
        });
        assert!(e.check_startup(now()).is_empty(), "gives up");
        let mut e = engine();
        e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), now());
        e.handle(
            Packet::Battery(vec![crate::aacp::BatteryInfo {
                component: crate::aacp::BatteryComponent::Left,
                level: 80u8.try_into().ok(),
                status: None,
            }]),
            now(),
        );
        assert!(e.check_startup(now()).is_empty());
    }

    #[test]
    fn a_call_here_takes_the_audio_even_from_a_call() {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.handle(source(mac(PEER), Activity::CALL), now());
        assert_eq!(sends(&e.call_started(now())), 4);
        assert_eq!(sends(&e.call_started(now())), 4, "unconfirmed: again");
    }

    #[test]
    fn media_starting_here_takes_the_audio() {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        assert!(e.media_started(now()).is_empty(), "nothing known yet");
        e.handle(source(mac(PEER), Activity::CALL), now());
        assert!(e.media_started(now()).is_empty(), "the peer is on a call");
        e.handle(source(mac(PEER), Activity::CALL | Activity::MEDIA), now());
        assert!(e.media_started(now()).is_empty(), "a call, with media too");
        e.handle(source(mac(PEER), Activity::MEDIA), now());
        assert_eq!(
            sends(&e.media_started(now())),
            4,
            "ownership + 3 handoff frames"
        );
        assert_eq!(sends(&e.media_started(now())), 4, "unconfirmed: again");
        feed(&mut e, &set_ownership(true));
        assert!(e.media_started(now()).is_empty(), "confirmed");
    }

    #[test]
    fn local_audio_takes_on_its_starts() {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.handle(source(mac(PEER), Activity::MEDIA), now());
        assert_eq!(sends(&e.local_audio(LocalAudio::Media, now())), 4);
        assert!(
            e.local_audio(LocalAudio::Media, now()).is_empty(),
            "still playing"
        );
        assert_eq!(
            sends(&e.local_audio(LocalAudio::Call, now())),
            4,
            "a call over media"
        );
        assert!(
            e.local_audio(LocalAudio::Media, now()).is_empty(),
            "the call ended"
        );
        assert!(e.local_audio(LocalAudio::Silent, now()).is_empty());
    }

    /// Something plays here and on the peer, with the buds in the case;
    /// then a bud goes into an ear: does this host take?
    fn ear_takes(here: LocalAudio, there: Activity, pods_owner: bool) -> bool {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        if pods_owner {
            feed(&mut e, &set_ownership(true));
            e.handle(source(mac(PEER), Activity::MEDIA), now()); // lost it, bare
        }
        e.handle(source(mac(PEER), there), now());
        e.handle(ears(InCase, InCase), now());
        e.local_audio(here, now());
        e.handle(ears(InEar, InCase), now())
            .iter()
            .any(|e| matches!(e, Effect::Send(_)))
    }

    #[test]
    fn a_bud_worn_takes_by_what_plays_on_each_host() {
        use LocalAudio::{Call, Media, Silent};
        let (none, media, call) = (Activity::empty(), Activity::MEDIA, Activity::CALL);
        assert!(!ear_takes(Silent, none, false), "nothing plays here");
        assert!(ear_takes(Media, none, false), "nothing plays there");
        assert!(!ear_takes(Media, call, false), "their call wins");
        assert!(ear_takes(Call, media, false), "our call wins");
        assert!(!ear_takes(Media, media, false), "media on both: theirs");
        assert!(ear_takes(Media, media, true), "media on both: ours");
        assert!(!ear_takes(Call, call, false), "calls on both: theirs");
    }

    #[test]
    fn no_take_while_both_buds_are_in_the_case() {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.handle(source(mac(PEER), Activity::MEDIA), now());
        e.handle(ears(InCase, InCase), now());
        assert!(e.media_started(now()).is_empty());
        assert!(e.call_started(now()).is_empty());
        e.handle(ears(InEar, InCase), now());
        assert_eq!(sends(&e.media_started(now())), 4, "one bud out: take");
        feed(&mut e, &set_ownership(true));
        let away = e.handle(ears(InCase, InCase), now());
        assert!(
            matches!(away[..], [Effect::ReleaseAudio]),
            "nothing to the pods: they page us back"
        );
        assert!(matches!(e.ownership(), Ownership::Idle));
    }

    #[test]
    fn a_take_the_pods_wont_answer_routes_at_once() {
        // The peer streams without claiming: we let go, the pods still count
        // us as owner, and our next claim changes nothing for them.
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.handle(source(mac(PEER), Activity::MEDIA), now());
        e.media_started(now());
        feed(&mut e, &set_ownership(true));
        let lost = e.handle(source(mac(PEER), Activity::MEDIA), now());
        assert!(matches!(lost[..], [Effect::ReleaseAudio]));
        let take = e.media_started(now());
        assert_eq!(sends(&take), 4, "the handoff still pauses the peer");
        assert!(take.iter().any(|e| matches!(e, Effect::RouteAudio)));
        assert!(matches!(e.ownership(), Ownership::Owning(_)));
    }

    #[test]
    fn release_forgets_an_ear_pause() {
        let mut e = engine();
        playing(&mut e, Activity::MEDIA);
        e.handle(ears(EarStatus::InEar, EarStatus::InEar), now());
        assert_eq!(
            e.handle(ears(EarStatus::InEar, EarStatus::NotInEar), now()),
            vec![Effect::Pause]
        );
        feed(&mut e, &yield_frame());
        assert!(
            e.handle(ears(EarStatus::InEar, EarStatus::InEar), now())
                .is_empty()
        );
    }

    #[test]
    fn both_out_pauses_without_resume() {
        let mut e = engine();
        e.handle(ears(InEar, InEar), now());
        playing(&mut e, Activity::MEDIA);
        assert_eq!(e.handle(ears(InEar, NotInEar), now()), vec![Effect::Pause]);
        assert!(e.handle(ears(InCase, NotInEar), now()).is_empty());
        assert!(e.handle(ears(InEar, InEar), now()).is_empty());
    }

    #[test]
    fn no_pause_unless_playing_media_here() {
        let mut e = engine();
        e.handle(ears(InEar, InEar), now());
        assert!(
            e.handle(ears(InEar, NotInEar), now()).is_empty(),
            "nothing playing"
        );
        e.handle(ears(InEar, InEar), now());
        playing(&mut e, Activity::CALL);
        assert!(
            e.handle(ears(InEar, NotInEar), now()).is_empty(),
            "calls are not paused"
        );
        e.handle(ears(InEar, InEar), now());
        e.handle(source(mac(PEER), Activity::MEDIA), now());
        assert!(
            e.handle(ears(InEar, NotInEar), now()).is_empty(),
            "another device plays"
        );
    }

    #[test]
    fn declined_handoff_releases_audio_without_a_message() {
        let mut e = engine();
        feed(&mut e, CONNECTED_DEVICES);
        e.take(now());
        let declined = routing_frame(
            b"audioRoutingSetOwnershipToFalse audioRoutingShowReverseUI reason ReverseBannerTapped",
        );
        assert_eq!(feed(&mut e, &declined), vec![Effect::ReleaseAudio]);
        assert_eq!(e.ownership(), Ownership::Idle);
    }

    /// Both buds in an ear.
    fn worn(e: &mut Engine) {
        e.handle(
            Packet::PrimaryBud(crate::aacp::PrimaryBud {
                bud: crate::aacp::Bud::Left,
                active: false,
                peer: true,
            }),
            now(),
        );
        e.handle(ears(InEar, InEar), now());
    }

    #[test]
    fn alone_with_the_buds_in_the_case_takes_once_one_is_out() {
        // Captured 22:36: pods charging in the case, connected; as the only
        // host the laptop took the audio from other headphones.
        let mut e = engine();
        e.handle(
            Packet::PrimaryBud(crate::aacp::PrimaryBud {
                bud: crate::aacp::Bud::Left,
                active: false,
                peer: true,
            }),
            now(),
        );
        assert!(
            feed(&mut e, &only_local_connected()).is_empty(),
            "ears unknown"
        );
        assert!(e.handle(ears(InCase, InCase), now()).is_empty());
        assert_eq!(
            e.handle(ears(NotInEar, InCase), now()),
            [Effect::RouteAudio]
        );
    }

    #[test]
    fn a_take_asked_for_while_alone_holds_the_audio_at_once() {
        // Reported Dec 28 (#8): the only host, buds in the open case,
        // `calvados take` routed the audio and stayed "claiming" for good.
        let mut e = engine();
        feed(&mut e, &only_local_connected());
        e.handle(ears(InCase, InCase), now());
        assert_eq!(e.take_audio(now()), [Effect::RouteAudio]);
        assert!(matches!(e.ownership(), Ownership::Owning(_)));
    }

    /// `ConnectedDevices` listing only LOCAL.
    fn only_local_connected() -> Vec<u8> {
        [&CONNECTED_DEVICES[..8], &[0x01], &CONNECTED_DEVICES[17..]].concat()
    }

    #[test]
    fn takes_audio_when_alone() {
        let mut e = engine();
        worn(&mut e);
        assert_eq!(
            feed(&mut e, &only_local_connected()),
            vec![Effect::RouteAudio]
        );
        assert!(matches!(
            e.ownership(),
            Ownership::Owning(Held {
                playback: Playback::AsIs,
                ..
            })
        ));
        // Already holding it: no repeat.
        assert!(feed(&mut e, &only_local_connected()).is_empty());
    }

    #[test]
    fn no_auto_take_with_another_device_connected() {
        let mut e = engine();
        assert!(feed(&mut e, CONNECTED_DEVICES).is_empty());
        assert_eq!(e.ownership(), Ownership::Idle);
    }

    #[test]
    fn takes_audio_when_the_peer_leaves() {
        let mut e = engine();
        worn(&mut e);
        feed(&mut e, CONNECTED_DEVICES);
        assert_eq!(
            feed(&mut e, &only_local_connected()),
            vec![Effect::RouteAudio]
        );
    }

    /// `DeviceConnection`: PEER (a host) disconnected, as captured.
    fn peer_disconnected() -> Vec<u8> {
        vec![
            0x04, 0x00, 0x04, 0x00, 0x0c, 0x00, 0xaa, 0x99, 0x88, 0x77, 0x66, 0x02, 0x00, 0x01,
        ]
    }

    #[test]
    fn no_auto_take_from_the_partial_burst_before_the_list() {
        // Captured order at session start: DeviceConnection(us, connected)
        // arrives before the ConnectedDevices list naming the other host too.
        let mut e = engine();
        let us_connected = [
            0x04, 0x00, 0x04, 0x00, 0x0c, 0x00, 0x55, 0x44, 0x33, 0x22, 0x11, 0x02, 0x01, 0x01,
        ];
        assert!(feed(&mut e, &us_connected).is_empty());
        assert!(feed(&mut e, CONNECTED_DEVICES).is_empty());
        assert_eq!(e.ownership(), Ownership::Idle);
    }

    #[test]
    fn takes_audio_when_the_peer_disconnects() {
        // The pods announce a host leaving with DeviceConnection; lists only
        // come again with a primary switch.
        let mut e = engine();
        worn(&mut e);
        assert!(feed(&mut e, CONNECTED_DEVICES).is_empty());
        assert_eq!(feed(&mut e, &peer_disconnected()), vec![Effect::RouteAudio]);
        assert!(matches!(
            e.ownership(),
            Ownership::Owning(Held {
                playback: Playback::AsIs,
                ..
            })
        ));
    }

    #[test]
    fn no_auto_take_from_a_bud_reconnecting() {
        // Released while alone (yielded): a bud reconnecting changes no
        // hosts, so it mustn't take the audio back.
        let mut e = engine();
        worn(&mut e);
        feed(&mut e, CONNECTED_DEVICES);
        feed(&mut e, &peer_disconnected());
        assert_eq!(feed(&mut e, &yield_frame()), released());
        let bud_connected = [
            0x04, 0x00, 0x04, 0x00, 0x0c, 0x00, 0x02, 0xff, 0xee, 0xdd, 0xcc, 0x02, 0x01, 0x02,
        ];
        assert!(feed(&mut e, &bud_connected).is_empty());
        assert_eq!(e.ownership(), Ownership::Idle);
    }

    /// `DeviceConnection(PEER, connected, host)`: the phone's own entry, which
    /// leads every session's burst on the phone.
    fn first_host_announced() -> Vec<u8> {
        vec![
            0x04, 0x00, 0x04, 0x00, 0x0c, 0x00, 0xaa, 0x99, 0x88, 0x77, 0x66, 0x02, 0x01, 0x01,
        ]
    }

    #[test]
    fn infers_local_mac_from_the_first_announced_host() {
        // Fresh install, laptop connected: smart routing works right away.
        let mut e = session(None);
        assert!(
            feed(&mut e, &first_host_announced()).is_empty(),
            "not persisted"
        );
        assert!(feed(&mut e, CONNECTED_DEVICES).is_empty());
        assert_eq!(e.local_mac(), Some(mac(PEER)));
        // Take targets the other host (LOCAL from the test's perspective).
        assert_eq!(sends(&e.take(now())), 4);
        // Not kept across sessions until confirmed.
        reconnect(&mut e, Duration::from_secs(1));
        assert_eq!(e.local_mac(), None);
    }

    /// History as captured on a fresh connect: LOCAL (the laptop) connected
    /// `laptop_age` ago, PEER (us, from the test's perspective) `own_age` ago.
    fn history(laptop_age: u64, own_age: u64) -> Packet {
        use crate::aacp::{ConnectionHistory, HistoryEvent, LinkChange};
        let now = Duration::from_secs(629);
        let event = |mac, age| HistoryEvent {
            time: now - Duration::from_secs(age),
            mac,
            change: LinkChange::HostConnected,
        };
        Packet::ConnectionHistory(ConnectionHistory {
            now,
            events: vec![event(mac(LOCAL), laptop_age), event(mac(PEER), own_age)],
        })
    }

    #[test]
    fn infers_local_mac_from_the_just_connected_host() {
        // Fresh connect with the laptop connected: the list comes before any
        // DeviceConnection, so only the history tells.
        let mut e = session(None);
        assert!(e.handle(history(7, 0), now()).is_empty(), "not persisted");
        feed(&mut e, CONNECTED_DEVICES);
        assert_eq!(e.local_mac(), Some(mac(PEER)));
    }

    #[test]
    fn take_hands_off_to_a_host_named_only_by_the_history() {
        // Linux capture: the session got the history but never a device list.
        let mut e = engine();
        e.handle(history(1, 33), now());
        assert_eq!(sends(&e.take(now())), 4, "ownership + 3 handoff frames");
    }

    #[test]
    fn no_inference_from_an_old_connection() {
        let mut e = session(None);
        e.handle(history(60, 30), now());
        feed(&mut e, CONNECTED_DEVICES);
        assert_eq!(e.local_mac(), None);
    }

    #[test]
    fn inferred_local_mac_is_confirmed_when_alone() {
        let mut e = session(None);
        feed(&mut e, &first_host_announced());
        feed(&mut e, CONNECTED_DEVICES);
        let laptop_left = [
            0x04, 0x00, 0x04, 0x00, 0x0c, 0x00, 0x55, 0x44, 0x33, 0x22, 0x11, 0x02, 0x00, 0x01,
        ];
        let fx = feed(&mut e, &laptop_left);
        assert_eq!(fx[0], Effect::LearnedLocalMac(mac(PEER)), "now persisted");
        reconnect(&mut e, Duration::from_secs(1));
        assert_eq!(e.local_mac(), Some(mac(PEER)));
    }

    #[test]
    fn inferred_local_mac_missing_from_the_list_is_dropped() {
        let mut e = session(None);
        let stranger = [
            0x04, 0x00, 0x04, 0x00, 0x0c, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x01, 0x01,
        ];
        feed(&mut e, &stranger);
        feed(&mut e, CONNECTED_DEVICES);
        assert_eq!(e.local_mac(), None);
    }

    #[test]
    fn learns_local_mac_when_the_other_host_disconnects() {
        // Fresh install with the laptop connected: no one-entry list ever
        // comes, but the laptop leaving leaves us as the only host.
        let mut e = session(None);
        worn(&mut e);
        assert!(feed(&mut e, CONNECTED_DEVICES).is_empty());
        let laptop_left = [
            0x04, 0x00, 0x04, 0x00, 0x0c, 0x00, 0x55, 0x44, 0x33, 0x22, 0x11, 0x02, 0x00, 0x01,
        ];
        assert_eq!(
            feed(&mut e, &laptop_left),
            vec![Effect::LearnedLocalMac(mac(PEER)), Effect::RouteAudio]
        );
        assert_eq!(e.local_mac(), Some(mac(PEER)));
    }

    #[test]
    fn learns_local_mac_from_single_connected_device() {
        let mut e = session(None);
        worn(&mut e);
        let single = only_local_connected();
        assert_eq!(
            feed(&mut e, &single),
            vec![Effect::LearnedLocalMac(mac(LOCAL)), Effect::RouteAudio]
        );
        assert_eq!(e.local_mac(), Some(mac(LOCAL)));
        assert!(feed(&mut e, &single).is_empty());
    }

    #[test]
    fn learns_local_mac_from_the_pods_reply() {
        // Nothing plays: the reply names the host that asked.
        let mut e = session(None);
        assert!(
            e.handle(source(MacAddress::new([0; 6]), Activity::empty()), now())
                .is_empty()
        );
        assert!(
            e.handle(source(mac(PEER), Activity::MEDIA), now())
                .is_empty()
        );
        assert_eq!(e.local_mac(), None);
        assert_eq!(
            e.handle(source(mac(LOCAL), Activity::empty()), now()),
            [Effect::LearnedLocalMac(mac(LOCAL))]
        );
    }

    mod update {
        use super::*;
        use crate::aacp::{BatteryComponent, BatteryInfo, ChargingStatus, PrimaryBud};
        use crate::superbinary::tests::package;
        use crate::update::{UpdateStatus, WATCHDOG};

        fn release() -> Option<Release> {
            release_of("9.0.348")
        }

        fn release_of(version: &str) -> Option<Release> {
            Some(Release {
                version: version.parse().ok()?,
                build: String::new(),
                package: None,
                id: None,
            })
        }

        /// Once a connect has settled.
        fn later() -> Instant {
            now() + UARP_SETTLE
        }

        /// A settled session: acked, the burst in, both buds in the charging
        /// case. No `0x1D` came and no other host was connected, so its
        /// version query is out; then PEER connects and the pods report 7.1.
        fn ready() -> Engine {
            let mut e = engine();
            e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), now());
            feed(&mut e, LOCAL_ALONE);
            settle(&mut e, now());
            let fx = e.tick(later());
            assert_eq!(kinds(&fx), [0x00, 0x01, 0x03], "the version query");
            feed(&mut e, CONNECTED_DEVICES);
            e.state.firmware.model = Some("A3048".into());
            e.state.firmware.reported = Some("71.2256000021000000.6663".into());
            e
        }

        /// The state half of a burst, at `at`: buds in the charging case,
        /// the primary.
        fn settle(e: &mut Engine, at: Instant) -> Vec<Effect> {
            let battery = |component, status| BatteryInfo::new(component, 40, status);
            [
                Packet::EarDetection(EarDetection {
                    primary: EarStatus::InCase,
                    secondary: EarStatus::InCase,
                }),
                Packet::Battery(vec![
                    battery(BatteryComponent::Left, ChargingStatus::Charging),
                    battery(BatteryComponent::Right, ChargingStatus::Charging),
                    battery(BatteryComponent::Case, ChargingStatus::Charging),
                ]),
                Packet::PrimaryBud(PrimaryBud {
                    bud: Bud::Left,
                    active: false,
                    peer: true,
                }),
            ]
            .into_iter()
            .flat_map(|packet| e.handle(packet, at))
            .collect()
        }

        /// The UARP messages among `fx`.
        fn uarp(fx: &[Effect]) -> Vec<Vec<u8>> {
            fx.iter()
                .filter_map(|effect| match effect {
                    Effect::Send(frame) => match Packet::parse(frame) {
                        Some(Packet::Uarp(message)) => Some(message),
                        _ => None,
                    },
                    _ => None,
                })
                .collect()
        }

        fn kinds(fx: &[Effect]) -> Vec<u16> {
            uarp(fx)
                .iter()
                .map(|message| u16::from_be_bytes([message[0], message[1]]))
                .collect()
        }

        /// The news sent to PEER among `fx`.
        fn told(fx: &[Effect]) -> Vec<News> {
            fx.iter()
                .filter_map(|effect| match effect {
                    Effect::Send(frame) => match Packet::parse(frame) {
                        Some(Packet::Opaque(opaque)) if opaque.opcode == 0x10 => {
                            assert_eq!(opaque.payload[..6], [0xaa, 0x99, 0x88, 0x77, 0x66, 0x02]);
                            News::decode(&opaque.payload[8..])
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .collect()
        }

        /// A UARP message from the pods, in its AACP frame.
        fn from_pods(e: &mut Engine, kind: u16, payload: &[u8], at: Instant) -> Vec<Effect> {
            let len = u16::try_from(payload.len()).unwrap();
            let message = [
                &kind.to_be_bytes()[..],
                &len.to_be_bytes(),
                &[0, 9],
                payload,
            ]
            .concat();
            feed_at(e, &uarp::frame(&message), at)
        }

        /// The information response naming `version` running.
        fn running_version(e: &mut Engine, version: [u32; 3]) -> Vec<Effect> {
            let value = version
                .into_iter()
                .chain([0])
                .flat_map(u32::to_be_bytes)
                .collect::<Vec<_>>();
            let payload = [&[0, 0, 0, 0, 0, 5, 0, 0, 0, 16][..], &value].concat();
            from_pods(e, 4, &payload, later())
        }

        fn running(e: &mut Engine) {
            e.prepare_update(release(), Goal::Install).unwrap();
            let fx = e.package(Some(package()), later());
            assert_eq!(told(&fx), [News::Update(UpdateStatus::Offered)]);
            assert_eq!(kinds(&fx), [0x00, 0x01, 0x05], "offered at once");
        }

        #[test]
        fn uarp_waits_for_a_settled_session() {
            let mut e = engine();
            assert_eq!(
                kinds(&e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), now())),
                []
            );
            assert_eq!(kinds(&feed(&mut e, CONNECTED_DEVICES)), []);
            assert_eq!(kinds(&settle(&mut e, now())), [], "a connect is fresh");
            assert_eq!(e.next_wake(), Some(now() + STARTUP_WAIT));
            e.tick(now() + STARTUP_WAIT);
            // Not while another host is connected: it would keep UARP from it.
            assert_eq!(e.next_wake(), None);
            assert_eq!(kinds(&e.tick(later())), []);
            assert_eq!(kinds(&feed(&mut e, LOCAL_ALONE)), [0x00, 0x01, 0x03]);
            assert_eq!(e.next_wake(), None, "asked once a session");
            // The pods' own offer goes unanswered; a downstream endpoint is
            // acknowledged.
            assert_eq!(kinds(&from_pods(&mut e, 5, &[0; 30], later())), []);
            assert_eq!(kinds(&from_pods(&mut e, 0x17, &[0, 2], later())), [0x18]);
            // Without the state half, never.
            let mut e = engine();
            e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), now());
            feed(&mut e, CONNECTED_DEVICES);
            assert_eq!(kinds(&e.tick(later())), []);
            assert_eq!(kinds(&from_pods(&mut e, 0x17, &[0, 2], later())), []);
        }

        #[test]
        fn the_case_is_asked_its_version_through_the_bud() {
            let mut e = ready();
            let fx = from_pods(&mut e, 0x17, &[0, 1], later());
            assert_eq!(kinds(&fx), [0x18, 0x1b, 0x1b, 0x1b]);
            let relayed = uarp(&fx)[1..]
                .iter()
                .map(|message| {
                    assert_eq!(message[6..8], [0, 1], "to the case");
                    message[8..].to_vec()
                })
                .collect::<Vec<_>>();
            assert_eq!(relayed, uarp::running_version_query());
            // Its answers are only logged; nothing goes to the update.
            let answer = [&[0, 1][..], &uarp::running_version_query()[0]].concat();
            assert!(from_pods(&mut e, 0x1b, &answer, later()).is_empty());
            // The other bud is only acknowledged.
            assert_eq!(kinds(&from_pods(&mut e, 0x17, &[0, 2], later())), [0x18]);
        }

        #[test]
        fn a_case_probe_ends_once_the_case_answered() {
            let mut e = ready();
            e.prepare_update(release(), Goal::ProbeCase).unwrap();
            assert_eq!(
                kinds(&e.package(Some(package()), later())),
                [0x00, 0x01, 0x05]
            );
            from_pods(&mut e, 0x17, &[0, 1], later());
            // The case's version: its information response, relayed.
            let info = [
                &[0, 4, 0, 26, 0, 3, 0, 0, 0, 0, 0, 5, 0, 0, 0, 16][..],
                &[0; 16],
            ]
            .concat();
            let fx = from_pods(&mut e, 0x1b, &[&[0, 1][..], &info].concat(), later());
            assert_eq!(kinds(&fx), [0x0c], "the offer withdrawn");
            assert_eq!(
                e.update_status(),
                Some(UpdateStatus::Failed(Failure::Cancelled))
            );
        }

        #[test]
        fn a_case_probe_offers_the_latest_as_the_next_release() {
            let mut e = ready();
            e.state.firmware.exact = "9.0.348".parse().ok();
            assert_eq!(
                e.prepare_update(release(), Goal::Install).err(),
                Some(Refusal::NotNewer)
            );
            e.prepare_update(release(), Goal::ProbeCase).unwrap();
            let offer = uarp(&e.package(Some(package()), later()))
                .into_iter()
                .find(|message| message[1] == 0x05)
                .unwrap();
            let next = "9.0.349".parse::<ExactVersion>().unwrap().to_be_bytes();
            assert!(
                offer.windows(next.len()).any(|window| window == next),
                "claims 9.0.349"
            );
        }

        #[test]
        fn the_running_version_is_learned_and_shared() {
            let mut e = ready();
            let fx = running_version(&mut e, [7, 1, 21]);
            let exact = "7.1.21".parse().unwrap();
            assert_eq!(e.state().firmware.exact, Some(exact));
            assert_eq!(told(&fx), [News::Firmware(exact)]);
            // A host joining hears it too.
            assert_eq!(
                told(&feed(&mut e, CONNECTED_DEVICES)),
                [News::Firmware(exact)]
            );
        }

        #[test]
        fn the_exact_version_is_asked_only_without_a_report() {
            let mut e = ready();
            running_version(&mut e, [9, 0, 348]);
            // Hours later, the same pods: known, so UARP stays free for a
            // host that updates (the pods serve one per link).
            let back = later() + CARRY_OVER * 60;
            e.disconnected(later());
            e.connected(mac(PODS), back);
            e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), back);
            feed_at(&mut e, CONNECTED_DEVICES, back);
            settle(&mut e, back);
            assert_eq!(kinds(&e.tick(back + UARP_SETTLE)), []);
            assert_eq!(e.state().firmware.exact, "9.0.348".parse().ok());
            // Another build reported: not asked (the report tells enough);
            // the latest release's build is that release.
            let info = |firmware: &str| {
                Packet::DeviceInformation(crate::aacp::device_information::DeviceInformation {
                    name: None,
                    model: None,
                    firmware: Some(firmware.into()),
                })
            };
            let at = back + UARP_SETTLE;
            assert_eq!(kinds(&e.handle(info("91.3431040000000000.12"), at)), []);
            assert_eq!(kinds(&e.tick(at)), []);
            assert_eq!(e.state().firmware.exact, None);
            let latest = Release {
                id: Some(crate::firmware::BuildId::new("3431046004000000", "29")),
                ..release_of("9.1.47").unwrap()
            };
            assert!(e.state().firmware.older_than(&latest) == Some(true));
            e.release_known(latest);
            assert_eq!(e.state().firmware.exact, None, "not its build");
            assert_eq!(kinds(&e.handle(info("91.3431046004000000.29"), at)), []);
            assert_eq!(e.state().firmware.exact, "9.1.47".parse().ok());
        }

        #[test]
        fn a_rename_is_told() {
            let mut e = ready();
            assert_eq!(told(&e.rename("Pods")), [News::Name("Pods".into())]);
            let mut other = ready();
            feed(&mut other, &from_peer(News::Name("Pods".into())));
            assert_eq!(other.state.name.as_deref(), Some("Pods"));
        }

        #[test]
        fn the_cycle_set_is_told_and_shared() {
            use crate::aacp::NoiseControlMode;
            let mut e = ready();
            let two = Cycle::OFFERED.toggled(NoiseControlMode::Adaptive).unwrap();
            assert_eq!(told(&e.set_cycle(two)), [News::Cycle(two)]);
            assert_eq!(
                told(&feed(&mut e, CONNECTED_DEVICES)),
                [News::Cycle(two)],
                "to a host joining"
            );
        }

        #[test]
        fn only_pods_ready_for_it_are_updated() {
            let mut e = ready();
            assert_eq!(
                e.prepare_update(None, Goal::Install),
                Err(Refusal::NoRelease)
            );
            e.handle(
                Packet::EarDetection(EarDetection {
                    primary: EarStatus::InEar,
                    secondary: EarStatus::InCase,
                }),
                now(),
            );
            assert_eq!(
                e.prepare_update(release(), Goal::Install),
                Err(Refusal::NotInCase)
            );
            // Shown as the status, for both UIs, and kept to ourselves.
            assert_eq!(
                e.update_status(),
                Some(UpdateStatus::Failed(Failure::Refused(Refusal::NotInCase)))
            );
            e.disconnected(now());
            assert_eq!(
                e.prepare_update(release(), Goal::Install),
                Err(Refusal::NotConnected)
            );
            let mut e = ready();
            let fx = e.prepare_update(release(), Goal::Install).unwrap();
            assert_eq!(told(&fx), [News::Update(UpdateStatus::Downloading)]);
            assert_eq!(
                e.prepare_update(release(), Goal::Install),
                Err(Refusal::Running)
            );
            assert_eq!(
                e.update_status(),
                Some(UpdateStatus::Downloading),
                "a refusal doesn't replace a running update"
            );
        }

        #[test]
        fn an_old_outcome_makes_way_for_the_firmware() {
            let mut e = ready();
            e.state.firmware.reported = Some("90.3431000025000000.6807".into());
            assert_eq!(
                e.prepare_update(release(), Goal::Install),
                Err(Refusal::NotNewer)
            );
            assert_eq!(e.update_status(), None, "nothing to do about it");
            let mut e = ready();
            e.handle(
                Packet::EarDetection(EarDetection {
                    primary: EarStatus::InEar,
                    secondary: EarStatus::InCase,
                }),
                now(),
            );
            assert_eq!(
                e.prepare_update(release(), Goal::Install),
                Err(Refusal::NotInCase)
            );
            assert!(e.update_status().is_some(), "shown until the next session");
            reconnect(&mut e, Duration::from_secs(5));
            assert_eq!(e.update_status(), None);
        }

        #[test]
        fn an_update_runs_until_staged_and_tells_the_peer() {
            let mut e = ready();
            running(&mut e);
            let ftab = package().ftab();
            let request = [&[0, 1][..], &ftab.start.to_be_bytes(), &[0, 4]].concat();
            let fx = from_pods(&mut e, 6, &request, later());
            assert_eq!(kinds(&fx), [0x07]);
            assert_eq!(
                told(&fx),
                [News::Update(UpdateStatus::Transferring { percent: 13 })]
            );
            // No step further: not told again.
            let fx = from_pods(&mut e, 6, &request, later());
            assert_eq!(told(&fx), []);
            let fx = from_pods(&mut e, 9, &[0, 1, 0, 1], later());
            assert_eq!(kinds(&fx), [0x0f]);
            assert_eq!(told(&fx), [News::Update(UpdateStatus::Staged)]);
            assert_eq!(e.update_status(), Some(UpdateStatus::Staged));
            // The lid closed, the pods came back on the new firmware.
            reconnect(&mut e, Duration::from_secs(1800));
            let back = now() + Duration::from_secs(1800);
            e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), back);
            feed(&mut e, CONNECTED_DEVICES);
            settle(&mut e, back);
            assert_eq!(kinds(&e.tick(back + UARP_SETTLE)), [], "PEER is connected");
            assert_eq!(kinds(&feed(&mut e, LOCAL_ALONE)), [0x00, 0x01, 0x03]);
            let fx = running_version(&mut e, [9, 0, 348]);
            let done = UpdateStatus::Done("9.0.348".parse().unwrap());
            assert_eq!(told(&fx), [], "no other host to tell");
            assert_eq!(e.update_status(), Some(done));
        }

        #[test]
        fn an_interrupted_update_resumes_once_settled() {
            let mut e = ready();
            running(&mut e);
            e.disconnected(later());
            assert_eq!(
                e.update_status(),
                Some(UpdateStatus::Interrupted { percent: 0 })
            );
            let back = later() + Duration::from_secs(10);
            let fx = e.connected(mac(PODS), back);
            assert_eq!(kinds(&fx), []);
            e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), back);
            feed(&mut e, CONNECTED_DEVICES);
            assert_eq!(kinds(&settle(&mut e, back)), []);
            // The identical offer, and no version query meanwhile.
            assert_eq!(kinds(&e.tick(back + UARP_SETTLE)), [0x00, 0x01, 0x05]);
            // A primary switch: the update waits for it to settle.
            let switch = back + UARP_SETTLE;
            let fx = e.handle(
                Packet::PrimaryBud(PrimaryBud {
                    bud: Bud::Right,
                    active: false,
                    peer: true,
                }),
                switch,
            );
            assert_eq!(kinds(&fx), []);
            assert_eq!(
                told(&fx),
                [News::Update(UpdateStatus::Interrupted { percent: 0 })]
            );
            let request = [&[0, 1][..], &0u32.to_be_bytes(), &[0, 4]].concat();
            assert_eq!(kinds(&from_pods(&mut e, 6, &request, switch)), [], "held");
            assert_eq!(kinds(&e.tick(switch + UARP_SETTLE)), [0x00, 0x01, 0x05]);
            // Other pods: the update is theirs no more.
            e.disconnected(now());
            e.connected(mac(PEER), now());
            assert_eq!(e.update_status(), None);
        }

        #[test]
        fn the_watchdog_and_cancelling_rescind() {
            let mut e = ready();
            running(&mut e);
            from_pods(&mut e, 0x0d, &[0, 0, 0, 0, 0, 1, 0, 1], later());
            assert!(e.next_wake().is_some_and(|wake| wake <= later() + WATCHDOG));
            let fx = e.tick(later() + WATCHDOG);
            assert_eq!(kinds(&fx), [0x0c]);
            assert_eq!(
                e.update_status(),
                Some(UpdateStatus::Failed(Failure::NotStarted))
            );
            let mut e = ready();
            running(&mut e);
            let fx = e.cancel_update();
            assert_eq!(kinds(&fx), [0x0c]);
            assert_eq!(
                told(&fx),
                [News::Update(UpdateStatus::Failed(Failure::Cancelled))]
            );
            // Cancelled while downloading: the package comes to nothing.
            let mut e = ready();
            e.prepare_update(release(), Goal::Install).unwrap();
            e.cancel_update();
            assert_eq!(e.package(Some(package()), later()), []);
        }

        #[test]
        fn a_package_is_checked_again() {
            let mut e = ready();
            e.prepare_update(release_of("9.0.349"), Goal::Install)
                .unwrap();
            e.package(Some(package()), later());
            assert_eq!(
                e.update_status(),
                Some(UpdateStatus::Failed(Failure::Download)),
                "not the release's"
            );
            let mut e = ready();
            e.prepare_update(release(), Goal::Install).unwrap();
            e.state.firmware.exact = "9.0.348".parse().ok();
            e.package(Some(package()), later());
            assert_eq!(
                e.update_status(),
                Some(UpdateStatus::Failed(Failure::Refused(Refusal::NotNewer)))
            );
            let mut e = ready();
            e.prepare_update(release(), Goal::Install).unwrap();
            let fx = e.package(None, later());
            assert_eq!(
                told(&fx),
                [News::Update(UpdateStatus::Failed(Failure::Download))]
            );
        }

        /// PEER's news, relayed by the pods.
        fn from_peer(news: News) -> Vec<u8> {
            let frame = crate::protocol::news(mac(LOCAL), &news);
            routing_frame(&frame[14..])
        }

        #[test]
        fn news_from_another_host() {
            let mut e = ready();
            let fx = feed(
                &mut e,
                &from_peer(News::Firmware("7.1.21".parse().unwrap())),
            );
            assert!(fx.is_empty());
            assert_eq!(e.state().firmware.exact, "7.1.21".parse().ok());
            feed(&mut e, &from_peer(News::Cycle(Cycle::OFFERED)));
            assert_eq!(e.state().cycle, Some(Cycle::OFFERED));
            let progress = UpdateStatus::Transferring { percent: 40 };
            feed(&mut e, &from_peer(News::Update(progress)));
            let peer = e.state().peer_update.unwrap();
            assert_eq!((peer.host, peer.status), (mac(PEER), progress));
            assert_eq!(
                e.prepare_update(release(), Goal::Install),
                Err(Refusal::PeerRunning)
            );
            // It left.
            e.handle(
                Packet::DeviceConnection(crate::aacp::DeviceConnectionStatus {
                    mac: mac(PEER),
                    connected: false,
                    role: DeviceRole::Host,
                }),
                now(),
            );
            assert!(e.state().peer_update.is_none());
            assert!(e.prepare_update(release(), Goal::Install).is_ok());
        }

        /// A class-0x400 crash-log frame from the pods.
        fn crash_frame(body: &[u8]) -> Vec<u8> {
            let header = [
                &[0x00, 0x04, 0x00, 0x00][..],
                &(body.len() as u16).to_le_bytes(),
            ];
            crate::aacp::frame::data_frame(0x17, &[header.concat(), body.to_vec()].concat())
        }

        #[test]
        fn announced_crash_logs_are_asked_for_once_settled() {
            let asks = |fx: &[Effect]| {
                fx.iter()
                    .filter(|effect| matches!(effect, Effect::Send(frame) if *frame == crash_log::request()))
                    .count()
            };
            let inventory =
                crash_frame(&[&[0x06, 0, 0, 1][..], b"AP\0\0", &[0, 0x80, 0, 0]].concat());
            let mut e = engine();
            e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), now());
            assert_eq!(asks(&feed(&mut e, &inventory)), 0, "not settled");
            feed(&mut e, CONNECTED_DEVICES);
            settle(&mut e, now());
            e.tick(now() + STARTUP_WAIT);
            assert_eq!(e.next_wake(), Some(later()));
            assert_eq!(asks(&e.tick(later())), 1);
            assert_eq!(asks(&feed_at(&mut e, &inventory, later())), 0, "once");
            // Bud 1's two parts, bud 2's one, the end.
            feed_at(&mut e, &crash_frame(&[0x01, 0x80, 0x81, 0xAA]), later());
            feed_at(&mut e, &crash_frame(&[0x01, 0x81, 0x02, 0xCC]), later());
            feed_at(&mut e, &crash_frame(&[0x01, 0x02, 0x81, 0xBB]), later());
            let fx = feed_at(&mut e, &crash_frame(&[0xFF]), later());
            let kept = fx
                .iter()
                .filter_map(|effect| match effect {
                    Effect::CrashLog { bud, data, .. } => Some((*bud, data.clone())),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(kept, [(1, vec![0xAA, 0xBB]), (2, vec![0xCC])]);
            // Announced again in the next session: kept already.
            e.disconnected(later());
            e.connected(mac(PODS), later());
            e.handle(Packet::HandshakeAck(HandshakeStatus::Accepted), later());
            feed_at(&mut e, CONNECTED_DEVICES, later());
            settle(&mut e, later());
            feed_at(&mut e, &inventory, later());
            assert_eq!(asks(&e.tick(later() + UARP_SETTLE)), 0);
            // Not while an update runs.
            let mut e = ready();
            running(&mut e);
            assert_eq!(asks(&feed_at(&mut e, &inventory, later())), 0);
        }
    }
}

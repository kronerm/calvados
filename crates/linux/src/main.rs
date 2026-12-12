//! Calvados Linux daemon: a passive AACP connection; media starting here
//! takes the audio.
//! See AGENTS.md for the model.

mod bluez;
mod case_runtime;
mod cli;
mod dbus;
mod firmware;
mod gatt_identity;
mod hci;
mod mpris;
mod pipewire;
mod presence;
mod rap_session;
mod rose_trace;
mod state;

use std::io::IsTerminal as _;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use protocol::MacAddress;
use protocol::aacp::{Cycle, NoiseControlMode, Packet};
use protocol::connection::AIRPODS_PSM;
use protocol::engine::{Effect, Engine, LocalAudio};
use protocol::firmware::Release;
use protocol::pod_settings::PodSetting;
use protocol::protocol::parse_datagram;
use protocol::settings::{Setting, Settings};
use protocol::superbinary::Package;
use protocol::uarp::case_apply::ApplyOutcome;
use protocol::update::Goal;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, oneshot, watch};
use tracing_subscriber::{EnvFilter, layer::SubscriberExt as _, util::SubscriberInitExt as _};

use crate::bluez::Link;
use crate::dbus::Status;
use crate::pipewire::Profile;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Pause before re-attaching, so a flapping channel can't spin.
const RECONNECT_DELAY: Duration = Duration::from_secs(3);
/// The pods send crash logs in frames of 1002 bytes (2565 with the larger
/// chunk) and give up on a channel too small for them; the kernel's default
/// is 672.
const RECV_MTU: u16 = 4096;
/// Retry while no AirPods are paired (connects are signalled, not polled).
const PAIRING_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Process-wide context, shared with the D-Bus object and the presence
/// monitor; everything they change goes through [`Input`]s to the loop.
struct Daemon {
    adapter: bluer::Adapter,
    rap: Option<Arc<rap_session::Config>>,
    inputs: mpsc::UnboundedSender<Input>,
    /// Published to D-Bus; only changes are signalled.
    status: watch::Sender<Status>,
    /// `None` without a session bus: no automatic pause/resume.
    media: Option<mpris::Media>,
    /// The pods' PipeWire profile: `off` unless we hold the audio.
    audio: pipewire::Audio,
}

/// What the D-Bus object and the presence monitor tell the loop.
#[derive(Debug)]
enum Input {
    Set(Setting, bool),
    /// Takes effect once the pods echo it back.
    Noise(NoiseControlMode),
    /// The press-and-hold cycle.
    Cycle(Cycle),
    /// An Apple device advertising nearby, with its manufacturer data (from
    /// the type byte).
    Nearby(bluer::Address, Vec<u8>),
    /// A firmware catalog check for these models (a product's): its
    /// current release, `None` when it failed.
    Catalog(Vec<String>, Option<Release>),
    /// Update the pods to the catalog's release; refused with a reason.
    StartUpdate(Goal, oneshot::Sender<Result<(), String>>),
    CancelUpdate,
    /// One of the pods' settings, as the byte to send.
    Pod(PodSetting, u8),
    Rename(String),
    /// The release's package for the update, `None` when it couldn't be had.
    Package(u64, Option<Package>),
}

impl Daemon {
    fn publish(&self, status: Status) {
        self.status.send_if_modified(|current| {
            let changed = *current != status;
            *current = status;
            changed
        });
    }
}

fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let check_runtime = args == ["firmware", "check-case-runtime"];
    if check_runtime
        || matches!(
            args.first().map(String::as_str),
            Some("daemon-rap" | "daemon-case-9b47")
        )
    {
        case_runtime::unprivileged()?;
        rap_session::check_runtime()?;
        if check_runtime {
            println!("Case signing runtime verified");
            return Ok(());
        }
    }
    run_command(&args)
}

#[tokio::main]
async fn run_command(args: &[String]) -> anyhow::Result<()> {
    match *args {
        [] => daemon(None).await,
        [ref cmd, ref peer, ref archive] if cmd == "daemon-rap" => {
            let config = rap_session::Config::new(peer.parse()?, std::path::Path::new(archive))?;
            daemon(Some(Arc::new(config))).await
        }
        [ref cmd, ref peer, ref archive, ref buds] if cmd == "daemon-case-9b47" => {
            let config = rap_session::Config::new_case_update(
                peer.parse()?,
                std::path::Path::new(archive),
                std::path::Path::new(buds),
            )?;
            daemon(Some(Arc::new(config))).await
        }
        ref args => cli::run(args).await,
    }
}

fn rap_filter(update_case: bool, raw_trace: bool) -> &'static str {
    if update_case && raw_trace {
        "off,calvados::rap=info,protocol::aacp_raw=trace"
    } else {
        "off,calvados::rap=info"
    }
}

async fn daemon(rap: Option<Arc<rap_session::Config>>) -> anyhow::Result<()> {
    // Raw AACP frames include device-bound identifiers. The case trace is
    // explicit opt-in; its stdout must be captured in a private file.
    let filter = if let Some(config) = rap.as_ref() {
        let raw_trace = std::env::var("CALVADOS_RAP_RAW_TRACE").as_deref() == Ok("1");
        EnvFilter::new(rap_filter(config.updates_case(), raw_trace))
    } else {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            format!(
                "{}=info,protocol=info,firmware_fetch=info",
                env!("CARGO_CRATE_NAME")
            )
            .into()
        })
    };
    tracing_subscriber::registry()
        .with(filter)
        // No colour codes in the journal.
        .with(tracing_subscriber::fmt::layer().with_ansi(std::io::stdout().is_terminal()))
        .init();

    let session = bluer::Session::new().await?;
    let adapter = session.default_adapter().await?;

    let local_mac = adapter
        .address()
        .await
        .map(|address| MacAddress::new(address.0))
        .inspect(|mac| tracing::info!(%mac, "local adapter"))
        .inspect_err(|e| tracing::warn!("local adapter MAC unknown, smart routing disabled: {e}"))
        .ok();

    if !bluez::apple_device_id_configured() {
        tracing::warn!(
            "no Apple DeviceID in /etc/bluetooth/main.conf: the AirPods won't keep \
             multipoint with this host (see README)"
        );
    }

    if rap.is_none() {
        hci::spawn();
    }

    let audio = pipewire::Audio::spawn();
    let media = mpris::Media::spawn(audio.streams())
        .await
        .inspect_err(|e| tracing::warn!("MPRIS unavailable, no automatic pause: {e}"))
        .ok();
    let engine = Engine::new(local_mac, Settings::load(state::load));
    let (inputs, mut received) = mpsc::unbounded_channel();
    let daemon = Arc::new(Daemon {
        adapter,
        rap,
        inputs,
        status: watch::Sender::new(Status::of(&engine, None)),
        media,
        audio,
    });
    // Also the single-instance guard: two daemons would fight over AACP.
    let _dbus = dbus::serve(daemon.clone())
        .await
        .context("claiming dev.kroner.Calvados on the session bus (already running?)")?;
    if daemon.rap.is_none() {
        presence::spawn(daemon.clone());
    }

    tokio::select! {
        () = run(&daemon, engine, &mut received) => {}
        () = shutdown_signal() => tracing::info!("shutdown signal received, exiting"),
    }
    Ok(())
}

async fn shutdown_signal() {
    let Ok(mut term) = signal(SignalKind::terminate()) else {
        return;
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

/// One AACP session.
struct Session {
    rap: Option<rap_session::RapBridge>,
    device: bluer::Device,
    stream: bluer::l2cap::SeqPacket,
    buf: Vec<u8>,
    /// On an existing link the card was left alone: settle it once the pods
    /// say who's playing.
    unsettled: bool,
}

/// The AACP connection: being attached, or up.
enum Aacp<'a> {
    /// Kept across iterations: cancelling it could cut an L2CAP connect.
    Attaching(Pin<Box<dyn Future<Output = anyhow::Result<Session>> + 'a>>),
    Up(Box<Session>),
}

/// What the connection brought.
enum Arrived {
    Attached(MacAddress),
    GattIdentity,
    Packets(Vec<Packet>),
}

impl<'a> Aacp<'a> {
    fn attach(daemon: &'a Daemon, after: Duration) -> Self {
        Self::Attaching(Box::pin(attach(daemon, after)))
    }

    fn session(&self) -> Option<&Session> {
        match self {
            Self::Up(session) => Some(session.as_ref()),
            Self::Attaching(_) => None,
        }
    }

    fn session_mut(&mut self) -> Option<&mut Session> {
        match self {
            Self::Up(session) => Some(session.as_mut()),
            Self::Attaching(_) => None,
        }
    }

    /// The session once attached, then its datagrams' packets; an error
    /// is to be followed by [`Self::down`].
    async fn next(&mut self) -> anyhow::Result<Arrived> {
        match self {
            Self::Attaching(attaching) => {
                let session = attaching.await?;
                let pods = MacAddress::new(session.device.address().0);
                *self = Self::Up(Box::new(session));
                Ok(Arrived::Attached(pods))
            }
            Self::Up(session) => {
                let packets = receive(&session.stream, &mut session.buf);
                if let Some(bridge) = session.rap.as_mut()
                    && let Some(read) = bridge.gatt_read(&session.device, &session.stream)
                {
                    tokio::select! {
                        biased;
                        // Process any pending role change or native identity first.
                        received = packets => received.map(Arrived::Packets),
                        result = read => {
                            bridge.accept_gatt_identity(result);
                            Ok(Arrived::GattIdentity)
                        }
                    }
                } else {
                    packets.await.map(Arrived::Packets)
                }
            }
        }
    }

    /// Attaching failed or the session ended: attach again after a pause.
    fn down(&mut self, daemon: &'a Daemon, engine: &mut Engine, reason: &anyhow::Error) {
        match self {
            Self::Attaching(_) => tracing::info!("attaching failed: {reason:#}"),
            Self::Up(session) => {
                tracing::info!("AACP connection ended: {reason:#}");
                if let Some(bridge) = session.rap.as_mut() {
                    bridge.end();
                }
                engine.disconnected(Instant::now());
                if daemon
                    .rap
                    .as_ref()
                    .is_some_and(|config| config.updates_case())
                {
                    // This hold belongs to the lost link. A new session starts
                    // with a fresh offer and a fresh case signing context.
                    engine.cancel_update();
                }
            }
        }
        *self = Self::attach(daemon, RECONNECT_DELAY);
    }
}

/// The daemon: attach whenever BlueZ reports the pods connected (never
/// paging them), and drive the engine with everything that happens.
async fn run(daemon: &Daemon, mut engine: Engine, inputs: &mut mpsc::UnboundedReceiver<Input>) {
    let mut observer = rose_trace::Observer::default();
    let mut aacp = Aacp::attach(daemon, Duration::ZERO);
    let mut playback = daemon.media.as_ref().map(mpris::Media::playback);
    let mut catalog = firmware::Catalog::new();
    // Keep an absolute tick across select iterations so incoming packets
    // cannot postpone a ready signing reply or an expired transfer.
    let mut signer_poll = tokio::time::interval(Duration::from_millis(250));
    signer_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let model = engine.state().firmware.model.as_deref();
        if daemon.rap.is_none()
            && let Some(model) = model
        {
            catalog.check(model, &daemon.inputs, Instant::now());
        }
        daemon.publish(Status::of(
            &engine,
            model.and_then(|model| catalog.latest(model)),
        ));
        let wake = engine.next_wake().map(tokio::time::Instant::from_std);
        let signing = aacp
            .session()
            .and_then(|s| s.rap.as_ref())
            .is_some_and(rap_session::RapBridge::active);
        let effects = tokio::select! {
            arrived = aacp.next() => match arrived {
                Ok(Arrived::Attached(pods)) => {
                    observer = rose_trace::Observer::default();
                    tracing::debug!(target: "calvados::rose", "session started");
                    let effects = engine.connected(pods, Instant::now());
                    if aacp.session().is_some_and(|s| s.rap.is_some()) {
                        // Ask for both the running version and the model on
                        // the selected downstream connection.
                        engine.set_case_model_query(true);
                        tracing::info!(target:"calvados::rap", "selected paired primary connected");
                    }
                    effects
                },
                Ok(Arrived::GattIdentity) => aacp.session_mut().and_then(|s| s.rap.as_mut())
                    .map(|bridge| bridge.maybe_start_hold(&mut engine, Instant::now())).unwrap_or_default(),
                Ok(Arrived::Packets(packets)) => handle_packets(
                    &mut engine, aacp.session_mut().and_then(|s| s.rap.as_mut()),
                    &mut observer, packets, Instant::now(),
                ),
                Err(e) => {
                    aacp.down(daemon, &mut engine, &e);
                    Vec::new()
                }
            },
            _ = signer_poll.tick(), if signing => {
                if let Some(bridge) = aacp.session_mut().and_then(|s| s.rap.as_mut()) {
                    // The earbud hold can expire on an engine tick between packets.
                    bridge.note_hold_status(engine.case_relay_hold_ready());
                    let (result, frames) = bridge.poll(|| engine.next_case_message_id(Instant::now()));
                    if let Some(result) = result { match result {
                        rap_session::Outcome::TssResponse => tracing::info!(
                            target:"calvados::rap",
                            "Apple TSS returned a Rap,Ticket field; accessory acceptance remains unverified"
                        ),
                        rap_session::Outcome::TicketOffered => tracing::info!(
                            target:"calvados::rap",
                            "Rap reply offered to A3122; waiting for case acknowledgement and data requests"
                        ),
                        rap_session::Outcome::Refused => tracing::info!(
                            target:"calvados::rap",
                            "A3122 session ended before a Rap ticket was staged"
                        ),
                    }}
                    let mut effects: Vec<_> = frames.into_iter().map(Effect::Send).collect();
                    if matches!(result, Some(rap_session::Outcome::Refused)) {
                        effects.extend(engine.cancel_update());
                    }
                    effects
                } else {
                    Vec::new()
                }
            },
            () = sleep_until(wake) => engine.tick(Instant::now()),
            Some(input) = inputs.recv() => match input {
                Input::Set(setting, enabled) => {
                    engine.set(setting, enabled);
                    state::save(setting, enabled);
                    Vec::new()
                }
                Input::Noise(mode) => engine.set_noise_mode(mode),
                Input::Cycle(cycle) => engine.set_cycle(cycle),
                Input::Nearby(address, advertisement) => engine.nearby(
                    address.0,
                    &advertisement,
                    presence::stored_keys(),
                    Instant::now(),
                ),
                Input::Catalog(models, release) => {
                    let known = release.clone().map(|release| engine.release_known(release));
                    catalog.found(models, release);
                    known.unwrap_or_default()
                }
                Input::StartUpdate(goal, reply) => {
                    if daemon.rap.is_some() {
                        let _ = reply.send(Err("the selected A3122 session owns this Bluetooth link".into()));
                        continue;
                    }
                    let release = engine
                        .state()
                        .firmware
                        .model
                        .as_deref()
                        .and_then(|model| catalog.latest(model))
                        .cloned();
                    let (answer, effects) = match engine.prepare_update(release, goal) {
                        Ok(request) => {
                            catalog.fetch_package(request.download_id, request.release, &daemon.inputs);
                            (Ok(()), request.effects)
                        }
                        Err(refusal) => {
                            tracing::info!(%refusal, "firmware update refused");
                            (Err(refusal.to_string()), Vec::new())
                        }
                    };
                    // The caller may have given up waiting.
                    let _ = reply.send(answer);
                    effects
                }
                Input::CancelUpdate => cancel_update(
                    &mut engine, daemon.rap.as_deref(), aacp.session_mut().and_then(|s| s.rap.as_mut()),
                    Instant::now(),
                ),
                Input::Pod(setting, raw) => engine.set_pod(setting, raw),
                Input::Rename(name) => engine.rename(&name),
                Input::Package(download_id, package) => engine.package(download_id, package, Instant::now()),
            },
            Some(playing) = playback_change(&mut playback) => {
                let audio = match playing {
                    true => LocalAudio::Media,
                    false => LocalAudio::Silent,
                };
                engine.local_audio(audio, Instant::now())
            }
        };
        for effect in effects {
            if let Err(e) = perform(
                daemon,
                aacp.session_mut(),
                effect,
                &mut observer,
                &mut engine,
            )
            .await
            {
                aacp.down(daemon, &mut engine, &e);
                break;
            }
        }
        // A send-side failure (for example a signer that could not start)
        // can retire the case bridge after the packet branch has returned.
        if let Some(outcome) = aacp
            .session_mut()
            .and_then(|session| session.rap.as_mut())
            .and_then(rap_session::RapBridge::take_terminal)
        {
            log_case_completion(outcome);
            for effect in engine.cancel_update() {
                if let Err(e) = perform(
                    daemon,
                    aacp.session_mut(),
                    effect,
                    &mut observer,
                    &mut engine,
                )
                .await
                {
                    aacp.down(daemon, &mut engine, &e);
                    break;
                }
            }
        }
        if let Some(session) = aacp.session_mut().filter(|session| session.unsettled)
            && engine.state().audio_source.is_some()
        {
            session.unsettled = false;
            if !engine.ownership().is_held() {
                tracing::info!("another device has the audio: card off");
                daemon.audio.set(session.device.address(), Profile::Off);
            }
        }
    }
}

/// Handle one complete read before sending any reply to the selected primary.
fn handle_packets(
    engine: &mut Engine,
    mut bridge: Option<&mut rap_session::RapBridge>,
    observer: &mut rose_trace::Observer,
    packets: Vec<Packet>,
    now: Instant,
) -> Vec<Effect> {
    let mut effects = Vec::new();
    for packet in packets {
        tracing::debug!(?packet, "rx");
        observer.received(&packet);
        if let Some(bridge) = bridge.as_deref_mut() {
            if bridge.rejects_gatt_hold(&packet) {
                bridge.discard_stale(&mut effects);
                effects.extend(cancel_update(engine, None, Some(bridge), now));
            }
            let frames = bridge.receive(&packet, || engine.next_case_message_id(now));
            bridge.discard_stale(&mut effects);
            effects.extend(frames.into_iter().map(Effect::Send));
        }
        effects.extend(engine.handle(packet, now));
        if let Some(bridge) = bridge.as_deref_mut() {
            effects.extend(bridge.maybe_start_hold(engine, now));
            bridge.note_hold_status(engine.case_relay_hold_ready());
            bridge.discard_stale(&mut effects);
            if let Some(outcome) = bridge.take_terminal() {
                log_case_completion(outcome);
                // Release the separate bud hold only after the
                // terminal frame has entered the send queue.
                effects.extend(engine.cancel_update());
            }
        }
    }
    effects
}

fn log_case_completion(outcome: rap_session::Completion) {
    match outcome {
        rap_session::Completion::Apply(reply) if reply.outcome() == ApplyOutcome::Applied => {
            tracing::info!(
                target: "calvados::rap", status = reply.status, flags = reply.flags,
                "A3122 reports staged assets applied; verify the active version after restart"
            )
        }
        rap_session::Completion::Apply(reply) if reply.outcome() == ApplyOutcome::NeedsRestart => {
            tracing::info!(
                target: "calvados::rap", status = reply.status, flags = reply.flags,
                "A3122 needs a restart to apply staged assets; verify the active version afterward"
            )
        }
        rap_session::Completion::Apply(reply) => tracing::warn!(
            target: "calvados::rap", status = reply.status, flags = reply.flags,
            "A3122 did not confirm staged assets applied; inspect status and flags"
        ),
        rap_session::Completion::ApplyUnconfirmed => tracing::warn!(
            target: "calvados::rap", "A3122 Apply outcome unknown; verify running version before retry"
        ),
        rap_session::Completion::TicketRejected(flags) => tracing::warn!(
            target: "calvados::rap", flags = format_args!("{flags:#06x}"),
            processing = ?protocol::uarp::Processing::of(flags),
            "A3122 rejected the Rap ticket"
        ),
        rap_session::Completion::WrongCaseModel => tracing::warn!(
            target: "calvados::rap", "case model does not match A3122, releasing the earbud hold"
        ),
        rap_session::Completion::NoUpgrade(running) => tracing::info!(
            target: "calvados::rap", %running,
            "A3122 running version is already 9B47 or newer; no firmware offered"
        ),
        rap_session::Completion::Transfer(protocol::uarp::case_transfer::Phase::Rejected(
            flags,
        )) => {
            tracing::warn!(
                target: "calvados::rap", flags = format_args!("{flags:#06x}"),
                processing = ?protocol::uarp::Processing::of(flags),
                "A3122 rejected the firmware asset"
            )
        }
        rap_session::Completion::Transfer(phase) => tracing::info!(
            target: "calvados::rap", ?phase, "A3122 transfer ended without confirmed Apply response"
        ),
    }
}

fn cancel_update(
    engine: &mut Engine,
    config: Option<&rap_session::Config>,
    bridge: Option<&mut rap_session::RapBridge>,
    now: Instant,
) -> Vec<Effect> {
    if let Some(config) = config {
        config.cancel_update();
    }
    let mut effects = Vec::new();
    if let Some(bridge) = bridge {
        effects.extend(
            bridge
                .abort(|| engine.next_case_message_id(now))
                .into_iter()
                .map(Effect::Send),
        );
        if let Some(outcome) = bridge.take_terminal() {
            log_case_completion(outcome);
        }
    }
    effects.extend(engine.cancel_update());
    effects
}

/// Never, without a deadline.
async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// The next datagram's packets.
async fn receive(stream: &bluer::l2cap::SeqPacket, buf: &mut [u8]) -> anyhow::Result<Vec<Packet>> {
    match stream.recv(buf).await? {
        0 => anyhow::bail!("AirPods closed the connection"),
        len => Ok(parse_datagram(&buf[..len])),
    }
}

/// Perform one engine [`Effect`]; an error ends the session.
async fn perform(
    daemon: &Daemon,
    session: Option<&mut Session>,
    effect: Effect,
    observer: &mut rose_trace::Observer,
    engine: &mut Engine,
) -> anyhow::Result<()> {
    let pods = session.as_deref().map(|session| session.device.address());
    match effect {
        Effect::Send(bytes) => {
            if let Some(session) = session {
                let sent = session.stream.send(&bytes).await?;
                // Only complete packets can advance the relay's send state.
                anyhow::ensure!(sent == bytes.len(), "incomplete AACP packet write");
                if daemon
                    .rap
                    .as_ref()
                    .is_some_and(|config| config.updates_case())
                {
                    protocol::protocol::trace_tx(&bytes);
                }
                observer.sent(&bytes);
                if let Some(bridge) = &mut session.rap {
                    if let Some(message) = rose_trace::sent_uarp(&bytes) {
                        engine.case_message_sent(message);
                    }
                    bridge.sent(&bytes);
                }
            }
        }
        Effect::RouteAudio => {
            if let Some(session) = session {
                bluez::activate_a2dp(&session.device);
                daemon.audio.set(session.device.address(), Profile::A2dp);
            }
        }
        // Like macOS: pause rather than fall back to the speakers. The
        // pause first: it goes by the streams running now, and the profile
        // change relinks them.
        Effect::ReleaseAudio => {
            daemon.media.iter().for_each(mpris::Media::pause);
            pods.into_iter()
                .for_each(|pods| daemon.audio.set(pods, Profile::Off));
        }
        Effect::Reconnect => anyhow::bail!("the pods never answered the handshake"),
        Effect::ConnectPods(_) if daemon.rap.is_some() => {}
        Effect::ConnectPods(pods) => match daemon.adapter.device(bluer::Address(pods.to_array())) {
            Ok(device) => bluez::connect(device),
            Err(e) => tracing::warn!(%pods, "connecting the pods: {e}"),
        },
        Effect::RestartStream => pods
            .into_iter()
            .for_each(|pods| daemon.audio.restart_stream(pods)),
        // BlueZ always knows our MAC.
        Effect::LearnedLocalMac(_) => {}
        Effect::LearnedKey { pods, kind, key } => presence::save_key(pods, kind, key),
        Effect::Pause => daemon.media.iter().for_each(mpris::Media::pause),
        Effect::Resume => daemon.media.iter().for_each(mpris::Media::resume),
        Effect::CrashLog { pods, bud, data } => state::save_crash_log(pods, bud, &data),
        Effect::Duck | Effect::Unduck => pods
            .into_iter()
            .for_each(|pods| daemon.audio.duck(pods, matches!(effect, Effect::Duck))),
    }
    Ok(())
}

/// Wait `after`, then for the pods to be connected, and open AACP over that
/// link.
async fn attach(daemon: &Daemon, after: Duration) -> anyhow::Result<Session> {
    tokio::time::sleep(after).await;
    let (device, link) = if let Some(config) = &daemon.rap {
        let device = daemon.adapter.device(config.peer)?;
        anyhow::ensure!(
            config.selects(device.address(), device.is_paired().await?),
            "selected peer is not paired"
        );
        let link = bluez::wait_connected(&device).await?;
        (device, link)
    } else {
        connected_airpods(&daemon.adapter).await
    };
    // Don't stream until we take the audio: connecting alone mustn't pull
    // it away from the phone. Needs no AACP. An existing link may be ours
    // and playing: the session decides once it knows the source.
    if matches!(link, Link::Fresh) {
        daemon.audio.set(device.address(), Profile::Off);
    }
    // Opening L2CAP to a disconnected device would page it.
    anyhow::ensure!(device.is_connected().await?, "AirPods not connected");
    let address =
        bluer::l2cap::SocketAddr::new(device.address(), bluer::AddressType::BrEdr, AIRPODS_PSM);
    let socket = bluer::l2cap::Socket::new_seq_packet()?;
    socket.set_recv_mtu(RECV_MTU)?;
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, socket.connect(address)).await??;
    bluez::wait_l2cap_established(&stream).await?;
    tracing::debug!(
        recv = stream.recv_mtu()?,
        send = stream.send_mtu()?,
        "AACP MTU"
    );
    let rap = if let Some(config) = &daemon.rap {
        anyhow::ensure!(
            config.selects(device.address(), device.is_paired().await?),
            "peer pairing changed"
        );
        Some(rap_session::RapBridge::new(Arc::clone(config)))
    } else {
        None
    };
    Ok(Session {
        rap,
        buf: vec![0u8; stream.recv_mtu()?],
        device,
        stream,
        unsettled: matches!(link, Link::Existing),
    })
}

/// Wait for paired AirPods that BlueZ reports connected. Looked up each time,
/// so pods paired later are picked up. BlueZ state only: no radio traffic.
async fn connected_airpods(adapter: &bluer::Adapter) -> (bluer::Device, Link) {
    loop {
        let found = match bluez::find_airpods(adapter).await {
            Ok(airpods) => bluez::wait_connected(&airpods)
                .await
                .map(|link| (airpods, link)),
            Err(e) => Err(e),
        };
        match found {
            Ok((airpods, link)) => {
                tracing::info!(address = %airpods.address(), ?link, "AirPods connected");
                return (airpods, link);
            }
            Err(e) => tracing::debug!("{e:#}"),
        }
        tokio::time::sleep(PAIRING_POLL_INTERVAL).await;
    }
}

/// The next local player status change; never, without MPRIS.
async fn playback_change(playback: &mut Option<watch::Receiver<bool>>) -> Option<bool> {
    match playback {
        Some(rx) => {
            rx.changed().await.ok()?;
            Some(*rx.borrow_and_update())
        }
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod raw_trace_tests {
    use super::rap_filter;

    #[test]
    fn raw_aacp_trace_requires_case_mode_and_explicit_opt_in() {
        assert_eq!(
            rap_filter(true, true),
            "off,calvados::rap=info,protocol::aacp_raw=trace"
        );
        assert_eq!(rap_filter(true, false), "off,calvados::rap=info");
        assert_eq!(rap_filter(false, true), "off,calvados::rap=info");
    }
}

//! The pods' audio card profile, set natively through PipeWire. `off` keeps
//! the Bluetooth link but doesn't stream, so the laptop can't take the audio
//! from the phone just by connecting. Also restarts the pods' output node
//! when it doesn't stream after a take (see [`Audio::restart_stream`]), and
//! reports which processes play audio (see [`Streams`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use bluer::Address;
use pipewire as pw;
use pw::device::{Device, DeviceChangeMask, DeviceListener};
use pw::node::{Node, NodeListener, NodeState};
use pw::spa::node::command::{NodeCommand, NodeCommandId};
use pw::spa::param::ParamType;
use pw::spa::pod::serialize::PodSerializer;
use pw::spa::pod::{Object, Pod, Property, Value, deserialize::PodDeserializer};
use pw::spa::sys::{
    SPA_PARAM_AVAILABILITY_no, SPA_PARAM_PROFILE_available, SPA_PARAM_PROFILE_index,
    SPA_PARAM_PROFILE_name, SPA_PARAM_PROFILE_save,
};
use pw::spa::utils::{Id, SpaTypes};
use pw::types::ObjectType;
use tokio::sync::watch;

/// Hold the profile against changes from when it can first be selected.
/// The card can appear long after the request, then WirePlumber restores a
/// remembered profile. Later changes (e.g. by hand) are left alone, but the
/// requested profile is selected again whenever it becomes available again:
/// when the pods drop A2DP (a stream start they never answered, aborted by
/// BlueZ) the card falls back to `off`, and nothing else restores it.
const ENFORCE_WINDOW: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy)]
pub enum Profile {
    Off,
    A2dp,
}

impl Profile {
    fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::A2dp => "a2dp-sink",
        }
    }

    /// Have WirePlumber remember `off` only, so the card starts `off` on
    /// later connects, before we're even asked.
    fn save(self) -> bool {
        matches!(self, Self::Off)
    }
}

struct Request {
    card: String,
    profile: Profile,
}

/// What the PipeWire thread is asked to do.
enum Message {
    Profile(Request),
    ClearProfile,
    /// Suspend the output node whose name starts with this.
    RestartStream(String),
    /// Lower (`true`) or restore that node's volume.
    Duck(String, bool),
}

/// The processes with a running audio output stream
/// (`Stream/Output/Audio`), by PID; `None` while PipeWire isn't connected.
/// A player that only mirrors another device's playback (Metrolist's Device
/// Connect, Spotify Connect) says `Playing` over MPRIS but has none.
pub type Streams = watch::Receiver<Option<Vec<u32>>>;

/// Sends requests to the PipeWire thread.
pub struct Audio {
    requests: pw::channel::Sender<Message>,
    streams: Streams,
}

impl Audio {
    pub fn spawn() -> Self {
        let (requests, rx) = pw::channel::channel();
        let (playing, streams) = watch::channel(None);
        let spawned = std::thread::Builder::new()
            .name("pipewire".into())
            .spawn(|| {
                if let Err(e) = run(rx, playing) {
                    tracing::warn!("PipeWire unavailable, audio profile left alone: {e}");
                }
            });
        if let Err(e) = spawned {
            tracing::warn!("PipeWire thread: {e}");
        }
        Self { requests, streams }
    }

    pub fn streams(&self) -> Streams {
        self.streams.clone()
    }

    pub fn set(&self, pods: Address, profile: Profile) {
        let card = format!("bluez_card.{}", pods.to_string().replace(':', "_"));
        let _ = self
            .requests
            .send(Message::Profile(Request { card, profile }));
    }

    /// Forget the session's request without changing the card.
    pub fn clear_profile(&self) {
        let _ = self.requests.send(Message::ClearProfile);
    }

    /// Suspend the pods' output node; with streams linked it starts again
    /// at once, acquiring the A2DP transport anew. After a take, a start sent
    /// while the pods were still switching is lost: the sink runs, BlueZ's
    /// transport stays `idle`, and players block. Right at the take, the
    /// suspend rebooted the pods (once).
    pub fn restart_stream(&self, pods: Address) {
        let node = format!("bluez_output.{}", pods.to_string().replace(':', "_"));
        let _ = self.requests.send(Message::RestartStream(node));
    }

    /// Lower the pods' output volume to [`DUCKED`] of itself, or restore
    /// it: Conversation Awareness. The node's volume is the pods' absolute
    /// volume over AVRCP.
    pub fn duck(&self, pods: Address, down: bool) {
        let node = format!("bluez_output.{}", pods.to_string().replace(':', "_"));
        let _ = self.requests.send(Message::Duck(node, down));
    }
}

/// How far a duck lowers the volume (LibrePods: ~40 %).
const DUCKED: f64 = 0.4;

/// `wpctl`'s volume of a node: `Volume: 0.40`, maybe ` [MUTED]`.
fn volume(id: u32) -> Option<f64> {
    let output = std::process::Command::new("wpctl")
        .args(["get-volume", &id.to_string()])
        .output()
        .ok()?;
    String::from_utf8(output.stdout)
        .ok()?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

fn set_volume(id: u32, volume: f64) {
    let set = std::process::Command::new("wpctl")
        .args(["set-volume", &id.to_string(), &format!("{volume:.3}")])
        .status();
    if let Err(e) = set {
        tracing::warn!("wpctl set-volume: {e}");
    }
}

/// A bound `bluez_card.*` device and what we know of its profiles.
struct Card {
    name: String,
    device: Rc<Device>,
    _listener: DeviceListener,
    /// Profile name → index and availability, from `EnumProfile`.
    profiles: HashMap<String, Listed>,
    active: Option<String>,
    /// Set but not yet reported active: don't send it again.
    pending: Option<&'static str>,
}

/// A profile as `EnumProfile` lists it.
#[derive(Debug, Clone, Copy)]
struct Listed {
    index: i32,
    available: bool,
}

/// Why [`State::enforce`] runs.
#[derive(Debug, Clone, Copy)]
enum Check {
    /// A request, or a change within the enforcement window.
    Change,
    /// The requested profile became available again.
    Revived,
}

/// A bound `Stream/Output/Audio` node.
struct Stream {
    _node: Node,
    _listener: NodeListener,
    /// The node's `application.process.id` (PulseAudio clients' streams
    /// have it; their client's `pipewire.sec.pid` is pipewire-pulse's), else
    /// its client's `pipewire.sec.pid` (native clients: mpv's node has none).
    pid: Option<u32>,
    running: bool,
}

struct State {
    /// Requested profile and its deadline, set once the card is ready.
    desired: Option<(Request, Option<Instant>)>,
    /// By PipeWire global id.
    cards: HashMap<u32, Card>,
    /// `bluez_output.*` nodes by global id, with their names.
    outputs: HashMap<u32, (String, Node)>,
    /// A ducked node's volume before.
    ducked: Option<(u32, f64)>,
    /// Applications' output streams by global id.
    streams: HashMap<u32, Stream>,
    /// Clients' `pipewire.sec.pid` by global id.
    clients: HashMap<u32, u32>,
    playing: watch::Sender<Option<Vec<u32>>>,
}

impl State {
    /// Tell which processes play now, when that changed.
    fn publish_streams(&self) {
        let mut pids: Vec<u32> = self
            .streams
            .values()
            .filter(|stream| stream.running)
            .filter_map(|stream| stream.pid)
            .collect();
        pids.sort_unstable();
        pids.dedup();
        self.playing.send_if_modified(|playing| {
            let changed = playing.as_ref() != Some(&pids);
            if changed {
                tracing::debug!(?pids, "processes playing audio");
                *playing = Some(pids);
            }
            changed
        });
    }

    /// Correct the requested card's profile if it differs: while enforcing,
    /// or when it just became available again.
    fn enforce(&mut self, check: Check) {
        let Some((request, until)) = &mut self.desired else {
            return;
        };
        let wanted = request.profile.name();
        if matches!(check, Check::Change) && until.is_some_and(|end| Instant::now() >= end) {
            return;
        }
        let Some(card) = self
            .cards
            .values_mut()
            .find(|card| card.name == request.card)
        else {
            return tracing::debug!(card = request.card, wanted, "card not there yet");
        };
        let (Some(active), Some(&Listed { index, available })) =
            (&card.active, card.profiles.get(wanted))
        else {
            return tracing::debug!(
                wanted,
                active = ?card.active,
                profiles = card.profiles.len(),
                "card profiles not known yet"
            );
        };
        if !available {
            return tracing::debug!(profile = wanted, "profile unavailable for now");
        }
        until.get_or_insert_with(|| Instant::now() + ENFORCE_WINDOW);
        if active == wanted || card.pending == Some(wanted) {
            return;
        }
        tracing::info!(profile = wanted, was = %active, ?check, "setting audio profile");
        card.pending = Some(wanted);
        match profile_pod(index, request.profile.save()) {
            Ok(bytes) => match Pod::from_bytes(&bytes) {
                Some(pod) => card.device.set_param(ParamType::Profile, 0, pod),
                None => tracing::warn!("invalid profile pod"),
            },
            Err(e) => tracing::warn!("building profile pod: {e:?}"),
        }
    }
}

fn run(
    requests: pw::channel::Receiver<Message>,
    playing: watch::Sender<Option<Vec<u32>>>,
) -> Result<(), pw::Error> {
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let state = Rc::new(RefCell::new(State {
        desired: None,
        cards: HashMap::new(),
        outputs: HashMap::new(),
        ducked: None,
        streams: HashMap::new(),
        clients: HashMap::new(),
        playing,
    }));
    state.borrow().publish_streams();

    let _requests = requests.attach(main_loop.loop_(), {
        let state = state.clone();
        move |message| {
            let mut state = state.borrow_mut();
            match message {
                Message::Profile(request) => {
                    state.desired = Some((request, None));
                    state.enforce(Check::Change);
                }
                Message::ClearProfile => state.desired = None,
                Message::RestartStream(prefix) => {
                    match state
                        .outputs
                        .values()
                        .find(|(name, _)| name.starts_with(&prefix))
                    {
                        Some((name, node)) => {
                            tracing::info!(node = name, "restarting the A2DP stream");
                            node.send_command(&NodeCommand::new(NodeCommandId::SUSPEND));
                        }
                        None => tracing::debug!(prefix, "no output node to restart"),
                    }
                }
                Message::Duck(prefix, down) => {
                    let id = state
                        .outputs
                        .iter()
                        .find(|(_, (name, _))| name.starts_with(&prefix))
                        .map(|(&id, _)| id);
                    match (down, id, state.ducked) {
                        (true, Some(id), None) => {
                            if let Some(before) = volume(id) {
                                tracing::info!(before, "ducking the pods' volume");
                                set_volume(id, before * DUCKED);
                                state.ducked = Some((id, before));
                            }
                        }
                        (false, _, Some((id, before))) => {
                            tracing::info!(before, "restoring the pods' volume");
                            set_volume(id, before);
                            state.ducked = None;
                        }
                        _ => {}
                    }
                }
            }
        }
    });

    let _registry_listener = registry
        .add_listener_local()
        .global({
            let state = Rc::downgrade(&state);
            let registry = registry.downgrade();
            move |global| {
                let prop = |key| global.props.and_then(|props| props.get(key));
                if let (ObjectType::Client, Some(state)) = (&global.type_, state.upgrade()) {
                    if let Some(pid) = prop("pipewire.sec.pid").and_then(|pid| pid.parse().ok()) {
                        state.borrow_mut().clients.insert(global.id, pid);
                    }
                    return;
                }
                if let (ObjectType::Node, Some(state), Some(registry)) =
                    (&global.type_, state.upgrade(), registry.upgrade())
                {
                    if prop("media.class") == Some("Stream/Output/Audio") {
                        let client = prop("client.id").and_then(|id| id.parse::<u32>().ok());
                        let pid = client.and_then(|id| state.borrow().clients.get(&id).copied());
                        match registry.bind::<Node, _>(global) {
                            Ok(node) => watch_stream(&state, global.id, node, pid),
                            Err(e) => tracing::warn!("binding a stream: {e}"),
                        }
                        return;
                    }
                    let name = global.props.and_then(|props| props.get("node.name"));
                    let Some(name) = name.filter(|name| name.starts_with("bluez_output.")) else {
                        return;
                    };
                    match registry.bind::<Node, _>(global) {
                        Ok(node) => {
                            tracing::debug!(name, id = global.id, "output node");
                            let mut state = state.borrow_mut();
                            state.outputs.insert(global.id, (name.to_owned(), node));
                        }
                        Err(e) => tracing::warn!("binding {name}: {e}"),
                    }
                    return;
                }
                let name = global.props.and_then(|props| props.get("device.name"));
                let (ObjectType::Device, Some(name), Some(state), Some(registry)) =
                    (&global.type_, name, state.upgrade(), registry.upgrade())
                else {
                    return;
                };
                if !name.starts_with("bluez_card.") {
                    return;
                }
                tracing::debug!(name, id = global.id, "audio card");
                let device: Rc<Device> = match registry.bind(global) {
                    Ok(device) => Rc::new(device),
                    Err(e) => return tracing::warn!("binding {name}: {e}"),
                };
                let listener = device
                    .add_listener_local()
                    // Subscribing reports the profiles once: re-read the list
                    // and the active one whenever the card's params change.
                    .info({
                        let device = Rc::downgrade(&device);
                        move |info| {
                            let changed = info.change_mask().contains(DeviceChangeMask::PARAMS);
                            if let (true, Some(device)) = (changed, device.upgrade()) {
                                [ParamType::EnumProfile, ParamType::Profile]
                                    .into_iter()
                                    .for_each(|id| device.enum_params(0, Some(id), 0, u32::MAX));
                            }
                        }
                    })
                    .param({
                        let state = Rc::downgrade(&state);
                        let id = global.id;
                        move |_seq, kind, _index, _next, pod| {
                            if let (Some(state), Some(pod)) = (state.upgrade(), pod) {
                                on_profile_param(&state, id, kind, pod);
                            }
                        }
                    })
                    .register();
                device.subscribe_params(&[ParamType::EnumProfile, ParamType::Profile]);
                let card = Card {
                    name: name.to_owned(),
                    device,
                    _listener: listener,
                    profiles: HashMap::new(),
                    active: None,
                    pending: None,
                };
                state.borrow_mut().cards.insert(global.id, card);
            }
        })
        .global_remove({
            let state = Rc::downgrade(&state);
            move |id| {
                if let Some(state) = state.upgrade() {
                    let mut state = state.borrow_mut();
                    state.cards.remove(&id);
                    state.outputs.remove(&id);
                    // PipeWire can reuse this id for an unrelated output.
                    if state.ducked.is_some_and(|(node, _)| node == id) {
                        state.ducked = None;
                    }
                    state.clients.remove(&id);
                    if state.streams.remove(&id).is_some() {
                        state.publish_streams();
                    }
                }
            }
        })
        .register();

    main_loop.run();
    Ok(())
}

/// Follow an output stream's process (its client's, until the node names
/// one) and whether it runs.
fn watch_stream(state: &Rc<RefCell<State>>, id: u32, node: Node, client: Option<u32>) {
    let listener = node
        .add_listener_local()
        .info({
            let state = Rc::downgrade(state);
            move |info| {
                let Some(state) = state.upgrade() else {
                    return;
                };
                let mut state = state.borrow_mut();
                let Some(stream) = state.streams.get_mut(&id) else {
                    return;
                };
                stream.running = matches!(info.state(), NodeState::Running);
                let pid = info
                    .props()
                    .and_then(|props| props.get("application.process.id"))
                    .and_then(|pid| pid.parse().ok());
                stream.pid = pid.or(stream.pid);
                state.publish_streams();
            }
        })
        .register();
    let stream = Stream {
        _node: node,
        _listener: listener,
        pid: client,
        running: false,
    };
    state.borrow_mut().streams.insert(id, stream);
}

/// Record an `EnumProfile` entry or the active `Profile`, then re-check.
fn on_profile_param(state: &RefCell<State>, card: u32, kind: ParamType, pod: &Pod) {
    let Some((name, listed)) = parse_profile(pod) else {
        return tracing::debug!(?kind, "unparsed profile param");
    };
    let mut state = state.borrow_mut();
    let State { cards, desired, .. } = &mut *state;
    let Some(card) = cards.get_mut(&card) else {
        return;
    };
    let check = match kind {
        ParamType::EnumProfile => {
            let was = card.profiles.insert(name.clone(), listed);
            let revived = listed.available
                && was.is_some_and(|was| !was.available)
                && desired.as_ref().is_some_and(|(request, _)| {
                    request.card == card.name && request.profile.name() == name
                });
            if revived {
                tracing::debug!(card = card.name, profile = name, "profile available again");
            }
            match revived {
                true => Check::Revived,
                false => Check::Change,
            }
        }
        ParamType::Profile => {
            tracing::debug!(card = card.name, profile = name, "active profile");
            card.pending = None;
            card.active = Some(name);
            Check::Change
        }
        _ => return,
    };
    state.enforce(check);
}

/// Name, index and availability (unknown counts as available) of a profile
/// object pod.
fn parse_profile(pod: &Pod) -> Option<(String, Listed)> {
    let (_, Value::Object(object)) = PodDeserializer::deserialize_any_from(pod.as_bytes()).ok()?
    else {
        return None;
    };
    let index = object.properties.iter().find_map(|p| match &p.value {
        Value::Int(index) if p.key == SPA_PARAM_PROFILE_index => Some(*index),
        _ => None,
    })?;
    let name = object.properties.iter().find_map(|p| match &p.value {
        Value::String(name) if p.key == SPA_PARAM_PROFILE_name => Some(name.clone()),
        _ => None,
    })?;
    let available = !object.properties.iter().any(|p| {
        p.key == SPA_PARAM_PROFILE_available
            && matches!(p.value, Value::Id(Id(id)) if id == SPA_PARAM_AVAILABILITY_no)
    });
    Some((name, Listed { index, available }))
}

/// The `Profile` param selecting `index`, as `wpctl set-profile` sends it.
fn profile_pod(index: i32, save: bool) -> Result<Vec<u8>, pw::spa::pod::serialize::GenError> {
    let object = Object {
        type_: SpaTypes::ObjectParamProfile.as_raw(),
        id: ParamType::Profile.as_raw(),
        properties: vec![
            Property::new(SPA_PARAM_PROFILE_index, Value::Int(index)),
            Property::new(SPA_PARAM_PROFILE_save, Value::Bool(save)),
        ],
    };
    let (cursor, _) =
        PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object))?;
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_pod_round_trips() {
        let bytes = profile_pod(3, true).unwrap();
        let Ok((_, Value::Object(mut object))) = PodDeserializer::deserialize_any_from(&bytes)
        else {
            panic!("not an object pod");
        };
        object.properties.push(Property::new(
            SPA_PARAM_PROFILE_name,
            Value::String("off".into()),
        ));
        let bytes =
            PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &Value::Object(object))
                .unwrap()
                .0
                .into_inner();
        let pod = Pod::from_bytes(&bytes).unwrap();
        let (name, listed) = parse_profile(pod).unwrap();
        assert_eq!(
            (name.as_str(), listed.index, listed.available),
            ("off", 3, true)
        );
    }
}

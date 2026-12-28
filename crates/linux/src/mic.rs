//! The pods' microphone as a PipeWire source (`calvados_input`, "AirPods
//! microphone"), there while this host holds the audio: the uplink's AAC-ELD frames
//! ([`protocol::aacp::uplink`]) decoded to 64 kHz mono, next to A2DP, with
//! no headset profile. A recorder linking to it is what starts the uplink
//! ([`Mic::recording`]). On its own thread and main loop.

use std::cell::{Cell, RefCell};
use std::io::Cursor;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use pipewire as pw;
use protocol::aacp::uplink::{CONFIG, RATE, SAMPLES_PER_UNIT, Unit};
use pw::properties::properties;
use pw::spa::param::audio::{AudioFormat, AudioInfoRaw};
use pw::spa::pod::serialize::PodSerializer;
use pw::spa::pod::{Object, Pod, Value};
use pw::spa::sys::{SPA_PARAM_EnumFormat, SPA_TYPE_OBJECT_Format};
use pw::spa::utils::Direction;
use pw::stream::{StreamFlags, StreamListener, StreamRc, StreamState};
use tokio::sync::watch;

const SAMPLE: usize = size_of::<f32>();
/// A unit's ticks on the stamps' clock.
const STAMP_STEP: u32 = 180;
/// Held before playing out, against the radio's jitter: the pods send four
/// units every 30 ms.
const PREFILL: usize = 12 * SAMPLES_PER_UNIT;
/// How far the reading rate follows the ring's level: the pods' clock and
/// the graph's drift apart, and without it the ring runs dry or over
/// every so often. A second of excess would be 10 %, capped at
/// [`MAX_PULL`].
const PULL: f64 = 0.1;
const MAX_PULL: f64 = 0.005;
/// The level is averaged over about this many reads: frames come in
/// bursts of four units.
const LEVEL_READS: f64 = 64.0;
/// More than this waiting means the reader fell behind (clocks drift, a
/// burst after a stall): skipped down to [`PREFILL`].
const BEHIND: usize = 32 * SAMPLES_PER_UNIT;
const RING: usize = 64 * SAMPLES_PER_UNIT;
/// Lost units are filled with silence up to this many; a larger hole in
/// the stamps is a new run.
const MAX_GAP: u32 = 8;

enum Message {
    /// A session is up: offer the source.
    Up,
    Down,
    Audio(Vec<Unit>),
}

/// Sends to the microphone's thread.
pub struct Mic {
    messages: pw::channel::Sender<Message>,
    recording: watch::Receiver<bool>,
}

impl Mic {
    pub fn spawn() -> Self {
        Self::named("calvados_input")
    }

    /// With the source's node name: a test's must not be the daemon's (a
    /// recorder aimed at it started the real uplink, Dec 25).
    fn named(node: &'static str) -> Self {
        let (messages, rx) = pw::channel::channel();
        let (recording, recording_rx) = watch::channel(false);
        let spawned = std::thread::Builder::new()
            .name("mic".into())
            .spawn(move || {
                if let Err(e) = run(rx, recording, node) {
                    tracing::warn!("PipeWire unavailable, no microphone: {e:#}");
                }
            });
        if let Err(e) = spawned {
            tracing::warn!("microphone thread: {e}");
        }
        Self {
            messages,
            recording: recording_rx,
        }
    }

    /// Whether a program records from the source.
    pub fn recording(&self) -> watch::Receiver<bool> {
        self.recording.clone()
    }

    pub fn up(&self) {
        let _ = self.messages.send(Message::Up);
    }

    pub fn down(&self) {
        let _ = self.messages.send(Message::Down);
    }

    pub fn audio(&self, units: Vec<Unit>) {
        let _ = self.messages.send(Message::Audio(units));
    }
}

/// The source while a session is up.
struct Source {
    _stream: StreamRc,
    _listener: StreamListener<Playout>,
    samples: rtrb::Producer<f32>,
    decoder: pods_aac::Decoder,
    /// The next stamp, cleared on the main loop when a recorder links.
    expected: Rc<Cell<Option<u32>>>,
    stats: Arc<Stats>,
}

impl Source {
    fn push(&mut self, units: &[Unit]) {
        if self.expected.get().is_none() {
            // The first unit would mix in the previous recording's tail.
            self.decoder.reset();
        }
        for unit in units {
            let missing = self
                .expected
                .replace(Some(unit.stamp.wrapping_add(STAMP_STEP)))
                .map_or(0, |expected| unit.stamp.wrapping_sub(expected) / STAMP_STEP);
            if (1..=MAX_GAP).contains(&missing) {
                self.stats.lost.fetch_add(missing.into(), Ordering::Relaxed);
                (0..missing).for_each(|_| self.write(&[0.0; SAMPLES_PER_UNIT]));
            }
            match self.decoder.decode(&unit.data) {
                Ok(samples) => {
                    let samples: [f32; SAMPLES_PER_UNIT] =
                        samples.try_into().unwrap_or([0.0; SAMPLES_PER_UNIT]);
                    self.write(&samples);
                }
                Err(e) => {
                    let refused = self.stats.refused.fetch_add(1, Ordering::Relaxed) + 1;
                    if refused.is_power_of_two() {
                        tracing::warn!(refused, "mic: a unit didn't decode: {e}");
                    }
                    self.write(&[0.0; SAMPLES_PER_UNIT]);
                }
            }
        }
    }

    /// Dropped while the ring is full: the reader skips ahead by itself.
    fn write(&mut self, samples: &[f32; SAMPLES_PER_UNIT]) {
        if let Ok(chunk) = self.samples.write_chunk_uninit(SAMPLES_PER_UNIT) {
            chunk.fill_from_iter(samples.iter().copied());
        }
    }
}

/// The realtime side: what the graph reads.
struct Playout {
    samples: rtrb::Consumer<f32>,
    /// [`PREFILL`] was reached and the ring hasn't run dry since.
    primed: bool,
    /// A recorder just linked: what waited is old.
    flush: Arc<AtomicBool>,
    /// What waits after a read, averaged; `None` until primed.
    level: Option<f64>,
    stats: Arc<Stats>,
}

/// What went wrong while a recorder was linked, logged when it leaves.
#[derive(Debug, Default)]
struct Stats {
    /// Times the ring ran dry under the reader (silence until refilled).
    dry: AtomicU64,
    /// Samples skipped to catch up.
    skipped: AtomicU64,
    /// Units the stamps show missing, and units the decoder refused.
    lost: AtomicU64,
    refused: AtomicU64,
}

impl Playout {
    /// Fill `out` (whole samples), with silence where nothing waits.
    fn fill(&mut self, out: &mut [u8]) {
        if self.flush.swap(false, Ordering::Relaxed) {
            self.skip(self.samples.slots());
            self.primed = false;
        }
        let waiting = self.samples.slots();
        self.primed |= waiting >= PREFILL;
        if self.primed && waiting > BEHIND {
            self.skip(waiting - PREFILL);
            let skipped = (waiting - PREFILL) as u64;
            self.stats.skipped.fetch_add(skipped, Ordering::Relaxed);
        }
        let wanted = out.len() / SAMPLE;
        let take = match self.primed {
            true => wanted.min(self.samples.slots()),
            false => 0,
        };
        let (played, silent) = out.split_at_mut(take * SAMPLE);
        if let Ok(chunk) = self.samples.read_chunk(take) {
            played
                .as_chunks_mut::<SAMPLE>()
                .0
                .iter_mut()
                .zip(chunk)
                .for_each(|(out, sample)| out.copy_from_slice(&sample.to_le_bytes()));
        }
        silent.fill(0);
        // Ran dry: hold the delay again before playing on.
        if self.primed && take < wanted {
            self.stats.dry.fetch_add(1, Ordering::Relaxed);
        }
        self.primed &= take == wanted;
        self.level = self.primed.then(|| {
            let now = self.samples.slots() as f64;
            let level = self.level.unwrap_or(PREFILL as f64);
            level + (now - level) / LEVEL_READS
        });
    }

    /// How fast the graph should read, for `pw_stream_set_rate` (above 1
    /// is slower: 1.05 read 5 % fewer samples a second, measured): faster
    /// while more than [`PREFILL`] waits, slower while less.
    fn rate(&self) -> f64 {
        let excess = self.level.map_or(0.0, |level| level - PREFILL as f64);
        let pull = (excess / f64::from(RATE) * PULL).clamp(-MAX_PULL, MAX_PULL);
        1.0 / (1.0 + pull)
    }

    fn skip(&mut self, samples: usize) {
        if let Ok(chunk) = self.samples.read_chunk(samples) {
            chunk.commit_all();
        }
    }
}

fn run(
    rx: pw::channel::Receiver<Message>,
    recording: watch::Sender<bool>,
    node: &'static str,
) -> anyhow::Result<()> {
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;
    let source = RefCell::new(None);
    let _receiver = rx.attach(main_loop.loop_(), move |message| {
        let mut source = source.borrow_mut();
        match message {
            Message::Up if source.is_none() => match open(&core, recording.clone(), node) {
                Ok(opened) => *source = Some(opened),
                Err(e) => tracing::warn!("mic: no source: {e:#}"),
            },
            Message::Up => {}
            Message::Down => {
                *source = None;
                recording.send_replace(false);
            }
            Message::Audio(units) => source.iter_mut().for_each(|source| source.push(&units)),
        }
    });
    main_loop.run();
    Ok(())
}

fn open(
    core: &pw::core::CoreRc,
    recording: watch::Sender<bool>,
    node: &str,
) -> anyhow::Result<Source> {
    let stream = StreamRc::new(
        core.clone(),
        "calvados-mic",
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CLASS => "Audio/Source",
            *pw::keys::NODE_NAME => node,
            *pw::keys::NODE_DESCRIPTION => "AirPods microphone",
        },
    )?;
    let (producer, consumer) = rtrb::RingBuffer::new(RING);
    let flush = Arc::new(AtomicBool::new(false));
    let expected = Rc::new(Cell::new(None));
    let stamp = expected.clone();
    let stats = Arc::new(Stats::default());
    let playout = Playout {
        samples: consumer,
        primed: false,
        flush: flush.clone(),
        level: None,
        stats: stats.clone(),
    };
    let told = stats.clone();
    let listener = stream
        .add_local_listener_with_user_data(playout)
        .state_changed(move |stream, _, old, new| {
            tracing::debug!(?old, ?new, "mic: source");
            let streaming = matches!(new, StreamState::Streaming);
            if streaming {
                stamp.set(None);
                flush.store(true, Ordering::Relaxed);
            }
            if matches!(old, StreamState::Streaming) {
                // PipeWire's rate converter also holds a few samples.
                if matches!(new, StreamState::Paused)
                    && let Err(e) = stream.flush(false)
                {
                    tracing::warn!("mic: flushing the stream: {e}");
                }
                let take = |count: &AtomicU64| count.swap(0, Ordering::Relaxed);
                tracing::info!(
                    dry = take(&told.dry),
                    skipped = take(&told.skipped),
                    lost = take(&told.lost),
                    refused = take(&told.refused),
                    "mic: the recording's faults"
                );
            }
            recording
                .send_if_modified(|recording| std::mem::replace(recording, streaming) != streaming);
        })
        .process(|stream, playout| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let requested = usize::try_from(buffer.requested()).unwrap_or(usize::MAX);
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let filled = data.data().map_or(0, |out| {
                let frames = match requested {
                    0 => out.len() / SAMPLE,
                    requested => requested.min(out.len() / SAMPLE),
                };
                playout.fill(&mut out[..frames * SAMPLE]);
                // Safety: the stream is alive (it's this callback's), and
                // the call is realtime-safe (PipeWire 1.4).
                unsafe { pw::sys::pw_stream_set_rate(stream.as_raw_ptr(), playout.rate()) };
                frames * SAMPLE
            });
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = SAMPLE as i32;
            *chunk.size_mut() = filled as u32;
        })
        .register()?;
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(1);
    let format = PodSerializer::serialize(
        Cursor::new(Vec::new()),
        &Value::Object(Object {
            type_: SPA_TYPE_OBJECT_Format,
            id: SPA_PARAM_EnumFormat,
            properties: info.into(),
        }),
    )?
    .0
    .into_inner();
    let format = Pod::from_bytes(&format).ok_or_else(|| anyhow::anyhow!("the format's pod"))?;
    stream.connect(
        Direction::Output,
        None,
        StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
        &mut [format],
    )?;
    Ok(Source {
        _stream: stream,
        _listener: listener,
        samples: producer,
        decoder: pods_aac::Decoder::with_config(&CONFIG)
            .map_err(|e| anyhow::anyhow!("the AAC decoder: {e}"))?,
        expected,
        stats,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playout() -> (rtrb::Producer<f32>, Playout) {
        let (producer, consumer) = rtrb::RingBuffer::new(RING);
        let playout = Playout {
            samples: consumer,
            primed: false,
            flush: Arc::new(AtomicBool::new(false)),
            level: None,
            stats: Arc::default(),
        };
        (producer, playout)
    }

    fn read(playout: &mut Playout, samples: usize) -> Vec<f32> {
        let mut out = vec![0xff; samples * SAMPLE];
        playout.fill(&mut out);
        out.as_chunks::<SAMPLE>()
            .0
            .iter()
            .map(|sample| f32::from_le_bytes(*sample))
            .collect()
    }

    #[test]
    fn silence_until_prefilled_then_the_samples_in_order() {
        let (mut producer, mut playout) = playout();
        (0..PREFILL - 1).for_each(|n| producer.push(n as f32 + 1.0).unwrap());
        assert_eq!(read(&mut playout, 4), [0.0; 4]);
        producer.push(-1.0).unwrap();
        assert_eq!(read(&mut playout, 4), [1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn running_dry_gives_silence_and_waits_for_the_prefill_again() {
        let (mut producer, mut playout) = playout();
        (0..PREFILL).for_each(|_| producer.push(1.0).unwrap());
        let out = read(&mut playout, PREFILL + 2);
        assert_eq!(out[PREFILL - 1..], [1.0, 0.0, 0.0]);
        producer.push(1.0).unwrap();
        assert_eq!(read(&mut playout, 1), [0.0]);
    }

    #[test]
    fn a_reader_behind_skips_to_the_newest() {
        let (mut producer, mut playout) = playout();
        (0..=BEHIND).for_each(|n| producer.push(n as f32).unwrap());
        assert_eq!(read(&mut playout, 1), [(BEHIND + 1 - PREFILL) as f32]);
    }

    #[test]
    fn the_rate_follows_the_level() {
        let (mut producer, mut playout) = playout();
        assert_eq!(playout.rate(), 1.0);
        (0..PREFILL + 6400).for_each(|_| producer.push(1.0).unwrap());
        (0..500).for_each(|_| {
            read(&mut playout, 1);
            producer.push(1.0).unwrap();
        });
        // 100 ms too much waits: read 0.5 % faster, the cap.
        assert!(
            (playout.rate() - 1.0 / 1.005).abs() < 1e-4,
            "{}",
            playout.rate()
        );
        let (mut producer, mut playout) = self::playout();
        (0..PREFILL).for_each(|_| producer.push(1.0).unwrap());
        read(&mut playout, PREFILL / 2);
        assert!(playout.rate() > 1.0, "less than the hold waits: slower");
    }

    #[test]
    fn a_new_recorder_gets_nothing_old() {
        let (mut producer, mut playout) = playout();
        (0..PREFILL).for_each(|_| producer.push(1.0).unwrap());
        playout.flush.store(true, Ordering::Relaxed);
        assert_eq!(read(&mut playout, 2), [0.0; 2]);
        assert_eq!(playout.samples.slots(), 0);
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// Against the running PipeWire: the source appears, a recorder linking
    /// to it shows as recording, and goes with the session.
    #[test]
    #[ignore = "needs a running PipeWire and pw-record"]
    fn the_source_appears_and_reports_its_recorder() {
        let mic = Mic::named("calvados_test_input");
        let mut recording = mic.recording();
        mic.up();
        std::thread::sleep(std::time::Duration::from_secs(1));
        let mut recorder = std::process::Command::new("pw-record")
            .args(["--target", "calvados_test_input", "/dev/null"])
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2));
        assert!(*recording.borrow_and_update(), "a recorder is linked");
        recorder.kill().unwrap();
        recorder.wait().unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(!*recording.borrow_and_update(), "the recorder left");
        mic.down();
    }
}

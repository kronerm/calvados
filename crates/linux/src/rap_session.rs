//! Optional, read-only consumer of one selected Bluetooth connection. Only
//! a firmware descriptor actually sent by this controller can open a worker.
//! The worker has no handle to BlueZ or to the accessory's socket.
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use protocol::aacp::{Bud, Packet};
use serde_json::{Value, json};

use crate::rose_trace::{Direction, Observer, sent_uarp};

const ROSE_START: u32 = 15_758_161;
const FIRST_READ: u16 = 206;
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

pub(super) struct Config {
    pub peer: bluer::Address,
    archive: PathBuf,
    worker: PathBuf,
    builder: PathBuf,
    descriptor: [u8; 30],
    prefix: [u8; FIRST_READ as usize],
}

impl Config {
    pub fn new(peer: bluer::Address, archive: &Path) -> Result<Self> {
        let archive = archive.canonicalize()?;
        let package = firmware_fetch::a3122_9b47_archive(&archive)?;
        let descriptor = package.offer(0).encode(0)[6..].try_into()?;
        let prefix = package
            .read(ROSE_START, FIRST_READ)
            .context("missing ROSE prefix")?
            .try_into()?;
        Ok(Self {
            peer,
            archive,
            worker: "/usr/lib/calvados/rap/daemon_signer.py".into(),
            builder: "/usr/lib/calvados/rap/rose-builder".into(),
            descriptor,
            prefix,
        })
    }

    pub fn selects(&self, address: bluer::Address, paired: bool) -> bool {
        paired && self.peer == address
    }
}

struct Worker {
    child: Child,
    socket: UnixDatagram,
}

impl Worker {
    fn new(config: &Config, parent: u16) -> Result<Self> {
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
            .arg(&config.worker)
            .arg(&config.archive)
            .arg(parent.to_string())
            .arg(&config.builder)
            .env_clear()
            .process_group(0)
            .stdin(Stdio::from(input))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self { child, socket })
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

    fn result(&self) -> Option<Outcome> {
        let mut buf = [0; 16];
        match self.socket.recv(&mut buf) {
            Ok(6) if &buf[..6] == b"ticket" => Some(Outcome::TssResponse),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
            _ => Some(Outcome::Refused),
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
    Refused,
}

struct Transfer {
    parent: u16,
    descriptor: [u8; 30],
    accepted: bool,
    asset: Option<u16>,
    rose_requested: bool,
    rose_sent: bool,
    order: Option<Order>,
    deadline: Instant,
    worker: Worker,
}

pub(super) struct RapBridge {
    config: Arc<Config>,
    observer: Observer,
    primary: Option<Bud>,
    model_queried: bool,
    identified: bool,
    transfer: Option<Transfer>,
}

impl RapBridge {
    pub fn new(config: Arc<Config>) -> Self {
        Self {
            config,
            observer: Observer::default(),
            primary: None,
            model_queried: false,
            identified: false,
            transfer: None,
        }
    }

    #[cfg(test)]
    pub(super) fn for_test(archive: PathBuf, worker: PathBuf, builder: PathBuf) -> Self {
        let mut config = Config::new(bluer::Address([1; 6]), &archive).unwrap();
        config.worker = worker;
        config.builder = builder;
        Self::new(Arc::new(config))
    }

    pub fn active(&self) -> bool {
        self.transfer.is_some()
    }

    pub fn end(&mut self) {
        self.transfer = None;
        self.identified = false;
        self.model_queried = false;
        self.observer = Observer::default();
    }

    pub fn receive(&mut self, packet: &Packet) {
        match packet {
            Packet::PrimaryBud(role) => {
                // The active bit also toggles while the same bud holds the
                // role. The engine tracks the bud identity across that toggle.
                let primary = Some(role.bud);
                if self.primary != primary {
                    self.end();
                    self.primary = primary;
                }
            }
            Packet::Uarp(bytes) => self.observe(Direction::Rx, bytes),
            _ => {}
        }
    }

    pub fn sent(&mut self, frame: &[u8]) {
        if let Some(bytes) = sent_uarp(frame) {
            self.observe(Direction::Tx, bytes);
        }
    }

    pub fn poll(&mut self) -> Option<Outcome> {
        let flow = self.transfer.as_ref()?;
        let result = if Instant::now() >= flow.deadline {
            Outcome::Refused
        } else {
            flow.worker.result()?
        };
        self.end();
        Some(result)
    }

    #[cfg(test)]
    pub(super) fn order(&self) -> Option<Order> {
        self.transfer.as_ref()?.order
    }

    fn observe(&mut self, direction: Direction, bytes: &[u8]) {
        if self.primary.is_none() {
            return;
        }
        if self
            .transfer
            .as_ref()
            .is_some_and(|f| Instant::now() >= f.deadline)
        {
            self.end();
            return;
        }
        let Ok(event) = self.observer.report(direction, bytes) else {
            self.end();
            return;
        };
        let kind = event["event"].as_str().unwrap_or("");
        let route = event["endpoint"].as_u64();
        if (kind == "sync" && matches!(route, None | Some(1)))
            || (matches!(kind, "endpoint-added" | "endpoint-removed") && event["child"] == 1)
        {
            self.end();
            return;
        }
        if route != Some(1) {
            return;
        }
        let tx = direction == Direction::Tx;
        if tx && kind == "info-request" && event["field"] == 2 {
            self.model_queried = true;
            return;
        }
        if !tx && kind == "accessory-info" && event["field"] == 2 && self.model_queried {
            self.model_queried = false;
            // Both the inner message and its declared string length were
            // validated by report(). The value follows 8+6+10 header bytes.
            self.identified =
                event["status"] == 0 && matches!(bytes.get(24..), Some(b"A3122" | b"A3122\0"));
            if !self.identified {
                self.end();
            } else {
                tracing::info!(target:"calvados::rap", "A3122 model confirmed on the selected case endpoint");
            }
            return;
        }
        if !self.identified {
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
                self.end();
                return;
            }
            if self.transfer.is_none() {
                let Ok(worker) = Worker::new(&self.config, parent) else {
                    tracing::warn!(target:"calvados::rap", "cannot start case signing worker");
                    self.end();
                    return;
                };
                self.transfer = Some(Transfer {
                    parent,
                    descriptor,
                    accepted: false,
                    asset: None,
                    rose_requested: false,
                    rose_sent: false,
                    order: None,
                    deadline: Instant::now() + IDLE_TIMEOUT,
                    worker,
                });
            }
        }
        if let Some(flow) = self.transfer.as_mut()
            && !flow.observe(event, bytes, tx, asset, &self.config.prefix)
        {
            self.end();
        }
    }
}

impl Transfer {
    /// Return false whenever an event invalidates the association. Only the
    /// dynamic request's frames and its parent descriptor may cross the pipe.
    fn observe(
        &mut self,
        event: Value,
        bytes: &[u8],
        tx: bool,
        asset: Option<u16>,
        prefix: &[u8],
    ) -> bool {
        let kind = event["event"].as_str().unwrap_or("");
        let parent = asset == Some(self.parent);
        let child = asset.is_some() && asset == self.asset;
        if (kind == "rescind" && (asset == Some(u16::MAX) || (tx && parent) || (!tx && child)))
            || (!tx
                && parent
                && kind == "processing"
                && matches!(event["outcome"].as_u64(), Some(1..=4)))
        {
            return false;
        }
        let send = match (tx, kind) {
            (true, "offer") if event["dynamic"] == false => {
                if !parent || !bytes.ends_with(&self.descriptor) {
                    return false;
                }
                self.deadline = Instant::now() + IDLE_TIMEOUT;
                return self.worker.send(event, bytes).is_ok();
            }
            (false, "offer-echo") if parent => {
                if !bytes.ends_with(&self.descriptor) {
                    return false;
                }
                self.accepted = true;
                true
            }
            _ if !self.accepted => return true,
            (false, "offer") if event["tag"] == "IM4M" && event["dynamic"] == true => {
                if self.asset.is_some() && !child {
                    return false;
                }
                if self.asset.is_none() {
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
                self.rose_requested =
                    event["offset"] == ROSE_START && event["requested"] == FIRST_READ;
                if self.rose_requested {
                    tracing::info!(target:"calvados::rap","case requested the first 206 ROSE bytes");
                }
                self.deadline = Instant::now() + IDLE_TIMEOUT;
                false
            }
            (true, "range-response") if parent => {
                if self.rose_requested
                    && !self.rose_sent
                    && event["offset"] == ROSE_START
                    && event["requested"] == FIRST_READ
                    && event["actual"] == FIRST_READ
                    && event["status"] == 0
                    && bytes.ends_with(prefix)
                {
                    self.rose_sent = true;
                    tracing::info!(target:"calvados::rap","controller sent the verified 206 ROSE bytes");
                    if self.asset.is_some() {
                        self.order = Some(Order::Im4mFirst);
                        tracing::info!(target:"calvados::rap","IM4M offered before the verified ROSE response");
                    }
                }
                self.rose_requested = false;
                false
            }
            (true, "offer-echo" | "range-request") | (false, "range-response") if child => true,
            _ => false,
        };
        if send {
            self.deadline = Instant::now() + IDLE_TIMEOUT;
            return self.worker.send(event, bytes).is_ok();
        }
        true
    }
}

#[cfg(test)]
#[path = "rap_session_integration.rs"]
mod integration;

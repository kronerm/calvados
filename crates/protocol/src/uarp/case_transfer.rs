//! An outbound firmware asset and an independently offered inbound IM4M on an
//! already negotiated case session. The transport owns the outer sequence and
//! discards this session on timeout or link loss.

mod body;
pub use body::BodyReadError;

use super::case_apply::CaseApply;
use super::case_relay::{CaseRelay, DeferredRange};
use super::{
    CASE, DATA_RESPONSE_FIELDS, HEADER_LEN, MAX_MESSAGE, Message, Processing, Received,
    ReceivedType, Sent,
};
use crate::superbinary::{Package, PackageError};
use sha2::{Digest as _, Sha256};
use std::{ops::Range, sync::Arc};

const MAX_IM4M_REPLY: usize = 1 << 20;
const MAX_AUXILIARY_SIZE: u32 = 16 * 1024;

#[derive(Debug)]
pub enum CannotOffer {
    InvalidPackage(PackageError),
    TicketRequired([u8; 4]),
    NotRapCaseAsset,
    UnsupportedRapFormat(u32),
    InvalidMessageBudget,
}

impl std::fmt::Display for CannotOffer {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidPackage(error) => write!(out, "invalid case package: {error}"),
            Self::TicketRequired(tag) => write!(
                out,
                "case payload {} requires a ticket",
                String::from_utf8_lossy(tag)
            ),
            Self::NotRapCaseAsset => {
                out.write_str("expected one ROSE payload requiring Rap signing")
            }
            Self::UnsupportedRapFormat(format) => write!(
                out,
                "A3122 Rap signing requires SuperBinary format 3, found {format}"
            ),
            Self::InvalidMessageBudget => out.write_str("insufficient case message budget"),
        }
    }
}

impl std::error::Error for CannotOffer {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    AwaitingEcho,
    Serving,
    Staged,
    Rejected(u16),
    Interrupted,
}

/// A case-originated offer for one dynamic asset tagged IM4M. The descriptor
/// identifies the offer; its contents can only be verified from the asset body.
/// The wire fields are tag (4), flags (2), ID (2), version (16), size (4)
/// and payload count (2). Keep them intact for the acknowledgement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Im4mOffer([u8; 30]);

impl Im4mOffer {
    /// Recognize a single complete inner UARP message, after the caller has
    /// checked its direction and downstream endpoint.
    pub fn parse_inner(inner: &[u8]) -> Option<Self> {
        let (kind, fields) = exact_message(inner)?;
        if kind != Sent::AssetAvailable as u16 {
            return None;
        }
        Self::from_fields(fields)
    }

    fn from_fields(fields: &[u8]) -> Option<Self> {
        const DYNAMIC: u16 = 1 << 1;
        let offer = Self(fields.try_into().ok()?);
        let flags = u16::from_be_bytes([offer.0[4], offer.0[5]]);
        let payloads = u16::from_be_bytes([offer.0[28], offer.0[29]]);
        (&offer.0[..4] == b"IM4M" && flags & DYNAMIC != 0 && offer.length() != 0 && payloads == 1)
            .then_some(offer)
    }

    /// Asset ID in the case-to-controller direction.
    pub fn asset(&self) -> u16 {
        u16::from_be_bytes([self.0[6], self.0[7]])
    }

    /// Byte count advertised by the case.
    pub fn length(&self) -> u32 {
        u32::from_be_bytes([self.0[24], self.0[25], self.0[26], self.0[27]])
    }
}

/// A bounded case-originated index or crash report. The crash body is opaque;
/// both are discarded after a complete, correlated read.
#[derive(Clone, Copy)]
struct AuxiliaryOffer {
    descriptor: [u8; 30],
    asset: u16,
    size: u32,
    metrics: bool,
}

impl AuxiliaryOffer {
    fn name(self) -> &'static str {
        if self.metrics { "MTIC" } else { "CRSH" }
    }
}

fn auxiliary_offer(fields: &[u8]) -> Option<AuxiliaryOffer> {
    let descriptor: [u8; 30] = fields.try_into().ok()?;
    let flags = u16::from_be_bytes([descriptor[4], descriptor[5]]);
    let asset = u16::from_be_bytes([descriptor[6], descriptor[7]]);
    let size = u32::from_be_bytes(descriptor[24..28].try_into().ok()?);
    let payloads = u16::from_be_bytes([descriptor[28], descriptor[29]]);
    let metrics = match &descriptor[..4] {
        b"MTIC"
            if flags == 0x000a && payloads != 0 && (84..=MAX_AUXILIARY_SIZE).contains(&size) =>
        {
            true
        }
        b"CRSH" if flags == 0x008a && payloads == 1 && size <= MAX_AUXILIARY_SIZE => false,
        _ => return None,
    };
    (asset != 0 && size != 0).then_some(AuxiliaryOffer {
        descriptor,
        asset,
        size,
        metrics,
    })
}

struct AuxiliaryRead {
    offer: AuxiliaryOffer,
    data: Vec<u8>,
    outstanding: Option<u16>,
    phase: AuxiliaryPhase,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuxiliaryPhase {
    Reading,
    StagePending,
    AwaitingAck,
}

impl AuxiliaryRead {
    fn new(offer: AuxiliaryOffer) -> Self {
        Self {
            offer,
            data: Vec::new(),
            outstanding: None,
            phase: AuxiliaryPhase::Reading,
        }
    }

    fn ready(&self) -> bool {
        self.phase == AuxiliaryPhase::StagePending
            || (self.phase == AuxiliaryPhase::Reading && self.outstanding.is_none())
    }

    /// Validate one correlated response and discard its opaque bytes.
    fn receive(&mut self, fields: &[u8]) -> Result<(), ()> {
        if self.phase != AuxiliaryPhase::Reading {
            return Ok(());
        }
        let Some(requested) = self.outstanding else {
            return Err(());
        };
        let Some((head, bytes)) = fields.split_first_chunk::<DATA_RESPONSE_FIELDS>() else {
            return Err(());
        };
        let status = u16::from_be_bytes([head[0], head[1]]);
        let asset = u16::from_be_bytes([head[2], head[3]]);
        let offset = u32::from_be_bytes([head[4], head[5], head[6], head[7]]);
        let echoed = u16::from_be_bytes([head[8], head[9]]);
        let actual = u16::from_be_bytes([head[10], head[11]]);
        // A retransmitted old response cannot advance the current range.
        let current = self.data.len() as u32;
        if offset < current {
            return Ok(());
        }
        if status != 0
            || asset != self.offer.asset
            || offset != current
            || echoed != requested
            || actual == 0
            || actual > requested
            || usize::from(actual) != bytes.len()
            || u32::from(actual) > self.offer.size - current
        {
            return Err(());
        }
        self.outstanding = None;
        self.data.extend_from_slice(bytes);
        if self.data.len() == self.offer.size as usize {
            if self.offer.metrics && !valid_mtic_envelope(&self.data, self.offer) {
                return Err(());
            }
            self.data.clear();
            self.phase = AuxiliaryPhase::StagePending;
        }
        Ok(())
    }
}

fn valid_mtic_envelope(data: &[u8], offer: AuxiliaryOffer) -> bool {
    let Some(header) = data.get(..44) else {
        return false;
    };
    let Some(format) = word(header, 0) else {
        return false;
    };
    let Some(header_len) = word(header, 4) else {
        return false;
    };
    let Some(total) = word(header, 8) else {
        return false;
    };
    let Some(metadata_at) = word(header, 28) else {
        return false;
    };
    let Some(metadata_len) = word(header, 32) else {
        return false;
    };
    let Some(directory_at) = word(header, 36) else {
        return false;
    };
    let Some(directory_len) = word(header, 40) else {
        return false;
    };
    let within = |at: u32, length: u32| {
        (at as usize)
            .checked_add(length as usize)
            .is_some_and(|end| end <= data.len())
    };
    if !(1..=4).contains(&format)
        || header_len != 44
        || total != offer.size
        || data.len() != offer.size as usize
        || metadata_len != 0 && !within(metadata_at, metadata_len)
        || directory_at < 44
        || directory_len
            != 40
                * u32::from(u16::from_be_bytes([
                    offer.descriptor[28],
                    offer.descriptor[29],
                ]))
        || !within(directory_at, directory_len)
    {
        return false;
    }
    let (entries, remainder) =
        data[directory_at as usize..(directory_at + directory_len) as usize].as_chunks::<40>();
    remainder.is_empty()
        && entries.iter().all(|entry| {
            word(entry, 0) == Some(40)
                && word(entry, 24)
                    .zip(word(entry, 28))
                    .is_some_and(|(at, len)| len == 0 || within(at, len))
                && word(entry, 32)
                    .zip(word(entry, 36))
                    .is_some_and(|(at, len)| within(at, len))
        })
}

/// Receives IM4M offers on one negotiated case endpoint, including when the
/// controller has no asset of its own to offer. Body reads are opt-in.
#[derive(Default)]
pub struct Im4mReceiver {
    pending: Option<Im4mOffer>,
    last_withdrawal: Option<Withdrawal>,
    body: body::BodyRead,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Withdrawal {
    message_id: u16,
    asset: u16,
}

impl Im4mReceiver {
    /// The acknowledged descriptor until withdrawal or the end of the session.
    pub fn pending(&self) -> Option<Im4mOffer> {
        self.pending
    }

    /// Discard endpoint state on removal, reconnection or primary switch.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Accept one complete incoming inner message from the identified case.
    /// The caller validates the relay's endpoint and commits its next inner
    /// sequence ID only when this returns a reply to send.
    pub fn receive_inner(&mut self, inner: &[u8], reply_id: u16) -> Option<Vec<u8>> {
        let (kind, fields) = exact_message(inner)?;
        let ack = match kind {
            k if k == Sent::AssetAvailable as u16 => {
                let offer = Im4mOffer::from_fields(fields)?;
                // A retry gets the same descriptor echo. A different offer
                // must wait for the first one to be withdrawn.
                if self.pending.is_some_and(|pending| pending != offer) {
                    return None;
                }
                self.pending = Some(offer);
                Sent::AssetAvailableAck
            }
            k if k == Sent::Rescind as u16 => {
                let asset = u16::from_be_bytes(fields.try_into().ok()?);
                let withdrawal = Withdrawal {
                    message_id: u16::from_be_bytes([inner[4], inner[5]]),
                    asset,
                };
                // Re-echo the last exact retry without applying it to a new
                // offer. A fresh wildcard applies to the current offer.
                if self.last_withdrawal != Some(withdrawal) {
                    let pending = self.pending?;
                    if asset != u16::MAX && asset != pending.asset() {
                        return None;
                    }
                    self.pending = None;
                    self.body = body::BodyRead::default();
                    self.last_withdrawal = Some(withdrawal);
                }
                Sent::RescindAck
            }
            k if k == Sent::DataResponse as u16 => {
                self.body.receive(self.pending?, fields);
                return None;
            }
            k if k == Sent::Sync as u16 && fields.is_empty() => {
                self.reset();
                return None;
            }
            _ => return None,
        };
        Some(super::message(ack, reply_id, fields))
    }
}

pub struct CaseTransfer<'a> {
    relay: CaseRelay<'a>,
    offer: Vec<u8>,
    phase: Phase,
    inner_id: u16,
    inner_mtu: u16,
    served_data: bool,
    connected: bool,
    im4m: Im4mReceiver,
    auxiliary: Option<AuxiliaryRead>,
    challenge_read: Option<ChallengeRead>,
    rap_reply: Option<RapReply>,
}

struct ChallengeRead {
    offer: Im4mOffer,
    length: usize,
    digest: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RapReplyError {
    NoCurrentChallenge,
    AlreadyStarted,
    InvalidAsset,
    MismatchedChallenge,
    InvalidMessageBudget,
}

impl std::fmt::Display for RapReplyError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoCurrentChallenge => {
                out.write_str("no matching IM4M challenge on this case session")
            }
            Self::AlreadyStarted => {
                out.write_str("Rap response already offered on this case session")
            }
            Self::InvalidAsset => out.write_str("invalid IM4M response SuperBinary"),
            Self::MismatchedChallenge => {
                out.write_str("IM4M response does not match the case challenge")
            }
            Self::InvalidMessageBudget => out.write_str("insufficient case message budget"),
        }
    }
}

impl std::error::Error for RapReplyError {}

struct RapReply {
    challenge: Im4mOffer,
    descriptor: [u8; 30],
    asset: u16,
    bytes: Vec<u8>,
    served: Vec<u8>,
    served_count: usize,
    phase: Phase,
}

impl RapReply {
    fn mark_served(&mut self, offset: usize, count: usize) {
        for at in offset..offset + count {
            let slot = &mut self.served[at / 8];
            let bit = 1 << (at % 8);
            if *slot & bit == 0 {
                *slot |= bit;
                self.served_count += 1;
            }
        }
    }

    fn complete(&self) -> bool {
        self.served_count == self.bytes.len()
    }
}

impl<'a> CaseTransfer<'a> {
    /// Called only after identification, protocol discovery and a version
    /// check. Both IDs are the next unused IDs of their respective sessions.
    pub fn offer(
        package: &'a Package,
        asset: u16,
        inner_mtu: u16,
        inner_id: u16,
        outer_id: u16,
    ) -> Result<(Self, Vec<u8>), CannotOffer> {
        if let Some((tag, _)) = package
            .case_ticket_requirements()
            .map_err(CannotOffer::InvalidPackage)?
            .first()
        {
            return Err(CannotOffer::TicketRequired(*tag));
        }
        let relay =
            CaseRelay::new(package, asset, inner_mtu).ok_or(CannotOffer::InvalidMessageBudget)?;
        Self::start(relay, inner_mtu, inner_id, outer_id)
    }

    /// Opt in to the stock A3122 ROSE/Rap flow. The caller must authenticate
    /// the Apple archive before parsing it, select the identified case
    /// endpoint, and drive this session with `receive_checked`. This transfer
    /// owns its Package across asynchronous I/O.
    pub fn offer_rap_owned(
        package: Arc<Package>,
        asset: u16,
        inner_mtu: u16,
        inner_id: u16,
        outer_id: u16,
    ) -> Result<(CaseTransfer<'static>, Vec<u8>), CannotOffer> {
        let rose = validated_rap_range(&package)?;
        let rose_len = rose.end - rose.start;
        let mut relay =
            CaseRelay::owned(package, asset, inner_mtu).ok_or(CannotOffer::InvalidMessageBudget)?;
        // The case may construct its dynamic IM4M only after receiving the
        // whole stock ROSE payload. Keep parent staging locked until that
        // ticket has been served and acknowledged on this session.
        if !relay.gate_rose(rose, rose_len) {
            return Err(CannotOffer::NotRapCaseAsset);
        }
        CaseTransfer::start(relay, inner_mtu, inner_id, outer_id)
    }

    fn start(
        relay: CaseRelay<'a>,
        inner_mtu: u16,
        inner_id: u16,
        outer_id: u16,
    ) -> Result<(Self, Vec<u8>), CannotOffer> {
        let offer = relay.package().offer(relay.asset).encode(inner_id);
        if offer.len() > usize::from(inner_mtu) {
            return Err(CannotOffer::InvalidMessageBudget);
        }
        let packet = wrap(&offer, outer_id);
        Ok((
            Self {
                relay,
                offer,
                phase: Phase::AwaitingEcho,
                inner_id,
                inner_mtu,
                served_data: false,
                connected: true,
                im4m: Im4mReceiver::default(),
                auxiliary: None,
                challenge_read: None,
                rap_reply: None,
            },
            packet,
        ))
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn connected(&self) -> bool {
        self.connected
    }

    /// Apply only after the parent and its device-bound Rap reply have both
    /// staged on this relay. The preceding ProcessingAck is returned by
    /// `receive_checked`. Queue it first, then call [`CaseApply::mark_sent`]
    /// with the Apply message only after the transport has written it.
    pub fn apply_staged(&mut self, apply: &mut CaseApply, outer_id: u16) -> Option<Vec<u8>> {
        if !self.connected
            || self.phase != Phase::Staged
            || self.rap_reply_phase() != Some(Phase::Staged)
        {
            return None;
        }
        let next_id = self.inner_id.wrapping_add(1).max(1);
        let request = apply.request(next_id, outer_id)?;
        self.inner_id = next_id;
        Some(request)
    }

    /// The incoming descriptor acknowledged on this session, until the case
    /// withdraws it or the connection ends.
    pub fn pending_im4m(&self) -> Option<Im4mOffer> {
        self.im4m.pending()
    }

    /// State of the host's dynamic IM4M response, if one was offered.
    pub fn rap_reply_phase(&self) -> Option<Phase> {
        self.rap_reply.as_ref().map(|reply| reply.phase)
    }

    /// True only after this session's Rap ticket was staged. The case may
    /// already have received the original ROSE bytes at this point.
    pub fn rose_unlocked(&self) -> bool {
        self.connected && self.relay.rose_unlocked()
    }

    /// Opt in to reading the accepted case-originated offer. Requests share
    /// the controller's existing inner sequence with outbound firmware replies.
    pub fn request_im4m_range(&mut self, outer_id: u16) -> Result<Option<Vec<u8>>, BodyReadError> {
        if !self.connected {
            return Ok(None);
        }
        // A case-owned ID can be reused after its earlier offer finishes;
        // never issue two reads with the same ID at once.
        if self.auxiliary.as_ref().is_some_and(|auxiliary| {
            self.im4m
                .pending()
                .is_some_and(|offer| offer.asset() == auxiliary.offer.asset)
        }) {
            return Ok(None);
        }
        let id = self.inner_id.wrapping_add(1).max(1);
        let packet = self.im4m.request_body_range(self.inner_mtu, id, outer_id)?;
        if packet.is_some() {
            self.inner_id = id;
        }
        Ok(packet)
    }

    /// Pull an acknowledged MTIC or CRSH asset a range at a time, then acknowledge
    /// successful receipt only after validating its SuperBinary envelope.
    /// The caller sends the offer acknowledgement before the first request.
    pub fn auxiliary_ready(&self) -> bool {
        self.connected && self.auxiliary.as_ref().is_some_and(AuxiliaryRead::ready)
    }

    pub fn next_auxiliary_message(&mut self, outer_id: u16) -> Option<Vec<u8>> {
        if !self.auxiliary_ready() {
            return None;
        }
        let auxiliary = self.auxiliary.as_mut()?;
        let inner_id = self.inner_id.wrapping_add(1).max(1);
        if auxiliary.phase == AuxiliaryPhase::StagePending {
            let fields = [
                &auxiliary.offer.asset.to_be_bytes()[..],
                &1u16.to_be_bytes(),
            ]
            .concat();
            auxiliary.phase = AuxiliaryPhase::AwaitingAck;
            self.inner_id = inner_id;
            tracing::info!(target: "calvados::rap", tag = auxiliary.offer.name(), "A3122 auxiliary body received; receipt confirmation sent");
            return Some(wrap(
                &super::message(Sent::Processing, inner_id, &fields),
                outer_id,
            ));
        }
        let budget = usize::from(self.inner_mtu).min(MAX_MESSAGE - HEADER_LEN - 2);
        let capacity = budget.saturating_sub(HEADER_LEN + DATA_RESPONSE_FIELDS);
        let offset = auxiliary.data.len() as u32;
        let remaining = (auxiliary.offer.size - offset) as usize;
        let length = u16::try_from(capacity.min(remaining)).ok()?;
        if length == 0 {
            return None;
        }
        let fields = [
            &auxiliary.offer.asset.to_be_bytes()[..],
            &offset.to_be_bytes(),
            &length.to_be_bytes(),
        ]
        .concat();
        let request = wrap(
            &super::message(Sent::DataRequest, inner_id, &fields),
            outer_id,
        );
        if offset == 0 {
            tracing::info!(target: "calvados::rap", tag = auxiliary.offer.name(), size = auxiliary.offer.size, "A3122 auxiliary read begun");
        }
        auxiliary.outstanding = Some(length);
        self.inner_id = inner_id;
        Some(request)
    }

    pub fn take_im4m_body(&mut self) -> Option<(Im4mOffer, Vec<u8>)> {
        if !self.connected {
            return None;
        }
        let body = self.im4m.take_body()?;
        self.challenge_read = challenge_digest(&body.1).map(|digest| ChallengeRead {
            offer: body.0,
            length: body.1.len(),
            digest,
        });
        Some(body)
    }

    /// Ask for the case's running version while Apple signs its IM4M
    /// challenge or while the case processes the ticket. This read-only
    /// request keeps the relayed UARP session active; the caller owns its
    /// timing and the outer message ID.
    pub fn keepalive(&mut self, outer_id: u16) -> Option<Vec<u8>> {
        if !self.connected
            || self.challenge_read.is_none()
            || !matches!(self.phase, Phase::AwaitingEcho | Phase::Serving)
            || self
                .rap_reply
                .as_ref()
                .is_some_and(|reply| !matches!(reply.phase, Phase::AwaitingEcho | Phase::Serving))
        {
            return None;
        }
        let next_id = self.inner_id.wrapping_add(1).max(1);
        let request = super::message(Sent::InformationRequest, next_id, &5u32.to_be_bytes());
        if request.len() > usize::from(self.inner_mtu) {
            return None;
        }
        self.inner_id = next_id;
        Some(wrap(&request, outer_id))
    }

    /// Withdraw this controller's incomplete parent offer. The case receives
    /// a single Rescind on its own endpoint before the local session is
    /// discarded. A staged asset must be left alone for the case to apply.
    pub fn rescind(&mut self, outer_id: u16) -> Option<Vec<u8>> {
        if !self.connected || !matches!(self.phase, Phase::AwaitingEcho | Phase::Serving) {
            return None;
        }
        let next_id = self.inner_id.wrapping_add(1).max(1);
        let request = Message::Rescind {
            asset: self.relay.asset,
        }
        .encode(next_id);
        self.inner_id = next_id;
        let frame = wrap(&request, outer_id);
        self.disconnect();
        Some(frame)
    }

    /// Offer a Rap response reconstructed from the case's complete IM4M
    /// challenge and a ticket for that exact challenge. The caller validates
    /// the Apple response and its device binding; this layer only sends the
    /// resulting bytes to the same live UARP case endpoint.
    pub fn begin_rap_reply(
        &mut self,
        challenge: Im4mOffer,
        bytes: Vec<u8>,
        outer_id: u16,
    ) -> Result<Vec<u8>, RapReplyError> {
        if !self.connected || self.im4m.pending() != Some(challenge) {
            return Err(RapReplyError::NoCurrentChallenge);
        }
        let Some(read) = self
            .challenge_read
            .as_ref()
            .filter(|read| read.offer == challenge)
        else {
            return Err(RapReplyError::NoCurrentChallenge);
        };
        if self.rap_reply.is_some() {
            return Err(RapReplyError::AlreadyStarted);
        }
        if !valid_rap_reply(&bytes) {
            return Err(RapReplyError::InvalidAsset);
        }
        if bytes.len() <= read.length
            || word(&bytes, 76) != Some(read.length as u32)
            || challenge_digest(&bytes[..read.length]) != Some(read.digest)
        {
            return Err(RapReplyError::MismatchedChallenge);
        }
        // The directions have independent asset namespaces, but keep the
        // reply distinct from the firmware asset for readable diagnostics.
        let asset: u16 = if self.relay.asset == 1 { 2 } else { 1 };
        let descriptor: [u8; 30] = [
            &b"IM4M"[..],
            &2u16.to_be_bytes(),
            &asset.to_be_bytes(),
            &bytes[12..28],
            &(bytes.len() as u32).to_be_bytes(),
            &1u16.to_be_bytes(),
        ]
        .concat()
        .try_into()
        .expect("fixed-length IM4M descriptor");
        let next_id = self.inner_id.wrapping_add(1).max(1);
        let offer = super::message(Sent::AssetAvailable, next_id, &descriptor);
        if offer.len() > usize::from(self.inner_mtu) {
            return Err(RapReplyError::InvalidMessageBudget);
        }
        self.rap_reply = Some(RapReply {
            challenge,
            descriptor,
            asset,
            served: vec![0; bytes.len().div_ceil(8)],
            served_count: 0,
            bytes,
            phase: Phase::AwaitingEcho,
        });
        self.inner_id = next_id;
        Ok(wrap(&offer, outer_id))
    }

    /// Keep a terminal result, but never carry an in-progress transfer over
    /// a reconnection, a primary switch or a timeout.
    pub fn disconnect(&mut self) {
        self.connected = false;
        self.im4m.reset();
        self.auxiliary = None;
        self.challenge_read = None;
        self.rap_reply = None;
        if matches!(self.phase, Phase::AwaitingEcho | Phase::Serving) {
            self.phase = Phase::Interrupted;
        }
    }

    /// Consume exactly one whole outer message. An offer acknowledgement
    /// echoes all offer fields. An acknowledgement alone does not mean staged.
    pub fn receive(&mut self, packet: &[u8], outer_id: u16) -> Option<Vec<u8>> {
        self.receive_checked(packet, outer_id).ok().flatten()
    }

    /// Like `receive`, but preserves a range hold if a caller restricts
    /// pre-ticket ROSE reads. The stock A3122 path allows the full payload.
    pub fn receive_checked(
        &mut self,
        packet: &[u8],
        outer_id: u16,
    ) -> Result<Option<Vec<u8>>, DeferredRange> {
        if !self.connected {
            return Ok(None);
        }
        let Some((kind, body)) = exact_message(packet) else {
            return Ok(None);
        };
        if case_route_reset(kind, body) {
            self.disconnect();
            return Ok(None);
        }
        if kind != Sent::DownstreamRelay as u16 || body.get(..2) != Some(&CASE.to_be_bytes()[..]) {
            return Ok(None);
        }
        let Some(inner) = body.get(2..) else {
            return Ok(None);
        };
        let Some((kind, fields)) = exact_message(inner) else {
            return Ok(None);
        };
        let Some(received) = Received::parse(inner) else {
            return Ok(None);
        };
        if kind == Sent::DataResponse as u16
            && self.auxiliary.as_ref().is_some_and(|auxiliary| {
                auxiliary.phase == AuxiliaryPhase::Reading
                    && fields.get(2..4) == Some(&auxiliary.offer.asset.to_be_bytes())
            })
        {
            let auxiliary = self.auxiliary.as_mut().unwrap();
            if auxiliary.receive(fields).is_err() {
                tracing::warn!(target: "calvados::rap", "A3122 auxiliary range response invalid");
                self.disconnect();
            }
            return Ok(None);
        }
        if kind == Sent::ProcessingAck as u16
            && self.auxiliary.as_ref().is_some_and(|auxiliary| {
                auxiliary.phase == AuxiliaryPhase::AwaitingAck
                    && fields.get(..2) == Some(&auxiliary.offer.asset.to_be_bytes())
            })
        {
            if fields
                != [
                    &self.auxiliary.as_ref().unwrap().offer.asset.to_be_bytes()[..],
                    &1u16.to_be_bytes(),
                ]
                .concat()
            {
                tracing::warn!(target: "calvados::rap", "A3122 auxiliary receipt confirmation invalid");
                self.disconnect();
                return Ok(None);
            }
            self.auxiliary = None;
            tracing::info!(target: "calvados::rap", "A3122 confirmed auxiliary receipt");
            return Ok(None);
        }
        let reply_id = self.inner_id.wrapping_add(1).max(1);
        let reply = match received {
            Received::OfferAck { asset }
                if self.rap_reply.as_ref().is_some_and(|rap| {
                    rap.phase == Phase::AwaitingEcho
                        && asset == rap.asset
                        && fields == rap.descriptor
                }) =>
            {
                self.rap_reply.as_mut().unwrap().phase = Phase::Serving;
                None
            }
            Received::DataRequest {
                asset,
                offset,
                length,
            } if fields.len() == 8
                && self
                    .rap_reply
                    .as_ref()
                    .is_some_and(|rap| rap.phase == Phase::Serving && rap.asset == asset) =>
            {
                let rap = self.rap_reply.as_mut().unwrap();
                let count = usize::from(length.min(self.relay.data_capacity()));
                let data = usize::try_from(offset).ok().and_then(|start| {
                    (start <= rap.bytes.len()).then(|| {
                        &rap.bytes[start..start.saturating_add(count).min(rap.bytes.len())]
                    })
                });
                let response = Message::DataResponse {
                    status: if data.is_some() {
                        0
                    } else {
                        super::UNKNOWN_ASSET
                    },
                    asset,
                    offset,
                    requested: length,
                    data: data.unwrap_or_default(),
                }
                .encode(reply_id);
                if let Some(data) = data
                    && !data.is_empty()
                {
                    rap.mark_served(offset as usize, data.len());
                }
                Some(wrap(&response, outer_id))
            }
            Received::DataRequest { asset, .. }
                if self
                    .rap_reply
                    .as_ref()
                    .is_some_and(|rap| rap.asset == asset) =>
            {
                // A request before the response offer was echoed (or after
                // its terminal result) has no active sender to answer it.
                None
            }
            Received::Processing { asset, flags }
                if fields.len() == 4
                    && self
                        .rap_reply
                        .as_ref()
                        .is_some_and(|rap| rap.asset == asset) =>
            {
                let rap = self.rap_reply.as_mut().unwrap();
                let next = match Processing::of(flags) {
                    Processing::Staged if rap.complete() => Phase::Staged,
                    Processing::Rejected(_, _) => Phase::Rejected(flags),
                    _ => {
                        self.disconnect();
                        return Ok(None);
                    }
                };
                if !matches!(rap.phase, Phase::Serving | Phase::AwaitingEcho) && rap.phase != next {
                    return Ok(None);
                }
                rap.phase = next;
                if next == Phase::Staged && self.im4m.pending() == Some(rap.challenge) {
                    self.relay.unlock_rose();
                }
                Some(wrap(
                    &Message::ProcessingAck { asset, flags }.encode(reply_id),
                    outer_id,
                ))
            }
            Received::OfferAck { .. }
                if self.phase == Phase::AwaitingEcho && fields == &self.offer[HEADER_LEN..] =>
            {
                self.phase = Phase::Serving;
                None
            }
            Received::DataRequest {
                asset,
                offset,
                length,
            } if self.phase == Phase::Serving && fields.len() == 8 => {
                let Some(reply) = self.relay.data_reply_checked(packet, reply_id, outer_id)? else {
                    return Ok(None);
                };
                if asset == self.relay.asset
                    && length != 0
                    && self
                        .relay
                        .package()
                        .read(offset, 1)
                        .is_some_and(|s| !s.is_empty())
                {
                    self.served_data = true;
                }
                Some(reply)
            }
            Received::Processing { asset, flags }
                if asset == self.relay.asset && fields.len() == 4 =>
            {
                let next = match Processing::of(flags) {
                    Processing::Staged if self.served_data && self.relay.rose_unlocked() => {
                        Phase::Staged
                    }
                    Processing::Rejected(_, _) => Phase::Rejected(flags),
                    _ => {
                        self.disconnect();
                        return Ok(None);
                    }
                };
                if !matches!(self.phase, Phase::Serving | Phase::AwaitingEcho) && self.phase != next
                {
                    return Ok(None);
                }
                self.phase = next;
                let reply = Message::ProcessingAck { asset, flags }.encode(reply_id);
                Some(wrap(&reply, outer_id))
            }
            // A fresh sync invalidates previously negotiated per-session state.
            _ if kind == Sent::Sync as u16 && fields.is_empty() => {
                self.disconnect();
                None
            }
            _ if kind == Sent::AssetAvailable as u16
                && matches!(self.phase, Phase::AwaitingEcho | Phase::Serving)
                && auxiliary_offer(fields).is_some_and(|offer| {
                    offer.asset != self.relay.asset
                        && self
                            .im4m
                            .pending()
                            .is_none_or(|challenge| challenge.asset() != offer.asset)
                        && self
                            .rap_reply
                            .as_ref()
                            .is_none_or(|rap| rap.asset != offer.asset)
                        && self.auxiliary.as_ref().is_none_or(|current| {
                            current.offer.descriptor == offer.descriptor
                                || (current.phase == AuxiliaryPhase::Reading
                                    && current.data.is_empty()
                                    && current.outstanding.is_none())
                        })
                }) =>
            {
                let offer = auxiliary_offer(fields).unwrap();
                if self
                    .auxiliary
                    .as_ref()
                    .is_none_or(|current| current.offer.descriptor != offer.descriptor)
                {
                    self.auxiliary = Some(AuxiliaryRead::new(offer));
                    tracing::info!(target: "calvados::rap", tag = offer.name(), size = offer.size, "A3122 auxiliary offer acknowledged");
                }
                Some(wrap(
                    &super::message(Sent::AssetAvailableAck, reply_id, fields),
                    outer_id,
                ))
            }
            _ => {
                let had_challenge = self.im4m.pending().is_some();
                let ack = self.im4m.receive_inner(inner, reply_id);
                if had_challenge && self.im4m.pending().is_none() {
                    self.challenge_read = None;
                    // A withdrawn challenge cannot authorize the reply we
                    // have already offered, even if an identical descriptor
                    // appears again with a fresh nonce later.
                    if self.rap_reply.is_some() && !self.relay.rose_unlocked() {
                        self.disconnect();
                    }
                }
                ack.map(|inner| wrap(&inner, outer_id))
            }
        };
        if reply.is_some() {
            self.inner_id = reply_id;
        }
        Ok(reply)
    }
}

fn word(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// Hash every immutable byte of an IM4M template. CoreUARP changes only the
/// total size and payload's data offset/size before appending Rap,Ticket.
fn challenge_digest(bytes: &[u8]) -> Option<[u8; 32]> {
    (bytes.len() >= 84).then(|| {
        let mut digest = Sha256::new();
        digest.update(&bytes[..8]);
        digest.update(&bytes[12..76]);
        digest.update(&bytes[84..]);
        digest.finalize().into()
    })
}

/// Check the complete personalization profile before opening a case relay.
/// Unknown signing domains or additional personalized components need their
/// own implementation before this controller can stage the asset.
pub fn validated_rap_range(package: &Package) -> Result<Range<u32>, CannotOffer> {
    let format =
        word(package.bytes(), 0).ok_or(CannotOffer::InvalidPackage(PackageError::TooShort))?;
    if format != 3 {
        return Err(CannotOffer::UnsupportedRapFormat(format));
    }
    let required = package
        .case_ticket_requirements()
        .map_err(CannotOffer::InvalidPackage)?;
    if required.as_slice() != [(*b"ROSE", "Rap")] {
        return Err(CannotOffer::NotRapCaseAsset);
    }
    package
        .isolated_payload(*b"ROSE")
        .ok_or(CannotOffer::NotRapCaseAsset)
}

fn valid_rap_reply(bytes: &[u8]) -> bool {
    let Some(size) = u32::try_from(bytes.len()).ok() else {
        return false;
    };
    if !(84..=MAX_IM4M_REPLY).contains(&bytes.len()) {
        return false;
    }
    let Some(asset_metadata_len) = word(bytes, 32) else {
        return false;
    };
    let Some(payload_metadata_at) = 84u32.checked_add(asset_metadata_len) else {
        return false;
    };
    let Some(payload_metadata_len) = word(bytes, 72) else {
        return false;
    };
    let Some(data_at) = payload_metadata_at.checked_add(payload_metadata_len) else {
        return false;
    };
    let Some(ticket_len) = word(bytes, 80) else {
        return false;
    };
    let Some(data_end) = data_at.checked_add(ticket_len) else {
        return false;
    };
    matches!(word(bytes, 0), Some(2 | 3))
        && word(bytes, 4) == Some(44)
        && word(bytes, 8) == Some(size)
        && word(bytes, 36) == Some(44)
        && word(bytes, 40) == Some(40)
        && word(bytes, 44) == Some(40)
        && bytes.get(48..52) == Some(&b"IM4M"[..])
        && (word(bytes, 28) == Some(84) || (asset_metadata_len == 0 && word(bytes, 28) == Some(0)))
        && word(bytes, 68) == Some(payload_metadata_at)
        && word(bytes, 76) == Some(data_at)
        && ticket_len > 0
        && data_end == size
}

// A new announcement, a removal, or a fresh sync on the parent invalidates
// the previous route, even when the numeric endpoint or asset ID is reused.
fn case_route_reset(kind: u16, fields: &[u8]) -> bool {
    (kind == Sent::Sync as u16 && fields.is_empty())
        || ((kind == ReceivedType::DownstreamAdded as u16 || kind == 0x19)
            && fields == CASE.to_be_bytes())
}

fn wrap(inner: &[u8], outer_id: u16) -> Vec<u8> {
    Message::Relay {
        downstream: CASE,
        message: inner,
    }
    .encode(outer_id)
}

fn exact_message(packet: &[u8]) -> Option<(u16, &[u8])> {
    let (kind, body) = super::split(packet)?;
    (HEADER_LEN + body.len() == packet.len()).then_some((kind, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::superbinary::tests::{package, package_bytes_with_payload};
    use sha2::Sha256;
    use std::io::{Cursor, Read};

    fn signed_rose_package() -> (Arc<Package>, Range<u32>, Vec<u8>) {
        let rose = (0..400).map(|i| (i % 251) as u8).collect::<Vec<_>>();
        let mut bytes = package_bytes_with_payload(b"ROSE", &rose, b"ftab");
        let metadata_start = bytes.len() as u32;
        for (tag, value) in [
            (0x88b2_9100u32, &1u32.to_be_bytes()[..]),
            (0x88b2_9103u32, &b"Rap"[..]),
        ] {
            bytes.extend_from_slice(&tag.to_be_bytes());
            bytes.extend_from_slice(&(value.len() as u32).to_be_bytes());
            bytes.extend_from_slice(value);
        }
        let metadata_len = bytes.len() as u32 - metadata_start;
        let total = bytes.len() as u32;
        bytes[8..12].copy_from_slice(&total.to_be_bytes());
        bytes[68..72].copy_from_slice(&metadata_start.to_be_bytes());
        bytes[72..76].copy_from_slice(&metadata_len.to_be_bytes());
        let package = Arc::new(Package::parse(bytes).unwrap());
        let range = validated_rap_range(&package).unwrap();
        assert_eq!(package.read(range.start, 206), Some(&rose[..206]));
        (package, range, rose)
    }

    #[test]
    fn rap_preflight_requires_the_format_supported_by_the_signer() {
        let (stock, original, _) = signed_rose_package();
        for format in 0..=4u32 {
            let mut bytes = stock.bytes().to_vec();
            bytes[..4].copy_from_slice(&format.to_be_bytes());
            let package = Package::parse(bytes).unwrap();
            let range = validated_rap_range(&package);
            if format == 3 {
                assert_eq!(range.unwrap(), original);
            } else {
                assert!(
                    matches!(range, Err(CannotOffer::UnsupportedRapFormat(found)) if found == format)
                );
            }
        }
    }

    #[test]
    fn preflight_refuses_an_unknown_personalization_domain() {
        let (stock, original, _) = signed_rose_package();
        assert_eq!(validated_rap_range(&stock).unwrap(), original);
        let mut bytes = stock.bytes().to_vec();
        // Keep the flag, payload and lengths; change only the signing domain.
        let prefix = bytes.strip_suffix(b"Rap").unwrap().len();
        bytes[prefix..].copy_from_slice(b"New");
        let unknown = Package::parse(bytes).unwrap();
        assert!(matches!(
            validated_rap_range(&unknown),
            Err(CannotOffer::NotRapCaseAsset)
        ));
    }

    #[test]
    fn stock_rose_is_located_by_tag_and_declared_range() {
        let (stock, original, data) = signed_rose_package();
        let mut bytes = stock.bytes().to_vec();
        // Keep all payload bytes, but move both the data and the descriptor table.
        let moved = bytes.len() as u32;
        bytes.extend_from_slice(&data);
        let table = bytes.len();
        let mut headers = bytes[44..124].to_vec();
        headers[32..36].copy_from_slice(&moved.to_be_bytes());
        headers.rotate_left(40);
        bytes.extend_from_slice(&headers);
        let total = bytes.len() as u32;
        bytes[8..12].copy_from_slice(&total.to_be_bytes());
        bytes[36..40].copy_from_slice(&(table as u32).to_be_bytes());
        let parse = |bytes| {
            Package::parse(bytes)
                .ok()
                .and_then(|p| validated_rap_range(&p).ok())
        };
        assert_ne!(original.start, moved);
        assert_eq!(parse(bytes.clone()), Some(moved..moved + data.len() as u32));

        // A new component or an unreadable descriptor cannot stand in for ROSE.
        let mut unknown = bytes.clone();
        unknown[table + 44..table + 48].copy_from_slice(b"NEXT");
        assert_eq!(parse(unknown), None);
        let mut short = bytes.clone();
        short[table + 40..table + 44].copy_from_slice(&32u32.to_be_bytes());
        assert_eq!(parse(short), None);
        let mut overlapping = bytes.clone();
        let ftab_start = overlapping[table + 32..table + 36].to_vec();
        overlapping[table + 72..table + 76].copy_from_slice(&ftab_start);
        assert_eq!(parse(overlapping), None);
        let mut empty = bytes.clone();
        empty[table + 76..table + 80].fill(0);
        assert_eq!(parse(empty), None);

        bytes.extend_from_slice(&headers[40..80]);
        let total = bytes.len() as u32;
        bytes[8..12].copy_from_slice(&total.to_be_bytes());
        bytes[40..44].copy_from_slice(&120u32.to_be_bytes());
        assert_eq!(parse(bytes), None);
    }

    fn rap_reply_asset(ticket: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0; 84 + ticket.len()];
        for (at, word) in [
            (0, 3u32),
            (4, 44),
            (8, bytes.len() as u32),
            (36, 44),
            (40, 40),
            (44, 40),
            (68, 84),
            (76, 84),
            (80, ticket.len() as u32),
        ] {
            bytes[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
        bytes[48..52].copy_from_slice(b"IM4M");
        bytes[84..].copy_from_slice(ticket);
        bytes
    }

    fn rap_reply_asset_v2() -> Vec<u8> {
        // The observed A3122 challenge has 10 bytes of asset metadata and
        // 610 bytes of payload metadata, with no ticket in the request.
        let mut bytes = rap_reply_asset(&[]);
        bytes.resize(704, 0);
        for (at, word) in [
            (0, 2u32),
            (8, 704),
            (28, 84),
            (32, 10),
            (68, 94),
            (72, 610),
            (76, 0),
        ] {
            bytes[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
        bytes
    }

    fn append_rap_ticket(mut challenge: Vec<u8>, ticket: &[u8]) -> Vec<u8> {
        let start = challenge.len() as u32;
        challenge[8..12].copy_from_slice(&(start + ticket.len() as u32).to_be_bytes());
        challenge[76..80].copy_from_slice(&start.to_be_bytes());
        challenge[80..84].copy_from_slice(&(ticket.len() as u32).to_be_bytes());
        challenge.extend_from_slice(ticket);
        challenge
    }

    fn pull(asset: u16, offset: u32, length: u16) -> Vec<u8> {
        packet(
            6,
            &[
                &asset.to_be_bytes()[..],
                &offset.to_be_bytes(),
                &length.to_be_bytes(),
            ]
            .concat(),
        )
    }

    fn read_challenge(tx: &mut CaseTransfer<'_>, asset: u16) -> (Im4mOffer, Vec<u8>) {
        read_challenge_body(tx, asset, rap_reply_asset(&[]))
    }

    fn read_challenge_body(
        tx: &mut CaseTransfer<'_>,
        asset: u16,
        body: Vec<u8>,
    ) -> (Im4mOffer, Vec<u8>) {
        let mut descriptor = im4m_descriptor(asset);
        descriptor[24..28].copy_from_slice(&(body.len() as u32).to_be_bytes());
        let offer = packet(5, &descriptor);
        let challenge = Im4mOffer::parse_inner(&offer).unwrap();
        assert!(tx.receive(&wrap(&offer, 9), 10).is_some());
        while let Some(request) = tx.request_im4m_range(11).unwrap() {
            let Some(Received::Relayed {
                downstream: CASE,
                message,
            }) = Received::parse(&request)
            else {
                panic!("expected relayed challenge range")
            };
            let Some(Received::DataRequest {
                asset: requested,
                offset,
                length,
            }) = Received::parse(message)
            else {
                panic!("expected challenge range")
            };
            assert_eq!(requested, asset);
            let start = offset as usize;
            let end = start + length as usize;
            let response = Message::DataResponse {
                status: 0,
                asset,
                offset,
                requested: length,
                data: &body[start..end],
            }
            .encode(15);
            assert!(tx.receive(&wrap(&response, 16), 17).is_none());
        }
        assert_eq!(tx.take_im4m_body(), Some((challenge, body.clone())));
        (challenge, body)
    }

    fn packet(kind: u16, fields: &[u8]) -> Vec<u8> {
        packet_with_id(kind, fields, 1)
    }

    fn packet_with_id(kind: u16, fields: &[u8], id: u16) -> Vec<u8> {
        let header = [kind, fields.len() as u16, id]
            .map(u16::to_be_bytes)
            .concat();
        [header, fields.to_vec()].concat()
    }

    fn im4m_descriptor(asset: u16) -> Vec<u8> {
        [
            &b"IM4M"[..],
            &2u16.to_be_bytes(),
            &asset.to_be_bytes(),
            &[0xa5; 16],
            &256u32.to_be_bytes(),
            &1u16.to_be_bytes(),
        ]
        .concat()
    }

    fn case_auxiliary_descriptor(
        tag: &[u8; 4],
        flags: u16,
        asset: u16,
        size: u32,
        payloads: u16,
    ) -> Vec<u8> {
        [
            &tag[..],
            &flags.to_be_bytes(),
            &asset.to_be_bytes(),
            &8u32.to_be_bytes(),
            &1u32.to_be_bytes(),
            &34u32.to_be_bytes(),
            &0u32.to_be_bytes(),
            &size.to_be_bytes(),
            &payloads.to_be_bytes(),
        ]
        .concat()
    }

    fn metrics_body(size: usize) -> Vec<u8> {
        assert!(size >= 84);
        let mut body = vec![0; size];
        for (at, value) in [
            (0, 3u32),
            (4, 44),
            (8, size as u32),
            (36, 44),
            (40, 40),
            (44, 40),
            (76, 84),
            (80, (size - 84) as u32),
        ] {
            body[at..at + 4].copy_from_slice(&value.to_be_bytes());
        }
        body[48..52].copy_from_slice(b"MTIC");
        body
    }

    fn drain_auxiliary(tx: &mut CaseTransfer<'_>, body: &[u8]) {
        let mut expected = 0;
        while expected < body.len() {
            assert!(tx.auxiliary_ready());
            let request = tx.next_auxiliary_message(200).unwrap();
            let (kind, relay) = exact_message(&request).unwrap();
            assert_eq!(kind, Sent::DownstreamRelay as u16);
            assert_eq!(relay[..2], CASE.to_be_bytes());
            let (kind, fields) = exact_message(&relay[2..]).unwrap();
            assert_eq!(kind, Sent::DataRequest as u16);
            let asset = u16::from_be_bytes(fields[..2].try_into().unwrap());
            let offset = u32::from_be_bytes(fields[2..6].try_into().unwrap());
            let length = u16::from_be_bytes(fields[6..8].try_into().unwrap());
            assert_eq!(asset, 1);
            assert_eq!(offset as usize, expected);
            assert!((1..=224).contains(&length));
            assert!(!tx.auxiliary_ready(), "one outstanding request at a time");
            // The case may return fewer bytes than the host requested.
            let end = expected + usize::from(length).min(206);
            let response = Message::DataResponse {
                status: 0,
                asset,
                offset,
                requested: length,
                data: &body[expected..end],
            }
            .encode(300);
            assert!(tx.receive(&wrap(&response, 201), 202).is_none());
            expected = end;
        }
        assert!(tx.auxiliary_ready());
        assert!(tx.auxiliary.as_ref().unwrap().data.is_empty());
        let confirmation = tx.next_auxiliary_message(203).unwrap();
        let (_, relay) = exact_message(&confirmation).unwrap();
        let (kind, fields) = exact_message(&relay[2..]).unwrap();
        assert_eq!(kind, Sent::Processing as u16);
        assert_eq!(fields, [0, 1, 0, 1]);
        assert!(!tx.auxiliary_ready());
        assert!(
            tx.receive(&wrap(&packet(0x0f, &[0, 1, 0, 1]), 204), 205)
                .is_none()
        );
        assert!(tx.auxiliary.is_none(), "IM4M may reuse this asset ID");
    }

    #[test]
    fn case_auxiliary_assets_are_read_and_confirmed_before_or_after_stock_ack() {
        for (tag, flags, body) in [
            (*b"MTIC", 0x000a, metrics_body(308)),
            (*b"CRSH", 0x008a, vec![0xa5; 310]),
        ] {
            for stock_first in [false, true] {
                let (package, rose_range, rose) = signed_rose_package();
                let (mut tx, firmware_offer) =
                    CaseTransfer::offer_rap_owned(package, 7, 242, 5, 100).unwrap();
                let stock_ack = packet(0x0d, &firmware_offer[8 + HEADER_LEN..]);
                if stock_first {
                    assert!(tx.receive(&wrap(&stock_ack, 11), 12).is_none());
                }
                let descriptor = case_auxiliary_descriptor(&tag, flags, 1, body.len() as u32, 1);
                let offer = packet(5, &descriptor);
                assert_eq!(
                    tx.receive(&wrap(&offer, 13), 14),
                    Some(wrap(&packet_with_id(0x0d, &descriptor, 6), 14))
                );
                drain_auxiliary(&mut tx, &body);
                if !stock_first {
                    assert!(tx.receive(&wrap(&stock_ack, 15), 16).is_none());
                }
                assert_eq!(tx.phase(), Phase::Serving);
                let expected = Message::DataResponse {
                    status: 0,
                    asset: 7,
                    offset: rose_range.start,
                    requested: 206,
                    data: &rose[..206],
                }
                .encode(tx.inner_id.wrapping_add(1).max(1));
                assert_eq!(
                    tx.receive(&wrap(&pull(7, rose_range.start, 206), 17), 18),
                    Some(wrap(&expected, 18))
                );
                // A later dynamic challenge can reuse the same case-owned ID.
                read_challenge_body(&mut tx, 1, rap_reply_asset(&[]));
            }
        }
    }

    #[test]
    fn malformed_auxiliary_data_never_receives_success_confirmation() {
        let (package, _, _) = signed_rose_package();
        let (mut tx, _) = CaseTransfer::offer_rap_owned(package, 7, 242, 5, 100).unwrap();
        let descriptor = case_auxiliary_descriptor(b"MTIC", 0x000a, 1, 124, 1);
        assert!(tx.receive(&wrap(&packet(5, &descriptor), 11), 12).is_some());
        assert!(tx.next_auxiliary_message(13).is_some());
        let wrong_echo = Message::DataResponse {
            status: 0,
            asset: 1,
            offset: 0,
            requested: 123,
            data: &metrics_body(123),
        }
        .encode(14);
        assert!(tx.receive(&wrap(&wrong_echo, 15), 16).is_none());
        assert_eq!(tx.phase(), Phase::Interrupted);
        assert!(!tx.auxiliary_ready());

        let (package, _, _) = signed_rose_package();
        let (mut tx, _) = CaseTransfer::offer_rap_owned(package, 7, 242, 5, 100).unwrap();
        assert!(tx.receive(&wrap(&packet(5, &descriptor), 11), 12).is_some());
        assert!(tx.next_auxiliary_message(13).is_some());
        let invalid_body = vec![0; 124];
        let response = Message::DataResponse {
            status: 0,
            asset: 1,
            offset: 0,
            requested: 124,
            data: &invalid_body,
        }
        .encode(14);
        assert!(tx.receive(&wrap(&response, 15), 16).is_none());
        assert_eq!(tx.phase(), Phase::Interrupted);
    }

    #[test]
    fn im4m_reusing_auxiliary_id_waits_for_receipt_ack() {
        let body = metrics_body(124);
        let (package, _, _) = signed_rose_package();
        let (mut tx, _) = CaseTransfer::offer_rap_owned(package, 7, 242, 5, 100).unwrap();
        let auxiliary = case_auxiliary_descriptor(b"MTIC", 0x000a, 1, body.len() as u32, 1);
        assert!(tx.receive(&wrap(&packet(5, &auxiliary), 11), 12).is_some());
        let mut im4m = im4m_descriptor(1);
        im4m[24..28].copy_from_slice(&84u32.to_be_bytes());
        assert!(tx.receive(&wrap(&packet(5, &im4m), 13), 14).is_some());
        let before = tx.inner_id;
        assert_eq!(tx.request_im4m_range(15), Ok(None));
        assert_eq!(tx.inner_id, before);
        drain_auxiliary(&mut tx, &body);
        assert!(tx.request_im4m_range(16).unwrap().is_some());
    }

    #[test]
    fn auxiliary_size_and_processing_ack_are_checked() {
        for (tag, flags) in [(b"MTIC", 0x000a), (b"CRSH", 0x008a)] {
            let (package, _, _) = signed_rose_package();
            let (mut tx, _) = CaseTransfer::offer_rap_owned(package, 7, 242, 5, 100).unwrap();
            let oversized = case_auxiliary_descriptor(tag, flags, 1, MAX_AUXILIARY_SIZE + 1, 1);
            assert!(tx.receive(&wrap(&packet(5, &oversized), 11), 12).is_none());
            assert_eq!(tx.inner_id, 5);
            assert!(!tx.auxiliary_ready());
        }

        let body = metrics_body(124);
        let descriptor = case_auxiliary_descriptor(b"MTIC", 0x000a, 1, body.len() as u32, 1);
        let (package, _, _) = signed_rose_package();
        let (mut tx, _) = CaseTransfer::offer_rap_owned(package, 7, 242, 5, 100).unwrap();
        assert!(tx.receive(&wrap(&packet(5, &descriptor), 11), 12).is_some());
        assert!(tx.next_auxiliary_message(13).is_some());
        let response = Message::DataResponse {
            status: 0,
            asset: 1,
            offset: 0,
            requested: 124,
            data: &body,
        }
        .encode(14);
        assert!(tx.receive(&wrap(&response, 15), 16).is_none());
        let processing = tx.next_auxiliary_message(17).unwrap();
        let (_, relay) = exact_message(&processing).unwrap();
        assert_eq!(
            exact_message(&relay[2..]).unwrap(),
            (Sent::Processing as u16, &[0, 1, 0, 1][..])
        );
        assert!(
            tx.receive(&wrap(&packet(0x0f, &[0, 1, 0, 2]), 18), 19)
                .is_none()
        );
        assert_eq!(tx.phase(), Phase::Interrupted);
    }

    #[test]
    fn case_auxiliary_offer_echo_keeps_stock_reply_available() {
        for descriptor in [
            case_auxiliary_descriptor(b"MTIC", 0x000a, 1, 7573, 6),
            case_auxiliary_descriptor(b"CRSH", 0x008a, 1, 8308, 1),
        ] {
            let (package, rose_range, rose) = signed_rose_package();
            let (mut tx, firmware_offer) =
                CaseTransfer::offer_rap_owned(package, 7, 242, 5, 100).unwrap();
            let auxiliary_offer = packet_with_id(5, &descriptor, 4);
            assert_eq!(
                tx.receive(&wrap(&auxiliary_offer, 951), 101),
                Some(wrap(&packet_with_id(0x0d, &descriptor, 6), 101))
            );
            assert!(tx.im4m.pending().is_none());
            // This unit test checks the echo independently of the caller's
            // separate read request.
            assert_eq!(
                tx.receive(&wrap(&auxiliary_offer, 952), 102),
                Some(wrap(&packet_with_id(0x0d, &descriptor, 7), 102))
            );
            let firmware_echo = packet_with_id(0x0d, &firmware_offer[8 + HEADER_LEN..], 6);
            assert!(tx.receive(&wrap(&firmware_echo, 953), 103).is_none());
            assert_eq!(tx.phase(), Phase::Serving);
            let request = wrap(&pull(7, rose_range.start, 206), 954);
            let expected = Message::DataResponse {
                status: 0,
                asset: 7,
                offset: rose_range.start,
                requested: 206,
                data: &rose[..206],
            }
            .encode(8);
            assert_eq!(
                tx.receive_checked(&request, 104).unwrap(),
                Some(wrap(&expected, 104))
            );
        }
    }

    #[test]
    fn successive_unstarted_auxiliary_offers_leave_stock_phase_unchanged() {
        let (package, rose_range, rose) = signed_rose_package();
        let (mut tx, firmware_offer) =
            CaseTransfer::offer_rap_owned(package, 7, 242, 5, 100).unwrap();
        for (index, descriptor) in [
            case_auxiliary_descriptor(b"MTIC", 0x000a, 1, 7573, 6),
            case_auxiliary_descriptor(b"CRSH", 0x008a, 1, 8308, 1),
        ]
        .into_iter()
        .enumerate()
        {
            let reply_id = 6 + index as u16;
            let outer_id = 101 + index as u16;
            let offer = packet_with_id(5, &descriptor, 4 + index as u16);
            assert_eq!(
                tx.receive(&wrap(&offer, 951 + index as u16), outer_id),
                Some(wrap(&packet_with_id(0x0d, &descriptor, reply_id), outer_id))
            );
        }
        assert!(tx.im4m.pending().is_none());
        let firmware_echo = packet_with_id(0x0d, &firmware_offer[8 + HEADER_LEN..], 6);
        assert!(tx.receive(&wrap(&firmware_echo, 953), 103).is_none());
        assert_eq!(tx.phase(), Phase::Serving);
        let request = wrap(&pull(7, rose_range.start, 206), 954);
        let expected = Message::DataResponse {
            status: 0,
            asset: 7,
            offset: rose_range.start,
            requested: 206,
            data: &rose[..206],
        }
        .encode(8);
        assert_eq!(
            tx.receive_checked(&request, 104).unwrap(),
            Some(wrap(&expected, 104))
        );
    }

    #[test]
    fn malformed_or_colliding_auxiliary_offer_does_not_consume_a_case_message_id() {
        let (package, _, _) = signed_rose_package();
        let (mut tx, _) = CaseTransfer::offer_rap_owned(package, 7, 242, 5, 100).unwrap();
        let valid = case_auxiliary_descriptor(b"MTIC", 0x000a, 1, 7573, 6);
        for invalid in [
            case_auxiliary_descriptor(b"CRSH", 0x008a, 1, 8308, 2),
            case_auxiliary_descriptor(b"CRSH", 0x000a, 1, 8308, 1),
            {
                let mut offer = valid.clone();
                offer[..4].copy_from_slice(b"CRSH");
                offer
            },
            {
                let mut offer = valid.clone();
                offer[4..6].copy_from_slice(&1u16.to_be_bytes());
                offer
            },
            {
                let mut offer = valid.clone();
                offer[6..8].fill(0);
                offer
            },
            {
                let mut offer = valid.clone();
                offer[6..8].copy_from_slice(&7u16.to_be_bytes());
                offer
            },
            {
                let mut offer = valid.clone();
                offer[24..28].fill(0);
                offer
            },
            {
                let mut offer = valid.clone();
                offer[28..30].fill(0);
                offer
            },
            valid[..29].to_vec(),
        ] {
            assert!(tx.receive(&wrap(&packet(5, &invalid), 951), 101).is_none());
            assert_eq!(tx.inner_id, 5);
        }
        let challenge = packet(5, &im4m_descriptor(3));
        assert!(tx.receive(&wrap(&challenge, 952), 102).is_some());
        let id_after_challenge = tx.inner_id;
        assert!(
            tx.receive(
                &wrap(
                    &packet(5, &case_auxiliary_descriptor(b"MTIC", 0x000a, 3, 7573, 6)),
                    953
                ),
                103
            )
            .is_none()
        );
        assert_eq!(tx.inner_id, id_after_challenge);
        assert_eq!(tx.im4m.pending().map(|offer| offer.asset()), Some(3));
    }

    #[test]
    fn signing_keepalive_uses_the_case_sequence_until_ticket_completion() {
        let (package, _, _) = signed_rose_package();
        let (mut tx, firmware_offer) =
            CaseTransfer::offer_rap_owned(package, 7, 242, 40, 100).unwrap();
        assert!(tx.keepalive(101).is_none(), "no challenge yet");
        let echo = packet(0x0d, &firmware_offer[8 + HEADER_LEN..]);
        assert!(tx.receive(&wrap(&echo, 1), 102).is_none());
        let (challenge, _) = read_challenge(&mut tx, 3);

        let inner_id = tx.inner_id.wrapping_add(1).max(1);
        let request = tx.keepalive(103).unwrap();
        assert_eq!(
            request,
            wrap(&packet_with_id(3, &5u32.to_be_bytes(), inner_id), 103)
        );
        assert_eq!(tx.inner_id, inner_id);
        assert!(
            tx.keepalive(104).is_some(),
            "a second read shares the sequence"
        );

        tx.begin_rap_reply(challenge, rap_reply_asset(b"ticket"), 105)
            .unwrap();
        assert!(tx.keepalive(106).is_some(), "ticket echo may be delayed");
        tx.rap_reply.as_mut().unwrap().phase = Phase::Serving;
        assert!(
            tx.keepalive(107).is_some(),
            "ticket validation may be delayed"
        );
        tx.rap_reply.as_mut().unwrap().phase = Phase::Staged;
        assert!(tx.keepalive(108).is_none(), "ticket already staged");
        tx.rap_reply.as_mut().unwrap().phase = Phase::Rejected(2);
        assert!(tx.keepalive(109).is_none(), "ticket rejected");
        tx.rap_reply.as_mut().unwrap().phase = Phase::Serving;
        tx.phase = Phase::Rejected(2);
        assert!(tx.keepalive(110).is_none(), "parent rejected");
        tx.disconnect();
        assert!(tx.keepalive(111).is_none(), "no reads after link loss");
    }

    #[test]
    fn apply_requires_both_staged_assets_and_a_live_relay() {
        let (package, _, _) = signed_rose_package();
        let (mut tx, firmware_offer) =
            CaseTransfer::offer_rap_owned(package, 7, 242, 40, 100).unwrap();
        let mut apply = CaseApply::default();
        assert!(tx.apply_staged(&mut apply, 101).is_none());
        tx.phase = Phase::Staged;
        assert!(tx.apply_staged(&mut apply, 101).is_none(), "parent alone");
        tx.phase = Phase::AwaitingEcho;
        let echo = packet(0x0d, &firmware_offer[8 + HEADER_LEN..]);
        assert!(tx.receive(&wrap(&echo, 1), 102).is_none());
        let (challenge, _) = read_challenge(&mut tx, 3);
        tx.begin_rap_reply(challenge, rap_reply_asset(b"ticket"), 103)
            .unwrap();
        tx.rap_reply.as_mut().unwrap().phase = Phase::Staged;
        assert!(tx.apply_staged(&mut apply, 104).is_none(), "Rap alone");
        tx.phase = Phase::Staged;
        let inner_id = tx.inner_id.wrapping_add(1).max(1);
        let request = tx.apply_staged(&mut apply, 105).unwrap();
        assert_eq!(request, wrap(&Message::ApplyStaged.encode(inner_id), 105));
        assert_eq!(tx.inner_id, inner_id);
        assert!(tx.apply_staged(&mut apply, 106).is_none(), "one shot");
        tx.disconnect();
        assert!(tx.apply_staged(&mut CaseApply::default(), 107).is_none());
    }

    #[test]
    fn rescind_withdraws_only_an_incomplete_case_offer_once() {
        for acknowledged in [false, true] {
            let (package, _, _) = signed_rose_package();
            let (mut tx, firmware_offer) =
                CaseTransfer::offer_rap_owned(package, 7, 242, 40, 100).unwrap();
            if acknowledged {
                let echo = packet(0x0d, &firmware_offer[8 + HEADER_LEN..]);
                assert!(tx.receive(&wrap(&echo, 1), 101).is_none());
            }
            let inner_id = tx.inner_id.wrapping_add(1).max(1);
            let withdrawal = tx.rescind(102).unwrap();
            assert_eq!(
                withdrawal,
                wrap(&Message::Rescind { asset: 7 }.encode(inner_id), 102)
            );
            assert_eq!(tx.phase(), Phase::Interrupted);
            assert!(tx.rescind(103).is_none());
            assert!(tx.receive(&wrap(&pull(7, 0, 20), 2), 104).is_none());
        }
        let (package, _, _) = signed_rose_package();
        let (mut staged, _) = CaseTransfer::offer_rap_owned(package, 7, 242, 40, 100).unwrap();
        staged.phase = Phase::Staged;
        assert!(staged.rescind(105).is_none());
    }

    #[test]
    fn signed_case_reply_unlocks_only_after_the_matching_ticket_is_staged() {
        let (package, rose_range, rose) = signed_rose_package();
        assert!(matches!(
            CaseTransfer::offer(&package, 7, 242, 40, 100),
            Err(CannotOffer::TicketRequired(tag)) if tag == *b"ROSE"
        ));
        for (challenge_first, v2) in [(true, false), (false, false), (true, true), (false, true)] {
            let (mut tx, firmware_offer) =
                CaseTransfer::offer_rap_owned(package.clone(), 7, 242, 40, 100).unwrap();
            let body = if v2 {
                rap_reply_asset_v2()
            } else {
                rap_reply_asset(&[])
            };
            let challenge = if challenge_first {
                Some(read_challenge_body(&mut tx, 3, body.clone()).0)
            } else {
                None
            };
            let firmware_echo = packet(0x0d, &firmware_offer[8 + HEADER_LEN..]);
            assert!(tx.receive(&wrap(&firmware_echo, 1), 101).is_none());
            assert_eq!(tx.phase(), Phase::Serving);
            let prefix_request = wrap(&pull(7, rose_range.start, 206), 5);
            let expected_prefix = Message::DataResponse {
                status: 0,
                asset: 7,
                offset: rose_range.start,
                requested: 206,
                data: &rose[..206],
            }
            .encode(tx.inner_id.wrapping_add(1).max(1));
            assert_eq!(
                tx.receive_checked(&prefix_request, 102).unwrap(),
                Some(wrap(&expected_prefix, 102))
            );
            let crossing = wrap(&pull(7, rose_range.start, 207), 6);
            let full = tx.receive_checked(&crossing, 103).unwrap().unwrap();
            assert_eq!(&full[26..], &rose[..207]);
            let next = wrap(&pull(7, rose_range.start + 206, 21), 7);
            let stock = tx.receive_checked(&next, 104).unwrap().unwrap();
            assert_eq!(&stock[26..], &rose[206..227]);
            assert!(!tx.rose_unlocked());
            let challenge =
                challenge.unwrap_or_else(|| read_challenge_body(&mut tx, 3, body.clone()).0);
            let mut other = im4m_descriptor(3);
            other[9] ^= 1;
            let other = Im4mOffer::parse_inner(&packet(5, &other)).unwrap();
            assert_eq!(
                tx.begin_rap_reply(other, rap_reply_asset(b"ticket"), 105),
                Err(RapReplyError::NoCurrentChallenge)
            );

            let ticket = vec![0x6a; 409];
            let response = append_rap_ticket(body, &ticket);
            let outgoing = tx
                .begin_rap_reply(challenge, response.clone(), 106)
                .unwrap();
            assert_eq!(tx.rap_reply_phase(), Some(Phase::AwaitingEcho));
            let reply_descriptor = &outgoing[8 + HEADER_LEN..];
            assert_eq!(&reply_descriptor[..4], b"IM4M");
            assert_eq!(&reply_descriptor[6..8], &1u16.to_be_bytes());
            let reply_asset = u16::from_be_bytes([reply_descriptor[6], reply_descriptor[7]]);
            assert!(
                tx.receive(&wrap(&packet(0x0d, reply_descriptor), 12), 107)
                    .is_none()
            );
            assert_eq!(tx.rap_reply_phase(), Some(Phase::Serving));
            let stock = tx.receive_checked(&next, 108).unwrap().unwrap();
            assert_eq!(&stock[26..], &rose[206..227]);
            assert!(!tx.rose_unlocked());
            let wrong_endpoint = Message::Relay {
                downstream: CASE + 1,
                message: &pull(reply_asset, 0, 100),
            }
            .encode(2);
            assert!(tx.receive(&wrong_endpoint, 109).is_none());
            for offset in [0usize, 0]
                .into_iter()
                .chain((224..response.len()).step_by(224))
            {
                let offset = offset as u32;
                let wanted = 300;
                let request = wrap(&pull(reply_asset, offset, wanted), 13);
                let reply = tx.receive_checked(&request, 110).unwrap().unwrap();
                let end = (offset as usize + 224).min(response.len());
                let expected = Message::DataResponse {
                    status: 0,
                    asset: reply_asset,
                    offset,
                    requested: wanted,
                    data: &response[offset as usize..end],
                }
                .encode(u16::from_be_bytes([reply[12], reply[13]]));
                assert_eq!(reply, wrap(&expected, 110));
            }
            assert!(!tx.rose_unlocked());
            let ack = tx.receive(&wrap(&packet(9, &[0, reply_asset as u8, 0, 1]), 14), 111);
            assert!(ack.is_some());
            assert_eq!(tx.rap_reply_phase(), Some(Phase::Staged));
            assert!(tx.rose_unlocked());
            let rose_reply = tx.receive_checked(&next, 112).unwrap().unwrap();
            assert_eq!(&rose_reply[26..], &rose[206..227]);
            assert!(
                tx.receive(&wrap(&packet(9, &[0, 7, 0, 1]), 15), 113)
                    .is_some()
            );
            assert_eq!(tx.phase(), Phase::Staged);
        }
    }

    #[test]
    fn signed_case_refuses_stale_challenge_early_stage_and_cross_session_ticket() {
        let (package, rose, _) = signed_rose_package();
        let start = || {
            CaseTransfer::offer_rap_owned(package.clone(), 7, 242, 1, 1)
                .unwrap()
                .0
        };
        let mut tx = start();
        let (challenge, _) = read_challenge(&mut tx, 3);
        assert!(
            tx.receive(&wrap(&packet(0x0c, &3u16.to_be_bytes()), 2), 3)
                .is_some()
        );
        assert_eq!(tx.pending_im4m(), None);
        assert_eq!(
            tx.begin_rap_reply(challenge, rap_reply_asset(b"ticket"), 4),
            Err(RapReplyError::NoCurrentChallenge)
        );
        let (challenge, _) = read_challenge(&mut tx, 3);
        let response = rap_reply_asset(b"ticket");
        let outgoing = tx.begin_rap_reply(challenge, response, 5).unwrap();
        assert!(
            tx.receive(&wrap(&packet(0x0d, &outgoing[14..]), 6), 7)
                .is_none()
        );
        assert_eq!(tx.rap_reply_phase(), Some(Phase::Serving));
        // A stage report without delivery is invalid and cannot remove the
        // ROSE gate. The transport must restart on a new case session.
        assert!(tx.receive(&wrap(&packet(9, &[0, 1, 0, 1]), 8), 9).is_none());
        assert_eq!(tx.phase(), Phase::Interrupted);
        assert!(!tx.rose_unlocked());
        assert!(
            tx.receive_checked(&wrap(&pull(7, rose.start + 206, 1), 10), 11)
                .unwrap()
                .is_none()
        );
        let fresh = start();
        assert!(!fresh.rose_unlocked());
        assert_eq!(fresh.rap_reply_phase(), None);
    }

    #[test]
    fn signed_case_v2_reply_rejects_bad_layout_and_changed_challenge() {
        let (package, _, _) = signed_rose_package();
        let (mut tx, _) = CaseTransfer::offer_rap_owned(package, 7, 242, 1, 1).unwrap();
        let (challenge, body) = read_challenge_body(&mut tx, 3, rap_reply_asset_v2());
        let response = append_rap_ticket(body, b"synthetic ticket");
        for invalid in [
            {
                let mut bytes = response.clone();
                bytes[0..4].copy_from_slice(&4u32.to_be_bytes());
                bytes
            },
            {
                let mut bytes = response.clone();
                bytes[68..72].copy_from_slice(&95u32.to_be_bytes());
                bytes
            },
            {
                let mut bytes = response.clone();
                bytes[72..76].copy_from_slice(&u32::MAX.to_be_bytes());
                bytes
            },
            {
                let mut bytes = response.clone();
                bytes[76..80].copy_from_slice(&703u32.to_be_bytes());
                bytes
            },
            rap_reply_asset_v2(),
        ] {
            assert_eq!(
                tx.begin_rap_reply(challenge, invalid, 4),
                Err(RapReplyError::InvalidAsset)
            );
        }
        let mut changed = response.clone();
        changed[100] ^= 1;
        assert_eq!(
            tx.begin_rap_reply(challenge, changed, 5),
            Err(RapReplyError::MismatchedChallenge)
        );
        assert!(tx.begin_rap_reply(challenge, response, 6).is_ok());
    }

    #[test]
    #[ignore = "set A3122_IM4M_CAPTURE to the private A3122 challenge body"]
    fn observed_v2_challenge_accepts_a_synthetic_ticket_offline() {
        let path = std::env::var_os("A3122_IM4M_CAPTURE").expect("missing A3122_IM4M_CAPTURE");
        let body = std::fs::read(path).expect("read private challenge body");
        assert_eq!(body.len(), 704);
        assert_eq!(word(&body, 0), Some(2));

        let (package, _, _) = signed_rose_package();
        let (mut tx, _) = CaseTransfer::offer_rap_owned(package, 7, 242, 1, 1).unwrap();
        let (challenge, body) = read_challenge_body(&mut tx, 3, body);
        let response = append_rap_ticket(body, b"synthetic ticket");
        let offer = tx.begin_rap_reply(challenge, response.clone(), 7).unwrap();
        let descriptor = &offer[8 + HEADER_LEN..];
        let reply_asset = u16::from_be_bytes([descriptor[6], descriptor[7]]);
        assert!(tx.receive(&wrap(&packet(0x0d, descriptor), 8), 9).is_none());
        for offset in (0..response.len()).step_by(224) {
            assert!(
                tx.receive_checked(&wrap(&pull(reply_asset, offset as u32, 224), 10), 11)
                    .unwrap()
                    .is_some()
            );
        }
        assert!(
            tx.receive(&wrap(&packet(9, &[0, reply_asset as u8, 0, 1]), 12), 13)
                .is_some()
        );
        assert_eq!(tx.rap_reply_phase(), Some(Phase::Staged));
        assert!(tx.rose_unlocked());
    }

    #[test]
    fn signed_case_rejects_invalid_reply_and_withdrawal_during_delivery() {
        let (package, _, _) = signed_rose_package();
        assert!(matches!(
            CaseTransfer::offer_rap_owned(
                Arc::new(crate::superbinary::tests::package()),
                7,
                242,
                1,
                1
            ),
            Err(CannotOffer::NotRapCaseAsset)
        ));
        let (mut tx, firmware_offer) =
            CaseTransfer::offer_rap_owned(package, 7, 242, 1, 1).unwrap();
        assert!(
            tx.receive(&wrap(&packet(0x0d, &firmware_offer[14..]), 2), 3)
                .is_none()
        );
        let mut descriptor = im4m_descriptor(3);
        descriptor[24..28].copy_from_slice(&84u32.to_be_bytes());
        let challenge_offer = packet(5, &descriptor);
        let challenge = Im4mOffer::parse_inner(&challenge_offer).unwrap();
        assert!(tx.receive(&wrap(&challenge_offer, 4), 5).is_some());
        assert_eq!(
            tx.begin_rap_reply(challenge, rap_reply_asset(b"ticket"), 6),
            Err(RapReplyError::NoCurrentChallenge)
        );
        read_challenge(&mut tx, 3);
        for invalid in [
            Vec::new(),
            rap_reply_asset(&[]),
            {
                let mut bytes = rap_reply_asset(b"ticket");
                bytes[48..52].copy_from_slice(b"ROSE");
                bytes
            },
            {
                let mut bytes = rap_reply_asset(b"ticket");
                bytes[76..80].copy_from_slice(&0u32.to_be_bytes());
                bytes
            },
        ] {
            assert_eq!(
                tx.begin_rap_reply(challenge, invalid, 6),
                Err(RapReplyError::InvalidAsset)
            );
        }
        let outgoing = tx
            .begin_rap_reply(challenge, rap_reply_asset(b"ticket"), 7)
            .unwrap();
        assert_eq!(
            tx.begin_rap_reply(challenge, rap_reply_asset(b"ticket"), 8),
            Err(RapReplyError::AlreadyStarted)
        );
        assert!(tx.receive(&wrap(&pull(1, 0, 20), 9), 10).is_none());
        assert!(
            tx.receive(&wrap(&packet(0x0d, &outgoing[14..]), 11), 12)
                .is_none()
        );
        assert_eq!(tx.rap_reply_phase(), Some(Phase::Serving));
        assert!(
            tx.receive(&wrap(&packet(0x0c, &3u16.to_be_bytes()), 13), 14)
                .is_some()
        );
        assert_eq!(tx.phase(), Phase::Interrupted);
        assert!(!tx.rose_unlocked());
        assert!(tx.receive(&wrap(&pull(1, 0, 20), 15), 16).is_none());
    }

    #[test]
    #[ignore = "set A3122_9B47_ZIP to the verified original Apple case archive"]
    fn stock_9b47_serves_all_original_rose_but_requires_ticket_to_stage() {
        const ZIP_SHA256: &str = "3ad0de779ca60540795e96388d29193ff7963be3f24b832d2cb711b2a5046201";
        const PREFIX_SHA256: &str =
            "3da823b1d8e769721cb50136f0ae4710c120c5b8720ed0c03b76f9606d9c3039";
        let path = std::env::var_os("A3122_9B47_ZIP").expect("missing A3122_9B47_ZIP");
        let archive = std::fs::read(path).expect("read case archive");
        assert_eq!(hex::encode(Sha256::digest(&archive)), ZIP_SHA256);
        let mut zip = zip::ZipArchive::new(Cursor::new(archive)).unwrap();
        let mut bytes = Vec::new();
        zip.by_name("AssetData/Firmware.acsw/firmware.uarp")
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        let package = Arc::new(Package::parse(bytes).unwrap());
        assert_eq!(package.version().to_string(), "9.1.47");
        let rose = validated_rap_range(&package).unwrap();
        assert_eq!(rose.start, 15_758_161);
        assert_eq!(rose.end - rose.start, 896_868);
        let prefix = package.read(rose.start, 206).unwrap().to_vec();
        assert_eq!(hex::encode(Sha256::digest(&prefix)), PREFIX_SHA256);
        let (mut tx, offer) =
            CaseTransfer::offer_rap_owned(package.clone(), 7, 242, 40, 100).unwrap();
        assert!(
            tx.receive(&wrap(&packet(0x0d, &offer[14..]), 101), 102)
                .is_none()
        );
        assert_eq!(tx.phase(), Phase::Serving);
        for at in (rose.start..rose.end).step_by(206) {
            let count = (rose.end - at).min(206) as u16;
            let response = tx
                .receive_checked(&wrap(&pull(7, at, 206), 103), 104)
                .unwrap()
                .unwrap();
            assert_eq!(
                &response[26..],
                package.read(at, count).unwrap(),
                "stock ROSE range starting at {at}"
            );
        }
        assert!(!tx.rose_unlocked(), "stock bytes are not a Rap ticket");
        assert!(
            tx.receive(&wrap(&packet(9, &[0, 7, 0, 1]), 105), 106)
                .is_none(),
            "do not acknowledge parent staging without a staged Rap ticket"
        );
        assert_eq!(tx.phase(), Phase::Interrupted);
    }

    #[test]
    fn case_can_offer_im4m_without_a_firmware_transfer() {
        let fields = im4m_descriptor(3);
        let offer = packet(5, &fields);
        let mut rx = Im4mReceiver::default();
        assert_eq!(
            rx.receive_inner(&offer, 17),
            Some(packet_with_id(0x0d, &fields, 17))
        );
        assert_eq!(rx.pending(), Im4mOffer::parse_inner(&offer));
        assert!(rx.receive_inner(&packet(0, &[]), 18).is_none());
        assert_eq!(rx.pending(), None);
    }

    #[test]
    fn im4m_offer_is_independent_of_the_rose_prefix_and_firmware_phase() {
        #[derive(Clone, Copy)]
        enum Step {
            Echo,
            Im4m,
            Prefix,
            Stage,
        }
        use Step::*;

        let rose: Vec<u8> = (0..=255).collect();
        let image = Package::parse(package_bytes_with_payload(b"ROSE", &rose, b"ftab")).unwrap();
        let offset = image
            .bytes()
            .windows(rose.len())
            .position(|w| w == rose)
            .unwrap() as u32;
        // The case and host deliberately choose the same asset ID.
        let asset = 7u16;
        let descriptor = im4m_descriptor(asset);
        let offer = packet(5, &descriptor);
        let parsed = Im4mOffer::parse_inner(&offer).unwrap();
        assert_eq!((parsed.asset(), parsed.length()), (asset, 256));

        for steps in [
            [Im4m, Echo, Prefix, Stage],
            [Echo, Im4m, Prefix, Stage],
            [Echo, Prefix, Im4m, Stage],
            [Echo, Prefix, Stage, Im4m],
        ] {
            let (mut tx, fw_offer) = CaseTransfer::offer(&image, asset, 242, 40, 100).unwrap();
            let mut next_inner = 41;
            for (step, outer_id) in steps.into_iter().zip(101..) {
                match step {
                    Echo => {
                        let echo = packet(0x0d, &fw_offer[8 + HEADER_LEN..]);
                        assert!(tx.receive(&wrap(&echo, 3), outer_id).is_none());
                        assert_eq!(tx.phase(), Phase::Serving);
                    }
                    Im4m => {
                        let phase = tx.phase();
                        assert_eq!(
                            tx.receive(&wrap(&offer, 9), outer_id),
                            Some(wrap(
                                &packet_with_id(0x0d, &descriptor, next_inner),
                                outer_id
                            ))
                        );
                        next_inner += 1;
                        assert_eq!(tx.pending_im4m(), Some(parsed));
                        let body = (0..=255).rev().collect::<Vec<u8>>();
                        let mut offset = 0;
                        while let Some(pull) = tx.request_im4m_range(outer_id + 100).unwrap() {
                            let Received::Relayed {
                                downstream: CASE,
                                message,
                            } = Received::parse(&pull).unwrap()
                            else {
                                panic!("expected case relay")
                            };
                            let Some(Received::DataRequest {
                                asset: req_asset,
                                offset: start,
                                length,
                            }) = Received::parse(message)
                            else {
                                panic!("expected range request")
                            };
                            assert_eq!((req_asset, start as usize), (asset, offset));
                            assert_eq!(&message[4..6], &next_inner.to_be_bytes());
                            next_inner += 1;
                            let end = offset + usize::from(length);
                            let reply = Message::DataResponse {
                                status: 0,
                                asset,
                                offset: start,
                                requested: length,
                                data: &body[offset..end],
                            };
                            assert!(
                                tx.receive(&wrap(&reply.encode(22), 6), outer_id + 101)
                                    .is_none()
                            );
                            offset = end;
                        }
                        assert_eq!(tx.take_im4m_body(), Some((parsed, body)));
                        assert!(tx.take_im4m_body().is_none());
                        assert_eq!(tx.phase(), phase);
                    }
                    Prefix => {
                        let request = [
                            &asset.to_be_bytes()[..],
                            &offset.to_be_bytes(),
                            &206u16.to_be_bytes(),
                        ]
                        .concat();
                        let reply = Message::DataResponse {
                            status: 0,
                            asset,
                            offset,
                            requested: 206,
                            data: &rose[..206],
                        };
                        assert_eq!(
                            tx.receive(&wrap(&packet(6, &request), 4), outer_id),
                            Some(wrap(&reply.encode(next_inner), outer_id))
                        );
                        next_inner += 1;
                    }
                    Stage => {
                        assert!(
                            tx.receive(&wrap(&packet(9, &[0, 7, 0, 1]), 5), outer_id)
                                .is_some()
                        );
                        next_inner += 1;
                        assert_eq!(tx.phase(), Phase::Staged);
                    }
                }
            }
            assert_eq!(tx.pending_im4m(), Some(parsed));
            assert_eq!(tx.phase(), Phase::Staged);
        }
    }

    #[test]
    fn only_a_complete_case_offer_can_create_a_pending_descriptor() {
        let image = package();
        let (mut tx, _) = CaseTransfer::offer(&image, 7, 242, 1, 1).unwrap();
        let fields = im4m_descriptor(3);
        let inner = packet(5, &fields);
        let mut trailing = inner.clone();
        trailing.push(0);
        for malformed in [
            packet(0x0d, &fields),
            packet(5, &fields[..29]),
            trailing,
            packet(5, &[fields.as_slice(), &[0]].concat()),
            inner[..inner.len() - 1].to_vec(),
        ] {
            assert!(Im4mOffer::parse_inner(&malformed).is_none());
            assert!(tx.receive(&wrap(&malformed, 1), 2).is_none());
        }
        for (start, value) in [
            (0, &b"CRSH"[..]),
            (4, &[0, 1]),
            (24, &[0; 4]),
            (28, &[0, 2]),
        ] {
            let mut bad = fields.clone();
            bad[start..start + value.len()].copy_from_slice(value);
            assert!(tx.receive(&wrap(&packet(5, &bad), 1), 2).is_none());
        }
        let wrong_route = Message::Relay {
            downstream: CASE + 1,
            message: &inner,
        }
        .encode(1);
        assert!(tx.receive(&wrong_route, 2).is_none());
        assert!(tx.receive(&inner, 2).is_none());
        assert_eq!(tx.pending_im4m(), None);
        assert_eq!(tx.phase(), Phase::AwaitingEcho);
    }

    #[test]
    fn pending_offers_are_reacknowledged_but_never_replaced_in_place() {
        let image = package();
        let (mut tx, _) = CaseTransfer::offer(&image, 3, 242, u16::MAX, 1).unwrap();
        let descriptor = im4m_descriptor(3);
        let offer = packet(5, &descriptor);
        let parsed = Im4mOffer::parse_inner(&offer).unwrap();
        for id in 1..=2 {
            assert_eq!(
                tx.receive(&wrap(&offer, 9), 12),
                Some(wrap(&packet_with_id(0x0d, &descriptor, id), 12))
            );
        }
        let mut conflict = descriptor.clone();
        conflict[9] ^= 1;
        let newer = packet(5, &im4m_descriptor(4));
        for inner in [
            packet(5, &conflict),
            newer.clone(),
            packet(0x0c, &[4]),
            packet(0x0c, &[0, 4]),
        ] {
            assert!(tx.receive(&wrap(&inner, 1), 13).is_none());
            assert_eq!(tx.pending_im4m(), Some(parsed));
        }
        assert_eq!(
            tx.receive(&wrap(&packet(0x0c, &[0, 3]), 1), 14),
            Some(wrap(&packet_with_id(0x10, &[0, 3], 3), 14))
        );
        assert_eq!(tx.pending_im4m(), None);
        assert!(tx.receive(&wrap(&newer, 1), 15).is_some());
        assert_eq!(tx.pending_im4m().unwrap().asset(), 4);
        assert_eq!(tx.phase(), Phase::AwaitingEcho);
        tx.disconnect();
        assert_eq!(tx.pending_im4m(), None);
        assert!(tx.receive(&wrap(&offer, 1), 16).is_none());
    }

    #[test]
    fn scoped_withdrawals_reacknowledge_a_retry_without_dropping_a_new_offer() {
        let offer = packet(5, &im4m_descriptor(3));
        for asset in [3u16, u16::MAX] {
            let fields = asset.to_be_bytes();
            let withdrawal = packet_with_id(0x0c, &fields, 8);
            let fresh = packet_with_id(0x0c, &fields, 10);
            let mut rx = Im4mReceiver::default();
            assert!(rx.receive_inner(&withdrawal, 50).is_none());
            assert!(rx.receive_inner(&offer, 50).is_some());
            // This ID might belong to another diagnostic on the same endpoint.
            assert!(rx.receive_inner(&packet(0x0c, &[0, 4]), 51).is_none());
            for id in 51..=52 {
                assert_eq!(
                    rx.receive_inner(&withdrawal, id),
                    Some(packet_with_id(0x10, &fields, id))
                );
                assert_eq!(rx.pending(), None);
            }
            assert!(rx.receive_inner(&fresh, 53).is_none());
            assert!(rx.receive_inner(&offer, 53).is_some());
            assert_eq!(
                rx.receive_inner(&withdrawal, 54),
                Some(packet_with_id(0x10, &fields, 54))
            );
            assert_eq!(rx.pending().unwrap().asset(), 3);
            assert_eq!(
                rx.receive_inner(&fresh, 55),
                Some(packet_with_id(0x10, &fields, 55))
            );
            assert_eq!(rx.pending(), None);
            rx.reset();
            assert!(rx.receive_inner(&fresh, 56).is_none());
        }
    }

    #[test]
    fn only_a_matching_echo_enables_pulls_and_only_processing_confirms_staging() {
        let image = package();
        let (mut tx, offer) = CaseTransfer::offer(&image, 7, 242, u16::MAX, 15).unwrap();
        let mut echo = offer[8..].to_vec();
        echo[..2].copy_from_slice(&0x0du16.to_be_bytes());
        let request = wrap(&packet(6, &[0, 7, 0, 0, 0, 0, 0, 3]), 17);
        let staged = wrap(&packet(9, &[0, 7, 0, 1]), 20);
        assert!(tx.receive(&request, 16).is_none());
        let mut wrong = echo.clone();
        wrong[15] ^= 1;
        tx.receive(&wrap(&wrong, 1), 16);
        assert_eq!(tx.phase(), Phase::AwaitingEcho);
        assert!(tx.receive(&wrap(&echo, 2), 16).is_none());
        assert_eq!(tx.phase(), Phase::Serving);
        let mut trailing = request.clone();
        trailing.push(0);
        assert!(tx.receive(&trailing, 16).is_none());
        let reply = tx.receive(&request, 16).unwrap();
        assert_eq!(&reply[12..14], &1u16.to_be_bytes());
        assert_eq!(&reply[26..], &image.bytes()[..3]);
        assert_eq!(&tx.receive(&request, 17).unwrap()[26..], &reply[26..]);
        assert!(tx.receive(&staged, 18).is_some());
        assert_eq!(tx.phase(), Phase::Staged);
        assert!(tx.receive(&request, 19).is_none());
        assert!(tx.receive(&staged, 20).is_some());
        tx.disconnect();
        assert_eq!(tx.phase(), Phase::Staged);
        assert!(tx.receive(&staged, 21).is_none());
    }

    #[test]
    fn refusal_and_loss_are_terminal() {
        let image = package();
        let start = || CaseTransfer::offer(&image, 7, 242, 4, 17).unwrap().0;
        let mut tx = start();
        let denied = wrap(&packet(9, &[0, 7, 2, 2]), 1);
        assert!(tx.receive(&denied, 18).is_some());
        assert_eq!(tx.phase(), Phase::Rejected(0x0202));
        tx.disconnect();
        assert_eq!(tx.phase(), Phase::Rejected(0x0202));
        for cause in [
            packet(0x19, &CASE.to_be_bytes()),
            packet(0x17, &CASE.to_be_bytes()),
            packet(0, &[]),
            wrap(&packet(0, &[]), 4),
        ] {
            let mut tx = start();
            tx.receive(&cause, 16);
            assert_eq!(tx.phase(), Phase::Interrupted);
            assert!(tx.receive(&denied, 18).is_none());
        }
        let mut tx = start();
        assert!(
            tx.receive(&wrap(&packet(9, &[0, 7, 0, 1]), 1), 18)
                .is_none()
        );
        assert_eq!(tx.phase(), Phase::Interrupted);
    }
}

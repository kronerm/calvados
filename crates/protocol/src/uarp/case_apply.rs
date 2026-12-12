//! One explicit Apply Staged Assets exchange on an existing case relay.
//! The caller must finish and acknowledge both the Rap and parent assets
//! before requesting it. The response reports the apply outcome, but even
//! success does not prove the case has booted the new firmware.

use super::{CASE, Message};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApplyResponse {
    pub status: u16,
    pub flags: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    Applied,
    NeedsRestart,
    NotConfirmed,
}

impl ApplyResponse {
    pub fn outcome(self) -> ApplyOutcome {
        // UARP calls this field 'flags', but its values are mutually exclusive outcomes.
        match (self.status, self.flags) {
            (0, 1) => ApplyOutcome::Applied,
            (0, 3) => ApplyOutcome::NeedsRestart,
            _ => ApplyOutcome::NotConfirmed,
        }
    }
}

#[derive(Debug, Default)]
pub struct CaseApply {
    state: State,
}

#[derive(Debug, Default)]
enum State {
    #[default]
    Idle,
    Queued(Vec<u8>),
    AwaitingResponse,
    Answered,
}

impl CaseApply {
    /// Return a single 0x0A to endpoint 1. Inner and outer message IDs belong
    /// to different sequences and must come from their existing owners.
    /// Call [`Self::mark_sent`] only after the transport writes this message.
    pub fn request(&mut self, inner_id: u16, outer_id: u16) -> Option<Vec<u8>> {
        if !matches!(self.state, State::Idle) {
            return None;
        }
        let inner = Message::ApplyStaged.encode(inner_id);
        let request = Message::Relay {
            downstream: CASE,
            message: &inner,
        }
        .encode(outer_id);
        self.state = State::Queued(request.clone());
        Some(request)
    }

    /// A read may contain several messages. A response buffered alongside
    /// the parent's staging notification cannot answer this pending write.
    pub fn mark_sent(&mut self, outer: &[u8]) -> bool {
        if !matches!(&self.state, State::Queued(request) if request == outer) {
            return false;
        }
        self.state = State::AwaitingResponse;
        true
    }

    pub fn awaiting_response(&self) -> bool {
        matches!(self.state, State::AwaitingResponse)
    }

    pub fn started(&self) -> bool {
        !matches!(self.state, State::Idle)
    }

    /// Accept one exact 0x0B from endpoint 1. Replies have their own message
    /// sequence, so the state and endpoint, rather than a copied ID, bind it.
    pub fn receive(&mut self, outer: &[u8]) -> Option<ApplyResponse> {
        if !self.awaiting_response() {
            return None;
        }
        let (outer_type, outer_body) = exact_message(outer)?;
        if outer_type != 0x1b || outer_body.get(..2)? != CASE.to_be_bytes() {
            return None;
        }
        let (inner_type, body) = exact_message(outer_body.get(2..)?)?;
        if inner_type != 0x0b || body.len() != 4 {
            return None;
        }
        let response = ApplyResponse {
            status: u16::from_be_bytes(body[..2].try_into().ok()?),
            flags: u16::from_be_bytes(body[2..].try_into().ok()?),
        };
        self.state = State::Answered;
        Some(response)
    }
}

fn exact_message(message: &[u8]) -> Option<(u16, &[u8])> {
    let header: &[u8; 6] = message.get(..6)?.try_into().ok()?;
    let len = usize::from(u16::from_be_bytes([header[2], header[3]]));
    let body = message.get(6..)?;
    (body.len() == len).then_some((u16::from_be_bytes([header[0], header[1]]), body))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(endpoint: u16, kind: u16, body: &[u8]) -> Vec<u8> {
        let inner = [
            &kind.to_be_bytes()[..],
            &(body.len() as u16).to_be_bytes(),
            &91u16.to_be_bytes(),
            body,
        ]
        .concat();
        Message::Relay {
            downstream: endpoint,
            message: &inner,
        }
        .encode(93)
    }

    #[test]
    fn apply_outcome_requires_both_success_status_and_flag() {
        assert_eq!(
            ApplyResponse {
                status: 0,
                flags: 1
            }
            .outcome(),
            ApplyOutcome::Applied
        );
        assert_eq!(
            ApplyResponse {
                status: 0,
                flags: 3
            }
            .outcome(),
            ApplyOutcome::NeedsRestart
        );
        for (status, flags) in [(0, 2), (0, 4), (0, 7), (1, 1), (1, 3)] {
            assert_eq!(
                ApplyResponse { status, flags }.outcome(),
                ApplyOutcome::NotConfirmed
            );
        }
    }

    #[test]
    fn one_apply_uses_both_owned_message_ids() {
        let mut apply = CaseApply::default();
        let request = apply.request(42, 51).unwrap();
        assert_eq!(hex::encode(&request), "001b000800330001000a0000002a");
        assert!(apply.request(43, 52).is_none());
        assert!(!apply.awaiting_response());
        let other = CaseApply::default().request(42, 52).unwrap();
        assert!(!apply.mark_sent(&other));
        assert!(apply.mark_sent(&request));
        assert!(!apply.mark_sent(&request));
        assert!(apply.awaiting_response());
    }

    #[test]
    fn only_one_exact_case_response_completes_the_exchange() {
        let mut apply = CaseApply::default();
        let good = response(CASE, 0x0b, &[0, 0, 0x12, 0x34]);
        assert_eq!(apply.receive(&good), None, "unsolicited reply");
        let request = apply.request(1, 2).unwrap();
        assert_eq!(apply.receive(&good), None, "queued but not sent");
        assert!(apply.mark_sent(&request));
        assert_eq!(apply.receive(&response(2, 0x0b, &[0, 0, 0, 0])), None);
        assert_eq!(apply.receive(&response(CASE, 9, &[0, 0, 0, 0])), None);
        assert_eq!(apply.receive(&response(CASE, 0x0b, &[0, 0])), None);
        let mut trailing = good.clone();
        trailing.push(0);
        assert_eq!(apply.receive(&trailing), None);
        assert_eq!(
            apply.receive(&good),
            Some(ApplyResponse {
                status: 0,
                flags: 0x1234
            })
        );
        assert!(!apply.awaiting_response());
        assert_eq!(apply.receive(&good), None, "duplicate reply");
        assert!(apply.request(2, 3).is_none(), "never apply twice");
    }
}

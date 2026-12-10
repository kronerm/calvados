//! Passive diagnostics shared by the Linux transport and offline replay.
//! Keep byte values out of the report: a response can contain device IDs,
//! challenges or firmware. Only public descriptor fields and sizes escape.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Read as _, Write};

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Tx,
    Rx,
}

impl Direction {
    fn label(self) -> &'static str {
        match self {
            Self::Tx => "tx",
            Self::Rx => "rx",
        }
    }
}

#[derive(Default)]
pub(crate) struct Observer {
    // At most the latest ROSE query on each known route. Overlapping queries
    // are intentionally under-reported rather than matched across sessions.
    pending: BTreeMap<Option<u16>, (u16, Vec<u32>)>,
}

fn frame(bytes: &[u8]) -> Result<(u16, u16, &[u8])> {
    let (header, body) = bytes.split_at_checked(6).context("short UARP header")?;
    let word = |at| u16::from_be_bytes([header[at], header[at + 1]]);
    ensure!(usize::from(word(2)) == body.len(), "UARP length mismatch");
    Ok((word(0), word(4), body))
}

fn take<const N: usize>(body: &mut &[u8]) -> Result<[u8; N]> {
    let (head, rest) = body.split_first_chunk().context("missing UARP field")?;
    *body = rest;
    Ok(*head)
}

fn u16be(body: &mut &[u8]) -> Result<u16> {
    Ok(u16::from_be_bytes(take(body)?))
}
fn u32be(body: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_be_bytes(take(body)?))
}

fn label(tag: [u8; 4]) -> &'static str {
    match &tag {
        b"ROSE" => "ROSE",
        b"MTIC" => "MTIC",
        b"IM4M" => "IM4M",
        [0, 0, 0, 0] => "untagged",
        _ => "other",
    }
}

/// Outbound effects each carry one complete AACP frame. Borrow the UARP
/// payload only when the framing matches, without decoding other traffic.
pub(super) fn sent_uarp(frame: &[u8]) -> Option<&[u8]> {
    let body = frame
        .strip_prefix(protocol::aacp::frame::DATA_MAGIC.as_slice())?
        .strip_prefix(protocol::uarp::OPCODE.to_le_bytes().as_slice())?;
    let (length, message) = body.split_first_chunk::<2>()?;
    (usize::from(u16::from_le_bytes(*length)) == message.len()).then_some(message)
}

impl Observer {
    pub(super) fn report(&mut self, dir: Direction, bytes: &[u8]) -> Result<Value> {
        let (mut kind, mut id, mut body) = frame(bytes)?;
        let route = if kind == 0x1b {
            let child = u16be(&mut body)?;
            (kind, id, body) = frame(body)?;
            ensure!(kind != 0x1b, "nested relay");
            Some(child)
        } else {
            None
        };
        let body_bytes = body.len();
        let mut event = match kind {
            0 if body.is_empty() => {
                if route.is_none() {
                    self.pending.clear();
                } else {
                    self.pending.remove(&route);
                }
                json!({"event":"sync"})
            }
            0x17 | 0x19 if route.is_none() => {
                let child = u16be(&mut body)?;
                ensure!(body.is_empty(), "invalid endpoint notification");
                self.pending.remove(&Some(child));
                json!({"event": if kind==0x17 {"endpoint-added"} else {"endpoint-removed"}, "child": child})
            }
            2 => {
                let status = u16be(&mut body)?;
                let version = u16be(&mut body)?;
                json!({"event":"protocol-version","status":status,"version":version})
            }
            3 if body.len() == 4 => json!({"event":"info-request","field":u32be(&mut body)?}),
            4 => {
                let status = u16be(&mut body)?;
                let mut info = json!({"event":"accessory-info","status":status});
                if !body.is_empty() {
                    let tag = u32be(&mut body)?;
                    let n = u32be(&mut body)?;
                    ensure!(n as usize == body.len(), "information length mismatch");
                    info["field"] = json!(tag);
                    if status == 0 && matches!((tag, n), (5 | 6, 16) | (8, 8)) {
                        info["words"] = json!(
                            body.as_chunks::<4>()
                                .0
                                .iter()
                                .copied()
                                .map(u32::from_be_bytes)
                                .collect::<Vec<_>>()
                        );
                    }
                }
                info
            }
            5 | 0xd => {
                ensure!(body.len() == 30, "invalid asset descriptor");
                let tag = label(take(&mut body)?);
                let flags = u16be(&mut body)?;
                let asset = u16be(&mut body)?;
                let version = take::<16>(&mut body)?;
                let length = u32be(&mut body)?;
                let count = u16be(&mut body)?;
                let mut offer = json!({"event": if kind==5 {"offer"} else {"offer-echo"}, "tag":tag,
                    "flags":flags, "dynamic":flags & 2 != 0, "asset":asset,
                    "asset_bytes":length, "payload_count":count});
                if tag == "untagged" && flags == 1 {
                    offer["version"] = json!(
                        version
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .copied()
                            .map(u32::from_be_bytes)
                            .collect::<Vec<_>>()
                    );
                }
                offer
            }
            6 | 7 => {
                let status = if kind == 7 {
                    Some(u16be(&mut body)?)
                } else {
                    None
                };
                let asset = u16be(&mut body)?;
                let offset = u32be(&mut body)?;
                let requested = u16be(&mut body)?;
                let actual = if kind == 7 {
                    let n = u16be(&mut body)?;
                    ensure!(
                        usize::from(n) == body.len() && n <= requested,
                        "range response length mismatch"
                    );
                    Some(n)
                } else {
                    ensure!(body.is_empty(), "invalid range request");
                    None
                };
                json!({"event": if kind==6 {"range-request"} else {"range-response"},
                    "asset":asset, "offset":offset, "requested":requested, "actual":actual,"status":status})
            }
            9 => {
                let asset = u16be(&mut body)?;
                let flags = u16be(&mut body)?;
                ensure!(body.is_empty(), "invalid processing notification");
                json!({"event":"processing","asset":asset,"outcome":flags & 255,"reason":flags >> 8})
            }
            0xc => {
                let asset = u16be(&mut body)?;
                ensure!(body.is_empty(), "invalid rescind");
                json!({"event":"rescind", "asset":asset})
            }
            0x23..=0x25 => self.bulk(route, dir, kind, body)?,
            _ => json!({"event":"other"}),
        };
        event["direction"] = json!(dir.label());
        event["endpoint"] = json!(route);
        event["message_id"] = json!(id);
        event["type"] = json!(kind);
        event["body_bytes"] = json!(body_bytes);
        Ok(event)
    }

    fn bulk(
        &mut self,
        route: Option<u16>,
        dir: Direction,
        kind: u16,
        mut body: &[u8],
    ) -> Result<Value> {
        let status = if kind == 0x24 {
            Some(u16be(&mut body)?)
        } else {
            None
        };
        if status.is_some() && body.is_empty() {
            if dir == Direction::Rx && status != Some(0) {
                self.pending.remove(&route);
            }
            return Ok(json!({"event":"bulk-ack","status":status,"matched":false}));
        }
        let id = u16be(&mut body)?;
        let context = take::<4>(&mut body)?;
        let track = &context == b"ROSE" && matches!(route, None | Some(1 | 2));
        if kind == 0x25 {
            let mut fields = BTreeMap::new();
            let mut model_code = None;
            while !body.is_empty() {
                let tag = u32be(&mut body)?;
                let n = u32be(&mut body)?;
                let (value, rest) = body
                    .split_at_checked(n as usize)
                    .context("truncated bulk value")?;
                body = rest;
                // This one public hardware-model field is useful as a number.
                // Keep device-unique values out of the report.
                if tag == 0x88b29105
                    && let Ok(word) = value.try_into()
                {
                    model_code = Some(u32::from_be_bytes(word));
                }
                ensure!(fields.insert(tag, n).is_none(), "duplicate bulk field");
            }
            let matched = track
                && dir == Direction::Rx
                && self.pending.get(&route).is_some_and(|(query, tags)| {
                    id == *query
                        && !fields.is_empty()
                        && fields.len() == tags.len()
                        && tags.iter().all(|tag| fields.contains_key(tag))
                });
            if matched {
                self.pending.remove(&route);
            }
            let mut event = json!({"event":"bulk-values","context":label(context),
                "query":id,"matched":matched,"field_sizes":fields});
            if matched && let Some(code) = model_code {
                event["field_88b29105_u32"] = json!(code);
            }
            return Ok(event);
        }
        let count = u32be(&mut body)? as usize;
        ensure!(
            body.len().is_multiple_of(4) && count == body.len() / 4,
            "bulk count mismatch"
        );
        let mut tags = Vec::with_capacity(count);
        while !body.is_empty() {
            tags.push(u32be(&mut body)?);
        }
        ensure!(
            tags.iter().collect::<BTreeSet<_>>().len() == count,
            "duplicate query field"
        );
        let matched = track
            && dir == Direction::Rx
            && kind == 0x24
            && self
                .pending
                .get(&route)
                .is_some_and(|(query, expected)| *query == id && *expected == tags);
        if kind == 0x23 && dir == Direction::Tx && matches!(route, None | Some(1 | 2)) {
            self.pending.remove(&route);
            if track {
                self.pending.insert(route, (id, tags.clone()));
            }
        } else if matched && status != Some(0) {
            self.pending.remove(&route);
        }
        Ok(
            json!({"event":if kind==0x23 {"bulk-query"} else {"bulk-ack"},
            "query":id, "context":label(context), "fields":tags, "status":status,"matched":matched}),
        )
    }

    pub(crate) fn received(&mut self, packet: &protocol::aacp::Packet) {
        if tracing::enabled!(target: "calvados::rose", tracing::Level::DEBUG)
            && let protocol::aacp::Packet::Uarp(message) = packet
        {
            self.trace(Direction::Rx, message);
        }
    }

    pub(crate) fn sent(&mut self, frame: &[u8]) {
        if tracing::enabled!(target: "calvados::rose", tracing::Level::DEBUG)
            && let Some(message) = sent_uarp(frame)
        {
            self.trace(Direction::Tx, message);
        }
    }

    fn trace(&mut self, dir: Direction, bytes: &[u8]) {
        match self.report(dir, bytes) {
            Ok(event) => tracing::info!(target:"calvados::rose", %event),
            Err(error) => {
                tracing::info!(target:"calvados::rose", %error, "invalid UARP observation")
            }
        }
    }
}

/// One complete UARP message per line. A new capture or connection starts
/// with "reset". Errors identify the input line without printing its bytes.
pub(crate) fn replay(mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    let mut observer = Observer::default();
    let mut line = Vec::new();
    for number in 1.. {
        line.clear();
        // 6-byte header + u16 payload, two hex characters per byte, plus prefix.
        const LIMIT: u64 = 131_100;
        let size = std::io::Read::by_ref(&mut input)
            .take(LIMIT)
            .read_until(b'\n', &mut line)?;
        if size == 0 {
            break;
        }
        ensure!(size < LIMIT as usize, "line {number} too long");
        let s = std::str::from_utf8(&line)
            .with_context(|| format!("invalid text at line {number}"))?
            .trim();
        if s == "reset" {
            observer = Observer::default();
            writeln!(output, "{{\"event\":\"reset\"}}")?;
            continue;
        }
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        let (dir, data) = s
            .split_once(' ')
            .with_context(|| format!("missing direction at line {number}"))?;
        let dir = match dir {
            "rx" => Direction::Rx,
            "tx" => Direction::Tx,
            _ => bail!("invalid direction at line {number}"),
        };
        let bytes =
            hex::decode(data).map_err(|_| anyhow::anyhow!("invalid hex at line {number}"))?;
        let event = observer
            .report(dir, &bytes)
            .with_context(|| format!("invalid frame at line {number}"))?;
        writeln!(output, "{event}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use Direction::{Rx, Tx};

    fn packet(route: Option<u16>, kind: u16, body: &[u8]) -> Vec<u8> {
        fn envelope(kind: u16, body: &[u8]) -> Vec<u8> {
            [
                &kind.to_be_bytes()[..],
                &(body.len() as u16).to_be_bytes(),
                &[0, 3],
                body,
            ]
            .concat()
        }
        let inner = envelope(kind, body);
        match route {
            Some(id) => envelope(0x1b, &[&id.to_be_bytes()[..], &inner].concat()),
            None => inner,
        }
    }

    fn query() -> Vec<u8> {
        hex::decode("0001524f53450000000188b29105").unwrap()
    }

    fn values() -> Vec<u8> {
        [
            query()[..6].to_vec(),
            hex::decode("88b2910500000004decafbad").unwrap(),
        ]
        .concat()
    }

    #[test]
    fn exact_ack_does_not_consume_or_supply_the_answer() {
        let case = Some(1);
        let mut tap = Observer::default();
        tap.report(Tx, &packet(case, 0x23, &query())).unwrap();
        let ack = [&[0, 0][..], &query()].concat();
        let event = tap.report(Rx, &packet(case, 0x24, &ack)).unwrap();
        assert_eq!(event["event"], "bulk-ack");
        assert_eq!(event["matched"], true);
        assert!(event.get("field_sizes").is_none());
        for other in [None, Some(2), Some(3)] {
            let response = tap.report(Rx, &packet(other, 0x25, &values())).unwrap();
            assert_eq!(response["matched"], false);
        }
        let event = tap.report(Rx, &packet(case, 0x25, &values())).unwrap();
        assert_eq!(event["matched"], true);
        assert_eq!(event["field_sizes"][0x88b29105u32.to_string()], 4);
        assert!(!event.to_string().contains("decafbad"));
        assert_eq!(event["field_88b29105_u32"], 0xdecafbadu32);
    }

    #[test]
    fn do_not_correlate_different_context_id_field_or_direction() {
        let mut tap = Observer::default();
        tap.report(Tx, &packet(None, 0x23, &query())).unwrap();
        for index in [1, 2, 9] {
            let mut unrelated = values();
            unrelated[index] ^= 1;
            assert_eq!(
                tap.report(Rx, &packet(None, 0x25, &unrelated)).unwrap()["matched"],
                false
            );
        }
        assert_eq!(
            tap.report(Tx, &packet(None, 0x25, &values())).unwrap()["matched"],
            false
        );
        assert_eq!(
            tap.report(Rx, &packet(None, 0x25, &values())).unwrap()["matched"],
            true
        );
    }

    #[test]
    fn negative_ack_sync_detach_and_reset_expire_queries() {
        for cancel in [
            packet(Some(1), 0x24, &[&[0, 1][..], &query()].concat()),
            packet(Some(1), 0x24, &[0, 1]),
            packet(Some(1), 0, &[]),
            packet(None, 0, &[]),
            packet(None, 0x19, &[0, 1]),
            packet(None, 0x17, &[0, 1]),
        ] {
            let mut tap = Observer::default();
            tap.report(Tx, &packet(Some(1), 0x23, &query())).unwrap();
            tap.report(Rx, &cancel).unwrap();
            assert_eq!(
                tap.report(Rx, &packet(Some(1), 0x25, &values())).unwrap()["matched"],
                false
            );
        }
        let lines = format!(
            "tx {}\nreset\nrx {}\n",
            hex::encode(packet(Some(1), 0x23, &query())),
            hex::encode(packet(Some(1), 0x25, &values()))
        );
        let mut output = Vec::new();
        replay(lines.as_bytes(), &mut output).unwrap();
        assert!(
            String::from_utf8(output)
                .unwrap()
                .lines()
                .last()
                .unwrap()
                .contains("\"matched\":false")
        );
    }

    #[test]
    fn descriptor_direction_and_dynamic_flag_are_independent() {
        let mut body = [0; 30];
        body[..4].copy_from_slice(b"MTIC");
        body[5] = 0xa;
        for (dir, route) in [(Rx, Some(1)), (Tx, None)] {
            let event = Observer::default()
                .report(dir, &packet(route, 5, &body))
                .unwrap();
            assert_eq!(event["direction"], dir.label());
            assert_eq!(event["endpoint"], json!(route));
            assert_eq!(event["tag"], "MTIC");
            assert_eq!(event["dynamic"], true);
        }
    }

    #[test]
    fn read_only_tap_accepts_only_complete_outbound_uarp_frames() {
        let msg = packet(None, 0, &[]);
        let mut frame = protocol::uarp::frame(&msg);
        assert_eq!(sent_uarp(&frame), Some(msg.as_slice()));
        frame.push(0);
        assert_eq!(sent_uarp(&frame), None);
        frame.pop();
        frame[4] ^= 1;
        assert_eq!(sent_uarp(&frame), None);
        assert_eq!(sent_uarp(&frame[..5]), None);
    }

    #[test]
    fn correlated_personal_values_stay_redacted() {
        let mut tags = query();
        tags[13] = 6;
        let mut answer = values();
        answer[9] = 6;
        let mut tap = Observer::default();
        tap.report(Tx, &packet(Some(1), 0x23, &tags)).unwrap();
        let event = tap.report(Rx, &packet(Some(1), 0x25, &answer)).unwrap();
        assert_eq!(event["matched"], true);
        assert!(event.get("field_88b29105_u32").is_none());
        assert!(!event.to_string().contains(&0xdecafbadu32.to_string()));
    }

    #[test]
    fn reject_bad_lengths_at_each_boundary() {
        let case = Some(1);
        let mut invalid_outer = packet(case, 0x25, &values());
        invalid_outer.push(0);
        let mut invalid_inner = packet(case, 0x25, &values());
        invalid_inner[11] += 1;
        let mut duplicate = values();
        duplicate.extend_from_slice(&values()[6..]);
        for bad in [
            invalid_outer,
            invalid_inner,
            packet(case, 0x25, &values()[..14]),
            packet(case, 0x25, &duplicate),
            packet(case, 0x23, &query()[..12]),
            packet(case, 7, &[0; 11]),
            packet(case, 5, &[0; 29]),
        ] {
            assert!(Observer::default().report(Rx, &bad).is_err());
        }
    }

    #[test]
    fn redact_unknown_information_and_range_data() {
        let private = b"private-marker";
        let info = [
            &[0, 0, 0, 0, 0, 3][..],
            &(private.len() as u32).to_be_bytes(),
            private,
        ]
        .concat();
        let data = [
            &[0, 0, 0, 1, 0, 0, 0, 0][..],
            &(private.len() as u16).to_be_bytes(),
            &(private.len() as u16).to_be_bytes(),
            private,
        ]
        .concat();
        for (kind, body) in [(4, info), (7, data)] {
            let event = Observer::default()
                .report(Rx, &packet(None, kind, &body))
                .unwrap();
            assert!(event.get("words").is_none());
            assert!(!event.to_string().contains("private"));
        }
    }
}

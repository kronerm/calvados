//! Read an Apple TSS response already available to the controller.

mod reply;
pub use reply::{RapReplay, build_rap_reply, replay_rap_reply};

use std::io::{Cursor, Read};

use anyhow::{Context as _, Result, anyhow, ensure};
use plist::stream::{BinaryReader, Event, XmlReader};

/// The file and the decoded property list have independent budgets because a
/// binary plist can reference the same object many times.
const MAX_RESPONSE: usize = 1 << 20;
const MAX_DECODED: usize = 4 * MAX_RESPONSE;

/// Extract the opaque `Rap,Ticket` from a saved TSS response plist or its
/// successful TSS envelope. The caller must establish the origin, signature
/// and device binding separately before using a ticket for personalization.
pub fn read_rap_ticket(input: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input
        .take(MAX_RESPONSE as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_RESPONSE, "TSS response too large");
    let body = response_body(&bytes)?;
    if body.starts_with(b"bplist00") {
        // The trailer locates the offset table at the very end. Checking
        // adjacency excludes concatenated responses pointing at an older table.
        let (prefix, trailer) = body
            .split_last_chunk::<32>()
            .context("truncated binary TSS plist")?;
        let count = u64::from_be_bytes(trailer[8..16].try_into().unwrap());
        let start = u64::from_be_bytes(trailer[24..32].try_into().unwrap());
        let end = count
            .checked_mul(u64::from(trailer[6]))
            .and_then(|size| start.checked_add(size));
        ensure!(
            end == Some(prefix.len() as u64),
            "invalid binary TSS plist extent"
        );
        return ticket_from_events(BinaryReader::new(Cursor::new(body)));
    }
    let xml = body
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(body)
        .trim_ascii();
    // The plist event reader exposes values inside <plist> but no event for
    // the outer element. Require a complete XML document as emitted by TSS.
    ensure!(
        xml.starts_with(b"<") && xml.ends_with(b"</plist>"),
        "incomplete or unsupported TSS plist"
    );
    ticket_from_events(XmlReader::new(xml))
}

fn response_body(input: &[u8]) -> Result<&[u8]> {
    if !input.starts_with(b"STATUS=") && !input.starts_with(b"MESSAGE=") {
        return Ok(input);
    }
    // REQUEST_STRING is the remainder of the body: XML can itself contain '&'.
    let mut fields = input.splitn(3, |&byte| byte == b'&');
    let success = matches!(
        (fields.next(), fields.next()),
        (Some(b"STATUS=0"), Some(b"MESSAGE=SUCCESS"))
            | (Some(b"MESSAGE=SUCCESS"), Some(b"STATUS=0"))
    );
    ensure!(success, "unsuccessful or malformed TSS envelope");
    fields
        .next()
        .and_then(|f| f.strip_prefix(b"REQUEST_STRING="))
        .context("missing TSS response plist")
}

fn ticket_from_events(
    source: impl Iterator<Item = std::result::Result<Event<'static>, plist::Error>>,
) -> Result<Vec<u8>> {
    let mut remaining = MAX_DECODED;
    let mut depth = 0usize;
    let mut expecting_key = true;
    let mut saw_ticket = false;
    let mut invalid = false;
    // Inspect keys before Value's dictionary builder coalesces duplicates.
    // Let the plist library validate and decode all values, including those
    // unrelated to ROSE. Stop before a binary reference graph can expand
    // beyond the diagnostic budget.
    let events = source.take_while(|item| {
        if depth == 1 {
            if expecting_key && let Ok(Event::String(key)) = item {
                // TSS includes unrelated `@Server...` metadata in genuine
                // success replies. Reject only a key that shadows the ticket
                // marker (including repeated `@`) or a duplicate ticket.
                invalid |= (key.starts_with('@') && key.trim_start_matches('@') == "Rap,Ticket")
                    || (key == "Rap,Ticket" && saw_ticket);
                saw_ticket |= key == "Rap,Ticket";
            }
            expecting_key = !expecting_key;
        }
        let cost = match item {
            Ok(Event::String(s)) => s.len(),
            Ok(Event::Data(bytes)) => bytes.len(),
            Ok(Event::StartDictionary(_) | Event::StartArray(_)) => {
                depth += 1;
                0
            }
            Ok(Event::EndCollection) => {
                depth = depth.saturating_sub(1);
                0
            }
            _ => 0,
        } + 32;
        invalid |= cost > remaining || depth > 64;
        remaining = remaining.saturating_sub(cost);
        !invalid
    });
    // Parsed binary containers have size hints. Allocate the retained values
    // as their events arrive so a size hint cannot preallocate past the budget.
    let events = events.map(|item| {
        item.map(|event| match event {
            Event::StartDictionary(_) => Event::StartDictionary(None),
            Event::StartArray(_) => Event::StartArray(None),
            other => other,
        })
    });
    let decoded = plist::Value::from_events(events);
    ensure!(!invalid, "ambiguous or oversized TSS response");
    let mut dict = decoded
        .map_err(|_| anyhow!("invalid TSS plist"))?
        .into_dictionary()
        .context("expected TSS response dictionary")?;
    dict.remove("Rap,Ticket")
        .and_then(plist::Value::into_data)
        .filter(|data| !data.is_empty())
        .context("expected nonempty Rap ticket data")
}

#[cfg(test)]
mod tests {
    use super::*;
    use plist::{Dictionary, Value};

    fn encoded(entries: &[(&str, Value)], binary: bool) -> Vec<u8> {
        let reply = Value::Dictionary(
            entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect::<Dictionary>(),
        );
        let mut bytes = Vec::new();
        if binary {
            reply.to_writer_binary(&mut bytes).unwrap();
        } else {
            reply.to_writer_xml(&mut bytes).unwrap();
        }
        bytes
    }

    fn envelope(prefix: &[u8], plist: &[u8]) -> Vec<u8> {
        [prefix, plist].concat()
    }

    #[test]
    fn extracts_the_same_opaque_data_from_a_plist_or_a_success_response() {
        let ticket = Value::Data(vec![0, 0xff, 1]);
        for binary in [false, true] {
            let bytes = encoded(
                &[
                    ("ApImg4Ticket", Value::Data(vec![99])),
                    ("Note", Value::String("a & b".into())),
                    ("Rap,Ticket", ticket.clone()),
                ],
                binary,
            );
            for prefix in [
                b"".as_slice(),
                b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=",
                b"MESSAGE=SUCCESS&STATUS=0&REQUEST_STRING=",
            ] {
                assert_eq!(
                    read_rap_ticket(envelope(prefix, &bytes).as_slice()).unwrap(),
                    [0, 0xff, 1]
                );
            }
        }
    }

    #[test]
    fn accepts_server_metadata_but_rejects_ticket_shadow_keys() {
        for binary in [false, true] {
            let ticket = Value::Data(vec![0, 0xff, 1]);
            let legitimate = encoded(
                &[
                    ("@ServerVersion", Value::String("test".into())),
                    ("@ServerConfig", Value::Data(vec![1, 2, 3])),
                    ("Rap,Ticket", ticket.clone()),
                ],
                binary,
            );
            let reply = envelope(b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=", &legitimate);
            assert_eq!(read_rap_ticket(reply.as_slice()).unwrap(), [0, 0xff, 1]);

            for shadow in ["@Rap,Ticket", "@@Rap,Ticket"] {
                let mixed = encoded(
                    &[
                        ("@ServerVersion", Value::String("test".into())),
                        (shadow, Value::Boolean(true)),
                        ("Rap,Ticket", ticket.clone()),
                    ],
                    binary,
                );
                assert!(read_rap_ticket(mixed.as_slice()).is_err());
            }
        }
    }

    #[test]
    fn rejects_denials_and_duplicate_envelope_fields_without_disclosing_values() {
        let plist = encoded(&[("Rap,Ticket", Value::Data(vec![23]))], false);
        for prefix in [
            b"STATUS=94&MESSAGE=SENSITIVE-DENIAL&REQUEST_STRING=".as_slice(),
            b"STATUS=94&MESSAGE=SUCCESS&REQUEST_STRING=",
            b"STATUS=0&MESSAGE=FAILURE&REQUEST_STRING=",
            b"STATUS=0&STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=",
            b"STATUS=0&MESSAGE=SUCCESS&MESSAGE=SUCCESS&REQUEST_STRING=",
            b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=REQUEST_STRING=",
            b"STATUS=0&MESSAGE=SUCCESS&OTHER=",
        ] {
            let e = read_rap_ticket(envelope(prefix, &plist).as_slice()).unwrap_err();
            assert!(!format!("{e:#}").contains("SENSITIVE-DENIAL"));
        }
    }

    #[test]
    fn rejects_empty_wrong_duplicate_and_mixed_tickets_in_both_encodings() {
        for binary in [false, true] {
            let ticket = Value::Data(vec![42]);
            for entries in [
                vec![("ApImg4Ticket", ticket.clone())],
                vec![("@Rap,Ticket", true.into()), ("Rap,Ticket", ticket.clone())],
                vec![("Rap,Ticket", "SENSITIVE-VALUE".into())],
                vec![("Rap,Ticket", Value::Data(Vec::new()))],
            ] {
                let err = read_rap_ticket(encoded(&entries, binary).as_slice()).unwrap_err();
                assert!(!format!("{err:#}").contains("SENSITIVE-VALUE"));
            }
            // Value's dictionary forbids duplicate keys. Change a same-length
            // key after serialization to exercise the actual wire parser.
            let mut duplicate = encoded(
                &[("Rap,Ticket", ticket.clone()), ("Rap,Tickeu", ticket)],
                binary,
            );
            let key = b"Rap,Tickeu";
            let at = duplicate.windows(key.len()).position(|v| v == key).unwrap();
            duplicate[at + key.len() - 1] = b't';
            assert!(read_rap_ticket(duplicate.as_slice()).is_err());
        }
    }

    #[test]
    fn checks_only_top_level_markers_and_caps_binary_reference_expansion() {
        let nested = Value::Dictionary(
            [("@Rap,Ticket".to_owned(), Value::Boolean(true))]
                .into_iter()
                .collect(),
        );
        let reply = [("ignored", nested), ("Rap,Ticket", Value::Data(vec![9]))];
        assert_eq!(
            read_rap_ticket(encoded(&reply, true).as_slice()).unwrap(),
            [9]
        );

        let repeated = Value::Array(vec![Value::Data(vec![8; 64 * 1024]); 80]);
        let packed = encoded(
            &[("Rap,Ticket", Value::Data(vec![9])), ("extra", repeated)],
            true,
        );
        assert!(packed.len() < MAX_RESPONSE);
        assert!(read_rap_ticket(packed.as_slice()).is_err());
    }

    #[test]
    fn rejects_truncated_trailing_and_oversized_input() {
        for binary in [false, true] {
            let bytes = encoded(&[("Rap,Ticket", Value::Data(vec![42]))], binary);
            assert!(read_rap_ticket(&bytes[..bytes.len() - 8]).is_err());
            assert!(
                read_rap_ticket([bytes.as_slice(), bytes.as_slice()].concat().as_slice()).is_err()
            );
        }
        assert!(read_rap_ticket([0; 0].as_slice()).is_err());
        assert!(read_rap_ticket(vec![0; MAX_RESPONSE + 1].as_slice()).is_err());
    }
}

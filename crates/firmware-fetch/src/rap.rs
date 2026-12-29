//! One Apple TSS request for the case. Both the request and its reply
//! are private to this exchange. Keep them out of the cache and logs.

use std::time::Duration;

use plist::stream::{Event, XmlReader};
use plist::{Dictionary, Value};
use protocol::superbinary::rap::Request;
use ureq::tls::{Certificate, RootCerts, TlsConfig};

const TSS: &str = "https://gs.apple.com/TSS/controller?action=2";
const LIMIT: u64 = 1 << 20;

/// As in libtatsu's Rose request, Rap,Nonce is the hash supplied by the
/// case. The raw nonce stays here.
fn parameters(request: &Request) -> Dictionary {
    let mut fields = Dictionary::new();
    let mut set = |key: &str, value: Value| {
        fields.insert(key.into(), value);
    };
    set("@HostPlatformInfo", "mac".into());
    set("@VersionInfo", "libauthinstall-1104.0.9".into());
    set("@UUID", uuid::Uuid::new_v4().to_string().into());
    set("@Rap,Ticket", true.into());
    set("Rap,ECID", request.ecid.into());
    set("Rap,Nonce", Value::Data(request.nonce.to_vec()));
    set("Rap,BoardID", request.board.into());
    set("Rap,ChipID", request.chip.into());
    set("Rap,SecurityDomain", request.domain.into());
    set("Rap,SecurityMode", request.security.into());
    set("Rap,ProductionMode", request.production.into());
    if let Some(live) = request.live_nonce {
        set("Rap,SocLiveNonce", live.into());
    }
    for (name, digest) in &request.components {
        let mut part = Dictionary::new();
        part.insert("Digest".into(), Value::Data(digest.to_vec()));
        part.insert("Trusted".into(), true.into());
        part.insert("ESEC".into(), request.security.into());
        part.insert("EPRO".into(), request.production.into());
        set(name, part.into());
    }
    fields
}

/// TSS also sends server metadata. Require one top-level data value
/// for the ticket, even if a duplicate would have overwritten it.
fn response(bytes: &[u8]) -> Option<Vec<u8>> {
    let body = bytes
        .strip_prefix(b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=")
        .or_else(|| bytes.strip_prefix(b"MESSAGE=SUCCESS&STATUS=0&REQUEST_STRING="))?
        .trim_ascii();
    if !body.starts_with(b"<") || !body.ends_with(b"</plist>") {
        return None;
    }
    let mut events = XmlReader::new(body);
    if !matches!(events.next()?.ok()?, Event::StartDictionary(_)) {
        return None;
    }
    let mut ticket = None;
    loop {
        let key = match events.next()?.ok()? {
            Event::EndCollection => break,
            Event::String(key) => key,
            _ => return None,
        };
        match (key.as_ref(), events.next()?.ok()?) {
            ("Rap,Ticket", Event::Data(data)) if ticket.is_none() && !data.is_empty() => {
                ticket = Some(data.into_owned());
            }
            ("@ServerConfig" | "@ServerVersion", Event::String(_) | Event::Data(_)) => {}
            _ => return None,
        }
    }
    events.next().is_none().then_some(ticket)?
}

// Apple Root CA, https://www.apple.com/certificateauthority/
// The request contains the case's ECID. Never forward it to a redirect.
fn agent() -> Option<ureq::Agent> {
    let root = Certificate::from_pem(include_bytes!("apple-root.pem")).ok()?;
    let tls = TlsConfig::builder()
        .root_certs(RootCerts::new_with_certs(&[root]))
        .build();
    Some(
        ureq::Agent::config_builder()
            .tls_config(tls)
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(25)))
            .build()
            .into(),
    )
}

/// Only on the engine's request after the user opted into sending the
/// case identifier to Apple. A refusal or transport error ends the update.
pub fn ticket(request: &Request) -> Option<Vec<u8>> {
    let mut xml = Vec::new();
    Value::Dictionary(parameters(request))
        .to_writer_xml(&mut xml)
        .ok()?;
    let mut reply = agent()?
        .post(TSS)
        .header("Content-Type", "text/xml; charset=utf-8")
        .header("Cache-Control", "no-cache")
        .send(xml.as_slice())
        .ok()?;
    if reply.status() != 200 {
        return None;
    }
    let bytes = reply
        .body_mut()
        .with_config()
        .limit(LIMIT)
        .read_to_vec()
        .ok()?;
    response(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_success_with_one_ticket() {
        assert!(agent().is_some());
        let reply = |status, fields: &str| {
            let body = format!(
                r#"STATUS={status}&MESSAGE=SUCCESS&REQUEST_STRING=<plist version="1.0"><dict>{fields}</dict></plist>"#
            );
            response(body.as_bytes())
        };
        let ticket = "<key>Rap,Ticket</key><data>AQID</data>";
        let fields = format!(
            "<key>@ServerVersion</key><string>test</string>{ticket}<key>@ServerConfig</key><data>AA==</data>"
        );
        assert_eq!(reply(0, &fields), Some(vec![1, 2, 3]));
        assert!(reply(94, &fields).is_none());
        assert!(reply(0, &format!("{ticket}{ticket}")).is_none());
        assert!(reply(0, &ticket.replace("Rap,", "@Rap,")).is_none());
        assert!(reply(0, &ticket.replace("AQID", "")).is_none());
        assert!(reply(0, &ticket.replace("data", "string")).is_none());
        assert!(response(b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=<plist>").is_none());
    }
}

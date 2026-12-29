//! The lockdown service: the phone's front door. It says what the phone is,
//! checks the pairing, and starts the other services.

use crate::plist::{self, Value};
use crate::tls::{Identity, Stream};
use crate::usbmux::{self, Device};
use crate::{Error, Result, LABEL};
use std::io::{Read, Write};

const PORT: u16 = 62078;
/// Replies are small; the list of apps is the largest and stays far below this.
const MAX_REPLY: usize = 64 << 20;

/// Sends one property list the way lockdown and its services frame them.
pub(crate) fn send<W: Write>(stream: &mut W, message: &Value) -> Result<()> {
    let body = plist::to_xml(message);
    let mut packet = Vec::with_capacity(4 + body.len());
    packet.extend_from_slice(&(body.len() as u32).to_be_bytes());
    packet.extend_from_slice(&body);
    stream.write_all(&packet)?;
    stream.flush()?;
    Ok(())
}

/// Receives one framed property list.
pub(crate) fn receive<R: Read>(stream: &mut R) -> Result<Value> {
    let mut length = [0u8; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_REPLY {
        return Err(Error::Protocol("a reply of an impossible length"));
    }
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body)?;
    plist::parse(&body)
}

/// The pairing between this Mac and one phone.
pub struct Pairing {
    host_id: String,
    system_buid: String,
    identity: Identity,
}

impl Pairing {
    /// Reads the pairing the system holds for the phone.
    pub fn load(udid: &str) -> Result<Pairing> {
        Pairing::from_record(&usbmux::pair_record(udid)?)
    }

    fn from_record(record: &Value) -> Result<Pairing> {
        let text = |key: &str| record.str_at(key).map(str::to_string).ok_or(Error::NotPaired);
        let pem = |key: &str| record.get(key).and_then(Value::data).ok_or(Error::NotPaired);
        Ok(Pairing {
            host_id: text("HostID")?,
            system_buid: text("SystemBUID")?,
            identity: Identity::new(pem("HostCertificate")?, pem("HostPrivateKey")?, pem("DeviceCertificate")?)?,
        })
    }
}

/// One conversation with the lockdown service.
pub struct Lockdown {
    stream: Option<Stream>,
}

impl Lockdown {
    pub fn connect(device: &Device) -> Result<Lockdown> {
        let socket = usbmux::connect(device, PORT)?;
        let mut lockdown = Lockdown { stream: Some(Stream::Plain(socket)) };
        let reply = lockdown.request(Value::dict([("Request", "QueryType".into())]))?;
        if reply.str_at("Type") != Some("com.apple.mobile.lockdown") {
            return Err(Error::Protocol("the phone's front door is not lockdown"));
        }
        Ok(lockdown)
    }

    fn request(&mut self, message: Value) -> Result<Value> {
        let stream = self.stream.as_mut().ok_or(Error::Protocol("the session has ended"))?;
        let mut entries = match message {
            Value::Dict(entries) => entries,
            _ => return Err(Error::Protocol("a request that is not a dictionary")),
        };
        entries.push(("Label".to_string(), LABEL.into()));
        send(stream, &Value::Dict(entries))?;
        let reply = receive(stream)?;
        match reply.str_at("Error") {
            Some(name) => Err(Error::Lockdown(name.to_string())),
            None => Ok(reply),
        }
    }

    /// One fact about the phone, such as `DeviceName`.
    pub fn value(&mut self, key: &str) -> Result<Value> {
        let reply = self.request(Value::dict([("Request", "GetValue".into()), ("Key", key.into())]))?;
        reply.get("Value").cloned().ok_or(Error::Protocol("no value in the reply"))
    }

    /// Proves the pairing; from here on the conversation is secure.
    pub fn start_session(&mut self, pairing: &Pairing) -> Result<()> {
        let reply = self.request(Value::dict([
            ("Request", "StartSession".into()),
            ("HostID", pairing.host_id.as_str().into()),
            ("SystemBUID", pairing.system_buid.as_str().into()),
        ]))?;
        if reply.get("EnableSessionSSL").and_then(Value::bool) == Some(true) {
            match self.stream.take() {
                Some(Stream::Plain(socket)) => self.stream = Some(pairing.identity.secure(socket)?),
                other => self.stream = other,
            }
        }
        Ok(())
    }

    /// Asks the phone to start a service. Returns its port, and whether the
    /// stream to it has to be secured.
    pub fn start_service(&mut self, name: &str) -> Result<(u16, bool)> {
        let reply = self.request(Value::dict([("Request", "StartService".into()), ("Service", name.into())]))?;
        let port = reply.get("Port").and_then(Value::int).and_then(|p| u16::try_from(p).ok());
        let port = port.ok_or(Error::Protocol("no port for the service"))?;
        Ok((port, reply.get("EnableServiceSSL").and_then(Value::bool) == Some(true)))
    }
}

/// Opens a stream to one of the phone's services.
pub fn service(device: &Device, pairing: &Pairing, name: &str) -> Result<Stream> {
    let mut lockdown = Lockdown::connect(device)?;
    lockdown.start_session(pairing)?;
    let (port, secure) = lockdown.start_service(name)?;
    let socket = usbmux::connect(device, port)?;
    if secure {
        pairing.identity.secure(socket)
    } else {
        Ok(Stream::Plain(socket))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_survives_a_round_trip() {
        let message = Value::dict([("Request", "QueryType".into()), ("Number", Value::Int(7))]);
        let mut wire = Vec::new();
        send(&mut wire, &message).unwrap();
        assert_eq!(u32::from_be_bytes([wire[0], wire[1], wire[2], wire[3]]) as usize, wire.len() - 4);
        assert_eq!(receive(&mut &wire[..]).unwrap(), message);
    }

    #[test]
    fn a_reply_that_claims_to_be_huge_is_refused() {
        let wire = [0xFFu8, 0xFF, 0xFF, 0xFF, 0, 0];
        assert!(matches!(receive(&mut &wire[..]), Err(Error::Protocol(_))));
    }

    #[test]
    fn a_reply_cut_short_is_an_error() {
        let message = Value::dict([("Request", "QueryType".into())]);
        let mut wire = Vec::new();
        send(&mut wire, &message).unwrap();
        for cut in 0..wire.len() {
            assert!(receive(&mut &wire[..cut]).is_err());
        }
    }

    #[test]
    fn a_record_without_its_parts_means_not_paired() {
        assert!(matches!(Pairing::from_record(&Value::dict([("HostID", "x".into())])), Err(Error::NotPaired)));
    }
}

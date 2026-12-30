//! The multiplexer (`usbmuxd`): which phones are attached, and a byte stream
//! to any port on one of them. It is a system service on every Mac, reached
//! through a local socket.

use crate::plist::{self, Value};
use crate::{Error, Result, LABEL};
use std::ffi::{c_int, c_void};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

const SOCKET: &str = "/var/run/usbmuxd";
/// No reply from the multiplexer is anywhere near this large.
const MAX_REPLY: usize = 8 << 20;
/// How long a request to the multiplexer may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the phone may stay silent in the middle of an exchange before the
/// stream counts as dead.
const STREAM_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// The multiplexer's number for this attachment; it changes on every replug.
    pub id: u32,
    pub udid: String,
    /// Attached by cable, as opposed to seen over Wi-Fi.
    pub usb: bool,
    /// An iPad, as far as is known: over Wi-Fi only the device itself can say.
    pub is_ipad: bool,
}

/// The USB product number of every recent iPad.
const IPAD: i64 = 0x12AB;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Attached(Device),
    Detached(u32),
}

/// How much of what is sent can wait for the multiplexer to pick it up. The
/// system's own 8 KB have it spend a whole processor core on so many small
/// pieces: over a USB 3 cable that held copies to an iPad to 220 MB/s, where
/// one connection with this much room carries 380.
const ROOM: c_int = 1 << 20;

extern "C" {
    fn setsockopt(socket: c_int, level: c_int, name: c_int, value: *const c_void, length: u32) -> c_int;
}

/// Gives a socket that much room. One that is not given it works all the same, only slower.
fn widen(socket: &UnixStream) {
    const SOL_SOCKET: c_int = 0xffff;
    const SO_SNDBUF: c_int = 0x1001;
    // SAFETY: the descriptor is open for the call, and the value is an integer of the length given.
    unsafe { setsockopt(socket.as_raw_fd(), SOL_SOCKET, SO_SNDBUF, std::ptr::from_ref(&ROOM).cast(), size_of::<c_int>() as u32) };
}

fn open(timeout: Option<Duration>) -> Result<UnixStream> {
    let socket = UnixStream::connect(SOCKET)?;
    socket.set_read_timeout(timeout)?;
    socket.set_write_timeout(timeout)?;
    Ok(socket)
}

fn request(kind: &str, extra: Vec<(String, Value)>) -> Value {
    let mut entries = vec![
        ("MessageType".to_string(), kind.into()),
        ("ClientVersionString".to_string(), LABEL.into()),
        ("ProgName".to_string(), LABEL.into()),
        ("kLibUSBMuxVersion".to_string(), Value::Int(3)),
    ];
    entries.extend(extra);
    Value::Dict(entries)
}

fn send(socket: &mut UnixStream, message: &Value) -> Result<()> {
    let body = plist::to_xml(message);
    let mut packet = Vec::with_capacity(16 + body.len());
    packet.extend_from_slice(&((16 + body.len()) as u32).to_le_bytes());
    packet.extend_from_slice(&1u32.to_le_bytes()); // protocol version
    packet.extend_from_slice(&8u32.to_le_bytes()); // the payload is a property list
    packet.extend_from_slice(&1u32.to_le_bytes()); // tag, echoed in the reply
    packet.extend_from_slice(&body);
    socket.write_all(&packet)?;
    Ok(())
}

fn receive(socket: &mut UnixStream) -> Result<Value> {
    let mut header = [0u8; 16];
    socket.read_exact(&mut header)?;
    let length = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if !(16..=MAX_REPLY).contains(&length) {
        return Err(Error::Protocol("a multiplexer reply of an impossible length"));
    }
    let mut body = vec![0u8; length - 16];
    socket.read_exact(&mut body)?;
    plist::parse(&body)
}

/// A reply that only says whether the request worked.
fn expect_ok(reply: &Value) -> Result<()> {
    match reply.get("Number").and_then(Value::int) {
        Some(0) => Ok(()),
        Some(n) => Err(Error::Mux(n)),
        None => Err(Error::Protocol("a multiplexer reply without a result")),
    }
}

/// UDIDs of newer phones are written with a dash after the eighth character;
/// the multiplexer sometimes leaves it out.
fn normal_udid(serial: &str) -> String {
    if serial.len() == 24 && !serial.contains('-') {
        format!("{}-{}", &serial[..8], &serial[8..])
    } else {
        serial.to_string()
    }
}

fn device_from(entry: &Value) -> Option<Device> {
    let properties = entry.get("Properties")?;
    let id = entry.get("DeviceID").or_else(|| properties.get("DeviceID"))?.int()?;
    let serial = properties.str_at("SerialNumber")?;
    Some(Device {
        id: u32::try_from(id).ok()?,
        udid: normal_udid(serial),
        usb: properties.str_at("ConnectionType") != Some("Network"),
        is_ipad: properties.get("ProductID").and_then(Value::int) == Some(IPAD),
    })
}

/// Every phone the multiplexer knows about right now.
pub fn devices() -> Result<Vec<Device>> {
    let mut socket = open(Some(REQUEST_TIMEOUT))?;
    send(&mut socket, &request("ListDevices", Vec::new()))?;
    let reply = receive(&mut socket)?;
    let list = reply.get("DeviceList").and_then(Value::array).ok_or(Error::Protocol("no device list"))?;
    Ok(list.iter().filter_map(device_from).collect())
}

/// A byte stream to `port` on the phone.
pub fn connect(device: &Device, port: u16) -> Result<UnixStream> {
    let mut socket = open(Some(REQUEST_TIMEOUT))?;
    let extra = vec![
        ("DeviceID".to_string(), Value::Int(i64::from(device.id))),
        // The port travels in network byte order inside a little-endian field.
        ("PortNumber".to_string(), Value::Int(i64::from(port.swap_bytes()))),
    ];
    send(&mut socket, &request("Connect", extra))?;
    expect_ok(&receive(&mut socket)?)?;
    widen(&socket);
    socket.set_read_timeout(Some(STREAM_TIMEOUT))?;
    socket.set_write_timeout(Some(STREAM_TIMEOUT))?;
    Ok(socket)
}

/// The pairing this Mac holds for a phone, as the system stores it.
pub fn pair_record(udid: &str) -> Result<Value> {
    let mut socket = open(Some(REQUEST_TIMEOUT))?;
    send(&mut socket, &request("ReadPairRecord", vec![("PairRecordID".to_string(), udid.into())]))?;
    let reply = receive(&mut socket)?;
    match reply.get("PairRecordData").and_then(Value::data) {
        Some(data) => plist::parse(data),
        None => Err(Error::NotPaired),
    }
}

/// A subscription to phones being attached and detached.
pub struct Listener {
    socket: UnixStream,
}

/// Starts listening. Phones that are already attached are reported first.
pub fn listen() -> Result<Listener> {
    let mut socket = open(Some(REQUEST_TIMEOUT))?;
    send(&mut socket, &request("Listen", Vec::new()))?;
    expect_ok(&receive(&mut socket)?)?;
    socket.set_read_timeout(None)?;
    Ok(Listener { socket })
}

impl Listener {
    /// Waits for the next phone to come or go.
    pub fn next(&mut self) -> Result<Event> {
        loop {
            let message = receive(&mut self.socket)?;
            match message.str_at("MessageType") {
                Some("Attached") => {
                    if let Some(device) = device_from(&message) {
                        return Ok(Event::Attached(device));
                    }
                }
                Some("Detached") => {
                    if let Some(id) = message.get("DeviceID").and_then(Value::int).and_then(|n| u32::try_from(n).ok()) {
                        return Ok(Event::Detached(id));
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udids_get_their_dash() {
        assert_eq!(normal_udid("00008101000A1B2C3D4E5F60"), "00008101-000A1B2C3D4E5F60");
        assert_eq!(normal_udid("00008101-000A1B2C3D4E5F60"), "00008101-000A1B2C3D4E5F60");
        assert_eq!(normal_udid("0123456789abcdef0123456789abcdef01234567"), "0123456789abcdef0123456789abcdef01234567");
    }

    #[test]
    fn a_device_entry_is_read() {
        let entry = Value::dict([
            ("DeviceID", Value::Int(7)),
            ("MessageType", "Attached".into()),
            (
                "Properties",
                Value::dict([
                    ("ConnectionType", "USB".into()),
                    ("DeviceID", Value::Int(7)),
                    ("ProductID", Value::Int(4779)),
                    ("SerialNumber", "00008101000A1B2C3D4E5F60".into()),
                ]),
            ),
        ]);
        let device = device_from(&entry).unwrap();
        assert_eq!(device, Device { id: 7, udid: "00008101-000A1B2C3D4E5F60".into(), usb: true, is_ipad: true });
        assert!(device_from(&Value::dict([("DeviceID", Value::Int(7))])).is_none());
    }
}

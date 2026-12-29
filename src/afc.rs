//! AFC, the phone's file service: list, read and write files in the part of
//! the phone a service has been pointed at (the media folder, or one app's
//! documents).

use crate::tls::Stream;
use crate::{Error, Result};
use std::io::{Read, Write};

const MAGIC: &[u8; 8] = b"CFA6LPAA";
const HEADER: usize = 40;
/// The largest reply other than file data: a folder listing.
const MAX_REPLY: usize = 64 << 20;
/// How much file data is asked for, or sent, in one exchange. Measured over
/// a USB 2 cable: 64 KiB gives 24 MB/s, 1 MiB 38 MB/s, 4 MiB 39 MB/s, and
/// larger requests gain next to nothing.
pub const CHUNK: usize = 4 << 20;

mod op {
    pub const STATUS: u64 = 0x01;
    pub const DATA: u64 = 0x02;
    pub const READ_DIR: u64 = 0x03;
    pub const REMOVE_PATH: u64 = 0x08;
    pub const MAKE_DIR: u64 = 0x09;
    pub const GET_FILE_INFO: u64 = 0x0A;
    pub const GET_DEVICE_INFO: u64 = 0x0B;
    pub const FILE_OPEN: u64 = 0x0D;
    pub const FILE_OPEN_RESULT: u64 = 0x0E;
    pub const FILE_READ: u64 = 0x0F;
    pub const FILE_WRITE: u64 = 0x10;
    pub const FILE_CLOSE: u64 = 0x14;
    pub const RENAME_PATH: u64 = 0x18;
    pub const SET_FILE_TIME: u64 = 0x1E;
}

/// How a file is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Read = 1,
    /// Creates the file, or empties it when it exists.
    Write = 3,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Info {
    pub size: u64,
    pub is_dir: bool,
    pub is_link: bool,
    /// Last change, in nanoseconds since 1970.
    pub modified: u64,
    /// Creation, in nanoseconds since 1970.
    pub created: u64,
}

/// What the status numbers mean.
pub fn status_name(code: u64) -> &'static str {
    match code {
        0 => "no error",
        2 => "the request was not understood",
        4 => "read error",
        5 => "write error",
        7 => "invalid argument",
        8 => "not found",
        9 => "it is a folder",
        10 => "permission denied",
        11 => "the service is not connected",
        12 => "timed out",
        15 => "not supported",
        16 => "it already exists",
        17 => "it is busy",
        18 => "no space left on the iPhone",
        20 => "input/output error",
        33 => "the folder is not empty",
        _ => "unknown error",
    }
}

/// Joins a folder path and a name the way the phone writes paths.
pub fn join(folder: &str, name: &str) -> String {
    if folder.ends_with('/') {
        format!("{folder}{name}")
    } else {
        format!("{folder}/{name}")
    }
}

fn header(packet: u64, operation: u64, own: usize, data: usize) -> [u8; HEADER] {
    let mut h = [0u8; HEADER];
    h[..8].copy_from_slice(MAGIC);
    h[8..16].copy_from_slice(&((HEADER + own + data) as u64).to_le_bytes());
    h[16..24].copy_from_slice(&((HEADER + own) as u64).to_le_bytes());
    h[24..32].copy_from_slice(&packet.to_le_bytes());
    h[32..40].copy_from_slice(&operation.to_le_bytes());
    h
}

/// Reads a reply header: the operation and how many bytes follow it.
fn parse_header(h: &[u8; HEADER]) -> Result<(u64, u64)> {
    if &h[..8] != MAGIC {
        return Err(Error::Protocol("a file-service reply without its signature"));
    }
    let word = |at: usize| u64::from_le_bytes([h[at], h[at + 1], h[at + 2], h[at + 3], h[at + 4], h[at + 5], h[at + 6], h[at + 7]]);
    let (entire, own) = (word(8), word(16));
    if entire < HEADER as u64 || own < HEADER as u64 || own > entire {
        return Err(Error::Protocol("a file-service reply with impossible lengths"));
    }
    Ok((word(32), entire - HEADER as u64))
}

fn path_bytes(path: &str) -> Result<Vec<u8>> {
    if path.as_bytes().contains(&0) {
        return Err(Error::Afc(7));
    }
    let mut bytes = Vec::with_capacity(path.len() + 1);
    bytes.extend_from_slice(path.as_bytes());
    bytes.push(0);
    Ok(bytes)
}

/// Reads the `key\0value\0` pairs of a file-info reply.
fn parse_info(payload: &[u8]) -> Info {
    let mut info = Info::default();
    let mut parts = payload.split(|b| *b == 0);
    while let (Some(key), Some(value)) = (parts.next(), parts.next()) {
        let value = std::str::from_utf8(value).unwrap_or("");
        match key {
            b"st_size" => info.size = value.parse().unwrap_or(0),
            b"st_ifmt" => {
                info.is_dir = value == "S_IFDIR";
                info.is_link = value == "S_IFLNK";
            }
            b"st_mtime" => info.modified = value.parse().unwrap_or(0),
            b"st_birthtime" => info.created = value.parse().unwrap_or(0),
            _ => {}
        }
    }
    info
}

/// The names in a folder listing, without `.` and `..`.
fn parse_names(payload: &[u8]) -> Vec<String> {
    payload
        .split(|b| *b == 0)
        .filter(|name| !name.is_empty() && *name != b"." && *name != b"..")
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect()
}

/// One connection to the file service. Requests are answered in order, so a
/// connection serves one caller at a time.
pub struct Afc {
    stream: Stream,
    packet: u64,
}

impl Afc {
    pub fn new(stream: Stream) -> Afc {
        Afc { stream, packet: 0 }
    }

    fn send(&mut self, operation: u64, own: &[u8], data: &[u8]) -> Result<()> {
        // The header and the request's own bytes go out together. File data
        // follows from where it lies, without first being copied next to them.
        let mut head = Vec::with_capacity(HEADER + own.len());
        head.extend_from_slice(&header(self.packet, operation, own.len(), data.len()));
        head.extend_from_slice(own);
        self.packet += 1;
        self.stream.write_all(&head)?;
        if !data.is_empty() {
            self.stream.write_all(data)?;
        }
        self.stream.flush()?;
        Ok(())
    }

    fn receive_header(&mut self) -> Result<(u64, u64)> {
        let mut h = [0u8; HEADER];
        self.stream.read_exact(&mut h)?;
        parse_header(&h)
    }

    /// A reply read whole: its operation and everything after the header.
    fn receive(&mut self) -> Result<(u64, Vec<u8>)> {
        let (operation, length) = self.receive_header()?;
        if length > MAX_REPLY as u64 {
            return Err(Error::Protocol("a file-service reply that is too large"));
        }
        let mut payload = vec![0u8; length as usize];
        self.stream.read_exact(&mut payload)?;
        Ok((operation, payload))
    }

    fn status_of(payload: &[u8]) -> Error {
        match payload.get(..8) {
            Some(b) => Error::Afc(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])),
            None => Error::Protocol("a status without its number"),
        }
    }

    /// The reply to a request that returns nothing.
    fn expect_done(&mut self) -> Result<()> {
        let (operation, payload) = self.receive()?;
        match (operation, Self::status_of(&payload)) {
            (op::STATUS, Error::Afc(0)) => Ok(()),
            (op::STATUS, error) => Err(error),
            _ => Err(Error::Protocol("data where a status was expected")),
        }
    }

    /// The reply to a request that returns data.
    fn expect_data(&mut self, wanted: u64) -> Result<Vec<u8>> {
        let (operation, payload) = self.receive()?;
        if operation == wanted {
            Ok(payload)
        } else if operation == op::STATUS {
            Err(match Self::status_of(&payload) {
                Error::Afc(0) => Error::Protocol("a status where data was expected"),
                error => error,
            })
        } else {
            Err(Error::Protocol("a reply of an unexpected kind"))
        }
    }

    /// The names in a folder, in the phone's order.
    pub fn read_dir(&mut self, path: &str) -> Result<Vec<String>> {
        self.send(op::READ_DIR, &path_bytes(path)?, &[])?;
        Ok(parse_names(&self.expect_data(op::DATA)?))
    }

    pub fn info(&mut self, path: &str) -> Result<Info> {
        self.send(op::GET_FILE_INFO, &path_bytes(path)?, &[])?;
        Ok(parse_info(&self.expect_data(op::DATA)?))
    }

    /// Free space on the phone, in bytes.
    pub fn free_space(&mut self) -> Result<u64> {
        self.send(op::GET_DEVICE_INFO, &[], &[])?;
        let payload = self.expect_data(op::DATA)?;
        let mut parts = payload.split(|b| *b == 0);
        while let (Some(key), Some(value)) = (parts.next(), parts.next()) {
            if key == b"FSFreeBytes" {
                return std::str::from_utf8(value).ok().and_then(|v| v.parse().ok()).ok_or(Error::Protocol("free space that is not a number"));
            }
        }
        Err(Error::Protocol("no free space in the reply"))
    }

    /// Opens a file and returns its handle.
    pub fn open(&mut self, path: &str, mode: Mode) -> Result<u64> {
        let mut own = (mode as u64).to_le_bytes().to_vec();
        own.extend_from_slice(&path_bytes(path)?);
        self.send(op::FILE_OPEN, &own, &[])?;
        let payload = self.expect_data(op::FILE_OPEN_RESULT)?;
        match payload.get(..8) {
            Some(b) => Ok(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])),
            None => Err(Error::Protocol("no handle for the opened file")),
        }
    }

    /// Reads the next bytes of an open file into `buf`. Zero means the end.
    pub fn read(&mut self, handle: u64, buf: &mut [u8]) -> Result<usize> {
        let mut own = [0u8; 16];
        own[..8].copy_from_slice(&handle.to_le_bytes());
        own[8..].copy_from_slice(&(buf.len() as u64).to_le_bytes());
        self.send(op::FILE_READ, &own, &[])?;
        let (operation, length) = self.receive_header()?;
        if operation == op::DATA {
            if length > buf.len() as u64 {
                return Err(Error::Protocol("more file data than was asked for"));
            }
            let length = length as usize;
            self.stream.read_exact(&mut buf[..length])?;
            Ok(length)
        } else if operation == op::STATUS && length == 8 {
            let mut code = [0u8; 8];
            self.stream.read_exact(&mut code)?;
            Err(match u64::from_le_bytes(code) {
                0 => Error::Protocol("a status where file data was expected"),
                code => Error::Afc(code),
            })
        } else {
            Err(Error::Protocol("a reply of an unexpected kind"))
        }
    }

    /// Writes `data` at the current position of an open file.
    pub fn write(&mut self, handle: u64, data: &[u8]) -> Result<()> {
        self.send(op::FILE_WRITE, &handle.to_le_bytes(), data)?;
        self.expect_done()
    }

    pub fn close(&mut self, handle: u64) -> Result<()> {
        self.send(op::FILE_CLOSE, &handle.to_le_bytes(), &[])?;
        self.expect_done()
    }

    pub fn make_dir(&mut self, path: &str) -> Result<()> {
        self.send(op::MAKE_DIR, &path_bytes(path)?, &[])?;
        self.expect_done()
    }

    /// Removes a file, or a folder that is empty.
    pub fn remove(&mut self, path: &str) -> Result<()> {
        self.send(op::REMOVE_PATH, &path_bytes(path)?, &[])?;
        self.expect_done()
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let mut own = path_bytes(from)?;
        own.extend_from_slice(&path_bytes(to)?);
        self.send(op::RENAME_PATH, &own, &[])?;
        self.expect_done()
    }

    /// Sets a file's modification time, in nanoseconds since 1970.
    pub fn set_modified(&mut self, path: &str, time: u64) -> Result<()> {
        let mut own = time.to_le_bytes().to_vec();
        own.extend_from_slice(&path_bytes(path)?);
        self.send(op::SET_FILE_TIME, &own, &[])?;
        self.expect_done()
    }

    /// True when something exists at `path`.
    pub fn exists(&mut self, path: &str) -> Result<bool> {
        match self.info(path) {
            Ok(_) => Ok(true),
            Err(e) if e.is_not_found() => Ok(false),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_header_has_the_documented_layout() {
        let h = header(5, op::READ_DIR, 6, 0);
        assert_eq!(&h[..8], b"CFA6LPAA");
        assert_eq!(u64::from_le_bytes(h[8..16].try_into().unwrap()), 46);
        assert_eq!(u64::from_le_bytes(h[16..24].try_into().unwrap()), 46);
        assert_eq!(u64::from_le_bytes(h[24..32].try_into().unwrap()), 5);
        assert_eq!(u64::from_le_bytes(h[32..40].try_into().unwrap()), 3);
        let h = header(0, op::FILE_WRITE, 8, 1000);
        assert_eq!(u64::from_le_bytes(h[8..16].try_into().unwrap()), 1048);
        assert_eq!(u64::from_le_bytes(h[16..24].try_into().unwrap()), 48);
    }

    #[test]
    fn reply_headers_are_checked() {
        let good = header(1, op::DATA, 0, 12);
        assert_eq!(parse_header(&good).unwrap(), (op::DATA, 12));
        let mut wrong_magic = good;
        wrong_magic[0] = b'X';
        assert!(parse_header(&wrong_magic).is_err());
        let mut short = good;
        short[8..16].copy_from_slice(&10u64.to_le_bytes());
        assert!(parse_header(&short).is_err());
        let mut inverted = good;
        inverted[16..24].copy_from_slice(&1000u64.to_le_bytes());
        assert!(parse_header(&inverted).is_err());
    }

    #[test]
    fn file_info_is_read() {
        let payload = b"st_size\x001234\0st_blocks\x008\0st_nlink\x001\0st_ifmt\0S_IFREG\0st_mtime\x001700000000000000000\0st_birthtime\x001600000000000000000\0";
        let info = parse_info(payload);
        assert_eq!(info, Info { size: 1234, is_dir: false, is_link: false, modified: 1_700_000_000_000_000_000, created: 1_600_000_000_000_000_000 });
        assert!(parse_info(b"st_ifmt\0S_IFDIR\0").is_dir);
        assert!(parse_info(b"st_ifmt\0S_IFLNK\0LinkTarget\0x\0").is_link);
        assert_eq!(parse_info(b"st_size\0not a number\0st_ifmt"), Info::default());
        assert_eq!(parse_info(&[0xFF, 0, 0xFE, 0]), Info::default());
    }

    #[test]
    fn folder_listings_drop_the_dot_entries() {
        assert_eq!(parse_names(b".\0..\0DCIM\0Books\0"), vec!["DCIM".to_string(), "Books".to_string()]);
        assert!(parse_names(b"").is_empty());
    }

    #[test]
    fn paths_with_a_nul_are_refused() {
        assert!(matches!(path_bytes("a\0b"), Err(Error::Afc(7))));
        assert_eq!(path_bytes("/DCIM").unwrap(), b"/DCIM\0");
    }

    #[test]
    fn joining_paths() {
        assert_eq!(join("/", "DCIM"), "/DCIM");
        assert_eq!(join("/DCIM", "100APPLE"), "/DCIM/100APPLE");
    }
}

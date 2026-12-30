//! AFC, the phone's file service: list, read and write files in the part of
//! the phone a service has been pointed at (the media folder, or one app's
//! documents).

use crate::tls::Stream;
use crate::{digest, Error, Result};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::Arc;

#[cfg(any(test, feature = "dev"))]
pub mod standin;

const MAGIC: &[u8; 8] = b"CFA6LPAA";
const HEADER: usize = 40;
/// The largest reply other than file data: a folder listing.
const MAX_REPLY: usize = 64 << 20;
/// How much file data one request carries. With `AHEAD` requests under way,
/// 1 MiB is as fast as 4 MiB over a USB 3 cable.
pub const CHUNK: usize = 1 << 20;
/// How many requests for file data are under way at once on a connection.
/// The phone then has the next one at hand when it is done with the last.
/// Measured over a USB 3 cable: 149 MB/s with one, 347 with two, and no
/// more with three.
const AHEAD: usize = 2;
/// How many questions about files are sent before their answers are read.
/// Both have to fit in the buffers between here and the phone.
const QUESTIONS: usize = 64;
/// How many checksums are asked for over one connection. For each the phone's
/// service opens the file and never closes it (seen on iPadOS 27.3); after
/// 4,854 of them it could not open another. Apps' documents have a service of
/// their own for every connection, so there it is over when that is closed.
const CHECKSUMS: usize = 1_000;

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
    pub const FILE_SEEK: u64 = 0x11;
    pub const FILE_CLOSE: u64 = 0x14;
    pub const RENAME_PATH: u64 = 0x18;
    pub const SET_FILE_TIME: u64 = 0x1E;
    pub const CHECKSUM_OF_RANGE: u64 = 0x1F;
}

/// How a file is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Read = 1,
    /// Creates the file when it is not there, and leaves what is in it.
    Update = 2,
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

/// The status for a service that has as many files open as it can have.
pub const NO_RESOURCES: u64 = 3;
/// The status for a phone that is full.
pub const NO_SPACE: u64 = 18;
/// The status for a name that is in use.
pub const EXISTS: u64 = 16;

/// What the status numbers mean.
pub fn status_name(code: u64) -> &'static str {
    match code {
        0 => "no error",
        2 => "the request was not understood",
        NO_RESOURCES => "too many files are open",
        4 => "read error",
        5 => "write error",
        7 => "invalid argument",
        8 => "not found",
        9 => "it is a folder",
        10 => "permission denied",
        11 => "the service is not connected",
        12 => "timed out",
        15 => "not supported",
        EXISTS => "it already exists",
        17 => "it is busy",
        NO_SPACE => "no space left on the iPhone",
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
    /// How many files it left open on the phone.
    checksums: usize,
    /// Whether the phone is never to be asked for a checksum over it.
    spared: bool,
    share: Option<Arc<()>>,
}

impl Afc {
    pub fn new(stream: Stream) -> Afc {
        Afc { stream, packet: 0, checksums: 0, spared: false, share: None }
    }

    /// The same connection, but one that never asks for a checksum. For a
    /// service that goes on running when the connection is closed: the files
    /// that checksums leave open would add up in it until the phone is
    /// restarted, and at some point it could open no others.
    pub fn without_checksums(mut self) -> Afc {
        self.spared = true;
        self
    }

    /// Has the connection hold a share for as long as it is open. Whoever
    /// hands out the shares can tell by them how many connections there are.
    pub fn hold(&mut self, share: Arc<()>) {
        self.share = Some(share);
    }

    /// Whether anything was asked over it so far.
    pub fn was_used(&self) -> bool {
        self.packet > 0
    }

    /// Whether files are open on the phone until this connection is closed.
    /// One of them that is deleted takes up its room until then.
    pub fn holds_files(&self) -> bool {
        self.checksums > 0
    }

    /// Whether it is time for a new one in its place.
    pub fn is_worn(&self) -> bool {
        self.checksums >= CHECKSUMS
    }

    /// Whether it holds a share of `whole`.
    pub fn holds(&self, whole: &Arc<()>) -> bool {
        self.share.as_ref().is_some_and(|share| Arc::ptr_eq(share, whole))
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

    /// What `info` says of each of many files, in their order.
    pub fn infos(&mut self, paths: &[String]) -> Result<Vec<Result<Info>>> {
        self.each(op::GET_FILE_INFO, paths, parse_info)
    }

    /// What `read_dir` says of each of many folders, in their order.
    pub fn read_dirs(&mut self, paths: &[String]) -> Result<Vec<Result<Vec<String>>>> {
        self.each(op::READ_DIR, paths, parse_names)
    }

    /// Asks the same about each of many paths. The questions are sent some
    /// way ahead of the answers, so that the time a question takes to travel
    /// is not paid for every one. An error that ends the connection ends the
    /// whole; one about a single path stands in that path's place.
    fn each<T>(&mut self, operation: u64, paths: &[String], read: fn(&[u8]) -> T) -> Result<Vec<Result<T>>> {
        let mut answers = Vec::with_capacity(paths.len());
        for some in paths.chunks(QUESTIONS) {
            for path in some {
                self.send(operation, &path_bytes(path)?, &[])?;
            }
            for _ in some {
                match self.expect_data(op::DATA) {
                    Ok(payload) => answers.push(Ok(read(&payload))),
                    Err(Error::Afc(code)) => answers.push(Err(Error::Afc(code))),
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(answers)
    }

    /// The phone's own checksum of `length` bytes of a file, from `offset`
    /// on. `None` when this phone has none to give, or one of another kind.
    pub fn checksum(&mut self, path: &str, offset: u64, length: u64) -> Result<Option<[u8; digest::LENGTH]>> {
        if self.spared {
            return Ok(None);
        }
        let mut own = offset.to_le_bytes().to_vec();
        own.extend_from_slice(&length.to_le_bytes());
        own.extend_from_slice(&path_bytes(path)?);
        self.checksums += 1;
        self.send(op::CHECKSUM_OF_RANGE, &own, &[])?;
        let (operation, payload) = self.receive()?;
        match Self::status_of(&payload) {
            Error::Afc(NO_RESOURCES) if operation == op::STATUS => Err(Error::Afc(NO_RESOURCES)),
            _ => Ok(if operation == op::DATA { payload.try_into().ok() } else { None }),
        }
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

    /// Moves the position of an open file to `offset` from its start.
    pub fn seek(&mut self, handle: u64, offset: u64) -> Result<()> {
        // The second number says what the third one counts from: 0 is the start.
        let mut own = [0u8; 24];
        own[..8].copy_from_slice(&handle.to_le_bytes());
        own[16..].copy_from_slice(&offset.to_le_bytes());
        self.send(op::FILE_SEEK, &own, &[])?;
        self.expect_done()
    }

    /// Asks for the next `length` bytes of an open file. More can be asked
    /// for before the first are taken: the phone then reads on while what
    /// it has read is on its way. Every question needs its `take_read`.
    pub fn ask_read(&mut self, handle: u64, length: usize) -> Result<()> {
        let mut own = [0u8; 16];
        own[..8].copy_from_slice(&handle.to_le_bytes());
        own[8..].copy_from_slice(&(length as u64).to_le_bytes());
        self.send(op::FILE_READ, &own, &[])
    }

    /// Takes the bytes that were asked for first. Zero means the end of the file.
    pub fn take_read(&mut self, buf: &mut [u8]) -> Result<usize> {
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

    /// Reads the next bytes of an open file into `buf`. Zero means the end.
    pub fn read(&mut self, handle: u64, buf: &mut [u8]) -> Result<usize> {
        self.ask_read(handle, buf.len())?;
        self.take_read(buf)
    }

    /// Sends `data` for the current position of an open file. More can be
    /// sent before the phone has answered; every piece needs its `take_write`.
    pub fn ask_write(&mut self, handle: u64, data: &[u8]) -> Result<()> {
        self.send(op::FILE_WRITE, &handle.to_le_bytes(), data)
    }

    /// Whether the piece that was sent first has been written.
    pub fn take_write(&mut self) -> Result<()> {
        self.expect_done()
    }

    /// Reads `length` bytes from the current position of an open file and
    /// hands them to `take`, a piece of at most `buffer`'s size at a time.
    /// `Error::Short` when the file ends before that. After an error of
    /// `take`, or one the phone reports, the connection is still in step.
    pub fn read_through(&mut self, handle: u64, length: u64, buffer: &mut [u8], mut take: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let mut under_way: VecDeque<usize> = VecDeque::with_capacity(AHEAD);
        let mut left = length;
        let mut trouble = None;
        loop {
            while trouble.is_none() && left > 0 && under_way.len() < AHEAD {
                let piece = left.min(buffer.len() as u64) as usize;
                self.ask_read(handle, piece)?;
                under_way.push_back(piece);
                left -= piece as u64;
            }
            let Some(asked) = under_way.pop_front() else { return trouble.map_or(Ok(()), Err) };
            match self.take_read(&mut buffer[..asked]) {
                Ok(0) => trouble = trouble.or(Some(Error::Short)),
                Ok(n) => {
                    // What an answer leaves out is asked for again; the next one goes on from where it ended.
                    left += (asked - n) as u64;
                    if trouble.is_none() {
                        trouble = take(&buffer[..n]).err();
                    }
                }
                Err(Error::Afc(code)) => trouble = trouble.or(Some(Error::Afc(code))),
                Err(error) => return Err(error),
            }
        }
    }

    /// Writes `length` bytes from the current position of an open file on.
    /// `fill` puts each piece into the buffer it is handed. After an error of
    /// `fill`, or one the phone reports, the connection is still in step.
    pub fn write_through(&mut self, handle: u64, length: u64, buffer: &mut [u8], mut fill: impl FnMut(&mut [u8]) -> Result<()>) -> Result<()> {
        let mut under_way = 0;
        let mut left = length;
        let mut trouble = None;
        loop {
            while trouble.is_none() && left > 0 && under_way < AHEAD {
                let piece = left.min(buffer.len() as u64) as usize;
                match fill(&mut buffer[..piece]) {
                    Ok(()) => {
                        self.ask_write(handle, &buffer[..piece])?;
                        under_way += 1;
                        left -= piece as u64;
                    }
                    Err(error) => trouble = Some(error),
                }
            }
            if under_way == 0 {
                return trouble.map_or(Ok(()), Err);
            }
            match self.take_write() {
                Ok(()) => {}
                Err(Error::Afc(code)) => trouble = trouble.or(Some(Error::Afc(code))),
                Err(error) => return Err(error),
            }
            under_way -= 1;
        }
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

    /// The other end of a connection: answers each request with what `answer` makes of its
    /// operation, its own bytes and its data. The answer is an operation and a payload.
    fn phone(mut answer: impl FnMut(u64, &[u8], &[u8]) -> (u64, Vec<u8>) + Send + 'static) -> Afc {
        let (ours, mut theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            let mut h = [0u8; HEADER];
            while theirs.read_exact(&mut h).is_ok() {
                let word = |at: usize| u64::from_le_bytes(h[at..at + 8].try_into().unwrap()) as usize;
                let mut rest = vec![0u8; word(8) - HEADER];
                theirs.read_exact(&mut rest).unwrap();
                let (own, data) = rest.split_at(word(16) - HEADER);
                let (operation, payload) = answer(word(32) as u64, own, data);
                let mut reply = header(word(24) as u64, operation, 0, payload.len()).to_vec();
                reply.extend_from_slice(&payload);
                if theirs.write_all(&reply).is_err() {
                    return;
                }
            }
        });
        Afc::new(Stream::Plain(ours))
    }

    fn status(code: u64) -> (u64, Vec<u8>) {
        (op::STATUS, code.to_le_bytes().to_vec())
    }

    #[test]
    fn a_file_is_read_in_order_also_when_answers_are_short() {
        let content: Vec<u8> = (0..10_000u32).map(|n| (n * 31) as u8).collect();
        let (served, mut at) = (content.clone(), 0);
        let mut afc = phone(move |operation, own, _| {
            assert_eq!(operation, op::FILE_READ);
            let asked = u64::from_le_bytes(own[8..16].try_into().unwrap()) as usize;
            // Now and then less than was asked for.
            let n = if at % 3 == 0 { asked } else { asked / 2 + 1 }.min(served.len() - at);
            at += n;
            (op::DATA, served[at - n..at].to_vec())
        });
        let mut got = Vec::new();
        afc.read_through(1, 9_000, &mut [0; 700], |data| {
            got.extend_from_slice(data);
            Ok(())
        })
        .unwrap();
        assert_eq!(got, content[..9_000]);
        // A file that ends early is not taken for a whole one.
        assert!(matches!(afc.read_through(1, 5_000, &mut [0; 700], |_| Ok(())), Err(Error::Short)));
    }

    #[test]
    fn a_connection_stays_in_step_after_a_copy_was_given_up() {
        let mut afc = phone(|operation, _, _| match operation {
            op::FILE_READ => (op::DATA, vec![7; 100]),
            op::FILE_WRITE => status(NO_SPACE),
            _ => (op::DATA, b"st_size\x0042\0".to_vec()),
        });
        let mut pieces = 0;
        let given_up = afc.read_through(1, 1_000, &mut [0; 100], |_| {
            pieces += 1;
            if pieces == 3 { Err(Error::Cancelled) } else { Ok(()) }
        });
        assert!(matches!(given_up, Err(Error::Cancelled)));
        assert_eq!(pieces, 3);
        // The next answer is the one to the next question, not a piece that was still on its way.
        assert_eq!(afc.info("/x").unwrap().size, 42);
        assert!(matches!(afc.write_through(1, 1_000, &mut [0; 100], |_| Ok(())), Err(Error::Afc(NO_SPACE))));
        assert_eq!(afc.info("/x").unwrap().size, 42);
        assert!(matches!(afc.write_through(1, 1_000, &mut [0; 100], |_| Err(Error::Changed)), Err(Error::Changed)));
        assert_eq!(afc.info("/x").unwrap().size, 42);
    }

    #[test]
    fn many_files_are_asked_about_at_once_and_answered_in_order() {
        let mut afc = phone(|_, own, _| {
            let path = std::str::from_utf8(&own[..own.len() - 1]).unwrap();
            match path.strip_prefix("/f").and_then(|n| n.parse::<u64>().ok()) {
                Some(n) if n % 10 == 3 => status(8),
                Some(n) => (op::DATA, format!("st_size\0{n}\0").into_bytes()),
                None => status(7),
            }
        });
        let paths: Vec<String> = (0..200).map(|n| format!("/f{n}")).collect();
        let infos = afc.infos(&paths).unwrap();
        assert_eq!(infos.len(), 200);
        for (n, info) in infos.iter().enumerate() {
            match info {
                Ok(info) => assert_eq!(info.size, n as u64),
                Err(error) => assert!(error.is_not_found() && n % 10 == 3),
            }
        }
    }

    #[test]
    fn a_phone_without_checksums_is_no_error() {
        let mut none = phone(|_, _, _| status(15));
        assert_eq!(none.checksum("/x", 0, 10).unwrap(), None);
        // One of another kind can't be compared.
        let mut other = phone(|_, _, _| (op::DATA, vec![1; 32]));
        assert_eq!(other.checksum("/x", 0, 10).unwrap(), None);
        let mut same = phone(|_, _, _| (op::DATA, vec![1; 20]));
        assert_eq!(same.checksum("/x", 0, 10).unwrap(), Some([1; 20]));
    }

    #[test]
    fn joining_paths() {
        assert_eq!(join("/", "DCIM"), "/DCIM");
        assert_eq!(join("/DCIM", "100APPLE"), "/DCIM/100APPLE");
    }
}

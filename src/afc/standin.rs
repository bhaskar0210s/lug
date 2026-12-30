//! A phone made of a folder on this Mac, for the tests and for trying the
//! window without a phone. It answers the file service's requests the way a
//! phone does, and can be told to go wrong in the ways a phone or a cable does.

use super::{header, op, Afc, EXISTS, HEADER, NO_RESOURCES, NO_SPACE};
use crate::digest::Digest;
use crate::tls::Stream;
use crate::{Error, Result};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

/// What goes wrong, and when. All zero is a phone in good order.
#[derive(Default)]
pub struct Faults {
    /// The connection breaks once this many more bytes of file data went over it; 0 is never.
    pub cut_after: AtomicU64,
    /// How often in a row it breaks that way.
    pub cuts: AtomicUsize,
    /// How many of the next pieces of file data arrive with a byte changed, in
    /// either direction, and never twice in the same way.
    pub spoiled: AtomicUsize,
    /// How many bytes of file data went over all connections so far.
    pub moved: AtomicU64,
    /// How many bytes can still be written, when it is not 0. The one after them finds the phone full.
    pub room: AtomicU64,
    /// The phone has no checksums.
    pub no_checksums: AtomicBool,
    /// A question for a checksum breaks the connection.
    pub checksums_break: AtomicBool,
    /// Answers to reads carry only half of what was asked for.
    pub short_answers: AtomicBool,
    /// The phone is not there: no new connection is made.
    pub away: AtomicBool,
    /// How many bytes of file data one connection carries in a second; 0 is as many as it can.
    pub speed: AtomicU64,
    /// How many connections were made, how many of them are open, and how many ever were at once.
    pub connections: AtomicUsize,
    pub open: AtomicUsize,
    pub peak: AtomicUsize,
    /// How many can be open at once, when it is not 0. One more is turned down.
    pub most: AtomicUsize,
    /// How many milliseconds it takes to make one.
    pub delay: AtomicU64,
    /// So many of the connections made first are broken, whoever has them.
    pub dead: AtomicUsize,
    /// File data that begins with these bytes breaks the connection, in either direction.
    pub breaks_on: Mutex<Vec<u8>>,
    /// How many files one connection can have open, when it is not 0. As on a
    /// phone, every checksum leaves one open until the connection ends.
    pub most_files: AtomicUsize,
    /// Done once, when the first file data has gone over a connection.
    pub meanwhile: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Done once, when a connection breaks.
    pub at_cut: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// The phone.
#[derive(Clone)]
pub struct StandIn {
    root: PathBuf,
    pub faults: Arc<Faults>,
}

impl StandIn {
    /// A phone whose files are those in `root`.
    pub fn new(root: &Path) -> StandIn {
        StandIn { root: root.to_path_buf(), faults: Arc::default() }
    }

    /// The same phone, with only what is in `folder` of it to be seen.
    pub fn inside(&self, folder: &str) -> StandIn {
        StandIn { root: self.root.join(folder), faults: self.faults.clone() }
    }

    /// A new connection to it.
    pub fn connect(&self) -> Result<Afc> {
        if self.faults.away.load(Ordering::SeqCst) {
            return Err(Error::Mux(2));
        }
        std::thread::sleep(Duration::from_millis(self.faults.delay.load(Ordering::SeqCst)));
        let most = self.faults.most.load(Ordering::SeqCst);
        let open = self.faults.open.fetch_add(1, Ordering::SeqCst) + 1;
        if most > 0 && open > most {
            self.faults.open.fetch_sub(1, Ordering::SeqCst);
            return Err(Error::Lockdown("ServiceLimit".to_string()));
        }
        self.faults.peak.fetch_max(open, Ordering::SeqCst);
        let number = self.faults.connections.fetch_add(1, Ordering::SeqCst) + 1;
        let (ours, theirs) = UnixStream::pair()?;
        let mut service = Service { root: self.root.clone(), faults: self.faults.clone(), number, files: HashMap::new(), left_open: 0, next: 1 };
        std::thread::spawn(move || {
            let _ = service.serve(theirs);
            service.faults.open.fetch_sub(1, Ordering::SeqCst);
        });
        Ok(Afc::new(Stream::Plain(ours)))
    }
}

/// One connection, from the phone's side.
struct Service {
    root: PathBuf,
    faults: Arc<Faults>,
    /// Which of the connections it is, counted from 1.
    number: usize,
    files: HashMap<u64, fs::File>,
    left_open: usize,
    next: u64,
}

type Answer = std::result::Result<(u64, Vec<u8>), u64>;

const DONE: Answer = Ok((op::STATUS, Vec::new()));

fn code(error: &std::io::Error) -> u64 {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::NotFound => 8,
        ErrorKind::PermissionDenied => 10,
        ErrorKind::AlreadyExists => EXISTS,
        ErrorKind::DirectoryNotEmpty => 33,
        ErrorKind::StorageFull => NO_SPACE,
        _ => 20,
    }
}

fn number(bytes: &[u8], at: usize) -> u64 {
    bytes.get(at..at + 8).and_then(|b| b.try_into().ok()).map_or(0, u64::from_le_bytes)
}

/// Counts one off `counter`. False when it was at zero.
fn one_off(counter: &AtomicUsize) -> bool {
    counter.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok()
}

/// Changes a byte of `data` if it is the turn of this piece.
fn spoil(data: &mut [u8], turns: &AtomicUsize) {
    if let Some(first) = data.first_mut() {
        if one_off(turns) {
            *first ^= (turns.load(Ordering::SeqCst) % 255 + 1) as u8;
        }
    }
}

impl Service {
    fn serve(&mut self, mut stream: UnixStream) -> std::io::Result<()> {
        loop {
            let mut h = [0u8; HEADER];
            stream.read_exact(&mut h)?;
            let mut rest = vec![0u8; number(&h, 8) as usize - HEADER];
            stream.read_exact(&mut rest)?;
            let (own, data) = rest.split_at(number(&h, 16) as usize - HEADER);
            let operation = number(&h, 32);
            if self.number <= self.faults.dead.load(Ordering::SeqCst) {
                return Ok(());
            }
            if operation == op::CHECKSUM_OF_RANGE && self.faults.checksums_break.load(Ordering::SeqCst) {
                return Ok(());
            }
            let answer = self.answer(operation, own, data);
            let moved = data.len() + answer.as_ref().map_or(0, |(_, payload)| if operation == op::FILE_READ { payload.len() } else { 0 });
            if moved > 0 {
                self.faults.moved.fetch_add(moved as u64, Ordering::SeqCst);
                let meanwhile = self.faults.meanwhile.lock().ok().and_then(|mut some| some.take());
                if let Some(meanwhile) = meanwhile {
                    meanwhile();
                }
            }
            let breaks_on = self.faults.breaks_on.lock().map(|bytes| bytes.clone()).unwrap_or_default();
            if moved > 0 && !breaks_on.is_empty() {
                let read = answer.as_ref().map_or(&[][..], |(_, payload)| payload);
                if data.starts_with(&breaks_on) || operation == op::FILE_READ && read.starts_with(&breaks_on) {
                    return Ok(());
                }
            }
            let speed = self.faults.speed.load(Ordering::SeqCst);
            if moved > 0 && speed > 0 {
                std::thread::sleep(Duration::from_secs_f64(moved as f64 / speed as f64));
            }
            if moved > 0 && self.is_cut(moved as u64) {
                let at_cut = self.faults.at_cut.lock().ok().and_then(|mut some| some.take());
                if let Some(at_cut) = at_cut {
                    at_cut();
                }
                return Ok(());
            }
            let (operation, payload) = match answer {
                Ok((op::STATUS, _)) => (op::STATUS, 0u64.to_le_bytes().to_vec()),
                Ok(data) => data,
                Err(code) => (op::STATUS, code.to_le_bytes().to_vec()),
            };
            stream.write_all(&header(number(&h, 24), operation, 0, payload.len()))?;
            stream.write_all(&payload)?;
        }
    }

    /// Whether the connection breaks with these bytes.
    fn is_cut(&self, moved: u64) -> bool {
        let faults = &self.faults;
        if faults.cuts.load(Ordering::SeqCst) == 0 {
            return false;
        }
        // Several connections count at the same time.
        match faults.cut_after.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| (moved < left).then(|| left - moved)) {
            Ok(_) | Err(0) => false,
            Err(_) => one_off(&faults.cuts),
        }
    }

    /// Where a path of the phone is on this Mac.
    fn place(&self, path: &[u8]) -> std::result::Result<PathBuf, u64> {
        let path = path.split(|b| *b == 0).next().unwrap_or_default();
        let path = std::str::from_utf8(path).map_err(|_| 7u64)?;
        Ok(self.root.join(path.trim_start_matches('/')))
    }

    fn answer(&mut self, operation: u64, own: &[u8], data: &[u8]) -> Answer {
        let most = self.faults.most_files.load(Ordering::SeqCst);
        if matches!(operation, op::READ_DIR | op::FILE_OPEN | op::CHECKSUM_OF_RANGE) && most > 0 && self.files.len() + self.left_open >= most {
            return Err(NO_RESOURCES);
        }
        match operation {
            op::READ_DIR => {
                let mut names = b".\0..\0".to_vec();
                for entry in fs::read_dir(self.place(own)?).map_err(|e| code(&e))?.flatten() {
                    names.extend_from_slice(entry.file_name().as_encoded_bytes());
                    names.push(0);
                }
                Ok((op::DATA, names))
            }
            op::GET_FILE_INFO => {
                let meta = self.place(own)?.symlink_metadata().map_err(|e| code(&e))?;
                let kind = if meta.is_dir() {
                    "S_IFDIR"
                } else if meta.is_symlink() {
                    "S_IFLNK"
                } else {
                    "S_IFREG"
                };
                let modified = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();
                let created = meta.st_birthtime() * 1_000_000_000 + meta.st_birthtime_nsec();
                Ok((op::DATA, format!("st_size\0{}\0st_ifmt\0{kind}\0st_mtime\0{modified}\0st_birthtime\0{created}\0", meta.len()).into_bytes()))
            }
            op::GET_DEVICE_INFO => {
                let room = self.faults.room.load(Ordering::SeqCst);
                Ok((op::DATA, format!("Model\0StandIn\0FSFreeBytes\0{}\0", if room == 0 { 64 << 30 } else { room }).into_bytes()))
            }
            op::FILE_OPEN => {
                let mut options = fs::OpenOptions::new();
                match number(own, 0) {
                    1 => options.read(true),
                    2 => options.read(true).write(true).create(true),
                    3 => options.write(true).create(true).truncate(true),
                    _ => return Err(7),
                };
                let file = options.open(self.place(&own[8..])?).map_err(|e| code(&e))?;
                let handle = self.next;
                self.next += 1;
                self.files.insert(handle, file);
                Ok((op::FILE_OPEN_RESULT, handle.to_le_bytes().to_vec()))
            }
            op::FILE_READ => {
                let mut length = number(own, 8);
                if self.faults.short_answers.load(Ordering::SeqCst) {
                    length = length.div_ceil(2);
                }
                let mut bytes = Vec::with_capacity(length as usize);
                self.files.get(&number(own, 0)).ok_or(7u64)?.take(length).read_to_end(&mut bytes).map_err(|e| code(&e))?;
                spoil(&mut bytes, &self.faults.spoiled);
                Ok((op::DATA, bytes))
            }
            op::FILE_WRITE => {
                let room = &self.faults.room;
                let left = room.load(Ordering::SeqCst);
                if left > 0 {
                    if data.len() as u64 >= left {
                        return Err(NO_SPACE);
                    }
                    room.store(left - data.len() as u64, Ordering::SeqCst);
                }
                let mut data = data.to_vec();
                spoil(&mut data, &self.faults.spoiled);
                self.files.get_mut(&number(own, 0)).ok_or(7u64)?.write_all(&data).map_err(|e| code(&e))?;
                DONE
            }
            op::FILE_SEEK => {
                self.files.get_mut(&number(own, 0)).ok_or(7u64)?.seek(SeekFrom::Start(number(own, 16))).map_err(|e| code(&e))?;
                DONE
            }
            op::FILE_CLOSE => self.files.remove(&number(own, 0)).map_or(Err(7), |_| DONE),
            op::MAKE_DIR => fs::create_dir(self.place(own)?).map_or_else(|e| Err(code(&e)), |()| DONE),
            op::REMOVE_PATH => {
                let path = self.place(own)?;
                let is_dir = path.symlink_metadata().map_err(|e| code(&e))?.is_dir();
                let removed = if is_dir { fs::remove_dir(path) } else { fs::remove_file(path) };
                removed.map_or_else(|e| Err(code(&e)), |()| DONE)
            }
            op::RENAME_PATH => {
                let second = own.iter().position(|b| *b == 0).ok_or(7u64)? + 1;
                // Like the phone, this replaces what is there.
                fs::rename(self.place(own)?, self.place(&own[second..])?).map_or_else(|e| Err(code(&e)), |()| DONE)
            }
            op::SET_FILE_TIME => {
                let file = fs::File::open(self.place(&own[8..])?).map_err(|e| code(&e))?;
                file.set_modified(UNIX_EPOCH + Duration::from_nanos(number(own, 0))).map_or_else(|e| Err(code(&e)), |()| DONE)
            }
            op::CHECKSUM_OF_RANGE if !self.faults.no_checksums.load(Ordering::SeqCst) => {
                self.left_open += 1;
                let (offset, length) = (number(own, 0), number(own, 8));
                let mut file = fs::File::open(self.place(&own[16..])?).map_err(|e| code(&e))?;
                if file.metadata().map_err(|e| code(&e))?.len() < offset + length {
                    return Err(7);
                }
                file.seek(SeekFrom::Start(offset)).map_err(|e| code(&e))?;
                let (mut left, mut piece, mut digest) = (file.take(length), [0u8; 16 << 10], Digest::default());
                loop {
                    match left.read(&mut piece).map_err(|e| code(&e))? {
                        0 => return Ok((op::DATA, digest.finish().to_vec())),
                        n => digest.add(&piece[..n]),
                    }
                }
            }
            _ => Err(15),
        }
    }
}

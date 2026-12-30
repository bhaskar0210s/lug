//! Copying files between the phone and the Mac, in either direction, with a
//! running count and a way to stop.
//!
//! Several parts of a file, and several files, are on their way at once, each
//! over a connection of its own. How many there are is what was measured to
//! be fastest; that one more is not to be had never fails a copy.
//!
//! What arrives is what was there, or nothing. A file is copied in parts,
//! and the phone's own checksum of every part has to be the one of what was
//! read or written here; a part that differs is copied again. In the gallery
//! the phone had better not be asked for checksums. There a copy is read back
//! from the Mac's disk and has to come to the fingerprint the photo library
//! has of the original; without one, the file is read a second time. Until
//! it is complete a file has a hidden name, and a folder is called
//! incomplete, so what has its real name is always whole. Nothing is
//! overwritten: a copy that would land on an existing name gets a number
//! added instead.

use crate::afc::{self, Afc, Mode, CHUNK};
use crate::block::Block;
use crate::digest::{self, Digest, Fingerprint};
use crate::disk::{self, Disk};
use crate::gallery;
use crate::{Error, Result};
use std::collections::HashSet;
use std::ffi::{c_char, c_int, c_uint, CString};
use std::fs;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::macos::fs::FileTimesExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread::{self, Scope};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How much of a file is checked at a time, and copied again when it differs.
const PART: u64 = if cfg!(test) { 40_000 } else { 64 << 20 };
/// How much of it goes over the cable in one request.
const PIECE: usize = if cfg!(test) { 7_000 } else { CHUNK };
/// How many parts are copied at once, each over a connection of its own.
/// Measured over a USB 3 cable, checks included: from an iPad 450 MB/s with
/// one, 605 with three, 636 with four and 591 with six; to it 330 with one,
/// 525 with three, 556 with four and 539 with six.
const LANES: usize = 4;
/// How many files are copied at once. To open, check and name a file takes
/// the phone some 20 ms, in which it can move the data of others. Measured
/// with photos of 2.5 MB: to an iPad 109 MB/s one after the other, 507 with
/// four and 588 with six at once; from it 408 with two, 605 and 637.
pub const FILES: usize = 6;
/// How often a part is tried before the copy is given up.
const TRIES: usize = 3;
/// How many files in a row may break every connection before the fault is
/// looked for in the phone and no longer in the files.
const BREAKS: usize = 3;
/// How often a file that is being written to is copied in the hope that it is done.
const TRIES_CHANGED: usize = 2;
/// A cut-off copy is cleared away once nothing was written to it for this long.
const STALE: Duration = Duration::from_secs(60);

extern "C" {
    fn fsync(fd: c_int) -> c_int;
}

/// Hands a file's data to the disk. This does not wait for the disk to
/// empty its own cache, which `File::sync_all` does on a Mac at a cost of
/// several milliseconds a file.
fn flush_to_disk(file: &fs::File) -> Result<()> {
    // SAFETY: the descriptor belongs to `file`, which is open for the call.
    match unsafe { fsync(file.as_raw_fd()) } {
        0 => Ok(()),
        _ => Err(Error::Mac(std::io::Error::last_os_error())),
    }
}

/// Where a copy gets its connections to a part of the phone's files from:
/// one for each thing it does at the same time.
pub trait Line: Sync {
    /// A connection that nobody else is using.
    fn take(&self) -> Result<Afc>;
    /// Takes back a connection that can serve further requests.
    fn give(&self, afc: Afc);
    /// One more connection, to do something at the same time as others do.
    /// `None` when there is none to be had, or when `wanted` turns false
    /// before there is one.
    fn more(&self, wanted: &dyn Fn() -> bool) -> Option<Afc> {
        if wanted() {
            self.take().ok()
        } else {
            None
        }
    }
    /// Whether the phone may be asked for checksums over this line. Each of
    /// them leaves a file open on the phone for as long as the service that
    /// gives it is running.
    fn has_checksums(&self) -> bool {
        true
    }
}

/// The simplest line opens a new connection every time.
impl<F: Fn() -> Result<Afc> + Sync> Line for F {
    fn take(&self) -> Result<Afc> {
        self()
    }

    fn give(&self, _afc: Afc) {}
}

/// Does `work` on a connection, and once more on another when that breaks.
pub fn on_line<T>(line: &dyn Line, mut work: impl FnMut(&mut Afc) -> Result<T>) -> Result<T> {
    let mut second = false;
    loop {
        let mut afc = line.take()?;
        let was_used = afc.was_used();
        let result = work(&mut afc);
        match &result {
            // It may have been broken or worn out before. There are only so many of those.
            Err(error) if error.is_broken_connection() && was_used => {}
            Err(error) if error.is_broken_connection() && !second => second = true,
            Err(error) if !error.is_in_step() => return result,
            _ => {
                line.give(afc);
                return result;
            }
        }
    }
}

/// A line that keeps one connection at hand, for one who copies file after file.
struct Kept<'a> {
    line: &'a dyn Line,
    afc: Mutex<Option<Afc>>,
}

impl Kept<'_> {
    fn new(line: &dyn Line, afc: Option<Afc>) -> Kept<'_> {
        Kept { line, afc: Mutex::new(afc) }
    }
}

impl Line for Kept<'_> {
    fn take(&self) -> Result<Afc> {
        let kept = self.afc.lock().unwrap_or_else(|e| e.into_inner()).take();
        kept.map_or_else(|| self.line.take(), Ok)
    }

    fn give(&self, afc: Afc) {
        if afc.is_worn() {
            return self.line.give(afc);
        }
        let before = self.afc.lock().unwrap_or_else(|e| e.into_inner()).replace(afc);
        if let Some(before) = before {
            self.line.give(before);
        }
    }

    fn more(&self, wanted: &dyn Fn() -> bool) -> Option<Afc> {
        self.line.more(wanted)
    }

    fn has_checksums(&self) -> bool {
        self.line.has_checksums()
    }
}

impl Drop for Kept<'_> {
    fn drop(&mut self) {
        let kept = self.afc.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(afc) = kept {
            self.line.give(afc);
        }
    }
}

/// Does `work` for every one of `tasks`, up to `at_once` of them at the same
/// time, each with a connection of its own. False when it was for any. An
/// error is one that the rest would run into too, and ends all of it.
pub fn side_by_side<T: Sync>(line: &dyn Line, tasks: &[T], at_once: usize, work: impl Fn(&dyn Line, &T) -> Result<bool> + Sync) -> Result<bool> {
    let next = AtomicUsize::new(0);
    let is_whole = AtomicBool::new(true);
    let problem: Mutex<Option<Error>> = Mutex::new(None);
    let are_left = || next.load(Ordering::Relaxed) < tasks.len();
    let go = |line: &dyn Line| {
        while let Some(task) = tasks.get(next.fetch_add(1, Ordering::Relaxed)) {
            match work(line, task) {
                Ok(true) => {}
                Ok(false) => is_whole.store(false, Ordering::Relaxed),
                Err(error) => {
                    next.store(tasks.len(), Ordering::Relaxed);
                    problem.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(error);
                }
            }
        }
    };
    thread::scope(|scope| {
        for _ in 1..at_once.min(tasks.len()) {
            scope.spawn(|| {
                // The others have begun; when this one's connection is there, it joins them.
                if let Some(afc) = line.more(&are_left) {
                    go(&Kept::new(line, Some(afc)));
                }
            });
        }
        go(&Kept::new(line, None));
    });
    match problem.into_inner().unwrap_or_else(|e| e.into_inner()) {
        Some(error) => Err(error),
        None => Ok(is_whole.into_inner()),
    }
}

/// How many of the files at a place on the Mac are copied at once.
pub fn files_at_once(place: &Path) -> usize {
    let disk = fs::File::open(place).ok().and_then(|place| Disk::of(&place));
    if disk.is_some_and(|disk| disk.is_nimble()) {
        FILES
    } else {
        1
    }
}

/// How many files are being copied at this moment, in either direction.
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// True while a file is being copied. After the copies were told to stop,
/// this turning false says that they have tidied up after themselves.
pub fn in_flight() -> bool {
    IN_FLIGHT.load(Ordering::SeqCst) > 0
}

/// Counts one file, or one drop, as being copied for as long as it lives.
pub struct Flight(());

impl Flight {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Flight {
        IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
        Flight(())
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How far a batch of copies has come. Shared with the window, which shows it.
#[derive(Debug, Default)]
pub struct Progress {
    pub bytes_done: AtomicU64,
    pub bytes_total: AtomicU64,
    pub files_done: AtomicU64,
    pub files_total: AtomicU64,
    /// Files that could not be copied; `problems` says why.
    pub files_failed: AtomicU64,
    /// Copies that wait for the phone to be connected again.
    pub waiting: AtomicUsize,
    /// How many parts are being copied at this moment, of all files together.
    lanes: AtomicUsize,
    /// Links and other things that hold no data of their own and were not copied.
    pub left_out: AtomicU64,
    /// Set when the phone had no checksum to give, so that a copy is only as long as the original.
    unchecked: AtomicBool,
    /// How often in a row a connection broke while the phone was asked for a
    /// checksum. A phone that can't take the question would break it each
    /// time; then it is no longer asked.
    broken_checks: AtomicUsize,
    /// How many files in a row broke every connection they were copied over.
    breaks: AtomicUsize,
    problems: Mutex<Vec<String>>,
    /// When the first copy began, and when the last one that is done was.
    times: Mutex<Option<(Instant, Instant)>>,
    cancelled: AtomicBool,
}

impl Progress {
    /// Asks the copies using this progress to stop at the next chunk.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Adds work that is about to start to the totals.
    pub fn expect(&self, bytes: u64, files: u64) {
        self.bytes_total.fetch_add(bytes, Ordering::Relaxed);
        self.files_total.fetch_add(files, Ordering::Relaxed);
    }

    /// Notes that something could not be copied, and why. The rest goes on;
    /// `bytes` and `files` are what was expected of it.
    pub fn failed(&self, name: &str, bytes: u64, files: u64, error: &Error) {
        self.note(name, error);
        self.files_failed.fetch_add(files, Ordering::Relaxed);
        let _ = self.bytes_total.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |total| Some(total.saturating_sub(bytes)));
    }

    /// Notes something that went wrong without a file being lost to it.
    fn note(&self, name: &str, error: &Error) {
        self.problems.lock().unwrap_or_else(|e| e.into_inner()).push(format!("{name}: {error}"));
    }

    /// What could not be copied, each with its reason.
    pub fn problems(&self) -> Vec<String> {
        self.problems.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// How long the copies took, from the start of the first to the end of the last.
    pub fn took(&self) -> Duration {
        self.times.lock().unwrap_or_else(|e| e.into_inner()).map_or(Duration::ZERO, |(first, last)| last.duration_since(first))
    }

    /// Whether every part that was copied was checked against the original.
    pub fn is_checked(&self) -> bool {
        !self.unchecked.load(Ordering::Relaxed)
    }
}

/// Counts one part after the other as being copied, for as long as it lives.
struct Lane<'a>(&'a Progress);

impl Lane<'_> {
    /// The first of a file. Every file has one, however many others there are.
    fn first(progress: &Progress) -> Lane<'_> {
        progress.lanes.fetch_add(1, Ordering::Relaxed);
        Lane(progress)
    }

    /// Another one, if there are fewer than `most` in all.
    fn another(progress: &Progress, most: usize) -> Option<Lane<'_>> {
        let one_more = |lanes: usize| (lanes < most).then_some(lanes + 1);
        progress.lanes.fetch_update(Ordering::Relaxed, Ordering::Relaxed, one_more).ok().map(|_| Lane(progress))
    }
}

impl Drop for Lane<'_> {
    fn drop(&mut self) {
        self.0.lanes.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The bytes of one file that are counted as done, so that they can be
/// taken back when it has to be copied again or can't be.
struct Tally<'a> {
    progress: &'a Progress,
    bytes: AtomicU64,
    /// Set when one of its parts can't be copied: then the others need not be.
    given_up: AtomicBool,
}

impl Tally<'_> {
    fn new(progress: &Progress) -> Tally<'_> {
        Tally { progress, bytes: AtomicU64::new(0), given_up: AtomicBool::new(false) }
    }

    /// Asked before every piece whether to go on.
    fn check(&self) -> Result<()> {
        if self.given_up.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        self.progress.check()
    }

    fn add(&self, bytes: u64) {
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.progress.bytes_done.fetch_add(bytes, Ordering::Relaxed);
    }

    fn take_back(&self, bytes: u64) {
        self.bytes.fetch_sub(bytes, Ordering::Relaxed);
        self.progress.bytes_done.fetch_sub(bytes, Ordering::Relaxed);
    }

    fn take_all_back(&self) {
        self.take_back(self.bytes.load(Ordering::Relaxed));
    }
}

/// The longest name a file can have, in bytes, on the phone and on the Mac.
const LONGEST: usize = 255;

/// `name` with ` 2`, ` 3`, … before its extension: the first that `taken`
/// does not report as in use.
pub fn unique_name(name: &str, mut taken: impl FnMut(&str) -> Result<bool>) -> Result<String> {
    if !taken(name)? {
        return Ok(name.to_string());
    }
    let (stem, extension) = match name.rfind('.') {
        // What follows the last dot is an extension only if it leaves room for a name.
        Some(dot) if dot > 0 && name.len() - dot < LONGEST / 2 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };
    for n in 2..10_000u32 {
        let ending = format!(" {n}{extension}");
        let candidate = format!("{}{ending}", cut(stem, LONGEST - ending.len()));
        if !taken(&candidate)? {
            return Ok(candidate);
        }
    }
    Err(Error::Protocol("no free name left for the copy"))
}

/// The first `length` bytes of `text`, or a few less where that would cut a letter in two.
fn cut(text: &str, length: usize) -> &str {
    let mut end = length.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// What a folder is called while it is being copied.
fn incomplete_name(name: &str) -> String {
    const MARK: &str = " (incomplete)";
    format!("{}{MARK}", cut(name, LONGEST - MARK.len()))
}

/// A path in `folder` that nothing occupies yet, as close to `name` as possible.
pub fn unique_path(folder: &Path, name: &str) -> Result<PathBuf> {
    let name = unique_name(name, |candidate| Ok(folder.join(candidate).symlink_metadata().is_ok()))?;
    Ok(folder.join(name))
}

/// The start of the hidden names of this run, which no other run shares.
fn run_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
        format!(".lug-{now:x}{:x}", std::process::id())
    })
}

/// The hidden names that are being written to right now.
static ACTIVE: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn with_active<T>(work: impl FnOnce(&mut HashSet<String>) -> T) -> T {
    work(ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new))
}

/// The hidden name a file is written under until it is complete. No two
/// copies share one, also when they run at the same time. It says nothing
/// about the file, whose own name may leave no room to add to it.
struct Partial(String);

impl Partial {
    fn new() -> Partial {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!("{}-{}.partial", run_name(), NEXT.fetch_add(1, Ordering::Relaxed));
        with_active(|active| active.insert(name.clone()));
        Partial(name)
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        with_active(|active| active.remove(&self.0));
    }
}

/// Whether `name` is the hidden name of an unfinished copy, of any run.
fn is_partial(name: &str) -> bool {
    let middle = name.strip_prefix(".lug-").and_then(|rest| rest.strip_suffix(".partial"));
    middle.is_some_and(|middle| !middle.is_empty() && middle.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
}

/// Whether it is one that is no longer being written: a copy that was cut
/// off, by a pulled cable for one.
fn is_leftover(name: &str) -> bool {
    is_partial(name) && !with_active(|active| active.contains(name))
}

/// Whether so much time has gone by since `modified` that nobody can still
/// be writing. A time in the future says nothing.
fn is_stale(modified: SystemTime) -> bool {
    modified.elapsed().is_ok_and(|age| age > STALE)
}

/// Removes what cut-off copies left in a folder on the phone, of which
/// `names` is the listing. They are hidden, so nobody else would.
pub fn clear_leftovers(afc: &mut Afc, folder: &str, names: &[String]) {
    for name in names.iter().filter(|name| is_leftover(name)) {
        let path = afc::join(folder, name);
        if afc.info(&path).is_ok_and(|info| !info.is_dir && is_stale(UNIX_EPOCH + Duration::from_nanos(info.modified))) {
            let _ = afc.remove(&path);
        }
    }
}

/// The same for a folder on the Mac, the first time something is copied into it.
fn clear_leftovers_here(folder: &Path) {
    static SEEN: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);
    if !SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new).insert(folder.to_path_buf()) {
        return;
    }
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let ours = entry.file_name().to_str().is_some_and(is_leftover);
        let stale = || entry.metadata().and_then(|meta| meta.modified()).is_ok_and(is_stale);
        if ours && stale() {
            let _ = fs::remove_file(entry.path());
        }
    }
}

extern "C" {
    fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
}

/// Renames `from` to `to`, and fails when something has that name already.
fn rename_to_free(from: &Path, to: &Path) -> std::io::Result<()> {
    const RENAME_EXCL: c_uint = 4;
    const ENOTSUP: i32 = 45;
    let text = |path: &Path| CString::new(path.as_os_str().as_bytes());
    let (old, new) = (text(from)?, text(to)?);
    // SAFETY: both are strings that end in a zero and live for the call.
    if unsafe { renamex_np(old.as_ptr(), new.as_ptr(), RENAME_EXCL) } == 0 {
        return Ok(());
    }
    match std::io::Error::last_os_error() {
        // Some disks (a server's, for one) can't do it in one step.
        e if e.raw_os_error() == Some(ENOTSUP) => rename_in_two_steps(from, to),
        e => Err(e),
    }
}

/// The same for a disk that can't look and rename at once. Copies that end at
/// the same moment take turns, so that no two of them find the same name free.
fn rename_in_two_steps(from: &Path, to: &Path) -> std::io::Result<()> {
    static TURN: Mutex<()> = Mutex::new(());
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    match to.symlink_metadata() {
        Ok(_) => Err(ErrorKind::AlreadyExists.into()),
        Err(_) => fs::rename(from, to),
    }
}

/// Gives a finished download its real name, or the first free one like it.
/// Returns the path it got.
fn publish(finished: &Path, to: &Path) -> Result<PathBuf> {
    let folder = to.parent().ok_or(Error::Name)?;
    let name = to.file_name().and_then(|name| name.to_str()).ok_or(Error::Name)?;
    loop {
        let path = unique_path(folder, name)?;
        match rename_to_free(finished, &path) {
            Ok(()) => {
                // On a disk that keeps no extended attributes macOS puts them
                // in a second file next to the first, and leaves that behind
                // when its name would become too long.
                if let Some(name) = finished.file_name().and_then(|name| name.to_str()) {
                    let _ = fs::remove_file(folder.join(format!("._{name}")));
                }
                return Ok(path);
            }
            // Taken in the meantime by another copy: the next name is tried.
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(Error::Mac(e)),
        }
    }
}

/// One part of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Part {
    at: u64,
    length: u64,
}

/// The parts of a file, handed out one after the other to whoever asks.
struct Parts {
    size: u64,
    next: AtomicU64,
}

impl Parts {
    fn new(size: u64) -> Parts {
        Parts { size, next: AtomicU64::new(0) }
    }

    fn next(&self) -> Option<Part> {
        let at = self.next.fetch_add(PART, Ordering::Relaxed);
        (at < self.size).then(|| Part { at, length: PART.min(self.size - at) })
    }

    fn are_left(&self) -> bool {
        self.next.load(Ordering::Relaxed) < self.size
    }

    /// Hands out no more.
    fn stop(&self) {
        self.next.store(self.size, Ordering::Relaxed);
    }
}

/// How far a file is there from its start on without a gap, for one who
/// reads it while its parts still arrive.
#[derive(Default)]
struct Front {
    state: Mutex<Arrived>,
    moved: Condvar,
}

#[derive(Default)]
struct Arrived {
    reaches: u64,
    /// The parts that are there beyond a gap.
    beyond: Vec<Part>,
    is_over: bool,
}

impl Front {
    fn change(&self, change: impl FnOnce(&mut Arrived)) {
        change(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()));
        self.moved.notify_all();
    }

    /// Notes a part that is there.
    fn add(&self, part: Part) {
        self.change(|state| {
            state.beyond.push(part);
            while let Some(next) = state.beyond.iter().position(|part| part.at == state.reaches) {
                state.reaches += state.beyond.swap_remove(next).length;
            }
        });
    }

    /// Notes that there will be no more.
    fn end(&self) {
        self.change(|state| state.is_over = true);
    }

    /// Waits until there is more than the first `length` bytes, and says how
    /// much. `None` when that is all.
    fn beyond(&self, length: u64) -> Option<u64> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let state = self.moved.wait_while(state, |state| state.reaches <= length && !state.is_over).unwrap_or_else(|e| e.into_inner());
        (state.reaches > length).then_some(state.reaches)
    }
}

/// The photo library's kind of checksum of a copy, read back from the disk.
/// It follows close behind the copying, which it hardly holds up that way.
fn fingerprint(file: &fs::File, front: &Front, tally: &Tally) -> Result<Fingerprint> {
    let (mut digest, mut at) = (Digest::for_library(), 0);
    let mut buffer = Block::new(PIECE)?;
    while let Some(end) = front.beyond(at) {
        while at < end {
            tally.check()?;
            let piece = &mut buffer[..PIECE.min((end - at) as usize)];
            file.read_exact_at(piece, at).map_err(Error::Mac)?;
            digest.add(piece);
            at += piece.len() as u64;
        }
    }
    Ok(digest.finish())
}

/// Compares a part of a file on the phone with what was read or written here.
/// Without a checksum of that, it counts as not checked.
fn compare(afc: &mut Afc, path: &str, part: Part, ours: Option<[u8; digest::LENGTH]>, progress: &Progress) -> Result<()> {
    let ours = ours.filter(|_| progress.broken_checks.load(Ordering::Relaxed) < 2);
    let Some(ours) = ours else {
        progress.unchecked.store(true, Ordering::Relaxed);
        return Ok(());
    };
    match afc.checksum(path, part.at, part.length) {
        Ok(theirs) => {
            progress.broken_checks.store(0, Ordering::Relaxed);
            match theirs {
                Some(theirs) if theirs != ours => Err(Error::Differs),
                Some(_) => Ok(()),
                None => {
                    progress.unchecked.store(true, Ordering::Relaxed);
                    Ok(())
                }
            }
        }
        Err(error) => {
            // An answer is no break.
            if !matches!(error, Error::Afc(_)) {
                progress.broken_checks.fetch_add(1, Ordering::Relaxed);
            }
            Err(error)
        }
    }
}

/// Compares everything that was sent once more, after the connection broke
/// on the way: the phone may have been restarted then, and have lost what it
/// had not put on its disk yet. If so the file counts as changed, and is sent
/// again from the start.
fn look_again(line: &dyn Line, path: &str, sent: &[(Part, Option<[u8; digest::LENGTH]>)], progress: &Progress) -> Result<()> {
    for &(part, ours) in sent {
        progress.check()?;
        on_line(line, |afc| compare(afc, path, part, ours, progress)).map_err(|error| match error {
            Error::Differs => Error::Changed,
            error => error,
        })?;
    }
    Ok(())
}

/// A file on the phone, open on a connection of its own.
struct Open {
    afc: Afc,
    handle: u64,
    /// Where in the file the phone is, when that is known.
    position: Option<u64>,
}

/// What is done with a part: `(open file, part, buffer, count of the bytes)`.
type Work<'a> = dyn Fn(&mut Open, Part, &mut [u8], &mut dyn FnMut(u64)) -> Result<()> + Sync + 'a;

/// One file that is being copied: where it is on the phone, and how it is opened there.
struct Job<'a> {
    line: &'a dyn Line,
    path: &'a str,
    mode: Mode,
    tally: &'a Tally<'a>,
    work: &'a Work<'a>,
    parts: Parts,
    /// How many of its parts may be copied at once.
    lanes: usize,
    /// How far the parts reach that were copied and found right.
    reaches: AtomicU64,
    /// Set when a connection broke and the file was opened again on another one.
    reopened: AtomicBool,
    /// Set when no further connection was to be had.
    alone: AtomicBool,
    /// The first problem is the one that is told.
    problem: Mutex<Option<Error>>,
}

impl<'a> Job<'a> {
    fn new(line: &'a dyn Line, path: &'a str, mode: Mode, size: u64, lanes: usize, tally: &'a Tally<'a>, work: &'a Work<'a>) -> Job<'a> {
        let (reopened, alone) = (AtomicBool::new(false), AtomicBool::new(false));
        Job { line, path, mode, tally, work, parts: Parts::new(size), lanes, reaches: AtomicU64::new(0), reopened, alone, problem: Mutex::new(None) }
    }

    /// Copies the file, every part of it.
    fn run(&self) -> Result<()> {
        thread::scope(|scope| self.lane(scope, None, Lane::first(self.tally.progress)));
        self.problem.lock().unwrap_or_else(|e| e.into_inner()).take().map_or(Ok(()), Err)
    }

    /// Copies one part after the other until there are none left. `afc` is
    /// the connection of one that came to help.
    fn lane<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>, afc: Option<Afc>, _lane: Lane<'scope>) {
        if let Err(error) = self.copy_parts(afc, &|| self.call_help(scope)) {
            self.problem.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(error);
            self.parts.stop();
            self.tally.given_up.store(true, Ordering::Relaxed);
        }
    }

    /// Has others copy some of the parts that are left, as far as there may be more at once.
    fn call_help<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>) {
        while self.parts.are_left() && !self.alone.load(Ordering::Relaxed) {
            let Some(lane) = Lane::another(self.tally.progress, self.lanes) else { return };
            scope.spawn(move || match self.line.more(&|| self.parts.are_left()) {
                Some(afc) => self.lane(scope, Some(afc), lane),
                None => self.alone.store(true, Ordering::Relaxed),
            });
        }
    }

    /// Whether a file that others have begun on the phone is there still, with
    /// all in it that was found right. A phone that was restarted may have
    /// lost what it had not put on its disk yet.
    fn look_for_it(&self, afc: &mut Afc) -> Result<()> {
        // It goes on growing while the phone is asked.
        let reaches = self.reaches.load(Ordering::Relaxed);
        match afc.info(self.path) {
            Ok(info) if info.size >= reaches => Ok(()),
            Ok(_) => Err(Error::Changed),
            Err(error) if error.is_not_found() => Err(Error::Changed),
            Err(error) => Err(error),
        }
    }

    fn copy_parts(&self, mut at_hand: Option<Afc>, call_help: &dyn Fn()) -> Result<()> {
        let &Job { line, path, mode, tally, work, ref parts, .. } = self;
        let is_helper = at_hand.is_some();
        let mut open: Option<Open> = None;
        let mut opened = false;
        // Whether others have used the connection and nothing was copied over
        // it since: it may have been broken or worn out all along.
        let mut is_doubtful = false;
        let mut buffer: Option<Block> = None;
        let mut result = Ok(());
        'parts: while let Some(part) = parts.next() {
            let mut tries = 0;
            loop {
                let mut had_one = open.is_some();
                let mut counted = 0;
                let mut count = |bytes: u64| {
                    counted += bytes;
                    tally.add(bytes);
                };
                let tried = (|| {
                    tally.check()?;
                    let open = match &mut open {
                        Some(open) => open,
                        None => {
                            let mut afc = at_hand.take().map_or_else(|| line.take(), Ok)?;
                            (had_one, is_doubtful) = (true, afc.was_used());
                            let is_there = if mode == Mode::Update && (opened || is_helper) { self.look_for_it(&mut afc) } else { Ok(()) };
                            match is_there.and_then(|()| afc.open(path, mode)) {
                                Ok(handle) => {
                                    if std::mem::replace(&mut opened, true) {
                                        self.reopened.store(true, Ordering::Relaxed);
                                    }
                                    open.insert(Open { afc, handle, position: Some(0) })
                                }
                                Err(error) => {
                                    if error.is_in_step() {
                                        line.give(afc);
                                    }
                                    return Err(error);
                                }
                            }
                        }
                    };
                    let buffer = match &mut buffer {
                        Some(buffer) => buffer,
                        None => buffer.insert(Block::new(PIECE)?),
                    };
                    if open.position.take() != Some(part.at) {
                        open.afc.seek(open.handle, part.at)?;
                    }
                    // Not before the file has been opened: on the phone, that makes it.
                    call_help();
                    work(open, part, buffer, &mut count)?;
                    open.position = Some(part.at + part.length);
                    self.reaches.fetch_max(part.at + part.length, Ordering::Relaxed);
                    Ok(())
                })();
                let Err(error) = tried else {
                    is_doubtful = false;
                    break;
                };
                // What this attempt had copied does not count.
                tally.take_back(counted);
                if !error.is_in_step() {
                    open = None;
                }
                let is_broken = error.is_broken_connection();
                if is_broken && had_one && is_doubtful {
                    // That says nothing about this part. There are only so many of them.
                    continue;
                }
                tries += 1;
                if !(is_broken || matches!(error, Error::Differs)) || tries == TRIES || tally.check().is_err() {
                    // The phone could be reached each time, so it has to do with the file.
                    let is_file = tries == TRIES && is_broken && had_one && !error.needs_restart();
                    result = Err(if is_file { Error::Breaks } else { error });
                    break 'parts;
                }
            }
        }
        // A connection that came for a part that others were quicker to take.
        if let Some(afc) = at_hand {
            line.give(afc);
        }
        if let Some(Open { mut afc, handle, .. }) = open {
            let closed = afc.close(handle);
            if closed.as_ref().map_or_else(Error::is_in_step, |()| true) {
                line.give(afc);
            }
            result = result.and(closed);
        }
        result
    }
}

/// Gives a file or folder on the Mac the dates it has on the phone.
fn set_dates(file: &fs::File, info: &afc::Info) {
    let time = |nanos: u64| UNIX_EPOCH + Duration::from_nanos(nanos);
    if info.modified == 0 {
        return;
    }
    let modified = fs::FileTimes::new().set_modified(time(info.modified));
    // Some disks keep no date of creation.
    if info.created == 0 || file.set_times(modified.set_created(time(info.created))).is_err() {
        let _ = file.set_times(modified);
    }
}

/// Runs `copy` once more when the file was being written to the first time.
fn until_settled<T>(progress: &Progress, mut copy: impl FnMut(&Tally) -> Result<T>) -> Result<T> {
    let _flight = Flight::new();
    let times = || progress.times.lock().unwrap_or_else(|e| e.into_inner());
    times().get_or_insert_with(|| (Instant::now(), Instant::now()));
    for attempt in 1.. {
        progress.check()?;
        let tally = Tally::new(progress);
        match copy(&tally) {
            Ok(copied) => {
                if let Some((_, last)) = times().as_mut() {
                    *last = Instant::now();
                }
                progress.files_done.fetch_add(1, Ordering::Relaxed);
                progress.breaks.store(0, Ordering::Relaxed);
                return Ok(copied);
            }
            Err(error) => {
                tally.take_all_back();
                if matches!(error, Error::Breaks) && progress.breaks.fetch_add(1, Ordering::Relaxed) + 1 >= BREAKS {
                    return Err(Error::Io(ErrorKind::BrokenPipe.into()));
                }
                if attempt == TRIES_CHANGED || !matches!(error, Error::Changed | Error::Short) {
                    return Err(error);
                }
            }
        }
    }
    Err(Error::Changed)
}

/// Copies one file from the phone to `to`, or beside it when that name is
/// taken. Returns where it is.
pub fn download_file(line: &dyn Line, from: &str, to: &Path, progress: &Progress) -> Result<PathBuf> {
    download_known(line, from, None, to, progress)
}

/// The same for a file of which the photo library may have a fingerprint.
fn download_known(line: &dyn Line, from: &str, known: Option<Fingerprint>, to: &Path, progress: &Progress) -> Result<PathBuf> {
    clear_leftovers_here(to.parent().ok_or(Error::Name)?);
    until_settled(progress, |tally| download_once(line, from, known, to, tally))
}

fn download_once(line: &dyn Line, from: &str, known: Option<Fingerprint>, to: &Path, tally: &Tally) -> Result<PathBuf> {
    let info = on_line(line, |afc| afc.info(from))?;
    let partial = Partial::new();
    let path = to.with_file_name(&partial.0);
    let file = fs::OpenOptions::new().read(true).write(true).create_new(true).open(&path).map_err(Error::Mac)?;
    let result = (|| {
        let disk = Disk::of(&file);
        if disk.as_ref().is_some_and(|disk| !disk.can_hold(info.size)) {
            return Err(Error::Mac(ErrorKind::FileTooLarge.into()));
        }
        let is_nimble = disk.as_ref().is_some_and(Disk::is_nimble);
        if is_nimble {
            disk::pass_by_cache(&file);
        }
        // Parts are written as they arrive, in any order, where the disk takes that well.
        let lanes = if is_nimble && disk.is_some_and(|disk| disk.keeps_gaps()) { LANES } else { 1 };
        let front = Front::default();
        let work = |open: &mut Open, part: Part, buffer: &mut [u8], count: &mut dyn FnMut(u64)| {
            let mut digest = line.has_checksums().then(Digest::default);
            let mut at = part.at;
            open.afc.read_through(open.handle, part.length, buffer, |data| {
                tally.check()?;
                if let Some(digest) = &mut digest {
                    digest.add(data);
                }
                file.write_all_at(data, at).map_err(Error::Mac)?;
                at += data.len() as u64;
                count(data.len() as u64);
                Ok(())
            })?;
            if line.has_checksums() {
                compare(&mut open.afc, from, part, digest.map(Digest::finish), tally.progress)?;
            }
            front.add(part);
            Ok(())
        };
        let copy = || {
            let copied = Job::new(line, from, Mode::Read, info.size, lanes, tally, &work).run();
            front.end();
            copied
        };
        if line.has_checksums() {
            copy()?;
        } else {
            let ours = match known {
                None => copy().map(|()| None)?,
                // That it is one part means that it is not worth a thread.
                Some(_) if info.size <= PART => copy().and_then(|()| fingerprint(&file, &front, tally)).map(Some)?,
                Some(_) => thread::scope(|scope| {
                    let follower = scope.spawn(|| fingerprint(&file, &front, tally));
                    copy()?;
                    follower.join().unwrap_or(Err(Error::Differs)).map(Some)
                })?,
            };
            if known.is_none() && info.size > PART {
                // To read it all twice would take twice as long.
                tally.progress.unchecked.store(true, Ordering::Relaxed);
            } else if known.is_none() || ours != known {
                read_again(line, from, &file, info.size, lanes, tally)?;
            }
        }
        let after = on_line(line, |afc| afc.info(from))?;
        if (after.size, after.modified) != (info.size, info.modified) {
            return Err(Error::Changed);
        }
        if file.metadata().map_err(Error::Mac)?.len() != info.size {
            return Err(Error::Differs);
        }
        set_dates(&file, &info);
        flush_to_disk(&file)?;
        publish(&path, to)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&path);
    }
    result
}

/// Reads a file on the phone a second time and compares it with the copy.
/// What is not the same is taken from this reading, and read once more.
fn read_again(line: &dyn Line, from: &str, file: &fs::File, size: u64, lanes: usize, tally: &Tally) -> Result<()> {
    let work = |open: &mut Open, part: Part, buffer: &mut [u8], _: &mut dyn FnMut(u64)| {
        let mut ours = Block::new(buffer.len())?;
        let (mut at, mut is_same) = (part.at, true);
        open.afc.read_through(open.handle, part.length, buffer, |theirs| {
            tally.check()?;
            let ours = &mut ours[..theirs.len()];
            file.read_exact_at(ours, at).map_err(Error::Mac)?;
            if ours != theirs {
                is_same = false;
                file.write_all_at(theirs, at).map_err(Error::Mac)?;
            }
            at += theirs.len() as u64;
            Ok(())
        })?;
        is_same.then_some(()).ok_or(Error::Differs)
    };
    Job::new(line, from, Mode::Read, size, lanes, tally, &work).run()
}

/// What is in a folder on the phone, in the order of the names: each name with what the phone says of it.
fn entries(afc: &mut Afc, folder: &str) -> Result<Vec<(String, Result<afc::Info>)>> {
    let mut names = afc.read_dir(folder)?;
    names.sort();
    let paths: Vec<String> = names.iter().map(|name| afc::join(folder, name)).collect();
    let infos = afc.infos(&paths)?;
    Ok(names.into_iter().zip(infos).filter(|(name, _)| !is_partial(name)).collect())
}

/// How much there is under a path on the phone: bytes and files.
pub fn phone_size(afc: &mut Afc, path: &str) -> Result<(u64, u64)> {
    let info = afc.info(path)?;
    if info.is_dir {
        folder_size(afc, path)
    } else {
        Ok((info.size, 1))
    }
}

fn folder_size(afc: &mut Afc, folder: &str) -> Result<(u64, u64)> {
    let mut total = (0, 0);
    for (name, info) in entries(afc, folder)? {
        let (bytes, files) = match info {
            Ok(info) if info.is_link => (0, 0),
            Ok(info) if info.is_dir => match folder_size(afc, &afc::join(folder, &name)) {
                // One that can't be looked into is told of when its turn comes.
                Err(Error::Afc(_)) => (0, 1),
                size => size?,
            },
            Ok(info) => (info.size, 1),
            Err(_) => (0, 1),
        };
        total = (total.0 + bytes, total.1 + files);
    }
    Ok(total)
}

/// Copies a folder with everything in it from the phone to `to`, or beside
/// it when that name is taken. A file that can't be copied is noted in
/// `progress` and the rest goes on; the folder is then still called
/// incomplete at the end. Returns where the folder is and whether all of it
/// is there.
pub fn download_folder(line: &dyn Line, from: &str, to: &Path, progress: &Progress) -> Result<(PathBuf, bool)> {
    let _flight = Flight::new();
    let name = to.file_name().and_then(|name| name.to_str()).ok_or(Error::Name)?;
    let info = on_line(line, |afc| afc.info(from))?;
    let copy = make_folder(&to.with_file_name(incomplete_name(name)))?;
    if !download_entries(line, from, &copy, progress)? {
        return Ok((copy, false));
    }
    // With everything in it there, only its name can still go wrong.
    let (there, is_named) = match publish(&copy, to) {
        Ok(there) => (there, true),
        Err(error) => {
            progress.note(name, &error);
            (copy, false)
        }
    };
    if let Ok(folder) = fs::File::open(&there) {
        set_dates(&folder, &info);
    }
    Ok((there, is_named))
}

/// Makes a folder on the Mac, under the first free name like the one given.
fn make_folder(wanted: &Path) -> Result<PathBuf> {
    let folder = wanted.parent().ok_or(Error::Name)?;
    let name = wanted.file_name().and_then(|name| name.to_str()).ok_or(Error::Name)?;
    loop {
        let path = unique_path(folder, name)?;
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(Error::Mac(e)),
        }
    }
}

/// A file in a folder on the phone, and where its copy goes.
struct Incoming {
    from: String,
    to: PathBuf,
    name: String,
    bytes: u64,
}

/// Makes a folder on the Mac for each one inside a folder on the phone, and
/// lists the files in all of them. The folders are listed with what the phone
/// says of them, the innermost first. False when something can't be copied.
fn lay_out_here(line: &dyn Line, from: &str, to: &Path, progress: &Progress, files: &mut Vec<Incoming>, folders: &mut Vec<(PathBuf, afc::Info)>) -> Result<bool> {
    let mut is_whole = true;
    for (name, info) in on_line(line, |afc| entries(afc, from))? {
        progress.check()?;
        let path = afc::join(from, &name);
        let laid_out = match info {
            Ok(info) if info.is_link => {
                progress.left_out.fetch_add(1, Ordering::Relaxed);
                Ok(true)
            }
            // The phone tells names apart that differ in their capitals only, most Macs do not:
            // then the second one gets a number, a folder as well as a file.
            Ok(info) if info.is_dir => make_folder(&to.join(&name)).and_then(|inner| {
                let is_whole = lay_out_here(line, &path, &inner, progress, files, folders)?;
                folders.push((inner, info));
                Ok(is_whole)
            }),
            Ok(info) => {
                files.push(Incoming { from: path, to: to.join(&name), name: name.clone(), bytes: info.size });
                Ok(true)
            }
            Err(error) => Err(error),
        };
        is_whole &= laid_out.or_else(|error| go_on(progress, &name, 0, error))?;
    }
    Ok(is_whole)
}

/// Copies what is in a folder. False when something in it could not be copied.
fn download_entries(line: &dyn Line, from: &str, to: &Path, progress: &Progress) -> Result<bool> {
    let (mut files, mut folders) = (Vec::new(), Vec::new());
    let is_laid_out = lay_out_here(line, from, to, progress, &mut files, &mut folders)?;
    let is_whole = side_by_side(line, &files, files_at_once(to), |line, file| match download_file(line, &file.from, &file.to, progress) {
        Ok(_) => Ok(true),
        Err(error) => go_on(progress, &file.name, file.bytes, error),
    })?;
    // Not before all is in them: every file that comes into a folder changes its date.
    for (folder, info) in &folders {
        if let Ok(folder) = fs::File::open(folder) {
            set_dates(&folder, info);
        }
    }
    Ok(is_laid_out && is_whole)
}

/// After a file or folder inside a folder failed: notes it and goes on, unless the rest would fail too.
fn go_on(progress: &Progress, name: &str, bytes: u64, error: Error) -> Result<bool> {
    if error.ends_everything() {
        return Err(error);
    }
    progress.failed(name, bytes, 1, &error);
    Ok(false)
}

/// Copies every file of a gallery item. The first goes to `first`; the
/// others go beside it, under its name with their own extension, so that
/// they are still seen to belong together. One that can't be copied is
/// noted in `progress`. Returns the paths written.
pub fn download_item(line: &dyn Line, files: &[gallery::File], first: &Path, progress: &Progress) -> Result<Vec<PathBuf>> {
    let mut written: Vec<PathBuf> = Vec::with_capacity(files.len());
    for (i, file) in files.iter().enumerate() {
        let to = if i == 0 { first.to_path_buf() } else { beside(written.first().map_or(first, |path| path), &file.name) };
        match download_known(line, &file.path, file.fingerprint, &to, progress) {
            Ok(path) => written.push(path),
            Err(error) => {
                go_on(progress, &file.name, file.size, error)?;
            }
        }
    }
    Ok(written)
}

/// The place of `name` beside `first`, with the stem of `first`.
fn beside(first: &Path, name: &str) -> PathBuf {
    match (first.file_stem().and_then(|stem| stem.to_str()), Path::new(name).extension().and_then(|e| e.to_str())) {
        (Some(stem), Some(extension)) => first.with_file_name(format!("{stem}.{extension}")),
        _ => first.with_file_name(name),
    }
}

/// What something on the Mac is, to a copy.
enum Kind {
    File(u64),
    Folder,
    /// A link to a folder or to nothing, or something that is not a file at all.
    Other,
}

/// A link to a file is copied as the file: the phone could not follow it.
fn kind_of(path: &Path) -> Result<Kind> {
    let meta = path.symlink_metadata().map_err(Error::Mac)?;
    if meta.is_dir() {
        return Ok(Kind::Folder);
    }
    Ok(match path.metadata() {
        Ok(meta) if meta.is_file() => Kind::File(meta.len()),
        _ => Kind::Other,
    })
}

/// What is in a folder on the Mac, in the order of the names, without what
/// the Finder keeps there for itself.
fn entries_here(folder: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(folder).map_err(Error::Mac)? {
        let entry = entry.map_err(Error::Mac)?;
        if entry.file_name() != ".DS_Store" && !entry.file_name().to_str().is_some_and(is_partial) {
            entries.push(entry.path());
        }
    }
    entries.sort();
    Ok(entries)
}

/// How much there is under a path on the Mac: bytes and files.
pub fn local_size(path: &Path) -> (u64, u64) {
    match kind_of(path) {
        Ok(Kind::File(size)) => (size, 1),
        Ok(Kind::Other) => (0, 0),
        Ok(Kind::Folder) => match entries_here(path) {
            Ok(entries) => entries.iter().map(|entry| local_size(entry)).fold((0, 0), |total, size| (total.0 + size.0, total.1 + size.1)),
            // One that can't be looked into is told of when its turn comes.
            Err(_) => (0, 1),
        },
        Err(_) => (0, 1),
    }
}

/// Names on the phone that copies are about to take, each with its folder.
static SETTLING: Mutex<Vec<(String, Option<String>)>> = Mutex::new(Vec::new());
static SETTLED: Condvar = Condvar::new();

/// The turn to take a name on the phone. To rename a file there replaces what
/// has the name without a word, so to look whether one is free and to take it
/// is for one copy at a time.
struct Turn(String, Option<String>);

impl Turn {
    /// Waits for as long as another copy is about to take the same name.
    fn new(folder: &str, name: &str) -> Turn {
        // A name with more than ASCII in it can be written in several ways that are
        // one to the phone. Its turn comes when no other name in the folder has one.
        let name = name.is_ascii().then(|| name.to_ascii_lowercase());
        let is_in_the_way = |(there, other): &(String, Option<String>)| there == folder && (other.is_none() || name.is_none() || *other == name);
        let mut settling = SETTLING.lock().unwrap_or_else(|e| e.into_inner());
        while settling.iter().any(is_in_the_way) {
            settling = SETTLED.wait(settling).unwrap_or_else(|e| e.into_inner());
        }
        settling.push((folder.to_string(), name.clone()));
        Turn(folder.to_string(), name)
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut settling = SETTLING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = settling.iter().position(|(folder, name)| *folder == self.0 && *name == self.1) {
            settling.swap_remove(at);
        }
        SETTLED.notify_all();
    }
}

/// The first free name like `name` in a folder on the phone. `turn` keeps it
/// free of other copies until it is taken.
fn free_name(afc: &mut Afc, folder: &str, name: &str, turn: &mut Option<Turn>) -> Result<String> {
    unique_name(name, |candidate| {
        // One turn at a time, or two copies could wait for each other.
        drop(turn.take());
        *turn = Some(Turn::new(folder, candidate));
        afc.exists(&afc::join(folder, candidate))
    })
}

/// Gives a finished upload its real name, or the first free one like it. Returns the name.
fn settle(line: &dyn Line, folder: &str, finished: &str, name: &str) -> Result<String> {
    let from = afc::join(folder, finished);
    let mut turn = None;
    let mut asked: Option<String> = None;
    on_line(line, |afc| {
        // A connection that broke while the phone was asked says nothing about whether it did it.
        if let Some(asked) = &asked {
            if !afc.exists(&from)? && afc.exists(&afc::join(folder, asked))? {
                return Ok(asked.clone());
            }
        }
        let free = free_name(afc, folder, name, &mut turn)?;
        asked = Some(free.clone());
        afc.rename(&from, &afc::join(folder, &free))?;
        Ok(free)
    })
}

/// Copies one file from the Mac into a folder on the phone, as `name` or
/// the first free name like it. Returns the name it got.
fn upload_file(line: &dyn Line, from: &Path, folder: &str, name: &str, progress: &Progress) -> Result<String> {
    until_settled(progress, |tally| upload_once(line, from, folder, name, tally))
}

fn upload_once(line: &dyn Line, from: &Path, folder: &str, name: &str, tally: &Tally) -> Result<String> {
    let file = fs::File::open(from).map_err(Error::Mac)?;
    let state = || file.metadata().and_then(|meta| Ok((meta.len(), meta.modified()?))).map_err(Error::Mac);
    let (size, modified) = state()?;
    let partial = Partial::new();
    let path = afc::join(folder, &partial.0);
    let result = (|| {
        if size == 0 {
            on_line(line, |afc| {
                let handle = afc.open(&path, Mode::Write)?;
                afc.close(handle)
            })?;
        }
        let sent: Mutex<Vec<(Part, Option<[u8; digest::LENGTH]>)>> = Mutex::new(Vec::new());
        let work = |open: &mut Open, part: Part, buffer: &mut [u8], count: &mut dyn FnMut(u64)| {
            let mut digest = line.has_checksums().then(Digest::default);
            let mut at = part.at;
            open.afc.write_through(open.handle, part.length, buffer, |piece| {
                tally.check()?;
                file.read_exact_at(piece, at).map_err(|e| if e.kind() == ErrorKind::UnexpectedEof { Error::Changed } else { Error::Mac(e) })?;
                if let Some(digest) = &mut digest {
                    digest.add(piece);
                }
                at += piece.len() as u64;
                count(piece.len() as u64);
                Ok(())
            })?;
            let digest = digest.map(Digest::finish);
            compare(&mut open.afc, &path, part, digest, tally.progress)?;
            sent.lock().unwrap_or_else(|e| e.into_inner()).push((part, digest));
            Ok(())
        };
        let is_nimble = Disk::of(&file).is_some_and(|disk| disk.is_nimble());
        if is_nimble {
            disk::pass_by_cache(&file);
        }
        let job = Job::new(line, &path, Mode::Update, size, if is_nimble { LANES } else { 1 }, tally, &work);
        job.run()?;
        if job.reopened.load(Ordering::Relaxed) {
            look_again(line, &path, &sent.into_inner().unwrap_or_else(|e| e.into_inner()), tally.progress)?;
        }
        if state()? != (size, modified) {
            return Err(Error::Changed);
        }
        on_line(line, |afc| {
            if afc.info(&path)?.size != size {
                return Err(Error::Differs);
            }
            match modified.duration_since(UNIX_EPOCH) {
                // A phone that won't take the date has the file all the same.
                Ok(since) => afc.set_modified(&path, since.as_nanos() as u64).or_else(|e| if e.is_in_step() { Ok(()) } else { Err(e) }),
                Err(_) => Ok(()),
            }
        })?;
        settle(line, folder, &partial.0, name)
    })();
    if !matches!(result, Ok(_) | Err(Error::Gone)) {
        let _ = on_line(line, |afc| afc.remove(&path));
    }
    result
}

/// A file in a folder on the Mac, and the folder on the phone that its copy goes into.
struct Outgoing {
    from: PathBuf,
    folder: String,
    name: String,
    bytes: u64,
}

/// Makes a folder on the phone for each one inside a folder on the Mac, and
/// lists the files in all of them. False when something can't be copied.
fn lay_out_there(line: &dyn Line, from: &Path, to: &str, progress: &Progress, files: &mut Vec<Outgoing>) -> Result<bool> {
    let mut is_whole = true;
    for entry in entries_here(from)? {
        progress.check()?;
        let shown = entry.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let laid_out = entry.file_name().and_then(|name| name.to_str()).ok_or(Error::Name).and_then(|name| match kind_of(&entry)? {
            Kind::File(bytes) => {
                files.push(Outgoing { from: entry.clone(), folder: to.to_string(), name: name.to_string(), bytes });
                Ok(true)
            }
            Kind::Folder => {
                let inner = afc::join(to, name);
                on_line(line, |afc| afc.make_dir(&inner).or_else(|e| if afc.exists(&inner)? { Ok(()) } else { Err(e) }))?;
                lay_out_there(line, &entry, &inner, progress, files)
            }
            Kind::Other => {
                progress.left_out.fetch_add(1, Ordering::Relaxed);
                Ok(true)
            }
        });
        is_whole &= laid_out.or_else(|error| go_on(progress, &shown, 0, error))?;
    }
    Ok(is_whole)
}

/// Copies what is in a folder. False when something in it could not be copied.
fn upload_entries(line: &dyn Line, from: &Path, to: &str, progress: &Progress) -> Result<bool> {
    let mut files = Vec::new();
    let is_laid_out = lay_out_there(line, from, to, progress, &mut files)?;
    let is_whole = side_by_side(line, &files, files_at_once(from), |line, file| match upload_file(line, &file.from, &file.folder, &file.name, progress) {
        Ok(_) => Ok(true),
        Err(error) => go_on(progress, &file.name, file.bytes, error),
    })?;
    Ok(is_laid_out && is_whole)
}

/// Copies a file, or a folder with everything in it, from the Mac into a
/// folder on the phone. A file inside a folder that can't be copied is
/// noted in `progress` and the rest goes on; the folder is then still
/// called incomplete at the end. Returns the name it got there.
pub fn upload(line: &dyn Line, from: &Path, folder: &str, progress: &Progress) -> Result<String> {
    progress.check()?;
    let name = from.file_name().and_then(|name| name.to_str()).ok_or(Error::Name)?;
    match kind_of(from)? {
        Kind::File(_) => upload_file(line, from, folder, name, progress),
        Kind::Other => Err(Error::Link),
        Kind::Folder => {
            let _flight = Flight::new();
            let copy = on_line(line, |afc| {
                let mut turn = None;
                let free = free_name(afc, folder, &incomplete_name(name), &mut turn)?;
                afc.make_dir(&afc::join(folder, &free))?;
                Ok(free)
            })?;
            if !upload_entries(line, from, &afc::join(folder, &copy), progress)? {
                return Ok(copy);
            }
            // With everything in it there, only its name can still go wrong.
            match settle(line, folder, &copy, name) {
                Err(error) if !error.ends_everything() => {
                    progress.note(name, &error);
                    Ok(copy)
                }
                settled => settled,
            }
        }
    }
}

/// Removes a file, or a folder with everything in it, from the phone.
/// Returns how many files and folders went.
pub fn remove_tree(afc: &mut Afc, path: &str) -> Result<u64> {
    let mut removed = 0;
    // A link is removed as the link it is; what it points at is left alone.
    if afc.info(path)?.is_dir {
        for name in afc.read_dir(path)? {
            match remove_tree(afc, &afc::join(path, &name)) {
                Ok(count) => removed += count,
                // Gone between the listing and the removal.
                Err(e) if e.is_not_found() => {}
                Err(e) => return Err(e),
            }
        }
    }
    afc.remove(path)?;
    Ok(removed + 1)
}

/// What a new folder is called until it is given a name, as in the Finder.
pub const NEW_FOLDER: &str = "untitled folder";

/// The first of `untitled folder`, `untitled folder 2`, … that is not
/// among `taken`, whatever the case of its letters.
pub fn new_folder_name(taken: &[String]) -> Result<String> {
    unique_name(NEW_FOLDER, |candidate| Ok(taken.iter().any(|name| name.to_lowercase() == candidate.to_lowercase())))
}

/// Makes a new, empty folder in `parent` on the phone and returns its name.
pub fn new_folder(afc: &mut Afc, parent: &str) -> Result<String> {
    let name = new_folder_name(&afc.read_dir(parent)?)?;
    afc.make_dir(&afc::join(parent, &name))?;
    Ok(name)
}

/// Why a file or folder on the phone can't be called `name`; `None` when it can.
pub fn name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        Some("A name can't be empty.")
    } else if name.contains('/') {
        Some("A name can't contain a slash.")
    } else if name.starts_with('.') {
        Some("A name can't begin with a dot.")
    } else if name.len() > LONGEST {
        Some("That name is too long.")
    } else {
        None
    }
}

/// Gives the file or folder `from` in `folder` on the phone the name `to`.
/// Fails with the status `EXISTS` when something else has that name.
pub fn rename(afc: &mut Afc, folder: &str, from: &str, to: &str) -> Result<()> {
    let target = afc::join(folder, to);
    // The same name in other capitals is the thing itself, not something in the way.
    if from.to_lowercase() != to.to_lowercase() && afc.exists(&target)? {
        return Err(Error::Afc(afc::EXISTS));
    }
    afc.rename(&afc::join(folder, from), &target)
}

/// The free space on the phone, when that is less than a copy needs. A
/// phone that doesn't say how much it has is taken to have enough.
pub fn lacks_space(afc: &mut Afc, needed: u64) -> Result<Option<u64>> {
    // A little is kept back so the phone is never filled to the last byte.
    const RESERVE: u64 = 200 << 20;
    match afc.free_space() {
        Ok(free) if free < needed.saturating_add(RESERVE) => Ok(Some(free)),
        Err(error) if !error.is_in_step() => Err(error),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::afc::standin::StandIn;
    use std::sync::Arc;

    /// The size of a file that is copied over several connections at once.
    const LARGE: u64 = 4 * PART;

    #[test]
    fn a_free_name_is_kept() {
        assert_eq!(unique_name("a.txt", |_| Ok(false)).unwrap(), "a.txt");
    }

    #[test]
    fn a_taken_name_gets_a_number_before_the_extension() {
        let taken: HashSet<&str> = ["a.txt", "a 2.txt", "noext", ".hidden", "archive.tar.gz"].into();
        let unique = |name: &str| unique_name(name, |c| Ok(taken.contains(c))).unwrap();
        assert_eq!(unique("a.txt"), "a 3.txt");
        assert_eq!(unique("noext"), "noext 2");
        assert_eq!(unique(".hidden"), ".hidden 2");
        assert_eq!(unique("archive.tar.gz"), "archive.tar 2.gz");
        assert_eq!(unique("free.txt"), "free.txt");
    }

    #[test]
    fn a_new_folder_gets_the_first_free_name() {
        let taken = |names: &[&str]| new_folder_name(&names.iter().map(|name| name.to_string()).collect::<Vec<_>>()).unwrap();
        assert_eq!(taken(&[]), "untitled folder");
        assert_eq!(taken(&["Notes.pdf"]), "untitled folder");
        assert_eq!(taken(&["untitled folder"]), "untitled folder 2");
        assert_eq!(taken(&["Untitled Folder", "untitled folder 2"]), "untitled folder 3");
        assert_eq!(taken(&["untitled folder 2"]), "untitled folder");
    }

    #[test]
    fn names_the_phone_can_not_hold_are_refused() {
        assert_eq!(name_problem("Holiday 2026"), None);
        assert_eq!(name_problem("a.b.c"), None);
        assert_eq!(name_problem("naïve café"), None);
        assert!(name_problem("").is_some());
        assert!(name_problem("a/b").is_some());
        assert!(name_problem(".hidden").is_some());
        assert!(name_problem(&"x".repeat(256)).is_some());
        assert_eq!(name_problem(&"x".repeat(255)), None);
    }

    #[test]
    fn a_failure_while_checking_names_is_passed_on() {
        assert!(matches!(unique_name("a", |_| Err(Error::Afc(10))), Err(Error::Afc(10))));
    }

    #[test]
    fn unique_paths_avoid_what_is_on_disk() {
        let folder = std::env::temp_dir().join(format!("lug-test-{}-unique", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir(&folder).unwrap();
        assert_eq!(unique_path(&folder, "p.jpg").unwrap(), folder.join("p.jpg"));
        fs::write(folder.join("p.jpg"), b"x").unwrap();
        assert_eq!(unique_path(&folder, "p.jpg").unwrap(), folder.join("p 2.jpg"));
        std::os::unix::fs::symlink("/nonexistent", folder.join("p 2.jpg")).unwrap();
        assert_eq!(unique_path(&folder, "p.jpg").unwrap(), folder.join("p 3.jpg"));
        fs::remove_dir_all(&folder).unwrap();
    }

    /// A phone and a Mac, both folders in a folder of their own that goes when the test is over.
    struct Bench {
        root: PathBuf,
        phone: StandIn,
    }

    impl Bench {
        fn new(name: &str) -> Bench {
            let root = std::env::temp_dir().join(format!("lug-test-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("mac")).unwrap();
            fs::create_dir_all(root.join("phone/Documents")).unwrap();
            let phone = StandIn::new(&root.join("phone"));
            Bench { root, phone }
        }

        fn mac(&self, name: &str) -> PathBuf {
            self.root.join("mac").join(name)
        }

        fn there(&self, name: &str) -> PathBuf {
            self.root.join("phone/Documents").join(name)
        }

        /// Copies a file up and down again, and gives back what each copy was called.
        fn around(&self, name: &str, progress: &Progress) -> Result<(String, PathBuf)> {
            let line = || self.phone.connect();
            let up = upload(&line, &self.mac(name), "/Documents", progress)?;
            let down = download_file(&line, &format!("/Documents/{up}"), &self.mac(&format!("back {name}")), progress)?;
            Ok((up, down))
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// Bytes in which no two places of a size below 64 KB look alike.
    fn content(size: u64) -> Vec<u8> {
        (0..size as u32).map(|n| (n.wrapping_mul(2_654_435_761) >> 13) as u8).collect()
    }

    fn names(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(folder).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    fn done(progress: &Progress) -> (u64, u64) {
        (progress.bytes_done.load(Ordering::SeqCst), progress.files_done.load(Ordering::SeqCst))
    }

    #[test]
    fn files_of_every_size_arrive_as_they_were() {
        let bench = Bench::new("sizes");
        let piece = PIECE as u64;
        for size in [0, 1, piece - 1, piece, piece + 1, PART - 1, PART, PART + 1, LARGE + 123, 2 * LARGE + PART + 5] {
            let name = format!("{size}.mov");
            fs::write(bench.mac(&name), content(size)).unwrap();
            let when = UNIX_EPOCH + Duration::from_nanos(1_600_000_000_123_456_789);
            fs::File::options().write(true).open(bench.mac(&name)).unwrap().set_modified(when).unwrap();
            let progress = Progress::default();
            let (up, down) = bench.around(&name, &progress).unwrap();
            assert_eq!(up, name);
            assert!(fs::read(bench.there(&name)).unwrap() == content(size), "{size} bytes, on the phone");
            assert!(fs::read(&down).unwrap() == content(size), "{size} bytes, back on the Mac");
            assert_eq!(done(&progress), (2 * size, 2));
            assert!(progress.is_checked());
            let (there, here) = (bench.there(&name).metadata().unwrap(), down.metadata().unwrap());
            assert_eq!(there.modified().unwrap(), when);
            assert_eq!(here.modified().unwrap(), when);
            assert_eq!(here.created().unwrap(), there.created().unwrap());
        }
        // Nothing is left of the hidden names.
        assert_eq!(names(&bench.there("")).len(), 10);
        assert_eq!(names(&bench.mac("")).len(), 20);
    }

    #[test]
    fn a_byte_that_changed_on_the_way_is_noticed_and_the_part_copied_again() {
        let bench = Bench::new("spoiled");
        let size = 2 * LARGE + 77;
        fs::write(bench.mac("a.mov"), content(size)).unwrap();
        bench.phone.faults.spoiled.store(1, Ordering::SeqCst);
        let progress = Progress::default();
        let line = || bench.phone.connect();
        upload(&line, &bench.mac("a.mov"), "/Documents", &progress).unwrap();
        assert!(fs::read(bench.there("a.mov")).unwrap() == content(size));
        bench.phone.faults.spoiled.store(2, Ordering::SeqCst);
        download_file(&line, "/Documents/a.mov", &bench.mac("b.mov"), &progress).unwrap();
        assert!(fs::read(bench.mac("b.mov")).unwrap() == content(size));
        assert_eq!(bench.phone.faults.spoiled.load(Ordering::SeqCst), 0);
        // What was copied twice counts once.
        assert_eq!(done(&progress), (2 * size, 2));
    }

    #[test]
    fn a_copy_that_never_comes_out_right_is_not_kept() {
        let bench = Bench::new("hopeless");
        fs::write(bench.mac("a.mov"), content(5_000)).unwrap();
        fs::write(bench.there("b.mov"), content(5_000)).unwrap();
        bench.phone.faults.spoiled.store(usize::MAX, Ordering::SeqCst);
        let progress = Progress::default();
        let line = || bench.phone.connect();
        assert!(matches!(upload(&line, &bench.mac("a.mov"), "/Documents", &progress), Err(Error::Differs)));
        assert!(matches!(download_file(&line, "/Documents/b.mov", &bench.mac("b.mov"), &progress), Err(Error::Differs)));
        assert_eq!(names(&bench.there("")), ["b.mov"]);
        assert_eq!(names(&bench.mac("")), ["a.mov"]);
        assert_eq!(done(&progress), (0, 0));
    }

    #[test]
    fn a_copy_goes_on_after_the_connection_broke() {
        let bench = Bench::new("cuts");
        let size = 3 * LARGE + 4_321;
        fs::write(bench.mac("a.mov"), content(size)).unwrap();
        for (at, cuts) in [(1, 1), (PART + 9_000, 1), (size / 2, 2), (size, 1), (size + size / 2, 2), (2 * size, 1)] {
            bench.phone.faults.cut_after.store(at, Ordering::SeqCst);
            bench.phone.faults.cuts.store(cuts, Ordering::SeqCst);
            let progress = Progress::default();
            let (up, down) = bench.around("a.mov", &progress).unwrap();
            assert_eq!(bench.phone.faults.cuts.load(Ordering::SeqCst), 0, "cut at {at}");
            assert!(fs::read(bench.there(&up)).unwrap() == content(size), "cut at {at}, on the phone");
            assert!(fs::read(&down).unwrap() == content(size), "cut at {at}, on the Mac");
            assert_eq!(done(&progress), (2 * size, 2));
        }
        assert!(names(&bench.there("")).iter().all(|name| !is_partial(name)));
    }

    #[test]
    fn what_a_phone_lost_while_it_was_away_is_sent_again() {
        let bench = Bench::new("lost");
        let size = 3 * PART + 700;
        fs::write(bench.mac("a.mov"), content(size)).unwrap();
        let line = || bench.phone.connect();
        // The first part, long compared and found right, is damaged or gone when the phone is back.
        // That it is gone is seen without checksums too.
        for (gone, checksums) in [(false, true), (true, true), (true, false)] {
            bench.phone.faults.no_checksums.store(!checksums, Ordering::SeqCst);
            bench.phone.faults.cut_after.store(2 * PART + 9_000, Ordering::SeqCst);
            bench.phone.faults.cuts.store(1, Ordering::SeqCst);
            let there = bench.there("");
            *bench.phone.faults.at_cut.lock().unwrap() = Some(Box::new(move || {
                let partial = names(&there).into_iter().find(|name| is_partial(name)).unwrap();
                if gone {
                    fs::remove_file(there.join(partial)).unwrap();
                } else {
                    fs::File::options().write(true).open(there.join(partial)).unwrap().write_all_at(b"lost", 0).unwrap();
                }
            }));
            let progress = Progress::default();
            let name = upload(&line, &bench.mac("a.mov"), "/Documents", &progress).unwrap();
            assert_eq!(bench.phone.faults.cuts.load(Ordering::SeqCst), 0);
            assert!(fs::read(bench.there(&name)).unwrap() == content(size), "gone: {gone}");
            assert_eq!(done(&progress), (size, 1));
        }
        assert_eq!(names(&bench.there("")), ["a 2.mov", "a 3.mov", "a.mov"]);
    }

    #[test]
    fn a_phone_that_is_gone_leaves_nothing_that_looks_whole() {
        let bench = Bench::new("gone");
        fs::write(bench.mac("a.mov"), content(PART)).unwrap();
        fs::write(bench.there("b.mov"), content(PART)).unwrap();
        let line = || bench.phone.connect();
        for upwards in [true, false] {
            let phone = bench.phone.clone();
            phone.faults.away.store(false, Ordering::SeqCst);
            phone.faults.cut_after.store(1, Ordering::SeqCst);
            phone.faults.cuts.store(9, Ordering::SeqCst);
            let faults = phone.faults.clone();
            *phone.faults.meanwhile.lock().unwrap() = Some(Box::new(move || faults.away.store(true, Ordering::SeqCst)));
            let progress = Progress::default();
            let result = if upwards {
                upload(&line, &bench.mac("a.mov"), "/Documents", &progress).map(|_| ())
            } else {
                download_file(&line, "/Documents/b.mov", &bench.mac("b.mov"), &progress).map(|_| ())
            };
            assert!(result.is_err_and(|error| error.ends_everything()));
            assert_eq!(done(&progress), (0, 0));
        }
        assert_eq!(names(&bench.mac("")), ["a.mov"]);
        // On the phone the hidden start of the copy is still there: nobody could remove it.
        let left = names(&bench.there(""));
        assert_eq!(left.len(), 2);
        assert!(is_leftover(&left[0]) && left[1] == "b.mov");
        // It goes the next time the folder is read, once it is old enough to be nobody's.
        bench.phone.faults.away.store(false, Ordering::SeqCst);
        bench.phone.faults.cuts.store(0, Ordering::SeqCst);
        let mut afc = bench.phone.connect().unwrap();
        clear_leftovers(&mut afc, "/Documents", &left);
        assert_eq!(names(&bench.there("")).len(), 2);
        fs::File::open(bench.there(&left[0])).unwrap().set_modified(SystemTime::now() - 2 * STALE).unwrap();
        clear_leftovers(&mut afc, "/Documents", &left);
        assert_eq!(names(&bench.there("")), ["b.mov"]);
    }

    #[test]
    fn a_phone_without_checksums_is_copied_from_all_the_same() {
        for breaks in [false, true] {
            let bench = Bench::new(if breaks { "checks-break" } else { "no-checks" });
            let size = LARGE + 5;
            fs::write(bench.mac("a.mov"), content(size)).unwrap();
            bench.phone.faults.no_checksums.store(!breaks, Ordering::SeqCst);
            bench.phone.faults.checksums_break.store(breaks, Ordering::SeqCst);
            bench.phone.faults.short_answers.store(true, Ordering::SeqCst);
            let progress = Progress::default();
            let (_, down) = bench.around("a.mov", &progress).unwrap();
            assert!(fs::read(&down).unwrap() == content(size));
            assert_eq!(done(&progress), (2 * size, 2));
            // It is not passed off as checked.
            assert!(!progress.is_checked());
        }
    }

    #[test]
    fn a_full_phone_is_told_of_and_left_as_it_was() {
        let bench = Bench::new("full");
        fs::write(bench.mac("a.mov"), content(PART)).unwrap();
        bench.phone.faults.room.store(PART / 2, Ordering::SeqCst);
        let line = || bench.phone.connect();
        let error = upload(&line, &bench.mac("a.mov"), "/Documents", &Progress::default()).unwrap_err();
        assert!(matches!(error, Error::Afc(afc::NO_SPACE)) && error.ends_everything());
        assert!(names(&bench.there("")).is_empty());
        let free = bench.phone.faults.room.load(Ordering::SeqCst);
        assert_eq!(lacks_space(&mut bench.phone.connect().unwrap(), 1 << 20).unwrap(), Some(free));
        bench.phone.faults.room.store(0, Ordering::SeqCst);
        assert_eq!(lacks_space(&mut bench.phone.connect().unwrap(), 1 << 20).unwrap(), None);
    }

    #[test]
    fn a_file_that_changes_while_it_is_copied_is_copied_again() {
        let bench = Bench::new("changed");
        let line = || bench.phone.connect();
        let (old, new) = (content(PART + 10), content(PART + 9_000));
        for upwards in [true, false] {
            let from = if upwards { bench.mac("a.mov") } else { bench.there("a.mov") };
            fs::write(&from, &old).unwrap();
            let (changing, newer) = (from.clone(), new.clone());
            *bench.phone.faults.meanwhile.lock().unwrap() = Some(Box::new(move || fs::write(changing, newer).unwrap()));
            let progress = Progress::default();
            let copy = if upwards {
                bench.there(&upload(&line, &from, "/Documents", &progress).unwrap())
            } else {
                download_file(&line, "/Documents/a.mov", &bench.mac("b.mov"), &progress).unwrap()
            };
            assert!(fs::read(copy).unwrap() == new);
            assert_eq!(done(&progress), (new.len() as u64, 1));
        }
    }

    #[test]
    fn a_stopped_copy_leaves_nothing_behind() {
        let bench = Bench::new("stopped");
        let line = || bench.phone.connect();
        fs::write(bench.mac("a.mov"), content(2 * LARGE)).unwrap();
        fs::write(bench.there("b.mov"), content(2 * LARGE)).unwrap();
        for upwards in [true, false] {
            let progress = Arc::new(Progress::default());
            let stopping = progress.clone();
            *bench.phone.faults.meanwhile.lock().unwrap() = Some(Box::new(move || stopping.cancel()));
            let result = if upwards {
                upload(&line, &bench.mac("a.mov"), "/Documents", &progress).map(|_| ())
            } else {
                download_file(&line, "/Documents/b.mov", &bench.mac("b.mov"), &progress).map(|_| ())
            };
            assert!(matches!(result, Err(Error::Cancelled)));
        }
        assert_eq!(names(&bench.mac("")), ["a.mov"]);
        assert_eq!(names(&bench.there("")), ["b.mov"]);
    }

    #[test]
    fn copies_with_the_same_name_do_not_touch_each_other() {
        let bench = Bench::new("same-name");
        for n in 0..6u64 {
            fs::create_dir(bench.mac(&n.to_string())).unwrap();
            fs::write(bench.mac(&format!("{n}/a.txt")), content(1_000 + n)).unwrap();
        }
        let line = || bench.phone.connect();
        thread::scope(|scope| {
            for n in 0..6 {
                let (bench, line) = (&bench, &line);
                scope.spawn(move || upload(line, &bench.mac(&format!("{n}/a.txt")), "/Documents", &Progress::default()).unwrap());
            }
        });
        assert_eq!(names(&bench.there("")), ["a 2.txt", "a 3.txt", "a 4.txt", "a 5.txt", "a 6.txt", "a.txt"]);
        let mut sizes: Vec<u64> = names(&bench.there("")).iter().map(|name| bench.there(name).metadata().unwrap().len()).collect();
        sizes.sort();
        assert_eq!(sizes, [1_000, 1_001, 1_002, 1_003, 1_004, 1_005]);
        thread::scope(|scope| {
            for name in names(&bench.there("")) {
                let (bench, line) = (&bench, &line);
                scope.spawn(move || download_file(line, &format!("/Documents/{name}"), &bench.mac("b.txt"), &Progress::default()).unwrap());
            }
        });
        let back = names(&bench.mac("")).iter().filter(|name| name.starts_with('b')).count();
        assert_eq!(back, 6);
    }

    #[test]
    fn a_folder_arrives_with_everything_in_it() {
        let bench = Bench::new("folder");
        let line = || bench.phone.connect();
        fs::create_dir_all(bench.mac("Trip/Day 1/empty")).unwrap();
        fs::write(bench.mac("Trip/plan.txt"), content(10)).unwrap();
        fs::write(bench.mac("Trip/nothing"), b"").unwrap();
        fs::write(bench.mac("Trip/.DS_Store"), b"x").unwrap();
        fs::write(bench.mac("Trip/Day 1/film.mov"), content(PART + 3)).unwrap();
        std::os::unix::fs::symlink(bench.mac("Trip/plan.txt"), bench.mac("Trip/linked.txt")).unwrap();
        std::os::unix::fs::symlink(bench.mac("Trip"), bench.mac("Trip/Day 1/circle")).unwrap();
        assert_eq!(local_size(&bench.mac("Trip")), (PART + 23, 4));
        let progress = Progress::default();
        assert_eq!(upload(&line, &bench.mac("Trip"), "/Documents", &progress).unwrap(), "Trip");
        assert_eq!(names(&bench.there("")), ["Trip"]);
        assert_eq!(names(&bench.there("Trip")), ["Day 1", "linked.txt", "nothing", "plan.txt"]);
        assert_eq!(names(&bench.there("Trip/Day 1")), ["empty", "film.mov"]);
        assert_eq!(done(&progress), (PART + 23, 4));
        // The link to a folder has nothing of its own; that it was left out is counted.
        assert_eq!(progress.left_out.load(Ordering::SeqCst), 1);
        assert_eq!(phone_size(&mut bench.phone.connect().unwrap(), "/Documents/Trip").unwrap(), (PART + 23, 4));
        // The name is taken on the way back, so the copy goes beside it.
        let (back, is_whole) = download_folder(&line, "/Documents/Trip", &bench.mac("Trip"), &progress).unwrap();
        assert!(is_whole);
        assert_eq!(back, bench.mac("Trip 2"));
        assert_eq!(names(&back), ["Day 1", "linked.txt", "nothing", "plan.txt"]);
        assert!(fs::read(back.join("Day 1/film.mov")).unwrap() == content(PART + 3));
        assert_eq!(names(&back.join("Day 1/empty")).len(), 0);
        assert_eq!(names(&bench.mac("")), ["Trip", "Trip 2"]);
        // A second one of the same name.
        assert_eq!(upload(&line, &bench.mac("Trip"), "/Documents", &progress).unwrap(), "Trip 2");
    }

    /// Connections that are used again, as the window does it. One that has
    /// to be there is waited for when the phone allows no more.
    struct Pool {
        phone: StandIn,
        spares: Mutex<Vec<Afc>>,
    }

    impl Pool {
        fn new(bench: &Bench) -> Pool {
            Pool { phone: bench.phone.clone(), spares: Mutex::new(Vec::new()) }
        }
    }

    impl Line for Pool {
        fn take(&self) -> Result<Afc> {
            loop {
                if let Some(afc) = self.spares.lock().unwrap().pop() {
                    return Ok(afc);
                }
                match self.phone.connect() {
                    Err(error) if error.is_refusal() => thread::sleep(Duration::from_millis(1)),
                    connected => return connected,
                }
            }
        }

        fn give(&self, afc: Afc) {
            self.spares.lock().unwrap().push(afc);
        }

        fn more(&self, _wanted: &dyn Fn() -> bool) -> Option<Afc> {
            let spare = self.spares.lock().unwrap().pop();
            spare.or_else(|| self.phone.connect().ok())
        }
    }

    #[test]
    fn a_large_file_is_copied_over_several_connections() {
        for most in [0, 1, 2] {
            let bench = Bench::new(&format!("lanes-{most}"));
            bench.phone.faults.most.store(most, Ordering::SeqCst);
            let (small, large) = (PART / 2, 12 * PART + 99);
            let line = Pool::new(&bench);
            for size in [small, large] {
                fs::write(bench.mac("a.mov"), content(size)).unwrap();
                let progress = Progress::default();
                let name = upload(&line, &bench.mac("a.mov"), "/Documents", &progress).unwrap();
                let back = download_file(&line, &format!("/Documents/{name}"), &bench.mac("b.mov"), &progress).unwrap();
                assert!(fs::read(bench.there(&name)).unwrap() == content(size) && fs::read(back).unwrap() == content(size));
                assert_eq!(done(&progress), (2 * size, 2));
                assert_eq!(progress.lanes.load(Ordering::SeqCst), 0);
                let expected = if size == small { 1 } else if most == 0 { LANES } else { most };
                assert_eq!(bench.phone.faults.connections.load(Ordering::SeqCst), expected, "{size} bytes, at most {most}");
            }
        }
    }

    #[test]
    fn many_files_are_copied_side_by_side_also_when_connections_break() {
        for (most, cuts) in [(0, 0), (0, 12), (1, 0), (3, 12)] {
            let bench = Bench::new(&format!("many-{most}-{cuts}"));
            let (mut size, mut files) = (0, 0);
            for folder in ["Trip", "Trip/a", "Trip/a/b", "Trip/c"] {
                fs::create_dir(bench.mac(folder)).unwrap();
                for n in 0..14u64 {
                    // One of them is worth the help of others.
                    let length = if n == 5 && folder == "Trip/a" { 9 * PART + 3 } else { 1_700 * n };
                    fs::write(bench.mac(&format!("{folder}/{n}.jpg")), content(length)).unwrap();
                    (size, files) = (size + length, files + 1);
                }
            }
            bench.phone.faults.most.store(most, Ordering::SeqCst);
            let line = Pool::new(&bench);
            let progress = Progress::default();
            let broken = |cuts: usize| {
                bench.phone.faults.cut_after.store(20_000, Ordering::SeqCst);
                bench.phone.faults.cuts.store(cuts, Ordering::SeqCst);
            };
            broken(cuts.min(1));
            assert_eq!(upload(&line, &bench.mac("Trip"), "/Documents", &progress).unwrap(), "Trip");
            broken(cuts.min(1));
            let (back, is_whole) = download_folder(&line, "/Documents/Trip", &bench.mac("Back"), &progress).unwrap();
            assert!(is_whole && progress.problems().is_empty(), "{:?}", progress.problems());
            assert_eq!(done(&progress), (2 * size, 2 * files));
            for folder in ["", "a", "a/b", "c"] {
                let (old, there, new) = (bench.mac("Trip").join(folder), bench.there("Trip").join(folder), back.join(folder));
                assert_eq!(names(&old), names(&there));
                assert_eq!(names(&old), names(&new));
                for name in names(&old).iter().filter(|name| name.ends_with(".jpg")) {
                    let content = fs::read(old.join(name)).unwrap();
                    assert!(fs::read(there.join(name)).unwrap() == content && fs::read(new.join(name)).unwrap() == content, "{folder}/{name}");
                }
                // The date of a folder is not that of the last file that came into it.
                assert_eq!(there.metadata().unwrap().modified().unwrap(), new.metadata().unwrap().modified().unwrap(), "{folder}");
            }
            let peak = bench.phone.faults.peak.load(Ordering::SeqCst);
            assert!(if most > 0 { peak <= most } else { (2..=FILES + LANES).contains(&peak) }, "{peak} connections at once, at most {most}");
        }
    }

    #[test]
    fn a_service_that_has_too_many_files_open_is_replaced() {
        let bench = Bench::new("worn");
        fs::create_dir(bench.mac("Trip")).unwrap();
        for n in 0..60u64 {
            fs::write(bench.mac(&format!("Trip/{n}.jpg")), content(500 + n)).unwrap();
        }
        fs::write(bench.mac("Trip/film.mov"), content(30 * PART)).unwrap();
        // Every checksum leaves a file open for as long as its connection lasts.
        bench.phone.faults.most_files.store(12, Ordering::SeqCst);
        let line = Pool::new(&bench);
        let progress = Progress::default();
        upload(&line, &bench.mac("Trip"), "/Documents", &progress).unwrap();
        let (back, is_whole) = download_folder(&line, "/Documents/Trip", &bench.mac("Back"), &progress).unwrap();
        assert!(is_whole && progress.is_checked() && progress.problems().is_empty(), "{:?}", progress.problems());
        for name in names(&bench.mac("Trip")) {
            let content = fs::read(bench.mac("Trip").join(&name)).unwrap();
            assert!(fs::read(bench.there("Trip").join(&name)).unwrap() == content && fs::read(back.join(&name)).unwrap() == content, "{name}");
        }
        // When a new connection fares no better, that is told, and nothing is left behind.
        bench.phone.faults.most_files.store(1, Ordering::SeqCst);
        let error = download_file(&line, "/Documents/Trip/film.mov", &bench.mac("again.mov"), &progress).unwrap_err();
        assert!(matches!(error, Error::Afc(afc::NO_RESOURCES)) && error.ends_everything());
        assert_eq!(names(&bench.mac("")), ["Back", "Trip"]);
    }

    #[test]
    fn spares_that_were_broken_all_along_do_not_count_as_tries() {
        let bench = Bench::new("stale");
        let size = 2 * PART + 9;
        fs::write(bench.there("a.mov"), content(size)).unwrap();
        fs::write(bench.mac("b.mov"), content(size)).unwrap();
        let line = Pool::new(&bench);
        let faults = &bench.phone.faults;
        let fill = || {
            for _ in 0..3 * TRIES {
                let mut afc = bench.phone.connect().unwrap();
                afc.info("/").unwrap();
                line.give(afc);
            }
        };
        let break_all = |faults: &crate::afc::standin::Faults| faults.dead.store(faults.connections.load(Ordering::SeqCst), Ordering::SeqCst);
        fill();
        break_all(faults);
        assert_eq!(on_line(&line, |afc| afc.info("/Documents/a.mov")).unwrap().size, size);
        for upwards in [false, true] {
            fill();
            // All of them break when the first bytes are over.
            let theirs = faults.clone();
            *faults.meanwhile.lock().unwrap() = Some(Box::new(move || break_all(&theirs)));
            let progress = Progress::default();
            let copy = if upwards {
                bench.there(&upload(&line, &bench.mac("b.mov"), "/Documents", &progress).unwrap())
            } else {
                download_file(&line, "/Documents/a.mov", &bench.mac("a.mov"), &progress).unwrap()
            };
            assert!(fs::read(copy).unwrap() == content(size) && progress.is_checked());
            assert_eq!(done(&progress), (size, 1));
        }
    }

    #[test]
    fn a_file_that_breaks_every_connection_does_not_hold_up_the_others() {
        let bench = Bench::new("breaks");
        *bench.phone.faults.breaks_on.lock().unwrap() = b"bad".to_vec();
        let line = Pool::new(&bench);
        for upwards in [true, false] {
            let from = if upwards { bench.mac("Trip") } else { bench.there("Tour") };
            fs::create_dir(&from).unwrap();
            for n in 0..30u64 {
                fs::write(from.join(format!("{n}.jpg")), content(500 + n)).unwrap();
            }
            fs::write(from.join("film.mov"), [b"bad".as_slice(), &content(2 * PART)].concat()).unwrap();
            let progress = Progress::default();
            let copy = if upwards {
                bench.there(&upload(&line, &from, "/Documents", &progress).unwrap())
            } else {
                let (copy, is_whole) = download_folder(&line, "/Documents/Tour", &bench.mac("Tour"), &progress).unwrap();
                assert!(!is_whole);
                copy
            };
            assert_eq!(progress.problems(), ["film.mov: the connection to the iPhone broke every time it was copied"]);
            assert_eq!((progress.files_done.load(Ordering::SeqCst), progress.files_failed.load(Ordering::SeqCst)), (30, 1));
            assert!(copy.to_string_lossy().ends_with("(incomplete)"));
            assert_eq!(names(&copy).len(), 30);
            for name in names(&copy) {
                assert!(fs::read(copy.join(&name)).unwrap() == fs::read(from.join(&name)).unwrap(), "{name}");
            }
        }
        // When every file does it, it is not the files.
        fs::create_dir(bench.mac("All")).unwrap();
        for n in 0..100 {
            fs::write(bench.mac(&format!("All/{n:02}.jpg")), format!("bad {n}")).unwrap();
        }
        let progress = Progress::default();
        assert!(upload(&line, &bench.mac("All"), "/Documents", &progress).is_err_and(|error| error.ends_everything()));
        assert!(progress.problems().len() < BREAKS);
        // What there is of the folder is not passed off as whole.
        assert!(!names(&bench.there("")).contains(&"All".to_string()));
    }

    /// A line over which no checksums are asked for, like that to the gallery.
    struct Plain(Pool);

    impl Line for Plain {
        fn take(&self) -> Result<Afc> {
            self.0.take()
        }

        fn give(&self, afc: Afc) {
            assert!(!afc.holds_files());
            self.0.give(afc);
        }

        fn has_checksums(&self) -> bool {
            false
        }
    }

    #[test]
    fn the_gallery_is_copied_without_leaving_files_open_on_the_phone() {
        let bench = Bench::new("plain");
        let size = 5 * PART + 17;
        fs::write(bench.there("a.mov"), content(size)).unwrap();
        let line = Plain(Pool::new(&bench));
        for cuts in [0, 1] {
            bench.phone.faults.cut_after.store(2 * PART + 5, Ordering::SeqCst);
            bench.phone.faults.cuts.store(cuts, Ordering::SeqCst);
            let progress = Progress::default();
            let copy = download_file(&line, "/Documents/a.mov", &bench.mac("a.mov"), &progress).unwrap();
            assert!(fs::read(copy).unwrap() == content(size));
            // It is not passed off as checked.
            assert!(!progress.is_checked());
            assert_eq!(done(&progress), (size, 1));
        }
    }

    #[test]
    fn a_copy_from_the_gallery_is_checked_without_the_phone_s_checksums() {
        let bench = Bench::new("prints");
        let line = Plain(Pool::new(&bench));
        let faults = &bench.phone.faults;
        for size in [0, 300, PART, 9 * PART + 17] {
            let data = content(size);
            fs::write(bench.there("a.mov"), &data).unwrap();
            // Whether the copy is right, how often the file was read for it, and whether it is called checked.
            let get = |known: Option<Fingerprint>, spoiled: usize| {
                faults.moved.store(0, Ordering::SeqCst);
                faults.spoiled.store(spoiled, Ordering::SeqCst);
                let progress = Progress::default();
                let copy = download_known(&line, "/Documents/a.mov", known, &bench.mac("copy.mov"), &progress);
                faults.spoiled.store(0, Ordering::SeqCst);
                let is_right = copy.map(|path| {
                    let is_right = fs::read(&path).unwrap() == data;
                    fs::remove_file(path).unwrap();
                    is_right
                });
                (is_right.map_err(|error| error.to_string()), faults.moved.load(Ordering::SeqCst).checked_div(size), progress.is_checked())
            };
            let mut digest = Digest::for_library();
            digest.add(&data);
            let (right, other) = (Some(digest.finish()), Some([7; digest::LENGTH]));
            let times = |n: u64| (size > 0).then_some(n);
            assert_eq!(get(right, 0), (Ok(true), times(1), true), "{size}");
            // What the library says may be about something else. What counts is the file.
            assert_eq!(get(other, 0), (Ok(true), times(2), true), "{size}");
            let is_large = size > PART;
            assert_eq!(get(None, 0), (Ok(true), times(if is_large { 1 } else { 2 }), !is_large), "{size}");
            if size == 0 {
                continue;
            }
            // A byte that changed on the way is noticed, and put right.
            let (is_right, read, is_checked) = get(right, 1);
            assert!(is_right == Ok(true) && read >= times(2) && is_checked, "{size}");
            if !is_large {
                assert_eq!(get(None, 1), (Ok(true), times(3), true), "{size}");
            }
            // When it never comes out right, there is no copy.
            assert_eq!(get(right, usize::MAX).0, Err(Error::Differs.to_string()), "{size}");
            assert!(names(&bench.mac("")).is_empty());
            // Neither do broken connections make a difference.
            faults.cut_after.store(size / 2, Ordering::SeqCst);
            faults.cuts.store(2, Ordering::SeqCst);
            let (is_right, _, is_checked) = get(right, 0);
            assert!(is_right == Ok(true) && is_checked, "{size}");
        }
    }

    #[test]
    fn a_file_is_followed_while_its_parts_arrive_in_any_order() {
        let front = Front::default();
        let part = |n: u64| Part { at: n * PART, length: if n == 4 { 5 } else { PART } };
        thread::scope(|scope| {
            let seen = scope.spawn(|| {
                let mut reaches = vec![0];
                while let Some(more) = front.beyond(*reaches.last().unwrap()) {
                    reaches.push(more);
                }
                reaches
            });
            for n in [1, 3, 0, 4, 2] {
                front.add(part(n));
                thread::sleep(Duration::from_millis(5));
            }
            front.end();
            let seen = seen.join().unwrap();
            assert!(seen.is_sorted() && seen.last() == Some(&(4 * PART + 5)));
            assert!(seen.iter().all(|reaches| [0, 2 * PART, 4 * PART + 5].contains(reaches)), "{seen:?}");
        });
        // One that is cut short ends all the same.
        let front = Front::default();
        front.add(part(1));
        front.end();
        assert_eq!(front.beyond(0), None);
    }

    #[test]
    fn work_side_by_side_ends_with_the_first_error_that_ends_everything() {
        let bench = Bench::new("side");
        let line = Pool::new(&bench);
        let tasks: Vec<usize> = (0..200).collect();
        let seen = AtomicUsize::new(0);
        let whole = side_by_side(&line, &tasks, FILES, |_, task| {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok(*task != 7)
        });
        assert_eq!((whole.unwrap(), seen.load(Ordering::SeqCst)), (false, 200));
        seen.store(0, Ordering::SeqCst);
        let ended = side_by_side(&line, &tasks, FILES, |_, task| {
            seen.fetch_add(1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(1));
            if *task < 20 { Ok(true) } else { Err(Error::Gone) }
        });
        assert!(matches!(ended, Err(Error::Gone)));
        assert!((21..21 + FILES).contains(&seen.load(Ordering::SeqCst)));
        assert!(side_by_side(&line, &[] as &[usize], FILES, |_, _| Err(Error::Gone)).unwrap());
    }

    #[test]
    fn a_folder_with_a_file_that_can_not_be_read_is_called_incomplete() {
        use std::os::unix::fs::PermissionsExt;
        let bench = Bench::new("incomplete");
        let line = || bench.phone.connect();
        for (root, name) in [(bench.mac("Up"), "up"), (bench.there("Down"), "down")] {
            fs::create_dir(&root).unwrap();
            for file in ["a", "b", "c"] {
                fs::write(root.join(format!("{name} {file}")), content(100)).unwrap();
            }
            fs::set_permissions(root.join(format!("{name} b")), fs::Permissions::from_mode(0)).unwrap();
        }
        for upwards in [true, false] {
            let progress = Progress::default();
            progress.expect(300, 3);
            let folder = if upwards {
                bench.there(&upload(&line, &bench.mac("Up"), "/Documents", &progress).unwrap())
            } else {
                let (folder, is_whole) = download_folder(&line, "/Documents/Down", &bench.mac("Down"), &progress).unwrap();
                assert!(!is_whole);
                folder
            };
            assert!(folder.to_str().unwrap().ends_with(" (incomplete)"));
            assert_eq!(names(&folder).len(), 2);
            assert_eq!(progress.files_failed.load(Ordering::SeqCst), 1);
            assert_eq!((done(&progress), progress.bytes_total.load(Ordering::SeqCst)), ((200, 2), 200));
            let problems = progress.problems();
            assert!(problems.len() == 1 && problems[0].contains(" b: "), "{problems:?}");
        }
    }

    #[test]
    fn the_two_files_of_a_live_photo_keep_one_name() {
        let bench = Bench::new("live");
        let line = || bench.phone.connect();
        let files: Vec<gallery::File> = ["IMG_0001.HEIC", "IMG_0001.MOV"]
            .iter()
            .map(|name| {
                fs::write(bench.there(name), content(300)).unwrap();
                gallery::File { path: format!("/Documents/{name}"), name: name.to_string(), size: 300, fingerprint: None }
            })
            .collect();
        let progress = Progress::default();
        for _ in 0..2 {
            download_item(&line, &files, &bench.mac("IMG_0001.HEIC"), &progress).unwrap();
        }
        assert_eq!(names(&bench.mac("")), ["IMG_0001 2.HEIC", "IMG_0001 2.MOV", "IMG_0001.HEIC", "IMG_0001.MOV"]);
        // One of the two is gone from the phone by now: the other is still copied, and the loss is told.
        fs::remove_file(bench.there("IMG_0001.MOV")).unwrap();
        let written = download_item(&line, &files, &bench.mac("x.HEIC"), &progress).unwrap();
        assert_eq!(written, [bench.mac("x.HEIC")]);
        assert_eq!(progress.problems(), ["IMG_0001.MOV: it is no longer on the iPhone"]);
    }

    #[test]
    fn what_was_cut_off_on_this_mac_is_cleared_away() {
        let bench = Bench::new("leftovers");
        let (old, fresh, active) = (".lug-18f0-3.partial", ".lug-18f1-0.partial", Partial::new());
        for name in [old, fresh, active.0.as_str(), ".lugged.partial", "mine.partial"] {
            fs::write(bench.mac(name), b"x").unwrap();
        }
        let long_ago = SystemTime::now() - 2 * STALE;
        for name in [old, active.0.as_str(), ".lugged.partial", "mine.partial"] {
            fs::File::options().write(true).open(bench.mac(name)).unwrap().set_modified(long_ago).unwrap();
        }
        clear_leftovers_here(&bench.mac(""));
        let mut left = [fresh, active.0.as_str(), ".lugged.partial", "mine.partial"];
        left.sort();
        assert_eq!(names(&bench.mac("")), left);
    }

    #[test]
    fn a_finished_copy_never_replaces_anything() {
        let bench = Bench::new("publish");
        for (n, name) in ["a.txt", "a.txt", "A.txt"].iter().enumerate() {
            fs::write(bench.mac("finished"), content(n as u64)).unwrap();
            publish(&bench.mac("finished"), &bench.mac(name)).unwrap();
        }
        // On a disk that tells capitals apart the last one keeps its name.
        let found = names(&bench.mac(""));
        assert!(found == ["A 3.txt", "a 2.txt", "a.txt"] || found == ["A.txt", "a 2.txt", "a.txt"], "{found:?}");
        assert!(rename_to_free(&bench.mac("a.txt"), &bench.mac("a 2.txt")).is_err_and(|e| e.kind() == ErrorKind::AlreadyExists));
        let made = make_folder(&bench.mac("a.txt")).unwrap();
        assert!(made.is_dir() && names(&bench.mac("")).len() == 4);
    }

    #[test]
    fn copies_that_end_together_never_take_the_same_name() {
        const COPIES: usize = 8;
        let bench = Bench::new("together");
        let start = std::sync::Barrier::new(COPIES);
        for round in 0..60 {
            let to = bench.mac(&format!("{round}.jpg"));
            let from = |n: usize| bench.mac(&format!("{round}-{n}"));
            (0..COPIES).for_each(|n| fs::write(from(n), n.to_string()).unwrap());
            let got: Vec<usize> = thread::scope(|scope| {
                let copies: Vec<_> = (0..COPIES)
                    .map(|n| {
                        let (from, to, start) = (from(n), &to, &start);
                        scope.spawn(move || {
                            start.wait();
                            rename_in_two_steps(&from, to).is_ok().then_some(n)
                        })
                    })
                    .collect();
                copies.into_iter().filter_map(|copy| copy.join().unwrap()).collect()
            });
            // One has the name, and all the others are still there under their own.
            assert_eq!(got.len(), 1, "round {round}");
            assert_eq!(fs::read_to_string(&to).unwrap(), got[0].to_string());
            assert_eq!((0..COPIES).filter(|n| from(*n).exists()).count(), COPIES - 1);
        }
    }

    #[test]
    fn names_stay_within_what_a_disk_can_hold() {
        let long = format!("{}.jpeg", "é".repeat(125));
        assert_eq!(long.len(), LONGEST);
        let second = unique_name(&long, |name| Ok(name == long)).unwrap();
        assert!(second.len() <= LONGEST && second.ends_with("é 2.jpeg"), "{second}");
        assert!(incomplete_name(&"é".repeat(127)).len() <= LONGEST);
        assert_eq!(incomplete_name("Trip"), "Trip (incomplete)");
        // A dot early in a long name is no extension.
        let odd = format!("a.{}", "b".repeat(253));
        assert!(unique_name(&odd, |name| Ok(name == odd)).unwrap().ends_with("b 2"));
    }

    #[test]
    fn hidden_names_are_told_from_others() {
        let (one, two) = (Partial::new(), Partial::new());
        assert_ne!(one.0, two.0);
        assert!(is_partial(&one.0) && !is_leftover(&one.0));
        let name = one.0.clone();
        drop(one);
        assert!(is_leftover(&name));
        for other in [".lug-.partial", ".lug-12-0", "lug-12-0.partial", ".lug-photo-0.partial", ".IMG_1.MOV.12-0.partial"] {
            assert!(!is_partial(other), "{other}");
        }
    }

    #[test]
    fn progress_can_be_cancelled() {
        let progress = Progress::default();
        assert!(progress.check().is_ok());
        progress.expect(100, 2);
        progress.cancel();
        assert!(matches!(progress.check(), Err(Error::Cancelled)));
        assert_eq!(progress.bytes_total.load(Ordering::Relaxed), 100);
        assert_eq!(progress.files_total.load(Ordering::Relaxed), 2);
    }
}

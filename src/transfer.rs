//! Copying files between the phone and the Mac, in either direction, with a
//! running count and a way to stop.
//!
//! Nothing here overwrites: a copy that would land on an existing name gets
//! a number added instead. A download is written under a hidden name and
//! renamed when complete, so a file with its real name is always whole.

use crate::afc::{self, Afc, Mode, CHUNK};
use crate::block::Block;
use crate::gallery;
use crate::{Error, Result};
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

extern "C" {
    fn fsync(fd: std::ffi::c_int) -> std::ffi::c_int;
}

/// Hands a file's data to the disk. This does not wait for the disk to
/// empty its own cache, which `File::sync_all` does on a Mac at a cost of
/// several milliseconds a file.
fn flush_to_disk(file: &fs::File) -> Result<()> {
    // SAFETY: the descriptor belongs to `file`, which is open for the call.
    match unsafe { fsync(file.as_raw_fd()) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error().into()),
    }
}
use std::time::{Duration, UNIX_EPOCH};

/// How many files are being copied at this moment, in either direction.
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// True while a file is being copied. After the copies were told to stop,
/// this turning false says that they have tidied up after themselves.
pub fn in_flight() -> bool {
    IN_FLIGHT.load(Ordering::SeqCst) > 0
}

/// Counts one file as being copied for as long as it lives.
struct Flight;

impl Flight {
    fn new() -> Flight {
        IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
        Flight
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
}

/// `name` with ` 2`, ` 3`, … before its extension: the first that `taken`
/// does not report as in use.
pub fn unique_name(name: &str, mut taken: impl FnMut(&str) -> Result<bool>) -> Result<String> {
    if !taken(name)? {
        return Ok(name.to_string());
    }
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };
    for n in 2..10_000u32 {
        let candidate = format!("{stem} {n}{extension}");
        if !taken(&candidate)? {
            return Ok(candidate);
        }
    }
    Err(Error::Protocol("no free name left for the copy"))
}

/// A path in `folder` that nothing occupies yet, as close to `name` as possible.
pub fn unique_path(folder: &Path, name: &str) -> Result<PathBuf> {
    let name = unique_name(name, |candidate| Ok(folder.join(candidate).symlink_metadata().is_ok()))?;
    Ok(folder.join(name))
}

/// The hidden name a download is written under until it is complete. No
/// two downloads share one, also when they run at the same time.
fn partial_path(to: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = to.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    to.with_file_name(format!(".{name}.{}-{n}.partial", std::process::id()))
}

/// Gives a finished download its real name, without replacing anything.
fn publish(partial: &Path, to: &Path) -> Result<()> {
    // A hard link refuses to land on an existing name, which a rename would replace.
    match fs::hard_link(partial, to) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e.into()),
        // Some disks (exFAT, FAT) have no hard links; there a rename has to do.
        Err(_) if to.symlink_metadata().is_err() => Ok(fs::rename(partial, to)?),
        Err(e) => Err(e.into()),
    }
}

/// Copies one file from the phone to `to`, which must not exist yet.
pub fn download_file(afc: &mut Afc, from: &str, to: &Path, progress: &Progress) -> Result<()> {
    let _flight = Flight::new();
    progress.check()?;
    let info = afc.info(from)?;
    let partial = partial_path(to);
    let handle = afc.open(from, Mode::Read)?;
    let result = (|| {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&partial)?;
        let mut buffer = Block::new(CHUNK)?;
        let mut copied = 0u64;
        loop {
            progress.check()?;
            let n = afc.read(handle, &mut buffer)?;
            if n == 0 {
                break;
            }
            file.write_all(&buffer[..n])?;
            copied += n as u64;
            progress.bytes_done.fetch_add(n as u64, Ordering::Relaxed);
        }
        if copied != info.size {
            return Err(Error::Protocol("the copy is not as long as the file on the iPhone"));
        }
        if info.modified > 0 {
            let _ = file.set_modified(UNIX_EPOCH + Duration::from_nanos(info.modified));
        }
        flush_to_disk(&file)
    })();
    let closed = afc.close(handle);
    let result = result.and(closed).and_then(|()| publish(&partial, to));
    let _ = fs::remove_file(&partial);
    if result.is_ok() {
        progress.files_done.fetch_add(1, Ordering::Relaxed);
    }
    result
}

/// How much there is under a path on the phone: bytes and files.
pub fn phone_size(afc: &mut Afc, path: &str) -> Result<(u64, u64)> {
    let info = afc.info(path)?;
    if !info.is_dir {
        return Ok((info.size, 1));
    }
    let mut total = (0, 0);
    for name in afc.read_dir(path)? {
        match phone_size(afc, &afc::join(path, &name)) {
            Ok((bytes, files)) => total = (total.0 + bytes, total.1 + files),
            Err(e) if e.is_not_found() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

/// Copies a file, or a folder with everything in it, from the phone to `to`,
/// which must not exist yet.
pub fn download_tree(afc: &mut Afc, from: &str, to: &Path, progress: &Progress) -> Result<()> {
    progress.check()?;
    if !afc.info(from)?.is_dir {
        return download_file(afc, from, to, progress);
    }
    fs::create_dir(to)?;
    for name in afc.read_dir(from)? {
        download_tree(afc, &afc::join(from, &name), &to.join(&name), progress)?;
    }
    Ok(())
}

/// Copies every file of a gallery item into the folder of `first`, the place
/// the main file was asked to go. The other files get free names beside it.
/// Returns the paths written.
pub fn download_item(afc: &mut Afc, files: &[gallery::File], first: &Path, progress: &Progress) -> Result<Vec<PathBuf>> {
    let folder = first.parent().ok_or(Error::Protocol("a destination without a folder"))?;
    let mut written = Vec::with_capacity(files.len());
    for (i, file) in files.iter().enumerate() {
        if i == 0 {
            download_file(afc, &file.path, first, progress)?;
            written.push(first.to_path_buf());
            continue;
        }
        // Another copy running at the same time can take the free name first; then the next one is tried.
        let mut tries = 0;
        loop {
            let to = unique_path(folder, &file.name)?;
            match download_file(afc, &file.path, &to, progress) {
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists && tries < 4 => tries += 1,
                Err(e) => return Err(e),
                Ok(()) => {
                    written.push(to);
                    break;
                }
            }
        }
    }
    Ok(written)
}

/// How much there is under a path on the Mac: bytes and files. Links are not followed.
pub fn local_size(path: &Path) -> (u64, u64) {
    let Ok(meta) = path.symlink_metadata() else { return (0, 0) };
    if meta.is_file() {
        return (meta.len(), 1);
    }
    if !meta.is_dir() {
        return (0, 0);
    }
    let mut total = (0, 0);
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let (bytes, files) = local_size(&entry.path());
            total = (total.0 + bytes, total.1 + files);
        }
    }
    total
}

fn upload_file(afc: &mut Afc, from: &Path, to: &str, progress: &Progress) -> Result<()> {
    let _flight = Flight::new();
    progress.check()?;
    let mut file = fs::File::open(from)?;
    let modified = file.metadata().and_then(|m| m.modified()).ok();
    let handle = afc.open(to, Mode::Write)?;
    let result = (|| {
        let mut buffer = Block::new(CHUNK)?;
        loop {
            progress.check()?;
            let n = file.read(&mut buffer)?;
            if n == 0 {
                return Ok(());
            }
            afc.write(handle, &buffer[..n])?;
            progress.bytes_done.fetch_add(n as u64, Ordering::Relaxed);
        }
    })();
    let closed = afc.close(handle);
    match result.and(closed) {
        Ok(()) => {
            if let Some(nanos) = modified.and_then(|m| m.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos() as u64) {
                let _ = afc.set_modified(to, nanos);
            }
            progress.files_done.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        Err(e) => {
            let _ = afc.remove(to);
            Err(e)
        }
    }
}

fn upload_into(afc: &mut Afc, from: &Path, to: &str, progress: &Progress) -> Result<()> {
    progress.check()?;
    let meta = from.symlink_metadata()?;
    if meta.is_file() {
        return upload_file(afc, from, to, progress);
    }
    if !meta.is_dir() {
        return Ok(());
    }
    afc.make_dir(to)?;
    let mut entries: Vec<PathBuf> = fs::read_dir(from)?.flatten().map(|e| e.path()).collect();
    entries.sort();
    for entry in entries {
        let Some(name) = entry.file_name().and_then(|n| n.to_str()) else { continue };
        if name == ".DS_Store" {
            continue;
        }
        upload_into(afc, &entry, &afc::join(to, name), progress)?;
    }
    Ok(())
}

/// Copies a file, or a folder with everything in it, from the Mac into a
/// folder on the phone. Returns the name it got there.
pub fn upload(afc: &mut Afc, from: &Path, folder: &str, progress: &Progress) -> Result<String> {
    let wanted = from.file_name().and_then(|n| n.to_str()).ok_or(Error::Protocol("a file without a usable name"))?;
    let name = unique_name(wanted, |candidate| afc.exists(&afc::join(folder, candidate)))?;
    upload_into(afc, from, &afc::join(folder, &name), progress)?;
    Ok(name)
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

/// The AFC status for a name that is in use.
pub const EXISTS: u64 = 16;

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
    } else if name.len() > 255 {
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
        return Err(Error::Afc(EXISTS));
    }
    afc.rename(&afc::join(folder, from), &target)
}

/// Fails early when the phone has less room than a copy needs.
pub fn check_space(afc: &mut Afc, needed: u64) -> Result<()> {
    // A little is kept back so the phone is never filled to the last byte.
    const RESERVE: u64 = 200 << 20;
    match afc.free_space() {
        Ok(free) if free < needed.saturating_add(RESERVE) => Err(Error::Afc(18)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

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

    #[test]
    fn downloads_are_written_under_a_hidden_name_first() {
        let first = partial_path(Path::new("/tmp/x/IMG_1.MOV"));
        let second = partial_path(Path::new("/tmp/x/IMG_1.MOV"));
        for partial in [&first, &second] {
            let name = partial.file_name().unwrap().to_str().unwrap();
            assert_eq!(partial.parent(), Some(Path::new("/tmp/x")));
            assert!(name.starts_with(".IMG_1.MOV.") && name.ends_with(".partial"), "{name}");
        }
        // Two copies of the same file at the same time must not share one.
        assert_ne!(first, second);
    }

    #[test]
    fn local_sizes_count_files_and_skip_links() {
        let folder = std::env::temp_dir().join(format!("lug-test-{}-size", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(folder.join("sub")).unwrap();
        fs::write(folder.join("a"), b"12345").unwrap();
        fs::write(folder.join("sub/b"), b"123").unwrap();
        std::os::unix::fs::symlink(folder.join("a"), folder.join("link")).unwrap();
        assert_eq!(local_size(&folder), (8, 2));
        assert_eq!(local_size(&folder.join("a")), (5, 1));
        assert_eq!(local_size(&folder.join("missing")), (0, 0));
        fs::remove_dir_all(&folder).unwrap();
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

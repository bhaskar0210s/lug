//! Dragging out of the window. What leaves is a promise: a name now, and the
//! file itself once it has been dropped somewhere. The copying happens on a
//! queue of its own, several items at a time.
//!
//! A file that can't be copied is noted and the others go on. When the phone
//! is unplugged, they wait for it to come back.

use super::session::{self, Route};
use super::{bytes, ns, on_main, with_shell};
use block2::RcBlock;
use lug::disk::Disk;
use lug::transfer::{self, Flight, Progress};
use lug::{gallery, Error, Result};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass, Message};
use objc2_app_kit::{NSFilePromiseProvider, NSFilePromiseProviderDelegate};
use objc2_foundation::{
    NSError, NSNumber, NSObject, NSObjectProtocol, NSOperationQueue, NSString, NSURLResourceKey, NSURLVolumeAvailableCapacityForImportantUsageKey,
    NSURLVolumeAvailableCapacityKey, NSURLVolumeIsRootFileSystemKey, NSURLVolumeLocalizedNameKey, NSURL,
};
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How many items are copied at once.
const ITEMS: usize = transfer::FILES;
/// How many of them to disks that gain nothing by that, such as a USB stick.
const SLOW_ITEMS: usize = 2;

/// How long a promise that was dragged but never dropped is kept.
const UNDROPPED: Duration = Duration::from_secs(600);

/// What a promise stands for.
pub enum Source {
    /// A gallery item: all of its files.
    Gallery(Vec<gallery::File>),
    /// A file or folder in an app's documents.
    Documents { app: String, path: String, is_dir: bool },
}

/// What is dragged or copied together, and so goes to the same place.
#[derive(Default)]
struct Batch {
    /// The size of all of it, as far as known.
    bytes: AtomicU64,
    /// Why all of it together does not fit where it goes, if so. The first
    /// job looks into it, and the others wait for what comes of that.
    refused: OnceLock<Option<String>>,
}

struct Job {
    name: String,
    /// The phone it is on, by its identifier: the one to wait for when it is unplugged.
    phone: String,
    source: Source,
    /// The size, as far as it is known before the copy starts.
    bytes: u64,
    files: u64,
    batch: Arc<Batch>,
    /// Set when the drop was accepted and the job was added to the count.
    progress: Option<Arc<Progress>>,
    made: Instant,
}

pub struct Ivars {
    queue: Retained<NSOperationQueue>,
    jobs: Mutex<HashMap<isize, Job>>,
    next: AtomicIsize,
    /// What the promises made now belong to: a new one for every drag.
    batch: Mutex<Arc<Batch>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "LugPromises"]
    #[ivars = Ivars]
    pub struct Promises;

    unsafe impl NSObjectProtocol for Promises {}

    unsafe impl NSFilePromiseProviderDelegate for Promises {
        /// Called on the main thread when a drop is accepted.
        #[unsafe(method_id(filePromiseProvider:fileNameForType:))]
        fn file_name(&self, provider: &NSFilePromiseProvider, _file_type: &NSString) -> Retained<NSString> {
            self.name_for(provider)
        }

        /// Called on the copying queue.
        #[unsafe(method(filePromiseProvider:writePromiseToURL:completionHandler:))]
        fn write(&self, provider: &NSFilePromiseProvider, url: &NSURL, completion: &block2::DynBlock<dyn Fn(*mut NSError)>) {
            let job = key(provider).and_then(|key| self.ivars().jobs.lock().unwrap_or_else(|e| e.into_inner()).remove(&key));
            let to = url.path().map(|p| PathBuf::from(p.to_string()));
            let result = match (job, to) {
                (Some(job), Some(to)) => copy(job, &to),
                _ => Err(Error::Protocol("a drop without a destination")),
            };
            match result {
                Ok(()) => completion.call((std::ptr::null_mut(),)),
                Err(error) => {
                    // 3072 is "the user cancelled", which the receiver passes over in silence.
                    let code = if matches!(error, Error::Cancelled) { 3072 } else { 512 };
                    let error = NSError::new(code, &ns("NSCocoaErrorDomain"));
                    completion.call((Retained::as_ptr(&error).cast_mut(),));
                }
            }
        }

        #[unsafe(method_id(operationQueueForFilePromiseProvider:))]
        fn queue(&self, _provider: &NSFilePromiseProvider) -> Retained<NSOperationQueue> {
            self.ivars().queue.clone()
        }
    }
);

// SAFETY: everything the object holds is behind a lock or atomic, and the
// operation queue may be used from any thread. The object is made to be
// called on the main thread and on its copying queue at once.
unsafe impl Send for Promises {}
unsafe impl Sync for Promises {}

/// The number a provider carries to find its job again.
fn key(provider: &NSFilePromiseProvider) -> Option<isize> {
    let info = provider.userInfo()?;
    Some(info.downcast_ref::<NSNumber>()?.as_isize())
}

/// A slash cannot be part of a file name on the Mac; a colon there is shown as one.
fn name_here(name: &str) -> String {
    name.replace('/', ":")
}

impl Promises {
    pub fn new() -> Retained<Promises> {
        let queue = NSOperationQueue::new();
        queue.setMaxConcurrentOperationCount(ITEMS as isize);
        queue.setName(Some(&ns("copying")));
        let this = Self::alloc().set_ivars(Ivars {
            queue,
            jobs: Mutex::new(HashMap::new()),
            next: AtomicIsize::new(1),
            batch: Mutex::new(Arc::default()),
        });
        // SAFETY: NSObject's `init` is the designated initializer of the superclass.
        unsafe { msg_send![super(this), init] }
    }

    /// The name of a promised file. Asking for it means the drop was
    /// accepted, so the copy is added to the count the window shows.
    fn name_for(&self, provider: &NSFilePromiseProvider) -> Retained<NSString> {
        let mut jobs = self.ivars().jobs.lock().unwrap_or_else(|e| e.into_inner());
        let Some(job) = key(provider).and_then(|key| jobs.get_mut(&key)) else { return ns("file") };
        if job.progress.is_none() {
            let counted = with_shell(|shell| {
                let progress = shell.status.progress();
                progress.expect(job.bytes, job.files);
                shell.status.begin();
                progress
            });
            job.progress = counted;
        }
        ns(&job.name)
    }

    /// Makes the object a drag carries for one item. `bytes` and `files` are
    /// what is known of its size.
    pub fn provider(&self, name: &str, file_type: &str, source: Source, bytes: u64, files: u64) -> Retained<NSFilePromiseProvider> {
        let key = self.ivars().next.fetch_add(1, Ordering::Relaxed);
        let batch = self.ivars().batch.lock().unwrap_or_else(|e| e.into_inner()).clone();
        batch.bytes.fetch_add(bytes, Ordering::Relaxed);
        let job = Job { name: name_here(name), phone: session::udid(), source, bytes, files, batch, progress: None, made: Instant::now() };
        let mut jobs = self.ivars().jobs.lock().unwrap_or_else(|e| e.into_inner());
        // Promises of earlier drags that were never dropped anywhere are forgotten.
        jobs.retain(|_, job| job.progress.is_some() || job.made.elapsed() < UNDROPPED);
        jobs.insert(key, job);
        drop(jobs);
        let provider = NSFilePromiseProvider::initWithFileType_delegate(
            NSFilePromiseProvider::alloc(),
            &ns(file_type),
            ProtocolObject::from_ref(self),
        );
        // SAFETY: the user info is a plain number, read back in `key`.
        unsafe { provider.setUserInfo(Some(&NSNumber::new_isize(key))) };
        provider
    }

    /// A drag has begun: the promises made from now on are for another one.
    pub fn drag_began(&self) {
        *self.ivars().batch.lock().unwrap_or_else(|e| e.into_inner()) = Arc::default();
    }

    /// Copies things into a folder on the Mac without a drag. Each is a
    /// name, a source, and its bytes and files as far as known.
    pub fn copy_to(&self, folder: &Path, items: Vec<(String, Source, u64, u64)>) {
        let counted = with_shell(|shell| {
            let progress = shell.status.progress();
            for item in &items {
                progress.expect(item.2, item.3);
            }
            shell.status.begin();
            progress
        });
        let Some(progress) = counted else { return };
        let batch = Arc::new(Batch { bytes: AtomicU64::new(items.iter().map(|item| item.2).sum()), refused: OnceLock::new() });
        for (name, source, bytes, files) in items {
            let (phone, batch, progress) = (session::udid(), batch.clone(), Some(progress.clone()));
            let job = Job { name: name_here(&name), phone, source, bytes, files, batch, progress, made: Instant::now() };
            let job = Mutex::new(Some(job));
            let folder = folder.to_path_buf();
            let block = RcBlock::new(move || {
                let Some(job) = job.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
                // A name that is taken by then gets a number.
                let to = folder.join(&job.name);
                let _ = copy(job, &to);
            });
            // SAFETY: the block owns everything it uses and may run on the queue's thread.
            unsafe { self.ivars().queue.addOperationWithBlock(&block) };
        }
    }
}

/// One of the numbers or names the system gives about the disk `folder` is on.
fn about_disk<T: Message>(folder: &NSURL, key: &NSURLResourceKey) -> Option<Retained<T>>
where
    T: objc2::DowncastTarget,
{
    let mut value = None;
    // SAFETY: the value is asked for its class before it is used.
    unsafe { folder.getResourceValue_forKey_error(&mut value, key) }.ok()?;
    value?.downcast::<T>().ok()
}

/// How much room of a disk can be counted on, when it has `now` free.
///
/// The system also has a number with all that it would clear away to make
/// room, which takes it a while to work out. On the disk the Mac starts from,
/// it does so in time while a file is being written. For another volume, that
/// number can count what lies on a different one and is no help here, and a
/// copy that relied on it would fill the volume to the last byte.
fn usable(now: Option<u64>, is_startup_disk: bool, cleared: impl FnOnce() -> Option<u64>) -> Option<u64> {
    if is_startup_disk {
        cleared().max(now)
    } else {
        now
    }
}

/// What to say when the disk that holds `folder` has less room than `needed`. `None` when it fits.
fn lacks_room(folder: &Path, needed: u64) -> Option<String> {
    let url = NSURL::fileURLWithPath_isDirectory(&ns(folder.to_str()?), true);
    // SAFETY: the keys are constant strings exported by Foundation.
    let (cleared, plain, startup, name) =
        unsafe { (NSURLVolumeAvailableCapacityForImportantUsageKey, NSURLVolumeAvailableCapacityKey, NSURLVolumeIsRootFileSystemKey, NSURLVolumeLocalizedNameKey) };
    let number = |key| about_disk::<NSNumber>(&url, key);
    let now = number(plain).map(|free| free.as_u64());
    if now.is_some_and(|free| needed <= free) {
        return None;
    }
    let is_startup_disk = number(startup).is_some_and(|is| is.as_bool());
    let free = usable(now, is_startup_disk, || number(cleared).map(|free| free.as_u64()))?;
    if needed <= free {
        return None;
    }
    let name = about_disk::<NSString>(&url, name).map_or("this disk".to_string(), |name| format!("“{name}”"));
    Some(format!("Not enough room on {name}: {} to copy, {} free", bytes(needed), bytes(free)))
}

/// How many items are being copied to a slow disk at this moment.
static SLOW: Mutex<usize> = Mutex::new(0);
static SLOW_DONE: Condvar = Condvar::new();

/// The turn of an item that goes to a slow disk, for as long as it is copied.
struct Turn(());

impl Turn {
    /// Waits for it. `None` when the disk that `folder` is on needs no turns.
    fn new(folder: &Path) -> Option<Turn> {
        if File::open(folder).ok().and_then(|folder| Disk::of(&folder)).is_some_and(|disk| disk.is_nimble()) {
            return None;
        }
        let mut slow = SLOW.lock().unwrap_or_else(|e| e.into_inner());
        while *slow >= SLOW_ITEMS {
            slow = SLOW_DONE.wait(slow).unwrap_or_else(|e| e.into_inner());
        }
        *slow += 1;
        Some(Turn(()))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        *SLOW.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        SLOW_DONE.notify_one();
    }
}

/// Copies what a job stands for to `to`, or beside it when that name is
/// taken, and sees to it that the window tells what could not be copied.
fn copy(job: Job, to: &Path) -> Result<()> {
    let _flight = Flight::new();
    let progress = job.progress.clone().unwrap_or_default();
    let folder = to.parent().unwrap_or(to);
    let _turn = Turn::new(folder);
    if progress.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let refused = job.batch.refused.get_or_init(|| lacks_room(folder, job.batch.bytes.load(Ordering::Relaxed)));
    // Others may have filled the disk since.
    let result = match refused.clone().or_else(|| lacks_room(folder, job.bytes)) {
        Some(lacking) => return Err(end_batch(&progress, lacking)),
        None => fetch(&job, to, &progress),
    };
    result.map_err(|error| match error {
        _ if progress.is_cancelled() => Error::Cancelled,
        error if error.ends_everything() => end_batch(&progress, format!("Couldn't copy {}: {error}", job.name)),
        error => error,
    })
}

/// Stops everything counted by `progress` and says why.
fn end_batch(progress: &Arc<Progress>, why: String) -> Error {
    let progress = progress.clone();
    on_main(move |shell| shell.status.fail(&progress, &why));
    Error::Cancelled
}

/// Copies the files. What could not be copied is noted in `progress`, unless the rest would fail too.
fn fetch(job: &Job, to: &Path, progress: &Arc<Progress>) -> Result<()> {
    // Notes a problem that came before anything was copied.
    let note = |bytes: u64, files: u64, error: Error| {
        if !error.ends_everything() {
            progress.failed(&job.name, bytes, files, &error);
        }
        error
    };
    match &job.source {
        Source::Gallery(files) => {
            let line = Route::new(&job.phone, None, progress);
            let written = transfer::download_item(&line, files, to, progress)?;
            // The receiver is told when something is missing; the window has said what.
            (written.len() == files.len()).then_some(()).ok_or(Error::Differs)
        }
        Source::Documents { app, path, is_dir: false } => {
            let line = Route::new(&job.phone, Some(app), progress);
            transfer::download_file(&line, path, to, progress).map(|_| ()).map_err(|error| note(job.bytes, job.files, error))
        }
        Source::Documents { app, path, is_dir: true } => {
            let line = Route::new(&job.phone, Some(app), progress);
            // A folder was counted as one file of unknown size when it was dropped.
            let (size, files) = transfer::on_line(&line, |afc| transfer::phone_size(afc, path)).map_err(|error| note(0, job.files, error))?;
            progress.expect(size, files.saturating_sub(1));
            if let Some(lacking) = lacks_room(to.parent().unwrap_or(to), size) {
                return Err(end_batch(progress, lacking));
            }
            let (_, is_whole) = transfer::download_folder(&line, path, to, progress).map_err(|error| note(size, files.max(1), error))?;
            if files == 0 {
                progress.files_done.fetch_add(1, Ordering::Relaxed);
            }
            is_whole.then_some(()).ok_or(Error::Differs)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disk_is_asked_whether_a_copy_fits() {
        let folder = std::env::temp_dir();
        assert_eq!(lacks_room(&folder, 0), None);
        let said = lacks_room(&folder, u64::MAX).unwrap();
        assert!(said.starts_with("Not enough room on “") && said.ends_with(" free"), "{said}");
        // A folder that is not there says nothing; making the file then does.
        assert_eq!(lacks_room(Path::new("/nonexistent/folder"), 1), None);
    }

    #[test]
    fn what_could_be_cleared_away_counts_on_the_startup_disk_only() {
        assert_eq!(usable(Some(3), true, || Some(10)), Some(10));
        assert_eq!(usable(Some(3), true, || None), Some(3));
        assert_eq!(usable(None, true, || Some(10)), Some(10));
        assert_eq!(usable(Some(3), false, || Some(10)), Some(3));
        assert_eq!(usable(Some(3), false, || unreachable!("it takes a while")), Some(3));
        assert_eq!(usable(None, false, || Some(10)), None);
    }

    #[test]
    fn a_slash_in_a_name_is_kept_as_the_mac_writes_it() {
        assert_eq!(name_here("Plan 1/2.pdf"), "Plan 1:2.pdf");
    }
}

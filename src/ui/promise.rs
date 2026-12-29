//! Dragging out of the window. What leaves is a promise: a name now, and the
//! file itself once it has been dropped somewhere. The copying happens on a
//! queue of its own, two files at a time, each on its own connection:
//! measured over a USB 2 cable, two connections together carry 41 MB/s where
//! one carries 39, and a third adds under 1 MB/s.

use super::session;
use super::{ns, on_main, with_shell};
use lug::transfer::{self, Progress};
use lug::{gallery, Error, Result};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use block2::RcBlock;
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass, Message};
use objc2_app_kit::{NSFilePromiseProvider, NSFilePromiseProviderDelegate};
use objc2_foundation::{NSError, NSNumber, NSObject, NSObjectProtocol, NSOperationQueue, NSString, NSURL};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How many copies run at once.
const LANES: usize = 2;

/// How long a promise that was dragged but never dropped is kept.
const UNDROPPED: Duration = Duration::from_secs(600);

/// What a promise stands for.
pub enum Source {
    /// A gallery item: all of its files.
    Gallery(Vec<gallery::File>),
    /// A file or folder in an app's documents.
    Documents { app: String, path: String, is_dir: bool },
}

struct Job {
    name: String,
    source: Source,
    /// The size, as far as it is known before the copy starts.
    bytes: u64,
    files: u64,
    /// Set when the drop was accepted and the job was added to the count.
    progress: Option<Arc<Progress>>,
    made: Instant,
}

pub struct Ivars {
    queue: Retained<NSOperationQueue>,
    jobs: Mutex<HashMap<isize, Job>>,
    next: AtomicIsize,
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
                (Some(job), Some(to)) => self.copy(job, &to),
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

impl Promises {
    pub fn new() -> Retained<Promises> {
        let queue = NSOperationQueue::new();
        queue.setMaxConcurrentOperationCount(LANES as isize);
        queue.setName(Some(&ns("copying")));
        let this = Self::alloc().set_ivars(Ivars {
            queue,
            jobs: Mutex::new(HashMap::new()),
            next: AtomicIsize::new(1),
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
        // A slash cannot be part of a file name on the Mac; a colon there is shown as one.
        let job = Job { name: name.replace('/', ":"), source, bytes, files, progress: None, made: Instant::now() };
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
        for (name, source, bytes, files) in items {
            let job = Job { name: name.replace('/', ":"), source, bytes, files, progress: Some(progress.clone()), made: Instant::now() };
            let job = Mutex::new(Some(job));
            let this = self.retain();
            let folder = folder.to_path_buf();
            let block = RcBlock::new(move || {
                let Some(job) = job.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
                match transfer::unique_path(&folder, &job.name) {
                    Ok(to) => {
                        let _ = this.copy(job, &to);
                    }
                    Err(error) => {
                        let message = format!("Couldn't copy {}: {error}", job.name);
                        if let Some(progress) = job.progress {
                            on_main(move |shell| shell.status.fail(&progress, &message));
                        }
                    }
                }
            });
            // SAFETY: the block owns everything it uses and may run on the queue's thread.
            unsafe { self.ivars().queue.addOperationWithBlock(&block) };
        }
    }

    fn copy(&self, job: Job, to: &Path) -> Result<()> {
        let progress = job.progress.unwrap_or_default();
        let result = match &job.source {
            Source::Gallery(files) => session::with_media(|afc| transfer::download_item(afc, files, to, &progress).map(|_| ())),
            Source::Documents { app, path, is_dir: false } => session::with_documents(app, |afc| transfer::download_file(afc, path, to, &progress)),
            Source::Documents { app, path, is_dir: true } => session::with_documents(app, |afc| {
                // A folder was counted as one file of unknown size when it was dropped.
                let (bytes, files) = transfer::phone_size(afc, path)?;
                progress.expect(bytes, files.saturating_sub(1));
                transfer::download_tree(afc, path, to, &progress)?;
                if files == 0 {
                    progress.files_done.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            }),
        };
        if let Err(error) = &result {
            if !matches!(error, Error::Cancelled) {
                let message = format!("Couldn't copy {}: {error}", job.name);
                on_main(move |shell| shell.status.fail(&progress, &message));
            }
        }
        result
    }
}

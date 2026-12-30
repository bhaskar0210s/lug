//! What comes into the window: files dragged from the Finder, and files
//! that other apps promise, such as a picture from Photos or an attachment
//! from Mail. They go into an app's documents. The gallery takes nothing: a
//! phone lets nothing be added to its photo library over the cable.

use super::{count, ns, on_main, with_shell};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSDragOperation, NSDraggingInfo, NSFilePromiseReceiver, NSPasteboard, NSPasteboardTypeFileURL, NSPasteboardURLReadingFileURLsOnlyKey, NSResponder,
    NSView,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSOperationQueue, NSRect, NSString, NSURL};
use std::cell::Cell;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// The kinds of drag a place takes that copies files to the phone.
pub fn drag_types() -> Retained<NSArray<NSString>> {
    let mut types = NSFilePromiseReceiver::readableDraggedTypes().to_vec();
    // SAFETY: the type is a constant string exported by AppKit.
    types.push(unsafe { NSPasteboardTypeFileURL }.into());
    NSArray::from_retained_slice(&types)
}

/// A folder for files on their way from another app to the phone. It goes,
/// with what is in it, when nothing uses it any more.
pub struct Halfway(PathBuf);

impl Halfway {
    fn new() -> std::io::Result<Halfway> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!("{}-{}-{}", env!("CARGO_PKG_NAME"), std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let folder = std::env::temp_dir().join(name);
        // One that a run with the same number left behind.
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder)?;
        Ok(Halfway(folder))
    }

    /// A folder in it for the `n`th thing another app hands over. Two pictures
    /// can come under one name, and in one folder the second would take the
    /// place of the first.
    fn place(&self, n: usize) -> std::io::Result<PathBuf> {
        let folder = self.0.join(n.to_string());
        std::fs::create_dir(&folder)?;
        Ok(folder)
    }
}

impl Drop for Halfway {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Files that are here, and the folder that goes when they have been copied, if they are in one.
pub struct Arrived {
    pub paths: Vec<PathBuf>,
    /// Only kept, never looked at: the folder is there for as long as this is.
    _halfway: Option<Arc<Halfway>>,
}

impl Arrived {
    /// Files that stay where they are.
    pub fn here(paths: Vec<PathBuf>) -> Arrived {
        Arrived { paths, _halfway: None }
    }
}

/// What a drag carries: files on this Mac, and files another app will hand over.
pub struct Load {
    paths: Vec<PathBuf>,
    promises: Vec<Retained<NSFilePromiseReceiver>>,
}

/// The path a file URL stands for. A drag can carry a reference to the file in its place.
fn path_of(url: &NSURL) -> Option<PathBuf> {
    let path = url.filePathURL().map_or_else(|| url.path(), |url| url.path())?;
    Some(PathBuf::from(path.to_string()))
}

impl Load {
    /// Reads what is on a drag's pasteboard. A promise comes before a file:
    /// where an app offers both, the file may be a small picture of the thing.
    pub fn read(pasteboard: &NSPasteboard) -> Load {
        let classes: Retained<NSArray<AnyClass>> = NSArray::from_slice(&[NSFilePromiseReceiver::class(), NSURL::class()]);
        let yes: Retained<AnyObject> = NSNumber::new_bool(true).into();
        // SAFETY: the key is a constant string exported by AppKit.
        let options = NSDictionary::from_slices(&[unsafe { NSPasteboardURLReadingFileURLsOnlyKey }], &[&*yes]);
        // SAFETY: both classes can be read from a pasteboard, and the option is a number, as its key calls for.
        let objects = unsafe { pasteboard.readObjectsForClasses_options(&classes, Some(&options)) };
        let mut load = Load { paths: Vec::new(), promises: Vec::new() };
        for object in objects.iter().flat_map(|objects| objects.iter()) {
            match object.downcast::<NSFilePromiseReceiver>() {
                Ok(promise) => load.promises.push(promise),
                Err(object) => load.paths.extend(object.downcast::<NSURL>().ok().and_then(|url| path_of(&url))),
            }
        }
        load
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.promises.is_empty()
    }

    /// Hands everything to `done`, on the main thread, once it is here: at
    /// once for files, and when the other app has written them for promises.
    pub fn fetch(self, done: impl FnOnce(Arrived) + Send + 'static) {
        let Load { paths, promises } = self;
        if promises.is_empty() {
            done(Arrived::here(paths));
            return;
        }
        let halfway = match Halfway::new() {
            Ok(halfway) => Arc::new(halfway),
            Err(error) => {
                with_shell(|shell| shell.status.say(&format!("Couldn't make room for the files: {error}")));
                return;
            }
        };
        let expected: usize = promises.iter().map(|promise| promise.fileTypes().count().max(1)).sum();
        with_shell(|shell| shell.status.set_work(Some(&format!("Waiting for {} from the other app…", files(expected)))));
        let taking = Arc::new(Taking {
            left: AtomicUsize::new(expected),
            here: Mutex::new((paths, Vec::new())),
            done: Mutex::new(Some(Box::new(done))),
            halfway: halfway.clone(),
        });
        let queue = NSOperationQueue::new();
        queue.setMaxConcurrentOperationCount(1);
        for (n, promise) in promises.iter().enumerate() {
            let taking = taking.clone();
            let folder = match halfway.place(n) {
                Ok(folder) => NSURL::fileURLWithPath_isDirectory(&ns(&folder.to_string_lossy()), true),
                Err(error) => {
                    for _ in 0..promise.fileTypes().count().max(1) {
                        taking.one(Err(error.to_string()));
                    }
                    continue;
                }
            };
            // The block keeps the promise for as long as files may still come from it.
            let kept = promise.clone();
            let reader = RcBlock::new(move |url: NonNull<NSURL>, error: *mut NSError| {
                let _ = &kept;
                // SAFETY: the receiver hands over a live URL, and an error or nil.
                let (url, error) = unsafe { (url.as_ref(), error.as_ref()) };
                taking.one(match error {
                    None => path_of(url).ok_or_else(|| "it has no path".to_string()),
                    Some(error) => Err(error.localizedDescription().to_string()),
                });
            });
            #[cfg(feature = "dev")]
            if super::dev::receive(&folder, &queue, &reader) {
                continue;
            }
            // SAFETY: the options are empty, and the queue may be used from any thread.
            unsafe { promise.receivePromisedFilesAtDestination_options_operationQueue_reader(&folder, &NSDictionary::new(), &queue, &reader) };
        }
    }
}

/// `1 file`, `12 files`.
fn files(n: usize) -> String {
    if n == 1 {
        "1 file".to_string()
    } else {
        format!("{} files", count(n))
    }
}

type Done = Box<dyn FnOnce(Arrived) + Send>;

/// Promised files while they come in.
struct Taking {
    left: AtomicUsize,
    /// The files that are here, and why others are not.
    here: Mutex<(Vec<PathBuf>, Vec<String>)>,
    done: Mutex<Option<Done>>,
    halfway: Arc<Halfway>,
}

impl Taking {
    /// One more file is here, or will not come.
    fn one(&self, file: Result<PathBuf, String>) {
        {
            let mut here = self.here.lock().unwrap_or_else(|e| e.into_inner());
            match file {
                Ok(path) => here.0.push(path),
                Err(reason) => here.1.push(reason),
            }
        }
        let before = self.left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1));
        if before != Ok(1) {
            return;
        }
        let Some(done) = self.done.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
        let (paths, missing) = std::mem::take(&mut *self.here.lock().unwrap_or_else(|e| e.into_inner()));
        let halfway = Some(self.halfway.clone());
        on_main(move |shell| {
            shell.status.set_work(None);
            if let Some(reason) = missing.first() {
                shell.status.say(&format!("The other app did not hand over {}: {reason}", files(missing.len())));
            }
            if !paths.is_empty() {
                done(Arrived { paths, _halfway: halfway });
            }
        });
    }
}

/// Said while files are held over the gallery.
const NO_WAY_IN: &str = "Photos can't be added to the gallery by cable. Hold the drag over Files above to put them into an app.";

pub struct LandingIvars {
    /// Whether a drag is over it and the strip says that it can't land.
    told: Cell<bool>,
}

define_class!(
    /// The middle of the window. It hears of what is dragged over the gallery,
    /// or over the text that stands in its place, to say that nothing can land
    /// there; the lists of files take what is dragged over them themselves.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LugLanding"]
    #[ivars = LandingIvars]
    pub struct Landing;

    unsafe impl NSObjectProtocol for Landing {}

    impl Landing {
        #[unsafe(method(draggingEntered:))]
        fn dragging_entered(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            self.aim(info)
        }

        #[unsafe(method(draggingUpdated:))]
        fn dragging_updated(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            self.aim(info)
        }

        #[unsafe(method(draggingExited:))]
        fn dragging_exited(&self, _info: Option<&AnyObject>) {
            self.leave();
        }

        #[unsafe(method(draggingEnded:))]
        fn dragging_ended(&self, _info: Option<&AnyObject>) {
            self.leave();
        }
    }
);

impl Landing {
    pub fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Landing> {
        let this = Self::alloc(mtm).set_ivars(LandingIvars { told: Cell::new(false) });
        // SAFETY: `initWithFrame:` is the designated initializer of the superclass.
        let this: Retained<Landing> = unsafe { msg_send![super(this), initWithFrame: frame] };
        this.registerForDraggedTypes(&drag_types());
        this
    }

    /// Says why the gallery takes nothing, and takes nothing.
    fn aim(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
        // A drag that began in this window is on its way out of it.
        if info.draggingSource().is_some() || with_shell(|shell| shell.shows_gallery()) != Some(true) {
            self.leave();
        } else if !self.ivars().told.replace(true) {
            with_shell(|shell| shell.status.set_hint(Some(NO_WAY_IN)));
        }
        NSDragOperation::None
    }

    fn leave(&self) {
        if self.ivars().told.replace(false) {
            with_shell(|shell| shell.status.set_hint(None));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_halfway_folder_goes_when_it_is_let_go_of() {
        let halfway = Arc::new(Halfway::new().unwrap());
        let folder = halfway.0.clone();
        std::fs::write(folder.join("a.jpg"), b"x").unwrap();
        let other = halfway.clone();
        drop(halfway);
        assert!(folder.exists());
        drop(other);
        assert!(!folder.exists());
    }

    #[test]
    fn files_that_come_under_one_name_do_not_touch_each_other() {
        let halfway = Halfway::new().unwrap();
        let places: Vec<PathBuf> = (0..3).map(|n| halfway.place(n).unwrap().join("IMG_0001.HEIC")).collect();
        for (n, path) in places.iter().enumerate() {
            std::fs::write(path, [n as u8]).unwrap();
        }
        for (n, path) in places.iter().enumerate() {
            assert_eq!(std::fs::read(path).unwrap(), [n as u8]);
        }
    }

    #[test]
    fn a_drag_is_read_from_its_pasteboard() {
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();
        let file = std::env::temp_dir().join(format!("lug-test-{} é.jpg", std::process::id()));
        std::fs::write(&file, b"x").unwrap();
        let url = NSURL::fileURLWithPath(&ns(&file.to_string_lossy()));
        pasteboard.clearContents();
        assert!(pasteboard.writeObjects(&NSArray::from_retained_slice(&[ProtocolObject::from_retained(url)])));
        let load = Load::read(&pasteboard);
        assert_eq!((load.paths.len(), load.promises.len()), (1, 0));
        assert_eq!(load.paths[0].canonicalize().unwrap(), file.canonicalize().unwrap());
        // An address on the web is no file.
        let url = NSURL::URLWithString(&ns("https://example.com/a.jpg")).unwrap();
        pasteboard.clearContents();
        pasteboard.writeObjects(&NSArray::from_retained_slice(&[ProtocolObject::from_retained(url)]));
        assert!(Load::read(&pasteboard).is_empty());
        std::fs::remove_file(&file).unwrap();
    }
}

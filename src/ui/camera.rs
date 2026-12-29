//! Deleting photos and videos from the phone.
//!
//! The phone's photo library lets go of an item only when it is asked to
//! through the camera protocol (PTP), the one a camera import speaks. A file
//! that is simply removed from the camera folders stays in Photos as an empty
//! square. macOS speaks that protocol in ImageCaptureCore, which is loaded
//! here the first time something is deleted, not when the app starts.
//!
//! A delete of this kind is final: the item does not go to Recently Deleted.

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, AnyProtocol};
use objc2::{define_class, msg_send, sel, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSString, NSTimer};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr::NonNull;

const FRAMEWORK: &CStr = c"/System/Library/Frameworks/ImageCaptureCore.framework/ImageCaptureCore";
/// `ICDeviceTypeMaskCamera | ICDeviceLocationTypeMaskLocal`: cameras on a cable.
const CAMERAS_ON_A_CABLE: usize = 0x0000_0001 | 0x0000_0100;
/// `ICMediaPresentationOriginalAssets`: the files as they are, not converted copies.
const ORIGINALS: usize = 2;
/// How long the phone may stay silent before the delete is given up.
const PATIENCE: f64 = 60.0;
/// How many files one request asks the phone to delete.
const BATCH: usize = 40;

extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// What a delete came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    /// Files the phone was asked to delete.
    pub files: usize,
    /// Of those, the ones it kept.
    pub kept: usize,
}

pub type Outcome = Result<Summary, String>;

/// An item to delete: its camera folder, such as `102APPLE`, and its name
/// without the extension, such as `IMG_2051`. Every file of that name goes:
/// the photo, the video of a Live Photo, and an edited version.
pub type Wanted = HashSet<(String, String)>;

/// The name the unedited original of `stem` has, if `stem` is the name the
/// phone gives an edited version: `IMG_E1234` for `IMG_1234`.
fn unedited(stem: &str) -> Option<String> {
    let number = stem.strip_prefix("IMG_E")?;
    (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())).then(|| format!("IMG_{number}"))
}

/// The camera folder and the name without its extension of a file in the
/// camera folders, from its path on the phone: `/DCIM/102APPLE/IMG_2051.HEIC`
/// gives `102APPLE` and `IMG_2051`. `None` for a file kept elsewhere.
fn camera_name(path: &str) -> Option<(String, String)> {
    let (folder, name) = path.strip_prefix("/DCIM/")?.split_once('/')?;
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    (!folder.is_empty() && !stem.is_empty() && !name.contains('/')).then(|| (folder.to_string(), stem.to_string()))
}

/// What to ask the camera for, to delete the items these files belong to.
pub fn wanted<'a>(paths: impl Iterator<Item = &'a str>) -> Wanted {
    paths.filter_map(camera_name).collect()
}

/// Whether the camera's file `name` in `folder` belongs to an item to delete.
fn belongs(wanted: &Wanted, folder: &str, name: &str) -> bool {
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    let has = |stem: &str| wanted.contains(&(folder.to_string(), stem.to_string()));
    has(stem) || unedited(stem).is_some_and(|original| has(&original))
}

/// Whether two spellings name the same phone. The cable gives the
/// identifier as two numbers with a dash between them; the camera side
/// writes the same numbers with fewer zeros in front.
fn same_phone(a: &str, b: &str) -> bool {
    let parts = |text: &str| -> Vec<String> { text.split('-').map(|part| part.trim_start_matches('0').to_ascii_uppercase()).collect() };
    !a.is_empty() && parts(a) == parts(b)
}

pub struct Ivars {
    browser: RefCell<Option<Retained<AnyObject>>>,
    device: RefCell<Option<Retained<AnyObject>>>,
    phone: RefCell<String>,
    wanted: RefCell<Wanted>,
    /// The files still to delete, a request's worth at a time.
    pending: RefCell<Vec<Vec<Retained<AnyObject>>>>,
    summary: Cell<Summary>,
    /// Called once with what came of it; `None` when nothing is being deleted.
    done: RefCell<Option<Box<dyn FnOnce(Outcome)>>>,
    timer: RefCell<Option<Retained<NSTimer>>>,
    /// Set once the phone's list of files is complete and the deleting has begun.
    deleting: Cell<bool>,
    /// Only finds the files and reports them, without deleting.
    #[cfg(feature = "dev")]
    rehearsal: Cell<bool>,
}

define_class!(
    /// Finds the phone as a camera and asks it to delete files. One of
    /// these lives for as long as the app, once the first delete was asked for.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LugCamera"]
    #[ivars = Ivars]
    struct Camera;

    unsafe impl NSObjectProtocol for Camera {}

    /// What a browser of devices tells its delegate.
    impl Camera {
        #[unsafe(method(deviceBrowser:didAddDevice:moreComing:))]
        fn device_added(&self, _browser: &AnyObject, device: &AnyObject, _more_coming: bool) {
            self.take(device);
        }

        #[unsafe(method(deviceBrowser:didRemoveDevice:moreGoing:))]
        fn device_removed(&self, _browser: &AnyObject, device: &AnyObject, _more_going: bool) {
            self.lost(device);
        }
    }

    /// What a device tells its delegate.
    impl Camera {
        #[unsafe(method(didRemoveDevice:))]
        fn removed(&self, device: &AnyObject) {
            self.lost(device);
        }

        #[unsafe(method(device:didOpenSessionWithError:))]
        fn opened(&self, _device: &AnyObject, error: Option<&NSError>) {
            match error {
                Some(error) => self.finish(Err(format!("Couldn't reach the photo library of the iPhone: {}", error.localizedDescription()))),
                None => self.touch(),
            }
        }

        #[unsafe(method(device:didCloseSessionWithError:))]
        fn closed(&self, _device: &AnyObject, _error: Option<&NSError>) {
            self.finish(Err("The iPhone stopped answering.".to_string()));
        }

        #[unsafe(method(deviceDidBecomeReady:))]
        fn ready(&self, _device: &AnyObject) {
            self.touch();
        }

        #[unsafe(method(device:didEncounterError:))]
        fn failed(&self, _device: &AnyObject, _error: Option<&NSError>) {}
    }

    /// What a camera tells its delegate.
    impl Camera {
        #[unsafe(method(cameraDevice:didAddItems:))]
        fn items_added(&self, _camera: &AnyObject, _items: Option<&AnyObject>) {
            // The list is still coming in.
            self.touch();
        }

        #[unsafe(method(cameraDevice:didRemoveItems:))]
        fn items_removed(&self, _camera: &AnyObject, _items: Option<&AnyObject>) {}

        #[unsafe(method(cameraDevice:didReceiveThumbnail:forItem:error:))]
        fn thumbnail(&self, _camera: &AnyObject, _thumbnail: *const c_void, _item: Option<&AnyObject>, _error: Option<&NSError>) {}

        #[unsafe(method(cameraDevice:didReceiveMetadata:forItem:error:))]
        fn metadata(&self, _camera: &AnyObject, _metadata: Option<&AnyObject>, _item: Option<&AnyObject>, _error: Option<&NSError>) {}

        #[unsafe(method(cameraDevice:didRenameItems:))]
        fn items_renamed(&self, _camera: &AnyObject, _items: Option<&AnyObject>) {}

        #[unsafe(method(cameraDeviceDidChangeCapability:))]
        fn capability_changed(&self, _camera: &AnyObject) {}

        #[unsafe(method(cameraDevice:didReceivePTPEvent:))]
        fn event(&self, _camera: &AnyObject, _data: Option<&AnyObject>) {}

        #[unsafe(method(deviceDidBecomeReadyWithCompleteContentCatalog:))]
        fn listed(&self, device: &AnyObject) {
            self.begin(device);
        }

        #[unsafe(method(cameraDeviceDidRemoveAccessRestriction:))]
        fn unlocked(&self, _device: &AnyObject) {
            self.touch();
        }

        #[unsafe(method(cameraDeviceDidEnableAccessRestriction:))]
        fn locked(&self, _device: &AnyObject) {
            self.finish(Err("Unlock the iPhone and try again.".to_string()));
        }
    }
);

thread_local! {
    static CAMERA: RefCell<Option<Retained<Camera>>> = const { RefCell::new(None) };
}

/// The one camera object, made on first use.
fn camera(mtm: MainThreadMarker) -> Option<Retained<Camera>> {
    CAMERA.with(|cell| {
        if cell.borrow().is_none() {
            // SAFETY: the path is a constant C string; 1 is `RTLD_LAZY`.
            if unsafe { dlopen(FRAMEWORK.as_ptr(), 1) }.is_null() {
                return None;
            }
            // The framework may ask whether its delegates say they follow its
            // protocols. They do: every required method is implemented above.
            for name in [c"ICDeviceBrowserDelegate", c"ICDeviceDelegate", c"ICCameraDeviceDelegate"] {
                if let Some(protocol) = AnyProtocol::get(name) {
                    // SAFETY: the class is this module's own and the protocol is a registered one.
                    let _ = unsafe { objc2::ffi::class_addProtocol(Camera::class() as *const AnyClass as *mut AnyClass, protocol) };
                }
            }
            let this = Camera::alloc(mtm).set_ivars(Ivars {
                browser: RefCell::new(None),
                device: RefCell::new(None),
                phone: RefCell::new(String::new()),
                wanted: RefCell::new(Wanted::new()),
                pending: RefCell::new(Vec::new()),
                summary: Cell::new(Summary { files: 0, kept: 0 }),
                done: RefCell::new(None),
                timer: RefCell::new(None),
                deleting: Cell::new(false),
                #[cfg(feature = "dev")]
                rehearsal: Cell::new(false),
            });
            // SAFETY: NSObject's `init` is the designated initializer of the superclass.
            let this: Retained<Camera> = unsafe { msg_send![super(this), init] };
            *cell.borrow_mut() = Some(this);
        }
        cell.borrow().clone()
    })
}

/// A string constant the framework exports, by its name.
fn constant(name: &CStr) -> Option<&'static NSString> {
    // SAFETY: the framework is loaded and stays loaded; -2 is `RTLD_DEFAULT`.
    // The symbol, when it is there, is a pointer to a string that lives as long as the framework.
    unsafe {
        let symbol = dlsym(-2isize as *mut c_void, name.as_ptr()) as *const *const NSString;
        symbol.as_ref().and_then(|pointer| pointer.as_ref())
    }
}

fn text(object: &AnyObject, selector: objc2::runtime::Sel) -> Option<String> {
    // SAFETY: the selector is one of the framework's getters that return a string or nil.
    let value: Option<Retained<NSString>> = unsafe { msg_send![object, performSelector: selector] };
    value.map(|value| value.to_string())
}

fn responds(object: &AnyObject, selector: objc2::runtime::Sel) -> bool {
    // SAFETY: every object answers this.
    unsafe { msg_send![object, respondsToSelector: selector] }
}

impl Camera {
    fn is_busy(&self) -> bool {
        self.ivars().done.borrow().is_some()
    }

    /// Gives the phone `PATIENCE` more seconds to say something.
    fn touch(&self) {
        if !self.is_busy() {
            return;
        }
        if let Some(timer) = self.ivars().timer.borrow_mut().take() {
            timer.invalidate();
        }
        let block = RcBlock::new(|_timer: NonNull<NSTimer>| {
            with_camera(|camera| camera.finish(Err("The iPhone did not answer. Unlock it and try again.".to_string())));
        });
        // SAFETY: the block only touches this thread's own state; timers fire on the main thread.
        let timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(PATIENCE, false, &block) };
        *self.ivars().timer.borrow_mut() = Some(timer);
    }

    /// A camera appeared: if it is the phone, its list of files is asked for.
    fn take(&self, device: &AnyObject) {
        let ivars = self.ivars();
        if !self.is_busy() || ivars.device.borrow().is_some() {
            return;
        }
        let is_the_phone = text(device, sel!(serialNumberString)).is_some_and(|serial| same_phone(&serial, &ivars.phone.borrow()));
        if !is_the_phone || !responds(device, sel!(mediaFiles)) {
            return;
        }
        *ivars.device.borrow_mut() = Some(device.retain());
        // SAFETY: the device is a camera device of the framework; these are its
        // documented setters and its request to start talking.
        unsafe {
            let _: () = msg_send![device, setDelegate: self];
            if responds(device, sel!(setMediaPresentation:)) {
                let _: () = msg_send![device, setMediaPresentation: ORIGINALS];
            }
            let _: () = msg_send![device, requestOpenSession];
        }
        self.touch();
    }

    fn lost(&self, device: &AnyObject) {
        let ours = self.ivars().device.borrow().as_ref().is_some_and(|ours| std::ptr::eq(&**ours, device));
        if ours {
            self.finish(Err("The iPhone was disconnected.".to_string()));
        }
    }

    /// The phone's list of files is complete: the ones that belong to the
    /// items to delete are picked out, and the deleting starts.
    fn begin(&self, device: &AnyObject) {
        let ivars = self.ivars();
        if !self.is_busy() || ivars.deleting.replace(true) {
            return;
        }
        // SAFETY: `mediaFiles` returns an array of the camera's items, or nil.
        let files: Option<Retained<NSArray<AnyObject>>> = unsafe { msg_send![device, mediaFiles] };
        let wanted = ivars.wanted.borrow();
        let mut chosen: Vec<Retained<AnyObject>> = Vec::new();
        let mut seen: HashSet<*const AnyObject> = HashSet::new();
        for file in files.iter().flat_map(|files| files.iter()) {
            let Some(name) = text(&file, sel!(name)) else { continue };
            // SAFETY: `parentFolder` returns the item's folder, or nil at the top.
            let folder: Option<Retained<AnyObject>> = unsafe { msg_send![&*file, parentFolder] };
            let Some(folder) = folder.and_then(|folder| text(&folder, sel!(name))) else { continue };
            if !belongs(&wanted, &folder, &name) {
                continue;
            }
            // The other half of a Live Photo hangs off its photo, and the
            // photo is only gone from the library when both halves are.
            let sidecars: Option<Retained<NSArray<AnyObject>>> = if responds(&file, sel!(sidecarFiles)) {
                // SAFETY: `sidecarFiles` returns an array of the camera's items, or nil.
                unsafe { msg_send![&*file, sidecarFiles] }
            } else {
                None
            };
            for one in std::iter::once(file.clone()).chain(sidecars.iter().flat_map(|sidecars| sidecars.iter())) {
                if seen.insert(Retained::as_ptr(&one)) {
                    chosen.push(one);
                }
            }
        }
        drop(wanted);
        if chosen.is_empty() {
            self.finish(Err("The iPhone no longer lists these items. Choose File > Refresh.".to_string()));
            return;
        }
        ivars.summary.set(Summary { files: chosen.len(), kept: 0 });
        #[cfg(feature = "dev")]
        if ivars.rehearsal.get() {
            let names: Vec<String> = chosen.iter().filter_map(|file| text(file, sel!(name))).collect();
            eprintln!("camera: would delete {} files: {}", names.len(), names.join(", "));
            self.finish(Err("Rehearsal: nothing was deleted.".to_string()));
            return;
        }
        *ivars.pending.borrow_mut() = chosen.chunks(BATCH).map(<[_]>::to_vec).collect();
        self.next_batch();
    }

    fn next_batch(&self) {
        let ivars = self.ivars();
        let batch = {
            let mut pending = ivars.pending.borrow_mut();
            if pending.is_empty() {
                None
            } else {
                Some(pending.remove(0))
            }
        };
        let (Some(batch), Some(device)) = (batch, ivars.device.borrow().clone()) else {
            self.finish(Ok(ivars.summary.get()));
            return;
        };
        self.touch();
        let files = NSArray::from_retained_slice(&batch);
        let refused = RcBlock::new(|_errors: *mut AnyObject| {});
        // The answer may come on a thread of the framework's own.
        let answered = RcBlock::new(|result: *mut AnyObject, _error: *mut NSError| {
            let mut kept = 0;
            for name in [c"ICDeleteFailed", c"ICDeleteCanceled"] {
                // SAFETY: `result`, when it is there, is a dictionary from the framework's
                // result names to arrays of items.
                let items: Option<Retained<NSArray<AnyObject>>> = match (unsafe { result.as_ref() }, constant(name)) {
                    (Some(result), Some(key)) => unsafe { msg_send![result, objectForKey: key] },
                    _ => None,
                };
                kept += items.map_or(0, |items| items.count());
            }
            DispatchQueue::main().exec_async(move || {
                with_camera(|camera| {
                    let summary = camera.ivars().summary.get();
                    camera.ivars().summary.set(Summary { kept: summary.kept + kept, ..summary });
                    camera.next_batch();
                });
            });
        });
        // SAFETY: the device is a camera device, the array holds its own items, and
        // the blocks have the shapes the request documents.
        let _: Option<Retained<AnyObject>> = unsafe { msg_send![&*device, requestDeleteFiles: &*files, deleteFailed: &*refused, completion: &*answered] };
    }

    /// Ends the work, says what came of it, and lets go of the phone.
    fn finish(&self, outcome: Outcome) {
        let ivars = self.ivars();
        let Some(done) = ivars.done.borrow_mut().take() else { return };
        if let Some(timer) = ivars.timer.borrow_mut().take() {
            timer.invalidate();
        }
        ivars.pending.borrow_mut().clear();
        ivars.wanted.borrow_mut().clear();
        ivars.deleting.set(false);
        let nobody: Option<&AnyObject> = None;
        if let Some(device) = ivars.device.borrow_mut().take() {
            // SAFETY: the device's own setter and requests. With no delegate, it
            // has nobody to tell that the session closed, which is what is wanted.
            unsafe {
                let _: () = msg_send![&*device, setDelegate: nobody];
                let open: bool = msg_send![&*device, hasOpenSession];
                if open {
                    let _: () = msg_send![&*device, requestCloseSession];
                }
            }
        }
        if let Some(browser) = ivars.browser.borrow_mut().take() {
            // SAFETY: the browser's own setter and its request to stop looking.
            unsafe {
                let _: () = msg_send![&*browser, setDelegate: nobody];
                let _: () = msg_send![&*browser, stop];
            }
        }
        done(outcome);
    }
}

fn with_camera(work: impl FnOnce(&Camera)) {
    let camera = CAMERA.with(|cell| cell.borrow().clone());
    if let Some(camera) = camera {
        work(&camera);
    }
}

/// Deletes the items in `wanted` from the photo library of the phone with
/// the identifier `phone`, and calls `done` on the main thread with what
/// came of it.
pub fn delete(mtm: MainThreadMarker, phone: &str, wanted: Wanted, done: impl FnOnce(Outcome) + 'static) {
    let Some(camera) = camera(mtm) else {
        done(Err("This Mac's camera support could not be loaded.".to_string()));
        return;
    };
    if camera.is_busy() {
        done(Err("Another delete is still under way.".to_string()));
        return;
    }
    let Some(class) = AnyClass::get(c"ICDeviceBrowser") else {
        done(Err("This Mac's camera support could not be loaded.".to_string()));
        return;
    };
    let ivars = camera.ivars();
    *ivars.phone.borrow_mut() = phone.to_string();
    *ivars.wanted.borrow_mut() = wanted;
    ivars.summary.set(Summary { files: 0, kept: 0 });
    ivars.deleting.set(false);
    // With `LUG_DEV_REHEARSE`, the files are only found and written to standard error.
    #[cfg(feature = "dev")]
    ivars.rehearsal.set(std::env::var_os("LUG_DEV_REHEARSE").is_some());
    *ivars.done.borrow_mut() = Some(Box::new(done));
    // SAFETY: the class is the framework's browser of devices; these are its
    // documented setters and its request to start looking.
    unsafe {
        let browser: Retained<AnyObject> = msg_send![class, new];
        let _: () = msg_send![&*browser, setDelegate: &*camera];
        let _: () = msg_send![&*browser, setBrowsedDeviceTypeMask: CAMERAS_ON_A_CABLE];
        let _: () = msg_send![&*browser, start];
        *ivars.browser.borrow_mut() = Some(browser);
    }
    camera.touch();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[(&str, &str)]) -> Wanted {
        items.iter().map(|(folder, stem)| (folder.to_string(), stem.to_string())).collect()
    }

    #[test]
    fn every_file_of_an_item_belongs_to_it() {
        let wanted = set(&[("102APPLE", "IMG_2051")]);
        assert!(belongs(&wanted, "102APPLE", "IMG_2051.HEIC"));
        assert!(belongs(&wanted, "102APPLE", "IMG_2051.MOV"));
        assert!(belongs(&wanted, "102APPLE", "IMG_2051.AAE"));
        // The edited version, as the phone names it for a camera import.
        assert!(belongs(&wanted, "102APPLE", "IMG_E2051.JPG"));
        assert!(belongs(&wanted, "102APPLE", "IMG_2051"));
    }

    #[test]
    fn other_items_are_left_alone() {
        let wanted = set(&[("102APPLE", "IMG_2051")]);
        assert!(!belongs(&wanted, "102APPLE", "IMG_2050.MOV"));
        assert!(!belongs(&wanted, "105APPLE", "IMG_2051.HEIC"));
        assert!(!belongs(&wanted, "102APPLE", "IMG_20510.HEIC"));
        assert!(!belongs(&wanted, "102APPLE", "IMG_E2050.JPG"));
        assert!(!belongs(&wanted, "102APPLE", "IMG_X2051.JPG"));
        assert!(!belongs(&wanted, "102APPLE", "IMG_E2051E.JPG"));
        assert!(!belongs(&Wanted::new(), "102APPLE", "IMG_2051.HEIC"));
    }

    #[test]
    fn an_edited_name_gives_its_original() {
        assert_eq!(unedited("IMG_E1234").as_deref(), Some("IMG_1234"));
        assert_eq!(unedited("IMG_1234"), None);
        assert_eq!(unedited("IMG_E"), None);
        assert_eq!(unedited("E"), None);
        assert_eq!(unedited("ÉÉÉE12"), None);
        // Only the phone's own way of naming counts: nothing else is taken for an edit.
        assert_eq!(unedited("ABCDE123"), None);
        assert_eq!(unedited("IMG_E12A4"), None);
        assert_eq!(unedited("DSC_E1234"), None);
    }

    #[test]
    fn items_are_asked_for_by_camera_folder_and_name() {
        let paths = [
            "/DCIM/102APPLE/IMG_2051.HEIC",
            "/DCIM/102APPLE/IMG_2051.MOV",
            "/DCIM/105APPLE/IMG_5001.JPG",
            // An edited version is kept outside the camera folders; its item is found by the original.
            "/PhotoData/Mutations/DCIM/102APPLE/IMG_2051/Adjustments/FullSizeRender.jpg",
            "/DCIM/IMG_0001.JPG",
            "/DCIM/102APPLE/deeper/IMG_0002.JPG",
            "",
        ];
        assert_eq!(wanted(paths.into_iter()), set(&[("102APPLE", "IMG_2051"), ("105APPLE", "IMG_5001")]));
    }

    #[test]
    fn a_phone_is_known_by_its_numbers_however_they_are_written() {
        assert!(same_phone("00008140-0012ABCD3456E01E", "00008140-12ABCD3456E01E"));
        assert!(same_phone("00008140-0012abcd3456e01e", "00008140-0012ABCD3456E01E"));
        assert!(!same_phone("00008140-0012ABCD3456E01E", "00008140-0012ABCD3456E01F"));
        assert!(!same_phone("00008140-0012ABCD3456E01E", "00008141-0012ABCD3456E01E"));
        // Older phones have one long number.
        assert!(same_phone("0a1b2c3d4e5f60718293a4b5c6d7e8f901234567", "A1B2C3D4E5F60718293A4B5C6D7E8F901234567"));
        assert!(!same_phone("", ""));
        assert!(!same_phone("1-2", "12"));
    }
}

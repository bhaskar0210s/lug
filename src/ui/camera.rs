//! Deleting photos and videos from the phone.
//!
//! The phone's photo library lets go of an item only when it is asked to
//! through the camera protocol (PTP), the one a camera import speaks. A file
//! that is simply removed from the camera folders stays in Photos as an empty
//! square. macOS carries that protocol in ImageCaptureCore, which is loaded
//! here with the first delete, not when the app starts. What is said in it,
//! and which files are meant, is worked out in `deletion`.
//!
//! macOS has a list of the phone's files too, but that is as old as the
//! session: the phone does not get through to it with what changed since. So
//! the phone itself is asked.
//!
//! Only a phone that is unlocked is deleted from. The window sees to that
//! before it asks for a delete. While one is under way, the phone is asked
//! every second, and once it is locked, the delete ends there.

use super::session;
use block2::RcBlock;
use dispatch2::DispatchQueue;
use lug::deletion::{Deletion, Step, Summary, Wanted};
use lug::ptp::{self, Answer};
use lug::usbmux::Device;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, AnyProtocol};
use objc2::{define_class, msg_send, sel, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_foundation::{NSArray, NSData, NSError, NSInteger, NSObject, NSObjectProtocol, NSString, NSTimer};
use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr::NonNull;
use std::thread;
use std::time::{Duration, Instant};

const FRAMEWORK: &CStr = c"/System/Library/Frameworks/ImageCaptureCore.framework/ImageCaptureCore";
/// `ICDeviceTypeMaskCamera | ICDeviceLocationTypeMaskLocal`: cameras on a cable.
const CAMERAS_ON_A_CABLE: usize = 0x0000_0001 | 0x0000_0100;
/// `ICMediaPresentationOriginalAssets`: the files as they are, not converted copies.
const ORIGINALS: usize = 2;
/// `ICReturnDeviceIsPasscodeLocked`.
const PASSCODE_LOCKED: NSInteger = -9943;
/// How often the phone is asked whether it is still unlocked, in seconds.
const PULSE: f64 = 1.0;
/// How long the phone may take for an answer, and macOS to read its list when a session starts.
const PATIENCE: Duration = Duration::from_secs(60);
const START: Duration = Duration::from_secs(180);
/// How soon it is asked again for a list that was not complete.
const LOOK: f64 = 0.5;
/// For how long after the start of a session the phone may still be filling
/// its list: right after it was unlocked, it calls it complete before it is.
const SETTLING: Duration = Duration::from_secs(15);
/// How many sessions may break in one delete.
const TRIES: u8 = 3;
/// How often it is said how far a long delete has come.
const NEWS: Duration = Duration::from_millis(250);

const SILENT: &str = "The iPhone did not answer. Try again.";
const GONE: &str = "The iPhone was disconnected.";

extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
}

/// Why a delete ended before it was done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The phone was locked, with so many of the pictures deleted by then.
    Locked(usize),
    /// Anything else, in words.
    Other(String),
}

pub type Outcome = Result<Summary, Failure>;

/// Why a delete does not get on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trouble {
    /// The phone would not delete a picture.
    Refused,
    /// It broke off, or said something that makes no sense.
    Broken,
}

/// Whether two spellings name the same phone. The cable gives the
/// identifier as two numbers with a dash between them; the camera side
/// writes the same numbers with fewer zeros in front.
fn same_phone(a: &str, b: &str) -> bool {
    let parts = |text: &str| -> Vec<String> { text.split('-').map(|part| part.trim_start_matches('0').to_ascii_uppercase()).collect() };
    !a.is_empty() && parts(a) == parts(b)
}

pub struct Ivars {
    /// Kept from the first delete on: macOS tells a program of each camera
    /// only once, and a second browser would never hear of the phone.
    browser: RefCell<Option<Retained<AnyObject>>>,
    /// The phone, with its session. That is kept for the next delete: the
    /// framework never gives back the memory of the list of files that came
    /// with a session, about 1 KB a file.
    device: RefCell<Option<Retained<AnyObject>>>,
    phone: RefCell<Option<Device>>,
    /// Since when the phone has had its files ready in the session there is.
    ready: Cell<Option<Instant>>,
    /// The delete under way, and who hears how far it has come.
    work: RefCell<Option<Deletion>>,
    on_gone: RefCell<Option<Box<dyn Fn(usize)>>>,
    /// Called once with what came of it; `None` when nothing is being deleted.
    done: RefCell<Option<Box<dyn FnOnce(Outcome)>>>,
    /// Counts the deletes, so that an answer meant for one never ends another.
    round: Cell<u64>,
    /// Counts what the phone is asked, so that a late answer is not taken for the one to another request.
    turn: Cell<u64>,
    /// When the phone was last heard of.
    heard: Cell<Instant>,
    /// Goes off every second of a delete.
    pulse: RefCell<Option<Retained<NSTimer>>>,
    /// The phone is being asked whether it is locked.
    asking: Cell<bool>,
    /// It was, and the delete ends with the answer that is still to come.
    locked: Cell<bool>,
    trouble: Cell<Option<Trouble>>,
    /// How many sessions broke in this delete.
    broken: Cell<u8>,
    /// When it was last said how far the delete has come.
    told: Cell<Instant>,
}

define_class!(
    /// Finds the phone as a camera and carries messages to it and back. One of
    /// these lives for as long as the app, once there was a phone.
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
        fn opened(&self, device: &AnyObject, error: Option<&NSError>) {
            // It is asked for twice when macOS first calls the phone locked, and the second time is an error if there is one by then.
            let Some(error) = error.filter(|_| !has_session(device)) else { return self.touch() };
            // macOS says that at the start of every session, and takes it back a moment later if it is not true.
            if error.code() != PASSCODE_LOCKED {
                self.finish(Err(Failure::Other(format!("Couldn't reach the photo library of the iPhone: {}", error.localizedDescription()))));
            }
        }

        #[unsafe(method(device:didCloseSessionWithError:))]
        fn closed(&self, _device: &AnyObject, _error: Option<&NSError>) {
            if !self.is_busy() {
                self.let_go();
            } else if self.ivars().ready.take().is_some() {
                self.trouble(Trouble::Broken);
            }
            // Before the phone was ready, it is a late word of the session before.
        }

        #[unsafe(method(deviceDidBecomeReady:))]
        fn became_ready(&self, _device: &AnyObject) {
            self.touch();
        }

        #[unsafe(method(device:didEncounterError:))]
        fn failed(&self, _device: &AnyObject, _error: Option<&NSError>) {}
    }

    /// What a camera tells its delegate.
    impl Camera {
        #[unsafe(method(cameraDevice:didAddItems:))]
        fn items_added(&self, _camera: &AnyObject, _items: Option<&AnyObject>) {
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
        fn listed(&self, _device: &AnyObject) {
            if self.ivars().ready.get().is_none() {
                self.ivars().ready.set(Some(Instant::now()));
                self.start();
            }
        }

        #[unsafe(method(cameraDeviceDidRemoveAccessRestriction:))]
        fn unlocked(&self, device: &AnyObject) {
            // The first request to start talking may have been turned down.
            open_session(device);
        }

        #[unsafe(method(cameraDeviceDidEnableAccessRestriction:))]
        fn locked(&self, _device: &AnyObject) {
            self.check();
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
                phone: RefCell::new(None),
                ready: Cell::new(None),
                work: RefCell::new(None),
                on_gone: RefCell::new(None),
                done: RefCell::new(None),
                round: Cell::new(0),
                turn: Cell::new(0),
                heard: Cell::new(Instant::now()),
                pulse: RefCell::new(None),
                asking: Cell::new(false),
                locked: Cell::new(false),
                trouble: Cell::new(None),
                broken: Cell::new(0),
                told: Cell::new(Instant::now()),
            });
            // SAFETY: NSObject's `init` is the designated initializer of the superclass.
            let this: Retained<Camera> = unsafe { msg_send![super(this), init] };
            *cell.borrow_mut() = Some(this);
        }
        cell.borrow().clone()
    })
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

/// Whether a camera has agreed to talk.
fn has_session(device: &AnyObject) -> bool {
    // SAFETY: every device of the framework answers this.
    unsafe { msg_send![device, hasOpenSession] }
}

/// Asks a camera to talk, unless it does already.
fn open_session(device: &AnyObject) {
    if !has_session(device) {
        // SAFETY: the device is a camera device of the framework; this is its request to start talking.
        let _: () = unsafe { msg_send![device, requestOpenSession] };
    }
}

/// Calls the camera after so many seconds, once or again and again.
fn after(seconds: f64, repeats: bool, work: impl Fn(&Camera) + 'static) -> Retained<NSTimer> {
    let block = RcBlock::new(move |_timer: NonNull<NSTimer>| with_camera(&work));
    // SAFETY: the block only touches this thread's own state; timers fire on the main thread.
    unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(seconds, repeats, &block) }
}

impl Camera {
    fn is_busy(&self) -> bool {
        self.ivars().done.borrow().is_some()
    }

    /// Whether there is a session in which the phone does as it is asked.
    fn is_ready(&self) -> bool {
        self.ivars().ready.get().is_some() && self.ivars().device.borrow().as_ref().is_some_and(|device| has_session(device))
    }

    /// The phone was heard of, or is asked for something new.
    fn touch(&self) {
        self.ivars().heard.set(Instant::now());
    }

    /// Once a second during a delete.
    fn pulse(&self) {
        if self.ivars().heard.get().elapsed() > if self.is_ready() { PATIENCE } else { START } {
            self.finish(Err(Failure::Other(SILENT.to_string())));
        } else {
            self.check();
        }
    }

    /// Has the phone's list read, and goes on with what is left on it.
    fn start(&self) {
        let ivars = self.ivars();
        let Some(since) = ivars.ready.get().filter(|_| self.is_busy() && self.is_ready() && ivars.trouble.get().is_none()) else { return };
        let step = ivars.work.borrow_mut().as_mut().map(|work| work.start(since.elapsed() < SETTLING));
        self.go(step);
    }

    /// Does what has to happen next.
    fn go(&self, step: Option<Step>) {
        if self.ivars().locked.get() && !matches!(step, Some(Step::Done(_))) {
            return self.stop_for_the_lock();
        }
        match step {
            None => {}
            Some(Step::Ask(request)) => {
                #[cfg(feature = "dev")]
                if let Some(name) = self.not_named() {
                    self.finish(Err(Failure::Other(format!("A test build deletes only what LUG_DEV_ONLY names, and {name} is not in it."))));
                    return;
                }
                self.ask(&request);
            }
            Some(Step::Pause) => {
                self.touch();
                let turn = self.next_turn();
                after(LOOK, false, move |camera| {
                    if camera.ivars().turn.get() == turn {
                        camera.start();
                    }
                });
            }
            Some(Step::Refused) => self.trouble(Trouble::Refused),
            Some(Step::Broken) => self.trouble(Trouble::Broken),
            Some(Step::Done(summary)) => {
                #[cfg(feature = "dev")]
                if let Some(names) = self.ivars().work.borrow().as_ref().and_then(Deletion::rehearsed) {
                    eprintln!("camera: would delete {} files: {}; {} pictures not on the list", names.len(), names.join(", "), summary.missing);
                }
                self.finish(Ok(summary));
            }
        }
    }

    fn next_turn(&self) -> u64 {
        let turn = self.ivars().turn.get() + 1;
        self.ivars().turn.set(turn);
        turn
    }

    /// Sends the phone a request.
    fn ask(&self, request: &[u8]) {
        let Some(device) = self.ivars().device.borrow().clone() else { return self.trouble(Trouble::Broken) };
        self.touch();
        let turn = self.next_turn();
        // The answer may come on a thread of the framework's own.
        let answered = RcBlock::new(move |data: *mut NSData, response: *mut NSData, _error: *mut NSError| {
            // SAFETY: each is a data object that lives for as long as this call, or nil.
            let bytes = |data: *mut NSData| unsafe { data.as_ref() }.map(NSData::to_vec).unwrap_or_default();
            let answer = Answer { code: ptp::code(&bytes(response)), data: bytes(data) };
            DispatchQueue::main().exec_async(move || with_camera(|camera| camera.answered(turn, &answer)));
        });
        let request = NSData::with_bytes(request);
        let nothing: Option<&NSData> = None;
        // SAFETY: the device is a camera device with an open session, and the block has the shape the request documents.
        let _: () = unsafe { msg_send![&*device, requestSendPTPCommand: &*request, outData: nothing, completion: &*answered] };
    }

    fn answered(&self, turn: u64, answer: &Answer) {
        let ivars = self.ivars();
        if ivars.turn.get() != turn || !self.is_busy() {
            return;
        }
        self.touch();
        let (step, gone) = {
            let mut work = ivars.work.borrow_mut();
            let Some(work) = work.as_mut() else { return };
            let before = work.gone();
            let step = work.answered(answer);
            (step, Some(work.gone()).filter(|gone| *gone != before))
        };
        if let Some(gone) = gone {
            ivars.broken.set(0);
            if ivars.told.get().elapsed() >= NEWS {
                ivars.told.set(Instant::now());
                if let Some(on_gone) = &*ivars.on_gone.borrow() {
                    on_gone(gone);
                }
            }
        }
        self.go(Some(step));
    }

    /// The delete does not get on. The phone being locked would explain it.
    fn trouble(&self, trouble: Trouble) {
        if self.is_busy() {
            self.next_turn();
            self.ivars().trouble.set(Some(trouble));
            self.check();
        }
    }

    /// Asks the phone whether it is locked.
    fn check(&self) {
        let ivars = self.ivars();
        let Some(phone) = ivars.phone.borrow().clone().filter(|_| self.is_busy()) else { return };
        if ivars.asking.replace(true) {
            return;
        }
        let round = ivars.round.get();
        thread::spawn(move || {
            let locked = session::is_locked(&phone);
            DispatchQueue::main().exec_async(move || {
                with_camera(|camera| {
                    if camera.ivars().round.get() == round {
                        camera.ivars().asking.set(false);
                        camera.is_locked(locked);
                    }
                });
            });
        });
    }

    /// The phone has said whether it is locked; when it says nothing, it is asked again soon.
    fn is_locked(&self, locked: Option<bool>) {
        let ivars = self.ivars();
        let Some(locked) = locked.filter(|_| self.is_busy()) else { return };
        if locked {
            ivars.locked.set(true);
            // Otherwise an answer is still to come, and what it says is gone counts.
            if ivars.trouble.get().is_some() || !self.is_ready() {
                self.stop_for_the_lock();
            }
            return;
        }
        match ivars.trouble.take() {
            Some(Trouble::Refused) => {
                let step = ivars.work.borrow_mut().as_mut().map(Deletion::go_on);
                self.go(step);
            }
            Some(Trouble::Broken) => self.renew(),
            None => {}
        }
    }

    fn stop_for_the_lock(&self) {
        let gone = self.ivars().work.borrow().as_ref().map_or(0, Deletion::gone);
        self.finish(Err(Failure::Locked(gone)));
    }

    /// Goes on in a new session, unless that has not helped before.
    fn renew(&self) {
        let ivars = self.ivars();
        let broken = ivars.broken.get() + 1;
        ivars.broken.set(broken);
        if broken > TRIES {
            self.finish(Err(Failure::Other(SILENT.to_string())));
            return;
        }
        self.let_go();
        self.find();
    }

    /// A test build deletes nothing on a phone but the files that
    /// `LUG_DEV_ONLY=<name>=<bytes>,…` names. Gives the one that is about to go when it is not in it.
    #[cfg(feature = "dev")]
    fn not_named(&self) -> Option<String> {
        let work = self.ivars().work.borrow();
        let file = work.as_ref()?.target()?;
        let this = format!("{}={}", file.original.as_ref().unwrap_or(&file.name), file.size);
        let only = std::env::var("LUG_DEV_ONLY").unwrap_or_default();
        (!only.split(',').any(|named| named == this)).then_some(this)
    }

    /// Whether a camera is the phone to delete from.
    fn is_the_phone(&self, device: &AnyObject) -> bool {
        let serial = text(device, sel!(serialNumberString));
        serial.is_some_and(|serial| self.ivars().phone.borrow().as_ref().is_some_and(|phone| same_phone(&serial, &phone.udid)))
    }

    /// Takes the phone if it is one of the cameras that macOS told of before.
    fn take_known(&self) {
        let Some(browser) = self.ivars().browser.borrow().clone() else { return };
        // SAFETY: `devices` returns an array of the browser's devices, or nil.
        let devices: Option<Retained<NSArray<AnyObject>>> = unsafe { msg_send![&*browser, devices] };
        for device in devices.iter().flat_map(|devices| devices.iter()) {
            self.take(&device);
        }
    }

    /// A camera is there: if it is the phone to delete from, a session with it is opened.
    fn take(&self, device: &AnyObject) {
        let ivars = self.ivars();
        if !self.is_busy() || ivars.device.borrow().is_some() || !self.is_the_phone(device) || !responds(device, sel!(requestSendPTPCommand:outData:completion:)) {
            return;
        }
        if has_session(device) {
            // The session before is still closing.
            after(LOOK, false, Camera::take_known);
            return;
        }
        *ivars.device.borrow_mut() = Some(device.retain());
        ivars.ready.set(None);
        // SAFETY: the device is a camera device of the framework; these are its documented setters.
        unsafe {
            let _: () = msg_send![device, setDelegate: self];
            if responds(device, sel!(setMediaPresentation:)) {
                let _: () = msg_send![device, setMediaPresentation: ORIGINALS];
            }
        }
        open_session(device);
        self.touch();
    }

    fn lost(&self, device: &AnyObject) {
        let ours = self.ivars().device.borrow().as_ref().is_some_and(|ours| std::ptr::eq(&**ours, device));
        if ours && self.is_busy() {
            self.finish(Err(Failure::Other(GONE.to_string())));
        } else if ours {
            self.let_go();
        }
    }

    /// Ends the work and says what came of it.
    fn finish(&self, outcome: Outcome) {
        // After an error, the session is not to be trusted any more.
        let is_good = !matches!(outcome, Err(Failure::Other(_)));
        self.end(outcome);
        if !is_good && !self.is_busy() {
            self.let_go();
        }
    }

    fn end(&self, outcome: Outcome) {
        let ivars = self.ivars();
        let Some(done) = ivars.done.borrow_mut().take() else { return };
        self.next_turn();
        if let Some(pulse) = ivars.pulse.borrow_mut().take() {
            pulse.invalidate();
        }
        *ivars.work.borrow_mut() = None;
        *ivars.on_gone.borrow_mut() = None;
        done(outcome);
    }

    /// Looks for the phone among the cameras.
    fn find(&self) {
        let ivars = self.ivars();
        if ivars.browser.borrow().is_some() {
            self.take_known();
            return;
        }
        let Some(class) = AnyClass::get(c"ICDeviceBrowser") else { return };
        // SAFETY: the class is the framework's browser of devices; these are its
        // documented setters and its request to start looking.
        unsafe {
            let browser: Retained<AnyObject> = msg_send![class, new];
            let _: () = msg_send![&*browser, setDelegate: self];
            let _: () = msg_send![&*browser, setBrowsedDeviceTypeMask: CAMERAS_ON_A_CABLE];
            *ivars.browser.borrow_mut() = Some(browser.clone());
            let _: () = msg_send![&*browser, start];
        }
    }

    /// Lets go of the phone.
    fn let_go(&self) {
        self.next_turn();
        self.ivars().ready.set(None);
        let Some(device) = self.ivars().device.borrow_mut().take() else { return };
        let nobody: Option<&AnyObject> = None;
        // SAFETY: the device's own setter and request. With no delegate, it has
        // nobody to tell that the session closed, which is what is wanted.
        unsafe {
            let _: () = msg_send![&*device, setDelegate: nobody];
            if has_session(&device) {
                let _: () = msg_send![&*device, requestCloseSession];
            }
        }
    }
}

fn with_camera(work: impl FnOnce(&Camera)) {
    let camera = CAMERA.with(|cell| cell.borrow().clone());
    if let Some(camera) = camera {
        work(&camera);
    }
}

/// The phone is not the one in use any more. A delete under way ends.
pub fn leave() {
    with_camera(|camera| {
        camera.end(Err(Failure::Other(GONE.to_string())));
        camera.let_go();
    });
}

/// Deletes the pictures in `wanted` from the photo library of `phone`, which
/// has to be unlocked, and calls `done` on the main thread with what came of
/// it. `on_gone` hears now and then how many of them are deleted.
pub fn delete(mtm: MainThreadMarker, phone: Device, wanted: Wanted, on_gone: impl Fn(usize) + 'static, done: impl FnOnce(Outcome) + 'static) {
    let Some(camera) = camera(mtm) else {
        done(Err(Failure::Other("This Mac's camera support could not be loaded.".to_string())));
        return;
    };
    if camera.is_busy() {
        done(Err(Failure::Other("Another delete is still under way.".to_string())));
        return;
    }
    let ivars = camera.ivars();
    *ivars.phone.borrow_mut() = Some(phone);
    ivars.round.set(ivars.round.get() + 1);
    ivars.asking.set(false);
    ivars.locked.set(false);
    ivars.trouble.set(None);
    ivars.broken.set(0);
    ivars.told.set(Instant::now());
    #[allow(unused_mut)]
    let mut work = Deletion::new(wanted);
    // With `LUG_DEV_REHEARSE`, the files are only found and written to standard error.
    #[cfg(feature = "dev")]
    if std::env::var_os("LUG_DEV_REHEARSE").is_some() {
        work.rehearse();
    }
    *ivars.work.borrow_mut() = Some(work);
    *ivars.on_gone.borrow_mut() = Some(Box::new(on_gone));
    *ivars.done.borrow_mut() = Some(Box::new(done));
    *ivars.pulse.borrow_mut() = Some(after(PULSE, true, Camera::pulse));
    camera.touch();
    let held = ivars.device.borrow().clone().filter(|device| camera.is_the_phone(device));
    match held {
        Some(_) if camera.is_ready() => camera.start(),
        // The phone was locked before the session was open.
        Some(device) => {
            ivars.ready.set(None);
            open_session(&device);
        }
        None => {
            camera.let_go();
            camera.find();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

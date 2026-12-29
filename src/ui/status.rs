//! The strip at the bottom of the window: what is shown, and while files are
//! being copied, how far the copy has come and a button to stop it. A
//! question with no way back, such as a delete, is asked here too, with its
//! two answers as buttons: no window comes up over the one being used.

use super::{bytes, count, ns, with_shell};
use block2::RcBlock;
use lug::transfer::Progress;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibilityAnnouncementKey, NSAccessibilityAnnouncementRequestedNotification, NSAccessibilityPostNotificationWithUserInfo,
    NSAccessibilityPriorityKey, NSAccessibilityPriorityLevel, NSAutoresizingMaskOptions, NSBox, NSBoxType, NSButton, NSColor,
    NSColorSpace, NSControlSize, NSEvent, NSEventMask, NSEventModifierFlags, NSFont, NSFontWeightRegular, NSImage, NSLineBreakMode,
    NSProgressIndicator, NSProgressIndicatorStyle, NSTextField, NSView,
};
use objc2_foundation::{NSDictionary, NSNumber, NSPoint, NSRect, NSSize, NSString, NSTimer};
use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const HEIGHT: f64 = 28.0;
/// The room the two answers to a question take at the end of the strip.
const ANSWERS: f64 = 156.0;
/// A copy that moves no bytes for this long is given up as lost.
const STALL: Duration = Duration::from_secs(45);

pub struct Status {
    pub view: Retained<NSView>,
    label: Retained<NSTextField>,
    bar: Retained<NSProgressIndicator>,
    stop: Retained<NSButton>,
    /// The two answers to a question: go ahead, and don't.
    yes: Retained<NSButton>,
    no: Retained<NSButton>,
    /// What is being asked, and what to do on a yes.
    question: RefCell<Option<(String, Box<dyn FnOnce()>)>>,
    /// The watch on the keyboard that lets Return and Escape answer a question.
    /// It is set up with the first question and stays.
    keys: RefCell<Option<Retained<AnyObject>>>,
    /// The key that answered a question, while it is still held down.
    held: Cell<Option<u16>>,
    progress: RefCell<Arc<Progress>>,
    timer: RefCell<Option<Retained<NSTimer>>>,
    /// What the strip says when nothing is being copied.
    idle: RefCell<String>,
    /// The outcome of the last copy or delete; shown until something else happens.
    note: RefCell<Option<String>>,
    /// What is being done that is not a copy, such as a delete; shown until it is over.
    work: RefCell<Option<String>>,
    moved: Cell<(u64, Instant)>,
}

fn file_count(n: u64) -> String {
    if n == 1 {
        "1 file".to_string()
    } else {
        format!("{} files", count(n as usize))
    }
}

impl Status {
    pub fn new(mtm: MainThreadMarker, width: f64, target: &AnyObject) -> Status {
        let view = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, HEIGHT)));
        view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMaxYMargin);

        let line = NSBox::initWithFrame(NSBox::alloc(mtm), NSRect::new(NSPoint::new(0.0, HEIGHT - 1.0), NSSize::new(width, 1.0)));
        line.setBoxType(NSBoxType::Separator);
        line.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin);
        view.addSubview(&line);

        let label = NSTextField::labelWithString(&ns(""), mtm);
        label.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(NSFont::smallSystemFontSize(), unsafe { NSFontWeightRegular })));
        label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        label.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
        label.setFrame(NSRect::new(NSPoint::new(12.0, 6.0), NSSize::new(width - 24.0, 15.0)));
        label.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
        view.addSubview(&label);

        let bar = NSProgressIndicator::initWithFrame(
            NSProgressIndicator::alloc(mtm),
            NSRect::new(NSPoint::new(width - 196.0, 8.0), NSSize::new(150.0, 12.0)),
        );
        bar.setStyle(NSProgressIndicatorStyle::Bar);
        bar.setControlSize(NSControlSize::Small);
        bar.setIndeterminate(false);
        bar.setMinValue(0.0);
        bar.setMaxValue(1.0);
        bar.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
        bar.setHidden(true);
        view.addSubview(&bar);

        let stop = NSButton::initWithFrame(NSButton::alloc(mtm), NSRect::new(NSPoint::new(width - 38.0, 4.0), NSSize::new(20.0, 20.0)));
        stop.setBordered(false);
        stop.setImage(NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("xmark.circle.fill"), Some(&ns("Stop copying"))).as_deref());
        stop.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
        stop.setToolTip(Some(&ns("Stop copying")));
        // SAFETY: the target is the app delegate, which lives as long as the app and implements the action.
        unsafe {
            stop.setTarget(Some(target));
            stop.setAction(Some(sel!(stopCopying:)));
        }
        stop.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
        stop.setHidden(true);
        view.addSubview(&stop);

        let answer = |title: &str, action, x: f64, wide: f64| {
            // SAFETY: the target is the app delegate, which lives as long as the app and implements the action.
            let button = unsafe { NSButton::buttonWithTitle_target_action(&ns(title), Some(target), Some(action), mtm) };
            button.setControlSize(NSControlSize::Small);
            button.setFont(Some(&NSFont::systemFontOfSize(NSFont::smallSystemFontSize())));
            button.setFrame(NSRect::new(NSPoint::new(width - x, 3.0), NSSize::new(wide, 22.0)));
            button.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
            button.setHidden(true);
            view.addSubview(&button);
            button
        };
        let no = answer("Cancel", sel!(answerNo:), ANSWERS - 4.0, 70.0);
        let yes = answer("Delete", sel!(answerYes:), ANSWERS - 78.0, 70.0);
        yes.setHasDestructiveAction(true);

        Status {
            view,
            label,
            bar,
            stop,
            yes,
            no,
            question: RefCell::new(None),
            keys: RefCell::new(None),
            held: Cell::new(None),
            progress: RefCell::new(Arc::new(Progress::default())),
            timer: RefCell::new(None),
            idle: RefCell::new(String::new()),
            note: RefCell::new(None),
            work: RefCell::new(None),
            moved: Cell::new((0, Instant::now())),
        }
    }

    /// The count for the copies in flight. Work that starts takes this and adds to it.
    pub fn progress(&self) -> Arc<Progress> {
        self.progress.borrow().clone()
    }

    /// Sets what the strip says when nothing is being copied.
    pub fn set_idle(&self, text: &str) {
        *self.idle.borrow_mut() = text.to_string();
        if self.timer.borrow().is_none() {
            self.show_idle();
        }
    }

    /// The person has moved on: the outcome of the last copy is forgotten,
    /// so the idle text shows again, and a question that was not answered
    /// is taken as a no.
    pub fn clear_note(&self) {
        let asked = self.question.borrow_mut().take().is_some();
        let noted = self.note.borrow_mut().take().is_some();
        if (asked || noted) && self.timer.borrow().is_none() {
            self.show_idle();
        }
    }

    /// Asks a question in the strip, with Cancel and Delete to answer it.
    /// `on_yes` runs when the answer is Delete. Return answers Delete and
    /// Escape Cancel; doing anything else in the window is a Cancel too.
    pub fn ask(&self, text: &str, on_yes: Box<dyn FnOnce()>) {
        if self.timer.borrow().is_some() {
            return;
        }
        *self.question.borrow_mut() = Some((text.to_string(), on_yes));
        self.watch_keys();
        self.show_idle();
        // The strip is out of the way; VoiceOver says what has come up in it.
        let keys: [&NSString; 2] = unsafe { [NSAccessibilityAnnouncementKey, NSAccessibilityPriorityKey] };
        let priority = NSNumber::new_isize(NSAccessibilityPriorityLevel::High.0);
        let values: [&AnyObject; 2] = [&ns(text), &priority];
        let info = NSDictionary::from_slices(&keys, &values);
        // An announcement is made by a window; the strip stands in only if it is in none.
        let window = self.view.window();
        let element: &AnyObject = match &window {
            Some(window) => AsRef::<AnyObject>::as_ref(&**window),
            None => AsRef::<AnyObject>::as_ref(&*self.view),
        };
        // SAFETY: the element is a window or a view, the notification and the keys are constants
        // exported by AppKit, and the values are a string and a number, as those keys call for.
        unsafe { NSAccessibilityPostNotificationWithUserInfo(element, NSAccessibilityAnnouncementRequestedNotification, Some(&info)) };
    }

    pub fn is_asking(&self) -> bool {
        self.question.borrow().is_some()
    }

    /// Lets Return and Escape answer a question wherever the keyboard is in
    /// the window. Without this a list takes Return as "rename" before the
    /// buttons ever see it.
    fn watch_keys(&self) {
        if self.keys.borrow().is_some() {
            return;
        }
        let block = RcBlock::new(|event: NonNull<NSEvent>| -> *mut NSEvent {
            // SAFETY: a monitor is handed a live event, on the main thread.
            let key = unsafe { event.as_ref() };
            let taken = with_shell(|shell| shell.status.key(key)).unwrap_or(false);
            if taken {
                std::ptr::null_mut()
            } else {
                event.as_ptr()
            }
        });
        // SAFETY: the block gives back the event it was handed or null, which is what a monitor may return.
        *self.keys.borrow_mut() = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &block) };
    }

    /// A key went down somewhere in the app. True when it answered the
    /// question, or is the same key still held down after answering it.
    fn key(&self, key: &NSEvent) -> bool {
        let code = key.keyCode();
        if key.isARepeat() && self.held.get() == Some(code) {
            return true;
        }
        self.held.set(None);
        let modifiers = NSEventModifierFlags::Command | NSEventModifierFlags::Option | NSEventModifierFlags::Control | NSEventModifierFlags::Shift;
        let answer = match code {
            _ if !self.is_asking() || key.isARepeat() || key.modifierFlags().intersects(modifiers) => return false,
            36 | 76 => true,
            53 => false,
            _ => return false,
        };
        // A sheet or another window has its own use for these keys.
        let Some(mtm) = MainThreadMarker::new() else { return false };
        let here = match (key.window(mtm), self.view.window()) {
            (Some(theirs), Some(ours)) => Retained::as_ptr(&theirs) == Retained::as_ptr(&ours),
            _ => false,
        };
        if !here {
            return false;
        }
        self.held.set(Some(code));
        self.answer(answer);
        true
    }

    /// One of the two answers to the question was pressed.
    pub fn answer(&self, yes: bool) {
        let asked = self.question.borrow_mut().take();
        let Some((_, on_yes)) = asked else { return };
        self.show_idle();
        if yes {
            on_yes();
        }
    }

    /// Says what came of something, until something else happens.
    pub fn say(&self, text: &str) {
        *self.note.borrow_mut() = Some(text.to_string());
        if self.timer.borrow().is_none() {
            self.show_idle();
        }
    }

    /// Says what is being done, until it is over: `None` when it is.
    pub fn set_work(&self, text: Option<&str>) {
        *self.work.borrow_mut() = text.map(str::to_string);
        if self.timer.borrow().is_none() {
            self.show_idle();
        }
    }

    fn show_idle(&self) {
        let question = self.question.borrow().as_ref().map(|(text, _)| text.clone());
        let asking = question.is_some();
        let text = question
            .or_else(|| self.work.borrow().clone())
            .or_else(|| self.note.borrow().clone())
            .unwrap_or_else(|| self.idle.borrow().clone());
        self.label.setStringValue(&ns(&text));
        // A question is cut at its end if the window is narrow, and is in the tip in full.
        self.label.setToolTip(asking.then(|| ns(&text)).as_deref());
        self.label.setLineBreakMode(if asking { NSLineBreakMode::ByTruncatingTail } else { NSLineBreakMode::ByTruncatingMiddle });
        let colour = if asking { NSColor::labelColor() } else { NSColor::secondaryLabelColor() };
        self.label.setTextColor(Some(&colour));
        // The strip is tinted while it asks, so that the question is not overlooked down here.
        if asking || self.view.layer().is_some() {
            self.view.setWantsLayer(true);
            if let Some(layer) = self.view.layer() {
                let red = NSColor::systemRedColor();
                let red = red.colorUsingColorSpace(&NSColorSpace::sRGBColorSpace()).unwrap_or(red);
                layer.setBackgroundColor(asking.then(|| red.colorWithAlphaComponent(0.16).CGColor()).as_deref());
            }
        }
        let width = self.view.bounds().size.width;
        let mut frame = self.label.frame();
        frame.size.width = width - 24.0 - if asking { ANSWERS } else { 0.0 };
        self.label.setFrame(frame);
        self.bar.setHidden(true);
        self.stop.setHidden(true);
        // Return and Escape answer the question while it is up, and only then.
        for (button, key) in [(&self.yes, "\r"), (&self.no, "\u{1b}")] {
            button.setHidden(!asking);
            button.setEnabled(asking);
            button.setKeyEquivalent(&ns(if asking { key } else { "" }));
        }
    }

    /// Called when work was added to the count: starts showing it.
    pub fn begin(&self) {
        if self.timer.borrow().is_some() {
            return;
        }
        *self.note.borrow_mut() = None;
        // A copy has begun: a question that was not answered is taken as a no.
        self.question.borrow_mut().take();
        self.show_idle();
        self.moved.set((0, Instant::now()));
        let block = RcBlock::new(|_timer: NonNull<NSTimer>| {
            with_shell(|shell| shell.status.tick());
        });
        // SAFETY: the block only touches the window's state, on the main thread, where timers fire.
        let timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.1, true, &block) };
        *self.timer.borrow_mut() = Some(timer);
        self.tick();
    }

    /// Ends the showing of a copy, with what came of it.
    fn end(&self, note: Option<String>) {
        if let Some(timer) = self.timer.borrow_mut().take() {
            timer.invalidate();
        }
        *self.progress.borrow_mut() = Arc::new(Progress::default());
        *self.note.borrow_mut() = note;
        self.show_idle();
    }

    fn tick(&self) {
        let progress = self.progress();
        let files_done = progress.files_done.load(Ordering::Relaxed);
        let files_total = progress.files_total.load(Ordering::Relaxed);
        let bytes_done = progress.bytes_done.load(Ordering::Relaxed);
        let bytes_total = progress.bytes_total.load(Ordering::Relaxed);
        if files_done >= files_total {
            let note = (files_total > 0).then(|| format!("Copied {}, {}", file_count(files_done), bytes(bytes_done)));
            self.end(note);
            return;
        }
        let (last, since) = self.moved.get();
        if bytes_done != last {
            self.moved.set((bytes_done, Instant::now()));
        } else if since.elapsed() > STALL {
            progress.cancel();
            self.end(Some("The copy did not finish.".to_string()));
            return;
        }
        let text = format!(
            "Copying {} of {}: {} of {}",
            count((files_done + 1).min(files_total) as usize),
            file_count(files_total),
            bytes(bytes_done),
            bytes(bytes_total.max(bytes_done))
        );
        self.label.setStringValue(&ns(&text));
        self.bar.setDoubleValue(if bytes_total > 0 { bytes_done as f64 / bytes_total as f64 } else { 0.0 });
        self.bar.setHidden(false);
        self.stop.setHidden(false);
    }

    /// Stops the copies in flight, if any, and says why.
    pub fn stop(&self, note: &str) {
        if self.timer.borrow().is_some() {
            self.progress().cancel();
            self.end(Some(note.to_string()));
        }
    }

    pub fn is_copying(&self) -> bool {
        self.timer.borrow().is_some()
    }

    /// A copy counted by `progress` failed: stops the rest of that batch and says why.
    pub fn fail(&self, progress: &Arc<Progress>, message: &str) {
        if Arc::ptr_eq(&self.progress.borrow(), progress) && !progress.is_cancelled() {
            progress.cancel();
            self.end(Some(message.to_string()));
        }
    }
}

//! The strip at the bottom of the window: what is shown, and while files are
//! being copied, how far the copy has come and a button to stop it. A
//! question with no way back, such as a delete, is asked here too, with its
//! two answers as buttons: no window comes up over the one being used.
//!
//! When a copy is over the strip says what came of it, and never passes over
//! a file that could not be copied.

use super::{bytes, count, named, ns, session, with_shell};
use block2::RcBlock;
use lug::transfer::{self, Progress};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibilityAnnouncementKey, NSAccessibilityAnnouncementRequestedNotification, NSAccessibilityPostNotificationWithUserInfo,
    NSAccessibilityPriorityKey, NSAccessibilityPriorityLevel, NSAutoresizingMaskOptions, NSBox, NSBoxType, NSButton, NSColor,
    NSColorSpace, NSControlSize, NSEvent, NSEventMask, NSEventModifierFlags, NSFont, NSFontWeightRegular, NSImage, NSLineBreakMode,
    NSProgressIndicator, NSProgressIndicatorStyle, NSTextField, NSView,
};
use objc2_foundation::{
    NSActivityOptions, NSDictionary, NSNumber, NSObjectProtocol, NSPoint, NSProcessInfo, NSRect, NSSize, NSString, NSTimer,
};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const HEIGHT: f64 = 28.0;
/// The room the two answers to a question take at the end of the strip.
const ANSWERS: f64 = 156.0;
/// The room the bar and the button to stop take there while files are copied.
const COPYING: f64 = 190.0;
/// A drop that was accepted but for which nobody has asked for a file after
/// this long is given up: whatever it was dropped on has changed its mind.
const UNCLAIMED: Duration = Duration::from_secs(60);
/// A copy that waits for the phone for less than this is not worth a word.
const BLINK: Duration = Duration::from_millis(1500);

/// How much had been copied at which moment, over the last few seconds.
#[derive(Default)]
struct Pace(VecDeque<(Instant, u64)>);

impl Pace {
    /// How far back it looks for the time that is left, and how much it wants to have seen first.
    const SPAN: Duration = Duration::from_secs(12);
    const LEAST: Duration = Duration::from_secs(4);
    /// The same for the speed at this moment.
    const SPAN_NOW: Duration = Duration::from_secs(3);
    const LEAST_NOW: Duration = Duration::from_millis(400);

    fn note(&mut self, now: Instant, bytes_done: u64) {
        // Bytes that are taken back, when a part is copied again, start it anew;
        // and nothing begins before the first byte.
        if self.0.back().is_some_and(|(_, bytes)| *bytes > bytes_done || *bytes == 0) {
            self.0.clear();
        }
        self.0.push_back((now, bytes_done));
        while self.0.front().is_some_and(|(at, _)| now.duration_since(*at) > Pace::SPAN) {
            self.0.pop_front();
        }
    }

    /// The seconds that `bytes_left` will take, once there is something to go by.
    fn seconds_for(&self, bytes_left: u64) -> Option<f64> {
        let (first, last) = (self.0.front()?, self.0.back()?);
        let took = last.0.duration_since(first.0);
        let moved = last.1.saturating_sub(first.1);
        (took >= Pace::LEAST && moved > 0).then(|| bytes_left as f64 * took.as_secs_f64() / moved as f64)
    }

    /// How many bytes a second it is at the moment, once there is something to go by.
    fn speed(&self) -> Option<f64> {
        let last = self.0.back()?;
        let first = self.0.iter().find(|(at, _)| last.0.duration_since(*at) <= Pace::SPAN_NOW)?;
        let took = last.0.duration_since(first.0);
        let moved = last.1.saturating_sub(first.1);
        (took >= Pace::LEAST_NOW && moved > 0).then(|| moved as f64 / took.as_secs_f64())
    }
}

/// `612 MB/s`, `38 MB/s`, `4.2 MB/s`: no more digits than can be read in passing.
fn speed(bytes_a_second: f64) -> String {
    match bytes_a_second {
        s if s < 999_500.0 => format!("{:.0} KB/s", s / 1e3),
        s if s < 9_950_000.0 => format!("{:.1} MB/s", s / 1e6),
        s if s < 999_500_000.0 => format!("{:.0} MB/s", s / 1e6),
        s => format!("{:.2} GB/s", s / 1e9),
    }
}

/// How fast a batch was from start to end, checks included: `, at 571 MB/s`.
/// Nothing for so little that opening the files took most of the time.
fn average(bytes_done: u64, took: Duration) -> String {
    const LEAST: u64 = 10_000_000;
    if bytes_done < LEAST || took.is_zero() {
        return String::new();
    }
    format!(", at {}", speed(bytes_done as f64 / took.as_secs_f64()))
}

/// `about 3 minutes left`: rounded, so that it does not change with every look.
fn time_left(seconds: f64) -> String {
    let minutes = (seconds / 60.0).round() as u64;
    match seconds {
        s if s < 10.0 => "a few seconds left".to_string(),
        s if s < 50.0 => format!("about {} seconds left", (s / 5.0).round() as u64 * 5),
        s if s < 90.0 => "about 1 minute left".to_string(),
        s if s < 3570.0 => format!("about {minutes} minutes left"),
        _ => {
            // To the nearest five minutes.
            let minutes = (minutes + 2) / 5 * 5;
            let hours = if minutes / 60 == 1 { "1 hour".to_string() } else { format!("{} hours", count((minutes / 60) as usize)) };
            match minutes % 60 {
                0 => format!("about {hours} left"),
                rest => format!("about {hours} {rest} minutes left"),
            }
        }
    }
}

/// What is said when a batch is over, and in full for the tip when there is
/// more to say than fits. `took` is how long it was being copied. `None` when
/// there was nothing to copy.
fn outcome(progress: &Progress, took: Duration) -> Option<(String, Option<String>)> {
    let (done, total) = (progress.files_done.load(Ordering::Relaxed), progress.files_total.load(Ordering::Relaxed));
    let bytes_done = progress.bytes_done.load(Ordering::Relaxed);
    let copied = format!("{}{}", bytes(bytes_done), average(bytes_done, took));
    let problems = progress.problems();
    if total == 0 && problems.is_empty() {
        return None;
    }
    let mut said = if let Some(first) = problems.first() {
        let more = if problems.len() > 1 { format!(". And {} more", count(problems.len() - 1)) } else { String::new() };
        format!("Copied {} of {}. Not copied: {first}{more}", count(done as usize), file_count(total))
    } else if progress.is_checked() {
        format!("Copied and checked {}, {copied}", file_count(done))
    } else {
        format!("Copied {}, {copied}", file_count(done))
    };
    match progress.left_out.load(Ordering::Relaxed) {
        0 => {}
        1 => said.push_str(". 1 link was left out"),
        n => said.push_str(&format!(". {} links were left out", count(n as usize))),
    }
    let in_full = (!problems.is_empty()).then(|| format!("Not copied:\n{}", problems.join("\n")));
    Some((said, in_full))
}

/// What is said when a batch ends before its time: `why`, and what was copied until then.
fn cut_short(why: &str, progress: &Progress) -> String {
    let (done, total) = (progress.files_done.load(Ordering::Relaxed), progress.files_total.load(Ordering::Relaxed));
    let why = why.trim_end_matches('.');
    if total <= 1 {
        return format!("{why}.");
    }
    match done {
        0 => format!("{why}. None of the {} was copied.", file_count(total)),
        1 => format!("{why}. 1 of {} was copied.", file_count(total)),
        n => format!("{why}. {} of {} were copied.", count(n as usize), file_count(total)),
    }
}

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
    /// The outcome of the last copy or delete, and in full if that is more; shown until something else happens.
    note: RefCell<Option<(String, Option<String>)>>,
    /// What is being done that is not a copy, such as a delete; shown until it is over.
    work: RefCell<Option<String>>,
    /// What a drag over the window would do; shown while it is there.
    hint: RefCell<Option<String>>,
    pace: RefCell<Pace>,
    /// The speed as it is shown, and since when.
    speed: RefCell<Option<(Instant, String)>>,
    /// When something last moved, and how much had been copied by then.
    moved: Cell<(u64, Instant)>,
    /// Since when nothing moves because the phone is waited for, and for how long that was so before.
    waiting: Cell<Option<Instant>>,
    waited: Cell<Duration>,
    /// Keeps the Mac from going to sleep by itself while files are copied.
    awake: RefCell<Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>>,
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
            hint: RefCell::new(None),
            pace: RefCell::new(Pace::default()),
            speed: RefCell::new(None),
            moved: Cell::new((0, Instant::now())),
            waiting: Cell::new(None),
            waited: Cell::new(Duration::ZERO),
            awake: RefCell::new(None),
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

    /// Asks a question in the strip, with Cancel and `yes` to answer it.
    /// `on_yes` runs when that is the answer. Return answers with it and
    /// Escape with Cancel; doing anything else in the window is a Cancel too.
    pub fn ask(&self, text: &str, yes: &str, on_yes: Box<dyn FnOnce()>) {
        self.yes.setTitle(&ns(yes));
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
        let Some((_, on_yes)) = self.question.borrow_mut().take() else { return };
        self.show_idle();
        if yes {
            on_yes();
        }
    }

    /// Says what came of something, until something else happens.
    pub fn say(&self, text: &str) {
        *self.note.borrow_mut() = Some((text.to_string(), None));
        if self.timer.borrow().is_none() {
            self.show_idle();
        }
    }

    /// Says what a drag over the window would do: `None` when it is gone.
    pub fn set_hint(&self, text: Option<&str>) {
        if self.hint.borrow().as_deref() == text {
            return;
        }
        *self.hint.borrow_mut() = text.map(str::to_string);
        self.show_idle();
        if text.is_none() && self.timer.borrow().is_some() {
            self.tick();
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
        let question = self.question.borrow().as_ref().map(|(text, _)| (text.clone(), None));
        let asking = question.is_some();
        let plain = |text: Option<String>| text.map(|text| (text, None));
        let said = question
            .or_else(|| plain(self.hint.borrow().clone()))
            .or_else(|| plain(self.work.borrow().clone()))
            .or_else(|| self.note.borrow().clone());
        let (text, in_full) = said.unwrap_or_else(|| (self.idle.borrow().clone(), None));
        self.label.setStringValue(&ns(&named(&text)));
        // A long line is cut at its end if the window is narrow, and is in the tip in full.
        self.label.setToolTip((!text.is_empty()).then(|| ns(&named(in_full.as_ref().unwrap_or(&text)))).as_deref());
        self.label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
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
        *self.pace.borrow_mut() = Pace::default();
        *self.speed.borrow_mut() = None;
        self.moved.set((0, Instant::now()));
        self.waiting.set(None);
        self.waited.set(Duration::ZERO);
        let info = NSProcessInfo::processInfo();
        *self.awake.borrow_mut() = Some(info.beginActivityWithOptions_reason(NSActivityOptions::UserInitiated, &ns("Copying files")));
        let block = RcBlock::new(|_timer: NonNull<NSTimer>| {
            with_shell(|shell| shell.status.tick());
        });
        // SAFETY: the block only touches the window's state, on the main thread, where timers fire.
        let timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.1, true, &block) };
        *self.timer.borrow_mut() = Some(timer);
        self.tick();
    }

    /// Ends the showing of a copy, with what came of it.
    fn end(&self, note: Option<(String, Option<String>)>) {
        if let Some(timer) = self.timer.borrow_mut().take() {
            timer.invalidate();
        }
        if let Some(awake) = self.awake.borrow_mut().take() {
            // SAFETY: this is what beginning the activity gave back.
            unsafe { NSProcessInfo::processInfo().endActivity(&awake) };
        }
        *self.progress.borrow_mut() = Arc::new(Progress::default());
        *self.note.borrow_mut() = note;
        // A question about the copy has nothing left to be about.
        self.question.borrow_mut().take();
        self.show_idle();
        session::close_most();
    }

    fn tick(&self) {
        let progress = self.progress();
        let done = progress.files_done.load(Ordering::Relaxed);
        let total = progress.files_total.load(Ordering::Relaxed);
        let settled = done + progress.files_failed.load(Ordering::Relaxed);
        let bytes_done = progress.bytes_done.load(Ordering::Relaxed);
        let bytes_total = progress.bytes_total.load(Ordering::Relaxed).max(bytes_done);
        if settled >= total {
            self.end(outcome(&progress, progress.took().saturating_sub(self.waited.get())));
            return;
        }
        let now = Instant::now();
        let (last, since) = self.moved.get();
        if bytes_done != last || transfer::in_flight() {
            self.moved.set((bytes_done, now));
        } else if now.duration_since(since) > UNCLAIMED {
            progress.cancel();
            self.end(Some((cut_short("Nothing asked for the files that were dropped", &progress), None)));
            return;
        }
        // One copy may wait for a connection while others go on.
        let is_held_up = bytes_done == last && progress.waiting.load(Ordering::SeqCst) > 0;
        let waits = if is_held_up { self.waiting.get().or(Some(now)) } else { None };
        if let (None, Some(since)) = (waits, self.waiting.replace(waits)) {
            self.waited.set(self.waited.get() + now.duration_since(since));
        }
        let is_waiting = waits.is_some_and(|since| now.duration_since(since) > BLINK);
        let mut pace = self.pace.borrow_mut();
        if is_waiting {
            *pace = Pace::default();
        } else {
            pace.note(now, bytes_done);
        }
        // A figure that changes ten times a second can't be read.
        let mut shown = self.speed.borrow_mut();
        if shown.as_ref().is_none_or(|(since, _)| now.duration_since(*since) >= Duration::from_secs(1)) {
            *shown = pace.speed().map(|figure| (now, speed(figure)));
        }
        // A question, or what a drag would do, stands in front of this for as long as it is there.
        if self.is_asking() || self.hint.borrow().is_some() {
            return;
        }
        let text = if is_waiting && session::is_away() {
            "The iPhone was disconnected. Connect it again and the copy goes on.".to_string()
        } else if is_waiting {
            "Waiting for the iPhone. Unlock it and the copy goes on.".to_string()
        } else if bytes_total == 0 {
            // A folder is counted before its files are copied.
            "Getting ready to copy…".to_string()
        } else {
            let left = pace.seconds_for(bytes_total - bytes_done).map(|seconds| format!(", {}", time_left(seconds))).unwrap_or_default();
            let here = if bytes_done == 0 { "0 bytes".to_string() } else { bytes(bytes_done) };
            // The speed comes early, so that a narrow window does not cut it off.
            let speed = shown.as_ref().map(|(_, speed)| format!(" at {speed}")).unwrap_or_default();
            format!("Copying {} of {}{speed}: {here} of {}{left}", count((settled + 1).min(total) as usize), file_count(total), bytes(bytes_total))
        };
        let text = named(&text);
        self.label.setStringValue(&ns(&text));
        self.label.setToolTip(Some(&ns(&text)));
        let mut frame = self.label.frame();
        frame.size.width = self.view.bounds().size.width - 24.0 - COPYING;
        self.label.setFrame(frame);
        self.bar.setDoubleValue(if bytes_total > 0 { bytes_done as f64 / bytes_total as f64 } else { 0.0 });
        self.bar.setHidden(false);
        self.stop.setHidden(false);
        // It belongs to a delete that waits, which shows again when the copy is over.
        self.no.setHidden(true);
    }

    /// Stops the copies in flight, if any, and says why and how far they had come.
    pub fn stop(&self, why: &str) {
        if self.timer.borrow().is_some() {
            let progress = self.progress();
            progress.cancel();
            self.end(Some((cut_short(why, &progress), None)));
        }
    }

    /// What the strip says.
    #[cfg(feature = "dev")]
    pub fn text(&self) -> String {
        self.label.stringValue().to_string()
    }

    pub fn is_copying(&self) -> bool {
        self.timer.borrow().is_some()
    }

    /// A copy counted by `progress` failed in a way that the rest of its
    /// batch would too: stops that, and says why and how far it had come.
    pub fn fail(&self, progress: &Arc<Progress>, why: &str) {
        let is_shown = Arc::ptr_eq(&self.progress.borrow(), progress);
        if is_shown && !progress.is_cancelled() {
            self.stop(why);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lug::Error;

    fn progress(done: u64, total: u64, size: u64) -> Progress {
        let progress = Progress::default();
        progress.expect(size, total);
        progress.files_done.store(done, Ordering::Relaxed);
        progress.bytes_done.store(size, Ordering::Relaxed);
        progress
    }

    #[test]
    fn what_was_copied_is_said_with_nothing_passed_over() {
        const SECOND: Duration = Duration::from_secs(1);
        assert_eq!(outcome(&progress(0, 0, 0), SECOND), None);
        let two = 2 * SECOND;
        assert_eq!(outcome(&progress(1, 1, 1_250_000_000), two).unwrap(), ("Copied and checked 1 file, 1.25 GB, at 625 MB/s".to_string(), None));
        // Too little to tell a speed by.
        assert_eq!(outcome(&progress(1, 1, 9_000_000), two).unwrap().0, "Copied and checked 1 file, 9 MB");
        let some = progress(12, 14, 3_000_000);
        some.failed("IMG_0001.MOV", 0, 1, &Error::Afc(8));
        some.failed("IMG_0002.MOV", 0, 1, &Error::Changed);
        let (said, in_full) = outcome(&some, SECOND).unwrap();
        assert_eq!(said, "Copied 12 of 14 files. Not copied: IMG_0001.MOV: it is no longer on the iPhone. And 1 more");
        assert_eq!(in_full.unwrap(), "Not copied:\nIMG_0001.MOV: it is no longer on the iPhone\nIMG_0002.MOV: it changed while it was being copied");
        let linked = progress(3, 3, 999);
        linked.left_out.store(2, Ordering::Relaxed);
        assert_eq!(outcome(&linked, SECOND).unwrap().0, "Copied and checked 3 files, 999 bytes. 2 links were left out");
    }

    #[test]
    fn a_batch_that_was_cut_short_says_how_far_it_came() {
        assert_eq!(cut_short("Stopped.", &progress(0, 1, 5)), "Stopped.");
        assert_eq!(cut_short("Stopped", &progress(0, 9, 5)), "Stopped. None of the 9 files was copied.");
        assert_eq!(cut_short("Stopped", &progress(1, 9, 5)), "Stopped. 1 of 9 files was copied.");
        assert_eq!(cut_short("Stopped", &progress(4, 9, 5)), "Stopped. 4 of 9 files were copied.");
    }

    #[test]
    fn the_time_that_is_left_is_rounded() {
        for (seconds, text) in [
            (3.0, "a few seconds left"),
            (11.6, "about 10 seconds left"),
            (31.0, "about 30 seconds left"),
            (43.0, "about 45 seconds left"),
            (54.0, "about 1 minute left"),
            (125.0, "about 2 minutes left"),
            (3500.0, "about 58 minutes left"),
            (3600.0, "about 1 hour left"),
            (4900.0, "about 1 hour 20 minutes left"),
            (7300.0, "about 2 hours left"),
            (90_000.0, "about 25 hours left"),
        ] {
            assert_eq!(time_left(seconds), text, "{seconds}");
        }
    }

    #[test]
    fn the_pace_is_that_of_the_last_seconds() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut pace = Pace::default();
        pace.note(at(0), 100);
        pace.note(at(2), 300);
        // Two seconds are too little to go by.
        assert_eq!(pace.seconds_for(1_000), None);
        pace.note(at(4), 500);
        assert_eq!(pace.seconds_for(1_000), Some(10.0));
        // It got ten times as fast; what is long past does not count any more.
        for second in 5..=17 {
            pace.note(at(second), 500 + (second - 4) * 1_000);
        }
        assert_eq!(pace.seconds_for(10_000), Some(10.0));
        assert_eq!(pace.speed(), Some(1_000.0));
        // Bytes that were taken back say nothing about the speed.
        pace.note(at(18), 100);
        assert_eq!((pace.seconds_for(1_000), pace.speed()), (None, None));
    }

    #[test]
    fn the_speed_counts_from_the_first_byte() {
        let start = Instant::now();
        let at = |tenths: u64| start + Duration::from_millis(100 * tenths);
        let mut pace = Pace::default();
        // Files are opened for a second.
        for tenth in 0..10 {
            pace.note(at(tenth), 0);
        }
        for tenth in 10..=13 {
            pace.note(at(tenth), (tenth - 9) * 50_000_000);
            assert_eq!(pace.speed(), None);
        }
        pace.note(at(14), 250_000_000);
        assert_eq!(pace.speed().map(speed).as_deref(), Some("500 MB/s"));
        // Only the last three seconds count.
        for tenth in 15..=60 {
            pace.note(at(tenth), 250_000_000 + (tenth - 14) * 4_000_000);
        }
        assert_eq!(pace.speed().map(speed).as_deref(), Some("40 MB/s"));
        for tenth in 61..=100 {
            pace.note(at(tenth), 434_000_000);
        }
        assert_eq!(pace.speed(), None);
    }

    #[test]
    fn a_speed_is_short() {
        for (figure, text) in [
            (640_400.0, "640 KB/s"),
            (4_240_000.0, "4.2 MB/s"),
            (9_960_000.0, "10 MB/s"),
            (38_400_000.0, "38 MB/s"),
            (612_300_000.0, "612 MB/s"),
            (1_040_000_000.0, "1.04 GB/s"),
        ] {
            assert_eq!(speed(figure), text);
        }
    }
}

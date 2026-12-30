//! The window: the two tabs in the toolbar, the gallery or the files below
//! them, and the status strip at the bottom.

use super::camera::{self, Failure};
use super::files::{self, Files};
use super::gallery::{self as grid, Family, Gallery};
use super::incoming::{Arrived, Landing};
use super::promise::{Promises, Source};
use super::session::{self, Stage, Wait};
use super::status::{self, Status};
use super::{count, decorative, named, ns, on_main, picture_view, with_shell, Look, APP, DELETE, IS_IPAD};
use block2::RcBlock;
use lug::apps::App;
use lug::deletion::{Summary, Wanted};
use lug::device::Phone;
use lug::gallery::{Item, Listing, Show};
use lug::usbmux::{Device, Event};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSAlert, NSAlertStyle, NSAutoresizingMaskOptions, NSBackingStoreType, NSColor, NSColorSpace, NSFont,
    NSFontWeightLight, NSFontWeightSemibold, NSImage, NSImageScaling, NSImageSymbolConfiguration, NSImageView, NSMenu, NSMenuItem,
    NSModalResponse, NSModalResponseOK, NSOpenPanel, NSScreen, NSSegmentSwitchTracking, NSSegmentedControl, NSText, NSTextAlignment,
    NSTextField, NSToolbarItem, NSView, NSWindow, NSWindowStyleMask, NSWindowToolbarStyle,
};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSUserDefaults};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::thread;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Gallery,
    Files,
}

/// What the middle of the window shows.
enum Scene {
    Gallery,
    Files,
    Message { symbol: &'static str, title: &'static str, detail: String },
}

fn message(symbol: &'static str, title: &'static str, detail: &str) -> Scene {
    Scene::Message { symbol, title, detail: detail.to_string() }
}

/// Where the look of each tab is remembered between launches.
const GALLERY_LOOK: &str = "GalleryView";
const FILES_LOOK: &str = "FilesView";
/// The name the window's place is saved under.
const PLACE: &str = "main";

/// The place the window was left in, if a display still shows it there.
///
/// AppKit keeps a saved frame on the display the window is on when the frame
/// is read, and fits it to that one. A new window is on the main display, so
/// a window that was left on another display would come back on the main
/// one. The frame AppKit saved is therefore read here, before AppKit reads
/// it and saves what it made of it.
fn saved_place(mtm: MainThreadMarker) -> Option<NSRect> {
    let saved = NSUserDefaults::standardUserDefaults().stringForKey(&ns(&format!("NSWindow Frame {PLACE}")))?.to_string();
    let screens: Vec<[f64; 4]> = NSScreen::screens(mtm)
        .iter()
        .map(|screen| screen.visibleFrame())
        .map(|shown| [shown.origin.x, shown.origin.y, shown.size.width, shown.size.height])
        .collect();
    let [x, y, width, height] = place(&saved, &screens)?;
    Some(NSRect::new(NSPoint::new(x, y), NSSize::new(width, height)))
}

/// Reads a frame as AppKit saves it, "x y width height" followed by the
/// screen's, and gives it back if one of the screens shows the top of the
/// window and at least half of it. A frame on a display that is gone, or
/// one too small to be a window of this app, is left to AppKit.
fn place(saved: &str, screens: &[[f64; 4]]) -> Option<[f64; 4]> {
    let mut numbers = saved.split_whitespace().map(|number| number.parse::<f64>().ok());
    let [x, y, width, height] = [numbers.next()??, numbers.next()??, numbers.next()??, numbers.next()??];
    // The comparisons are written so that a number that isn't one fails them.
    if !(width >= LEAST.0 && height >= LEAST.1 && x.is_finite() && y.is_finite()) {
        return None;
    }
    let top = y + height;
    let shown = screens.iter().any(|&[left, bottom, across, up]| {
        let wide = (x + width).min(left + across) - x.max(left);
        let tall = top.min(bottom + up) - y.max(bottom);
        top <= bottom + up + 1.0 && wide >= width / 2.0 && tall >= height / 2.0
    });
    shown.then_some([x, y, width, height])
}

/// The smallest the inside of the window can be made: the toolbar just fits.
const LEAST: (f64, f64) = (640.0, 380.0);

fn remembered_look(key: &str, usual: Look) -> Look {
    let word = NSUserDefaults::standardUserDefaults().stringForKey(&ns(key)).map(|word| word.to_string());
    Look::from_word(word.as_deref(), usual)
}

fn remember_look(key: &str, look: Look) {
    // SAFETY: the value is a string, which the defaults can store.
    unsafe { NSUserDefaults::standardUserDefaults().setObject_forKey(Some(&ns(look.word())), &ns(key)) };
}

/// The question before a delete. `what` names the things, as in `3 photos`.
fn delete_question(what: &str, gallery: bool, folder: bool) -> String {
    let warning = if gallery {
        "This skips Recently Deleted and can't be undone."
    } else if folder {
        "A folder goes with everything in it. This can't be undone."
    } else {
        "This can't be undone."
    };
    format!("Delete {what} from the iPhone? {warning}")
}

/// What the strip says during a delete, of which `gone` out of `all` are done.
fn deleting(what: &str, gone: usize, all: usize) -> String {
    match gone * 100 / all {
        0 => format!("Deleting {what} from the iPhone…"),
        percent => format!("Deleting {what} from the iPhone… {percent}%"),
    }
}

/// What the strip says when some pictures are still on the phone after a delete.
fn not_deleted(summary: Summary) -> String {
    let left = summary.kept + summary.missing;
    let (which, them) = match (left, summary.pictures) {
        (1, 1) => ("the picture".to_string(), "it"),
        (1, all) => (format!("1 of {} pictures", count(all)), "it"),
        (left, all) => (format!("{} of {} pictures", count(left), count(all)), "them"),
    };
    if summary.kept == 0 {
        format!("The iPhone did not offer {which} for deleting. Delete {them} in Photos on the iPhone.")
    } else {
        format!("The iPhone kept {which}. Delete {them} in Photos on the iPhone. With iCloud Photos on, only that works.")
    }
}

/// What the window about a locked phone says below its title, with `gone` out
/// of `all` items deleted by the time it was locked.
fn locked_note(gone: usize, all: usize) -> String {
    if gone == 0 {
        return "It is locked, so nothing was deleted.".to_string();
    }
    let were = if gone == 1 { "was" } else { "were" };
    format!("Only {} of {} items {were} deleted before it was locked.", count(gone), count(all))
}

/// What "Delete from iPhone" is about to delete.
enum Deletion {
    Gallery(Vec<Item>),
    Files(Vec<files::Doomed>),
}

/// Why pictures that are not in the camera folders can't be deleted from
/// here. `None` when all of these can.
fn why_kept(items: &[Item]) -> Option<&'static str> {
    if items.iter().any(Item::is_synced) {
        return Some("Photos that a computer synced to the iPhone can only be taken off by syncing. In the Finder, choose the iPhone, then Photos.");
    }
    let elsewhere = items.iter().any(|item| !item.family().0.starts_with("DCIM/"));
    elsewhere.then_some("Photos that came from iCloud can only be deleted in Photos on the iPhone.")
}

/// The menu a click with the secondary button opens on a picture or on a row.
fn context_menu(mtm: MainThreadMarker, target: &AnyObject, files: bool) -> Retained<NSMenu> {
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &ns(""));
    let add = |title: &str, action: Sel| {
        // SAFETY: the target is the app delegate, which lives as long as the app and implements the action.
        unsafe {
            let item = menu.addItemWithTitle_action_keyEquivalent(&ns(title), Some(action), &ns(""));
            item.setTarget(Some(target));
        }
    };
    add("Copy to Folder…", sel!(copyToFolder:));
    if files {
        add("Add Files…", sel!(addFiles:));
        add("New Folder", sel!(newFolder:));
    }
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    if files {
        add("Rename", sel!(renameSelected:));
    }
    add(&named(DELETE), sel!(deleteFromPhone:));
    menu
}

/// A picture, a line and a smaller line, in the middle of the window, for
/// when there is nothing to list.
struct Placeholder {
    view: Retained<NSView>,
    image: Retained<NSImageView>,
    title: Retained<NSTextField>,
    detail: Retained<NSTextField>,
}

impl Placeholder {
    fn new(mtm: MainThreadMarker, bounds: NSRect) -> Placeholder {
        let size = NSSize::new(440.0, 190.0);
        let origin = NSPoint::new(((bounds.size.width - size.width) / 2.0).floor(), ((bounds.size.height - size.height) / 2.0).floor());
        let view = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(origin, size));
        view.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewMinXMargin
                | NSAutoresizingMaskOptions::ViewMaxXMargin
                | NSAutoresizingMaskOptions::ViewMinYMargin
                | NSAutoresizingMaskOptions::ViewMaxYMargin,
        );

        let image = picture_view(mtm, NSRect::new(NSPoint::new(0.0, 104.0), NSSize::new(size.width, 70.0)));
        // SAFETY: the weight is a constant exported by AppKit.
        image.setSymbolConfiguration(Some(&NSImageSymbolConfiguration::configurationWithPointSize_weight(46.0, unsafe { NSFontWeightLight })));
        image.setContentTintColor(Some(&NSColor::tertiaryLabelColor()));
        image.setImageScaling(NSImageScaling::ScaleNone);
        decorative(&image);
        view.addSubview(&image);

        let title = NSTextField::labelWithString(&ns(""), mtm);
        // SAFETY: the weight is a constant exported by AppKit.
        title.setFont(Some(&NSFont::systemFontOfSize_weight(20.0, unsafe { NSFontWeightSemibold })));
        title.setAlignment(NSTextAlignment::Center);
        title.setFrame(NSRect::new(NSPoint::new(0.0, 66.0), NSSize::new(size.width, 28.0)));
        view.addSubview(&title);

        let detail = NSTextField::wrappingLabelWithString(&ns(""), mtm);
        detail.setTextColor(Some(&NSColor::secondaryLabelColor()));
        detail.setAlignment(NSTextAlignment::Center);
        detail.setSelectable(false);
        detail.setFrame(NSRect::new(NSPoint::new(20.0, 10.0), NSSize::new(size.width - 40.0, 50.0)));
        view.addSubview(&detail);

        Placeholder { view, image, title, detail }
    }

    fn show(&self, symbol: &str, title: &str, detail: &str) {
        // The symbols of the two devices are called after them.
        let symbol = if IS_IPAD.load(Ordering::Relaxed) { symbol.replace("iphone", "ipad") } else { symbol.to_string() };
        self.image.setImage(NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(&symbol), None).as_deref());
        self.title.setStringValue(&ns(&named(title)));
        self.detail.setStringValue(&ns(&named(detail)));
    }
}

pub struct Shell {
    mtm: MainThreadMarker,
    pub window: Retained<NSWindow>,
    pub tabs: Retained<NSSegmentedControl>,
    /// The toolbar's switch between icons and a list, for the tab that is showing.
    pub looks: Retained<NSSegmentedControl>,
    /// The middle of the window, which takes what is dropped on the gallery.
    placeholder: Placeholder,
    pub gallery: Gallery,
    pub files: Files,
    pub status: Status,
    pub promises: Retained<Promises>,
    /// The phone in use, from the moment it is attached.
    device: RefCell<Option<Device>>,
    /// What each step of reading the phone is held up by, if anything.
    waits: RefCell<[Option<Wait>; 3]>,
    tab: Cell<Tab>,
    /// The toolbar's button for what the gallery shows and in which order.
    arrange: RefCell<Option<Retained<NSToolbarItem>>>,
    /// The toolbar's button that leaves the folder the icon view of the files is in.
    back: RefCell<Option<Retained<NSToolbarItem>>>,
    /// Where the icon view of the files is, as the window's title bar says it.
    place: RefCell<String>,
    /// True while the phone is asked whether it is unlocked, and from the yes to a delete until it is over.
    deleting: Cell<bool>,
    /// The pictures the phone said it deleted. They stay out of the window
    /// for as long as this phone is attached.
    gone: RefCell<HashSet<Family>>,
}

/// What went wrong as a sentence of its own: with a capital letter and a full stop.
fn sentence(reason: &str) -> String {
    let reason = reason.trim_end_matches('.');
    // `iPhone` and `iPad` are written with a small letter wherever they stand.
    if reason.starts_with("iP") {
        return format!("{reason}.");
    }
    let mut letters = reason.chars();
    letters.next().map(|first| format!("{}{}.", first.to_uppercase(), letters.as_str())).unwrap_or_default()
}

impl Shell {
    /// Builds the window. `target` receives the actions of its controls.
    pub fn new(mtm: MainThreadMarker, target: &AnyObject) -> Shell {
        let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable | NSWindowStyleMask::Resizable;
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(920.0, 640.0));
        #[cfg(feature = "dev")]
        let place = super::dev::window(mtm);
        #[cfg(not(feature = "dev"))]
        let place = NSWindow::alloc(mtm);
        // SAFETY: the window is created on the main thread and kept by `Shell` for as long as the app runs.
        let window = unsafe { NSWindow::initWithContentRect_styleMask_backing_defer(place, frame, style, NSBackingStoreType::Buffered, false) };
        // SAFETY: `Shell` holds the window, so closing it must not release it a second time.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&ns(APP));
        window.setContentMinSize(NSSize::new(LEAST.0, LEAST.1));
        window.setToolbarStyle(NSWindowToolbarStyle::Unified);
        // The window is drawn in sRGB and the system fits that to the screen.
        // Left to follow the screen, every colour and picture is converted
        // here, in this process, with about 10 MB of tables on a screen that
        // has a colour profile of its own.
        window.setColorSpace(Some(&NSColorSpace::sRGBColorSpace()));
        window.center();
        let left_at = saved_place(mtm);
        window.setFrameAutosaveName(&ns(PLACE));
        if let Some(place) = left_at {
            window.setFrame_display(place, false);
        }

        let bounds = window.contentView().map(|view| view.bounds()).unwrap_or(frame);
        let content = NSView::initWithFrame(NSView::alloc(mtm), bounds);
        let area = NSRect::new(NSPoint::new(0.0, status::HEIGHT), NSSize::new(bounds.size.width, bounds.size.height - status::HEIGHT));
        let container = Landing::new(mtm, area);
        container.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        content.addSubview(&container);

        let inner = NSRect::new(NSPoint::new(0.0, 0.0), area.size);
        let gallery = Gallery::new(mtm, inner, remembered_look(GALLERY_LOOK, Look::Icons));
        gallery.set_menu(&context_menu(mtm, target, false));
        let files = Files::new(mtm, inner, remembered_look(FILES_LOOK, Look::List));
        files.set_menu(&context_menu(mtm, target, true));
        let placeholder = Placeholder::new(mtm, inner);
        container.addSubview(&gallery.view);
        container.addSubview(&files.view);
        container.addSubview(&placeholder.view);

        let status = Status::new(mtm, bounds.size.width, target);
        content.addSubview(&status.view);
        window.setContentView(Some(&content));

        let labels = NSArray::from_retained_slice(&[ns("Gallery"), ns("Files")]);
        // SAFETY: the target is the app delegate, which lives as long as the app and implements the action.
        let tabs = unsafe {
            NSSegmentedControl::segmentedControlWithLabels_trackingMode_target_action(
                &labels,
                NSSegmentSwitchTracking::SelectOne,
                Some(target),
                Some(sel!(tabChanged:)),
                mtm,
            )
        };
        tabs.setWidth_forSegment(88.0, 0);
        tabs.setWidth_forSegment(88.0, 1);
        tabs.setSelectedSegment(0);
        // A drag that is held over a tab opens it.
        tabs.setSpringLoaded(true);
        tabs.setAccessibilityLabel(Some(&ns("Show")));

        let symbol = |name: &str, says: &str| NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(name), Some(&ns(says)));
        let pictures: Vec<Retained<NSImage>> = [symbol("square.grid.2x2", "Icons"), symbol("list.bullet", "List")].into_iter().flatten().collect();
        // SAFETY: the target is the app delegate, which lives as long as the app and implements the action.
        let looks = unsafe {
            NSSegmentedControl::segmentedControlWithImages_trackingMode_target_action(
                &NSArray::from_retained_slice(&pictures),
                NSSegmentSwitchTracking::SelectOne,
                Some(target),
                Some(sel!(lookChanged:)),
                mtm,
            )
        };
        looks.setToolTip_forSegment(Some(&ns("Show as icons")), 0);
        looks.setToolTip_forSegment(Some(&ns("Show as a list")), 1);
        looks.setAccessibilityLabel(Some(&ns("View")));

        let shell = Shell {
            mtm,
            window,
            tabs,
            looks,
            placeholder,
            gallery,
            files,
            status,
            promises: Promises::new(),
            device: RefCell::new(None),
            waits: RefCell::new([None, None, None]),
            tab: Cell::new(Tab::Gallery),
            arrange: RefCell::new(None),
            back: RefCell::new(None),
            place: RefCell::new(String::new()),
            deleting: Cell::new(false),
            gone: RefCell::new(HashSet::new()),
        };
        shell.update();
        shell
    }

    /// The side, in pixels, of the pictures in the gallery on this screen.
    pub fn picture_side(&self) -> usize {
        (super::gallery::PICTURE * self.window.backingScaleFactor().max(1.0)).round() as usize
    }

    fn scene(&self) -> Scene {
        if self.device.borrow().is_none() {
            return message("iphone", "Connect an iPhone", "Plug it in with a cable and unlock it.");
        }
        let waits = self.waits.borrow();
        let stage = match self.tab.get() {
            Tab::Gallery => Stage::Gallery,
            Tab::Files => Stage::Files,
        };
        if let Some(wait) = waits[Stage::Open as usize].as_ref().or(waits[stage as usize].as_ref()) {
            return match wait {
                Wait::Unlock => message("lock.iphone", "Unlock the iPhone", "Its photos and files can be read once it is unlocked."),
                Wait::Trust => message("checkmark.shield", "Trust this Mac", "Tap Trust on the iPhone, then enter its passcode."),
                Wait::Restart => {
                    message("arrow.clockwise", "Restart the iPhone", "It has too many files open and can't open any more. A restart clears that.")
                }
                Wait::Failed(reason) => {
                    let advice = "Unplug the iPhone and plug it in again. If that doesn't help, restart it.";
                    message("exclamationmark.triangle", "Couldn't read the iPhone", &format!("{} {advice}", sentence(reason)))
                }
            };
        }
        match self.tab.get() {
            Tab::Gallery if !self.gallery.is_loaded() => message("photo.on.rectangle", "Reading the gallery…", ""),
            Tab::Gallery if self.gallery.total() == 0 => message("photo.on.rectangle", "No photos or videos", "The gallery of this iPhone is empty."),
            Tab::Gallery if self.gallery.len() == 0 && self.gallery.concealed() > 0 => {
                message("eye.slash", "Only hidden items", "Choose View > Show Hidden Items to see them.")
            }
            Tab::Gallery if self.gallery.len() == 0 => match self.gallery.arrangement().show {
                Show::Videos => message("video", "No videos", "The gallery of this iPhone holds photos only. Choose View > Photos and Videos to see them."),
                _ => message("photo", "No photos", "The gallery of this iPhone holds videos only. Choose View > Photos and Videos to see them."),
            },
            Tab::Gallery => Scene::Gallery,
            Tab::Files if !self.files.is_loaded() => message("folder", "Reading the files…", ""),
            Tab::Files if self.files.len() == 0 => {
                message("folder", "No apps share files", "Apps that keep documents, such as a video player, appear here.")
            }
            Tab::Files => Scene::Files,
        }
    }

    /// Shows what the state calls for.
    pub fn update(&self) {
        let (gallery, files, placeholder) = match self.scene() {
            Scene::Gallery => (true, false, false),
            Scene::Files => (false, true, false),
            Scene::Message { symbol, title, detail } => {
                self.placeholder.show(symbol, title, &detail);
                (false, false, true)
            }
        };
        let gallery_arrives = gallery && self.gallery.view.isHidden();
        let files_arrive = files && self.files.view.isHidden();
        self.gallery.view.setHidden(!gallery);
        self.files.view.setHidden(!files);
        self.placeholder.view.setHidden(!placeholder);
        if let Some(item) = self.arrange.borrow().as_ref() {
            item.setHidden(self.tab.get() != Tab::Gallery);
        }
        let look = self.look();
        self.looks.setSelectedSegment(if look == Look::Icons { 0 } else { 1 });
        super::app::show_look(look);
        // A list that has just come on screen takes the keyboard, so that the
        // arrow keys and Select All work without a click first.
        if gallery_arrives {
            self.gallery.focus();
        } else if files_arrive {
            self.files.focus();
        } else if placeholder {
            self.window.makeFirstResponder(None);
        }
        self.describe();
    }

    /// Puts the count of what is shown, or of what is selected, in the status
    /// strip, and the folder the icon view of the files is in under the
    /// window's title.
    pub fn describe(&self) {
        let files = !self.files.view.isHidden();
        let text = if !self.gallery.view.isHidden() {
            self.gallery.summary()
        } else if files {
            self.files.summary()
        } else {
            String::new()
        };
        self.status.set_idle(&text);
        let place = if files { self.files.place() } else { String::new() };
        if *self.place.borrow() != place {
            self.window.setSubtitle(&ns(&place));
            *self.place.borrow_mut() = place;
        }
        if let Some(item) = self.back.borrow().as_ref() {
            item.setHidden(self.tab.get() != Tab::Files || self.files.look() != Look::Icons);
            item.setEnabled(files && self.files.can_go_up());
        }
    }

    /// Takes the toolbar's button that leaves a folder. It is there while
    /// the files are shown as icons.
    pub fn set_back_item(&self, item: Retained<NSToolbarItem>) {
        *self.back.borrow_mut() = Some(item);
        self.describe();
    }

    /// Whether "Open" has one folder to open.
    pub fn can_open(&self) -> bool {
        !self.files.view.isHidden() && !self.has_sheet() && self.files.can_open()
    }

    /// Opens the selected folder.
    pub fn open(&self) {
        if self.can_open() {
            self.status.clear_note();
            self.files.open_selected();
            self.describe();
        }
    }

    /// Whether the icon view of the files is in a folder it can leave.
    pub fn can_go_up(&self) -> bool {
        !self.files.view.isHidden() && !self.has_sheet() && self.files.can_go_up()
    }

    /// Leaves the folder the icon view of the files is in.
    pub fn go_up(&self) {
        if self.can_go_up() {
            self.status.clear_note();
            self.files.go_up();
            self.describe();
        }
    }

    pub fn tab(&self) -> Tab {
        self.tab.get()
    }

    /// Takes the toolbar's button for what the gallery shows. It is there
    /// while the gallery is.
    pub fn set_arrange_item(&self, item: Retained<NSToolbarItem>) {
        item.setHidden(self.tab.get() != Tab::Gallery);
        *self.arrange.borrow_mut() = Some(item);
    }

    /// A menu item that arranges the gallery was chosen; `tag` says which.
    pub fn arrange(&self, tag: isize) {
        self.arrange_to(grid::chosen(tag, self.gallery.arrangement()));
    }

    /// Shows the gallery in another arrangement, and remembers it.
    pub fn arrange_to(&self, arrangement: lug::gallery::Arrangement) {
        self.gallery.arrange(arrangement, true);
        super::app::show_arrangement(self.gallery.arrangement());
        self.status.clear_note();
        self.update();
    }

    /// How the tab that is showing shows what it holds.
    pub fn look(&self) -> Look {
        match self.tab.get() {
            Tab::Gallery => self.gallery.look(),
            Tab::Files => self.files.look(),
        }
    }

    /// Shows the tab that is showing as icons or as a list, and remembers it.
    pub fn set_look(&self, look: Look) {
        match self.tab.get() {
            Tab::Gallery => {
                self.gallery.set_look(look);
                remember_look(GALLERY_LOOK, look);
            }
            Tab::Files => {
                self.files.set_look(look);
                remember_look(FILES_LOOK, look);
            }
        }
        self.status.clear_note();
        self.update();
    }

    pub fn select_tab(&self, tab: Tab) {
        self.tab.set(tab);
        self.tabs.setSelectedSegment(if tab == Tab::Gallery { 0 } else { 1 });
        self.status.clear_note();
        self.update();
    }

    /// Starts using a phone.
    fn adopt(&self, device: Device) {
        let generation = session::advance();
        session::set_phone(None);
        self.forget_phone();
        IS_IPAD.store(device.is_ipad, Ordering::Relaxed);
        *self.device.borrow_mut() = Some(device.clone());
        session::open(device, generation);
        self.update();
    }

    /// Starts showing sample data under a phone's name, without a phone.
    #[cfg(feature = "dev")]
    pub fn adopt_sample(&self, device: Device, name: &str) -> u64 {
        let generation = session::advance();
        *self.device.borrow_mut() = Some(device);
        self.window.setTitle(&ns(name));
        generation
    }

    fn forget_phone(&self) {
        *self.device.borrow_mut() = None;
        *self.waits.borrow_mut() = [None, None, None];
        self.gone.borrow_mut().clear();
        camera::leave();
        self.deleting.set(false);
        // A question about what was on the phone has nothing left to be about.
        // Copies are not stopped: they wait for the phone to come back.
        self.status.answer(false);
        self.status.set_work(None);
        self.gallery.clear();
        self.files.clear();
        self.window.setTitle(&ns(APP));
    }

    pub fn device_event(&self, event: Event) {
        match event {
            Event::Attached(device) => {
                let current = self.device.borrow().clone();
                if session::should_switch(current.as_ref(), &device) {
                    self.adopt(device);
                }
            }
            Event::Detached(id) => {
                if self.device.borrow().as_ref().is_some_and(|device| device.id == id) {
                    self.devices_lost();
                    if let Some(next) = session::next_device() {
                        self.adopt(next);
                    }
                }
            }
        }
    }

    /// No phone is attached any more.
    pub fn devices_lost(&self) {
        if self.device.borrow().is_none() {
            return;
        }
        session::advance();
        session::set_phone(None);
        self.forget_phone();
        self.update();
    }

    pub fn phone_waiting(&self, generation: u64, stage: Stage, wait: Wait) {
        if session::is_current(generation) {
            self.waits.borrow_mut()[stage as usize] = Some(wait);
            self.update();
        }
    }

    pub fn phone_ready(&self, generation: u64, phone: Phone) {
        if session::is_current(generation) {
            self.waits.borrow_mut()[Stage::Open as usize] = None;
            IS_IPAD.store(phone.device.is_ipad, Ordering::Relaxed);
            self.window.setTitle(&ns(&phone.name));
            session::set_phone(Some(phone));
            self.update();
        }
    }

    pub fn gallery_loaded(&self, generation: u64, mut listing: Listing) {
        if session::is_current(generation) {
            let gone = self.gone.borrow();
            if !gone.is_empty() {
                listing.items.retain(|item| !gone.contains(&grid::family(item)));
            }
            drop(gone);
            self.waits.borrow_mut()[Stage::Gallery as usize] = None;
            self.gallery.set_items(generation, listing);
            self.update();
            #[cfg(feature = "dev")]
            super::dev::gallery_ready(self);
        }
    }

    pub fn apps_loaded(&self, generation: u64, apps: Vec<App>) {
        if session::is_current(generation) {
            self.waits.borrow_mut()[Stage::Files as usize] = None;
            self.files.set_apps(generation, apps);
            self.update();
            #[cfg(feature = "dev")]
            super::dev::apps_ready(self, generation);
        }
    }

    /// Reads the phone again.
    pub fn refresh(&self) {
        if session::phone().is_some() {
            self.status.clear_note();
            self.reload();
        }
    }

    /// Reads the phone again, and leaves what the status strip says.
    pub fn reload(&self) {
        if let Some(phone) = session::phone() {
            session::reload(phone, session::generation());
        }
    }

    /// Whether a sheet is up. Nothing that would open another one runs then.
    pub fn has_sheet(&self) -> bool {
        self.window.attachedSheet().is_some()
    }

    fn has_phone(&self) -> bool {
        #[cfg(feature = "dev")]
        if super::dev::is_sample() {
            return true;
        }
        session::phone().is_some()
    }

    /// What is selected in the tab that is showing, as things to delete, and
    /// what to call them. Of a picture, every version goes: the phone deletes
    /// them only together.
    fn deletion(&self) -> Option<(Deletion, String)> {
        if !self.gallery.view.isHidden() {
            let items = self.gallery.versions(&self.gallery.selection());
            let what = grid::what(&items);
            (!items.is_empty()).then_some((Deletion::Gallery(items), what))
        } else if !self.files.view.isHidden() {
            self.files.doomed().map(|(doomed, what)| (Deletion::Files(doomed), what))
        } else {
            None
        }
    }

    /// Whether a name is being typed. The Delete key then belongs to the name.
    fn is_typing(&self) -> bool {
        self.window.firstResponder().is_some_and(|responder| responder.downcast_ref::<NSText>().is_some())
    }

    /// Whether "Delete from iPhone" has something to delete and may run now.
    pub fn can_delete(&self) -> bool {
        !self.deleting.get()
            && !self.status.is_copying()
            && !self.status.is_asking()
            && !self.has_sheet()
            && !self.is_typing()
            && self.has_phone()
            && self.deletion().is_some()
    }

    /// Whether "New Folder" has a folder to make one in.
    pub fn can_make_folder(&self) -> bool {
        !self.has_sheet() && self.has_phone() && self.add_target().is_some()
    }

    /// Makes a new folder: in the list, in the selected folder or beside the
    /// selected file; in the icon view, in the folder that is open.
    pub fn new_folder(&self) {
        if !self.can_make_folder() {
            return;
        }
        if let Some((app, folder, node)) = self.add_target() {
            self.status.clear_note();
            files::new_folder(app, folder, node, self.files.generation());
        }
    }

    /// Whether the name of what is selected can be typed over.
    pub fn can_rename(&self) -> bool {
        !self.files.view.isHidden() && !self.has_sheet() && self.has_phone() && self.files.can_rename()
    }

    /// Puts the name of the selected file or folder up for typing.
    pub fn rename(&self) {
        if self.can_rename() {
            self.status.clear_note();
            self.files.rename_selected();
        }
    }

    /// Asks whether to delete what is selected from the phone, and on a yes, does.
    pub fn delete_selection(&self) {
        if !self.can_delete() {
            return;
        }
        let Some((deletion, what)) = self.deletion() else { return };
        if let Deletion::Gallery(items) = &deletion {
            if let Some(why) = why_kept(items) {
                self.status.say(why);
                return;
            }
        }
        self.if_unlocked(move |shell| shell.ask_to_delete(deletion, what));
    }

    /// Goes on with a delete if the phone is unlocked, the only time it may
    /// happen. If it is locked, nothing is deleted, and a window that has to
    /// be closed says so.
    fn if_unlocked(&self, work: impl FnOnce(&Shell) + Send + 'static) {
        let Some(phone) = self.device.borrow().clone() else { return };
        self.deleting.set(true);
        let generation = session::generation();
        thread::spawn(move || {
            let locked = session::is_locked(&phone);
            on_main(move |shell| {
                if !session::is_current(generation) {
                    return;
                }
                shell.deleting.set(false);
                if locked == Some(false) {
                    return work(shell);
                }
                shell.status.set_work(None);
                if locked.is_some() {
                    shell.say_locked(0, 0);
                } else {
                    shell.status.say("The iPhone did not answer. Try again.");
                }
            });
        });
    }

    fn say_locked(&self, gone: usize, all: usize) {
        let note = locked_note(gone, all);
        #[cfg(feature = "dev")]
        eprintln!("dev: a window about a locked phone: {note}");
        let alert = NSAlert::new(self.mtm);
        alert.setAlertStyle(NSAlertStyle::Warning);
        alert.setMessageText(&ns(&named("Unlock the iPhone to delete")));
        alert.setInformativeText(&ns(&named(&note)));
        alert.addButtonWithTitle(&ns("OK"));
        alert.beginSheetModalForWindow_completionHandler(&self.window, None);
    }

    fn ask_to_delete(&self, deletion: Deletion, what: String) {
        if !self.can_delete() {
            return;
        }
        let question = delete_question(&what, matches!(deletion, Deletion::Gallery(_)), match &deletion {
            Deletion::Gallery(_) => false,
            Deletion::Files(doomed) => doomed.iter().any(|one| one.is_dir),
        });
        // Asked in the status strip, not in a window of its own: the system's
        // alert was measured at 8 to 10 MB that it never gives back.
        self.status.ask(
            &question,
            "Delete",
            Box::new(move || {
                with_shell(|shell| shell.delete(deletion, what));
            }),
        );
    }

    fn delete(&self, deletion: Deletion, what: String) {
        // The phone may have gone while the question was up.
        if self.deleting.get() || !self.has_phone() {
            return;
        }
        self.status.clear_note();
        self.status.set_work(Some(&deleting(&what, 0, 1)));
        // Or it was locked in the meantime.
        self.if_unlocked(move |shell| {
            shell.deleting.set(true);
            match deletion {
                Deletion::Gallery(items) => shell.delete_from_gallery(&items, what),
                Deletion::Files(doomed) => {
                    // The rows are about to go; what is selected is remembered by row.
                    shell.files.deselect();
                    files::delete(doomed, what, shell.files.generation());
                }
            }
        });
    }

    fn delete_from_gallery(&self, items: &[Item], what: String) {
        let generation = session::generation();
        let gone: HashSet<Family> = items.iter().map(grid::family).collect();
        #[cfg(feature = "dev")]
        if super::dev::is_sample() {
            self.gallery_deleted(generation, gone, &what, Ok(Summary { pictures: items.len(), ..Default::default() }));
            return;
        }
        let wanted = Wanted::new(items, &self.gallery.items());
        let (Some(phone), false) = (self.device.borrow().clone(), wanted.is_empty()) else {
            self.deleted("These items can't be deleted from here.");
            return;
        };
        let (about, all) = (what.clone(), gone.len());
        let on_gone = move |gone| {
            with_shell(|shell| shell.status.set_work(Some(&deleting(&about, gone, all))));
        };
        camera::delete(self.mtm, phone, wanted, on_gone, move |outcome| {
            with_shell(|shell| shell.gallery_deleted(generation, gone, &what, outcome));
        });
    }

    /// A delete is over: says what came of it.
    pub fn deleted(&self, note: &str) {
        self.deleting.set(false);
        self.status.set_work(None);
        self.status.say(note);
    }

    /// The phone answered a delete of gallery items.
    fn gallery_deleted(&self, generation: u64, gone: HashSet<Family>, what: &str, outcome: camera::Outcome) {
        self.deleting.set(false);
        self.status.set_work(None);
        // Another phone by now, or none: what the window says about that stands.
        if !session::is_current(generation) {
            return;
        }
        let note = match outcome {
            Ok(summary) if summary.kept == 0 && summary.missing == 0 => {
                // The phone said that all of it went, so it leaves the window
                // now and stays out when the phone is read again.
                self.gallery.remove(&gone);
                self.gone.borrow_mut().extend(gone);
                self.update();
                format!("Deleted {what} from the iPhone.")
            }
            Ok(summary) => not_deleted(summary),
            Err(Failure::Locked(done)) => {
                self.say_locked(done, gone.len());
                self.reload();
                return;
            }
            Err(Failure::Other(reason)) => reason,
        };
        self.status.say(&note);
        self.reload();
    }

    /// What is selected in the tab that is showing, as things to copy:
    /// name, source, bytes and files as far as known.
    fn selection(&self) -> Vec<(String, Source, u64, u64)> {
        if !self.gallery.view.isHidden() {
            self.gallery
                .selection()
                .into_iter()
                .map(|item| {
                    let (size, count) = (item.size(), item.files.len() as u64);
                    (item.name, Source::Gallery(item.files), size, count)
                })
                .collect()
        } else if !self.files.view.isHidden() {
            self.files.selection().into_iter().map(|(name, source, size)| (name, source, size, 1)).collect()
        } else {
            Vec::new()
        }
    }

    pub fn has_selection(&self) -> bool {
        !self.selection().is_empty()
    }

    /// The keyboard's way of dragging out: asks for a folder and copies the selection into it.
    pub fn copy_to_folder(&self) {
        let items = self.selection();
        if items.is_empty() {
            return;
        }
        let panel = NSOpenPanel::openPanel(self.mtm);
        panel.setCanChooseFiles(false);
        panel.setCanChooseDirectories(true);
        panel.setCanCreateDirectories(true);
        panel.setAllowsMultipleSelection(false);
        panel.setPrompt(Some(&ns("Copy")));
        let what = if items.len() == 1 { "1 item".to_string() } else { format!("{} items", count(items.len())) };
        panel.setMessage(Some(&ns(&named(&format!("Choose where to copy {what} from the iPhone.")))));
        #[cfg(feature = "dev")]
        super::dev::start_in(&panel);
        let promises = self.promises.clone();
        let chosen = panel.clone();
        let items = RefCell::new(Some(items));
        let handler = RcBlock::new(move |response: NSModalResponse| {
            if response != NSModalResponseOK {
                return;
            }
            let folder = chosen.URL().and_then(|url| url.path()).map(|path| PathBuf::from(path.to_string()));
            if let (Some(folder), Some(items)) = (folder, items.borrow_mut().take()) {
                promises.copy_to(&folder, items);
            }
        });
        panel.beginSheetModalForWindow_completionHandler(&self.window, &handler);
    }

    /// Where "Add Files" would put things, if a folder is selected.
    pub fn add_target(&self) -> Option<(String, String, u64)> {
        if self.files.view.isHidden() {
            return None;
        }
        self.files.target()
    }

    /// Whether the pictures of a phone are what is showing.
    pub fn shows_gallery(&self) -> bool {
        self.tab.get() == Tab::Gallery && !self.has_sheet() && self.device.borrow().is_some()
    }

    /// Whether "Add Files" has somewhere to put them.
    pub fn can_add(&self) -> bool {
        !self.has_sheet() && self.add_target().is_some()
    }

    /// The keyboard's way of dropping in: asks for files and copies them into
    /// the selected folder.
    pub fn add_files(&self) {
        if self.has_sheet() {
            return;
        }
        let Some((app, folder, _)) = self.add_target() else { return };
        let panel = NSOpenPanel::openPanel(self.mtm);
        panel.setCanChooseFiles(true);
        panel.setCanChooseDirectories(true);
        panel.setAllowsMultipleSelection(true);
        panel.setPrompt(Some(&ns("Add")));
        panel.setMessage(Some(&ns(&named("Choose what to copy to the iPhone."))));
        #[cfg(feature = "dev")]
        super::dev::start_in(&panel);
        let chosen = panel.clone();
        let target = RefCell::new(Some((app, folder)));
        let handler = RcBlock::new(move |response: NSModalResponse| {
            if response != NSModalResponseOK {
                return;
            }
            let paths: Vec<PathBuf> = chosen.URLs().iter().filter_map(|url| url.path()).map(|path| PathBuf::from(path.to_string())).collect();
            if let (false, Some((app, folder))) = (paths.is_empty(), target.borrow_mut().take()) {
                files::upload(Arrived::here(paths), app, folder);
            }
        });
        panel.beginSheetModalForWindow_completionHandler(&self.window, &handler);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_becomes_a_sentence() {
        assert_eq!(sentence("the iPhone turned the connection down"), "The iPhone turned the connection down.");
        assert_eq!(sentence("iPhone gone."), "iPhone gone.");
        assert_eq!(sentence(""), "");
    }

    #[test]
    fn a_delete_is_asked_about_with_what_it_can_not_give_back() {
        assert_eq!(delete_question("3 photos", true, false), "Delete 3 photos from the iPhone? This skips Recently Deleted and can't be undone.");
        assert_eq!(
            delete_question("\u{201c}Trip\u{201d}", false, true),
            "Delete \u{201c}Trip\u{201d} from the iPhone? A folder goes with everything in it. This can't be undone."
        );
        assert_eq!(delete_question("2 items", false, false), "Delete 2 items from the iPhone? This can't be undone.");
    }

    #[test]
    fn a_long_delete_says_how_far_it_has_come() {
        assert_eq!(deleting("1,200 items", 0, 1), "Deleting 1,200 items from the iPhone…");
        assert_eq!(deleting("1,200 items", 11, 1200), "Deleting 1,200 items from the iPhone…");
        assert_eq!(deleting("1,200 items", 599, 1200), "Deleting 1,200 items from the iPhone… 49%");
        assert_eq!(deleting("1,200 items", 1200, 1200), "Deleting 1,200 items from the iPhone… 100%");
    }

    #[test]
    fn a_locked_phone_is_told_of_with_what_was_deleted_before() {
        assert_eq!(locked_note(0, 1200), "It is locked, so nothing was deleted.");
        assert_eq!(locked_note(1, 1200), "Only 1 of 1,200 items was deleted before it was locked.");
        assert_eq!(locked_note(700, 1200), "Only 700 of 1,200 items were deleted before it was locked.");
    }

    #[test]
    fn what_is_left_after_a_delete_is_said() {
        let summary = |pictures, kept, missing| not_deleted(Summary { pictures, kept, missing });
        assert_eq!(summary(1, 0, 1), "The iPhone did not offer the picture for deleting. Delete it in Photos on the iPhone.");
        assert_eq!(summary(1500, 0, 1), "The iPhone did not offer 1 of 1,500 pictures for deleting. Delete it in Photos on the iPhone.");
        assert_eq!(summary(1, 1, 0), "The iPhone kept the picture. Delete it in Photos on the iPhone. With iCloud Photos on, only that works.");
        assert_eq!(summary(1500, 1200, 3), "The iPhone kept 1,203 of 1,500 pictures. Delete them in Photos on the iPhone. With iCloud Photos on, only that works.");
    }

    #[test]
    fn pictures_outside_the_camera_folders_are_kept_with_a_reason() {
        let item = |path: &str| {
            let file = lug::gallery::File { path: path.to_string(), name: "IMG_0001.HEIC".to_string(), size: 1, fingerprint: None };
            Item::new(lug::gallery::Kind::Photo, 0.0, vec![file])
        };
        let camera = item("/DCIM/102APPLE/IMG_0001.HEIC");
        let edited = item("/PhotoData/Mutations/DCIM/102APPLE/IMG_0001/Adjustments/FullSizeRender.heic");
        assert_eq!(why_kept(&[camera.clone(), edited]), None);
        assert!(why_kept(&[camera.clone(), item("/PhotoData/Sync/100SYNCD/IMG_0001.JPG")]).is_some_and(|why| why.contains("sync")));
        assert!(why_kept(&[camera, item("/PhotoData/CPLAssets/group1/IMG_0001.HEIC")]).is_some_and(|why| why.contains("iCloud")));
    }

    /// What two displays show: the main one, and one to its left with a menu bar.
    const MAIN: [f64; 4] = [0.0, 0.0, 1920.0, 1050.0];
    const SIDE: [f64; 4] = [-1352.0, -385.0, 1352.0, 849.5];

    #[test]
    fn a_window_comes_back_where_it_was_left_if_a_display_shows_it() {
        assert_eq!(place("300 200 900 672 0 0 1920 1050 ", &[MAIN, SIDE]), Some([300.0, 200.0, 900.0, 672.0]));
        assert_eq!(place("-910 -327 900 672 -1352 -385 1352 849 ", &[MAIN, SIDE]), Some([-910.0, -327.0, 900.0, 672.0]));
        // Half of it off the side of the display, with its top still showing.
        assert_eq!(place("1470 200 900 672 0 0 1920 1050 ", &[MAIN]), Some([1470.0, 200.0, 900.0, 672.0]));
    }

    #[test]
    fn a_window_that_no_display_shows_is_left_to_the_system() {
        // The display it was on is gone.
        assert_eq!(place("-910 -327 900 672 -1352 -385 1352 849 ", &[MAIN]), None);
        // Mostly below the display, mostly off its side, and with its top above the display.
        assert_eq!(place("300 -500 900 672 0 0 1920 1050 ", &[MAIN]), None);
        assert_eq!(place("1500 200 900 672 0 0 1920 1050 ", &[MAIN]), None);
        assert_eq!(place("300 500 900 672 0 0 1920 1050 ", &[MAIN]), None);
        // Too small to be this window, and not a frame at all.
        assert_eq!(place("300 200 90 60 0 0 1920 1050 ", &[MAIN]), None);
        assert_eq!(place("", &[MAIN]), None);
        assert_eq!(place("300 200 nine", &[MAIN]), None);
        assert_eq!(place("300 200 NaN 672", &[MAIN]), None);
    }
}

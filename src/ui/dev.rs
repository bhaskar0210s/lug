//! Help for working on the app. Only in builds made with `--features dev`.
//!
//! `LUG_DEV=sample` shows made-up photos and files in place of a phone, for
//! looking at the window and for screenshots. With it, `LUG_DEV_SCENE=files`
//! opens the Files tab with two folders open, `LUG_DEV_LOOK=light` or `dark`
//! fixes the appearance, and `LUG_DEV_ITEMS` sets how many photos there are.
//! `LUG_DEV_FRONT=1` draws the window as the one in use while it stays
//! behind the others, so that a screenshot can be taken without taking the
//! keyboard away from whatever is in front. `LUG_DEV_KEY=<seconds>:<key code>`
//! presses a key in the window that long after launch, or, with `all` in place
//! of a key code, selects everything as the menu does, and
//! `LUG_DEV_CLICK=<seconds>:<x>:<y>:<count>` clicks at a point in it. While
//! the settings are open, both go to them.
//!
//! `LUG_DEV_PACE=<MB/s>` has the strip show a made-up copy at that speed.
//!
//! `LUG_DEV_COPY=<folder>` copies the whole gallery of the attached phone
//! into the folder by the calls a drop makes, and reports on standard error.
//! With `LUG_DEV_APP=<name>` it also sends a file into that app's documents,
//! copies it back, compares the two, and removes it from the phone. The file
//! is 24 MB, or `LUG_DEV_SIZE` megabytes.
//!
//! `LUG_DEV_FOLDER=<folder>` makes the panels of "Copy to Folder…" and
//! "Add Files…" open in that folder, so a test can press their buttons
//! without choosing a place by hand.
//!
//! `LUG_DEV_PHONE=<folder>` uses a folder in place of a phone: `Media` in it
//! is the media folder, and `Apps/<app>/Documents` holds the documents of
//! each app. `LUG_DEV_UNPLUG=<seconds>:<seconds>` unplugs it after the first
//! time and plugs it in again after the second, and `LUG_DEV_SLOW=<MB/s>`
//! makes it as slow as a slow cable. `LUG_DEV_ROOM=<MB>` leaves that much
//! room on it, and `LUG_DEV_IPAD=1` makes it an iPad.
//!
//! `LUG_DEV_CHURN=<times>`, with the sample phone's files, reads a folder again
//! that often with other contents and looks for rows without a triangle.
//!
//! `LUG_DEV_DROP=<seconds>:<x>:<y>:<path>[:<path>…]`, or several with commas
//! between, drags files over a point of the window, counted from its bottom
//! left, that long after launch, and lets go. With `hover:` in front, it
//! only holds them there. What each step came to is said on standard error.
//! `promise=<name>` in place of a path stands for an item of the gallery that
//! is only promised, as a drag out of Photos promises its pictures.
//!
//! `LUG_DEV_SAY=<seconds>` looks that often at the strip at the bottom of the
//! window, and repeats what it says on standard error.
//!
//! `LUG_DEV_REHEARSE=1` finds the files a delete from the gallery is about on
//! the phone's own list, names them on standard error, and deletes nothing.
//! Without that, a build of this kind asks a phone to delete only the files in
//! `LUG_DEV_ONLY=<name>=<bytes>,…`. `LUG_DEV_LOCKED=<seconds>:<seconds>` takes
//! the phone to be locked from the first time after launch until the second.
//!
//! `LUG_DEV_OUT=<seconds>:<folder>` drags everything the gallery shows into a
//! folder, by the calls a drop makes. `LUG_DEV_OUT=<seconds>:<folder>:<app>:<name>`
//! does it with what is called that in the app's documents, folders between
//! the two being opened one after the other.

use super::files::{self, Row};
use super::promise::{Promises, Source};
use super::shell::{Shell, Tab};
use super::{ns, on_main, session, type_identifier};
use block2::RcBlock;
use super::incoming::Arrived;
use lug::afc::{self, standin::StandIn};
use lug::apps::App;
use lug::gallery::{File, Item, Kind, Listing, Version};
use lug::transfer;
use lug::usbmux::{Device, Event};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, sel, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::{
    NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication, NSBezierPath, NSColor, NSDragOperation, NSDraggingFormation,
    NSDraggingInfo, NSEvent, NSEventModifierFlags, NSEventType, NSFilePromiseProvider, NSImage, NSOpenPanel, NSPasteboard, NSPasteboardWriting, NSResponder,
    NSSpringLoadingHighlight, NSWindow,
};
use objc2_foundation::{NSArray, NSError, NSInteger, NSOperationQueue, NSPoint, NSRect, NSSize, NSString, NSURL};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const PHONE: &str = "iPhone";
/// How many sample photos and videos the gallery holds.
const ITEMS: usize = 96;

static SAMPLE: AtomicBool = AtomicBool::new(false);
/// Set when the gallery's copies of the self-test have been started.
static STARTED: AtomicBool = AtomicBool::new(false);
/// How many of them have not finished yet.
static PENDING: AtomicUsize = AtomicUsize::new(0);

/// Points a panel at the folder named by `LUG_DEV_FOLDER`.
pub fn start_in(panel: &NSOpenPanel) {
    if let Some(folder) = std::env::var_os("LUG_DEV_FOLDER") {
        let url = NSURL::fileURLWithPath_isDirectory(&ns(&folder.to_string_lossy()), true);
        panel.setDirectoryURL(Some(&url));
    }
}

/// True when the window shows sample data and no phone is talked to.
pub fn is_sample() -> bool {
    SAMPLE.load(Ordering::Relaxed)
}

/// When the app was launched, or near enough.
fn begun() -> Instant {
    static BEGUN: OnceLock<Instant> = OnceLock::new();
    *BEGUN.get_or_init(Instant::now)
}

/// Whether the phone is taken to be locked: by `LUG_DEV_LOCKED`, and otherwise
/// not if there is no real one. `None` when the phone has to be asked.
pub fn is_locked() -> Option<bool> {
    let times = std::env::var("LUG_DEV_LOCKED").unwrap_or_default();
    let times = times.split_once(':').and_then(|(from, to)| Some(from.parse::<f64>().ok()?..to.parse::<f64>().ok()?));
    let is_locked = times.is_some_and(|times| times.contains(&begun().elapsed().as_secs_f64()));
    (is_locked || is_sample() || stand_in().is_some()).then_some(is_locked)
}

/// A small generator of numbers that look random and are the same every run.
fn mix(seed: u64) -> u64 {
    let mut x = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn items() -> Vec<Item> {
    let count = std::env::var("LUG_DEV_ITEMS").ok().and_then(|text| text.parse().ok()).unwrap_or(ITEMS);
    (0..count)
        .map(|i| {
            let seed = i as u64;
            let number = 4980usize.wrapping_sub(i * 3) % 10_000;
            let (kind, extension, size, duration) = match mix(seed) % 10 {
                0 | 1 => (Kind::Video, "MOV", 18_000_000 + mix(seed + 500) % 240_000_000, 6.0 + (mix(seed + 900) % 170) as f64),
                2 | 3 => (Kind::Live, "HEIC", 2_100_000 + mix(seed + 500) % 1_900_000, 0.0),
                _ => (Kind::Photo, "HEIC", 1_400_000 + mix(seed + 500) % 2_600_000, 0.0),
            };
            let stem = format!("IMG_{number:04}");
            let file = |name: String, size| File { path: format!("/DCIM/100APPLE/{name}"), name, size, fingerprint: None };
            let mut files = vec![file(format!("{stem}.{extension}"), size)];
            if kind == Kind::Live {
                files.push(file(format!("{stem}.MOV"), 2_400_000 + mix(seed + 700) % 1_500_000));
            }
            // One picture in twelve has an edited version, and a few are hidden.
            let edited = kind != Kind::Live && i % 12 == 2;
            let taken = 1_798_000_000.0 - i as f64 * 5400.0;
            let version = if edited { Version::Original } else { Version::Only };
            let sample = |version, hidden, files| {
                let mut item = Item::new(kind, taken, files);
                (item.version, item.hidden, item.duration) = (version, hidden, duration);
                item
            };
            let item = sample(version, i % 31 == 30, files);
            let other = edited.then(|| {
                let path = format!("/PhotoData/Mutations/DCIM/100APPLE/{stem}/Adjustments/FullSizeRender.{}", extension.to_lowercase());
                let files = vec![File { path, name: format!("IMG_E{number:04}.{extension}"), size: size / 100 * 93, fingerprint: None }];
                sample(Version::Edited, false, files)
            });
            std::iter::once(item).chain(other)
        })
        .flatten()
        .collect()
}

/// The phone made of the folder in `LUG_DEV_PHONE`.
pub fn stand_in() -> Option<&'static StandIn> {
    static PHONE: OnceLock<Option<StandIn>> = OnceLock::new();
    let made = PHONE.get_or_init(|| {
        let phone = StandIn::new(Path::new(&std::env::var_os("LUG_DEV_PHONE")?));
        if let Some(speed) = std::env::var("LUG_DEV_SLOW").ok().and_then(|text| text.parse::<u64>().ok()) {
            phone.faults.speed.store(speed * 1_000_000, Ordering::SeqCst);
        }
        if let Some(room) = std::env::var("LUG_DEV_ROOM").ok().and_then(|text| text.parse::<u64>().ok()) {
            phone.faults.room.store(room * 1_000_000, Ordering::SeqCst);
        }
        Some(phone)
    });
    made.as_ref()
}

/// Attaches the stand-in, and unplugs it and plugs it in again when told to.
fn attach_stand_in(shell: &Shell, phone: &'static StandIn) {
    let device = |id| Device { id, udid: "stand-in".to_string(), usb: true, is_ipad: std::env::var_os("LUG_DEV_IPAD").is_some() };
    shell.device_event(Event::Attached(device(1)));
    let times = std::env::var("LUG_DEV_UNPLUG").unwrap_or_default();
    let Some((away, back)) = times.split_once(':').and_then(|(away, back)| Some((away.parse::<f64>().ok()?, back.parse::<f64>().ok()?))) else { return };
    thread::spawn(move || {
        thread::sleep(Duration::from_secs_f64(away));
        eprintln!("dev: unplugged");
        phone.faults.away.store(true, Ordering::SeqCst);
        // Every connection breaks with the next bytes that go over it.
        phone.faults.cuts.store(64, Ordering::SeqCst);
        phone.faults.cut_after.store(1, Ordering::SeqCst);
        on_main(|shell| shell.device_event(Event::Detached(1)));
        thread::sleep(Duration::from_secs_f64(back));
        eprintln!("dev: plugged in again");
        phone.faults.cuts.store(0, Ordering::SeqCst);
        phone.faults.cut_after.store(0, Ordering::SeqCst);
        phone.faults.away.store(false, Ordering::SeqCst);
        on_main(move |shell| shell.device_event(Event::Attached(device(2))));
    });
}

const PALETTE: [[f64; 3]; 10] = [
    [0.96, 0.62, 0.38],
    [0.36, 0.55, 0.86],
    [0.93, 0.80, 0.47],
    [0.42, 0.72, 0.62],
    [0.82, 0.45, 0.55],
    [0.30, 0.38, 0.62],
    [0.95, 0.72, 0.66],
    [0.55, 0.78, 0.88],
    [0.72, 0.58, 0.82],
    [0.25, 0.50, 0.48],
];

/// A sample picture: a two-colour sky over a hill, as a small bitmap file.
/// `folder` is the item's thumbnail folder: the number in it picks the colours,
/// so that both versions of a picture look the same.
pub fn picture(folder: &str) -> Vec<u8> {
    const SIDE: usize = 320;
    let number = folder.rsplit("IMG_").next().unwrap_or("").chars().take_while(char::is_ascii_digit).fold(0, |n, digit| n * 10 + digit as u64 - '0' as u64);
    let seed = mix(number + 77);
    let top = PALETTE[(seed % 10) as usize];
    let bottom = PALETTE[((seed >> 8) % 10) as usize];
    let ground = PALETTE[((seed >> 16) % 10) as usize];
    let peak = 0.2 + ((seed >> 24) % 60) as f64 / 100.0;
    let width = 0.25 + ((seed >> 32) % 40) as f64 / 100.0;
    let height = 0.25 + ((seed >> 40) % 35) as f64 / 100.0;
    let pixels = SIDE * SIDE * 3;
    let mut bmp = Vec::with_capacity(54 + pixels);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&((54 + pixels) as u32).to_le_bytes());
    bmp.extend_from_slice(&[0; 4]);
    bmp.extend_from_slice(&54u32.to_le_bytes());
    bmp.extend_from_slice(&40u32.to_le_bytes());
    bmp.extend_from_slice(&(SIDE as i32).to_le_bytes());
    bmp.extend_from_slice(&(SIDE as i32).to_le_bytes());
    bmp.extend_from_slice(&1u16.to_le_bytes());
    bmp.extend_from_slice(&24u16.to_le_bytes());
    bmp.extend_from_slice(&[0; 4]);
    bmp.extend_from_slice(&(pixels as u32).to_le_bytes());
    bmp.extend_from_slice(&[0; 16]);
    // Rows run from the bottom of the picture to the top.
    for row in 0..SIDE {
        let y = row as f64 / (SIDE - 1) as f64;
        for column in 0..SIDE {
            let x = column as f64 / (SIDE - 1) as f64;
            let hill = height * (-((x - peak) / width).powi(2)).exp();
            let shade = 0.55 + 0.45 * (y / hill.max(0.01)).min(1.0);
            let t = ((y - hill) / (1.0 - hill).max(0.01)).clamp(0.0, 1.0);
            // How much of this pixel the hill covers, so that its edge is smooth.
            let cover = ((hill - y) * SIDE as f64 + 0.5).clamp(0.0, 1.0);
            let mut colour = [0.0; 3];
            for (part, value) in colour.iter_mut().enumerate() {
                let sky = bottom[part] + (top[part] - bottom[part]) * t;
                *value = sky + (ground[part] * shade - sky) * cover;
            }
            bmp.extend_from_slice(&[(colour[2] * 255.0) as u8, (colour[1] * 255.0) as u8, (colour[0] * 255.0) as u8]);
        }
    }
    bmp
}

fn apps() -> Vec<App> {
    ["Field Recorder", "Photo Lab", "Pocket Reader", "Scanner", "Sketchpad"]
        .iter()
        .map(|name| App { id: name.to_string(), name: name.to_string() })
        .collect()
}

/// A made-up app icon: a rounded square in one of the palette's colours with a pale disc on it.
fn icon(index: usize) -> Retained<NSImage> {
    let [red, green, blue] = PALETTE[(index * 3 + 1) % PALETTE.len()];
    let draw = RcBlock::new(move |rect: NSRect| -> Bool {
        let square = NSRect::new(NSPoint::new(1.0, 1.0), NSSize::new(rect.size.width - 2.0, rect.size.height - 2.0));
        NSColor::colorWithSRGBRed_green_blue_alpha(red, green, blue, 1.0).setFill();
        NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(square, 3.4, 3.4).fill();
        NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.88).setFill();
        let disc = NSRect::new(NSPoint::new(rect.size.width / 2.0 - 3.0, rect.size.height / 2.0 - 3.0), NSSize::new(6.0, 6.0));
        NSBezierPath::bezierPathWithOvalInRect(disc).fill();
        Bool::YES
    });
    NSImage::imageWithSize_flipped_drawingHandler(NSSize::new(16.0, 16.0), false, &draw)
}

/// A sample file or folder: name, whether it is a folder, size, and age in days.
type Entry = (String, bool, u64, u64);
/// The sample files, by app and folder.
type Tree = HashMap<(String, String), Vec<Entry>>;

/// The sample files as they are now: they can be deleted, renamed and added to, as a phone's can.
static TREE: Mutex<Option<Tree>> = Mutex::new(None);

fn sample_tree() -> Tree {
    let folders: &[(&str, &str, &[(&str, bool, u64, u64)])] = &[
        (
            "Field Recorder",
            "/Documents",
            &[
                ("Interview with the baker.m4a", false, 18_400_000, 2),
                ("Rain on the roof.m4a", false, 6_210_000, 9),
                ("Rehearsal, take 3.m4a", false, 41_700_000, 16),
                ("Voice memo.m4a", false, 912_000, 31),
            ],
        ),
        (
            "Photo Lab",
            "/Documents",
            &[
                ("Exports", true, 0, 4),
                ("Contact sheet.pdf", false, 12_600_000, 1),
                ("Panorama.heic", false, 412_000_000, 1),
                ("Timelapse frames.zip", false, 1_240_000_000, 12),
            ],
        ),
        ("Photo Lab", "/Documents/Exports", &[("Harbour.jpg", false, 6_860_000, 4), ("Market.jpg", false, 7_310_000, 4), ("Sunset.png", false, 22_500_000, 5)]),
        (
            "Pocket Reader",
            "/Documents",
            &[("Manual.pdf", false, 3_300_000, 20), ("Recipes.epub", false, 1_150_000, 44), ("Train timetable.pdf", false, 284_000, 3)],
        ),
        ("Scanner", "/Documents", &[("Receipts", true, 0, 7), ("Passport.pdf", false, 1_920_000, 60), ("Lease.pdf", false, 5_480_000, 120)]),
        ("Scanner", "/Documents/Receipts", &[("March.pdf", false, 402_000, 7), ("April.pdf", false, 377_000, 7)]),
        ("Sketchpad", "/Documents", &[("Logo ideas.png", false, 2_240_000, 2), ("Storyboard.png", false, 7_810_000, 6)]),
    ];
    folders
        .iter()
        .map(|&(app, path, entries)| {
            let entries = entries.iter().map(|&(name, is_dir, size, days)| (name.to_string(), is_dir, size, days)).collect();
            ((app.to_string(), path.to_string()), entries)
        })
        .collect()
}

fn with_tree<T>(work: impl FnOnce(&mut Tree) -> T) -> T {
    let mut tree = TREE.lock().unwrap_or_else(|e| e.into_inner());
    work(tree.get_or_insert_with(sample_tree))
}

/// Whether `path` is `folder` or something in it.
fn is_within(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The sample contents of a folder.
pub fn list(app: &str, path: &str) -> Vec<Row> {
    const DAY: u64 = 86_400_000_000_000;
    const NOW: u64 = 1_798_000_000_000_000_000;
    with_tree(|tree| {
        let entries = tree.get(&(app.to_string(), path.to_string()));
        entries.into_iter().flatten().map(|(name, is_dir, size, days)| Row::new(name, *is_dir, *size, NOW - days * DAY)).collect()
    })
}

/// Deletes a sample file, or a sample folder with everything in it.
pub fn remove(app: &str, path: &str) {
    let Some((folder, name)) = path.rsplit_once('/') else { return };
    with_tree(|tree| {
        if let Some(entries) = tree.get_mut(&(app.to_string(), folder.to_string())) {
            entries.retain(|entry| entry.0 != name);
        }
        tree.retain(|(in_app, in_path), _| !(in_app == app && is_within(in_path, path)));
    });
}

/// Makes a sample folder and returns its name.
pub fn new_folder(app: &str, parent: &str) -> lug::Result<String> {
    with_tree(|tree| {
        let entries = tree.entry((app.to_string(), parent.to_string())).or_default();
        let taken: Vec<String> = entries.iter().map(|entry| entry.0.clone()).collect();
        let name = transfer::new_folder_name(&taken)?;
        entries.push((name.clone(), true, 0, 0));
        tree.insert((app.to_string(), afc::join(parent, &name)), Vec::new());
        Ok(name)
    })
}

/// Renames a sample file or folder.
pub fn rename(app: &str, folder: &str, from: &str, to: &str) -> lug::Result<()> {
    with_tree(|tree| {
        let entries = tree.get_mut(&(app.to_string(), folder.to_string())).ok_or(lug::Error::Afc(8))?;
        if from.to_lowercase() != to.to_lowercase() && entries.iter().any(|entry| entry.0.to_lowercase() == to.to_lowercase()) {
            return Err(lug::Error::Afc(afc::EXISTS));
        }
        let entry = entries.iter_mut().find(|entry| entry.0 == from).ok_or(lug::Error::Afc(8))?;
        entry.0 = to.to_string();
        // What is in a renamed folder moves with it.
        let (old, new) = (afc::join(folder, from), afc::join(folder, to));
        let moved: Vec<(String, String)> = tree.keys().filter(|(in_app, path)| in_app == app && is_within(path, &old)).cloned().collect();
        for key in moved {
            if let Some(entries) = tree.remove(&key) {
                tree.insert((key.0, format!("{new}{}", &key.1[old.len()..])), entries);
            }
        }
        Ok(())
    })
}

define_class!(
    // SAFETY: the superclass is a window, used on the main thread only, and the class holds nothing of its own.
    #[unsafe(super(NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LugFrontWindow"]
    /// A window that says it is the one in use, for `LUG_DEV_FRONT`.
    struct FrontWindow;

    impl FrontWindow {
        #[unsafe(method(isKeyWindow))]
        fn is_key(&self) -> bool {
            true
        }

        #[unsafe(method(isMainWindow))]
        fn is_main(&self) -> bool {
            true
        }
    }
);

/// The window a key or a click goes to: the panel with the settings when it is open.
fn in_front(shell: &Shell) -> Retained<NSWindow> {
    shell.window.childWindows().and_then(|windows| windows.lastObject()).unwrap_or_else(|| shell.window.clone())
}

/// The memory for the app's window: a plain window, or with `LUG_DEV_FRONT`
/// one that says it is the window in use.
pub fn window(mtm: MainThreadMarker) -> Allocated<NSWindow> {
    if std::env::var_os("LUG_DEV_FRONT").is_some() {
        // SAFETY: the class is a window class that adds two answers to a window and nothing else.
        unsafe { msg_send![FrontWindow::class(), alloc] }
    } else {
        NSWindow::alloc(mtm)
    }
}

/// Called when the app has launched. Returns true when sample data is shown,
/// in which case no phone is looked for.
pub fn start(shell: &Shell, mtm: MainThreadMarker) -> bool {
    let look = match std::env::var("LUG_DEV_LOOK").as_deref() {
        // SAFETY: the names are constant strings exported by AppKit.
        Ok("light") => NSAppearance::appearanceNamed(unsafe { NSAppearanceNameAqua }),
        Ok("dark") => NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }),
        _ => None,
    };
    if look.is_some() {
        NSApplication::sharedApplication(mtm).setAppearance(look.as_deref());
    }
    drops();
    drag_out();
    say();
    if std::env::var_os("LUG_DEV_FRONT").is_some() {
        thread::spawn(|| {
            thread::sleep(Duration::from_secs(2));
            on_main(|shell| {
                shell.window.becomeMainWindow();
                shell.window.becomeKeyWindow();
                shell.window.display();
            });
        });
    }
    let is_sample = std::env::var("LUG_DEV").as_deref() == Ok("sample");
    if !is_sample && stand_in().is_none() {
        if std::env::var("LUG_DEV_SCENE").as_deref() == Ok("files") {
            shell.select_tab(Tab::Files);
        }
        return false;
    }
    // `LUG_DEV_DELETE_KEY=<seconds>`: after that long, the Delete key is pressed on whatever has the keyboard.
    if let Some(seconds) = std::env::var("LUG_DEV_DELETE_KEY").ok().and_then(|text| text.parse::<f64>().ok()) {
        thread::spawn(move || {
            thread::sleep(Duration::from_secs_f64(seconds));
            on_main(|shell| {
                let key = ns("\u{7f}");
                let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                    NSEventType::KeyDown,
                    NSPoint::new(0.0, 0.0),
                    NSEventModifierFlags::empty(),
                    0.0,
                    in_front(shell).windowNumber(),
                    None,
                    &key,
                    &key,
                    false,
                    51,
                );
                if let (Some(event), Some(responder)) = (event, shell.window.firstResponder()) {
                    responder.keyDown(&event);
                }
            });
        });
    }
    // `LUG_DEV_KEY=<seconds>:<key code>`, or several with commas between: after that long, the key goes
    // down in the window by way of the app's event queue, as a key from the keyboard does.
    for press in std::env::var("LUG_DEV_KEY").unwrap_or_default().split(',') {
        let Some((seconds, code)) = press.split_once(':') else { continue };
        if let (Ok(seconds), "all") = (seconds.parse::<f64>(), code) {
            thread::spawn(move || {
                thread::sleep(Duration::from_secs_f64(seconds));
                on_main(|shell| {
                    let Some(responder) = shell.window.firstResponder() else { return };
                    // SAFETY: the action takes a sender, which may be nil.
                    let is_done = unsafe { responder.tryToPerform_with(sel!(selectAll:), None) };
                    eprintln!("dev: select all: {is_done}");
                });
            });
            continue;
        }
        let (Ok(seconds), Ok(code)) = (seconds.parse::<f64>(), code.parse::<u16>()) else { continue };
        thread::spawn(move || {
            thread::sleep(Duration::from_secs_f64(seconds));
            on_main(move |shell| {
                let key = ns(match code {
                    36 | 76 => "\r",
                    53 => "\u{1b}",
                    51 => "\u{7f}",
                    49 => " ",
                    123 => "\u{F702}",
                    124 => "\u{F703}",
                    _ => "",
                });
                let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                    NSEventType::KeyDown,
                    NSPoint::new(0.0, 0.0),
                    NSEventModifierFlags::empty(),
                    0.0,
                    in_front(shell).windowNumber(),
                    None,
                    &key,
                    &key,
                    false,
                    code,
                );
                let (Some(event), Some(mtm)) = (event, MainThreadMarker::new()) else { return };
                if in_front(shell) == shell.window {
                    NSApplication::sharedApplication(mtm).postEvent_atStart(&event, false);
                } else {
                    // The app gives a key to the window in use, which the settings are not in the background.
                    in_front(shell).sendEvent(&event);
                }
            });
        });
    }
    // `LUG_DEV_CLICK=<seconds>:<x>:<y>:<count>`, or several with commas between: after that long, the
    // mouse button goes down and up that many times at the point, counted from the window's bottom left.
    for click in std::env::var("LUG_DEV_CLICK").unwrap_or_default().split(',') {
        let parts: Vec<f64> = click.split(':').filter_map(|part| part.parse().ok()).collect();
        let [seconds, x, y, count] = parts[..] else { continue };
        thread::spawn(move || {
            thread::sleep(Duration::from_secs_f64(seconds));
            on_main(move |shell| {
                let Some(mtm) = MainThreadMarker::new() else { return };
                for click in 1..=count as isize {
                    for kind in [NSEventType::LeftMouseDown, NSEventType::LeftMouseUp] {
                        let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
                            kind,
                            NSPoint::new(x, y),
                            NSEventModifierFlags::empty(),
                            0.0,
                            in_front(shell).windowNumber(),
                            None,
                            0,
                            click,
                            1.0,
                        );
                        if let Some(event) = event {
                            NSApplication::sharedApplication(mtm).postEvent_atStart(&event, false);
                        }
                    }
                }
            });
        });
    }
    if let Some(phone) = stand_in() {
        attach_stand_in(shell, phone);
        if std::env::var("LUG_DEV_SCENE").as_deref() == Ok("files") {
            shell.select_tab(Tab::Files);
        }
        return true;
    }
    SAMPLE.store(true, Ordering::Relaxed);
    let generation = shell.adopt_sample(Device { id: 1, udid: "sample".to_string(), usb: true, is_ipad: false }, PHONE);
    if let Some(steps) = std::env::var("LUG_DEV_CHURN").ok().and_then(|steps| steps.parse().ok()) {
        churn(generation, steps);
    }
    shell.gallery_loaded(generation, Listing { items: items(), elsewhere: 0, is_plain: false });
    let apps = apps();
    let names: Vec<String> = apps.iter().map(|app| app.id.clone()).collect();
    shell.apps_loaded(generation, apps);
    for (index, name) in names.iter().enumerate() {
        shell.files.set_sample_icon(name, icon(index));
    }
    if std::env::var("LUG_DEV_SCENE").as_deref() == Ok("files") {
        shell.select_tab(Tab::Files);
        shell.files.open_first(2);
    } else {
        shell.gallery.select(&[1, 2, 8]);
    }
    if let Some(pace) = std::env::var("LUG_DEV_PACE").ok().and_then(|pace| pace.parse::<f64>().ok()) {
        pretend_to_copy(shell, pace * 1e6);
    }
    true
}

/// Has the strip show a copy of 12 GB that goes on at so many bytes a second.
fn pretend_to_copy(shell: &Shell, pace: f64) {
    const BYTES: u64 = 12_000_000_000;
    const FILES: u64 = 840;
    let (progress, flight) = (shell.status.progress(), transfer::Flight::new());
    progress.expect(BYTES, FILES);
    shell.status.begin();
    thread::spawn(move || {
        let (start, _flight) = (Instant::now(), flight);
        while progress.bytes_done.load(Ordering::Relaxed) < BYTES && !progress.is_cancelled() {
            thread::sleep(Duration::from_millis(40));
            let done = ((start.elapsed().as_secs_f64() * pace) as u64).min(BYTES);
            progress.bytes_done.store(done, Ordering::Relaxed);
            progress.files_done.store(done / (BYTES / FILES), Ordering::Relaxed);
        }
    });
}

struct DragIvars {
    window: Retained<NSWindow>,
    at: NSPoint,
    pasteboard: Retained<NSPasteboard>,
    number: NSInteger,
}

define_class!(
    /// What a drag tells the view under it, for a drag nobody's hand makes.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LugDrag"]
    #[ivars = DragIvars]
    struct Drag;

    unsafe impl NSObjectProtocol for Drag {}

    unsafe impl NSDraggingInfo for Drag {
        #[unsafe(method_id(draggingDestinationWindow))]
        fn window(&self) -> Option<Retained<NSWindow>> {
            Some(self.ivars().window.clone())
        }

        #[unsafe(method(draggingSourceOperationMask))]
        fn mask(&self) -> NSDragOperation {
            NSDragOperation::Copy
        }

        #[unsafe(method(draggingLocation))]
        fn at(&self) -> NSPoint {
            self.ivars().at
        }

        #[unsafe(method(draggedImageLocation))]
        fn image_at(&self) -> NSPoint {
            self.ivars().at
        }

        #[unsafe(method_id(draggedImage))]
        fn image(&self) -> Option<Retained<NSImage>> {
            None
        }

        #[unsafe(method_id(draggingPasteboard))]
        fn pasteboard(&self) -> Retained<NSPasteboard> {
            self.ivars().pasteboard.clone()
        }

        #[unsafe(method_id(draggingSource))]
        fn source(&self) -> Option<Retained<AnyObject>> {
            None
        }

        #[unsafe(method(draggingSequenceNumber))]
        fn number(&self) -> NSInteger {
            self.ivars().number
        }

        #[unsafe(method(slideDraggedImageTo:))]
        fn slide(&self, _to: NSPoint) {}

        #[unsafe(method(draggingFormation))]
        fn formation(&self) -> NSDraggingFormation {
            NSDraggingFormation::Default
        }

        #[unsafe(method(setDraggingFormation:))]
        fn set_formation(&self, _formation: NSDraggingFormation) {}

        #[unsafe(method(animatesToDestination))]
        fn animates(&self) -> bool {
            false
        }

        #[unsafe(method(setAnimatesToDestination:))]
        fn set_animates(&self, _animates: bool) {}

        #[unsafe(method(numberOfValidItemsForDrop))]
        fn valid_items(&self) -> NSInteger {
            1
        }

        #[unsafe(method(setNumberOfValidItemsForDrop:))]
        fn set_valid_items(&self, _n: NSInteger) {}

        #[unsafe(method(springLoadingHighlight))]
        fn highlight(&self) -> NSSpringLoadingHighlight {
            NSSpringLoadingHighlight::None
        }

        #[unsafe(method(resetSpringLoading))]
        fn reset_springs(&self) {}
    }

    impl Drag {
        /// The system's grids ask a real drag for this.
        #[unsafe(method(_lastDragDestinationOperation))]
        fn last_operation(&self) -> NSDragOperation {
            NSDragOperation::Copy
        }
    }
);

/// Carries out the drags of `LUG_DEV_DROP`.
fn drops() {
    for drop in std::env::var("LUG_DEV_DROP").unwrap_or_default().split(',') {
        let hovers = drop.starts_with("hover:");
        let mut parts = drop.trim_start_matches("hover:").split(':');
        let mut number = || parts.next()?.parse::<f64>().ok();
        let (Some(seconds), Some(x), Some(y)) = (number(), number(), number()) else { continue };
        let paths: Vec<String> = parts.map(str::to_string).collect();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs_f64(seconds));
            // Not within the window's own state: the views ask for that themselves.
            dispatch2::DispatchQueue::main().exec_async(move || {
                let window = super::with_shell(|shell| shell.window.clone());
                if let (Some(window), Some(mtm)) = (window, MainThreadMarker::new()) {
                    drag_in(mtm, window, NSPoint::new(x, y), &paths, hovers);
                }
            });
        });
    }
}

/// Reads the first app's folder again and again, each time with other files
/// and folders in it, opens and closes rows in between, and looks whether
/// each row that can be opened has its triangle.
fn churn(generation: u64, steps: usize) {
    let mut random = std::process::id() as u64;
    let mut next = move |below: u64| {
        random = random.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (random >> 33) % below
    };
    let name = apps()[0].name.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(2));
        let wrong = Arc::new(AtomicUsize::new(0));
        for step in 0..steps {
            let rows: Vec<Row> = (0..18).filter(|_| next(5) > 1).map(|n| Row::new(&format!("Entry {n}"), n % 3 != 0, n * 1000, 0)).collect();
            let (turned, name, wrong) = (next(3) == 0, name.clone(), wrong.clone());
            let row = next(14) as usize;
            let all = next(10) == 0;
            on_main(move |shell| {
                let bare = shell.files.rows_without_triangle();
                if bare > 0 {
                    wrong.fetch_add(1, Ordering::Relaxed);
                }
                if all {
                    // What Refresh comes to.
                    shell.apps_loaded(generation, apps());
                    shell.files.open_first(2);
                }
                if let Some((_, _, id)) = shell.files.root_named(&name) {
                    shell.files.listed(generation, id, Ok(rows));
                }
                if turned && row > 0 {
                    shell.files.turn(row);
                }
                if (step + 1) % 100 == 0 || step + 1 == steps {
                    eprintln!("dev: {} times read again, {} times a row had no triangle", step + 1, wrong.load(Ordering::Relaxed));
                }
            });
            thread::sleep(Duration::from_millis(12));
        }
    });
}

thread_local! {
    /// The promises a drag of `LUG_DEV_DROP` carries.
    static PROMISED: RefCell<VecDeque<Retained<NSFilePromiseProvider>>> = const { RefCell::new(VecDeque::new()) };
}

/// Has the next promised file written into `folder` and tells `reader`.
/// AppKit does this only for a drag that a hand makes; for one of
/// `LUG_DEV_DROP` this takes its place. False when there is no such drag.
pub fn receive(folder: &NSURL, queue: &NSOperationQueue, reader: &RcBlock<dyn Fn(NonNull<NSURL>, *mut NSError)>) -> bool {
    let Some(provider) = PROMISED.with_borrow_mut(VecDeque::pop_front) else { return false };
    let delegate: Retained<AnyObject> = provider.delegate().expect("dev: a promise nobody keeps").into();
    // SAFETY: the delegate's methods, with the arguments AppKit passes; the blocks own what they use.
    unsafe {
        let name: Retained<NSString> = msg_send![&*delegate, filePromiseProvider: &*provider, fileNameForType: &*provider.fileType()];
        let url = folder.URLByAppendingPathComponent(&name).expect("dev: no place for a promised file");
        let own: Retained<NSOperationQueue> = msg_send![&*delegate, operationQueueForFilePromiseProvider: &*provider];
        let (queue, reader) = (queue.retain(), reader.clone());
        let work = RcBlock::new(move || {
            let (queue, reader, there) = (queue.clone(), reader.clone(), url.clone());
            let done = RcBlock::new(move |error: *mut NSError| {
                let (reader, there, error) = (reader.clone(), there.clone(), Retained::retain(error));
                queue.addOperationWithBlock(&RcBlock::new(move || {
                    let error = error.as_ref().map_or(std::ptr::null(), Retained::as_ptr).cast_mut();
                    reader.call((NonNull::from(&*there), error));
                }));
            });
            let _: () = msg_send![&*delegate, filePromiseProvider: &*provider, writePromiseToURL: &*url, completionHandler: &*done];
        });
        own.addOperationWithBlock(&work);
    }
    true
}

/// Drags files over a point of the window and lets go, by the calls AppKit makes for a drag.
fn drag_in(mtm: MainThreadMarker, window: Retained<NSWindow>, at: NSPoint, paths: &[String], hovers: bool) {
    static NUMBER: AtomicIsize = AtomicIsize::new(9000);
    // `promise=IMG_0001.JPG`, or `promise=201APPLE/IMG_0001.JPG` where two have that name.
    let promise = |wanted: &str| {
        let (folder, name) = wanted.rsplit_once('/').unwrap_or(("", wanted));
        let made = super::with_shell(|shell| {
            let item = shell.gallery.items().iter().find(|item| item.name == name && item.family().0.ends_with(folder))?.clone();
            Some(shell.promises.provider(&item.name, &type_identifier(&item.name, false), Source::Gallery(item.files.clone()), item.size(), item.files.len() as u64))
        });
        let made = made.flatten().expect("dev: no such item in the gallery");
        PROMISED.with_borrow_mut(|promised| promised.push_back(made.clone()));
        made
    };
    let things: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = paths
        .iter()
        .map(|path| match path.strip_prefix("promise=") {
            Some(name) => ProtocolObject::from_retained(promise(name)),
            None => ProtocolObject::from_retained(NSURL::fileURLWithPath(&ns(path))),
        })
        .collect();
    let pasteboard = NSPasteboard::pasteboardWithUniqueName();
    pasteboard.clearContents();
    pasteboard.writeObjects(&NSArray::from_retained_slice(&things));
    // The view under the pointer that takes drags, or the nearest one around it that does.
    let mut view = window.contentView().and_then(|content| content.hitTest(at));
    while let Some(one) = view.as_ref().filter(|one| one.registeredDraggedTypes().is_empty()) {
        // SAFETY: a view's superview is alive for as long as the view is in the window.
        view = unsafe { one.superview() };
    }
    let Some(view) = view else { return eprintln!("dev: nothing at {:.0}, {:.0} takes a drop", at.x, at.y) };
    let ivars = DragIvars { window, at, pasteboard, number: NUMBER.fetch_add(1, Ordering::Relaxed) };
    let drag = Drag::alloc(mtm).set_ivars(ivars);
    // SAFETY: NSObject's `init` is the designated initializer of the superclass.
    let drag: Retained<Drag> = unsafe { msg_send![super(drag), init] };
    // The system may have put a class of its own in front of the view's.
    let name = view.class().name().to_string_lossy().trim_start_matches("NSKVONotifying_").to_string();
    // SAFETY: these are the messages a view that takes drags gets, with the argument each has.
    let (entered, updated): (NSDragOperation, NSDragOperation) = unsafe { (msg_send![&*view, draggingEntered: &*drag], msg_send![&*view, draggingUpdated: &*drag]) };
    let said = super::with_shell(|shell| shell.status.text()).unwrap_or_default();
    let bare = super::with_shell(|shell| shell.files.rows_without_triangle()).unwrap_or_default();
    if bare > 0 {
        eprintln!("dev: FAILED: {bare} rows that can be opened have no triangle");
    }
    if !name.starts_with("Lug") {
        eprintln!("dev: FAILED: {name} keeps the drag from what is behind it");
    }
    eprintln!("dev: a drag over {name}: {}; \u{201c}{said}\u{201d}", if updated == NSDragOperation::Copy { "would be copied" } else { "refused" });
    if hovers {
        return;
    }
    let mut taken = false;
    if entered != NSDragOperation::None || updated != NSDragOperation::None {
        // SAFETY: as above.
        unsafe {
            let ready: bool = !view.respondsToSelector(sel!(prepareForDragOperation:)) || msg_send![&*view, prepareForDragOperation: &*drag];
            taken = ready && msg_send![&*view, performDragOperation: &*drag];
            if taken && view.respondsToSelector(sel!(concludeDragOperation:)) {
                let _: () = msg_send![&*view, concludeDragOperation: &*drag];
            }
        }
    } else {
        // SAFETY: as above.
        let _: () = unsafe { msg_send![&*view, draggingExited: &*drag] };
    }
    if view.respondsToSelector(sel!(draggingEnded:)) {
        // SAFETY: as above.
        let _: () = unsafe { msg_send![&*view, draggingEnded: &*drag] };
    }
    eprintln!("dev: let go: {}", if taken { "taken" } else { "not taken" });
    // The system's own is emptied by the next drag; this one is nobody's but ours.
    drag.ivars().pasteboard.clearContents();
    // SAFETY: nobody else knows its name, and it is not used after this.
    let _: () = unsafe { msg_send![&*drag.ivars().pasteboard, releaseGlobally] };
}

/// Repeats what the strip at the bottom of the window says on standard error.
fn say() {
    let begun = begun();
    let Some(pause) = std::env::var("LUG_DEV_SAY").ok().and_then(|text| text.parse::<f64>().ok()) else { return };
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs_f64(pause));
        on_main(move |shell| {
            static LAST: Mutex<String> = Mutex::new(String::new());
            let text = shell.status.text();
            let mut last = LAST.lock().unwrap();
            if *last != text {
                eprintln!("dev: {:6.1} s: {text}", begun.elapsed().as_secs_f64());
                *last = text;
            }
        });
    });
}

/// Carries out the drag of `LUG_DEV_OUT`.
fn drag_out() {
    let wanted = std::env::var("LUG_DEV_OUT").unwrap_or_default();
    let mut parts = wanted.split(':').map(str::to_string);
    let (Some(seconds), Some(folder)) = (parts.next().and_then(|text| text.parse::<f64>().ok()), parts.next().map(PathBuf::from)) else { return };
    let names: Vec<String> = parts.collect();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs_f64(seconds));
        let Some((name, above)) = names.split_last() else { return on_main(move |shell| drag_gallery(shell, &folder)) };
        for row in above.to_vec() {
            on_main(move |shell| match shell.files.row_named(&row) {
                Some(row) => shell.files.turn(row),
                None => eprintln!("dev: FAILED: no row {row}"),
            });
            thread::sleep(Duration::from_millis(1500));
        }
        let name = name.clone();
        on_main(move |shell| match shell.files.row_named(&name).and_then(|row| shell.files.promise_at(row)) {
            Some(provider) => {
                shell.promises.drag_began();
                drop_promise(&shell.promises, provider, &folder, name);
            }
            None => eprintln!("dev: FAILED: nothing to drag called {name}"),
        });
    });
}

/// Drags everything in the gallery into a folder.
fn drag_gallery(shell: &Shell, folder: &Path) {
    let items = shell.gallery.items();
    eprintln!("dev: copying {} gallery items into {}", items.len(), folder.display());
    let made: Vec<_> = items
        .iter()
        .map(|item| {
            let source = Source::Gallery(item.files.clone());
            let provider = shell.promises.provider(&item.name, &type_identifier(&item.name, false), source, item.size(), item.files.len() as u64);
            (provider, format!("{} ({} files)", item.name, item.files.len()))
        })
        .collect();
    shell.promises.drag_began();
    for (provider, label) in made {
        drop_promise(&shell.promises, provider, folder, label);
    }
}

/// Does what AppKit does when a promise is dropped on a folder: asks for the
/// name on the main thread, then for the file on the delegate's own queue.
fn drop_promise(promises: &Promises, provider: Retained<NSFilePromiseProvider>, folder: &Path, label: String) {
    let file_type = provider.fileType();
    // SAFETY: the delegate's method, with the arguments AppKit passes.
    let name: Retained<NSString> = unsafe { msg_send![promises, filePromiseProvider: &*provider, fileNameForType: &*file_type] };
    let to = match transfer::unique_path(folder, &name.to_string()) {
        Ok(to) => to,
        Err(error) => return eprintln!("dev: no place for {label}: {error}"),
    };
    let url = NSURL::fileURLWithPath(&ns(&to.to_string_lossy()));
    // SAFETY: the delegate's method, with the argument AppKit passes.
    let queue: Retained<NSOperationQueue> = unsafe { msg_send![promises, operationQueueForFilePromiseProvider: &*provider] };
    let promises = promises.retain();
    PENDING.fetch_add(1, Ordering::SeqCst);
    let work = RcBlock::new(move || {
        let started = Instant::now();
        let (label, to) = (label.clone(), to.clone());
        let done = RcBlock::new(move |error: *mut NSError| {
            let size = std::fs::metadata(&to).map(|m| m.len()).unwrap_or(0);
            let seconds = started.elapsed().as_secs_f64();
            if error.is_null() {
                eprintln!("dev: copied {label} as {:?}, {size} bytes in {seconds:.2} s ({:.1} MB/s)", to.file_name().unwrap_or_default(), size as f64 / 1e6 / seconds);
            } else {
                eprintln!("dev: FAILED to copy {label}");
            }
            PENDING.fetch_sub(1, Ordering::SeqCst);
        });
        // SAFETY: the delegate's method, with the arguments AppKit passes, on the queue it named.
        let _: () = unsafe { msg_send![&*promises, filePromiseProvider: &*provider, writePromiseToURL: &*url, completionHandler: &*done] };
    });
    // SAFETY: the block owns what it uses.
    unsafe { queue.addOperationWithBlock(&work) };
}

/// Called when a phone's gallery has been read.
pub fn gallery_ready(shell: &Shell) {
    static DONE: AtomicBool = AtomicBool::new(false);
    let Ok(folder) = std::env::var("LUG_DEV_COPY") else { return };
    if is_sample() || DONE.swap(true, Ordering::Relaxed) {
        return;
    }
    drag_gallery(shell, Path::new(&folder));
    STARTED.store(true, Ordering::SeqCst);
}

/// Called when a phone's apps have been listed.
pub fn apps_ready(shell: &Shell, generation: u64) {
    static DONE: AtomicBool = AtomicBool::new(false);
    const NAME: &str = "dev round trip.bin";
    let (Ok(folder), Ok(wanted)) = (std::env::var("LUG_DEV_COPY"), std::env::var("LUG_DEV_APP")) else { return };
    if is_sample() || DONE.swap(true, Ordering::Relaxed) {
        return;
    }
    let Some((app, documents, node)) = shell.files.root_named(&wanted) else { return eprintln!("dev: no app named {wanted}") };
    let folder = PathBuf::from(folder);
    let local = folder.join(NAME);
    let megabytes: usize = std::env::var("LUG_DEV_SIZE").ok().and_then(|size| size.parse().ok()).unwrap_or(24);
    let mut data = vec![0u8; megabytes << 20];
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    for word in data.chunks_exact_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        word.copy_from_slice(&x.to_le_bytes());
    }
    if let Err(error) = std::fs::write(&local, &data) {
        return eprintln!("dev: cannot write the file to send: {error}");
    }
    thread::spawn(move || {
        // The gallery's copies go first, so that each speed is measured alone.
        while !STARTED.load(Ordering::SeqCst) || PENDING.load(Ordering::SeqCst) > 0 {
            thread::sleep(Duration::from_millis(50));
        }
        let remote = afc::join(&documents, NAME);
        let Some(mut connection) = session::phone().and_then(|phone| phone.documents(&app).ok()) else { return eprintln!("dev: no connection to {wanted}") };
        eprintln!("dev: sending {} bytes into {wanted}", data.len());
        let sent = Instant::now();
        files::upload(Arrived::here(vec![local.clone()]), app.clone(), documents.clone());
        let arrived = (0..2400).any(|_| {
            thread::sleep(Duration::from_millis(25));
            connection.info(&remote).map(|info| info.size == data.len() as u64).unwrap_or(false)
        });
        if !arrived {
            return eprintln!("dev: FAILED: the file did not arrive on the phone");
        }
        let seconds = sent.elapsed().as_secs_f64();
        eprintln!("dev: the file is on the phone after {seconds:.2} s ({:.1} MB/s), copying it back", data.len() as f64 / 1e6 / seconds);
        // The copy to the phone gives its connection back when it has closed the file.
        thread::sleep(Duration::from_secs(1));
        let back = folder.join("dev round trip 2.bin");
        let (to_folder, source_app, source_path) = (folder.clone(), app.clone(), remote.clone());
        let length = data.len() as u64;
        on_main(move |shell| {
            let source = Source::Documents { app: source_app, path: source_path, is_dir: false };
            let provider = shell.promises.provider(NAME, "public.data", source, length, 1);
            drop_promise(&shell.promises, provider, &to_folder, "the file sent to the phone".to_string());
        });
        let returned = (0..2400).any(|_| {
            thread::sleep(Duration::from_millis(25));
            back.exists()
        });
        let same = returned && std::fs::read(&back).map(|bytes| bytes == data).unwrap_or(false);
        eprintln!("dev: round trip through {wanted}: {}", if same { "identical" } else { "FAILED, the copies differ or none came back" });
        match connection.remove(&remote) {
            Ok(()) => eprintln!("dev: removed the file from the phone"),
            Err(error) => eprintln!("dev: FAILED to remove {remote} from the phone: {error}"),
        }
        on_main(move |shell| shell.files.reload(generation, node));
    });
}

//! The window. Everything here runs on the main thread; the threads that
//! talk to the phone hand their results over with `on_main`.

mod app;
mod camera;
#[cfg(feature = "dev")]
mod dev;
mod files;
mod gallery;
mod incoming;
mod picture;
mod promise;
mod session;
mod settings;
mod shell;
mod status;
mod thumbs;

use dispatch2::DispatchQueue;
use lug::transfer::Progress;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, ProtocolObject};
use objc2::{msg_send, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSApplication, NSApplicationActivationPolicy, NSCollectionView, NSControl, NSEvent, NSEventModifierFlags, NSImage,
    NSImageView, NSIndexPathNSCollectionViewAdditions, NSWorkspace,
};
use objc2_foundation::{
    NSDate, NSDateFormatter, NSDateFormatterStyle, NSIndexPath, NSInteger, NSNumber, NSNumberFormatter, NSNumberFormatterStyle, NSRect, NSSet, NSString,
};
use shell::Shell;
use std::borrow::Cow;
use std::cell::OnceCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

// The types of files (`UTType`) live in this framework; nothing is called
// from it by name, it only has to be loaded.
#[link(name = "UniformTypeIdentifiers", kind = "framework")]
extern "C" {}

/// The app's name, as its menu and window show it.
pub const APP: &str = "Lug";

/// What the menus call deleting.
pub const DELETE: &str = "Delete from iPhone…";

/// Whether the attached device, or the last one there was, is an iPad.
static IS_IPAD: AtomicBool = AtomicBool::new(false);

/// A text as the window shows it. All of them speak of an iPhone; when it is
/// an iPad that is attached, this puts that in its place. What stands in
/// quotes is somebody's own name for something and stays as it is.
pub fn named(text: &str) -> Cow<'_, str> {
    if IS_IPAD.load(Ordering::Relaxed) {
        Cow::Owned(for_ipad(text))
    } else {
        Cow::Borrowed(text)
    }
}

fn for_ipad(text: &str) -> String {
    let mut parts = text.split("iPhone");
    let mut said = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let is_ours = ["the ", "The ", "this ", "This ", "an ", "An ", "from "].iter().any(|word| said.ends_with(word));
        let is_quoted = said.matches('\u{201c}').count() > said.matches('\u{201d}').count();
        said.push_str(if is_ours && !is_quoted && !part.starts_with(char::is_alphanumeric) { "iPad" } else { "iPhone" });
        said.push_str(part);
    }
    said
}

thread_local! {
    /// The window and its state. Set once, when the app has launched.
    static SHELL: OnceCell<Shell> = const { OnceCell::new() };
}

/// Runs `f` with the window's state, on the main thread.
pub fn with_shell<R>(f: impl FnOnce(&Shell) -> R) -> Option<R> {
    SHELL.with(|shell| shell.get().map(f))
}

fn set_shell(shell: Shell) {
    SHELL.with(|cell| {
        let _ = cell.set(shell);
    });
}

/// Hands work from another thread to the main thread.
pub fn on_main(f: impl FnOnce(&Shell) + Send + 'static) {
    DispatchQueue::main().exec_async(move || {
        with_shell(f);
    });
}

/// From a copying thread: adds work to the count the window shows and
/// returns that count. `None` when the window is gone.
pub fn count_in(bytes: u64, files: u64) -> Option<Arc<Progress>> {
    let (sender, receiver) = mpsc::channel();
    on_main(move |shell| {
        let progress = shell.status.progress();
        progress.expect(bytes, files);
        shell.status.begin();
        let _ = sender.send(progress);
    });
    receiver.recv().ok()
}

/// Keeps a picture or a label that only repeats what its surroundings say
/// away from VoiceOver, which would otherwise stop on it.
pub fn decorative(control: &NSControl) {
    control.setAccessibilityElement(false);
    if let Some(cell) = control.cell() {
        cell.setAccessibilityElement(false);
    }
}

/// A view for a picture that is only there to be looked at. The system's own
/// takes drags of pictures whether it can use them or not, and keeps them
/// from the list or the grid it is in; through this one they pass.
pub fn picture_view(mtm: MainThreadMarker, frame: NSRect) -> Retained<NSImageView> {
    let view = NSImageView::initWithFrame(NSImageView::alloc(mtm), frame);
    view.unregisterDraggedTypes();
    view
}

/// The space left and right of a grid in a view of `width`, so that as many
/// cells as fit, `gap` apart and at least `margin` from the sides, sit in
/// the middle.
pub fn centred(width: f64, cell: f64, gap: f64, margin: f64) -> f64 {
    let columns = ((width - 2.0 * margin + gap) / (cell + gap)).floor().max(1.0);
    ((width - columns * cell - (columns - 1.0) * gap) / 2.0).floor().max(0.0)
}

/// The width of a grid that can be seen: the scroll view's, without its scroller.
pub fn seen_width(view: &NSCollectionView) -> f64 {
    view.enclosingScrollView().map_or(view.bounds().size.width, |scroll| scroll.contentSize().width)
}

/// How a tab shows what it holds: as pictures in a grid, or as rows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Look {
    Icons,
    List,
}

impl Look {
    /// The word a look is remembered by between launches.
    pub fn word(self) -> &'static str {
        match self {
            Look::Icons => "icons",
            Look::List => "list",
        }
    }

    /// The look remembered as `word`; anything else is `usual`.
    pub fn from_word(word: Option<&str>, usual: Look) -> Look {
        match word {
            Some("icons") => Look::Icons,
            Some("list") => Look::List,
            _ => usual,
        }
    }
}

thread_local! {
    static DATES: Retained<NSDateFormatter> = {
        let dates = NSDateFormatter::new();
        dates.setDateStyle(NSDateFormatterStyle::MediumStyle);
        dates.setTimeStyle(NSDateFormatterStyle::ShortStyle);
        dates.setDoesRelativeDateFormatting(true);
        dates
    };
}

/// A moment the way the Finder's lists write it, such as `Today at 09:41`,
/// from seconds since 1970.
pub fn date_text(seconds: f64) -> String {
    DATES.with(|dates| dates.stringFromDate(&NSDate::dateWithTimeIntervalSince1970(seconds)).to_string())
}

/// Whether a key press is the Delete key, or Forward Delete, on its own.
/// With Command, it is the menu's shortcut and never comes this way.
pub fn is_delete_key(event: &NSEvent) -> bool {
    const DELETE: u16 = 51;
    const FORWARD_DELETE: u16 = 117;
    let held = NSEventModifierFlags::Command | NSEventModifierFlags::Option | NSEventModifierFlags::Control | NSEventModifierFlags::Shift;
    matches!(event.keyCode(), DELETE | FORWARD_DELETE) && (event.modifierFlags() & held).is_empty()
}

/// Whether a key press is an arrow key, on its own or with Shift.
pub fn is_arrow_key(event: &NSEvent) -> bool {
    let held = NSEventModifierFlags::Command | NSEventModifierFlags::Option | NSEventModifierFlags::Control;
    matches!(event.keyCode(), 123..=126) && (event.modifierFlags() & held).is_empty()
}

/// Selects the first cell of a grid that is wholly in sight, for an arrow key
/// with no selection to move. The grid itself lets such a key go by.
pub fn select_first(grid: &NSCollectionView) {
    let seen = grid.visibleRect();
    let (top, bottom) = (seen.origin.y, seen.origin.y + seen.size.height);
    let mut cells: Vec<usize> = grid.indexPathsForVisibleItems().iter().map(|path| path.item() as usize).collect();
    cells.sort_unstable();
    let whole = cells.iter().copied().find(|&cell| {
        let frame = grid.frameForItemAtIndex(cell);
        frame.origin.y >= top && frame.origin.y + frame.size.height <= bottom
    });
    let Some(first) = whole.or(cells.first().copied()) else { return };
    let path = NSIndexPath::indexPathForItem_inSection(first as NSInteger, 0);
    grid.setSelectionIndexPaths(&NSSet::from_retained_slice(&[path]));
    with_shell(|shell| {
        shell.status.clear_note();
        shell.describe();
    });
}

pub fn ns(text: &str) -> Retained<NSString> {
    NSString::from_str(text)
}

/// A count the way it is written where this Mac is set to: `1,774`. A number
/// under a thousand has nothing to group and is written as it is.
pub fn count(n: usize) -> String {
    if n < 1000 {
        return n.to_string();
    }
    NSNumberFormatter::localizedStringFromNumber_numberStyle(&NSNumber::new_usize(n), NSNumberFormatterStyle::DecimalStyle).to_string()
}

/// A size the way the Finder writes it: `1 byte`, `742 bytes`, `12 KB`,
/// `33.6 MB`, `412 MB`, `1.25 GB`.
pub fn bytes(n: u64) -> String {
    match n {
        0 => "Zero bytes".to_string(),
        1 => "1 byte".to_string(),
        2..=999 => format!("{n} bytes"),
        _ => {
            let n = n as f64;
            let (value, unit, decimals) = if n < 999_500.0 {
                (n / 1e3, "KB", 0)
            } else if n < 999_950_000.0 {
                (n / 1e6, "MB", 1)
            } else if n < 999_995_000_000.0 {
                (n / 1e9, "GB", 2)
            } else {
                (n / 1e12, "TB", 2)
            };
            let number = format!("{value:.decimals$}");
            // Zeros after the point say nothing: `412 MB`, not `412.0 MB`.
            let number = if decimals > 0 { number.trim_end_matches('0').trim_end_matches('.') } else { &number };
            format!("{number} {unit}")
        }
    }
}

/// The extension of a file name, without the dot. `None` for names without one.
fn extension(name: &str) -> Option<&str> {
    let (stem, extension) = name.rsplit_once('.')?;
    (!stem.is_empty() && !extension.is_empty()).then_some(extension)
}

/// The system's type object for a file name or a folder.
fn content_type(name: &str, is_dir: bool) -> Option<Retained<AnyObject>> {
    let class = AnyClass::get(c"UTType")?;
    if is_dir {
        // SAFETY: `+[UTType typeWithIdentifier:]` takes a string and returns a type or nil.
        return unsafe { msg_send![class, typeWithIdentifier: &*ns("public.folder")] };
    }
    let extension = ns(extension(name)?);
    // SAFETY: `+[UTType typeWithFilenameExtension:]` takes a string and returns a type or nil.
    unsafe { msg_send![class, typeWithFilenameExtension: &*extension] }
}

/// The uniform type identifier a drag announces for a file name or a folder.
pub fn type_identifier(name: &str, is_dir: bool) -> String {
    match content_type(name, is_dir) {
        Some(content_type) => {
            // SAFETY: `-[UTType identifier]` returns a string.
            let identifier: Retained<NSString> = unsafe { msg_send![&*content_type, identifier] };
            identifier.to_string()
        }
        None => "public.data".to_string(),
    }
}

/// The icon the Finder shows for a file of this name, or for a folder.
pub fn icon(name: &str, is_dir: bool) -> Option<Retained<NSImage>> {
    let content_type = content_type(name, is_dir).or_else(|| {
        let class = AnyClass::get(c"UTType")?;
        // SAFETY: as in `content_type`.
        unsafe { msg_send![class, typeWithIdentifier: &*ns("public.data")] }
    })?;
    let workspace = NSWorkspace::sharedWorkspace();
    // SAFETY: `-[NSWorkspace iconForContentType:]` takes a type and returns an image.
    Some(unsafe { msg_send![&*workspace, iconForContentType: &*content_type] })
}

pub fn run() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let delegate = app::Delegate::new(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    app.run();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_count_is_grouped_and_a_small_one_is_left_alone() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        let grouped = count(1774);
        assert!(grouped.ends_with("774") && grouped.len() >= 4, "{grouped}");
    }

    #[test]
    fn an_ipad_is_called_one() {
        assert_eq!(for_ipad("The iPhone was disconnected. Unlock the iPhone."), "The iPad was disconnected. Unlock the iPad.");
        assert_eq!(for_ipad("Delete from iPhone…"), "Delete from iPad…");
        assert_eq!(for_ipad("This iPhone's gallery"), "This iPad's gallery");
        assert_eq!(for_ipad("Copied “the iPhone.pdf” to the iPhone."), "Copied “the iPhone.pdf” to the iPad.");
        assert_eq!(for_ipad("Not copied: my iPhone.mov: it is no longer on the iPhone"), "Not copied: my iPhone.mov: it is no longer on the iPad");
        assert_eq!(for_ipad("12 items"), "12 items");
        assert_eq!(for_ipad("the iPhones"), "the iPhones");
    }

    #[test]
    fn a_look_is_remembered_as_a_word() {
        for look in [Look::Icons, Look::List] {
            assert_eq!(Look::from_word(Some(look.word()), Look::Icons), look);
            assert_eq!(Look::from_word(Some(look.word()), Look::List), look);
        }
        assert_eq!(Look::from_word(None, Look::List), Look::List);
        assert_eq!(Look::from_word(Some("columns"), Look::Icons), Look::Icons);
    }

    #[test]
    fn sizes_read_like_the_finder() {
        assert_eq!(bytes(0), "Zero bytes");
        assert_eq!(bytes(1), "1 byte");
        assert_eq!(bytes(999), "999 bytes");
        assert_eq!(bytes(1000), "1 KB");
        assert_eq!(bytes(167_728), "168 KB");
        assert_eq!(bytes(999_499), "999 KB");
        assert_eq!(bytes(999_500), "1 MB");
        assert_eq!(bytes(100_000), "100 KB");
        assert_eq!(bytes(412_000_000), "412 MB");
        assert_eq!(bytes(1_240_000_000), "1.24 GB");
        assert_eq!(bytes(2_100_000_000), "2.1 GB");
        assert_eq!(bytes(33_614_998), "33.6 MB");
        assert_eq!(bytes(339_315_558), "339.3 MB");
        assert_eq!(bytes(999_949_999), "999.9 MB");
        assert_eq!(bytes(999_950_000), "1 GB");
        assert_eq!(bytes(6_300_000_000), "6.3 GB");
        assert_eq!(bytes(2_000_000_000_000), "2 TB");
    }

    #[test]
    fn extensions_need_a_name_before_the_dot() {
        assert_eq!(extension("IMG_0001.HEIC"), Some("HEIC"));
        assert_eq!(extension("archive.tar.gz"), Some("gz"));
        assert_eq!(extension(".hidden"), None);
        assert_eq!(extension("plain"), None);
        assert_eq!(extension("ends."), None);
    }

    #[test]
    fn types_follow_the_extension() {
        assert_eq!(type_identifier("IMG_0001.HEIC", false), "public.heic");
        assert_eq!(type_identifier("IMG_0001.MOV", false), "com.apple.quicktime-movie");
        assert_eq!(type_identifier("IMG_0001.jpeg", false), "public.jpeg");
        assert_eq!(type_identifier("Folder", true), "public.folder");
        assert_eq!(type_identifier("plain", false), "public.data");
    }
}

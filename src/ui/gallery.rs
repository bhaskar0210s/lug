//! The gallery: the phone's photos and videos, as a grid of pictures or as a
//! list, with one place for each file. A picture that was edited on the
//! phone has two, its original and the edited version, and each says which it
//! is. Items are dragged out of it; what is dropped on it lands in the view
//! that holds it: see `incoming`.

use super::picture::Picture;
use super::promise::Source;
use super::shell::Shell;
use super::{bytes, centred, count, date_text, decorative, is_arrow_key, is_delete_key, named, ns, picture_view, seen_width, select_first, session, thumbs, type_identifier, with_shell, Look};
use lug::gallery::{self, Arrangement, Item, Kind, Listing, Show, Sort, Version};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, sel, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityImageRole, NSAutoresizingMaskOptions, NSCollectionView, NSCollectionViewDataSource,
    NSCollectionViewDelegate, NSCollectionViewDelegateFlowLayout, NSCollectionViewFlowLayout, NSCollectionViewItem, NSCollectionViewLayout,
    NSCollectionViewScrollPosition, NSColor, NSColorSpace, NSControl, NSControlTextEditingDelegate, NSDragOperation, NSDraggingSession, NSEvent, NSFont,
    NSFontWeightRegular, NSFontWeightSemibold, NSImage, NSImageView, NSIndexPathNSCollectionViewAdditions, NSLineBreakMode, NSMenu,
    NSMenuDelegate, NSPasteboardWriting, NSResponder, NSScrollView, NSTableCellView, NSTableColumn, NSTableRowView, NSTableView,
    NSTableViewColumnAutoresizingStyle, NSTableViewDataSource, NSTableViewDelegate, NSTextAlignment, NSTextField,
    NSUserInterfaceItemIdentification, NSView, NSViewFrameDidChangeNotification,
};
use objc2_foundation::{
    NSArray, NSBundle, NSEdgeInsets, NSIndexPath, NSIndexSet, NSInteger, NSMutableIndexSet, NSNotFound, NSNotification, NSNotificationCenter,
    NSObject, NSObjectProtocol, NSPoint, NSRect, NSSet, NSSize, NSSortDescriptor, NSString, NSUserDefaults,
};
use objc2_quartz_core::kCAGravityResizeAspectFill;
use std::cell::{Cell as StdCell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The side of one cell, in points.
pub const CELL: f64 = 128.0;
/// How far the picture sits inside its cell, leaving room for the selection ring.
const INSET: f64 = 5.0;
/// The space between cells; the pictures themselves are further apart by twice the inset.
const GAP: f64 = 2.0;
/// The least space left and right of the grid.
const MARGIN: f64 = 12.0;
/// The side of the picture in a cell, in points.
pub const PICTURE: f64 = CELL - 2.0 * INSET;
/// Decoded pictures kept at least; past this, and past twice what is on
/// screen, the ones scrolled out of view are let go.
const FEWEST_PICTURES: usize = 64;
/// The height of a row of the list, and the side of the small picture in it.
const ROW: f64 = 26.0;
const THUMB: f64 = 20.0;
/// The list's columns.
const NAME: &str = "name";
const SIZE: &str = "size";
const DATE: &str = "date";

#[derive(Default)]
pub struct CellIvars {
    picture: OnceCell<Retained<NSView>>,
    /// The length of a video, at the bottom right.
    badge: OnceCell<Retained<NSTextField>>,
    /// Which of two versions of a picture it is, at the bottom left.
    version: OnceCell<Retained<NSTextField>>,
    live: OnceCell<Retained<NSImageView>>,
}

define_class!(
    /// One cell of the grid.
    #[unsafe(super(NSCollectionViewItem))]
    #[thread_kind = MainThreadOnly]
    #[name = "LugCell"]
    #[ivars = CellIvars]
    pub struct Cell;

    impl Cell {
        #[unsafe(method_id(initWithNibName:bundle:))]
        fn init_with_nib(this: Allocated<Self>, name: Option<&NSString>, bundle: Option<&NSBundle>) -> Retained<Self> {
            let this = this.set_ivars(CellIvars::default());
            // SAFETY: this is the designated initializer of the superclass.
            unsafe { msg_send![super(this), initWithNibName: name, bundle: bundle] }
        }

        #[unsafe(method(loadView))]
        fn load_view(&self) {
            let mtm = self.mtm();
            let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(CELL, CELL));
            let root = NSView::initWithFrame(NSView::alloc(mtm), frame);
            root.setWantsLayer(true);
            if let Some(layer) = root.layer() {
                layer.setCornerRadius(9.0);
            }

            let inner = NSRect::new(NSPoint::new(INSET, INSET), NSSize::new(CELL - 2.0 * INSET, CELL - 2.0 * INSET));
            let picture = NSView::initWithFrame(NSView::alloc(mtm), inner);
            picture.setWantsLayer(true);
            picture.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
            if let Some(layer) = picture.layer() {
                layer.setCornerRadius(5.0);
                layer.setMasksToBounds(true);
                // SAFETY: the gravity is a constant string exported by QuartzCore.
                layer.setContentsGravity(unsafe { kCAGravityResizeAspectFill });
                layer.setBackgroundColor(Some(&grey(0.5, 0.16).CGColor()));
            }
            root.addSubview(&picture);

            let badge = mark(mtm);
            root.addSubview(&badge);
            let version = mark(mtm);
            root.addSubview(&version);

            let symbol = NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("livephoto"), None);
            let live = picture_view(mtm, NSRect::new(NSPoint::new(INSET + 5.0, CELL - INSET - 21.0), NSSize::new(16.0, 16.0)));
            live.setImage(symbol.as_deref());
            live.setContentTintColor(Some(&grey(1.0, 1.0)));
            live.setHidden(true);
            // What the marks say is part of the cell's own label.
            decorative(&live);
            root.setAccessibilityElement(true);
            // SAFETY: the role is a constant string exported by AppKit.
            root.setAccessibilityRole(Some(unsafe { NSAccessibilityImageRole }));
            root.addSubview(&live);

            self.setView(&root);
            let ivars = self.ivars();
            let _ = ivars.picture.set(picture);
            let _ = ivars.badge.set(badge);
            let _ = ivars.version.set(version);
            let _ = ivars.live.set(live);
        }

        #[unsafe(method(setSelected:))]
        fn set_selected(&self, selected: bool) {
            // SAFETY: forwards the same message to the superclass.
            let _: () = unsafe { msg_send![super(self), setSelected: selected] };
            self.show_ring(selected);
        }

        #[unsafe(method(prepareForReuse))]
        fn prepare_for_reuse(&self) {
            // SAFETY: forwards the same message to the superclass.
            let _: () = unsafe { msg_send![super(self), prepareForReuse] };
            self.show_picture(None);
            self.show_ring(false);
        }
    }
);

/// A grey in sRGB, the colour space of everything else the window draws.
/// A grey from the grey colour space would be one more space for the system
/// to build conversion tables for.
fn grey(white: f64, alpha: f64) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(white, white, white, alpha)
}

/// A few pale letters on a dark ground, to lie on a picture. Hidden until there is something to say.
fn mark(mtm: MainThreadMarker) -> Retained<NSTextField> {
    let mark = NSTextField::labelWithString(&ns(""), mtm);
    // SAFETY: the weight is a constant exported by AppKit.
    mark.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(10.5, unsafe { NSFontWeightSemibold })));
    mark.setTextColor(Some(&grey(1.0, 1.0)));
    mark.setAlignment(NSTextAlignment::Center);
    mark.setDrawsBackground(true);
    mark.setBackgroundColor(Some(&grey(0.0, 0.55)));
    mark.setWantsLayer(true);
    if let Some(layer) = mark.layer() {
        layer.setCornerRadius(4.0);
        layer.setMasksToBounds(true);
    }
    mark.setHidden(true);
    decorative(&mark);
    mark
}

/// Makes a mark say `text`, in the lower right corner of the picture or in the lower left one.
fn set_mark(mark: Option<&Retained<NSTextField>>, text: Option<&str>, right: bool) {
    let Some(mark) = mark else { return };
    mark.setHidden(text.is_none());
    let Some(text) = text else { return };
    mark.setStringValue(&ns(text));
    mark.sizeToFit();
    let width = mark.frame().size.width + 6.0;
    let x = if right { CELL - INSET - 5.0 - width } else { INSET + 5.0 };
    mark.setFrame(NSRect::new(NSPoint::new(x, INSET + 5.0), NSSize::new(width, 16.0)));
}

/// The space left and right of the grid in a view of `width`, so that as
/// many cells as fit sit in the middle.
fn side_margin(width: f64) -> f64 {
    centred(width, CELL, GAP, MARGIN)
}

/// `0:07`, `12:34` or `1:02:03`.
fn clock(seconds: f64) -> String {
    let total = seconds.round().max(0.0) as u64;
    let (h, m, s) = (total / 3600, total / 60 % 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// A length of time in words, for VoiceOver: `7 seconds`, `1 minute 41 seconds`, `1 hour 2 minutes`.
fn spoken(seconds: f64) -> String {
    let total = seconds.round().max(0.0) as u64;
    let part = |n: u64, unit: &str| match n {
        0 => None,
        1 => Some(format!("1 {unit}")),
        n => Some(format!("{n} {unit}s")),
    };
    let parts: Vec<String> = [part(total / 3600, "hour"), part(total / 60 % 60, "minute"), part(total % 60, "second")].into_iter().flatten().collect();
    if parts.is_empty() {
        "0 seconds".to_string()
    } else {
        parts.join(" ")
    }
}

fn kind_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Photo => "Photo",
        Kind::Video => "Video",
        Kind::Live => "Live Photo",
    }
}

/// What is said of an item of which there is another version.
fn version_word(version: Version) -> Option<&'static str> {
    match version {
        Version::Only => None,
        Version::Original => Some("Original"),
        Version::Edited => Some("Edited"),
    }
}

/// The name an item is shown by. A Live Photo is two files, and both are
/// named: `IMG_0001.HEIC + MOV`.
fn shown_name(item: &Item) -> String {
    let others = item.files.iter().skip(1).map(|file| match file.name.rsplit_once('.') {
        Some((_, extension)) => format!(" + {extension}"),
        None => format!(" + {}", file.name),
    });
    std::iter::once(item.name.clone()).chain(others).collect()
}

/// What VoiceOver says for an item: `Video IMG_0001.MOV, original, 1 minute 41 seconds`.
fn spoken_name(item: &Item) -> String {
    let mut said = format!("{} {}", kind_word(item.kind), item.name);
    if let Some(version) = version_word(item.version) {
        said.push_str(&format!(", {}", version.to_lowercase()));
    }
    if item.kind == Kind::Video && item.duration > 0.0 {
        said.push_str(&format!(", {}", spoken(item.duration)));
    }
    if item.hidden {
        said.push_str(", hidden");
    }
    said
}

/// What a picture's tip says under its name: `Video, edited on the iPhone, 510.9 MB`.
fn about(item: &Item) -> String {
    let version = match item.version {
        Version::Only => "",
        Version::Original => ", the original",
        Version::Edited => ", edited on the iPhone",
    };
    let hidden = if item.hidden { ", hidden" } else { "" };
    format!("{}{version}{hidden}, {}", kind_word(item.kind), bytes(item.size()))
}

/// Says at the end of a row's name which of two versions of a picture it is,
/// and gives the name what room is left.
fn show_version(cell: &NSView, name: &NSTextField, version: Version) {
    let Some(label) = cell.subviews().lastObject().and_then(|view| view.downcast::<NSTextField>().ok()) else { return };
    let word = version_word(version);
    label.setHidden(word.is_none());
    let width = cell.bounds().size.width;
    let mut taken = 0.0;
    if let Some(word) = word {
        label.setStringValue(&ns(word));
        label.sizeToFit();
        let wide = label.frame().size.width;
        label.setFrame(NSRect::new(NSPoint::new(width - wide - 2.0, (ROW - 14.0) / 2.0), NSSize::new(wide, 14.0)));
        taken = wide + 10.0;
    }
    let mut frame = name.frame();
    frame.size.width = (width - frame.origin.x - taken).max(0.0);
    name.setFrame(frame);
}

/// Puts a picture, or none, in the small square at the start of a row of the list.
fn show_thumb(cell: &NSView, picture: Option<&Picture>) {
    let Some(layer) = cell.subviews().firstObject().and_then(|thumb| thumb.layer()) else { return };
    // SAFETY: a CGImage is one of the kinds of object a layer shows.
    unsafe { layer.setContents(picture.map(Picture::object)) };
}

impl Cell {
    fn show_ring(&self, selected: bool) {
        let Some(layer) = self.view().layer() else { return };
        layer.setBorderWidth(if selected { 3.0 } else { 0.0 });
        let accent = NSColor::controlAccentColor();
        let accent = accent.colorUsingColorSpace(&NSColorSpace::sRGBColorSpace()).unwrap_or(accent);
        layer.setBorderColor(if selected { Some(accent.CGColor()) } else { None }.as_deref());
    }

    fn show_picture(&self, picture: Option<&Picture>) {
        let Some(layer) = self.ivars().picture.get().and_then(|view| view.layer()) else { return };
        // SAFETY: a CGImage is one of the kinds of object a layer shows.
        unsafe { layer.setContents(picture.map(Picture::object)) };
    }

    /// Makes the cell show `item`.
    fn show(&self, item: &Item, picture: Option<&Picture>) {
        let view = self.view();
        view.setToolTip(Some(&ns(&format!("{}\n{}", shown_name(item), named(&about(item))))));
        view.setAccessibilityLabel(Some(&ns(&spoken_name(item))));
        let ivars = self.ivars();
        let length = (item.kind == Kind::Video).then(|| if item.duration > 0.0 { clock(item.duration) } else { "Video".to_string() });
        set_mark(ivars.badge.get(), length.as_deref(), true);
        set_mark(ivars.version.get(), version_word(item.version), false);
        if let Some(live) = ivars.live.get() {
            live.setHidden(item.kind != Kind::Live);
        }
        self.show_picture(picture);
        self.show_ring(self.isSelected());
    }
}

define_class!(
    /// The grid. A click with the secondary button selects what is under the
    /// pointer before the menu opens, so that the menu is about what was
    /// clicked; and the Delete key asks to delete what is selected.
    #[unsafe(super(NSCollectionView, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LugGrid"]
    struct Grid;

    unsafe impl NSObjectProtocol for Grid {}

    impl Grid {
        #[unsafe(method_id(menuForEvent:))]
        fn menu_for(&self, event: &NSEvent) -> Option<Retained<NSMenu>> {
            self.menu_at(event)
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            if is_delete_key(event) {
                with_shell(Shell::delete_selection);
            } else if is_arrow_key(event) && self.selectionIndexPaths().is_empty() {
                select_first(self);
            } else {
                // SAFETY: the superclass handles every other key, as it would without this class.
                let _: () = unsafe { msg_send![super(self), keyDown: event] };
            }
        }
    }
);

impl Grid {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<NSCollectionView> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: `initWithFrame:` is the designated initializer of the superclass.
        let this: Retained<Grid> = unsafe { msg_send![super(this), initWithFrame: frame] };
        Retained::into_super(this)
    }

    fn menu_at(&self, event: &NSEvent) -> Option<Retained<NSMenu>> {
        let point = self.convertPoint_fromView(event.locationInWindow(), None);
        // No menu between the pictures: there is nothing there to act on.
        let path = self.indexPathForItemAtPoint(point)?;
        if !self.selectionIndexPaths().containsObject(&path) {
            self.setSelectionIndexPaths(&NSSet::from_retained_slice(&[path]));
            with_shell(|shell| {
                shell.status.clear_note();
                shell.describe();
            });
        }
        self.menu()
    }
}

define_class!(
    /// The list. The Delete key asks to delete what is selected.
    #[unsafe(super(NSTableView, NSControl, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LugRows"]
    struct Rows;

    unsafe impl NSObjectProtocol for Rows {}

    impl Rows {
        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            if is_delete_key(event) {
                with_shell(Shell::delete_selection);
            } else {
                // SAFETY: the superclass handles every other key, as it would without this class.
                let _: () = unsafe { msg_send![super(self), keyDown: event] };
            }
        }
    }
);

impl Rows {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<NSTableView> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: `initWithFrame:` is the designated initializer of the superclass.
        let this: Retained<Rows> = unsafe { msg_send![super(this), initWithFrame: frame] };
        Retained::into_super(this)
    }
}

/// The word an order is remembered by, and the key of its column in the list.
fn sort_word(sort: Sort) -> &'static str {
    match sort {
        Sort::Date => "date",
        Sort::Name => "name",
        Sort::Size => "size",
    }
}

/// What the list's header shows for an order and its direction.
fn descriptor(sort: Sort, ascending: bool) -> Retained<NSSortDescriptor> {
    NSSortDescriptor::sortDescriptorWithKey_ascending(Some(&ns(sort_word(sort))), ascending)
}

/// The gallery as it was read from the phone, and the part of it on show.
#[derive(Default)]
struct Shown {
    all: Arc<Vec<Item>>,
    /// The places in `all` of the items on show, in the order they are shown in.
    order: Vec<usize>,
    /// How many are left out only because they are in the Hidden album.
    concealed: usize,
}

impl Shown {
    fn len(&self) -> usize {
        self.order.len()
    }

    /// The item at a place in the grid.
    fn get(&self, index: usize) -> Option<&Item> {
        self.all.get(*self.order.get(index)?)
    }
}

/// `3 items`, `1 photo`, `12 videos`: what the grid holds, by what it is set to show.
fn count_text(show: Show, n: usize) -> String {
    let (one, many) = match show {
        Show::All => ("item", "items"),
        Show::Photos => ("photo", "photos"),
        Show::Videos => ("video", "videos"),
    };
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{} {many}", count(n))
    }
}

/// The count, and what is not in it: nothing on the phone is passed over without a word.
fn whole_count(shown: String, concealed: usize, elsewhere: usize, is_plain: bool) -> String {
    let mut text = shown;
    if concealed > 0 {
        text.push_str(&format!(", {} hidden", count(concealed)));
    }
    if elsewhere > 0 {
        text.push_str(&format!(", {} only in iCloud", count(elsewhere)));
    }
    if is_plain {
        text.push_str(". This iPhone's photo library could not be read: hidden and deleted photos may be among them");
    }
    text
}

/// What pictures are called when it is asked whether to delete them, and
/// when they are gone: `“IMG_0001.HEIC”`, `3 photos`, `2 videos`, `5 items`.
/// `items` holds every version of each of them, which go together, and the
/// words say so.
pub fn what(items: &[Item]) -> String {
    let mut pictures: HashMap<(&str, &str), bool> = HashMap::new();
    for item in items {
        *pictures.entry(item.family()).or_default() |= item.kind == Kind::Video;
    }
    let edited = items.iter().any(|item| item.version == Version::Edited);
    if pictures.len() == 1 {
        let main = items.iter().find(|item| item.version != Version::Edited).or(items.first()).map_or("", |item| &item.name);
        let rest = match items {
            [_] => "",
            [_, _] if edited => " and its edited version",
            _ => " and its other versions",
        };
        return format!("“{main}”{rest}");
    }
    let videos = pictures.values().filter(|&&is_video| is_video).count();
    let noun = match videos {
        0 => "photos",
        n if n == pictures.len() => "videos",
        _ => "items",
    };
    let rest = match (edited, items.len() > pictures.len()) {
        (true, _) => " with their originals and edited versions",
        (false, true) => " with all their versions",
        (false, false) => "",
    };
    format!("{} {noun}{rest}", count(pictures.len()))
}

/// The folder and the name of the picture an item is a version of.
pub type Family = (String, String);

pub fn family(item: &Item) -> Family {
    let (folder, stem) = item.family();
    (folder.to_string(), stem.to_string())
}

/// The numbers the menu items that arrange the gallery carry as their tags.
pub mod choice {
    pub const ALL: isize = 1;
    pub const PHOTOS: isize = 2;
    pub const VIDEOS: isize = 3;
    pub const DATE: isize = 11;
    pub const NAME: isize = 12;
    pub const SIZE: isize = 13;
    /// The direction the order starts in: newest, A, largest first.
    pub const FORWARD: isize = 21;
    pub const REVERSED: isize = 22;
    /// Also what is in the Hidden album, or not.
    pub const HIDDEN: isize = 31;
}

/// The arrangement after the menu item with `tag` was chosen.
pub fn chosen(tag: isize, now: Arrangement) -> Arrangement {
    let show = |show| Arrangement { show, ..now };
    // A new order starts in its own direction; the same order keeps the one it has.
    let sort = |sort: Sort| if sort == now.sort { now } else { Arrangement { sort, ascending: sort.starts_ascending(), ..now } };
    match tag {
        choice::ALL => show(Show::All),
        choice::PHOTOS => show(Show::Photos),
        choice::VIDEOS => show(Show::Videos),
        choice::DATE => sort(Sort::Date),
        choice::NAME => sort(Sort::Name),
        choice::SIZE => sort(Sort::Size),
        choice::FORWARD => Arrangement { ascending: now.sort.starts_ascending(), ..now },
        choice::REVERSED => Arrangement { ascending: !now.sort.starts_ascending(), ..now },
        choice::HIDDEN => Arrangement { hidden: !now.hidden, ..now },
        _ => now,
    }
}

/// Whether the menu item with `tag` is ticked under `arrangement`.
pub fn is_chosen(tag: isize, arrangement: Arrangement) -> bool {
    let forward = arrangement.ascending == arrangement.sort.starts_ascending();
    match tag {
        choice::ALL => arrangement.show == Show::All,
        choice::PHOTOS => arrangement.show == Show::Photos,
        choice::VIDEOS => arrangement.show == Show::Videos,
        choice::DATE => arrangement.sort == Sort::Date,
        choice::NAME => arrangement.sort == Sort::Name,
        choice::SIZE => arrangement.sort == Sort::Size,
        choice::FORWARD => forward,
        choice::REVERSED => !forward,
        choice::HIDDEN => arrangement.hidden,
        _ => false,
    }
}

/// What the menu item with `tag` is called under `arrangement`, if that
/// depends on it: the two directions are named after the order.
pub fn title_for(tag: isize, arrangement: Arrangement) -> Option<&'static str> {
    match tag {
        choice::FORWARD => Some(direction_title(arrangement.sort, false)),
        choice::REVERSED => Some(direction_title(arrangement.sort, true)),
        _ => None,
    }
}

/// What the two directions of an order are called in the menu: the one
/// the order starts in, and the other one.
pub fn direction_title(sort: Sort, reversed: bool) -> &'static str {
    match (sort, reversed) {
        (Sort::Date, false) => "Newest First",
        (Sort::Date, true) => "Oldest First",
        (Sort::Name, false) => "A to Z",
        (Sort::Name, true) => "Z to A",
        (Sort::Size, false) => "Largest First",
        (Sort::Size, true) => "Smallest First",
    }
}

const SHOW_KEY: &str = "GalleryShow";
const SORT_KEY: &str = "GallerySort";
const ASCENDING_KEY: &str = "GalleryAscending";

/// The words an arrangement is remembered by between launches.
fn words(arrangement: Arrangement) -> (&'static str, &'static str) {
    let show = match arrangement.show {
        Show::All => "all",
        Show::Photos => "photos",
        Show::Videos => "videos",
    };
    (show, sort_word(arrangement.sort))
}

/// The arrangement remembered as these words; anything else is the usual one.
/// That hidden items were shown is not remembered: each launch starts without them.
fn from_words(show: Option<&str>, sort: Option<&str>, ascending: Option<bool>) -> Arrangement {
    let usual = Arrangement::default();
    let show = match show {
        Some("photos") => Show::Photos,
        Some("videos") => Show::Videos,
        _ => usual.show,
    };
    let sort = match sort {
        Some("name") => Sort::Name,
        Some("size") => Sort::Size,
        _ => usual.sort,
    };
    Arrangement { show, sort, ascending: ascending.unwrap_or(sort.starts_ascending()), hidden: false }
}

fn remembered() -> Arrangement {
    let defaults = NSUserDefaults::standardUserDefaults();
    let word = |key: &str| defaults.stringForKey(&ns(key)).map(|word| word.to_string());
    let ascending = defaults.objectForKey(&ns(ASCENDING_KEY)).map(|_| defaults.boolForKey(&ns(ASCENDING_KEY)));
    from_words(word(SHOW_KEY).as_deref(), word(SORT_KEY).as_deref(), ascending)
}

fn remember(arrangement: Arrangement) {
    let defaults = NSUserDefaults::standardUserDefaults();
    let (show, sort) = words(arrangement);
    // SAFETY: the values are strings, which the defaults can store.
    unsafe {
        defaults.setObject_forKey(Some(&ns(show)), &ns(SHOW_KEY));
        defaults.setObject_forKey(Some(&ns(sort)), &ns(SORT_KEY));
    }
    defaults.setBool_forKey(arrangement.ascending, &ns(ASCENDING_KEY));
}

pub struct Ivars {
    shown: RefCell<Arc<Shown>>,
    arrangement: StdCell<Arrangement>,
    generation: StdCell<u64>,
    grid: OnceCell<Retained<NSCollectionView>>,
    /// The list, once it was asked for.
    table: OnceCell<Retained<NSTableView>>,
    look: StdCell<Look>,
    /// Set while the selection is put back after a reload: nothing new was chosen.
    quiet: StdCell<bool>,
    /// The width the insets were last worked out for.
    width: StdCell<f64>,
    pictures: RefCell<HashMap<usize, Picture>>,
    /// Asked for and not yet arrived.
    asked: RefCell<HashSet<usize>>,
    /// Items the phone has no picture for.
    blank: RefCell<HashSet<usize>>,
    /// How many photos and videos are not on the phone but in iCloud.
    elsewhere: StdCell<usize>,
    /// Whether the phone's photo library could not be read.
    is_plain: StdCell<bool>,
}

define_class!(
    /// Feeds the grid and starts its drags.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LugGallery"]
    #[ivars = Ivars]
    pub struct Controller;

    unsafe impl NSObjectProtocol for Controller {}

    unsafe impl NSCollectionViewDataSource for Controller {
        #[unsafe(method(collectionView:numberOfItemsInSection:))]
        fn count(&self, _view: &NSCollectionView, _section: NSInteger) -> NSInteger {
            self.ivars().shown.borrow().len() as NSInteger
        }

        #[unsafe(method_id(collectionView:itemForRepresentedObjectAtIndexPath:))]
        fn item(&self, view: &NSCollectionView, index_path: &NSIndexPath) -> Retained<NSCollectionViewItem> {
            self.cell_for(view, index_path)
        }
    }

    unsafe impl NSCollectionViewDelegateFlowLayout for Controller {
        /// Centres the grid: what a row cannot use for one more cell is split between its two sides.
        #[unsafe(method(collectionView:layout:insetForSectionAtIndex:))]
        fn inset(&self, view: &NSCollectionView, _layout: &NSCollectionViewLayout, _section: NSInteger) -> NSEdgeInsets {
            let side = side_margin(seen_width(view));
            NSEdgeInsets { top: MARGIN, left: side, bottom: MARGIN, right: side }
        }
    }

    impl Controller {
        /// The grid was resized. The layout asks for the insets only when it
        /// is told that it is out of date, which a new width makes it.
        #[unsafe(method(gridResized:))]
        fn grid_resized(&self, _notification: &NSNotification) {
            let Some(view) = self.ivars().grid.get() else { return };
            let width = seen_width(view);
            if self.ivars().width.replace(width) != width {
                if let Some(layout) = view.collectionViewLayout() {
                    layout.invalidateLayout();
                }
            }
        }
    }

    unsafe impl NSCollectionViewDelegate for Controller {
        #[unsafe(method_id(collectionView:pasteboardWriterForItemAtIndexPath:))]
        fn writer(&self, _view: &NSCollectionView, index_path: &NSIndexPath) -> Option<Retained<ProtocolObject<dyn NSPasteboardWriting>>> {
            self.writer_for(index_path.item() as usize)
        }

        #[unsafe(method(collectionView:draggingSession:willBeginAtPoint:forItemsAtIndexPaths:))]
        fn drag_begins(&self, _view: &NSCollectionView, _session: &NSDraggingSession, _at: NSPoint, _paths: &NSSet<NSIndexPath>) {
            with_shell(|shell| shell.promises.drag_began());
        }

        #[unsafe(method(collectionView:didEndDisplayingItem:forRepresentedObjectAtIndexPath:))]
        fn left_the_screen(&self, _view: &NSCollectionView, _item: &NSCollectionViewItem, index_path: &NSIndexPath) {
            // A picture nobody is looking at any more need not be fetched.
            let index = index_path.item() as usize;
            if self.ivars().asked.borrow_mut().remove(&index) {
                thumbs::forget(self.ivars().generation.get(), index);
            }
        }

        #[unsafe(method(collectionView:didSelectItemsAtIndexPaths:))]
        fn selected(&self, _view: &NSCollectionView, _paths: &NSSet<NSIndexPath>) {
            self.selection_changed();
        }

        #[unsafe(method(collectionView:didDeselectItemsAtIndexPaths:))]
        fn deselected(&self, _view: &NSCollectionView, _paths: &NSSet<NSIndexPath>) {
            self.selection_changed();
        }
    }

    unsafe impl NSTableViewDataSource for Controller {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn rows(&self, _table: &NSTableView) -> NSInteger {
            self.ivars().shown.borrow().len() as NSInteger
        }

        #[unsafe(method_id(tableView:pasteboardWriterForRow:))]
        fn row_writer(&self, _table: &NSTableView, row: NSInteger) -> Option<Retained<ProtocolObject<dyn NSPasteboardWriting>>> {
            self.writer_for(row as usize)
        }

        #[unsafe(method(tableView:draggingSession:willBeginAtPoint:forRowIndexes:))]
        fn row_drag_begins(&self, _table: &NSTableView, _session: &NSDraggingSession, _at: NSPoint, _rows: &NSIndexSet) {
            with_shell(|shell| shell.promises.drag_began());
        }

        /// A click on a column's heading orders the gallery by it; another one turns the order round.
        #[unsafe(method(tableView:sortDescriptorsDidChange:))]
        fn heading_clicked(&self, table: &NSTableView, _old: &NSArray<NSSortDescriptor>) {
            self.order_by_heading(table);
        }
    }

    unsafe impl NSControlTextEditingDelegate for Controller {}

    unsafe impl NSTableViewDelegate for Controller {
        #[unsafe(method_id(tableView:viewForTableColumn:row:))]
        fn row_view(&self, table: &NSTableView, column: Option<&NSTableColumn>, row: NSInteger) -> Option<Retained<NSView>> {
            self.row_cell(table, column, row)
        }

        #[unsafe(method(tableViewSelectionDidChange:))]
        fn rows_selected(&self, _notification: &NSNotification) {
            self.selection_changed();
        }

        #[unsafe(method(tableView:didRemoveRowView:forRow:))]
        fn row_left_the_screen(&self, _table: &NSTableView, _view: &NSTableRowView, row: NSInteger) {
            // A picture nobody is looking at any more need not be fetched.
            if row >= 0 && self.ivars().asked.borrow_mut().remove(&(row as usize)) {
                thumbs::forget(self.ivars().generation.get(), row as usize);
            }
        }
    }

    unsafe impl NSMenuDelegate for Controller {
        /// In the list, a click with the secondary button selects the row under
        /// the pointer before the menu opens. The grid does the same itself.
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_opens(&self, _menu: &NSMenu) {
            self.select_clicked_row();
        }
    }
);

const IDENTIFIER: &str = "cell";

impl Controller {
    fn new(mtm: MainThreadMarker) -> Retained<Controller> {
        let this = Self::alloc(mtm).set_ivars(Ivars {
            shown: RefCell::new(Arc::new(Shown::default())),
            arrangement: StdCell::new(remembered()),
            generation: StdCell::new(0),
            grid: OnceCell::new(),
            table: OnceCell::new(),
            look: StdCell::new(Look::Icons),
            quiet: StdCell::new(false),
            width: StdCell::new(0.0),
            pictures: RefCell::new(HashMap::new()),
            asked: RefCell::new(HashSet::new()),
            blank: RefCell::new(HashSet::new()),
            elsewhere: StdCell::new(0),
            is_plain: StdCell::new(false),
        });
        // SAFETY: NSObject's `init` is the designated initializer of the superclass.
        unsafe { msg_send![super(this), init] }
    }

    fn cell_for(&self, view: &NSCollectionView, index_path: &NSIndexPath) -> Retained<NSCollectionViewItem> {
        let made = view.makeItemWithIdentifier_forIndexPath(&ns(IDENTIFIER), index_path);
        let cell = match made.downcast::<Cell>() {
            Ok(cell) => cell,
            Err(other) => return other,
        };
        let index = index_path.item() as usize;
        let shown = self.ivars().shown.borrow().clone();
        if let Some(item) = shown.get(index) {
            cell.show(item, self.ivars().pictures.borrow().get(&index));
            self.ask(index, item);
        }
        Retained::into_super(cell)
    }

    /// The object a drag of an item carries.
    fn writer_for(&self, index: usize) -> Option<Retained<ProtocolObject<dyn NSPasteboardWriting>>> {
        let shown = self.ivars().shown.borrow().clone();
        let item = shown.get(index)?;
        let provider = with_shell(|shell| {
            shell.promises.provider(&item.name, &type_identifier(&item.name, false), Source::Gallery(item.files.clone()), item.size(), item.files.len() as u64)
        })?;
        Some(ProtocolObject::from_retained(provider))
    }

    /// Asks for the picture of an item, unless it is here, on its way, or known not to exist.
    fn ask(&self, index: usize, item: &Item) {
        let ivars = self.ivars();
        if ivars.pictures.borrow().contains_key(&index) || ivars.blank.borrow().contains(&index) {
            return;
        }
        if ivars.asked.borrow_mut().insert(index) {
            thumbs::want(ivars.generation.get(), index, &item.thumbnail());
        }
    }

    fn selection_changed(&self) {
        let quiet = self.ivars().quiet.get();
        with_shell(|shell| {
            if !quiet {
                shell.status.clear_note();
            }
            shell.describe();
        });
    }

    fn select_clicked_row(&self) {
        let ivars = self.ivars();
        let Some(table) = ivars.table.get().filter(|_| ivars.look.get() == Look::List) else { return };
        let row = table.clickedRow();
        if row >= 0 && !table.isRowSelected(row) {
            table.selectRowIndexes_byExtendingSelection(&NSIndexSet::indexSetWithIndex(row as usize), false);
        }
    }

    fn order_by_heading(&self, table: &NSTableView) {
        let Some(first) = table.sortDescriptors().firstObject() else { return };
        let sort = match first.key().map(|key| key.to_string()).as_deref() {
            Some("name") => Sort::Name,
            Some("size") => Sort::Size,
            Some("date") => Sort::Date,
            _ => return,
        };
        let now = self.ivars().arrangement.get();
        let wanted = Arrangement { sort, ascending: first.ascending(), ..now };
        if wanted != now {
            with_shell(|shell| shell.arrange_to(wanted));
        }
    }

    /// The view for one column of one row of the list.
    fn row_cell(&self, table: &NSTableView, column: Option<&NSTableColumn>, row: NSInteger) -> Option<Retained<NSView>> {
        let column = column?.identifier().to_string();
        let index = usize::try_from(row).ok()?;
        let shown = self.ivars().shown.borrow().clone();
        let item = shown.get(index)?;
        let cell = self.table_cell(table, &column);
        // SAFETY: the cell's text field is the one `table_cell` gave it.
        let text = unsafe { cell.textField() }?;
        match column.as_str() {
            NAME => {
                text.setStringValue(&ns(&shown_name(item)));
                text.setAccessibilityLabel(Some(&ns(&spoken_name(item))));
                show_version(&cell, &text, item.version);
                show_thumb(&cell, self.ivars().pictures.borrow().get(&index));
                self.ask(index, item);
            }
            SIZE => text.setStringValue(&ns(&bytes(item.size()))),
            _ => text.setStringValue(&ns(&date_text(item.taken))),
        }
        Some(Retained::into_super(cell))
    }

    fn table_cell(&self, table: &NSTableView, identifier: &str) -> Retained<NSTableCellView> {
        let mtm = self.mtm();
        let key = ns(identifier);
        // SAFETY: no owner is passed, so no outlets are connected.
        let reused = unsafe { table.makeViewWithIdentifier_owner(&key, None) };
        if let Some(cell) = reused.and_then(|view| view.downcast::<NSTableCellView>().ok()) {
            return cell;
        }
        let middle = NSAutoresizingMaskOptions::ViewMinYMargin | NSAutoresizingMaskOptions::ViewMaxYMargin;
        let cell = NSTableCellView::initWithFrame(NSTableCellView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(200.0, ROW)));
        cell.setIdentifier(Some(&key));
        let mut left = 0.0;
        if identifier == NAME {
            // The small picture is the cell's first subview: `show_thumb` finds it there.
            let thumb = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::new(1.0, (ROW - THUMB) / 2.0), NSSize::new(THUMB, THUMB)));
            thumb.setWantsLayer(true);
            thumb.setAutoresizingMask(middle);
            if let Some(layer) = thumb.layer() {
                layer.setCornerRadius(3.0);
                layer.setMasksToBounds(true);
                // SAFETY: the gravity is a constant string exported by QuartzCore.
                layer.setContentsGravity(unsafe { kCAGravityResizeAspectFill });
                layer.setBackgroundColor(Some(&grey(0.5, 0.16).CGColor()));
            }
            cell.addSubview(&thumb);
            left = THUMB + 8.0;
        }
        let text = NSTextField::labelWithString(&ns(""), mtm);
        text.setFrame(NSRect::new(NSPoint::new(left, (ROW - 16.0) / 2.0), NSSize::new(200.0 - left, 16.0)));
        text.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | middle);
        if identifier == NAME {
            text.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
        } else {
            text.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            text.setTextColor(Some(&NSColor::secondaryLabelColor()));
            // SAFETY: the weight is a constant exported by AppKit.
            text.setFont(Some(&NSFont::monospacedDigitSystemFontOfSize_weight(NSFont::systemFontSize(), unsafe { NSFontWeightRegular })));
        }
        if identifier == SIZE {
            text.setAlignment(NSTextAlignment::Right);
        }
        cell.addSubview(&text);
        // SAFETY: the text field is a subview of the cell.
        unsafe { cell.setTextField(Some(&text)) };
        if identifier == NAME {
            // The label for the version is the cell's last subview: `show_version` finds it there.
            let version = NSTextField::labelWithString(&ns(""), mtm);
            version.setFont(Some(&NSFont::systemFontOfSize(NSFont::smallSystemFontSize())));
            version.setTextColor(Some(&NSColor::secondaryLabelColor()));
            version.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin | middle);
            version.setHidden(true);
            decorative(&version);
            cell.addSubview(&version);
        }
        cell
    }
}

/// The gallery as the window holds it.
pub struct Gallery {
    /// Holds the grid and, once it was asked for, the list.
    pub view: Retained<NSView>,
    scroll: Retained<NSScrollView>,
    grid: Retained<NSCollectionView>,
    /// The list's scroll view, made when the list is first asked for.
    list: OnceCell<Retained<NSScrollView>>,
    controller: Retained<Controller>,
    menu: RefCell<Option<Retained<NSMenu>>>,
    /// `false` until the phone's gallery has been read.
    loaded: StdCell<bool>,
    mtm: MainThreadMarker,
}

impl Gallery {
    pub fn new(mtm: MainThreadMarker, frame: NSRect, look: Look) -> Gallery {
        let layout = NSCollectionViewFlowLayout::new(mtm);
        layout.setItemSize(NSSize::new(CELL, CELL));
        layout.setMinimumInteritemSpacing(GAP);
        layout.setMinimumLineSpacing(GAP);

        let grid = Grid::new(mtm, frame);
        grid.setCollectionViewLayout(Some(&layout));
        grid.setSelectable(true);
        grid.setAllowsMultipleSelection(true);
        grid.setAllowsEmptySelection(true);
        grid.setBackgroundColors(Some(&NSArray::from_slice(&[&*NSColor::clearColor()])));
        grid.setAccessibilityLabel(Some(&ns("Gallery")));
        // SAFETY: `Cell` is a collection view item class, registered under the identifier it is made with.
        unsafe { grid.registerClass_forItemWithIdentifier(Some(Cell::class()), &ns(IDENTIFIER)) };
        grid.setDraggingSourceOperationMask_forLocal(NSDragOperation::Copy, false);
        grid.setDraggingSourceOperationMask_forLocal(NSDragOperation::None, true);

        let controller = Controller::new(mtm);
        let _ = controller.ivars().grid.set(grid.clone());
        grid.setDataSource(Some(ProtocolObject::from_ref(&*controller)));
        grid.setDelegate(Some(ProtocolObject::from_ref(&*controller)));

        let whole = NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable;
        let view = NSView::initWithFrame(NSView::alloc(mtm), frame);
        view.setAutoresizingMask(whole);
        let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), view.bounds());
        scroll.setAutoresizingMask(whole);
        scroll.setHasVerticalScroller(true);
        scroll.setDrawsBackground(false);
        scroll.setDocumentView(Some(&grid));
        view.addSubview(&scroll);
        grid.setPostsFrameChangedNotifications(true);
        // SAFETY: the controller implements the selector and lives as long as the grid; the
        // name is a constant exported by AppKit.
        unsafe {
            NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
                controller.as_ref(),
                sel!(gridResized:),
                Some(NSViewFrameDidChangeNotification),
                Some(grid.as_ref()),
            );
        }
        let gallery = Gallery { view, scroll, grid, list: OnceCell::new(), controller, menu: RefCell::new(None), loaded: StdCell::new(false), mtm };
        gallery.set_look(look);
        gallery
    }

    /// Makes the list, the first time it is asked for.
    fn make_list(&self) {
        if self.list.get().is_some() {
            return;
        }
        let mtm = self.mtm;
        let frame = self.view.bounds();
        let table = Rows::new(mtm, frame);
        let column = |identifier: &str, title: &str, width: f64, least: f64, sort: Sort| {
            let column = NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), &ns(identifier));
            column.setTitle(&ns(title));
            column.setWidth(width);
            column.setMinWidth(least);
            // A click on the heading orders by this column, first in the order's own direction.
            column.setSortDescriptorPrototype(Some(&descriptor(sort, sort.starts_ascending())));
            table.addTableColumn(&column);
            column
        };
        column(NAME, "Name", (frame.size.width - 330.0).max(200.0), 160.0, Sort::Name);
        // The heading sits over the numbers, which line up on the right.
        column(SIZE, "Size", 90.0, 70.0, Sort::Size).headerCell().setAlignment(NSTextAlignment::Right);
        column(DATE, "Date Created", 200.0, 110.0, Sort::Date);
        table.setRowHeight(ROW);
        table.setAllowsMultipleSelection(true);
        table.setAllowsColumnReordering(false);
        // No striped rows: see the list of files.
        table.setColumnAutoresizingStyle(NSTableViewColumnAutoresizingStyle::FirstColumnOnlyAutoresizingStyle);
        table.setDraggingSourceOperationMask_forLocal(NSDragOperation::Copy, false);
        table.setDraggingSourceOperationMask_forLocal(NSDragOperation::None, true);
        table.setAccessibilityLabel(Some(&ns("Gallery")));
        // SAFETY: the controller lives as long as the list: both are held by `Gallery`.
        unsafe {
            table.setDataSource(Some(ProtocolObject::from_ref(&*self.controller)));
            table.setDelegate(Some(ProtocolObject::from_ref(&*self.controller)));
        }
        if let Some(menu) = self.menu.borrow().as_ref() {
            // SAFETY: the menu's items go to the app delegate, which lives as long as the app.
            unsafe { table.setMenu(Some(menu)) };
        }
        let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), frame);
        scroll.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        scroll.setHasVerticalScroller(true);
        scroll.setDocumentView(Some(&table));
        // The name column takes whatever width the other two leave.
        table.sizeToFit();
        scroll.setHidden(true);
        self.view.addSubview(&scroll);
        let _ = self.controller.ivars().table.set(table);
        let _ = self.list.set(scroll);
        self.sync_heading();
    }

    /// The list, when it is what is showing.
    fn table(&self) -> Option<&Retained<NSTableView>> {
        let ivars = self.controller.ivars();
        ivars.table.get().filter(|_| ivars.look.get() == Look::List)
    }

    /// Makes the list's headings show the order the gallery is in.
    fn sync_heading(&self) {
        let ivars = self.controller.ivars();
        let Some(table) = ivars.table.get() else { return };
        let arrangement = ivars.arrangement.get();
        let showing = table.sortDescriptors().firstObject().map(|first| (first.key().map(|key| key.to_string()), first.ascending()));
        if showing != Some((Some(sort_word(arrangement.sort).to_string()), arrangement.ascending)) {
            table.setSortDescriptors(&NSArray::from_retained_slice(&[descriptor(arrangement.sort, arrangement.ascending)]));
        }
    }

    pub fn look(&self) -> Look {
        self.controller.ivars().look.get()
    }

    /// Shows the gallery as a grid of pictures or as a list. What is selected stays selected.
    pub fn set_look(&self, look: Look) {
        let ivars = self.controller.ivars();
        if ivars.look.get() == look {
            return;
        }
        let selected = self.selected_indexes();
        ivars.look.set(look);
        if look == Look::List {
            self.make_list();
        }
        self.scroll.setHidden(look != Look::Icons);
        if let Some(list) = self.list.get() {
            list.setHidden(look != Look::List);
        }
        // What the other look had asked for is asked for again by this one, as its cells come on screen.
        thumbs::forget_all();
        ivars.asked.borrow_mut().clear();
        ivars.quiet.set(true);
        self.reload();
        self.select_indexes(&selected);
        ivars.quiet.set(false);
        self.reveal(selected.first().copied().unwrap_or(0));
        if !self.view.isHiddenOrHasHiddenAncestor() {
            self.focus();
        }
    }

    /// Scrolls so that the item at `index` can be seen.
    fn reveal(&self, index: usize) {
        if index >= self.len() {
            return;
        }
        match self.table() {
            Some(table) => table.scrollRowToVisible(index as NSInteger),
            None => {
                let path = NSIndexPath::indexPathForItem_inSection(index as NSInteger, 0);
                self.grid.scrollToItemsAtIndexPaths_scrollPosition(&NSSet::from_retained_slice(&[path]), NSCollectionViewScrollPosition::NearestHorizontalEdge);
            }
        }
    }

    /// Reads the items again into whichever of the grid and the list is showing.
    fn reload(&self) {
        match self.table() {
            Some(table) => table.reloadData(),
            None => self.grid.reloadData(),
        }
    }

    /// The places of the selected items among those on show, lowest first.
    fn selected_indexes(&self) -> Vec<usize> {
        let mut indexes: Vec<usize> = match self.table() {
            Some(table) => {
                let rows = table.selectedRowIndexes();
                let mut indexes = Vec::with_capacity(rows.count());
                let mut row = rows.firstIndex();
                while row != NSNotFound as usize {
                    indexes.push(row);
                    row = rows.indexGreaterThanIndex(row);
                }
                indexes
            }
            None => self.grid.selectionIndexPaths().iter().map(|path| path.item() as usize).collect(),
        };
        indexes.sort_unstable();
        indexes
    }

    /// Selects the items at these places, and no others.
    fn select_indexes(&self, indexes: &[usize]) {
        match self.table() {
            Some(table) => {
                let rows = NSMutableIndexSet::new();
                for &index in indexes {
                    rows.addIndex(index);
                }
                table.selectRowIndexes_byExtendingSelection(&rows, false);
            }
            None => {
                let paths: Vec<Retained<NSIndexPath>> = indexes.iter().map(|&index| NSIndexPath::indexPathForItem_inSection(index as NSInteger, 0)).collect();
                self.grid.setSelectionIndexPaths(&NSSet::from_retained_slice(&paths));
            }
        }
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded.get()
    }

    /// How many items are on show.
    pub fn len(&self) -> usize {
        self.controller.ivars().shown.borrow().len()
    }

    /// Takes every version of the pictures in `gone` out of the gallery.
    pub fn remove(&self, gone: &HashSet<Family>) {
        let all = self.controller.ivars().shown.borrow().all.clone();
        let left: Vec<Item> = all.iter().filter(|item| !gone.contains(&family(item))).cloned().collect();
        if left.len() != all.len() {
            self.show(Arc::new(left), true);
        }
    }

    /// Every version of the pictures these items are of, also the versions
    /// that are not on show: the phone deletes them only together.
    pub fn versions(&self, items: &[Item]) -> Vec<Item> {
        let families: HashSet<(&str, &str)> = items.iter().map(Item::family).collect();
        let shown = self.controller.ivars().shown.borrow().clone();
        shown.all.iter().filter(|item| families.contains(&item.family())).cloned().collect()
    }

    /// How many items are left out because they are in the Hidden album.
    pub fn concealed(&self) -> usize {
        self.controller.ivars().shown.borrow().concealed
    }

    /// How many items the phone's gallery holds, on show or not.
    pub fn total(&self) -> usize {
        self.controller.ivars().shown.borrow().all.len()
    }

    pub fn arrangement(&self) -> Arrangement {
        self.controller.ivars().arrangement.get()
    }

    /// Changes what is shown and in which order. What is selected stays
    /// selected, as far as it is still shown. With `remembered`, the next
    /// launch starts with the same arrangement.
    pub fn arrange(&self, arrangement: Arrangement, remembered: bool) {
        let ivars = self.controller.ivars();
        if ivars.arrangement.replace(arrangement) == arrangement {
            return;
        }
        if remembered {
            remember(arrangement);
        }
        let all = ivars.shown.borrow().all.clone();
        self.show(all, true);
        self.sync_heading();
        self.reveal(0);
    }

    /// Shows the gallery of the phone attached as `generation`.
    pub fn set_items(&self, generation: u64, listing: Listing) {
        let ivars = self.controller.ivars();
        ivars.elsewhere.set(listing.elsewhere);
        ivars.is_plain.set(listing.is_plain);
        // The same phone, read again.
        let again = generation != 0 && generation == ivars.generation.get();
        ivars.generation.set(generation);
        self.loaded.set(true);
        self.show(Arc::new(listing.items), again);
    }

    /// Puts `all` on show, arranged. With `keep`, the pictures that are here
    /// stay with their items, wherever those are now, so nothing blinks,
    /// and what was selected stays selected.
    fn show(&self, all: Arc<Vec<Item>>, keep: bool) {
        let ivars = self.controller.ivars();
        let old = ivars.shown.borrow().clone();
        let mut kept: HashMap<String, Picture> = HashMap::new();
        let mut selected: HashSet<String> = HashSet::new();
        if keep {
            for (index, picture) in ivars.pictures.borrow_mut().drain() {
                if let Some(item) = old.get(index) {
                    kept.insert(item.id().to_string(), picture);
                }
            }
            selected = self.selected_indexes().into_iter().filter_map(|index| old.get(index)).map(|item| item.id().to_string()).collect();
        }
        let arrangement = ivars.arrangement.get();
        let order = gallery::arrange(&all, arrangement);
        let concealed = if arrangement.hidden { 0 } else { all.iter().filter(|item| item.hidden && arrangement.show.takes(item.kind)).count() };
        let shown = Arc::new(Shown { all, order, concealed });
        let pictures = (0..shown.len()).filter_map(|index| Some((index, kept.remove(shown.get(index)?.id())?))).collect();
        let indexes: Vec<usize> = (0..shown.len())
            .filter(|&index| !selected.is_empty() && shown.get(index).is_some_and(|item| selected.contains(item.id())))
            .collect();
        *ivars.shown.borrow_mut() = shown;
        *ivars.pictures.borrow_mut() = pictures;
        thumbs::forget_all();
        ivars.asked.borrow_mut().clear();
        ivars.blank.borrow_mut().clear();
        ivars.quiet.set(true);
        self.reload();
        self.select_indexes(&indexes);
        ivars.quiet.set(false);
    }

    /// The phone is gone.
    pub fn clear(&self) {
        self.set_items(0, Listing::default());
        self.loaded.set(false);
    }

    /// The selected items, in the order they are shown in.
    pub fn selection(&self) -> Vec<Item> {
        let shown = self.controller.ivars().shown.borrow().clone();
        self.selected_indexes().into_iter().filter_map(|index| shown.get(index).cloned()).collect()
    }

    /// Every item the phone's gallery holds, on show or not.
    pub fn items(&self) -> Arc<Vec<Item>> {
        self.controller.ivars().shown.borrow().all.clone()
    }

    /// Selects items by their place, for screenshots.
    #[cfg(feature = "dev")]
    pub fn select(&self, indexes: &[usize]) {
        self.select_indexes(indexes);
        with_shell(|shell| shell.describe());
    }

    /// What the status strip says about the gallery.
    pub fn summary(&self) -> String {
        let selection = self.selection();
        if selection.is_empty() {
            let ivars = self.controller.ivars();
            let text = count_text(self.arrangement().show, self.len());
            whole_count(text, self.concealed(), ivars.elsewhere.get(), ivars.is_plain.get())
        } else {
            let size: u64 = selection.iter().map(Item::size).sum();
            format!("{} of {} selected, {}", count(selection.len()), count(self.len()), bytes(size))
        }
    }

    /// The menu a click with the secondary button on an item opens.
    pub fn set_menu(&self, menu: &NSMenu) {
        menu.setDelegate(Some(ProtocolObject::from_ref(&*self.controller)));
        // SAFETY: the menu's items go to the app delegate, which lives as long as the app.
        unsafe {
            self.grid.setMenu(Some(menu));
            if let Some(table) = self.controller.ivars().table.get() {
                table.setMenu(Some(menu));
            }
        }
        *self.menu.borrow_mut() = Some(menu.retain());
    }

    pub fn focus(&self) {
        let Some(window) = self.view.window() else { return };
        match self.table() {
            Some(table) => window.makeFirstResponder(Some(table)),
            None => window.makeFirstResponder(Some(&self.grid)),
        };
    }

    /// The picture stored as `thumbnail` came from the phone for item `index`,
    /// or could not be had. `missing` says the phone has none, as opposed to
    /// this one request having failed.
    pub fn picture_arrived(&self, generation: u64, index: usize, thumbnail: &str, picture: Option<Picture>, missing: bool) {
        let ivars = self.controller.ivars();
        if generation != ivars.generation.get() || !session::is_current(generation) {
            return;
        }
        // A refresh may have moved the items since the picture was asked for.
        if ivars.shown.borrow().get(index).is_none_or(|item| item.thumbnail() != thumbnail) {
            return;
        }
        ivars.asked.borrow_mut().remove(&index);
        let Some(picture) = picture else {
            if missing {
                ivars.blank.borrow_mut().insert(index);
            }
            // A request that failed is made again when the cell next comes on screen.
            return;
        };
        match self.table() {
            Some(table) => {
                if let Some(cell) = table.viewAtColumn_row_makeIfNecessary(0, index as NSInteger, false) {
                    show_thumb(&cell, Some(&picture));
                }
            }
            None => {
                let path = NSIndexPath::indexPathForItem_inSection(index as NSInteger, 0);
                if let Some(cell) = self.grid.itemAtIndexPath(&path).and_then(|item| item.downcast::<Cell>().ok()) {
                    cell.show_picture(Some(&picture));
                }
            }
        }
        let mut pictures = ivars.pictures.borrow_mut();
        pictures.insert(index, picture);
        if pictures.len() > FEWEST_PICTURES {
            let visible: HashSet<usize> = match self.table() {
                Some(table) => {
                    let rows = table.rowsInRect(table.visibleRect());
                    (rows.location..rows.location + rows.length).collect()
                }
                None => self.grid.indexPathsForVisibleItems().iter().map(|path| path.item() as usize).collect(),
            };
            if pictures.len() > visible.len() * 2 {
                pictures.retain(|index, _| visible.contains(index));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grid_is_centred() {
        // Six cells of 128 with five gaps of 2 are 778 wide.
        assert_eq!(side_margin(920.0), 71.0);
        assert_eq!(side_margin(802.0), 12.0);
        // One point short of room for a seventh cell.
        assert_eq!(side_margin(931.0), 76.0);
        assert_eq!(side_margin(932.0), 12.0);
        assert_eq!(side_margin(100.0), 0.0);
    }

    fn file(path: &str, name: &str) -> gallery::File {
        gallery::File { path: path.to_string(), name: name.to_string(), size: 1_500_000, fingerprint: None }
    }

    fn sample(name: &str, kind: Kind) -> Item {
        Item::new(kind, 0.0, vec![file(&format!("/DCIM/102APPLE/{name}"), name)])
    }

    /// The original and the edited version of a video, `IMG_<number>.MOV`.
    fn two_versions(number: &str) -> (Item, Item) {
        let mut original = sample(&format!("IMG_{number}.MOV"), Kind::Video);
        original.version = Version::Original;
        let path = format!("/PhotoData/Mutations/DCIM/102APPLE/IMG_{number}/Adjustments/FullSizeRender.mov");
        let mut edited = Item::new(Kind::Video, 0.0, vec![file(&path, &format!("IMG_E{number}.MOV"))]);
        edited.version = Version::Edited;
        (original, edited)
    }

    #[test]
    fn a_selection_is_called_by_what_it_holds() {
        let photo = sample("IMG_0001.HEIC", Kind::Photo);
        let live = sample("IMG_0002.HEIC", Kind::Live);
        let video = sample("IMG_0003.MOV", Kind::Video);
        assert_eq!(what(&[photo.clone()]), "“IMG_0001.HEIC”");
        assert_eq!(what(&[photo.clone(), live.clone()]), "2 photos");
        assert_eq!(what(&[video.clone(), sample("IMG_0004.MOV", Kind::Video)]), "2 videos");
        assert_eq!(what(&[photo, live, video]), "3 items");
    }

    #[test]
    fn the_versions_of_a_picture_are_counted_as_the_one_picture_they_are() {
        let (original, edited) = two_versions("0003");
        // In whichever order they are listed, the original gives the name.
        assert_eq!(what(&[edited.clone(), original.clone()]), "“IMG_0003.MOV” and its edited version");
        assert_eq!(what(&[original.clone(), edited.clone(), sample("IMG_0004.MOV", Kind::Video)]), "2 videos with their originals and edited versions");
        let pair = [sample("IMG_0005.DNG", Kind::Photo), sample("IMG_0005.JPG", Kind::Photo)];
        assert_eq!(what(&pair), "“IMG_0005.DNG” and its other versions");
        let [raw, jpeg] = pair;
        assert_eq!(what(&[raw, jpeg, sample("IMG_0006.HEIC", Kind::Photo)]), "2 photos with all their versions");
        assert_eq!(family(&original), family(&edited));
        assert_ne!(family(&original), family(&two_versions("0004").1));
    }

    #[test]
    fn an_item_says_which_version_it_is_and_what_files_it_has() {
        let (mut original, edited) = two_versions("0003");
        original.duration = 101.0;
        assert_eq!(spoken_name(&original), "Video IMG_0003.MOV, original, 1 minute 41 seconds");
        assert_eq!(about(&original), "Video, the original, 1.5 MB");
        assert_eq!(about(&edited), "Video, edited on the iPhone, 1.5 MB");
        let files = vec![file("/DCIM/102APPLE/IMG_0002.HEIC", "IMG_0002.HEIC"), file("/DCIM/102APPLE/IMG_0002.MOV", "IMG_0002.MOV")];
        let mut live = Item::new(Kind::Live, 0.0, files);
        live.hidden = true;
        assert_eq!(shown_name(&live), "IMG_0002.HEIC + MOV");
        assert_eq!(spoken_name(&live), "Live Photo IMG_0002.HEIC, hidden");
        assert_eq!(about(&live), "Live Photo, hidden, 3 MB");
        assert_eq!(shown_name(&original), "IMG_0003.MOV");
    }

    #[test]
    fn what_is_not_shown_is_counted() {
        let text = |concealed, elsewhere, is_plain| whole_count("12 items".to_string(), concealed, elsewhere, is_plain);
        assert_eq!(text(0, 0, false), "12 items");
        assert_eq!(text(3, 0, false), "12 items, 3 hidden");
        assert_eq!(text(3, 40, false), "12 items, 3 hidden, 40 only in iCloud");
        assert!(text(0, 0, true).starts_with("12 items. This iPhone's photo library could not be read"));
    }

    #[test]
    fn choosing_a_menu_item_changes_one_thing() {
        let usual = Arrangement::default();
        assert_eq!(chosen(choice::PHOTOS, usual), Arrangement { show: Show::Photos, ..usual });
        assert_eq!(chosen(choice::VIDEOS, usual), Arrangement { show: Show::Videos, ..usual });
        assert_eq!(chosen(choice::ALL, Arrangement { show: Show::Videos, ..usual }), usual);
        // A new order starts in its own direction.
        assert_eq!(chosen(choice::NAME, usual), Arrangement { sort: Sort::Name, ascending: true, ..usual });
        assert_eq!(chosen(choice::SIZE, usual), Arrangement { sort: Sort::Size, ascending: false, ..usual });
        // The same order again keeps its direction.
        let oldest = Arrangement { ascending: true, ..usual };
        assert_eq!(chosen(choice::DATE, oldest), oldest);
        assert_eq!(chosen(choice::REVERSED, usual), oldest);
        assert_eq!(chosen(choice::FORWARD, oldest), usual);
        let by_name = chosen(choice::NAME, usual);
        assert_eq!(chosen(choice::REVERSED, by_name), Arrangement { ascending: false, ..by_name });
        // What is shown stays when the order changes.
        let videos = Arrangement { show: Show::Videos, ..usual };
        assert_eq!(chosen(choice::SIZE, videos).show, Show::Videos);
        assert_eq!(chosen(99, usual), usual);
        // Showing hidden items as well is a switch of its own.
        let all = chosen(choice::HIDDEN, videos);
        assert!(all.hidden && is_chosen(choice::HIDDEN, all) && all.show == Show::Videos);
        assert_eq!(chosen(choice::HIDDEN, all), videos);
    }

    #[test]
    fn one_item_of_each_group_is_ticked() {
        let tags = [choice::ALL, choice::PHOTOS, choice::VIDEOS, choice::DATE, choice::NAME, choice::SIZE, choice::FORWARD, choice::REVERSED];
        for &tag in &tags {
            let arrangement = chosen(tag, chosen(choice::NAME, Arrangement::default()));
            let ticked: Vec<isize> = tags.iter().copied().filter(|&tag| is_chosen(tag, arrangement)).collect();
            assert_eq!(ticked.len(), 3, "{tag}: {ticked:?}");
            assert!(is_chosen(tag, arrangement), "{tag}");
        }
        assert_eq!(title_for(choice::FORWARD, Arrangement::default()), Some("Newest First"));
        assert_eq!(title_for(choice::REVERSED, chosen(choice::NAME, Arrangement::default())), Some("Z to A"));
        assert_eq!(title_for(choice::DATE, Arrangement::default()), None);
    }

    #[test]
    fn the_count_names_what_is_shown() {
        assert_eq!(count_text(Show::All, 0), "0 items");
        assert_eq!(count_text(Show::All, 1), "1 item");
        assert_eq!(count_text(Show::Photos, 1), "1 photo");
        assert_eq!(count_text(Show::Photos, 72), "72 photos");
        assert_eq!(count_text(Show::Videos, 1), "1 video");
        assert_eq!(count_text(Show::Videos, 24), "24 videos");
    }

    #[test]
    fn an_arrangement_is_remembered_in_words_and_read_back() {
        for show in [Show::All, Show::Photos, Show::Videos] {
            for sort in [Sort::Date, Sort::Name, Sort::Size] {
                for ascending in [false, true] {
                    let arrangement = Arrangement { show, sort, ascending, hidden: false };
                    let (show_word, sort_word) = words(arrangement);
                    assert_eq!(from_words(Some(show_word), Some(sort_word), Some(ascending)), arrangement);
                }
            }
        }
        // Nothing remembered, or something this version does not know: the usual arrangement.
        assert_eq!(from_words(None, None, None), Arrangement::default());
        assert_eq!(from_words(Some("slides"), Some("colour"), None), Arrangement::default());
        // An order without a direction starts in its own.
        assert!(from_words(None, Some("name"), None).ascending);
        assert!(!from_words(None, Some("size"), None).ascending);
    }

    #[test]
    fn each_order_names_its_two_directions() {
        assert_eq!(direction_title(Sort::Date, false), "Newest First");
        assert_eq!(direction_title(Sort::Date, true), "Oldest First");
        assert_eq!(direction_title(Sort::Name, false), "A to Z");
        assert_eq!(direction_title(Sort::Size, true), "Smallest First");
    }

    #[test]
    fn durations_are_spoken_in_words() {
        assert_eq!(spoken(0.2), "0 seconds");
        assert_eq!(spoken(1.0), "1 second");
        assert_eq!(spoken(101.0), "1 minute 41 seconds");
        assert_eq!(spoken(3720.0), "1 hour 2 minutes");
        assert_eq!(spoken(7261.0), "2 hours 1 minute 1 second");
    }

    #[test]
    fn durations_read_like_a_clock() {
        assert_eq!(clock(0.4), "0:00");
        assert_eq!(clock(7.0), "0:07");
        assert_eq!(clock(51.1), "0:51");
        assert_eq!(clock(754.0), "12:34");
        assert_eq!(clock(3723.0), "1:02:03");
        assert_eq!(clock(-5.0), "0:00");
    }

}

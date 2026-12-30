//! Files: the apps on the phone that share their documents, each shown as a
//! folder. Files are dragged out to the Mac and dropped in from it. They
//! are shown as a list that opens folders in place, or as icons, one
//! folder at a time.

mod tiles;

use self::tiles::{Tile, Tiles};
use super::incoming::{self, Arrived, Load};
use super::picture::Picture;
use super::promise::Source;
use super::session::{self, Route};
use super::shell::Shell;
use super::{
    bytes, count, centred, count_in, date_text, decorative, extension, icon, is_delete_key, ns, on_main, picture_view, seen_width, type_identifier, with_shell, Look,
};
use lug::afc::{self, Afc};
use lug::apps::{App, DOCUMENTS};
use lug::transfer::{self, Flight, Progress};
use lug::{Error, Result};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::{
    NSAccessibility, NSAutoresizingMaskOptions, NSButton, NSCollectionView, NSCollectionViewDataSource, NSCollectionViewDelegate,
    NSCollectionViewDelegateFlowLayout, NSCollectionViewFlowLayout, NSCollectionViewItem, NSCollectionViewLayout,
    NSCollectionViewScrollPosition, NSColor, NSColorSpace, NSControl, NSControlTextEditingDelegate, NSDragOperation, NSDraggingInfo, NSDraggingSession,
    NSEvent, NSEventModifierFlags, NSFont, NSFontWeightRegular, NSImage, NSIndexPathNSCollectionViewAdditions,
    NSLineBreakMode, NSMenu, NSMenuDelegate, NSOutlineView, NSOutlineViewDataSource, NSOutlineViewDisclosureButtonKey, NSOutlineViewDelegate, NSPasteboard,
    NSPasteboardWriting, NSResponder, NSScrollView, NSTableCellView, NSTableColumn, NSTableView,
    NSTableViewColumnAutoresizingStyle, NSText, NSTextAlignment, NSTextField, NSTextFieldDelegate, NSUserInterfaceItemIdentification,
    NSView, NSViewFrameDidChangeNotification,
};
use objc2_foundation::{
    NSArray, NSCopying, NSEdgeInsets, NSIndexPath, NSIndexSet, NSInteger, NSMutableIndexSet, NSNotFound, NSNotification, NSNotificationCenter,
    NSObject, NSObjectProtocol, NSPoint, NSRange, NSRect, NSSet, NSSize, NSString,
};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;

const ROW: f64 = 24.0;
const NAME: &str = "name";
const DATE: &str = "date";
const SIZE: &str = "size";
/// The room between the tiles of the icon view, and around them.
const TILE_GAP: f64 = 6.0;
const TILE_MARGIN: f64 = 14.0;
const TILE: &str = "tile";
/// The side, in pixels, of an app's own icon in the icon view, which shows it
/// at 56 points on a screen of two pixels a point. The list makes do with less.
const LARGE_ICON: usize = 112;

/// One entry of a folder on the phone, as the reading thread reports it.
pub struct Row {
    name: String,
    is_dir: bool,
    size: u64,
    /// When it was made, in nanoseconds since 1970.
    created: u64,
}

#[cfg(feature = "dev")]
impl Row {
    pub fn new(name: &str, is_dir: bool, size: u64, created: u64) -> Row {
        Row { name: name.to_string(), is_dir, size, created }
    }
}

struct Request {
    generation: u64,
    node: u64,
    app: String,
    path: String,
}

/// How many folders are read at once.
const READERS: usize = 3;

/// How many apps are read before they are opened, so that opening one shows
/// its files at once: the phone takes about a second to hand over an app's
/// documents.
const AHEAD: usize = 12;

/// The folders waiting to be read, and how many threads are reading.
struct Reading {
    waiting: VecDeque<Request>,
    readers: usize,
}

static READING: Mutex<Reading> = Mutex::new(Reading { waiting: VecDeque::new(), readers: 0 });

fn list(afc: &mut Afc, path: &str) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    let mut names = afc.read_dir(path)?;
    // Hidden files stay out of sight, so what a cut-off copy left is seen to here.
    transfer::clear_leftovers(afc, path, &names);
    names.retain(|name| !name.starts_with('.'));
    let paths: Vec<String> = names.iter().map(|name| afc::join(path, name)).collect();
    let infos = afc.infos(&paths)?;
    for (name, info) in names.into_iter().zip(infos) {
        match info {
            // A file the phone gives no date of making for shows when it was last changed.
            Ok(info) => rows.push(Row { name, is_dir: info.is_dir, size: info.size, created: if info.created != 0 { info.created } else { info.modified } }),
            // Gone between the listing and the look.
            Err(e) if e.is_not_found() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(rows)
}

/// Asks for a folder to be read. `now` puts it ahead of the folders that
/// are read before anyone opened them.
fn request(request: Request, now: bool) {
    let mut reading = READING.lock().unwrap_or_else(|e| e.into_inner());
    if now {
        reading.waiting.push_front(request);
    } else {
        reading.waiting.push_back(request);
    }
    // The threads end when nothing is waiting, so none sits idle.
    if reading.readers < READERS {
        reading.readers += 1;
        thread::spawn(read_what_waits);
    }
}

/// A folder that was waiting to be read ahead was opened: it goes first.
fn hurry(generation: u64, node: u64) {
    let mut reading = READING.lock().unwrap_or_else(|e| e.into_inner());
    let found = reading.waiting.iter().position(|request| request.generation == generation && request.node == node);
    if let Some(request) = found.and_then(|at| reading.waiting.remove(at)) {
        reading.waiting.push_front(request);
    }
}

fn read_what_waits() {
    loop {
        let request = {
            let mut reading = READING.lock().unwrap_or_else(|e| e.into_inner());
            match reading.waiting.pop_front() {
                Some(request) => request,
                None => {
                    reading.readers -= 1;
                    return;
                }
            }
        };
        if !session::is_current(request.generation) {
            continue;
        }
        #[cfg(feature = "dev")]
        if super::dev::is_sample() {
            let rows = super::dev::list(&request.app, &request.path);
            on_main(move |shell| shell.files.listed(request.generation, request.node, Ok(rows)));
            continue;
        }
        let mut result = session::with_documents(&request.app, |afc| list(afc, &request.path));
        if result.as_ref().is_err_and(Error::is_broken_connection) {
            // The connection had gone stale; a fresh one gets one more try.
            result = session::with_documents(&request.app, |afc| list(afc, &request.path));
        }
        let result = result.map_err(|error| error.to_string());
        on_main(move |shell| shell.files.listed(request.generation, request.node, result));
    }
}

/// Copies files and folders from the Mac into a folder of an app on the
/// phone. What can't be copied is noted, and the rest goes on.
pub fn upload(arrived: Arrived, app: String, folder: String) {
    let phone = session::udid();
    thread::spawn(move || {
        let _flight = Flight::new();
        // Everything that was dropped counts, also a folder with nothing in it.
        let sizes: Vec<(u64, u64)> = arrived.paths.iter().map(|path| transfer::local_size(path)).map(|(bytes, files)| (bytes, files.max(1))).collect();
        let (size, files) = sizes.iter().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        let Some(progress) = count_in(size, files) else { return };
        let line = Route::new(&phone, Some(&app), &progress);
        if let Err(why) = upload_all(&line, &arrived, &sizes, &folder, &progress) {
            let progress = progress.clone();
            on_main(move |shell| shell.status.fail(&progress, &why));
        }
        on_main(move |shell| shell.files.reload_at(&app, &folder));
    });
}

/// Copies everything that arrived. An error is one that ended all of it, in words.
fn upload_all(line: &Route, arrived: &Arrived, sizes: &[(u64, u64)], folder: &str, progress: &Arc<Progress>) -> std::result::Result<(), String> {
    let needed = sizes.iter().map(|size| size.0).sum();
    match transfer::on_line(line, |afc| transfer::lacks_space(afc, needed)) {
        Ok(Some(free)) => return Err(format!("Not enough room on the iPhone: {} to copy, {} free", bytes(needed), bytes(free))),
        Ok(None) => {}
        Err(Error::Cancelled) => return Ok(()),
        Err(error) => return Err(format!("Couldn't copy to the iPhone: {error}")),
    }
    let things: Vec<_> = arrived.paths.iter().zip(sizes).collect();
    let at_once = arrived.paths.first().map_or(1, |path| transfer::files_at_once(path));
    let why = Mutex::new(None);
    let copied = transfer::side_by_side(line, &things, at_once, |line, &(path, &(size, files))| {
        let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        match transfer::upload(line, path, folder, progress) {
            Ok(_) => {
                if transfer::local_size(path).1 == 0 {
                    progress.files_done.fetch_add(1, Ordering::Relaxed);
                }
                Ok(true)
            }
            Err(error) if error.ends_everything() => {
                why.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(|| format!("Couldn't copy {name}: {error}"));
                Err(error)
            }
            Err(error) => {
                progress.failed(&name, size, files, &error);
                Ok(false)
            }
        }
    });
    match copied {
        Ok(_) | Err(Error::Cancelled) => Ok(()),
        Err(error) => Err(why.into_inner().unwrap_or_else(|e| e.into_inner()).unwrap_or_else(|| error.to_string())),
    }
}

/// A row to delete from the phone.
pub struct Doomed {
    app: String,
    path: String,
    name: String,
    pub is_dir: bool,
    /// The number of the row of the folder it is in.
    parent: u64,
}

/// Does `work` with an app's documents. When the connection had gone
/// stale, a fresh one gets one more try.
fn with_app<T>(app: &str, work: impl Fn(&mut Afc) -> Result<T>) -> Result<T> {
    let result = session::with_documents(app, &work);
    if result.as_ref().is_err_and(Error::is_broken_connection) {
        return session::with_documents(app, &work);
    }
    result
}

fn remove(one: &Doomed) -> Result<()> {
    #[cfg(feature = "dev")]
    if super::dev::is_sample() {
        super::dev::remove(&one.app, &one.path);
        return Ok(());
    }
    match with_app(&one.app, |afc| transfer::remove_tree(afc, &one.path)) {
        Ok(_) => Ok(()),
        // Already gone, which is what was asked for.
        Err(error) if error.is_not_found() => Ok(()),
        Err(error) => Err(error),
    }
}

/// Deletes files and folders from the phone, then reads their folders
/// again. `what` names them, for the line that says what came of it.
pub fn delete(doomed: Vec<Doomed>, what: String, generation: u64) {
    thread::spawn(move || {
        let failure = doomed.iter().find_map(|one| remove(one).err().map(|error| format!("Couldn't delete “{}”: {error}", one.name)));
        let note = failure.unwrap_or_else(|| format!("Deleted {what} from the iPhone."));
        let folders: BTreeSet<u64> = doomed.iter().map(|one| one.parent).collect();
        on_main(move |shell| {
            shell.deleted(&note);
            for folder in folders {
                shell.files.reload(generation, folder);
            }
        });
    });
}

fn make_folder(app: &str, folder: &str) -> Result<String> {
    #[cfg(feature = "dev")]
    if super::dev::is_sample() {
        return super::dev::new_folder(app, folder);
    }
    with_app(app, |afc| transfer::new_folder(afc, folder))
}

/// Makes a new folder in a folder of an app on the phone, and puts its
/// name up for typing, as the Finder does.
pub fn new_folder(app: String, folder: String, node: u64, generation: u64) {
    thread::spawn(move || {
        let result = make_folder(&app, &folder);
        on_main(move |shell| match result {
            Ok(name) => shell.files.reveal(generation, node, name, true),
            Err(error) => shell.status.say(&format!("Couldn't make a folder: {error}")),
        });
    });
}

fn give_name(app: &str, folder: &str, from: &str, to: &str) -> Result<()> {
    #[cfg(feature = "dev")]
    if super::dev::is_sample() {
        return super::dev::rename(app, folder, from, to);
    }
    with_app(app, |afc| transfer::rename(afc, folder, from, to))
}

/// Gives a file or folder on the phone another name, then reads its folder
/// again. `node` is the number of that folder's row.
fn rename(app: String, folder: String, from: String, to: String, node: u64, generation: u64) {
    thread::spawn(move || {
        let result = give_name(&app, &folder, &from, &to);
        on_main(move |shell| {
            let now = match result {
                Ok(()) => to,
                Err(error) => {
                    let taken = matches!(error, Error::Afc(afc::EXISTS));
                    let message = if taken { format!("The name “{to}” is already taken.") } else { format!("Couldn't rename “{from}”: {error}") };
                    shell.status.say(&message);
                    from
                }
            };
            shell.files.reveal(generation, node, now, false);
        });
    });
}

/// What rows are called when they are asked about and when they are gone:
/// `“Notes.pdf”`, `3 items`.
fn what(doomed: &[Doomed]) -> String {
    match doomed {
        [only] => format!("“{}”", only.name),
        many => format!("{} items", count(many.len())),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    App,
    Folder,
    File,
    /// A line of text in place of a folder's contents: "Loading…" or what went wrong.
    Note,
}

pub struct NodeIvars {
    id: u64,
    kind: Kind,
    /// The bundle identifier of the app whose documents this is in.
    app: String,
    /// The path inside the app's container.
    path: String,
    name: String,
    /// The number of the folder it is in; 0 for an app, which is in none.
    parent: u64,
    size: Cell<u64>,
    created: Cell<u64>,
    /// `None` until the folder has been read.
    children: RefCell<Option<Vec<Retained<Node>>>>,
    asked: Cell<bool>,
}

define_class!(
    /// A row of the list.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LugNode"]
    #[ivars = NodeIvars]
    pub struct Node;

    unsafe impl NSObjectProtocol for Node {}
);

impl Node {
    fn new(mtm: MainThreadMarker, ivars: NodeIvars) -> Retained<Node> {
        let this = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: NSObject's `init` is the designated initializer of the superclass.
        unsafe { msg_send![super(this), init] }
    }

    fn is_container(&self) -> bool {
        matches!(self.ivars().kind, Kind::App | Kind::Folder)
    }

    fn object(&self) -> &AnyObject {
        self.as_ref()
    }

    /// Copies what was dropped on this app or folder into it. False when there is nothing in it to copy.
    fn receive(&self, pasteboard: &NSPasteboard) -> bool {
        let load = Load::read(pasteboard);
        if load.is_empty() {
            return false;
        }
        let (app, folder) = (self.ivars().app.clone(), self.ivars().path.clone());
        load.fetch(move |arrived| upload(arrived, app, folder));
        true
    }
}

fn node(item: Option<&AnyObject>) -> Option<&Node> {
    item?.downcast_ref::<Node>()
}

/// Whether the system's list has a method of its own by this name: what it
/// is told about a drag is up to it, and it has not all of the methods there are.
fn list_answers(selector: Sel) -> bool {
    NSOutlineView::class().instance_method(selector).is_some()
}

/// What a drag over a place where nothing can be put is told.
const NOWHERE: &str = "Let go on an app, or on a folder in one: that is where the files go.";

/// What the list keeps of its own.
#[derive(Default)]
struct ListIvars {
    /// The one disclosure triangle AppKit made; see `List::triangle`.
    model: OnceCell<Retained<NSButton>>,
}

define_class!(
    /// The list. The Delete key asks to delete what is selected.
    #[unsafe(super(NSOutlineView, NSTableView, NSControl, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LugList"]
    #[ivars = ListIvars]
    struct List;

    unsafe impl NSObjectProtocol for List {}

    impl List {
        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            if is_delete_key(event) {
                with_shell(Shell::delete_selection);
            } else if is_return_key(event) && with_shell(Shell::can_rename) == Some(true) {
                // Return puts the name up for typing, as in the Finder.
                with_shell(Shell::rename);
            } else {
                // SAFETY: the superclass handles every other key, as it would without this class.
                let _: () = unsafe { msg_send![super(self), keyDown: event] };
            }
        }

        /// The views of a row are asked for here; see `view_for`.
        #[unsafe(method_id(makeViewWithIdentifier:owner:))]
        fn make_view(&self, identifier: &NSString, owner: Option<&AnyObject>) -> Option<Retained<NSView>> {
            self.view_for(identifier, owner)
        }

        #[unsafe(method(draggingExited:))]
        fn dragging_exited(&self, info: Option<&AnyObject>) {
            if list_answers(sel!(draggingExited:)) {
                // SAFETY: forwards the same message to the superclass, which was asked whether it takes it.
                let _: () = unsafe { msg_send![super(self), draggingExited: info] };
            }
            with_shell(|shell| shell.status.set_hint(None));
        }

        #[unsafe(method(draggingEnded:))]
        fn dragging_ended(&self, info: Option<&AnyObject>) {
            if list_answers(sel!(draggingEnded:)) {
                // SAFETY: as above.
                let _: () = unsafe { msg_send![super(self), draggingEnded: info] };
            }
            with_shell(|shell| shell.status.set_hint(None));
        }
    }
);

/// Whether a key press is Return or Enter on its own.
fn is_return_key(event: &NSEvent) -> bool {
    const RETURN: u16 = 36;
    const ENTER: u16 = 76;
    let held = NSEventModifierFlags::Command | NSEventModifierFlags::Option | NSEventModifierFlags::Control | NSEventModifierFlags::Shift;
    matches!(event.keyCode(), RETURN | ENTER) && (event.modifierFlags() & held).is_empty()
}

/// A row to select once its folder has been read again.
struct Pending {
    /// The number of the folder's row.
    folder: u64,
    name: String,
    /// Whether its name is then put up for typing.
    edit: bool,
}

impl List {
    /// A view for the list to use, as the system hands them out.
    fn view_for(&self, identifier: &NSString, owner: Option<&AnyObject>) -> Option<Retained<NSView>> {
        // SAFETY: the key is a constant string exported by AppKit.
        if identifier.isEqualToString(unsafe { NSOutlineViewDisclosureButtonKey }) {
            self.triangle(identifier, owner)
        } else {
            self.made(identifier, owner)
        }
    }

    fn made(&self, identifier: &NSString, owner: Option<&AnyObject>) -> Option<Retained<NSView>> {
        // SAFETY: the superclass makes the view or finds one to use again, as it would without this class.
        unsafe { msg_send![super(self), makeViewWithIdentifier: identifier, owner: owner] }
    }

    /// A disclosure triangle for a row: a button of this app's own, which
    /// looks and works like the one AppKit made for the first row.
    ///
    /// AppKit's own are never let go of on macOS 27: each stays signed up for
    /// a notification with a block that holds it, and a list that is
    /// refreshed now and then gathers hundreds of them. Handing one out again
    /// is no way round that, because its old row takes it back.
    fn triangle(&self, identifier: &NSString, owner: Option<&AnyObject>) -> Option<Retained<NSView>> {
        let model = match self.ivars().model.get() {
            Some(model) => model.clone(),
            None => {
                let made = self.made(identifier, owner)?;
                match made.downcast::<NSButton>() {
                    Ok(button) => self.ivars().model.get_or_init(|| button).clone(),
                    Err(other) => return Some(other),
                }
            }
        };
        let cell = model.cell()?.copy();
        let button = NSButton::initWithFrame(NSButton::alloc(self.mtm()), model.frame());
        button.setCell(Some(&cell));
        button.setIdentifier(Some(identifier));
        Some(Retained::into_super(Retained::into_super(button)))
    }

    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<NSOutlineView> {
        let this = Self::alloc(mtm).set_ivars(ListIvars::default());
        // SAFETY: `initWithFrame:` is the designated initializer of the superclass.
        let this: Retained<List> = unsafe { msg_send![super(this), initWithFrame: frame] };
        Retained::into_super(this)
    }
}

pub struct Ivars {
    generation: Cell<u64>,
    roots: RefCell<Vec<Retained<Node>>>,
    /// Every folder that can be read, by the number its requests carry.
    nodes: RefCell<HashMap<u64, Retained<Node>>>,
    next: Cell<u64>,
    outline: OnceCell<Retained<NSOutlineView>>,
    icons: RefCell<HashMap<String, Retained<NSImage>>>,
    pending: RefCell<Option<Pending>>,
    /// Set while the selection is put back after a folder was read again: nothing new was chosen.
    quiet: Cell<bool>,
    /// The grid of the icon view, once that was asked for.
    grid: OnceCell<Retained<NSCollectionView>>,
    look: Cell<Look>,
    /// The folder the icon view is in, by its number; 0 at the top, where the apps are.
    here: Cell<u64>,
    /// What a drag over the icon view would drop into: the tile at a place, or the folder that is open.
    aimed: Cell<Option<Option<usize>>>,
    /// The width the insets of the icon view were last worked out for.
    width: Cell<f64>,
}

define_class!(
    /// Feeds the list and the icon view, starts their drags and takes their drops.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LugFiles"]
    #[ivars = Ivars]
    pub struct Controller;

    unsafe impl NSObjectProtocol for Controller {}

    unsafe impl NSOutlineViewDataSource for Controller {
        #[unsafe(method(outlineView:numberOfChildrenOfItem:))]
        fn count(&self, _outline: &NSOutlineView, item: Option<&AnyObject>) -> NSInteger {
            match node(item) {
                None => self.ivars().roots.borrow().len() as NSInteger,
                Some(node) => {
                    self.ensure_read(node, true);
                    node.ivars().children.borrow().as_ref().map_or(0, Vec::len) as NSInteger
                }
            }
        }

        #[unsafe(method_id(outlineView:child:ofItem:))]
        fn child(&self, _outline: &NSOutlineView, index: NSInteger, item: Option<&AnyObject>) -> Retained<AnyObject> {
            let found = match node(item) {
                None => self.ivars().roots.borrow().get(index as usize).cloned(),
                Some(node) => node.ivars().children.borrow().as_ref().and_then(|children| children.get(index as usize).cloned()),
            };
            match found {
                Some(node) => Retained::into_super(Retained::into_super(node)),
                // Never asked for by the list, which knows the counts; an empty object keeps it safe.
                None => Retained::into_super(NSObject::new()),
            }
        }

        #[unsafe(method(outlineView:isItemExpandable:))]
        fn expandable(&self, _outline: &NSOutlineView, item: &AnyObject) -> bool {
            node(Some(item)).is_some_and(Node::is_container)
        }

        #[unsafe(method_id(outlineView:pasteboardWriterForItem:))]
        fn writer(&self, _outline: &NSOutlineView, item: &AnyObject) -> Option<Retained<ProtocolObject<dyn NSPasteboardWriting>>> {
            writer_for(item)
        }

        #[unsafe(method(outlineView:validateDrop:proposedItem:proposedChildIndex:))]
        fn validate(
            &self,
            outline: &NSOutlineView,
            info: &ProtocolObject<dyn NSDraggingInfo>,
            _item: Option<&AnyObject>,
            _index: NSInteger,
        ) -> NSDragOperation {
            // A drag that began in this window has nowhere to go inside it.
            if info.draggingSource().is_some() {
                return NSDragOperation::None;
            }
            // The row the pointer is on. The list itself would propose the
            // last one for the empty space below, which nobody points at.
            let at = outline.convertPoint_fromView(info.draggingLocation(), None);
            let folder = self.drop_folder(outline.itemAtRow(outline.rowAtPoint(at)).as_deref());
            let hint = folder.as_ref().map_or(NOWHERE.to_string(), |folder| format!("Let go to copy into “{}” on the iPhone.", folder.ivars().name));
            with_shell(|shell| shell.status.set_hint(Some(&hint)));
            let Some(folder) = folder else { return NSDragOperation::None };
            // The whole folder lights up, wherever in it the pointer is.
            // SAFETY: the item is one of this list's own rows; -1 means "on the item".
            unsafe { outline.setDropItem_dropChildIndex(Some(folder.object()), -1) };
            NSDragOperation::Copy
        }

        #[unsafe(method(outlineView:draggingSession:willBeginAtPoint:forItems:))]
        fn drag_begins(&self, _outline: &NSOutlineView, _session: &NSDraggingSession, _at: NSPoint, _items: &NSArray) {
            with_shell(|shell| shell.promises.drag_began());
        }

        #[unsafe(method(outlineView:acceptDrop:item:childIndex:))]
        fn accept(
            &self,
            outline: &NSOutlineView,
            info: &ProtocolObject<dyn NSDraggingInfo>,
            item: Option<&AnyObject>,
            _index: NSInteger,
        ) -> bool {
            self.accept_drop(info, item)
        }
    }

    unsafe impl NSControlTextEditingDelegate for Controller {
        /// A name was typed over.
        #[unsafe(method(controlTextDidEndEditing:))]
        fn editing_ended(&self, notification: &NSNotification) {
            self.name_typed(notification);
        }

        /// Escape leaves the name under a tile as it was. The list sees to its own names.
        #[unsafe(method(control:textView:doCommandBySelector:))]
        fn command(&self, control: &NSControl, _editor: &AnyObject, command: Sel) -> bool {
            self.cancels_tile_name(control, command)
        }
    }

    unsafe impl NSCollectionViewDataSource for Controller {
        #[unsafe(method(collectionView:numberOfItemsInSection:))]
        fn tiles(&self, _view: &NSCollectionView, _section: NSInteger) -> NSInteger {
            self.tile_count() as NSInteger
        }

        #[unsafe(method_id(collectionView:itemForRepresentedObjectAtIndexPath:))]
        fn tile_item(&self, view: &NSCollectionView, path: &NSIndexPath) -> Retained<NSCollectionViewItem> {
            self.tile_for(view, path)
        }
    }

    unsafe impl NSCollectionViewDelegateFlowLayout for Controller {
        /// Centres the tiles: what a row cannot use for one more is split between its two sides.
        #[unsafe(method(collectionView:layout:insetForSectionAtIndex:))]
        fn inset(&self, view: &NSCollectionView, _layout: &NSCollectionViewLayout, _section: NSInteger) -> NSEdgeInsets {
            let side = centred(seen_width(view), tiles::WIDTH, TILE_GAP, TILE_MARGIN);
            NSEdgeInsets { top: TILE_MARGIN, left: side, bottom: TILE_MARGIN, right: side }
        }
    }

    impl Controller {
        /// The icon view was resized. The layout asks for the insets only
        /// when it is told that it is out of date, which a new width makes it.
        #[unsafe(method(tilesResized:))]
        fn tiles_resized(&self, _notification: &NSNotification) {
            let Some(grid) = self.ivars().grid.get() else { return };
            let width = seen_width(grid);
            if self.ivars().width.replace(width) != width {
                if let Some(layout) = grid.collectionViewLayout() {
                    layout.invalidateLayout();
                }
            }
        }
    }

    unsafe impl NSCollectionViewDelegate for Controller {
        #[unsafe(method_id(collectionView:pasteboardWriterForItemAtIndexPath:))]
        fn tile_writer(&self, _view: &NSCollectionView, path: &NSIndexPath) -> Option<Retained<ProtocolObject<dyn NSPasteboardWriting>>> {
            self.tile(path.item() as usize).and_then(|node| writer_for(node.object()))
        }

        #[unsafe(method(collectionView:draggingSession:willBeginAtPoint:forItemsAtIndexPaths:))]
        fn tile_drag_begins(&self, _view: &NSCollectionView, _session: &NSDraggingSession, _at: NSPoint, _paths: &NSSet<NSIndexPath>) {
            with_shell(|shell| shell.promises.drag_began());
        }

        /// A line of text in place of a folder's contents is nothing to select.
        #[unsafe(method_id(collectionView:shouldSelectItemsAtIndexPaths:))]
        fn selectable_tiles(&self, _view: &NSCollectionView, paths: &NSSet<NSIndexPath>) -> Retained<NSSet<NSIndexPath>> {
            self.without_notes(paths)
        }

        #[unsafe(method(collectionView:didSelectItemsAtIndexPaths:))]
        fn tiles_selected(&self, _view: &NSCollectionView, _paths: &NSSet<NSIndexPath>) {
            self.chosen();
        }

        #[unsafe(method(collectionView:didDeselectItemsAtIndexPaths:))]
        fn tiles_deselected(&self, _view: &NSCollectionView, _paths: &NSSet<NSIndexPath>) {
            self.chosen();
        }
    }

    unsafe impl NSTextFieldDelegate for Controller {}

    unsafe impl NSMenuDelegate for Controller {
        /// A click with the secondary button selects the row under the
        /// pointer before the menu opens, so that the menu is about what was clicked.
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_opens(&self, _menu: &NSMenu) {
            self.select_clicked();
        }
    }

    unsafe impl NSOutlineViewDelegate for Controller {
        #[unsafe(method_id(outlineView:viewForTableColumn:item:))]
        fn view(&self, outline: &NSOutlineView, column: Option<&NSTableColumn>, item: &AnyObject) -> Option<Retained<NSView>> {
            self.view_for(outline, column, item)
        }

        #[unsafe(method(outlineView:shouldSelectItem:))]
        fn selectable(&self, _outline: &NSOutlineView, item: &AnyObject) -> bool {
            node(Some(item)).is_some_and(|node| node.ivars().kind != Kind::Note)
        }

        #[unsafe(method(outlineViewSelectionDidChange:))]
        fn selection_changed(&self, _notification: &NSNotification) {
            self.chosen();
        }
    }
);

/// The object a drag of a row carries.
fn writer_for(item: &AnyObject) -> Option<Retained<ProtocolObject<dyn NSPasteboardWriting>>> {
    let (name, source, size) = promised(node(Some(item))?)?;
    let is_dir = matches!(source, Source::Documents { is_dir: true, .. });
    let provider = with_shell(|shell| shell.promises.provider(&name, &type_identifier(&name, is_dir), source, size, 1))?;
    Some(ProtocolObject::from_retained(provider))
}

/// What dragging a row out promises: a name, where it comes from and its size as far as known.
fn promised(node: &Node) -> Option<(String, Source, u64)> {
    let ivars = node.ivars();
    let (is_dir, size) = match ivars.kind {
        Kind::Note => return None,
        Kind::File => (false, ivars.size.get()),
        Kind::App | Kind::Folder => (true, 0),
    };
    Some((ivars.name.clone(), Source::Documents { app: ivars.app.clone(), path: ivars.path.clone(), is_dir }, size))
}

/// How much of a name is selected when it is put up for typing, in the
/// units the text system counts in: of a file's name the part before the
/// extension, which is the part one retypes, and of a folder's all of it.
fn stem_length(node: &Node) -> usize {
    let ivars = node.ivars();
    stem(&ivars.name, ivars.kind == Kind::File).encode_utf16().count()
}

/// The part of a name before its extension; all of a folder's name, and of a name without one.
fn stem(name: &str, is_file: bool) -> &str {
    match extension(name).filter(|_| is_file) {
        Some(extension) => &name[..name.len() - extension.len() - 1],
        None => name,
    }
}

/// Where an app's own icon is kept among the icons. No file extension contains a slash.
fn app_icon_key(app: &str) -> String {
    format!("/app/{app}")
}

fn size_text(ivars: &NodeIvars) -> String {
    match ivars.kind {
        Kind::File => bytes(ivars.size.get()),
        Kind::App | Kind::Folder => "--".to_string(),
        Kind::Note => String::new(),
    }
}

impl Controller {
    fn new(mtm: MainThreadMarker) -> Retained<Controller> {
        let this = Self::alloc(mtm).set_ivars(Ivars {
            generation: Cell::new(0),
            roots: RefCell::new(Vec::new()),
            nodes: RefCell::new(HashMap::new()),
            next: Cell::new(1),
            outline: OnceCell::new(),
            icons: RefCell::new(HashMap::new()),
            pending: RefCell::new(None),
            quiet: Cell::new(false),
            grid: OnceCell::new(),
            look: Cell::new(Look::List),
            here: Cell::new(0),
            aimed: Cell::new(None),
            width: Cell::new(0.0),
        });
        // SAFETY: NSObject's `init` is the designated initializer of the superclass.
        unsafe { msg_send![super(this), init] }
    }

    /// Something was selected or let go of, in the list or in the icon view.
    fn chosen(&self) {
        let quiet = self.ivars().quiet.get();
        with_shell(|shell| {
            if !quiet {
                shell.status.clear_note();
            }
            shell.describe();
        });
    }

    /// The grid of the icon view, when that is what is showing.
    fn showing_grid(&self) -> Option<&Retained<NSCollectionView>> {
        let ivars = self.ivars();
        ivars.grid.get().filter(|_| ivars.look.get() == Look::Icons)
    }

    /// How many tiles the icon view has: the apps, or what is in the folder it is in.
    fn tile_count(&self) -> usize {
        let ivars = self.ivars();
        let here = ivars.here.get();
        if here == 0 {
            return ivars.roots.borrow().len();
        }
        let Some(folder) = ivars.nodes.borrow().get(&here).cloned() else { return 0 };
        self.ensure_read(&folder, true);
        let count = folder.ivars().children.borrow().as_ref().map_or(0, Vec::len);
        count
    }

    /// What the tile at a place shows.
    fn tile(&self, index: usize) -> Option<Retained<Node>> {
        let ivars = self.ivars();
        let here = ivars.here.get();
        if here == 0 {
            return ivars.roots.borrow().get(index).cloned();
        }
        let folder = ivars.nodes.borrow().get(&here).cloned()?;
        let child = folder.ivars().children.borrow().as_ref()?.get(index).cloned();
        child
    }

    /// The place of a thing among the tiles.
    fn tile_index(&self, wanted: u64) -> Option<usize> {
        (0..self.tile_count()).find(|&index| self.tile(index).is_some_and(|node| node.ivars().id == wanted))
    }

    fn tile_for(&self, view: &NSCollectionView, path: &NSIndexPath) -> Retained<NSCollectionViewItem> {
        let made = view.makeItemWithIdentifier_forIndexPath(&ns(TILE), path);
        let tile = match made.downcast::<Tile>() {
            Ok(tile) => tile,
            Err(other) => return other,
        };
        if let Some(node) = self.tile(path.item() as usize) {
            tile.show(&node, self.icon_for(&node).as_deref());
            if let Some(label) = tile.label() {
                // SAFETY: the controller lives as long as the grid, and so as long as its tiles.
                unsafe { label.setDelegate(Some(ProtocolObject::from_ref(self))) };
            }
        }
        Retained::into_super(tile)
    }

    fn without_notes(&self, paths: &NSSet<NSIndexPath>) -> Retained<NSSet<NSIndexPath>> {
        let kept: Vec<Retained<NSIndexPath>> =
            paths.iter().filter(|path| self.tile(path.item() as usize).is_some_and(|node| node.ivars().kind != Kind::Note)).collect();
        NSSet::from_retained_slice(&kept)
    }

    /// The folder things go into when they are dropped on, or added to, `node`:
    /// the node itself, or the folder it is in.
    fn folder_of(&self, node: &Node) -> Option<Retained<Node>> {
        if node.is_container() {
            return Some(node.retain());
        }
        self.ivars().nodes.borrow().get(&node.ivars().parent).cloned()
    }

    /// The tile under which `field` shows a name.
    fn tile_of(&self, field: &NSTextField) -> Option<(Retained<Tile>, usize)> {
        let grid = self.showing_grid()?;
        let tile = grid.visibleItems().iter().find_map(|item| item.downcast::<Tile>().ok().filter(|tile| tile.shows(field)))?;
        let index = grid.indexPathForItem(&tile)?.item() as usize;
        Some((tile, index))
    }

    /// Escape while the name under a tile is typed: the name stays as it was.
    fn cancels_tile_name(&self, control: &NSControl, command: Sel) -> bool {
        if command != sel!(cancelOperation:) {
            return false;
        }
        let Some(field) = control.downcast_ref::<NSTextField>() else { return false };
        let Some((tile, index)) = self.tile_of(field) else { return false };
        field.abortEditing();
        if let Some(node) = self.tile(index) {
            field.setStringValue(&ns(&node.ivars().name));
        }
        tile.settle();
        on_main(|shell| shell.files.keep_keyboard());
        true
    }

    /// A name was typed over: the file or folder is renamed on the phone.
    fn name_typed(&self, notification: &NSNotification) {
        let Some(field) = notification.object().and_then(|object| object.downcast::<NSTextField>().ok()) else { return };
        let node = match self.tile_of(&field) {
            Some((tile, index)) => {
                tile.settle();
                // The grid has the keyboard again once the name's editor has let go of it.
                on_main(|shell| shell.files.keep_keyboard());
                self.tile(index)
            }
            None => self.ivars().outline.get().and_then(|outline| {
                let row = outline.rowForView(&field);
                (row >= 0).then(|| outline.itemAtRow(row)).flatten().and_then(|item| item.downcast::<Node>().ok())
            }),
        };
        let Some(node) = node else { return };
        let ivars = node.ivars();
        let typed = field.stringValue().to_string();
        let name = typed.trim();
        let folder = self.ivars().nodes.borrow().get(&ivars.parent).cloned();
        let renamable = matches!(ivars.kind, Kind::File | Kind::Folder);
        let (Some(folder), true, false, false) = (folder, renamable, name.is_empty(), name == ivars.name) else {
            // Nothing to do: the name shown is the name it has.
            field.setStringValue(&ns(&ivars.name));
            return;
        };
        if let Some(problem) = transfer::name_problem(name) {
            field.setStringValue(&ns(&ivars.name));
            with_shell(|shell| shell.status.say(problem));
            return;
        }
        let folder = folder.ivars();
        rename(ivars.app.clone(), folder.path.clone(), ivars.name.clone(), name.to_string(), folder.id, self.ivars().generation.get());
    }

    fn select_clicked(&self) {
        // The icon view selects what is clicked itself, before it hands out the menu.
        if self.showing_grid().is_some() {
            return;
        }
        let Some(outline) = self.ivars().outline.get() else { return };
        let row = outline.clickedRow();
        if row >= 0 && !outline.isRowSelected(row) {
            outline.selectRowIndexes_byExtendingSelection(&NSIndexSet::indexSetWithIndex(row as usize), false);
        }
    }

    /// The folder a drop on a row of the list goes into. Below the rows it
    /// is the one that is selected, or that of the selected file, or the
    /// app there is only one of.
    fn drop_folder(&self, item: Option<&AnyObject>) -> Option<Retained<Node>> {
        if let Some(node) = node(item) {
            return self.folder_of(node);
        }
        let ivars = self.ivars();
        let outline = ivars.outline.get()?;
        if outline.numberOfSelectedRows() == 1 {
            let selected = outline.itemAtRow(outline.selectedRow()).and_then(|item| item.downcast::<Node>().ok())?;
            return self.folder_of(&selected);
        }
        let roots = ivars.roots.borrow();
        roots.first().filter(|_| roots.len() == 1).cloned()
    }

    fn accept_drop(&self, info: &ProtocolObject<dyn NSDraggingInfo>, item: Option<&AnyObject>) -> bool {
        let folder = self.drop_folder(item);
        with_shell(|shell| shell.status.set_hint(None));
        folder.is_some_and(|folder| folder.receive(&info.draggingPasteboard()))
    }

    fn view_for(&self, outline: &NSOutlineView, column: Option<&NSTableColumn>, item: &AnyObject) -> Option<Retained<NSView>> {
        let node = node(Some(item))?;
        let ivars = node.ivars();
        let column = column?.identifier().to_string();
        let cell = self.cell(outline, &column);
        // SAFETY: the cell's text field is the one `cell` gave it.
        let text = unsafe { cell.textField() }?;
        match column.as_str() {
            NAME => {
                text.setStringValue(&ns(&ivars.name));
                // A file's or a folder's name can be typed over; an app's can't.
                text.setEditable(matches!(ivars.kind, Kind::File | Kind::Folder));
                let colour = if ivars.kind == Kind::Note { NSColor::secondaryLabelColor() } else { NSColor::labelColor() };
                text.setTextColor(Some(&colour));
                // SAFETY: the cell's image view is the one `cell` gave it.
                if let Some(image) = unsafe { cell.imageView() } {
                    image.setImage(self.icon_for(node).as_deref());
                }
            }
            DATE => text.setStringValue(&ns(&date(ivars))),
            _ => text.setStringValue(&ns(&size_text(ivars))),
        }
        Some(Retained::into_super(cell))
    }

    /// Makes a row and, when it is a folder, files it under its number.
    fn add(&self, kind: Kind, app: &str, path: String, name: String, parent: u64, size: u64, created: u64) -> Retained<Node> {
        let ivars = self.ivars();
        let id = ivars.next.get();
        ivars.next.set(id + 1);
        let node = Node::new(
            self.mtm(),
            NodeIvars {
                id,
                kind,
                app: app.to_string(),
                path,
                name,
                parent,
                size: Cell::new(size),
                created: Cell::new(created),
                children: RefCell::new(None),
                asked: Cell::new(false),
            },
        );
        if node.is_container() {
            ivars.nodes.borrow_mut().insert(id, node.clone());
        }
        node
    }

    fn note(&self, text: &str) -> Retained<Node> {
        self.add(Kind::Note, "", String::new(), text.to_string(), 0, 0, 0)
    }

    /// Forgets a row and everything under it.
    fn forget(&self, node: &Node) {
        self.ivars().nodes.borrow_mut().remove(&node.ivars().id);
        let children = node.ivars().children.borrow_mut().take();
        for child in children.iter().flatten() {
            self.forget(child);
        }
    }

    /// Asks for a folder's contents the first time they are wanted. `now`
    /// says that the folder is being opened, not read ahead of that.
    fn ensure_read(&self, node: &Node, now: bool) {
        let ivars = node.ivars();
        let generation = self.ivars().generation.get();
        if !node.is_container() {
            return;
        }
        if ivars.asked.replace(true) {
            if now {
                hurry(generation, ivars.id);
            }
            return;
        }
        *ivars.children.borrow_mut() = Some(vec![self.note("Loading…")]);
        request(Request { generation, node: ivars.id, app: ivars.app.clone(), path: ivars.path.clone() }, now);
    }

    /// A folder's new rows, in the Finder's order. Rows that were there
    /// before stay the same objects, so open folders stay open.
    fn merge(&self, parent: &Node, rows: Vec<Row>) -> Vec<Retained<Node>> {
        let old = parent.ivars().children.borrow_mut().take().unwrap_or_default();
        let mut reusable: HashMap<(String, bool), Retained<Node>> = HashMap::new();
        for node in old {
            let ivars = node.ivars();
            if ivars.kind != Kind::Note {
                reusable.insert((ivars.name.clone(), ivars.kind == Kind::Folder), node.clone());
            }
        }
        let mut keyed: Vec<(Retained<NSString>, Row)> = rows.into_iter().map(|row| (ns(&row.name), row)).collect();
        keyed.sort_by(|a, b| a.0.localizedStandardCompare(&b.0).into());
        let parent = parent.ivars();
        let mut children = Vec::with_capacity(keyed.len());
        for (_, row) in keyed {
            let node = match reusable.remove(&(row.name.clone(), row.is_dir)) {
                Some(node) => {
                    node.ivars().size.set(row.size);
                    node.ivars().created.set(row.created);
                    node
                }
                None => {
                    let kind = if row.is_dir { Kind::Folder } else { Kind::File };
                    let path = afc::join(&parent.path, &row.name);
                    self.add(kind, &parent.app, path, row.name, parent.id, row.size, row.created)
                }
            };
            children.push(node);
        }
        for gone in reusable.values() {
            self.forget(gone);
        }
        children
    }

    fn cell(&self, outline: &NSOutlineView, identifier: &str) -> Retained<NSTableCellView> {
        let mtm = self.mtm();
        let key = ns(identifier);
        // SAFETY: no owner is passed, so no outlets are connected.
        let reused = unsafe { outline.makeViewWithIdentifier_owner(&key, None) };
        if let Some(cell) = reused.and_then(|view| view.downcast::<NSTableCellView>().ok()) {
            return cell;
        }
        let middle = NSAutoresizingMaskOptions::ViewMinYMargin | NSAutoresizingMaskOptions::ViewMaxYMargin;
        let cell = NSTableCellView::initWithFrame(NSTableCellView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(200.0, ROW)));
        cell.setIdentifier(Some(&key));
        let left = if identifier == NAME { 22.0 } else { 0.0 };
        let text = NSTextField::labelWithString(&ns(""), mtm);
        text.setFrame(NSRect::new(NSPoint::new(left, (ROW - 16.0) / 2.0), NSSize::new(200.0 - left, 16.0)));
        text.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | middle);
        if identifier == NAME {
            text.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
            // SAFETY: the controller lives as long as the list, and so as long as its cells.
            unsafe { text.setDelegate(Some(ProtocolObject::from_ref(self))) };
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
            let image = picture_view(mtm, NSRect::new(NSPoint::new(1.0, (ROW - 16.0) / 2.0), NSSize::new(16.0, 16.0)));
            image.setAutoresizingMask(middle);
            image.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
            decorative(&image);
            cell.addSubview(&image);
            // SAFETY: the image view is a subview of the cell.
            unsafe { cell.setImageView(Some(&image)) };
        }
        cell
    }

    fn icon_for(&self, node: &Node) -> Option<Retained<NSImage>> {
        let ivars = node.ivars();
        let key = match ivars.kind {
            Kind::Note => return None,
            Kind::App => match self.ivars().icons.borrow().get(&app_icon_key(&ivars.app)) {
                Some(own) => return Some(own.clone()),
                None => "/app".to_string(),
            },
            Kind::Folder => "/folder".to_string(),
            Kind::File => extension(&ivars.name).unwrap_or("").to_ascii_lowercase(),
        };
        if let Some(found) = self.ivars().icons.borrow().get(&key) {
            return Some(found.clone());
        }
        let made = match ivars.kind {
            // Until the app's own icon has come from the phone.
            Kind::App => NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("app.fill"), None)?,
            Kind::Folder => icon("", true)?,
            _ => icon(&ivars.name, false)?,
        };
        self.ivars().icons.borrow_mut().insert(key, made.clone());
        Some(made)
    }
}

/// What the date column says for a row.
fn date(ivars: &NodeIvars) -> String {
    match ivars.kind {
        Kind::Note => String::new(),
        Kind::App => "--".to_string(),
        _ if ivars.created.get() == 0 => "--".to_string(),
        _ => date_text(ivars.created.get() as f64 / 1e9),
    }
}

/// The files as the window holds them.
pub struct Files {
    /// Holds the list and, once it was asked for, the icon view.
    pub view: Retained<NSView>,
    scroll: Retained<NSScrollView>,
    outline: Retained<NSOutlineView>,
    /// The icon view's scroll view, made when the icon view is first asked for.
    tiles: OnceCell<Retained<NSScrollView>>,
    controller: Retained<Controller>,
    menu: RefCell<Option<Retained<NSMenu>>>,
    loaded: Cell<bool>,
    mtm: MainThreadMarker,
}

impl Files {
    pub fn new(mtm: MainThreadMarker, frame: NSRect, look: Look) -> Files {
        let outline = List::new(mtm, frame);
        let column = |identifier: &str, title: &str, width: f64, least: f64| {
            let column = NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), &ns(identifier));
            column.setTitle(&ns(title));
            column.setWidth(width);
            column.setMinWidth(least);
            outline.addTableColumn(&column);
            column
        };
        let name = column(NAME, "Name", (frame.size.width - 380.0).max(200.0), 160.0);
        // The heading sits over the numbers, which line up on the right.
        column(SIZE, "Size", 90.0, 70.0).headerCell().setAlignment(NSTextAlignment::Right);
        column(DATE, "Date Created", 200.0, 110.0);
        // SAFETY: the column was added to this list just above.
        unsafe { outline.setOutlineTableColumn(Some(&name)) };
        outline.setRowHeight(ROW);
        outline.setAllowsMultipleSelection(true);
        outline.setAllowsColumnReordering(false);
        // No striped rows: to fill them the system starts a drawing context on
        // the graphics card inside this process, which was measured at 6 MB.
        outline.setColumnAutoresizingStyle(NSTableViewColumnAutoresizingStyle::FirstColumnOnlyAutoresizingStyle);
        outline.setDraggingSourceOperationMask_forLocal(NSDragOperation::Copy, false);
        outline.setDraggingSourceOperationMask_forLocal(NSDragOperation::None, true);
        outline.registerForDraggedTypes(&incoming::drag_types());
        outline.setAccessibilityLabel(Some(&ns("Files")));

        let controller = Controller::new(mtm);
        let _ = controller.ivars().outline.set(outline.clone());
        // SAFETY: the controller lives as long as the list: both are held by `Files`.
        unsafe {
            outline.setDataSource(Some(ProtocolObject::from_ref(&*controller)));
            outline.setDelegate(Some(ProtocolObject::from_ref(&*controller)));
        }

        let whole = NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable;
        let view = NSView::initWithFrame(NSView::alloc(mtm), frame);
        view.setAutoresizingMask(whole);
        let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), view.bounds());
        scroll.setAutoresizingMask(whole);
        scroll.setHasVerticalScroller(true);
        scroll.setDocumentView(Some(&outline));
        view.addSubview(&scroll);
        // The name column takes whatever width the other two leave.
        outline.sizeToFit();
        let files = Files { view, scroll, outline, tiles: OnceCell::new(), controller, menu: RefCell::new(None), loaded: Cell::new(false), mtm };
        files.set_look(look);
        files
    }

    /// Makes the icon view, the first time it is asked for.
    fn make_tiles(&self) {
        if self.tiles.get().is_some() {
            return;
        }
        let mtm = self.mtm;
        let frame = self.view.bounds();
        let layout = NSCollectionViewFlowLayout::new(mtm);
        layout.setItemSize(NSSize::new(tiles::WIDTH, tiles::HEIGHT));
        layout.setMinimumInteritemSpacing(TILE_GAP);
        layout.setMinimumLineSpacing(TILE_GAP);

        let grid = Tiles::new(mtm, frame);
        grid.setCollectionViewLayout(Some(&layout));
        grid.setSelectable(true);
        grid.setAllowsMultipleSelection(true);
        grid.setAllowsEmptySelection(true);
        grid.setBackgroundColors(Some(&NSArray::from_slice(&[&*NSColor::clearColor()])));
        grid.setAccessibilityLabel(Some(&ns("Files")));
        // SAFETY: `Tile` is a collection view item class, registered under the identifier it is made with.
        unsafe { grid.registerClass_forItemWithIdentifier(Some(Tile::class()), &ns(TILE)) };
        grid.setDraggingSourceOperationMask_forLocal(NSDragOperation::Copy, false);
        grid.setDraggingSourceOperationMask_forLocal(NSDragOperation::None, true);
        grid.registerForDraggedTypes(&incoming::drag_types());
        grid.setDataSource(Some(ProtocolObject::from_ref(&*self.controller)));
        grid.setDelegate(Some(ProtocolObject::from_ref(&*self.controller)));
        if let Some(menu) = self.menu.borrow().as_ref() {
            // SAFETY: the menu's items go to the app delegate, which lives as long as the app.
            unsafe { grid.setMenu(Some(menu)) };
        }

        let scroll = NSScrollView::initWithFrame(NSScrollView::alloc(mtm), frame);
        scroll.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        scroll.setHasVerticalScroller(true);
        scroll.setDrawsBackground(false);
        scroll.setDocumentView(Some(&grid));
        scroll.setHidden(true);
        self.view.addSubview(&scroll);
        grid.setPostsFrameChangedNotifications(true);
        // SAFETY: the controller implements the selector and lives as long as the grid; the
        // name is a constant exported by AppKit.
        unsafe {
            NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
                self.controller.as_ref(),
                sel!(tilesResized:),
                Some(NSViewFrameDidChangeNotification),
                Some(grid.as_ref()),
            );
        }
        let _ = self.controller.ivars().grid.set(grid);
        let _ = self.tiles.set(scroll);
    }

    /// The grid of the icon view, when that is what is showing.
    fn grid(&self) -> Option<&Retained<NSCollectionView>> {
        self.controller.showing_grid()
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded.get()
    }

    pub fn look(&self) -> Look {
        self.controller.ivars().look.get()
    }

    /// Shows the files as a list or as icons. What is selected stays
    /// selected, and the folder it is in is the one that is then open.
    pub fn set_look(&self, look: Look) {
        let ivars = self.controller.ivars();
        if ivars.look.get() == look {
            return;
        }
        let selected = self.selected();
        ivars.look.set(look);
        ivars.quiet.set(true);
        match look {
            Look::Icons => {
                self.make_tiles();
                // The apps' own icons are wanted larger than the list shows them.
                if session::set_icon_side(LARGE_ICON) {
                    session::reload_icons(ivars.roots.borrow().iter().map(|root| root.ivars().app.clone()).collect());
                }
                if let Some(first) = selected.first() {
                    ivars.here.set(first.ivars().parent);
                }
                self.settle_here();
                self.reload_tiles(&selected);
                self.show_tile(selected.first().map(|node| node.ivars().id));
            }
            Look::List => {
                // The folder the icon view was in is opened in the list, so that the same things are in view.
                let mut chain = Vec::new();
                let mut id = ivars.here.get();
                while let Some(folder) = ivars.nodes.borrow().get(&id).cloned() {
                    id = folder.ivars().parent;
                    chain.push(folder);
                }
                for folder in chain.iter().rev() {
                    // SAFETY: the item is one of this list's own rows.
                    unsafe { self.outline.expandItem(Some(folder.object())) };
                }
                // SAFETY: the item is, or was, one of this list's own rows; one that is gone has no row.
                let row_of = |node: &Retained<Node>| unsafe { self.outline.rowForItem(Some(node.object())) };
                let rows = NSMutableIndexSet::new();
                for row in selected.iter().map(row_of).filter(|&row| row >= 0) {
                    rows.addIndex(row as usize);
                }
                self.outline.selectRowIndexes_byExtendingSelection(&rows, false);
                // What is selected is brought into view, or else the row of the folder the icon view was in.
                let seen = if rows.count() > 0 { rows.firstIndex() as NSInteger } else { chain.first().map_or(-1, row_of) };
                if seen >= 0 {
                    self.outline.scrollRowToVisible(seen);
                }
            }
        }
        ivars.quiet.set(false);
        self.scroll.setHidden(look != Look::List);
        if let Some(tiles) = self.tiles.get() {
            tiles.setHidden(look != Look::Icons);
        }
        if !self.view.isHiddenOrHasHiddenAncestor() {
            self.focus();
        }
    }

    /// The folder the icon view is in may be gone: then it is at the top again.
    fn settle_here(&self) {
        let ivars = self.controller.ivars();
        let here = ivars.here.get();
        if here != 0 && !ivars.nodes.borrow().contains_key(&here) {
            ivars.here.set(0);
        }
    }

    /// Reads the tiles again. Those of `keep` that are among them are selected, and nothing else.
    fn reload_tiles(&self, keep: &[Retained<Node>]) {
        let ivars = self.controller.ivars();
        let Some(grid) = ivars.grid.get() else { return };
        self.aim(None);
        grid.reloadData();
        let kept: HashSet<u64> = keep.iter().map(|node| node.ivars().id).collect();
        let paths: Vec<Retained<NSIndexPath>> = (0..self.controller.tile_count())
            .filter(|&index| !kept.is_empty() && self.controller.tile(index).is_some_and(|node| kept.contains(&node.ivars().id)))
            .map(|index| NSIndexPath::indexPathForItem_inSection(index as NSInteger, 0))
            .collect();
        grid.setSelectionIndexPaths(&NSSet::from_retained_slice(&paths));
    }

    /// Scrolls the icon view to a thing's tile, or to the top.
    fn show_tile(&self, wanted: Option<u64>) {
        let Some(grid) = self.controller.ivars().grid.get() else { return };
        match wanted.and_then(|wanted| self.controller.tile_index(wanted)) {
            Some(index) => {
                // The tiles are placed when the grid is next laid out; scrolling to one needs its place.
                grid.layoutSubtreeIfNeeded();
                let path = NSIndexPath::indexPathForItem_inSection(index as NSInteger, 0);
                grid.scrollToItemsAtIndexPaths_scrollPosition(&NSSet::from_retained_slice(&[path]), NSCollectionViewScrollPosition::NearestHorizontalEdge);
            }
            None => grid.scrollPoint(NSPoint::new(0.0, 0.0)),
        }
    }

    /// Shows another folder in the icon view; 0 is the top, where the apps
    /// are. With `select`, the tile of that thing is selected and in view.
    fn go(&self, id: u64, select: Option<u64>) {
        let ivars = self.controller.ivars();
        ivars.here.set(id);
        ivars.quiet.set(true);
        let keep: Vec<Retained<Node>> = select.and_then(|wanted| ivars.nodes.borrow().get(&wanted).cloned()).into_iter().collect();
        self.reload_tiles(&keep);
        ivars.quiet.set(false);
        self.show_tile(select);
    }

    /// The one selected thing, when it is a folder or an app.
    fn openable(&self) -> Option<Retained<Node>> {
        let mut selected = self.selected();
        let only = selected.pop().filter(|node| selected.is_empty() && node.is_container())?;
        // In the list, a folder that is open already has nothing more to show.
        // SAFETY: the item is one of this list's own rows.
        let open = self.grid().is_none() && unsafe { self.outline.isItemExpanded(Some(only.object())) };
        (!open).then_some(only)
    }

    pub fn can_open(&self) -> bool {
        self.openable().is_some()
    }

    /// Opens the selected folder: the icon view goes into it, the list shows what is in it.
    pub fn open_selected(&self) {
        let Some(folder) = self.openable() else { return };
        match self.grid() {
            Some(_) => self.go(folder.ivars().id, None),
            // SAFETY: the item is one of this list's own rows.
            None => unsafe { self.outline.expandItem(Some(folder.object())) },
        }
    }

    /// Whether the icon view is inside a folder, and so can go back out of it.
    pub fn can_go_up(&self) -> bool {
        self.grid().is_some() && self.controller.ivars().here.get() != 0
    }

    /// Goes back to the folder that holds the one the icon view is in, and selects that one there.
    pub fn go_up(&self) {
        if !self.can_go_up() {
            return;
        }
        let ivars = self.controller.ivars();
        let here = ivars.here.get();
        let parent = ivars.nodes.borrow().get(&here).map_or(0, |folder| folder.ivars().parent);
        self.go(parent, Some(here));
    }

    /// Where the icon view is: `VLC › Exports`. Empty at the top, and for the list.
    pub fn place(&self) -> String {
        if self.grid().is_none() {
            return String::new();
        }
        let ivars = self.controller.ivars();
        let mut names = Vec::new();
        let mut id = ivars.here.get();
        while let Some(folder) = ivars.nodes.borrow().get(&id).cloned() {
            names.push(folder.ivars().name.clone());
            id = folder.ivars().parent;
        }
        names.reverse();
        names.join(" › ")
    }

    /// Whether the tile at a place is a line of text, which is nothing to act on.
    pub fn is_note(&self, index: usize) -> bool {
        self.controller.tile(index).is_none_or(|node| node.ivars().kind == Kind::Note)
    }

    /// The folder a drop on the tile at `index`, or between the tiles, goes
    /// into: that tile when it is a folder, or else the folder that is
    /// open. With it, the place of the tile, or `None` for the open folder.
    fn drop_target(&self, index: Option<usize>) -> Option<(Option<usize>, Retained<Node>)> {
        if let Some(folder) = index.and_then(|index| self.controller.tile(index)).filter(|node| node.is_container()) {
            return Some((index, folder));
        }
        let ivars = self.controller.ivars();
        let folder = ivars.nodes.borrow().get(&ivars.here.get()).cloned().or_else(|| {
            // At the top none is open: the app there is only one of will do.
            let roots = ivars.roots.borrow();
            roots.first().filter(|_| roots.len() == 1).cloned()
        })?;
        Some((None, folder))
    }

    /// A drag from the Finder is over the icon view: over the tile at a
    /// place, or between the tiles. `None` when it has left. Lights up what
    /// a drop would go into, and says whether there is such a place.
    pub fn aim(&self, at: Option<Option<usize>>) -> bool {
        let target = at.and_then(|index| self.drop_target(index));
        let hint = at.map(|_| match &target {
            Some((_, folder)) => format!("Let go to copy into “{}” on the iPhone.", folder.ivars().name),
            None => NOWHERE.to_string(),
        });
        let aim = target.map(|(tile, _)| tile);
        let ivars = self.controller.ivars();
        let before = ivars.aimed.replace(aim);
        if before != aim {
            self.light(before, false);
            self.light(aim, true);
        }
        with_shell(|shell| shell.status.set_hint(hint.as_deref()));
        aim.is_some()
    }

    /// Lights up one tile, or the whole of the icon view for the folder that is open.
    fn light(&self, aim: Option<Option<usize>>, lit: bool) {
        let (Some(aim), Some(grid), Some(scroll)) = (aim, self.controller.ivars().grid.get(), self.tiles.get()) else { return };
        match aim {
            Some(index) => {
                let path = NSIndexPath::indexPathForItem_inSection(index as NSInteger, 0);
                if let Some(tile) = grid.itemAtIndexPath(&path).and_then(|item| item.downcast::<Tile>().ok()) {
                    tile.set_aimed(lit);
                }
            }
            None => {
                scroll.setWantsLayer(true);
                if let Some(layer) = scroll.layer() {
                    let accent = NSColor::controlAccentColor();
                    let accent = accent.colorUsingColorSpace(&NSColorSpace::sRGBColorSpace()).unwrap_or(accent);
                    layer.setBorderWidth(if lit { 3.0 } else { 0.0 });
                    layer.setBorderColor(if lit { Some(accent.CGColor()) } else { None }.as_deref());
                }
            }
        }
    }

    /// Files were dropped on the icon view, on the tile at `index` or between the tiles.
    pub fn drop_at(&self, index: Option<usize>, pasteboard: &NSPasteboard) -> bool {
        let target = self.drop_target(index);
        self.aim(None);
        target.is_some_and(|(_, folder)| folder.receive(pasteboard))
    }

    /// After a name under a tile was typed: the icon view has the keyboard again.
    pub fn keep_keyboard(&self) {
        let (Some(grid), Some(window)) = (self.grid(), self.view.window()) else { return };
        let typing = window.firstResponder().is_some_and(|responder| responder.downcast_ref::<NSText>().is_some());
        if !typing && window.attachedSheet().is_none() && !self.view.isHiddenOrHasHiddenAncestor() {
            window.makeFirstResponder(Some(grid));
        }
    }

    /// The number of apps.
    pub fn len(&self) -> usize {
        self.controller.ivars().roots.borrow().len()
    }

    /// Shows the apps of the phone attached as `generation`. When that phone
    /// is already shown, this is a refresh: the apps that are still there
    /// keep their rows, so the folders that were opened stay open, and
    /// every folder that was read is read again.
    pub fn set_apps(&self, generation: u64, apps: Vec<App>) {
        let ivars = self.controller.ivars();
        let selected = if self.grid().is_some() { self.selected() } else { Vec::new() };
        let mut kept: HashMap<String, Retained<Node>> = HashMap::new();
        if generation != 0 && generation == ivars.generation.get() {
            for root in ivars.roots.borrow_mut().drain(..) {
                kept.insert(root.ivars().app.clone(), root);
            }
        } else {
            ivars.nodes.borrow_mut().clear();
        }
        ivars.generation.set(generation);
        let roots: Vec<Retained<Node>> = apps
            .into_iter()
            .map(|app| match kept.remove(&app.id) {
                Some(root) => root,
                None => self.controller.add(Kind::App, &app.id, DOCUMENTS.to_string(), app.name, 0, 0, 0),
            })
            .collect();
        for gone in kept.values() {
            self.controller.forget(gone);
        }
        *ivars.roots.borrow_mut() = roots;
        self.loaded.set(true);
        ivars.quiet.set(true);
        self.outline.reloadData();
        self.settle_here();
        self.reload_tiles(&selected);
        ivars.quiet.set(false);
        let read: Vec<Retained<Node>> = ivars.nodes.borrow().values().filter(|node| node.ivars().asked.get()).cloned().collect();
        for node in read {
            let node = node.ivars();
            request(Request { generation, node: node.id, app: node.app.clone(), path: node.path.clone() }, false);
        }
        let ahead: Vec<Retained<Node>> = ivars.roots.borrow().iter().take(AHEAD).cloned().collect();
        for root in &ahead {
            self.controller.ensure_read(root, false);
        }
    }

    /// The phone is gone.
    pub fn clear(&self) {
        self.controller.ivars().pending.borrow_mut().take();
        self.set_apps(0, Vec::new());
        self.controller.ivars().icons.borrow_mut().retain(|key, _| !key.starts_with("/app/"));
        self.loaded.set(false);
    }

    /// An app's own icon came from the phone.
    pub fn set_icon(&self, generation: u64, app: &str, icon: &Picture) {
        let ivars = self.controller.ivars();
        if generation != ivars.generation.get() {
            return;
        }
        // Two pixels to a point, as on the screens these Macs have.
        self.show_icon(app, icon.image(icon.side() as f64 / 2.0));
    }

    /// A made-up app's icon, for screenshots.
    #[cfg(feature = "dev")]
    pub fn set_sample_icon(&self, app: &str, icon: Retained<NSImage>) {
        self.show_icon(app, icon);
    }

    fn show_icon(&self, app: &str, icon: Retained<NSImage>) {
        let ivars = self.controller.ivars();
        ivars.icons.borrow_mut().insert(app_icon_key(app), icon);
        let at = ivars.roots.borrow().iter().position(|node| node.ivars().app == app);
        let Some(at) = at else { return };
        let row = ivars.roots.borrow()[at].clone();
        // SAFETY: the item is one of this list's own rows.
        unsafe { self.outline.reloadItem(Some(row.object())) };
        if let (Some(grid), 0) = (ivars.grid.get(), ivars.here.get()) {
            let path = NSIndexPath::indexPathForItem_inSection(at as NSInteger, 0);
            if let Some(tile) = grid.itemAtIndexPath(&path).and_then(|item| item.downcast::<Tile>().ok()) {
                tile.show(&row, self.controller.icon_for(&row).as_deref());
            }
        }
    }

    /// A folder's contents came from the phone, or could not be read.
    pub fn listed(&self, generation: u64, id: u64, result: std::result::Result<Vec<Row>, String>) {
        let ivars = self.controller.ivars();
        if generation != ivars.generation.get() {
            return;
        }
        let Some(node) = ivars.nodes.borrow().get(&id).cloned() else { return };
        let children = match result {
            Ok(rows) => self.controller.merge(&node, rows),
            Err(message) => {
                let old = node.ivars().children.borrow_mut().take();
                for child in old.iter().flatten() {
                    self.controller.forget(child);
                }
                vec![self.controller.note(&format!("Couldn't read this folder: {message}"))]
            }
        };
        // The list remembers what is selected by the number of its row, and
        // the rows below a folder move when its contents change.
        let selected = self.selected();
        *node.ivars().children.borrow_mut() = Some(children);
        ivars.quiet.set(true);
        // SAFETY: the item is one of this list's own rows.
        unsafe { self.outline.reloadItem_reloadChildren(Some(node.object()), true) };
        if self.grid().is_some() {
            // The folder the icon view was in may be gone from the phone: then
            // it shows the one that was just read, which held it.
            let here = ivars.here.get();
            if here != 0 && !ivars.nodes.borrow().contains_key(&here) {
                ivars.here.set(id);
            }
            if ivars.here.get() == id {
                self.reload_tiles(&selected);
            }
        } else {
            let rows = NSMutableIndexSet::new();
            for node in &selected {
                // SAFETY: the item is, or was, one of this list's own rows; one that is gone has no row.
                let row = unsafe { self.outline.rowForItem(Some(node.object())) };
                if row >= 0 {
                    rows.addIndex(row as usize);
                }
            }
            if !rows.isEqualToIndexSet(&self.outline.selectedRowIndexes()) {
                self.outline.selectRowIndexes_byExtendingSelection(&rows, false);
            }
        }
        self.show_pending(&node);
        ivars.quiet.set(false);
        with_shell(|shell| shell.describe());
    }

    /// Selects the row that was waiting for this folder to be read, if it is there now.
    fn show_pending(&self, folder: &Node) {
        let ivars = self.controller.ivars();
        let wanted = ivars.pending.borrow().as_ref().filter(|pending| pending.folder == folder.ivars().id).map(|pending| (pending.name.clone(), pending.edit));
        let Some((name, edit)) = wanted else { return };
        let child = folder.ivars().children.borrow().as_ref().and_then(|children| children.iter().find(|child| child.ivars().name == name).cloned());
        // Not there: a reading that was under way before the row was made. The next one has it.
        let Some(child) = child else { return };
        ivars.pending.borrow_mut().take();
        if let Some(grid) = self.grid() {
            // The icon view has moved on to another folder since.
            let Some(index) = self.controller.tile_index(child.ivars().id).filter(|_| ivars.here.get() == folder.ivars().id) else { return };
            let path = NSIndexPath::indexPathForItem_inSection(index as NSInteger, 0);
            grid.setSelectionIndexPaths(&NSSet::from_retained_slice(&[path]));
            self.show_tile(Some(child.ivars().id));
            if edit {
                self.edit_tile(index, &child);
            }
            return;
        }
        // SAFETY: the item is one of this list's own rows.
        let row = unsafe { self.outline.rowForItem(Some(child.object())) };
        if row < 0 {
            return;
        }
        let only = NSIndexSet::indexSetWithIndex(row as usize);
        if !only.isEqualToIndexSet(&self.outline.selectedRowIndexes()) {
            self.outline.selectRowIndexes_byExtendingSelection(&only, false);
        }
        self.outline.scrollRowToVisible(row);
        if edit {
            self.edit_name(row, &child);
        }
    }

    /// Puts the name in a row up for typing. Of a file's name, the part
    /// before the extension is selected, which is the part one retypes.
    fn edit_name(&self, row: NSInteger, node: &Node) {
        self.outline.editColumn_row_withEvent_select(0, row, None, true);
        let editor = self.outline.window().and_then(|window| window.firstResponder()).and_then(|responder| responder.downcast::<NSText>().ok());
        if let Some(editor) = editor {
            editor.setSelectedRange(NSRange::new(0, stem_length(node)));
        }
    }

    /// Puts the name under a tile up for typing.
    fn edit_tile(&self, index: usize, node: &Node) {
        let Some(grid) = self.grid() else { return };
        // A tile is made when the grid is laid out with its place in view.
        grid.layoutSubtreeIfNeeded();
        let path = NSIndexPath::indexPathForItem_inSection(index as NSInteger, 0);
        if let Some(tile) = grid.itemAtIndexPath(&path).and_then(|item| item.downcast::<Tile>().ok()) {
            tile.edit(stem_length(node));
        }
    }

    /// Reads a folder again and then selects its row called `name`; with
    /// `edit`, that row's name is put up for typing.
    pub fn reveal(&self, generation: u64, id: u64, name: String, edit: bool) {
        let ivars = self.controller.ivars();
        if generation != ivars.generation.get() {
            return;
        }
        let Some(node) = ivars.nodes.borrow().get(&id).cloned() else { return };
        *ivars.pending.borrow_mut() = Some(Pending { folder: id, name, edit });
        // Opening a folder that was never read reads it; one that was is read again.
        let was_read = node.ivars().asked.get();
        if self.grid().is_some() {
            // A folder made in an app from the top is shown where it is: inside the app.
            if ivars.here.get() != id {
                self.go(id, None);
                with_shell(|shell| shell.describe());
            }
        } else {
            // SAFETY: the item is one of this list's own rows.
            unsafe { self.outline.expandItem(Some(node.object())) };
        }
        if was_read {
            let node = node.ivars();
            request(Request { generation, node: id, app: node.app.clone(), path: node.path.clone() }, true);
        }
    }

    /// The one selected thing, when it is a file or a folder: its name can be typed over.
    fn renamable(&self) -> Option<Retained<Node>> {
        let mut selected = self.selected();
        selected.pop().filter(|node| selected.is_empty() && matches!(node.ivars().kind, Kind::File | Kind::Folder))
    }

    pub fn can_rename(&self) -> bool {
        self.renamable().is_some()
    }

    /// Puts the name of what is selected up for typing.
    pub fn rename_selected(&self) {
        let Some(node) = self.renamable() else { return };
        if self.grid().is_some() {
            if let Some(index) = self.controller.tile_index(node.ivars().id) {
                self.edit_tile(index, &node);
            }
            return;
        }
        // SAFETY: the item is one of this list's own rows.
        let row = unsafe { self.outline.rowForItem(Some(node.object())) };
        if row >= 0 {
            self.edit_name(row, &node);
        }
    }

    /// Reads a folder of an app again, after something was copied into it.
    /// The phone may have been unplugged and connected again since, so it is
    /// looked for by its place, not by the number it had.
    pub fn reload_at(&self, app: &str, folder: &str) {
        let ivars = self.controller.ivars();
        let found = ivars.nodes.borrow().values().find(|node| node.ivars().app == app && node.ivars().path == folder).map(|node| node.ivars().id);
        if let Some(id) = found {
            self.reload(ivars.generation.get(), id);
        }
    }

    /// Reads a folder again.
    pub fn reload(&self, generation: u64, id: u64) {
        let ivars = self.controller.ivars();
        if generation != ivars.generation.get() {
            return;
        }
        let Some(node) = ivars.nodes.borrow().get(&id).cloned() else { return };
        let node = node.ivars();
        // A folder that was never opened is read when it is.
        if node.asked.get() {
            request(Request { generation, node: id, app: node.app.clone(), path: node.path.clone() }, true);
        }
    }

    /// How many of the rows in view can be opened and have no triangle to
    /// do it with, for the self-test: there should be none.
    #[cfg(feature = "dev")]
    pub fn rows_without_triangle(&self) -> usize {
        // SAFETY: the key is a constant string exported by AppKit.
        let key = unsafe { NSOutlineViewDisclosureButtonKey };
        let lacks_one = |row: &NSInteger| {
            let item = self.outline.itemAtRow(*row);
            let view = self.outline.rowViewAtRow_makeIfNecessary(*row, false);
            node(item.as_deref()).is_some_and(Node::is_container)
                && view.is_some_and(|view| !view.subviews().iter().any(|part| part.identifier().is_some_and(|name| name.isEqualToString(key))))
        };
        (0..self.outline.numberOfRows()).filter(lacks_one).count()
    }

    /// The row with this name.
    #[cfg(feature = "dev")]
    pub fn row_named(&self, name: &str) -> Option<usize> {
        let is_it = |row: &NSInteger| node(self.outline.itemAtRow(*row).as_deref()).is_some_and(|node| node.ivars().name == name);
        (0..self.outline.numberOfRows()).find(is_it).map(|row| row as usize)
    }

    /// What a drag of a row out of the list would carry.
    #[cfg(feature = "dev")]
    pub fn promise_at(&self, row: usize) -> Option<Retained<objc2_app_kit::NSFilePromiseProvider>> {
        let item = self.outline.itemAtRow(row as NSInteger)?;
        let writer = writer_for(&item)?;
        let writer: &AnyObject = (*writer).as_ref();
        writer.downcast_ref::<objc2_app_kit::NSFilePromiseProvider>().map(|provider| provider.retain())
    }

    /// Opens or closes a row, as a click on its triangle does.
    #[cfg(feature = "dev")]
    pub fn turn(&self, row: usize) {
        let Some(item) = self.outline.itemAtRow(row as NSInteger) else { return };
        // SAFETY: the item is one of this list's own rows.
        unsafe {
            if self.outline.isItemExpanded(Some(&item)) {
                self.outline.collapseItem(Some(&item));
            } else {
                self.outline.expandItem(Some(&item));
            }
        }
    }

    /// Opens the first `count` apps, for screenshots.
    #[cfg(feature = "dev")]
    pub fn open_first(&self, count: usize) {
        let roots: Vec<Retained<Node>> = self.controller.ivars().roots.borrow().iter().take(count).cloned().collect();
        for root in roots {
            // SAFETY: the item is one of this list's own rows.
            unsafe { self.outline.expandItem(Some(root.object())) };
        }
    }

    /// The app called `name`, for the self-test: its identifier, its
    /// documents folder and the number of its row.
    #[cfg(feature = "dev")]
    pub fn root_named(&self, name: &str) -> Option<(String, String, u64)> {
        let roots = self.controller.ivars().roots.borrow();
        let root = roots.iter().find(|node| node.ivars().name == name)?;
        let ivars = root.ivars();
        Some((ivars.app.clone(), ivars.path.clone(), ivars.id))
    }

    /// What is selected, from the top down.
    fn selected(&self) -> Vec<Retained<Node>> {
        if let Some(grid) = self.grid() {
            let mut places: Vec<usize> = grid.selectionIndexPaths().iter().map(|path| path.item() as usize).collect();
            places.sort_unstable();
            return places.into_iter().filter_map(|index| self.controller.tile(index)).collect();
        }
        let rows = self.outline.selectedRowIndexes();
        let mut nodes = Vec::new();
        let mut row = rows.firstIndex();
        while row != NSNotFound as usize {
            if let Some(node) = self.outline.itemAtRow(row as NSInteger).and_then(|item| item.downcast::<Node>().ok()) {
                nodes.push(node);
            }
            row = rows.indexGreaterThanIndex(row);
        }
        nodes
    }

    /// What is selected, as things to copy: name, source and size as far as known.
    pub fn selection(&self) -> Vec<(String, Source, u64)> {
        self.selected().iter().filter_map(|node| promised(node)).collect()
    }

    /// What is selected, as things to delete, and what to call them. `None`
    /// when nothing is selected, or when something selected can't be
    /// deleted: an app.
    pub fn doomed(&self) -> Option<(Vec<Doomed>, String)> {
        let selected = self.selected();
        let mut doomed = Vec::with_capacity(selected.len());
        for node in &selected {
            let ivars = node.ivars();
            let is_dir = match ivars.kind {
                Kind::File => false,
                Kind::Folder => true,
                Kind::App | Kind::Note => return None,
            };
            doomed.push(Doomed { app: ivars.app.clone(), path: ivars.path.clone(), name: ivars.name.clone(), is_dir, parent: ivars.parent });
        }
        let what = what(&doomed);
        (!doomed.is_empty()).then_some((doomed, what))
    }

    /// Lets go of the selection.
    pub fn deselect(&self) {
        // SAFETY: the sender is not used.
        unsafe {
            match self.grid() {
                Some(grid) => grid.deselectAll(None),
                None => self.outline.deselectAll(None),
            }
        }
    }

    /// The menu a click with the secondary button opens.
    pub fn set_menu(&self, menu: &NSMenu) {
        menu.setDelegate(Some(ProtocolObject::from_ref(&*self.controller)));
        // SAFETY: the menu's items go to the app delegate, which lives as long as the app.
        unsafe {
            self.outline.setMenu(Some(menu));
            if let Some(grid) = self.controller.ivars().grid.get() {
                grid.setMenu(Some(menu));
            }
        }
        *self.menu.borrow_mut() = Some(menu.retain());
    }

    /// Where "Add Files" and "New Folder" put things. In the list: the
    /// selected folder, or the folder of the selected file. In the icon
    /// view: the folder that is open, and at the top, where none is, the
    /// selected app. App, path and the folder's number.
    pub fn target(&self) -> Option<(String, String, u64)> {
        let ivars = self.controller.ivars();
        let first = self.selected().into_iter().next();
        let folder = match (self.grid().is_some(), ivars.here.get()) {
            (true, 0) => first.filter(|node| node.is_container())?,
            (true, here) => ivars.nodes.borrow().get(&here).cloned()?,
            (false, _) => first.and_then(|node| self.controller.folder_of(&node))?,
        };
        let ivars = folder.ivars();
        Some((ivars.app.clone(), ivars.path.clone(), ivars.id))
    }

    pub fn generation(&self) -> u64 {
        self.controller.ivars().generation.get()
    }

    /// What the status strip says about the files.
    pub fn summary(&self) -> String {
        let selected = self.selected();
        if selected.is_empty() {
            let ivars = self.controller.ivars();
            let here = ivars.nodes.borrow().get(&ivars.here.get()).cloned().filter(|_| self.grid().is_some());
            return match here {
                // Inside a folder of the icon view: what it holds.
                Some(folder) => {
                    let children = folder.ivars().children.borrow();
                    match children.iter().flatten().filter(|child| child.ivars().kind != Kind::Note).count() {
                        1 => "1 item".to_string(),
                        n => format!("{} items", count(n)),
                    }
                }
                None => match self.len() {
                    1 => "1 app takes files. Drag them onto it to copy them to the iPhone.".to_string(),
                    n => format!("{} apps take files. Drag files onto one to copy them to the iPhone.", count(n)),
                },
            };
        }
        let all_files = selected.iter().all(|node| node.ivars().kind == Kind::File);
        if all_files {
            let size: u64 = selected.iter().map(|node| node.ivars().size.get()).sum();
            format!("{} selected, {}", count(selected.len()), bytes(size))
        } else {
            format!("{} selected", count(selected.len()))
        }
    }

    pub fn focus(&self) {
        let Some(window) = self.view.window() else { return };
        match self.grid() {
            Some(grid) => window.makeFirstResponder(Some(grid)),
            None => window.makeFirstResponder(Some(&self.outline)),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_part_before_the_extension_is_what_one_retypes() {
        assert_eq!(stem("Notes.pdf", true), "Notes");
        assert_eq!(stem("Backup.tar.gz", true), "Backup.tar");
        assert_eq!(stem("README", true), "README");
        // A folder's name has no extension, whatever it looks like.
        assert_eq!(stem("Photos.old", false), "Photos.old");
        // The text system counts in units of which some characters take two.
        assert_eq!(stem("caf\u{e9}.txt", true).encode_utf16().count(), 4);
        assert_eq!(stem("\u{1F4F7}.jpg", true).encode_utf16().count(), 2);
    }
}

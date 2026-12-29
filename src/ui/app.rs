//! The application object's delegate: builds the menu and the window when
//! the app has launched, and receives the actions of the menu and the controls.

use super::gallery::{self as grid, choice};
use super::shell::{Shell, Tab};
use super::{ns, session, set_shell, thumbs, with_shell, Look, APP};
use lug::transfer;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationDelegate, NSApplicationTerminateReply, NSControlStateValueOff, NSControlStateValueOn,
    NSEventModifierFlags, NSImage, NSMenu, NSMenuItem, NSMenuToolbarItem, NSToolbar, NSToolbarDelegate, NSToolbarDisplayMode,
    NSToolbarFlexibleSpaceItemIdentifier, NSToolbarItem, NSWindow,
};
use objc2_foundation::{NSArray, NSNotification, NSObject, NSObjectProtocol, NSSet, NSString};
use std::cell::RefCell;
use std::thread;
use std::time::{Duration, Instant};

thread_local! {
    /// The menu items that arrange the gallery, in the menu bar and in the toolbar.
    static ARRANGING: RefCell<Vec<Retained<NSMenuItem>>> = const { RefCell::new(Vec::new()) };
    /// The two menu items "as Icons" and "as List".
    static LOOKS_ITEMS: RefCell<Vec<Retained<NSMenuItem>>> = const { RefCell::new(Vec::new()) };
}

/// The tags of those two.
const ICONS_TAG: isize = 0;
const LIST_TAG: isize = 1;

/// Puts the tick on "as Icons" or "as List", whichever the tab that is showing is shown as.
pub fn show_look(look: Look) {
    LOOKS_ITEMS.with(|items| {
        for item in items.borrow().iter() {
            let ticked = (item.tag() == LIST_TAG) == (look == Look::List);
            item.setState(if ticked { NSControlStateValueOn } else { NSControlStateValueOff });
        }
    });
}

/// Puts the ticks, and the names of the two directions, where the gallery's
/// arrangement has them. The menus are kept right at all times, not only
/// when they open: VoiceOver reads them without opening them.
pub fn show_arrangement(arrangement: lug::gallery::Arrangement) {
    ARRANGING.with(|items| {
        for item in items.borrow().iter() {
            let tag = item.tag();
            item.setState(if grid::is_chosen(tag, arrangement) { NSControlStateValueOn } else { NSControlStateValueOff });
            if let Some(title) = grid::title_for(tag, arrangement) {
                item.setTitle(&ns(title));
            }
        }
    });
}

/// The toolbar item that holds the two tabs.
const TABS: &str = "tabs";
/// The toolbar item that switches between icons and a list.
const LOOKS: &str = "looks";
/// The toolbar item that leaves the folder the icon view of the files is in.
const BACK: &str = "back";
/// The toolbar item with the menu for what the gallery shows and in which order.
const ARRANGE: &str = "arrange";
/// What that item is called.
const ARRANGE_TITLE: &str = "Filter and Sort";

/// The toolbar's items, in their order: icons or list first, then the way
/// out of a folder, the tabs in the middle, the gallery's menu at the far end.
fn toolbar_items() -> Retained<NSArray<NSString>> {
    // SAFETY: the identifier is a constant string exported by AppKit.
    NSArray::from_slice(&[&*ns(LOOKS), &*ns(BACK), &*ns(TABS), unsafe { NSToolbarFlexibleSpaceItemIdentifier }, &*ns(ARRANGE)])
}

/// Stops the copies in flight and waits until each has removed what it had
/// half written, on the Mac or on the phone, so that quitting leaves none.
fn stop_copies() {
    with_shell(|shell| shell.status.stop("Stopped."));
    let started = Instant::now();
    // A copy looks at the stop between two pieces, of which one takes about a tenth of a second.
    while transfer::in_flight() && started.elapsed() < Duration::from_secs(3) {
        thread::sleep(Duration::from_millis(10));
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LugDelegate"]
    pub struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl NSApplicationDelegate for Delegate {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn launched(&self, _notification: &NSNotification) {
            let mtm = self.mtm();
            let app = NSApplication::sharedApplication(mtm);
            // One window: no tab bar, and no menu items about tabs.
            NSWindow::setAllowsAutomaticWindowTabbing(false, mtm);
            self.build_menu(&app);
            set_shell(Shell::new(mtm, self.as_ref()));
            with_shell(|shell| {
                let toolbar = NSToolbar::initWithIdentifier(NSToolbar::alloc(mtm), &ns("main"));
                toolbar.setDelegate(Some(ProtocolObject::from_ref(self)));
                toolbar.setDisplayMode(NSToolbarDisplayMode::IconOnly);
                toolbar.setAllowsUserCustomization(false);
                toolbar.setCenteredItemIdentifiers(&NSSet::from_retained_slice(&[ns(TABS)]));
                shell.window.setToolbar(Some(&toolbar));
                shell.window.makeKeyAndOrderFront(None);
                show_arrangement(shell.gallery.arrangement());
                thumbs::start(shell.picture_side());
            });
            #[cfg(feature = "dev")]
            if with_shell(|shell| super::dev::start(shell, mtm)).unwrap_or(false) {
                return;
            }
            session::watch();
        }

        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn quits_with_its_window(&self, _app: &NSApplication) -> bool {
            true
        }

        #[unsafe(method(applicationShouldTerminate:))]
        fn quits(&self, _app: &NSApplication) -> NSApplicationTerminateReply {
            stop_copies();
            NSApplicationTerminateReply::TerminateNow
        }

        #[unsafe(method(applicationSupportsSecureRestorableState:))]
        fn restores_state_securely(&self, _app: &NSApplication) -> bool {
            true
        }
    }

    unsafe impl NSToolbarDelegate for Delegate {
        #[unsafe(method_id(toolbar:itemForItemIdentifier:willBeInsertedIntoToolbar:))]
        fn item(&self, _toolbar: &NSToolbar, identifier: &NSString, _inserted: bool) -> Option<Retained<NSToolbarItem>> {
            self.toolbar_item(identifier)
        }

        #[unsafe(method_id(toolbarDefaultItemIdentifiers:))]
        fn default_items(&self, _toolbar: &NSToolbar) -> Retained<NSArray<NSString>> {
            toolbar_items()
        }

        #[unsafe(method_id(toolbarAllowedItemIdentifiers:))]
        fn allowed_items(&self, _toolbar: &NSToolbar) -> Retained<NSArray<NSString>> {
            toolbar_items()
        }
    }

    impl Delegate {
        #[unsafe(method(tabChanged:))]
        fn tab_changed(&self, _sender: Option<&AnyObject>) {
            with_shell(|shell| shell.select_tab(if shell.tabs.selectedSegment() == 0 { Tab::Gallery } else { Tab::Files }));
        }

        #[unsafe(method(showGallery:))]
        fn show_gallery(&self, _sender: Option<&AnyObject>) {
            with_shell(|shell| shell.select_tab(Tab::Gallery));
        }

        #[unsafe(method(showFiles:))]
        fn show_files(&self, _sender: Option<&AnyObject>) {
            with_shell(|shell| shell.select_tab(Tab::Files));
        }

        #[unsafe(method(refresh:))]
        fn refresh(&self, _sender: Option<&AnyObject>) {
            with_shell(Shell::refresh);
        }

        #[unsafe(method(stopCopying:))]
        fn stop_copying(&self, _sender: Option<&AnyObject>) {
            with_shell(|shell| shell.status.stop("Stopped."));
        }

        #[unsafe(method(copyToFolder:))]
        fn copy_to_folder(&self, _sender: Option<&AnyObject>) {
            with_shell(Shell::copy_to_folder);
        }

        #[unsafe(method(addFiles:))]
        fn add_files(&self, _sender: Option<&AnyObject>) {
            with_shell(Shell::add_files);
        }

        #[unsafe(method(deleteFromPhone:))]
        fn delete_from_phone(&self, _sender: Option<&AnyObject>) {
            with_shell(Shell::delete_selection);
        }

        /// From the toolbar's switch between icons and a list.
        #[unsafe(method(lookChanged:))]
        fn look_changed(&self, _sender: Option<&AnyObject>) {
            with_shell(|shell| shell.set_look(if shell.looks.selectedSegment() == 0 { Look::Icons } else { Look::List }));
        }

        /// From the menu items "as Icons" and "as List"; the item's tag says which.
        #[unsafe(method(chooseLook:))]
        fn choose_look(&self, sender: Option<&AnyObject>) {
            if let Some(item) = sender.and_then(|sender| sender.downcast_ref::<NSMenuItem>()) {
                with_shell(|shell| shell.set_look(if item.tag() == LIST_TAG { Look::List } else { Look::Icons }));
            }
        }

        /// The two answers to a question in the status strip.
        #[unsafe(method(answerYes:))]
        fn answer_yes(&self, _sender: Option<&AnyObject>) {
            with_shell(|shell| shell.status.answer(true));
        }

        #[unsafe(method(answerNo:))]
        fn answer_no(&self, _sender: Option<&AnyObject>) {
            with_shell(|shell| shell.status.answer(false));
        }

        #[unsafe(method(openSelected:))]
        fn open_selected(&self, _sender: Option<&AnyObject>) {
            with_shell(Shell::open);
        }

        #[unsafe(method(enclosingFolder:))]
        fn enclosing_folder(&self, _sender: Option<&AnyObject>) {
            with_shell(Shell::go_up);
        }

        #[unsafe(method(newFolder:))]
        fn new_folder(&self, _sender: Option<&AnyObject>) {
            with_shell(Shell::new_folder);
        }

        #[unsafe(method(renameSelected:))]
        fn rename_selected(&self, _sender: Option<&AnyObject>) {
            with_shell(Shell::rename);
        }

        /// From the menu items that choose what the gallery shows and in
        /// which order; the item's tag says which one it is.
        #[unsafe(method(arrangeGallery:))]
        fn arrange_gallery(&self, sender: Option<&AnyObject>) {
            if let Some(item) = sender.and_then(|sender| sender.downcast_ref::<NSMenuItem>()) {
                with_shell(|shell| shell.arrange(item.tag()));
            }
        }

        /// Greys out the menu items that have nothing to act on.
        #[unsafe(method(validateMenuItem:))]
        fn validate(&self, item: &NSMenuItem) -> bool {
            self.is_enabled(item)
        }
    }
);

impl Delegate {
    pub fn new(mtm: MainThreadMarker) -> Retained<Delegate> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: NSObject's `init` is the designated initializer of the superclass.
        unsafe { msg_send![super(this), init] }
    }

    fn toolbar_item(&self, identifier: &NSString) -> Option<Retained<NSToolbarItem>> {
        let mtm = self.mtm();
        match identifier.to_string().as_str() {
            TABS => {
                let item = NSToolbarItem::initWithItemIdentifier(NSToolbarItem::alloc(mtm), identifier);
                item.setLabel(&ns("Show"));
                item.setToolTip(Some(&ns("Show the gallery or the files")));
                with_shell(|shell| item.setView(Some(&shell.tabs)));
                Some(item)
            }
            LOOKS => {
                let item = NSToolbarItem::initWithItemIdentifier(NSToolbarItem::alloc(mtm), identifier);
                item.setLabel(&ns("View"));
                with_shell(|shell| item.setView(Some(&shell.looks)));
                Some(item)
            }
            BACK => {
                let item = NSToolbarItem::initWithItemIdentifier(NSToolbarItem::alloc(mtm), identifier);
                item.setLabel(&ns("Enclosing Folder"));
                item.setToolTip(Some(&ns("Go to the folder that holds this one")));
                item.setImage(NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("chevron.backward"), Some(&ns("Enclosing Folder"))).as_deref());
                item.setBordered(true);
                // The window says when there is a folder to leave: see `Shell::describe`.
                item.setAutovalidates(false);
                let target: &AnyObject = self.as_ref();
                // SAFETY: the action is implemented by this delegate, which lives as long as the app.
                unsafe {
                    item.setTarget(Some(target));
                    item.setAction(Some(sel!(enclosingFolder:)));
                }
                with_shell(|shell| shell.set_back_item(item.clone()));
                Some(item)
            }
            ARRANGE => {
                let item = NSMenuToolbarItem::initWithItemIdentifier(NSMenuToolbarItem::alloc(mtm), identifier);
                item.setLabel(&ns(ARRANGE_TITLE));
                item.setToolTip(Some(&ns("Choose what the gallery shows, and in which order")));
                item.setImage(NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns("line.3.horizontal.decrease"), Some(&ns(ARRANGE_TITLE))).as_deref());
                let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &ns(ARRANGE_TITLE));
                menu.addItem(&NSMenuItem::sectionHeaderWithTitle(&ns("Show"), mtm));
                self.add_show_items(&menu);
                menu.addItem(&NSMenuItem::sectionHeaderWithTitle(&ns("Sort By"), mtm));
                self.add_sort_items(&menu);
                item.setMenu(&menu);
                item.setShowsIndicator(true);
                let item: Retained<NSToolbarItem> = Retained::into_super(item);
                with_shell(|shell| {
                    show_arrangement(shell.gallery.arrangement());
                    shell.set_arrange_item(item.clone());
                });
                Some(item)
            }
            _ => None,
        }
    }

    /// Adds a menu item that arranges the gallery; its tag says how.
    fn arranging(&self, menu: &NSMenu, title: &str, tag: isize) {
        let target: &AnyObject = self.as_ref();
        // SAFETY: the action is implemented by this delegate, which lives as long as the app.
        let item = unsafe {
            let item = menu.addItemWithTitle_action_keyEquivalent(&ns(title), Some(sel!(arrangeGallery:)), &ns(""));
            item.setTarget(Some(target));
            item
        };
        item.setTag(tag);
        ARRANGING.with(|items| items.borrow_mut().push(item));
    }

    fn add_show_items(&self, menu: &NSMenu) {
        self.arranging(menu, "Photos and Videos", choice::ALL);
        self.arranging(menu, "Photos Only", choice::PHOTOS);
        self.arranging(menu, "Videos Only", choice::VIDEOS);
    }

    fn add_sort_items(&self, menu: &NSMenu) {
        self.arranging(menu, "Date", choice::DATE);
        self.arranging(menu, "Name", choice::NAME);
        self.arranging(menu, "Size", choice::SIZE);
        menu.addItem(&NSMenuItem::separatorItem(self.mtm()));
        // What these two are called follows the order: see `show_arrangement`.
        self.arranging(menu, grid::direction_title(lug::gallery::Sort::Date, false), choice::FORWARD);
        self.arranging(menu, grid::direction_title(lug::gallery::Sort::Date, true), choice::REVERSED);
    }

    fn is_enabled(&self, item: &NSMenuItem) -> bool {
        let Some(action) = item.action() else { return true };
        with_shell(|shell| {
            if action == sel!(copyToFolder:) {
                shell.has_selection() && !shell.has_sheet()
            } else if action == sel!(addFiles:) {
                shell.add_target().is_some() && !shell.has_sheet()
            } else if action == sel!(deleteFromPhone:) {
                shell.can_delete()
            } else if action == sel!(newFolder:) {
                shell.can_make_folder()
            } else if action == sel!(renameSelected:) {
                shell.can_rename()
            } else if action == sel!(openSelected:) {
                shell.can_open()
            } else if action == sel!(enclosingFolder:) {
                shell.can_go_up()
            } else if action == sel!(arrangeGallery:) {
                shell.tab() == Tab::Gallery
            } else if action == sel!(stopCopying:) {
                shell.status.is_copying()
            } else if action == sel!(refresh:) {
                session::phone().is_some()
            } else {
                true
            }
        })
        .unwrap_or(true)
    }

    fn build_menu(&self, app: &NSApplication) {
        let mtm = self.mtm();
        let target: &AnyObject = self.as_ref();
        let bar = NSMenu::initWithTitle(NSMenu::alloc(mtm), &ns(""));
        // `mine` items go to this delegate; the others to whatever has the keyboard.
        let add = |menu: &NSMenu, title: &str, action: Sel, key: &str, mine: bool| {
            // SAFETY: the action is implemented by AppKit's responders or by this delegate.
            let item = unsafe { menu.addItemWithTitle_action_keyEquivalent(&ns(title), Some(action), &ns(key)) };
            if mine {
                // SAFETY: the delegate lives as long as the app.
                unsafe { item.setTarget(Some(target)) };
            }
            item
        };
        let submenu = |title: &str| {
            let item = NSMenuItem::new(mtm);
            let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &ns(title));
            item.setSubmenu(Some(&menu));
            bar.addItem(&item);
            menu
        };

        let main = submenu(APP);
        add(&main, &format!("About {APP}"), sel!(orderFrontStandardAboutPanel:), "", false);
        main.addItem(&NSMenuItem::separatorItem(mtm));
        add(&main, &format!("Hide {APP}"), sel!(hide:), "h", false);
        let others = add(&main, "Hide Others", sel!(hideOtherApplications:), "h", false);
        others.setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Option);
        add(&main, "Show All", sel!(unhideAllApplications:), "", false);
        main.addItem(&NSMenuItem::separatorItem(mtm));
        add(&main, &format!("Quit {APP}"), sel!(terminate:), "q", false);

        let file = submenu("File");
        // A capital letter stands for the key with Shift.
        add(&file, "New Folder", sel!(newFolder:), "N", true);
        // Command-Down, as in the Finder. A double click does the same in the icon view.
        add(&file, "Open", sel!(openSelected:), "\u{F701}", true);
        file.addItem(&NSMenuItem::separatorItem(mtm));
        add(&file, "Copy to Folder…", sel!(copyToFolder:), "s", true);
        add(&file, "Add Files…", sel!(addFiles:), "o", true);
        file.addItem(&NSMenuItem::separatorItem(mtm));
        // In the list, Return does the same, as in the Finder.
        add(&file, "Rename", sel!(renameSelected:), "", true);
        // Command-Delete, as in the Finder. The Delete key alone does the same in the lists.
        add(&file, "Delete from iPhone…", sel!(deleteFromPhone:), "\u{8}", true);
        file.addItem(&NSMenuItem::separatorItem(mtm));
        add(&file, "Refresh", sel!(refresh:), "r", true);
        add(&file, "Stop Copying", sel!(stopCopying:), ".", true);
        file.addItem(&NSMenuItem::separatorItem(mtm));
        add(&file, "Close Window", sel!(performClose:), "w", false);

        // For the name of a file or folder while it is typed, and Select All for the lists too.
        let edit = submenu("Edit");
        add(&edit, "Undo", sel!(undo:), "z", false);
        add(&edit, "Redo", sel!(redo:), "Z", false);
        edit.addItem(&NSMenuItem::separatorItem(mtm));
        add(&edit, "Cut", sel!(cut:), "x", false);
        add(&edit, "Copy", sel!(copy:), "c", false);
        add(&edit, "Paste", sel!(paste:), "v", false);
        add(&edit, "Select All", sel!(selectAll:), "a", false);

        let view = submenu("View");
        add(&view, "Gallery", sel!(showGallery:), "1", true);
        add(&view, "Files", sel!(showFiles:), "2", true);
        view.addItem(&NSMenuItem::separatorItem(mtm));
        for (title, key, tag) in [("as Icons", "1", ICONS_TAG), ("as List", "2", LIST_TAG)] {
            let item = add(&view, title, sel!(chooseLook:), key, true);
            item.setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Option);
            item.setTag(tag);
            LOOKS_ITEMS.with(|items| items.borrow_mut().push(item));
        }
        view.addItem(&NSMenuItem::separatorItem(mtm));
        // Command-Up, as in the Finder.
        add(&view, "Enclosing Folder", sel!(enclosingFolder:), "\u{F700}", true);
        view.addItem(&NSMenuItem::separatorItem(mtm));
        self.add_show_items(&view);
        view.addItem(&NSMenuItem::separatorItem(mtm));
        let sort = NSMenuItem::new(mtm);
        sort.setTitle(&ns("Sort By"));
        let orders = NSMenu::initWithTitle(NSMenu::alloc(mtm), &ns("Sort By"));
        self.add_sort_items(&orders);
        sort.setSubmenu(Some(&orders));
        view.addItem(&sort);

        let window = submenu("Window");
        add(&window, "Minimize", sel!(performMiniaturize:), "m", false);
        add(&window, "Zoom", sel!(performZoom:), "", false);
        app.setWindowsMenu(Some(&window));

        app.setMainMenu(Some(&bar));
    }
}

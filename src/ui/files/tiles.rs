//! The icon view of the files: one folder at a time, a tile for each thing
//! in it. The tiles themselves and the grid they sit in.

use super::super::shell::Shell;
use super::super::{bytes, decorative, is_arrow_key, is_delete_key, ns, picture_view, select_first, with_shell};
use super::{is_return_key, Kind, Node};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSAccessibilityGroupRole, NSCollectionView, NSCollectionViewItem, NSColor, NSColorSpace, NSDragOperation, NSDraggingInfo, NSEvent, NSFont,
    NSImage, NSImageScaling, NSImageView, NSIndexPathNSCollectionViewAdditions, NSMenu, NSResponder, NSTextAlignment, NSTextField, NSView,
};
use objc2_foundation::{NSBundle, NSIndexPath, NSInteger, NSObject, NSObjectProtocol, NSPoint, NSRange, NSRect, NSSet, NSSize, NSString};
use std::cell::{Cell, OnceCell};

/// The size of a tile, and of the icon in it.
pub const WIDTH: f64 = 112.0;
pub const HEIGHT: f64 = 108.0;
pub const ICON: f64 = 56.0;

#[derive(Default)]
pub struct TileIvars {
    icon: OnceCell<Retained<NSImageView>>,
    label: OnceCell<Retained<NSTextField>>,
    /// A drag is over it, and what is dropped would go into it.
    aimed: Cell<bool>,
}

define_class!(
    /// One tile: an icon with a name under it.
    #[unsafe(super(NSCollectionViewItem))]
    #[thread_kind = MainThreadOnly]
    #[name = "LugTile"]
    #[ivars = TileIvars]
    pub struct Tile;

    impl Tile {
        #[unsafe(method_id(initWithNibName:bundle:))]
        fn init_with_nib(this: Allocated<Self>, name: Option<&NSString>, bundle: Option<&NSBundle>) -> Retained<Self> {
            let this = this.set_ivars(TileIvars::default());
            // SAFETY: this is the designated initializer of the superclass.
            unsafe { msg_send![super(this), initWithNibName: name, bundle: bundle] }
        }

        #[unsafe(method(loadView))]
        fn load_view(&self) {
            let mtm = self.mtm();
            let root = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WIDTH, HEIGHT)));
            root.setWantsLayer(true);
            if let Some(layer) = root.layer() {
                layer.setCornerRadius(8.0);
            }

            let top = HEIGHT - 8.0 - ICON;
            let icon = picture_view(mtm, NSRect::new(NSPoint::new(((WIDTH - ICON) / 2.0).floor(), top), NSSize::new(ICON, ICON)));
            // The icons of the kinds of files are kept small; here they are shown larger.
            icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
            icon.setContentTintColor(Some(&NSColor::secondaryLabelColor()));
            decorative(&icon);
            root.addSubview(&icon);

            // Two lines for the name; a longer one ends in an ellipsis and is in the tile's tip in full.
            let label = NSTextField::wrappingLabelWithString(&ns(""), mtm);
            label.setSelectable(false);
            label.setAlignment(NSTextAlignment::Center);
            label.setFont(Some(&NSFont::systemFontOfSize(12.0)));
            label.setMaximumNumberOfLines(2);
            if let Some(cell) = label.cell() {
                cell.setTruncatesLastVisibleLine(true);
            }
            label.setFrame(NSRect::new(NSPoint::new(4.0, 5.0), NSSize::new(WIDTH - 8.0, top - 4.0 - 5.0)));
            root.addSubview(&label);
            root.setAccessibilityElement(true);
            // SAFETY: the role is a constant string exported by AppKit.
            root.setAccessibilityRole(Some(unsafe { NSAccessibilityGroupRole }));

            self.setView(&root);
            let ivars = self.ivars();
            let _ = ivars.icon.set(icon);
            let _ = ivars.label.set(label);
        }

        #[unsafe(method(setSelected:))]
        fn set_selected(&self, selected: bool) {
            // SAFETY: forwards the same message to the superclass.
            let _: () = unsafe { msg_send![super(self), setSelected: selected] };
            self.paint();
        }

        #[unsafe(method(prepareForReuse))]
        fn prepare_for_reuse(&self) {
            // SAFETY: forwards the same message to the superclass.
            let _: () = unsafe { msg_send![super(self), prepareForReuse] };
            self.ivars().aimed.set(false);
            self.settle();
            self.paint();
        }
    }
);

impl Tile {
    /// Shows whether the tile is selected, or about to take a drop.
    fn paint(&self) {
        let Some(layer) = self.view().layer() else { return };
        let aimed = self.ivars().aimed.get();
        let accent = NSColor::controlAccentColor();
        let accent = accent.colorUsingColorSpace(&NSColorSpace::sRGBColorSpace()).unwrap_or(accent);
        let fill = if aimed {
            0.34
        } else if self.isSelected() {
            0.22
        } else {
            0.0
        };
        let filled = (fill > 0.0).then(|| accent.colorWithAlphaComponent(fill).CGColor());
        layer.setBackgroundColor(filled.as_deref());
        layer.setBorderWidth(if aimed { 2.0 } else { 0.0 });
        layer.setBorderColor(if aimed { Some(accent.CGColor()) } else { None }.as_deref());
    }

    /// Makes the tile show a file, a folder, an app, or a line of text.
    pub fn show(&self, node: &Node, image: Option<&NSImage>) {
        let ivars = node.ivars();
        let name = &ivars.name;
        let (says, tip) = match ivars.kind {
            Kind::App => (format!("App {name}"), name.clone()),
            Kind::Folder => (format!("Folder {name}"), name.clone()),
            Kind::File => {
                let size = bytes(ivars.size.get());
                (format!("File {name}, {size}"), format!("{name}\n{size}"))
            }
            Kind::Note => (name.clone(), String::new()),
        };
        let view = self.view();
        view.setToolTip((!tip.is_empty()).then(|| ns(&tip)).as_deref());
        view.setAccessibilityLabel(Some(&ns(&says)));
        if let Some(icon) = self.ivars().icon.get() {
            icon.setImage(image);
        }
        if let Some(label) = self.ivars().label.get() {
            label.setStringValue(&ns(name));
            let colour = if ivars.kind == Kind::Note { NSColor::secondaryLabelColor() } else { NSColor::labelColor() };
            label.setTextColor(Some(&colour));
        }
        self.paint();
    }

    pub fn label(&self) -> Option<&Retained<NSTextField>> {
        self.ivars().label.get()
    }

    /// Whether `field` is the name under this tile.
    pub fn shows(&self, field: &NSTextField) -> bool {
        self.label().is_some_and(|label| std::ptr::eq::<NSTextField>(&**label, field))
    }

    pub fn set_aimed(&self, aimed: bool) {
        if self.ivars().aimed.replace(aimed) != aimed {
            self.paint();
        }
    }

    /// Puts the name up for typing, with its first `select` characters selected.
    pub fn edit(&self, select: usize) {
        let Some(label) = self.label() else { return };
        label.setEditable(true);
        label.setDrawsBackground(true);
        label.setBackgroundColor(Some(&NSColor::textBackgroundColor()));
        // SAFETY: the sender is not used.
        unsafe { label.selectText(None) };
        if let Some(editor) = label.currentEditor() {
            editor.setSelectedRange(NSRange::new(0, select));
        }
    }

    /// The name is a label again, after it was typed over or left alone.
    pub fn settle(&self) {
        let Some(label) = self.label() else { return };
        if label.isEditable() {
            label.setEditable(false);
            label.setSelectable(false);
            label.setDrawsBackground(false);
        }
    }
}

define_class!(
    /// The grid of tiles. A double click opens a folder, Return puts a name
    /// up for typing, the Delete key asks to delete what is selected, and
    /// what is dragged in from the Finder goes into the folder under the
    /// pointer, or else into the folder that is open.
    #[unsafe(super(NSCollectionView, NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LugTiles"]
    pub struct Tiles;

    unsafe impl NSObjectProtocol for Tiles {}

    impl Tiles {
        #[unsafe(method_id(menuForEvent:))]
        fn menu_for(&self, event: &NSEvent) -> Option<Retained<NSMenu>> {
            self.menu_at(event)
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            if is_delete_key(event) {
                with_shell(Shell::delete_selection);
            } else if is_return_key(event) && with_shell(Shell::can_rename) == Some(true) {
                with_shell(Shell::rename);
            } else if is_arrow_key(event) && self.selectionIndexPaths().is_empty() {
                select_first(self);
            } else {
                // SAFETY: the superclass handles every other key, as it would without this class.
                let _: () = unsafe { msg_send![super(self), keyDown: event] };
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            // SAFETY: the superclass selects and starts drags, as it would without this class.
            let _: () = unsafe { msg_send![super(self), mouseDown: event] };
            if event.clickCount() == 2 && self.index_at(event.locationInWindow()).is_some() {
                with_shell(Shell::open);
            }
        }

        #[unsafe(method(draggingEntered:))]
        fn dragging_entered(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            self.aim(info)
        }

        #[unsafe(method(draggingUpdated:))]
        fn dragging_updated(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
            self.aim(info)
        }

        #[unsafe(method(draggingExited:))]
        fn dragging_exited(&self, _info: Option<&AnyObject>) {
            with_shell(|shell| shell.files.aim(None));
        }

        #[unsafe(method(draggingEnded:))]
        fn dragging_ended(&self, _info: Option<&AnyObject>) {
            with_shell(|shell| shell.files.aim(None));
        }

        #[unsafe(method(prepareForDragOperation:))]
        fn prepare(&self, _info: Option<&AnyObject>) -> bool {
            true
        }

        #[unsafe(method(performDragOperation:))]
        fn perform(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
            self.take(info)
        }

        #[unsafe(method(concludeDragOperation:))]
        fn conclude(&self, _info: Option<&AnyObject>) {}
    }
);

impl Tiles {
    pub fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<NSCollectionView> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: `initWithFrame:` is the designated initializer of the superclass.
        let this: Retained<Tiles> = unsafe { msg_send![super(this), initWithFrame: frame] };
        Retained::into_super(this)
    }

    /// The place of the tile at a point of the window, if one is there.
    fn index_at(&self, in_window: NSPoint) -> Option<usize> {
        let point = self.convertPoint_fromView(in_window, None);
        self.indexPathForItemAtPoint(point).map(|path| path.item() as usize)
    }

    /// Lights up what a drop would go into and says whether it would be taken.
    fn aim(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> NSDragOperation {
        // A drag that began in this window has nowhere to go inside it.
        let at = info.draggingSource().is_none().then(|| self.index_at(info.draggingLocation()));
        if with_shell(|shell| shell.files.aim(at)) == Some(true) {
            NSDragOperation::Copy
        } else {
            NSDragOperation::None
        }
    }

    fn take(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> bool {
        if info.draggingSource().is_some() {
            return false;
        }
        let index = self.index_at(info.draggingLocation());
        with_shell(|shell| shell.files.drop_at(index, &info.draggingPasteboard())) == Some(true)
    }

    fn menu_at(&self, event: &NSEvent) -> Option<Retained<NSMenu>> {
        match self.index_at(event.locationInWindow()) {
            Some(index) => {
                let path = NSIndexPath::indexPathForItem_inSection(index as NSInteger, 0);
                if !self.selectionIndexPaths().containsObject(&path) {
                    // A line of text is nothing to act on.
                    if with_shell(|shell| shell.files.is_note(index)) != Some(false) {
                        return None;
                    }
                    self.setSelectionIndexPaths(&NSSet::from_retained_slice(&[path]));
                }
            }
            // Between the tiles the menu is about the folder that is open. At the top none is.
            None => {
                if with_shell(|shell| shell.files.can_go_up()) != Some(true) {
                    return None;
                }
                // SAFETY: the sender is not used.
                unsafe { self.deselectAll(None) };
            }
        }
        with_shell(|shell| {
            shell.status.clear_note();
            shell.describe();
        });
        self.menu()
    }
}

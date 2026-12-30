//! The settings. There is one: the theme, which is the Mac's own unless
//! light or dark is chosen. They open under the gear in the toolbar, with a
//! click on it or with Command-Comma, and what is chosen is used at once.

use super::{ns, with_shell};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAccessibility, NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication, NSEvent, NSEventType, NSImage, NSPopover,
    NSPopoverBehavior, NSPopoverDelegate, NSSegmentSwitchTracking, NSSegmentedControl, NSTextField, NSToolbarItem, NSView, NSViewController,
};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSUserDefaults};
use std::cell::{Cell, OnceCell, RefCell};
use std::time::{Duration, Instant};

/// The name the theme is remembered under.
const THEME: &str = "Theme";
/// The space around what is in the panel, and between the label and the choice.
const MARGIN: f64 = 16.0;
const GAP: f64 = 12.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Theme {
    /// Whatever the Mac is set to, also when that changes.
    System,
    Light,
    Dark,
}

/// In the order in which they are offered.
const THEMES: [Theme; 3] = [Theme::System, Theme::Light, Theme::Dark];

impl Theme {
    fn title(self) -> &'static str {
        match self {
            Theme::System => "System",
            Theme::Light => "Light",
            Theme::Dark => "Dark",
        }
    }

    fn symbol(self) -> &'static str {
        match self {
            Theme::System => "circle.lefthalf.filled",
            Theme::Light => "sun.max",
            Theme::Dark => "moon",
        }
    }

    /// The word it is remembered by.
    fn word(self) -> &'static str {
        match self {
            Theme::System => "system",
            Theme::Light => "light",
            Theme::Dark => "dark",
        }
    }

    /// The theme remembered as `word`: the Mac's own when that says nothing.
    fn from_word(word: Option<&str>) -> Theme {
        THEMES.into_iter().find(|theme| Some(theme.word()) == word).unwrap_or(Theme::System)
    }

    fn remembered() -> Theme {
        let word = NSUserDefaults::standardUserDefaults().stringForKey(&ns(THEME)).map(|word| word.to_string());
        Theme::from_word(word.as_deref())
    }

    fn apply(self, mtm: MainThreadMarker) {
        // SAFETY: the names are constant strings exported by AppKit.
        let name = match self {
            Theme::System => None,
            Theme::Light => Some(unsafe { NSAppearanceNameAqua }),
            Theme::Dark => Some(unsafe { NSAppearanceNameDarkAqua }),
        };
        NSApplication::sharedApplication(mtm).setAppearance(name.and_then(NSAppearance::appearanceNamed).as_deref());
    }
}

define_class!(
    /// What is in the panel. The arrow keys go from theme to theme, and
    /// Return or Esc closes it, whether or not the Mac lets the keyboard
    /// into buttons.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "LugSettings"]
    #[ivars = OnceCell<Retained<NSSegmentedControl>>]
    struct Contents;

    impl Contents {
        #[unsafe(method(acceptsFirstResponder))]
        fn takes_keys(&self) -> bool {
            true
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            match event.keyCode() {
                LEFT => self.step(-1),
                RIGHT => self.step(1),
                RETURN | ENTER | ESC => {
                    close();
                }
                // SAFETY: the superclass implements this method.
                _ => unsafe { msg_send![super(self), keyDown: event] },
            }
        }
    }
);

/// The keyboard's codes for these keys.
const LEFT: u16 = 123;
const RIGHT: u16 = 124;
const RETURN: u16 = 36;
const ENTER: u16 = 76;
const ESC: u16 = 53;

impl Contents {
    /// Chooses the theme that many places further on, if there is one.
    fn step(&self, by: isize) {
        let Some(choice) = self.ivars().get() else { return };
        let place = choice.selectedSegment() + by;
        if (0..choice.segmentCount()).contains(&place) {
            choice.setSelectedSegment(place);
            choose(self.mtm(), place);
        }
    }
}

thread_local! {
    /// The gear in the toolbar.
    static GEAR: RefCell<Option<Retained<NSToolbarItem>>> = const { RefCell::new(None) };
    /// The panel, while it is open.
    static PANEL: RefCell<Option<Retained<NSPopover>>> = const { RefCell::new(None) };
    /// When it was last closed.
    static CLOSED: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Shows the window in the theme that was chosen last.
pub fn start(mtm: MainThreadMarker) {
    Theme::remembered().apply(mtm);
}

pub fn set_gear(gear: Retained<NSToolbarItem>) {
    GEAR.set(Some(gear));
}

/// Opens the panel, or closes it when it is open. `target` answers to
/// `themeChosen:`, and hears when the panel closes.
pub fn toggle(mtm: MainThreadMarker, target: &AnyObject, delegate: &ProtocolObject<dyn NSPopoverDelegate>) {
    if close() {
        return;
    }
    // A click on the gear while the panel is open has closed it already, as a
    // click anywhere outside of it does.
    let event = NSApplication::sharedApplication(mtm).currentEvent().map(|event| event.r#type());
    let is_click = matches!(event, Some(NSEventType::LeftMouseDown | NSEventType::LeftMouseUp));
    if is_click && CLOSED.get().is_some_and(|closed| closed.elapsed() < Duration::from_millis(400)) {
        return;
    }
    let Some(gear) = GEAR.with_borrow(Clone::clone) else { return };
    let view = contents(mtm, target);
    let controller = NSViewController::new(mtm);
    controller.setView(&view);
    let panel = NSPopover::new(mtm);
    panel.setBehavior(NSPopoverBehavior::Transient);
    panel.setAnimates(false);
    panel.setContentSize(view.frame().size);
    panel.setContentViewController(Some(&controller));
    panel.setDelegate(Some(delegate));
    panel.showRelativeToToolbarItem(&gear);
    if let Some(window) = view.window() {
        window.makeKeyWindow();
        window.makeFirstResponder(Some(&view));
    }
    PANEL.set(Some(panel));
}

/// Closes the panel. False when it was not open.
fn close() -> bool {
    let panel = PANEL.take();
    panel.inspect(|panel| panel.close()).is_some()
}

/// The panel has closed: the keyboard goes back to the window.
pub fn closed(mtm: MainThreadMarker) {
    PANEL.take();
    CLOSED.set(Some(Instant::now()));
    if NSApplication::sharedApplication(mtm).isActive() {
        with_shell(|shell| shell.window.makeKeyWindow());
    }
}

/// Uses and remembers the theme at this place in the choice.
pub fn choose(mtm: MainThreadMarker, place: isize) {
    let Some(theme) = usize::try_from(place).ok().and_then(|place| THEMES.get(place).copied()) else { return };
    // SAFETY: the value is a string, which the defaults can store.
    unsafe { NSUserDefaults::standardUserDefaults().setObject_forKey(Some(&ns(theme.word())), &ns(THEME)) };
    theme.apply(mtm);
}

/// What is in the panel: the word "Theme" and the three to choose from.
fn contents(mtm: MainThreadMarker, target: &AnyObject) -> Retained<Contents> {
    let label = NSTextField::labelWithString(&ns("Theme"), mtm);
    label.sizeToFit();
    let titles: Vec<_> = THEMES.iter().map(|theme| ns(theme.title())).collect();
    // SAFETY: the action is implemented by the target, which lives as long as the app.
    let choice = unsafe {
        NSSegmentedControl::segmentedControlWithLabels_trackingMode_target_action(
            &NSArray::from_retained_slice(&titles),
            NSSegmentSwitchTracking::SelectOne,
            Some(target),
            Some(sel!(themeChosen:)),
            mtm,
        )
    };
    for (place, theme) in (0..).zip(THEMES) {
        choice.setImage_forSegment(NSImage::imageWithSystemSymbolName_accessibilityDescription(&ns(theme.symbol()), None).as_deref(), place);
        choice.setWidth_forSegment(92.0, place);
        choice.setSelected_forSegment(theme == Theme::remembered(), place);
    }
    choice.setAccessibilityLabel(Some(&ns("Theme")));
    choice.sizeToFit();
    let (word, buttons) = (label.frame().size, choice.frame().size);
    let height = word.height.max(buttons.height) + 2.0 * MARGIN;
    label.setFrameOrigin(NSPoint::new(MARGIN, (height - word.height) / 2.0));
    choice.setFrameOrigin(NSPoint::new(MARGIN + word.width + GAP, (height - buttons.height) / 2.0));
    let size = NSSize::new(MARGIN + word.width + GAP + buttons.width + MARGIN, height);
    let view = Contents::alloc(mtm).set_ivars(OnceCell::from(choice.clone()));
    // SAFETY: `initWithFrame:` is the designated initializer of the superclass.
    let view: Retained<Contents> = unsafe { msg_send![super(view), initWithFrame: NSRect::new(NSPoint::ZERO, size)] };
    view.addSubview(&label);
    view.addSubview(&choice);
    view
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_theme_is_remembered_and_the_macs_own_is_the_usual_one() {
        for theme in THEMES {
            assert_eq!(Theme::from_word(Some(theme.word())), theme);
        }
        assert_eq!(Theme::from_word(None), Theme::System);
        assert_eq!(Theme::from_word(Some("")), Theme::System);
        assert_eq!(Theme::from_word(Some("sepia")), Theme::System);
    }
}

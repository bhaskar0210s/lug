//! The threads that talk to the phone: one watches for phones coming and
//! going, the others open a phone and read what the window shows.

use super::on_main;
use super::picture::Picture;
use lug::afc::Afc;
use lug::device::Phone;
use lug::usbmux::{self, Device};
use lug::{gallery, library, Error, Result};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

/// Counts attachments. Work started for an earlier attachment sees that the
/// number has moved on and drops its result.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The phone in use, for the threads that copy.
static PHONE: Mutex<Option<Phone>> = Mutex::new(None);

pub fn generation() -> u64 {
    GENERATION.load(Ordering::SeqCst)
}

pub fn is_current(generation: u64) -> bool {
    self::generation() == generation
}

/// Starts a new attachment and returns its number.
pub fn advance() -> u64 {
    GENERATION.fetch_add(1, Ordering::SeqCst) + 1
}

pub fn set_phone(phone: Option<Phone>) {
    *PHONE.lock().unwrap_or_else(|e| e.into_inner()) = phone;
    // Connections to a phone that is no longer the one in use are closed.
    let generation = generation();
    SPARE.lock().unwrap_or_else(|e| e.into_inner()).retain(|spare| spare.generation == generation);
}

pub fn phone() -> Option<Phone> {
    PHONE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The steps of reading a phone. Each can be held up on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Open = 0,
    Gallery = 1,
    Files = 2,
}

/// Why the phone cannot be read yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wait {
    Unlock,
    Trust,
    Failed(String),
}

impl Wait {
    fn from(error: &Error) -> Wait {
        if error.needs_unlock() {
            Wait::Unlock
        } else if error.needs_trust() {
            Wait::Trust
        } else {
            Wait::Failed(error.to_string())
        }
    }
}

/// Watches for phones being attached and detached, for as long as the app runs.
pub fn watch() {
    thread::spawn(|| loop {
        if let Ok(mut listener) = usbmux::listen() {
            while let Ok(event) = listener.next() {
                on_main(move |shell| shell.device_event(event));
            }
        }
        // The multiplexer went away (it restarts with the system's device
        // services); every phone is gone with it.
        on_main(|shell| shell.devices_lost());
        thread::sleep(Duration::from_secs(2));
    });
}

/// Keeps trying `work` until it succeeds or the attachment ends, telling the
/// window what it is waiting for in between.
fn until_ready<T>(generation: u64, stage: Stage, mut work: impl FnMut() -> Result<T>) -> Option<T> {
    let mut last = None;
    loop {
        if !is_current(generation) {
            return None;
        }
        match work() {
            Ok(value) => return Some(value),
            Err(error) => {
                let wait = Wait::from(&error);
                if last.as_ref() != Some(&wait) {
                    let shown = wait.clone();
                    on_main(move |shell| shell.phone_waiting(generation, stage, shown));
                    last = Some(wait);
                }
                thread::sleep(Duration::from_millis(1500));
            }
        }
    }
}

/// The side, in pixels, the apps' own icons are wanted at. Small ones do
/// for the list; the icon view asks for larger ones when it is first shown.
static ICON_SIDE: AtomicUsize = AtomicUsize::new(32);

/// Asks for the apps' icons at another size from now on. `true` when that is a change.
pub fn set_icon_side(side: usize) -> bool {
    ICON_SIDE.swap(side, Ordering::Relaxed) != side
}

/// Fetches the icons of these apps again, at the size that is wanted now.
pub fn reload_icons(ids: Vec<String>) {
    let Some(phone) = phone() else { return };
    let generation = generation();
    thread::spawn(move || fetch_icons(&phone, generation, ids));
}

fn fetch_icons(phone: &Phone, generation: u64, ids: Vec<String>) {
    let Ok(mut icons) = phone.icons() else { return };
    for id in ids {
        if !is_current(generation) {
            return;
        }
        let Ok(png) = icons.png(&id) else { continue };
        if let Some(icon) = Picture::decode_icon(&png, ICON_SIDE.load(Ordering::Relaxed)) {
            on_main(move |shell| shell.files.set_icon(generation, &id, &icon));
        }
    }
}

/// Opens the phone, then reads its gallery and its apps.
pub fn open(device: Device, generation: u64) {
    thread::spawn(move || {
        let Some(phone) = until_ready(generation, Stage::Open, || Phone::open(device.clone())) else { return };
        let ready = phone.clone();
        on_main(move |shell| shell.phone_ready(generation, ready));
        load(phone, generation);
    });
}

/// Reads the gallery and the apps again, for the same attachment.
pub fn reload(phone: Phone, generation: u64) {
    thread::spawn(move || load(phone, generation));
}

fn load(phone: Phone, generation: u64) {
    let apps_phone = phone.clone();
    thread::spawn(move || {
        let Some(apps) = until_ready(generation, Stage::Files, || apps_phone.apps()) else { return };
        let ids: Vec<String> = apps.iter().map(|app| app.id.clone()).collect();
        on_main(move |shell| shell.apps_loaded(generation, apps));
        // The list is there; the apps' own icons follow. Without them the rows keep a plain one.
        fetch_icons(&apps_phone, generation, ids);
    });
    let items = until_ready(generation, Stage::Gallery, || {
        let mut media = phone.media()?;
        let entries = gallery::scan(&mut media)?;
        let edits = gallery::edits(&mut media)?;
        // Without the library the gallery still lists every file.
        let attrs = library::fetch(&mut media).ok();
        Ok(gallery::build(&entries, &edits, attrs.as_ref()))
    });
    if let Some(items) = items {
        on_main(move |shell| shell.gallery_loaded(generation, items));
    }
}

/// How many unused connections of one kind are kept.
const SPARES: usize = 3;

/// A connection left unused for longer than this is tried before it is used again.
const TRUSTED: Duration = Duration::from_secs(2);

/// A connection to the phone that nobody is using at the moment.
struct Spare {
    generation: u64,
    /// The app whose documents it serves; `None` for the media folder.
    app: Option<String>,
    afc: Afc,
    since: Instant,
}

/// Connections are kept for the next use rather than closed: the phone
/// takes about a second to open an app's documents.
static SPARE: Mutex<Vec<Spare>> = Mutex::new(Vec::new());

fn take(generation: u64, app: Option<&str>) -> Option<Afc> {
    loop {
        let spare = {
            let mut spares = SPARE.lock().unwrap_or_else(|e| e.into_inner());
            spares.retain(|spare| spare.generation == generation);
            let at = spares.iter().rposition(|spare| spare.app.as_deref() == app)?;
            spares.swap_remove(at)
        };
        let mut afc = spare.afc;
        // Any answer, also a refusal, shows that the connection still works.
        if spare.since.elapsed() < TRUSTED || matches!(afc.info("/"), Ok(_) | Err(Error::Afc(_))) {
            return Some(afc);
        }
    }
}

fn give(generation: u64, app: Option<&str>, afc: Afc) {
    let mut spares = SPARE.lock().unwrap_or_else(|e| e.into_inner());
    if is_current(generation) && spares.iter().filter(|spare| spare.app.as_deref() == app).count() < SPARES {
        spares.push(Spare { generation, app: app.map(str::to_string), afc, since: Instant::now() });
    }
}

/// True when a connection can serve further requests after `error`: the
/// phone answered, or the work stopped between two requests.
fn in_step(error: &Error) -> bool {
    matches!(error, Error::Afc(_) | Error::Cancelled)
}

fn with<T>(app: Option<&str>, work: impl FnOnce(&mut Afc) -> Result<T>) -> Result<T> {
    let generation = generation();
    let mut afc = match take(generation, app) {
        Some(afc) => afc,
        None => {
            let phone = phone().ok_or(Error::Protocol("no iPhone is attached"))?;
            match app {
                Some(app) => phone.documents(app)?,
                None => phone.media()?,
            }
        }
    };
    let result = work(&mut afc);
    if result.as_ref().map_or_else(in_step, |_| true) {
        give(generation, app, afc);
    }
    result
}

/// Runs `work` on a connection to the media folder: the camera roll and the
/// library's own files.
pub fn with_media<T>(work: impl FnOnce(&mut Afc) -> Result<T>) -> Result<T> {
    with(None, work)
}

/// Runs `work` on a connection to one app's documents.
pub fn with_documents<T>(app: &str, work: impl FnOnce(&mut Afc) -> Result<T>) -> Result<T> {
    with(Some(app), work)
}

/// True for an error that a fresh connection may not repeat.
pub fn is_broken_connection(error: &Error) -> bool {
    matches!(error, Error::Io(_) | Error::Tls(_) | Error::Mux(_))
}

/// Picks which device event matters: `Some(device)` to switch to, given the
/// device in use.
pub fn should_switch(current: Option<&Device>, attached: &Device) -> bool {
    match current {
        None => true,
        // A cable beats Wi-Fi, also for the same phone.
        Some(current) => attached.usb && !current.usb,
    }
}

/// After a phone left: the next one to use, when another is attached.
pub fn next_device() -> Option<Device> {
    let devices = usbmux::devices().ok()?;
    lug::device::pick(&devices).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: u32, usb: bool) -> Device {
        Device { id, udid: format!("udid-{id}"), usb }
    }

    #[test]
    fn a_cable_replaces_wifi_but_nothing_replaces_a_cable() {
        assert!(should_switch(None, &device(1, false)));
        assert!(should_switch(Some(&device(1, false)), &device(2, true)));
        assert!(!should_switch(Some(&device(1, true)), &device(2, true)));
        assert!(!should_switch(Some(&device(1, true)), &device(2, false)));
        assert!(!should_switch(Some(&device(1, false)), &device(2, false)));
    }

    #[test]
    fn a_connection_is_kept_only_when_it_is_still_in_step() {
        assert!(in_step(&Error::Afc(8)));
        assert!(in_step(&Error::Cancelled));
        assert!(!in_step(&Error::Protocol("a reply out of place")));
        assert!(!in_step(&Error::Io(std::io::ErrorKind::BrokenPipe.into())));
        assert!(is_broken_connection(&Error::Io(std::io::ErrorKind::BrokenPipe.into())));
        assert!(!is_broken_connection(&Error::Afc(8)));
    }

    #[test]
    fn errors_map_to_what_the_person_has_to_do() {
        assert_eq!(Wait::from(&Error::Lockdown("PasswordProtected".into())), Wait::Unlock);
        assert_eq!(Wait::from(&Error::NotPaired), Wait::Trust);
        assert_eq!(Wait::from(&Error::Lockdown("PairingDialogResponsePending".into())), Wait::Trust);
        assert!(matches!(Wait::from(&Error::Afc(8)), Wait::Failed(_)));
    }
}

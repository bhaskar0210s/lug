//! The threads that talk to the phone: one watches for phones coming and
//! going, the others open a phone and read what the window shows.

use super::on_main;
use super::picture::Picture;
use lug::afc::Afc;
use lug::device::Phone;
use lug::transfer::{self, Line, Progress};
use lug::usbmux::{self, Device};
use lug::{gallery, library, Error, Result};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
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

/// The identifier of the phone in use, for copies that wait for the same
/// one to come back when it is unplugged. Empty when there is none.
pub fn udid() -> String {
    phone().map(|phone| phone.device.udid).unwrap_or_default()
}

/// Whether the phone that a copy is waiting for is not attached, as opposed to locked.
static AWAY: AtomicBool = AtomicBool::new(false);

pub fn is_away() -> bool {
    AWAY.load(Ordering::Relaxed)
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
    Restart,
    Failed(String),
}

impl Wait {
    fn from(error: &Error) -> Wait {
        if error.needs_unlock() {
            Wait::Unlock
        } else if error.needs_trust() {
            Wait::Trust
        } else if error.needs_restart() {
            Wait::Restart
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

fn open_phone(device: &Device) -> Result<Phone> {
    #[cfg(feature = "dev")]
    if let Some(stand_in) = super::dev::stand_in() {
        return Ok(Phone::stand_in(device.clone(), "Stand-in", stand_in.clone()));
    }
    Phone::open(device.clone())
}

/// Opens the phone, then reads its gallery and its apps.
pub fn open(device: Device, generation: u64) {
    thread::spawn(move || {
        let Some(phone) = until_ready(generation, Stage::Open, || open_phone(&device)) else { return };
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
    let listing = until_ready(generation, Stage::Gallery, || {
        let (mut files, second) = (phone.media()?, phone.media());
        // Both take a second or so with many photos, and neither slows the other down.
        let (folders, attrs) = thread::scope(|scope| {
            let attrs = second.ok().map(|mut library| scope.spawn(move || library::fetch(&mut library).ok()));
            (gallery::scan(&mut files), attrs.map(|attrs| attrs.join().ok().flatten()))
        });
        let folders = folders?;
        let attrs = attrs.unwrap_or_else(|| library::fetch(&mut files).ok());
        // Without the library the gallery still lists every file, and says what it can't tell.
        Ok(gallery::build(&folders, attrs.as_ref()))
    });
    if let Some(listing) = listing {
        on_main(move |shell| shell.gallery_loaded(generation, listing));
    }
}

/// How many unused connections of one kind are kept when nothing is copied.
const SPARES: usize = 3;

/// Whether the phone is locked, in its own words; `None` when it says nothing.
pub fn is_locked(phone: &Device) -> Option<bool> {
    #[cfg(feature = "dev")]
    if let Some(locked) = super::dev::is_locked() {
        return Some(locked);
    }
    lug::device::is_locked(phone).ok()
}

/// How many connections of one kind copies open to share their work. An iPad
/// refused an app's documents to more than ten or so at once.
const MOST: usize = transfer::FILES;

/// How long a copy waits for a connection that is in use before it opens one
/// more to an app's documents. That takes the phone more than a second, in
/// which a few small files are long copied.
const HEAD_START: Duration = Duration::from_millis(300);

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
/// Tells those who wait for a connection that one has come free.
static FREED: Condvar = Condvar::new();

/// The connections of one attachment to one app's documents, or to the media
/// folder: each holds a share of the last for as long as it is open.
type Kind = (u64, Option<String>, Arc<()>);

/// By their shares it is known how many connections of a kind there are,
/// wherever they are in use.
static KINDS: Mutex<Vec<Kind>> = Mutex::new(Vec::new());

fn share(generation: u64, app: Option<&str>) -> Arc<()> {
    let mut kinds = KINDS.lock().unwrap_or_else(|e| e.into_inner());
    kinds.retain(|kind| kind.0 >= generation);
    if let Some(kind) = kinds.iter().find(|kind| kind.0 == generation && kind.1.as_deref() == app) {
        return kind.2.clone();
    }
    let share = Arc::new(());
    kinds.push((generation, app.map(str::to_string), share.clone()));
    share
}

/// How many connections of a kind are open, or about to be.
fn how_many(generation: u64, app: Option<&str>) -> usize {
    // The list has a share too, and so has this question.
    Arc::strong_count(&share(generation, app)).saturating_sub(2)
}

/// One that nobody is using, or that comes free before `patience` is over.
fn take(generation: u64, app: Option<&str>, patience: Duration) -> Option<Afc> {
    let start = Instant::now();
    loop {
        let spare = {
            let mut spares = SPARE.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                spares.retain(|spare| spare.generation >= generation);
                if let Some(at) = spares.iter().rposition(|spare| spare.generation == generation && spare.app.as_deref() == app) {
                    break spares.swap_remove(at);
                }
                let left = patience.saturating_sub(start.elapsed());
                if left.is_zero() {
                    return None;
                }
                spares = FREED.wait_timeout(spares, left).unwrap_or_else(|e| e.into_inner()).0;
            }
        };
        let mut afc = spare.afc;
        // Any answer, also a refusal, shows that the connection still works.
        if spare.since.elapsed() < TRUSTED || matches!(afc.info("/"), Ok(_) | Err(Error::Afc(_))) {
            return Some(afc);
        }
    }
}

fn give(generation: u64, app: Option<&str>, afc: Afc) {
    // One from before the phone was connected again is of no use any more.
    if !is_current(generation) || !afc.holds(&share(generation, app)) || afc.is_worn() {
        return;
    }
    let most = if transfer::in_flight() { MOST } else { SPARES };
    let mut spares = SPARE.lock().unwrap_or_else(|e| e.into_inner());
    if spares.iter().filter(|spare| spare.app.as_deref() == app).count() < most {
        spares.push(Spare { generation, app: app.map(str::to_string), afc, since: Instant::now() });
        FREED.notify_all();
    }
}

/// The copies are over: what they had open beyond a few connections is
/// closed, and so is every connection that keeps files open on the phone.
/// Where none is left then, a new one is made ready for what comes next.
pub fn close_most() {
    let (Some(phone), generation) = (phone(), generation()) else { return };
    let mut spares = SPARE.lock().unwrap_or_else(|e| e.into_inner());
    let mut kinds: HashMap<Option<String>, usize> = HashMap::new();
    spares.retain(|spare| {
        let kept = kinds.entry(spare.app.clone()).or_default();
        let is_kept = *kept < SPARES && !spare.afc.holds_files();
        *kept += usize::from(is_kept);
        is_kept
    });
    drop(spares);
    for (app, _) in kinds.into_iter().filter(|(_, kept)| *kept == 0) {
        open_aside(phone.clone(), generation, app.as_deref());
    }
}

/// A new connection to the media folder, or to the documents of `app`.
fn open_one(phone: &Phone, app: Option<&str>, share: Arc<()>) -> Result<Afc> {
    let mut afc = match app {
        Some(app) => phone.documents(app)?,
        None => phone.media()?,
    };
    afc.hold(share);
    Ok(afc)
}

/// Opens one more without holding anybody up. It is there for whoever is
/// first to take it, and what came of it is told.
fn open_aside(phone: Phone, generation: u64, app: Option<&str>) -> Receiver<Result<()>> {
    let (tell, told) = mpsc::channel();
    // It counts from now on, not only once it is open.
    let (app, share) = (app.map(str::to_string), share(generation, app));
    thread::spawn(move || {
        let opened = open_one(&phone, app.as_deref(), share);
        let _ = tell.send(opened.map(|afc| give(generation, app.as_deref(), afc)));
    });
    told
}

fn with<T>(app: Option<&str>, work: impl FnOnce(&mut Afc) -> Result<T>) -> Result<T> {
    let generation = generation();
    let mut afc = match take(generation, app, Duration::ZERO) {
        Some(afc) => afc,
        None => open_one(&phone().ok_or(Error::Gone)?, app, share(generation, app))?,
    };
    let result = work(&mut afc);
    if result.as_ref().map_or_else(Error::is_in_step, |_| true) {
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

/// How long a copy waits for the phone to be connected again.
const PATIENCE: Duration = Duration::from_secs(15 * 60);
/// How long a phone that is attached may refuse a connection. When a cable
/// comes loose, that is noticed a moment after the first request fails.
const REFUSALS: Duration = Duration::from_secs(8);
/// How long to go by the connections there are after the phone refused one more.
const CONTENT: Duration = Duration::from_secs(5);
/// How often a copy that waits looks up.
const PAUSE: Duration = Duration::from_millis(250);
const GLANCE: Duration = Duration::from_millis(30);

/// The way to one phone for the copies of a batch. When the phone is
/// unplugged, the copies wait for the same one to be connected again, and
/// then go on where they were.
pub struct Route {
    udid: String,
    /// The app whose documents the way leads to; `None` for the media folder.
    app: Option<String>,
    progress: Arc<Progress>,
}

impl Route {
    /// The way to the phone with the identifier `udid`.
    pub fn new(udid: &str, app: Option<&str>, progress: &Arc<Progress>) -> Route {
        Route { udid: udid.to_string(), app: app.map(str::to_string), progress: progress.clone() }
    }

    /// The phone, if the one in use is the one this way leads to.
    fn phone(&self) -> Option<Phone> {
        phone().filter(|phone| phone.device.udid == self.udid)
    }
}

/// Counts a copy as waiting for as long as it lives.
struct Waiting<'a>(&'a Progress);

impl<'a> Waiting<'a> {
    fn new(progress: &'a Progress) -> Waiting<'a> {
        progress.waiting.fetch_add(1, Ordering::SeqCst);
        Waiting(progress)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What to do after a phone that is attached could not be connected to.
fn is_worth_waiting(error: &Error, refused_for: Duration) -> bool {
    // A phone that comes back wants to be unlocked first; that takes as long as it takes.
    error.needs_unlock() || (error.is_broken_connection() && refused_for < REFUSALS)
}

impl Route {
    /// A connection: one that others are done with or a new one, whichever is
    /// there first. Without `wanted` there has to be one, so this waits for
    /// the phone to come back as well. With it, one more is asked for only to
    /// be faster, and there may be none.
    fn find(&self, wanted: Option<&dyn Fn() -> bool>) -> Result<Afc> {
        let app = self.app.as_deref();
        let start = Instant::now();
        let mut patience = Duration::ZERO;
        // What comes of opening a new one, while that is under way.
        let mut opening: Option<Receiver<Result<()>>> = None;
        let mut refused: Option<Instant> = None;
        let mut content: Option<Instant> = None;
        let mut waiting: Option<(Instant, Waiting)> = None;
        loop {
            if self.progress.is_cancelled() || wanted.is_some_and(|wanted| !wanted()) {
                return Err(Error::Cancelled);
            }
            if waiting.as_ref().is_some_and(|(since, _)| since.elapsed() > PATIENCE) {
                return Err(Error::Gone);
            }
            // Only one that has to wait is told of: others may be copying all the while.
            let mut wait = || {
                if wanted.is_none() {
                    waiting.get_or_insert_with(|| (Instant::now(), Waiting::new(&self.progress)));
                }
                thread::sleep(PAUSE);
            };
            let phone = self.phone();
            AWAY.store(phone.is_none(), Ordering::Relaxed);
            let Some(phone) = phone else {
                (opening, refused) = (None, None);
                wait();
                continue;
            };
            let generation = generation();
            if let Some(afc) = take(generation, app, std::mem::replace(&mut patience, GLANCE)) {
                return Ok(afc);
            }
            match opening.as_ref().map(Receiver::try_recv) {
                Some(Err(TryRecvError::Empty)) => continue,
                Some(Ok(Err(error))) => {
                    opening = None;
                    if error.is_refusal() && how_many(generation, app) > 0 {
                        // There are as many as the phone allows, and one of them will come free.
                        if wanted.is_some() {
                            return Err(error);
                        }
                        content = Some(Instant::now());
                    } else if is_worth_waiting(&error, refused.get_or_insert_with(Instant::now).elapsed()) {
                        wait();
                    } else {
                        return Err(error);
                    }
                    continue;
                }
                // Somebody else was quicker to take it.
                Some(_) => opening = None,
                None => {}
            }
            let others = how_many(generation, app);
            let may_open = others == 0
                || (content.is_none_or(|since| since.elapsed() > CONTENT)
                    && (wanted.is_none() || others < MOST)
                    && (app.is_none() || start.elapsed() > HEAD_START));
            if may_open {
                opening = Some(open_aside(phone, generation, app));
            }
        }
    }
}

impl Line for Route {
    fn take(&self) -> Result<Afc> {
        self.find(None)
    }

    fn give(&self, afc: Afc) {
        if self.phone().is_some() {
            give(generation(), self.app.as_deref(), afc);
        }
    }

    fn more(&self, wanted: &dyn Fn() -> bool) -> Option<Afc> {
        self.find(Some(wanted)).ok()
    }

    /// Not of the media folder: one service of the phone gives it to all, for
    /// as long as the phone is running. After some thousand photos nobody
    /// could open a file any more, and a photo that is deleted from the phone
    /// would go on taking up its room there.
    fn has_checksums(&self) -> bool {
        self.app.is_some()
    }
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
    #[cfg(feature = "dev")]
    if super::dev::stand_in().is_some() {
        return None;
    }
    let devices = usbmux::devices().ok()?;
    lug::device::pick(&devices).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: u32, usb: bool) -> Device {
        Device { id, udid: format!("udid-{id}"), usb, is_ipad: false }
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
    fn a_copy_waits_for_a_phone_that_comes_back() {
        let broken = || Error::Io(std::io::ErrorKind::BrokenPipe.into());
        assert!(is_worth_waiting(&broken(), Duration::from_secs(1)));
        assert!(!is_worth_waiting(&broken(), Duration::from_secs(9)));
        // An unlock takes as long as it takes.
        assert!(is_worth_waiting(&Error::Lockdown("PasswordProtected".into()), Duration::from_secs(300)));
        assert!(!is_worth_waiting(&Error::Afc(10), Duration::ZERO));
        let progress = Progress::default();
        let (one, two) = (Waiting::new(&progress), Waiting::new(&progress));
        assert_eq!(progress.waiting.load(Ordering::SeqCst), 2);
        drop((one, two));
        assert_eq!(progress.waiting.load(Ordering::SeqCst), 0);
    }

    /// All in one: the connections belong to the app, not to a test.
    #[cfg(feature = "dev")]
    #[test]
    fn copies_share_their_connections_and_never_fail_for_want_of_one() {
        use lug::afc::standin::StandIn;
        const APP: Option<&str> = Some("app.lug.test");
        let root = std::env::temp_dir().join(format!("lug-test-{}-route", std::process::id()));
        std::fs::create_dir_all(root.join("Apps/app.lug.test/Documents")).unwrap();
        let stand_in = StandIn::new(&root);
        let faults = stand_in.faults.clone();
        let count = |what: &AtomicUsize| what.load(Ordering::SeqCst);
        let phone = Phone::stand_in(device(1, true), "Stand-in", stand_in);
        let generation = advance();
        set_phone(Some(phone.clone()));
        let progress = Arc::new(Progress::default());
        let route = Route::new("udid-1", APP, &progress);
        let since = |start: Instant| start.elapsed().as_millis();

        // One that was given back is used again.
        let first = route.take().unwrap();
        route.give(first);
        let first = route.take().unwrap();
        assert_eq!((count(&faults.connections), how_many(generation, APP)), (1, 1));

        // One that comes free soon is waited for, also when a new one would take long.
        faults.delay.store(400, Ordering::SeqCst);
        let start = Instant::now();
        let again = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(60));
                route.give(first);
            });
            route.take().unwrap()
        });
        assert!((60..600).contains(&since(start)), "{} ms", since(start));
        assert_eq!((count(&faults.connections), how_many(generation, APP)), (1, 1));

        // When none comes free, one more is opened.
        let start = Instant::now();
        let second = route.take().unwrap();
        assert!((700..2_000).contains(&since(start)), "{} ms", since(start));
        assert_eq!((count(&faults.connections), how_many(generation, APP)), (2, 2));

        // Nobody waits for one more that is not needed any longer.
        let start = Instant::now();
        assert!(route.more(&|| since(start) < 100).is_none());
        assert!(since(start) < 400, "{} ms", since(start));

        // The phone allows no more: one that is asked for only to be faster does without,
        // and one that has to be there gets the first that comes free.
        faults.delay.store(0, Ordering::SeqCst);
        faults.most.store(2, Ordering::SeqCst);
        assert!(route.more(&|| true).is_none());
        let start = Instant::now();
        let third = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(600));
                route.give(second);
            });
            route.take().unwrap()
        });
        assert!((600..2_000).contains(&since(start)), "{} ms", since(start));
        assert_eq!(count(&progress.waiting), 0);
        faults.most.store(0, Ordering::SeqCst);

        // Copies don't open more than they gain by.
        let mut held = vec![again, third];
        while held.len() < MOST {
            held.push(route.more(&|| true).unwrap());
        }
        let start = Instant::now();
        assert!(route.more(&|| since(start) < 500).is_none());
        assert_eq!(how_many(generation, APP), MOST);

        // Of those that are given back a few are kept.
        let flight = lug::transfer::Flight::new();
        held.into_iter().for_each(|afc| route.give(afc));
        assert_eq!(how_many(generation, APP), MOST);
        drop(flight);
        close_most();
        assert_eq!(how_many(generation, APP), SPARES);

        // One that keeps files open on the phone is not, and a new one takes its place.
        std::fs::write(root.join("Apps/app.lug.test/Documents/a.txt"), b"abc").unwrap();
        let mut worn: Vec<Afc> = (0..SPARES).map(|_| route.take().unwrap()).collect();
        for afc in &mut worn {
            assert!(afc.checksum("/Documents/a.txt", 0, 3).unwrap().is_some());
        }
        worn.into_iter().for_each(|afc| route.give(afc));
        let before = count(&faults.connections);
        close_most();
        let fresh = route.take().unwrap();
        assert!(!fresh.holds_files());
        assert_eq!((count(&faults.connections), how_many(generation, APP)), (before + 1, 1));
        assert!(route.has_checksums() && !Route::new("udid-1", None, &progress).has_checksums());

        // The phone is unplugged: a copy waits, and goes on when the same one is back.
        advance();
        set_phone(None);
        let start = Instant::now();
        let back = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(300));
                assert_eq!((count(&progress.waiting), is_away()), (1, true));
                let mut other = phone.clone();
                other.device = device(2, true);
                advance();
                set_phone(Some(other));
                thread::sleep(Duration::from_millis(300));
                advance();
                set_phone(Some(phone.clone()));
            });
            route.take().unwrap()
        });
        assert!((600..2_000).contains(&since(start)), "{} ms", since(start));
        assert_eq!((count(&progress.waiting), is_away()), (0, false));
        assert!(!is_current(generation));
        // One that was opened before that is not kept.
        advance();
        route.give(back);
        assert_eq!(how_many(self::generation(), APP), 0);

        // A copy that was stopped does not wait.
        progress.cancel();
        assert!(matches!(route.take(), Err(Error::Cancelled)));
        set_phone(None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn errors_map_to_what_the_person_has_to_do() {
        assert_eq!(Wait::from(&Error::Lockdown("PasswordProtected".into())), Wait::Unlock);
        assert_eq!(Wait::from(&Error::NotPaired), Wait::Trust);
        assert_eq!(Wait::from(&Error::Lockdown("PairingDialogResponsePending".into())), Wait::Trust);
        assert_eq!(Wait::from(&Error::Afc(lug::afc::NO_RESOURCES)), Wait::Restart);
        assert!(matches!(Wait::from(&Error::Afc(8)), Wait::Failed(_)));
    }
}

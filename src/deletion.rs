//! Deleting pictures from the phone's photo library: which files on its list
//! are meant, what to ask it, and what its answers come to. Nothing in here
//! talks to a phone; the window's side carries the messages to it and back.
//!
//! A delete of this kind is final, a picture does not go to Recently Deleted.
//! So nothing is asked for that is not known for certain to be what was
//! chosen. The phone's own list is read right before. A picture on it is known
//! by the identity that the photo library gives it, and has to have the name,
//! the size and the fingerprint that belong to it too. And just before it
//! goes, the phone is asked once more what it has under that number.
//!
//! When the phone has deleted what it was asked to, its list is read again,
//! and only what is no longer on it counts as deleted.

use crate::digest::Fingerprint;
use crate::gallery::{File, Item};
use crate::library::Identity;
use crate::ptp::{self, Answer, Object};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};

/// How often in a row the list may be gone through without fewer of the
/// pictures being left on it, before the phone is taken to keep them.
const PASSES: u8 = 5;
/// After so many pictures in a row that have another number than on the list,
/// it is read again.
const STALE: u8 = 3;
/// How often the phone may refuse to delete a picture before it is left alone,
/// and how many pictures in a row before all others are.
const REFUSALS: u8 = 2;
const REFUSALS_IN_A_ROW: u8 = 30;
/// How often in a row the list may change while it is being read.
const CHANGES: u8 = 20;

/// Where a picture is: its camera folder, such as `102APPLE`, and its name
/// without the extension, such as `IMG_2051`.
type Place = (String, String);

/// What a file is known by: its name on the phone, its size, and its
/// fingerprint when the photo library has one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Mark {
    name: String,
    size: u64,
    fingerprint: Option<Fingerprint>,
}

impl Mark {
    /// The mark of a file in the camera folders. Files elsewhere, such as an
    /// edited version, have none: they go together with their picture.
    fn of(file: &File) -> Option<Mark> {
        let (folder, name) = file.path.strip_prefix("/DCIM/")?.split_once('/')?;
        let is_there = !folder.is_empty() && !name.is_empty() && !name.contains('/');
        is_there.then(|| Mark { name: name.to_string(), size: camera_size(file.size), fingerprint: file.fingerprint })
    }

    /// Whether the two could be one file. Where only one of them has a
    /// fingerprint, their names and sizes have to do.
    fn is_like(&self, name: &str, size: u64, fingerprint: Option<Fingerprint>) -> bool {
        let is_other = self.fingerprint.is_some() && fingerprint.is_some() && self.fingerprint != fingerprint;
        self.name == name && self.size == camera_size(size) && !is_other
    }

    fn fits(&self, object: &Object) -> bool {
        !object.is_folder && self.is_like(name(object), object.size, object.fingerprint)
    }
}

/// The name of a file in the camera folders. What the phone's own camera did
/// not take, such as a screenshot, is listed under a made-up name.
fn name(object: &Object) -> &str {
    object.original.as_deref().unwrap_or(&object.name)
}

/// Whether a file has the name of a picture: the photo, the video of a Live
/// Photo, an edited version.
fn is_named(object: &Object, picture: &str) -> bool {
    stem(name(object)) == picture || unedited(stem(&object.name)).is_some_and(|original| original == picture)
}

/// The camera protocol was made for sizes below 4 GB, and what is larger is
/// not always given with its true size. All of those count as one size.
fn camera_size(size: u64) -> u64 {
    size.min(u32::MAX.into())
}

/// Whether the phone still has the same file under a number as on its list.
fn is_same(now: &Object, listed: &Object) -> bool {
    // Asked about one file, the phone has 32 bits for its size: of a larger one, it says either the most there is or what fits.
    let is_size = now.size == listed.size || (listed.size > u32::MAX.into() && (now.size == u32::MAX.into() || now.size == u64::from(listed.size as u32)));
    is_size && Object { size: 0, ..now.clone() } == Object { size: 0, ..listed.clone() }
}

fn stem(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

/// The name the unedited original of `stem` has, if `stem` is the name the
/// phone gives an edited version: `IMG_E1234` for `IMG_1234`.
fn unedited(stem: &str) -> Option<String> {
    let number = stem.strip_prefix("IMG_E")?;
    (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())).then(|| format!("IMG_{number}"))
}

/// A picture to delete, as the gallery has it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Wish {
    identity: Option<Identity>,
    /// Its files in the camera folders, the main one first.
    marks: Vec<Mark>,
}

impl Wish {
    /// Which of its files this is, counted from the main one. Those it does not know come last.
    fn rank(&self, object: &Object) -> usize {
        self.marks.iter().position(|mark| mark.fits(object)).unwrap_or(usize::MAX)
    }

    /// Whether a file can't be a part of it because the phone says which picture it is a part of.
    fn is_not_of(&self, object: &Object) -> bool {
        self.identity.is_some() && object.identity.is_some() && self.identity != object.identity
    }
}

/// The pictures to delete, with everything the phone may list them by.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Wanted {
    pictures: HashMap<Place, Wish>,
    /// Marks among them that a file of another picture in the gallery has as well.
    shared: HashSet<Mark>,
    /// How many can't be asked for, because they are not in the camera folders.
    elsewhere: usize,
}

/// Files on the phone's list, by the picture they are a part of, each with its rank there.
type Found<'a> = HashMap<&'a Place, Vec<(usize, &'a Object)>>;

/// What the phone tells in one go.
#[derive(Default)]
struct List {
    files: Vec<Object>,
    /// The names of the folders, by their numbers.
    folders: HashMap<u32, String>,
}

impl List {
    fn new(objects: impl Iterator<Item = Object>) -> List {
        let (folders, files): (Vec<Object>, Vec<Object>) = objects.partition(|object| object.is_folder);
        List { files, folders: folders.into_iter().map(|folder| (folder.handle, folder.name)).collect() }
    }

    fn folder(&self, object: &Object) -> &str {
        self.folders.get(&object.parent).map_or("", String::as_str)
    }

    /// Many phones do not show their real folders here but one for each month,
    /// such as `202407_a`.
    fn is_by_month(&self) -> bool {
        let is_month = |name: &str| name.len() > 6 && name.as_bytes()[6] == b'_' && name.bytes().take(6).all(|byte| byte.is_ascii_digit());
        self.files.iter().all(|file| is_month(self.folder(file)))
    }
}

/// A picture that was on the phone's list, and the folder it was in there.
struct Known {
    folder: String,
    files: Vec<Object>,
}

/// What earlier lists have shown.
struct Past {
    /// The pictures that were on one of them.
    known: HashMap<Place, Known>,
    /// Those that could have been more than one of the pictures there. They are never looked for again.
    unclear: HashSet<Place>,
    /// Whether all of them had folders by month.
    by_month: bool,
}

impl Wanted {
    /// `items` holds every version of the pictures to delete, and `all` is
    /// everything in the gallery.
    pub fn new(items: &[Item], all: &[Item]) -> Wanted {
        let place = |item: &Item| {
            let (folder, stem) = item.family();
            let folder = folder.strip_prefix("DCIM/").filter(|folder| !folder.is_empty() && !folder.contains('/'))?;
            (!stem.is_empty()).then(|| (folder.to_string(), stem.to_string()))
        };
        let mut wanted = Wanted::default();
        let mut elsewhere = HashSet::new();
        for item in items {
            let Some(place) = place(item) else {
                elsewhere.insert(item.family());
                continue;
            };
            let wish = wanted.pictures.entry(place).or_default();
            wish.identity = wish.identity.or(item.identity);
            wish.marks.extend(item.files.iter().filter_map(Mark::of));
        }
        wanted.elsewhere = elsewhere.len();
        let mut by_size: HashMap<u64, Vec<(&Place, &Mark)>> = HashMap::new();
        for (place, wish) in &wanted.pictures {
            for mark in &wish.marks {
                by_size.entry(mark.size).or_default().push((place, mark));
            }
        }
        let mut shared = HashSet::new();
        for item in items.iter().chain(all) {
            let place = place(item);
            for other in item.files.iter().filter_map(Mark::of) {
                let alike = by_size.get(&other.size).into_iter().flatten().filter(|(_, mark)| mark.is_like(&other.name, other.size, other.fingerprint));
                shared.extend(alike.filter(|(owner, _)| place.as_ref() != Some(owner)).map(|(_, mark)| (*mark).clone()));
            }
        }
        wanted.shared = shared;
        wanted
    }

    /// Whether there is nothing that the phone could be asked to delete.
    pub fn is_empty(&self) -> bool {
        self.pictures.is_empty()
    }

    fn count(&self) -> usize {
        self.pictures.len() + self.elsewhere
    }

    /// Which files on a list are worth keeping while it comes in: folders,
    /// and what may be a part of one of the pictures to delete.
    fn sieve(&self) -> Sieve {
        Sieve {
            sizes: self.pictures.values().flat_map(|wish| &wish.marks).map(|mark| mark.size).collect(),
            stems: self.pictures.keys().map(|(_, stem)| stem.clone()).collect(),
        }
    }

    /// Finds the pictures on the phone's list. Of those that were on one
    /// before, every file that is left counts, the others count when their
    /// main file is there.
    fn choose(&self, list: &List, past: &mut Past) -> Vec<Picture> {
        past.by_month &= list.is_by_month();
        let mut by_identity: HashMap<Identity, (&Place, &Wish)> = HashMap::new();
        for (place, wish) in &self.pictures {
            let before = || past.known.get(place)?.files.iter().find_map(|file| file.identity);
            if let Some(identity) = wish.identity.or_else(before) {
                by_identity.insert(identity, (place, wish));
            }
        }
        let mut found = Found::new();
        let mut others = Vec::new();
        for object in &list.files {
            match object.identity.and_then(|identity| by_identity.get(&identity)) {
                Some((place, wish)) if is_named(object, &place.1) => found.entry(place).or_default().push((wish.rank(object), object)),
                Some(_) => {}
                None => others.push(object),
            }
        }
        if found.len() < self.pictures.len() {
            self.guess(&others, list, past, &mut found);
        }
        found.retain(|place, files| past.known.contains_key(*place) || files.iter().any(|(rank, _)| *rank == 0));
        let mut pictures: Vec<Picture> = Vec::new();
        for (place, mut files) in found {
            files.sort_by_key(|(rank, object)| (*rank, object.handle));
            pictures.push(Picture { place: place.clone(), files: files.into_iter().map(|(_, object)| object.clone()).collect() });
        }
        pictures.sort_by(|a, b| a.place.cmp(&b.place));
        pictures
    }

    /// Finds those of which the phone or the photo library tells no identity,
    /// by the folder when the phone shows its real ones. In those by month, two
    /// pictures can have the same name. There, a file is picked by its mark, and
    /// only when no other one, on the phone's list or in the gallery, could be meant.
    fn guess<'a>(&'a self, files: &[&'a Object], list: &List, past: &mut Past, found: &mut Found<'a>) {
        let is_in = |object: &Object, place: &Place| list.folder(object) == place.0;
        let mut by_size: HashMap<u64, Vec<&'a Object>> = HashMap::new();
        for object in files {
            by_size.entry(camera_size(object.size)).or_default().push(object);
        }
        let sized = |size: u64| by_size.get(&camera_size(size)).into_iter().flatten().copied();
        let left: Vec<(&Place, &Wish)> = self.pictures.iter().filter(|(place, _)| !found.contains_key(*place) && !past.unclear.contains(*place)).collect();
        let mut new = Found::new();
        for (place, wish) in left {
            if let Some(before) = past.known.get(place) {
                // What was on an earlier list has nothing new about it but its number, and that of its folder.
                for (rank, file) in before.files.iter().enumerate() {
                    let is_it = |object: &&Object| is_same(&Object { handle: file.handle, parent: file.parent, ..(*object).clone() }, file);
                    if let Some(object) = sized(file.size).filter(|object| list.folder(object) == before.folder).find(is_it) {
                        found.entry(place).or_default().push((rank, object));
                    }
                }
                continue;
            }
            for (rank, mark) in wish.marks.iter().enumerate().filter(|(_, mark)| !past.by_month || !self.shared.contains(mark)) {
                let mut fitting = sized(mark.size).filter(|object| mark.fits(object) && !wish.is_not_of(object) && (past.by_month || is_in(object, place)));
                match (fitting.next(), fitting.next()) {
                    (Some(object), None) => new.entry(place).or_default().push((rank, object)),
                    (Some(_), Some(_)) if rank == 0 => _ = past.unclear.insert(place.clone()),
                    _ => {}
                }
            }
        }
        // The main file says what the others are a part of.
        new.retain(|_, files| files.iter().any(|(rank, _)| *rank == 0));
        let identity = |files: &[(usize, &Object)]| files.iter().find(|(rank, _)| *rank == 0).and_then(|(_, main)| main.identity);
        for files in new.values_mut() {
            let main = identity(files);
            files.retain(|(_, object)| main.is_none() || object.identity.is_none() || object.identity == main);
        }
        let taken: HashSet<u32> = new.values().chain(found.values()).flatten().map(|(_, object)| object.handle).collect();
        let mut by_stem: HashMap<&str, Vec<(&Place, Option<Identity>)>> = HashMap::new();
        for (&place, files) in &new {
            by_stem.entry(&place.1).or_default().push((place, identity(files)));
        }
        for object in files.iter().copied().filter(|object| !taken.contains(&object.handle)) {
            let original = unedited(stem(&object.name));
            let mut owners = std::iter::once(stem(name(object))).chain(original.as_deref()).flat_map(|stem| by_stem.get(stem).into_iter().flatten());
            let owner = owners.find(|(place, main)| match (main, &object.identity) {
                (Some(one), Some(other)) => one == other,
                _ => !past.by_month && is_in(object, place),
            });
            if let Some((place, _)) = owner {
                new.entry(place).or_default().push((usize::MAX, object));
            }
        }
        found.extend(new);
    }
}

struct Sieve {
    sizes: HashSet<u64>,
    stems: HashSet<String>,
}

impl Sieve {
    fn keeps(&self, object: &Object) -> bool {
        let is_part = |name: &str| self.stems.contains(stem(name)) || unedited(stem(name)).is_some_and(|stem| self.stems.contains(&stem));
        object.is_folder || self.sizes.contains(&camera_size(object.size)) || is_part(name(object)) || is_part(&object.name)
    }
}

/// A picture to delete that is on the phone's list, with its files there, the main one first.
#[derive(Debug, PartialEq, Eq)]
struct Picture {
    place: Place,
    files: Vec<Object>,
}

/// What a delete came to, in pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Summary {
    /// How many were to be deleted.
    pub pictures: usize,
    /// Of those, the ones the phone kept.
    pub kept: usize,
    /// Those that were never on its list, or not for certain, and so were not asked for.
    pub missing: usize,
}

/// What has to happen for a delete to go on.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Send this to the phone, and hand its answer to `answered`.
    Ask(Vec<u8>),
    /// `start` again in a moment.
    Pause,
    /// The phone turned a delete down. If it is not locked, `go_on`.
    Refused,
    /// The phone did not answer, or not in a way that makes sense. `start`
    /// again in another session.
    Broken,
    Done(Summary),
}

/// What the phone was asked last.
#[derive(Debug)]
enum Stage {
    Nothing,
    Storages,
    /// To tell of everything on these storages again.
    FromTheFirst(Vec<u32>),
    /// For more of what is on the last of these storages.
    Infos(Vec<u32>),
    /// Which numbers there are.
    Handles,
    /// About the last of these numbers, which it has not told of.
    Untold(Vec<u32>),
    /// Whether this file of the picture is still what it was on the list.
    Check(Picture, usize),
    /// To delete it.
    Delete(Picture, usize),
}

/// A delete under way.
pub struct Deletion {
    wanted: Wanted,
    sieve: Sieve,
    stage: Stage,
    /// The phone may still be filling its list.
    is_settling: bool,
    /// The numbers it has told of, each with a sign of the file it stands for, and what of that is worth keeping.
    told: HashMap<u32, Option<u64>>,
    signs: RandomState,
    objects: BTreeMap<u32, Object>,
    past: Past,
    /// Those left to delete this time around, the next one last.
    left: Vec<Picture>,
    /// How many of them in a row had another number by the time it was their turn.
    stale: u8,
    /// How often the phone, not being locked, refused to delete each,
    refused: HashMap<Place, u8>,
    /// and how many it refused in a row.
    in_a_row: u8,
    /// The one it has just refused.
    refusal: Option<Place>,
    /// How often in a row its list changed while it was read.
    changes: u8,
    /// Those of which it has deleted something.
    gone: HashSet<Place>,
    /// The fewest pictures that were on a list so far, and how many lists ago that was.
    fewest: usize,
    idle: u8,
    /// Finds the files, asks the phone about each, and deletes nothing.
    #[cfg(feature = "dev")]
    rehearsal: Option<Vec<String>>,
}

impl Deletion {
    pub fn new(wanted: Wanted) -> Deletion {
        Deletion {
            sieve: wanted.sieve(),
            wanted,
            stage: Stage::Nothing,
            is_settling: false,
            told: HashMap::new(),
            signs: RandomState::new(),
            objects: BTreeMap::new(),
            past: Past { known: HashMap::new(), unclear: HashSet::new(), by_month: true },
            left: Vec::new(),
            stale: 0,
            refused: HashMap::new(),
            in_a_row: 0,
            refusal: None,
            changes: 0,
            gone: HashSet::new(),
            fewest: usize::MAX,
            idle: 0,
            #[cfg(feature = "dev")]
            rehearsal: None,
        }
    }

    /// For how many pictures the phone has done what it was asked so far.
    pub fn gone(&self) -> usize {
        self.gone.len()
    }

    /// The file that goes if the request made last is sent.
    pub fn target(&self) -> Option<&Object> {
        match &self.stage {
            Stage::Delete(picture, at) => picture.files.get(*at),
            _ => None,
        }
    }

    /// Only finds the files and asks the phone about them.
    #[cfg(feature = "dev")]
    pub fn rehearse(&mut self) {
        self.rehearsal = Some(Vec::new());
    }

    /// What a rehearsal would have deleted.
    #[cfg(feature = "dev")]
    pub fn rehearsed(&self) -> Option<&[String]> {
        self.rehearsal.as_deref()
    }

    /// Reads the phone's list, and goes on with what is left on it.
    /// `is_settling` says that the phone may still be filling that list, so
    /// that it is worth waiting for a picture that is not there yet.
    pub fn start(&mut self, is_settling: bool) -> Step {
        self.is_settling = is_settling;
        self.told.clear();
        self.objects.clear();
        self.left.clear();
        self.stale = 0;
        self.refusal = None;
        self.ask(Stage::Storages)
    }

    /// Goes on after the phone, which is not locked, refused to delete a picture.
    pub fn go_on(&mut self) -> Step {
        if let Some(place) = self.refusal.take() {
            *self.refused.entry(place).or_default() += 1;
            self.in_a_row += 1;
        }
        self.next()
    }

    /// Takes the phone's answer to the request made last.
    pub fn answered(&mut self, answer: &Answer) -> Step {
        let Some(code) = answer.code else { return Step::Broken };
        match std::mem::replace(&mut self.stage, Stage::Nothing) {
            Stage::Nothing => Step::Broken,
            // Without any, the phone has not opened its library.
            Stage::Storages => match answer.read(ptp::numbers).filter(|storages| !storages.is_empty()) {
                Some(storages) => self.ask(Stage::FromTheFirst(storages)),
                None => Step::Broken,
            },
            // A phone that does not know this is asked about each file on its own.
            Stage::FromTheFirst(storages) => self.infos(if code == ptp::OK { storages } else { Vec::new() }),
            Stage::Infos(mut storages) => {
                let before = self.told.len();
                for object in answer.read(ptp::infos).into_iter().flatten() {
                    self.keep(object);
                }
                if self.told.len() == before {
                    // That was all of this one.
                    storages.pop();
                }
                self.infos(storages)
            }
            Stage::Handles => {
                let Some(live) = answer.read(ptp::numbers) else { return Step::Broken };
                let live: HashSet<u32> = live.into_iter().collect();
                self.objects.retain(|handle, _| live.contains(handle));
                self.told.retain(|handle, _| live.contains(handle));
                self.untold(live.into_iter().filter(|handle| !self.told.contains_key(handle)).collect())
            }
            Stage::Untold(mut handles) => {
                let object = handles.pop().and_then(|handle| answer.read(|data| ptp::info(handle, data)));
                match (object, code) {
                    (Some(object), _) => {
                        self.keep(object);
                        self.untold(handles)
                    }
                    // It has another number now, or is gone.
                    (None, ptp::NO_SUCH_FILE) => self.torn(),
                    (None, _) => Step::Broken,
                }
            }
            Stage::Check(picture, at) => {
                let file = &picture.files[at];
                let is_there = answer.read(|data| ptp::info(file.handle, data)).is_some_and(|now| is_same(&now, file));
                match code {
                    ptp::OK if is_there => self.delete(picture, at),
                    // The other files go with the main one. If they don't, the next list has them.
                    ptp::OK | ptp::NO_SUCH_FILE if at > 0 => self.check(picture, at + 1),
                    // The picture has another number by now, which the next list has too.
                    ptp::OK | ptp::NO_SUCH_FILE => self.pass_over(),
                    _ => self.refuse(picture),
                }
            }
            Stage::Delete(picture, at) => match code {
                ptp::OK => {
                    self.stale = 0;
                    self.in_a_row = 0;
                    self.gone.insert(picture.place.clone());
                    self.check(picture, at + 1)
                }
                ptp::NO_SUCH_FILE if at > 0 => self.check(picture, at + 1),
                ptp::NO_SUCH_FILE => self.pass_over(),
                _ => self.refuse(picture),
            },
        }
    }

    fn ask(&mut self, stage: Stage) -> Step {
        let request = match &stage {
            Stage::Nothing => return Step::Broken,
            Stage::Storages => ptp::command(ptp::STORAGES, &[]),
            Stage::FromTheFirst(_) => ptp::command(ptp::FROM_THE_FIRST, &[]),
            Stage::Infos(storages) => ptp::command(ptp::NEXT_INFOS, &storages[storages.len() - 1..]),
            Stage::Handles => ptp::command(ptp::HANDLES, &[ptp::ALL, 0, 0]),
            Stage::Untold(handles) => ptp::command(ptp::INFO, &handles[handles.len() - 1..]),
            Stage::Check(picture, at) => ptp::command(ptp::INFO, &[picture.files[*at].handle]),
            Stage::Delete(picture, at) => match ptp::delete(&picture.files[*at]) {
                Some(request) => request,
                None => return Step::Broken,
            },
        };
        self.stage = stage;
        Step::Ask(request)
    }

    fn infos(&mut self, storages: Vec<u32>) -> Step {
        self.ask(if storages.is_empty() { Stage::Handles } else { Stage::Infos(storages) })
    }

    fn untold(&mut self, handles: Vec<u32>) -> Step {
        if handles.is_empty() {
            return self.listed();
        }
        self.ask(Stage::Untold(handles))
    }

    /// The list changed while it was read. A picture may be missing from it,
    /// and another one could be taken for the only one of its kind.
    fn torn(&mut self) -> Step {
        self.changes += 1;
        if self.changes > CHANGES { Step::Broken } else { Step::Pause }
    }

    fn keep(&mut self, object: Object) {
        let sign = object.identity.map(|identity| self.signs.hash_one((identity, &object.name)));
        self.told.insert(object.handle, sign);
        if self.sieve.keeps(&object) {
            self.objects.insert(object.handle, object);
        }
    }

    /// The whole list is in.
    fn listed(&mut self) -> Step {
        let mut signs = HashSet::new();
        if !std::mem::take(&mut self.told).into_values().flatten().all(|sign| signs.insert(sign)) {
            // It has a file twice.
            return self.torn();
        }
        self.changes = 0;
        let list = List::new(std::mem::take(&mut self.objects).into_values());
        let mut pictures = self.wanted.choose(&list, &mut self.past);
        for picture in &pictures {
            let known = || Known { folder: list.folder(&picture.files[0]).to_string(), files: picture.files.clone() };
            self.past.known.entry(picture.place.clone()).or_insert_with(known);
        }
        let missing = self.wanted.count() - self.past.known.len();
        if missing > self.wanted.elsewhere && self.is_settling {
            return Step::Pause;
        }
        let summary = Summary { pictures: self.wanted.count(), kept: pictures.len(), missing };
        if pictures.len() < self.fewest {
            self.fewest = pictures.len();
            self.idle = 0;
        } else {
            self.idle += 1;
        }
        // Those the phone would not delete before come last.
        let refusals = |picture: &Picture| self.refused.get(&picture.place).copied().unwrap_or_default();
        pictures.retain(|picture| refusals(picture) < REFUSALS);
        pictures.reverse();
        pictures.sort_by_key(|picture| std::cmp::Reverse(refusals(picture)));
        if pictures.is_empty() || self.idle >= PASSES || self.in_a_row >= REFUSALS_IN_A_ROW {
            return Step::Done(summary);
        }
        self.left = pictures;
        self.next()
    }

    /// Goes on with the next picture, or reads the list again.
    fn next(&mut self) -> Step {
        #[cfg(feature = "dev")]
        if self.rehearsal.is_some() && self.left.is_empty() {
            let known = self.past.known.len();
            return Step::Done(Summary { pictures: self.wanted.count(), kept: known, missing: self.wanted.count() - known });
        }
        match self.left.pop().filter(|_| self.stale < STALE && self.in_a_row < REFUSALS_IN_A_ROW) {
            Some(picture) => self.check(picture, 0),
            // The phone may need a moment before its list is right again.
            None if self.idle > 0 => Step::Pause,
            None => self.start(self.is_settling),
        }
    }

    /// The list is not right about a picture any more.
    fn pass_over(&mut self) -> Step {
        self.stale += 1;
        self.next()
    }

    fn refuse(&mut self, picture: Picture) -> Step {
        self.refusal = Some(picture.place);
        Step::Refused
    }

    fn check(&mut self, picture: Picture, at: usize) -> Step {
        if at < picture.files.len() {
            self.ask(Stage::Check(picture, at))
        } else {
            self.next()
        }
    }

    fn delete(&mut self, picture: Picture, at: usize) -> Step {
        #[cfg(feature = "dev")]
        if let Some(rehearsed) = &mut self.rehearsal {
            let file = &picture.files[at];
            let is_sure = file.identity.is_some() && file.identity == self.wanted.pictures[&picture.place].identity;
            rehearsed.push(format!("{}={} by {}", name(file), file.size, if is_sure { "identity" } else { "looks" }));
            return self.check(picture, at + 1);
        }
        self.ask(Stage::Delete(picture, at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest::fingerprint;
    use crate::gallery::Kind;
    use crate::ptp::testing::{list, told};

    fn item(files: &[(&str, u64)]) -> Item {
        let files = files.iter().map(|&(path, size)| File { path: path.to_string(), name: path.rsplit('/').next().unwrap().to_string(), size, fingerprint: None }).collect();
        Item::new(Kind::Photo, 0.0, files)
    }

    fn plain(folder: &str, name: &str, size: u64) -> Item {
        item(&[(&format!("/DCIM/{folder}/{name}"), size)])
    }

    fn edited(folder: &str, stem: &str, size: u64) -> Item {
        item(&[(&format!("/PhotoData/Mutations/DCIM/{folder}/{stem}/Adjustments/FullSizeRender.heic"), size)])
    }

    /// A list of files, each with its folder, its name there, the name it has on the phone and its size.
    /// Their numbers count up from 100.
    fn listed(files: &[(&str, &str, &str, u64)]) -> Vec<Object> {
        let mut folders: Vec<&str> = files.iter().map(|(folder, ..)| *folder).collect();
        folders.sort();
        folders.dedup();
        let object = |handle, parent, is_folder, name: &str| Object { handle, parent, is_folder, name: name.to_string(), original: None, size: 0, fingerprint: None, identity: None };
        let number = |folder: &str| folders.iter().position(|one| *one == folder).unwrap() as u32 + 2;
        let mut objects: Vec<Object> = folders.iter().map(|folder| object(number(folder), 1, true, folder)).collect();
        for (at, (folder, name, original, size)) in files.iter().enumerate() {
            let original = (!original.is_empty()).then(|| original.to_string());
            objects.push(Object { original, size: *size, ..object(100 + at as u32, number(folder), false, name) });
        }
        objects
    }

    /// An identity that is easy to write down.
    fn identity(number: u8) -> Option<Identity> {
        Some([number; 16])
    }

    fn no_past() -> Past {
        Past { known: HashMap::new(), unclear: HashSet::new(), by_month: true }
    }

    /// The numbers of what is chosen on the list, and how many pictures are not.
    fn chosen(wanted: &Wanted, objects: &[Object]) -> (Vec<u32>, usize) {
        let pictures = wanted.choose(&List::new(objects.iter().cloned()), &mut no_past());
        let mut handles: Vec<u32> = pictures.iter().flat_map(|picture| picture.files.iter().map(|file| file.handle - 100)).collect();
        handles.sort();
        (handles, wanted.count() - pictures.len())
    }

    #[test]
    fn every_file_of_a_picture_goes_and_no_other() {
        let photo = plain("102APPLE", "IMG_2051.HEIC", 10);
        let wanted = Wanted::new(std::slice::from_ref(&photo), std::slice::from_ref(&photo));
        let mut camera = listed(&[
            ("102APPLE", "IMG_2051.HEIC", "", 10),
            ("102APPLE", "IMG_2051.MOV", "", 20),
            ("102APPLE", "IMG_2051.AAE", "", 1),
            // The edited version, as the phone names it for a camera import.
            ("102APPLE", "IMG_E2051.JPG", "FullSizeRender.jpg", 11),
            ("102APPLE", "IMG_2050.MOV", "", 20),
            ("105APPLE", "IMG_2051.HEIC", "", 10),
            ("102APPLE", "IMG_20510.HEIC", "", 10),
            ("102APPLE", "IMG_E2050.JPG", "", 11),
            ("102APPLE", "IMG_X2051.JPG", "", 11),
            ("102APPLE", "IMG_E2051E.JPG", "", 11),
        ]);
        assert_eq!(chosen(&wanted, &camera), (vec![0, 1, 2, 3], 0));
        assert_eq!(chosen(&Wanted::default(), &camera), (vec![], 0));
        // Of the same name, but a part of another picture as the phone knows it.
        camera[2].identity = identity(1);
        camera[3].identity = identity(2);
        assert_eq!(chosen(&wanted, &camera), (vec![0, 2, 3], 0));
        // The photo itself has to be what was chosen.
        assert_eq!(chosen(&wanted, &listed(&[("102APPLE", "IMG_2051.HEIC", "", 12), ("102APPLE", "IMG_2051.MOV", "", 20)])), (vec![], 1));
    }

    #[test]
    fn a_picture_that_is_not_listed_is_counted_as_missing() {
        let items = [plain("102APPLE", "IMG_2051.HEIC", 10), plain("102APPLE", "IMG_2052.HEIC", 10)];
        let wanted = Wanted::new(&items, &items);
        assert_eq!(chosen(&wanted, &listed(&[("102APPLE", "IMG_2051.HEIC", "", 10)])), (vec![0], 1));
        assert_eq!(chosen(&wanted, &[]), (vec![], 2));
    }

    #[test]
    fn in_folders_by_month_a_file_is_known_by_its_name_and_size_or_left_alone() {
        let items = [
            item(&[("/DCIM/102APPLE/IMG_2051.HEIC", 10), ("/DCIM/102APPLE/IMG_2051.MOV", 20)]),
            edited("102APPLE", "IMG_2051", 12),
            plain("102APPLE", "IMG_2060.HEIC", 30),
            plain("103APPLE", "IMG_2070.MOV", 6_000_000_000),
        ];
        let wanted = Wanted::new(&items, &items);
        let mut camera = listed(&[
            ("202407__", "IMG_2051.HEIC", "", 10),
            ("202407__", "IMG_2051.MOV", "", 20),
            ("202407__", "IMG_E2051.HEIC", "FullSizeRender.heic", 12),
            // The same name as one to delete, and another size: another picture.
            ("202408__", "IMG_2051.HEIC", "", 11),
            // Two that cannot be told apart, of which only one is to be deleted.
            ("202407__", "IMG_2060.HEIC", "", 30),
            ("202408__", "IMG_2060.HEIC", "", 30),
            // A size the protocol could not say.
            ("202408__", "IMG_2070.MOV", "", u32::MAX.into()),
        ]);
        // Nothing says for certain which picture the edited version is one of.
        assert_eq!(chosen(&wanted, &camera), (vec![0, 1, 6], 1));
        for (at, number) in [(2, 1), (3, 1), (4, 1), (5, 2)] {
            camera[at].identity = identity(number);
        }
        assert_eq!(chosen(&wanted, &camera), (vec![0, 1, 2, 6], 1));
        // Also when both of the two are to be deleted: which is which has to be known.
        let both = [plain("102APPLE", "IMG_2060.HEIC", 30), plain("104APPLE", "IMG_2060.HEIC", 30)];
        assert_eq!(chosen(&Wanted::new(&both, &both), &camera), (vec![], 2));
        // One that looks the same is in the gallery and not on the list yet: this could be it.
        let one = [plain("102APPLE", "IMG_2080.HEIC", 30)];
        let camera = listed(&[("202407__", "IMG_2080.HEIC", "", 30)]);
        assert_eq!(chosen(&Wanted::new(&one, &one), &camera), (vec![0], 0));
        let all = [one[0].clone(), plain("104APPLE", "IMG_2080.HEIC", 30)];
        assert_eq!(chosen(&Wanted::new(&one, &all), &camera), (vec![], 1));
    }

    #[test]
    fn what_the_library_calls_a_picture_tells_it_from_all_others() {
        // Two halves of a Live Photo, its edited version, and a copy of the photo that looks the same in every way.
        let mut items = [
            item(&[("/DCIM/102APPLE/IMG_2051.HEIC", 10), ("/DCIM/102APPLE/IMG_2051.MOV", 20)]),
            edited("102APPLE", "IMG_2051", 12),
            plain("104APPLE", "IMG_2051.HEIC", 10),
        ];
        for (item, number) in items.iter_mut().zip([1, 1, 2]) {
            item.identity = identity(number);
        }
        let mut camera = listed(&[
            ("202408__", "IMG_2051.HEIC", "", 10),
            ("202407__", "IMG_2051.HEIC", "", 10),
            ("202407__", "IMG_2051.MOV", "", 20),
            ("202407__", "IMG_E2051.HEIC", "FullSizeRender.heic", 12),
            ("202408__", "IMG_2051.MOV", "", 20),
            // Called the same, and named like another picture: this would be a mistake of the phone.
            ("202407__", "IMG_2052.HEIC", "", 10),
        ]);
        for (at, number) in [(2, 2), (3, 1), (4, 1), (5, 1), (6, 3), (7, 1)] {
            camera[at].identity = identity(number);
        }
        assert_eq!(chosen(&Wanted::new(&items[..2], &items), &camera), (vec![1, 2, 3], 0));
        assert_eq!(chosen(&Wanted::new(&items[2..], &items), &camera), (vec![0], 0));
        assert_eq!(chosen(&Wanted::new(&items, &items), &camera), (vec![0, 1, 2, 3], 0));
        // The photo itself has to be of the size that belongs to it as well.
        camera[3].size = 11;
        assert_eq!(chosen(&Wanted::new(&items[..2], &items), &camera), (vec![], 1));
        // The one that is wanted is not on the list, and the other one, which is new, is not taken for it.
        camera.remove(3);
        assert_eq!(chosen(&Wanted::new(&items[..2], &items[..2]), &camera), (vec![], 1));
    }

    #[test]
    fn a_fingerprint_tells_two_files_of_one_name_and_size_apart() {
        let (one, other) = (fingerprint("AQAAAAAAAAAAAAAAAAAAAAAAAAAB"), fingerprint("AQAAAAAAAAAAAAAAAAAAAAAAAAAC"));
        assert!(one.is_some() && other.is_some());
        let mut items = [plain("102APPLE", "IMG_2060.HEIC", 30), plain("104APPLE", "IMG_2060.HEIC", 30)];
        items[0].files[0].fingerprint = one;
        items[1].files[0].fingerprint = other;
        let mut camera = listed(&[("202408__", "IMG_2060.HEIC", "", 30), ("202407__", "IMG_2060.HEIC", "", 30)]);
        let at = |objects: &[Object], print| objects.iter().position(|object| object.fingerprint == print).unwrap();
        camera[2].fingerprint = one;
        camera[3].fingerprint = other;
        for (item, print) in items.iter().zip([one, other]) {
            let wanted = Wanted::new(std::slice::from_ref(item), &items);
            assert_eq!(chosen(&wanted, &camera), (vec![at(&camera, print) as u32 - 2], 0));
        }
        // Without one, they are the same.
        camera[2].fingerprint = None;
        assert_eq!(chosen(&Wanted::new(&items[..1], &items), &camera), (vec![0], 0));
        assert_eq!(chosen(&Wanted::new(&items[1..], &items), &camera), (vec![], 1));
        items[1].files[0].fingerprint = None;
        assert_eq!(chosen(&Wanted::new(&items[..1], &items), &camera), (vec![], 1));
    }

    #[test]
    fn a_file_listed_under_a_made_up_name_is_known_by_the_one_it_has_on_the_phone() {
        let items = [plain("102APPLE", "IMG_2080.PNG", 40), plain("102APPLE", "IMG_2085.MP4", 50), edited("102APPLE", "IMG_2080", 60)];
        let wanted = Wanted::new(&items, &items);
        let files = [
            ("202407_a", "ABCD1234.PNG", "IMG_2080.PNG", 40),
            // The right name with another size, and the right size with another name.
            ("202408_a", "EFGH1234.PNG", "IMG_2080.PNG", 41),
            ("202408_a", "IJKL1234.PNG", "IMG_2090.PNG", 40),
            ("202407_a", "MNOP1234.MP4", "IMG_2085.MP4", 50),
            ("202407_a", "IMG_E2080.JPG", "FullSizeRender.jpg", 60),
            // Another picture's edited version has the same name inside the phone.
            ("202407_a", "IMG_E2083.JPG", "FullSizeRender.jpg", 60),
        ];
        let mut camera = listed(&files);
        for at in [2, 6, 7] {
            camera[at].identity = identity(1);
        }
        assert_eq!(chosen(&wanted, &camera), (vec![0, 3, 4], 0));
        // Two that cannot be told apart are left alone here too.
        assert_eq!(chosen(&wanted, &listed(&[files[0], ("202409_a", "QRST1234.PNG", "IMG_2080.PNG", 40)])), (vec![], 2));
        assert_eq!(chosen(&wanted, &listed(&[("102APPLE", "ABCD1234.PNG", "IMG_2080.PNG", 40), ("103APPLE", "EFGH1234.PNG", "IMG_2080.PNG", 40)])), (vec![0], 1));
        // A made-up name that happens to be another picture's name on the phone.
        let odd = [plain("102APPLE", "ABCD1234.PNG", 40)];
        assert_eq!(chosen(&Wanted::new(&odd, &odd), &listed(&[("102APPLE", "ABCD1234.PNG", "IMG_2080.PNG", 40)])), (vec![], 1));
    }

    #[test]
    fn an_edited_name_gives_its_original() {
        assert_eq!(unedited("IMG_E1234").as_deref(), Some("IMG_1234"));
        assert_eq!(unedited("IMG_1234"), None);
        assert_eq!(unedited("IMG_E"), None);
        assert_eq!(unedited("E"), None);
        assert_eq!(unedited("ÉÉÉE12"), None);
        // Only the phone's own way of naming counts: nothing else is taken for an edit.
        assert_eq!(unedited("ABCDE123"), None);
        assert_eq!(unedited("IMG_E12A4"), None);
        assert_eq!(unedited("DSC_E1234"), None);
    }

    #[test]
    fn only_what_is_in_the_camera_folders_is_asked_for() {
        let elsewhere = [
            plain("", "IMG_0001.JPG", 1),
            plain("102APPLE/deeper", "IMG_0002.JPG", 1),
            item(&[("/PhotoData/Sync/100SYNCD/IMG_0003.JPG", 1)]),
            item(&[("/PhotoData/CPLAssets/group1/IMG_0004.HEIC", 1)]),
        ];
        let wanted = Wanted::new(&elsewhere, &elsewhere);
        assert!(wanted.is_empty());
        assert_eq!(chosen(&wanted, &listed(&[("102APPLE", "IMG_0002.JPG", "", 1)])), (vec![], 4));
        // An edited version is kept outside the camera folders; its picture is found by the original.
        let edited = [edited("102APPLE", "IMG_2051", 1)];
        let wanted = Wanted::new(&edited, &edited);
        assert_eq!(wanted.pictures.keys().collect::<Vec<_>>(), [&("102APPLE".to_string(), "IMG_2051".to_string())]);
    }

    #[test]
    fn a_file_is_the_same_only_when_everything_about_it_is() {
        let listed = Object { identity: identity(1), ..listed(&[("202407_a", "ABCD1234.PNG", "IMG_2080.PNG", 40)])[1].clone() };
        assert!(is_same(&listed, &listed));
        for now in [
            Object { size: 41, ..listed.clone() },
            Object { parent: 3, ..listed.clone() },
            Object { is_folder: true, ..listed.clone() },
            Object { name: "ABCD1235.PNG".to_string(), ..listed.clone() },
            Object { original: None, ..listed.clone() },
            Object { fingerprint: fingerprint("AQAAAAAAAAAAAAAAAAAAAAAAAAAB"), ..listed.clone() },
            Object { identity: identity(2), ..listed.clone() },
        ] {
            assert!(!is_same(&now, &listed));
        }
        // Beyond 4 GB, the phone says the most there is, or what is left over.
        let large = Object { size: 6_000_000_000, ..listed.clone() };
        for (size, same) in [(6_000_000_000, true), (u32::MAX.into(), true), (6_000_000_000 - (1 << 32), true), (7, false), (6_000_000_001, false)] {
            assert_eq!(is_same(&Object { size, ..large.clone() }, &large), same, "{size}");
        }
        assert!(!is_same(&Object { size: u32::MAX.into(), ..listed.clone() }, &listed));
    }

    /// Random numbers, the same ones every time.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: usize) -> usize {
            for (left, by) in [(true, 13), (false, 7), (true, 17)] {
                self.0 ^= if left { self.0 << by } else { self.0 >> by };
            }
            (self.0 % sides as u64) as usize
        }

        fn is(&mut self, percent: usize) -> bool {
            self.roll(100) < percent
        }
    }

    const FILE: u16 = 0x3801;
    const FOLDER: u16 = 0x3001;
    const STORAGE: u32 = 0x0001_0001;

    /// A file on the pretended phone.
    #[derive(Debug, Clone, PartialEq)]
    struct Part {
        handle: u32,
        name: String,
        original: String,
        size: u64,
        print: Option<String>,
    }

    /// A picture on it, with its files, the main one first.
    #[derive(Debug, Clone, PartialEq)]
    struct Shot {
        id: usize,
        folder: String,
        stem: String,
        month: String,
        parts: Vec<Part>,
        is_edited: bool,
    }

    impl Shot {
        /// What the gallery makes of it.
        fn items(&self) -> Vec<Item> {
            let is_shown = |part: &&Part| part.original.starts_with("IMG_") && !part.original.ends_with("AAE");
            let files: Vec<(String, u64)> = self.parts.iter().filter(is_shown).map(|part| (format!("/DCIM/{}/{}", self.folder, part.original), part.size)).collect();
            let files: Vec<(&str, u64)> = files.iter().map(|(path, size)| (path.as_str(), *size)).collect();
            let mut items = vec![item(&files)];
            items[0].files[0].fingerprint = self.parts[0].print.as_deref().and_then(fingerprint);
            items.extend(self.is_edited.then(|| edited(&self.folder, &self.stem, 77)));
            for item in &mut items {
                item.identity = Some((self.id as u128 + 1).to_be_bytes());
            }
            items
        }

        fn looks_like(&self, other: &Shot) -> bool {
            other.parts.iter().any(|part| part.original == self.parts[0].original && camera_size(part.size) == camera_size(self.parts[0].size))
        }
    }

    /// A phone as the camera protocol shows it.
    struct Phone {
        dice: Dice,
        shots: Vec<Shot>,
        by_month: bool,
        /// Tells of many files at once, and what it calls each picture.
        is_recent: bool,
        /// Deletes a picture as a whole.
        is_thorough: bool,
        /// How often out of a hundred a picture gets another number while something is asked,
        churn: usize,
        /// and whether that can be the one that another picture had.
        swaps: bool,
        /// It was asked about a file last, and will be asked to delete it next.
        is_asked: bool,
        /// It turns the next delete down.
        says_no: bool,
        /// The pictures it does not let go of.
        keeps: HashSet<usize>,
        told: HashSet<u32>,
        next: u32,
    }

    impl Phone {
        fn new(seed: u64) -> Phone {
            let mut dice = Dice(seed * 0x9E37_79B9 + 1);
            let mut phone = Phone {
                shots: Vec::new(),
                by_month: dice.is(70),
                is_recent: dice.is(80),
                is_thorough: dice.is(60),
                churn: [0, 0, 1, 8][dice.roll(4)],
                swaps: false,
                is_asked: false,
                says_no: false,
                keeps: HashSet::new(),
                told: HashSet::new(),
                next: 50,
                dice: Dice(seed + 77),
            };
            phone.swaps = phone.is_recent && dice.is(30);
            for id in 0..dice.roll(14) {
                let (folder, number) = (format!("{}APPLE", 100 + dice.roll(3)), 2000 + dice.roll(6));
                let stem = format!("IMG_{number}");
                if phone.shots.iter().any(|shot| shot.folder == folder && shot.stem == stem) {
                    continue;
                }
                let is_saved = dice.is(30);
                let made_up = format!("{}{}", ["ABCD", "EFGH", "IJKL"][dice.roll(3)], 1000 + dice.roll(9000));
                let mut part = |extension: &str, size: u64, print: Option<String>| {
                    let name = format!("{}.{extension}", if is_saved { &made_up } else { &stem });
                    phone.next += 1;
                    Part { handle: phone.next, name, original: format!("{stem}.{extension}"), size, print }
                };
                let print = dice.is(80).then(|| format!("AQAAAAAAAAAAAAAAAAAAAAAAAAA{}", ['A', 'B', 'C'][dice.roll(3)]));
                let size = [10, 11, 5_000_000_000, 6_000_000_000][dice.roll(4)];
                let mut parts = vec![part(["HEIC", "MOV"][dice.roll(2)], size, print)];
                if parts[0].original.ends_with("HEIC") && dice.is(40) {
                    parts.push(part("MOV", [10, 11, 20][dice.roll(3)], None));
                }
                let is_edited = dice.is(30);
                if is_edited {
                    parts.push(part("AAE", 5, None));
                    parts.push(Part { name: format!("IMG_E{number}.HEIC"), original: "FullSizeRender.heic".to_string(), ..part("", 77, None) });
                }
                if dice.is(6) {
                    phone.keeps.insert(id);
                }
                phone.shots.push(Shot { id, folder, stem, month: format!("20240{}_a", 1 + dice.roll(3)), parts, is_edited });
            }
            phone
        }

        fn folders(&self) -> Vec<&str> {
            let mut folders: Vec<&str> = self.shots.iter().map(|shot| if self.by_month { &*shot.month } else { &*shot.folder }).collect();
            folders.sort();
            folders.dedup();
            folders
        }

        /// Everything it has, as it tells of it, or only what has this number.
        fn objects(&self, only: Option<u32>) -> Vec<(u32, Vec<u8>)> {
            let is_wide = only.is_none();
            let is_asked = |handle: u32| only.is_none_or(|only| only == handle);
            let folders = self.folders();
            let mut objects = vec![(1, told(FOLDER, 0, is_wide, u32::MAX, "DCIM", ""))];
            objects.extend(folders.iter().enumerate().map(|(at, folder)| (2 + at as u32, told(FOLDER, 0, is_wide, 1, folder, ""))));
            objects.retain(|(handle, _)| is_asked(*handle));
            for shot in &self.shots {
                let folder = if self.by_month { &shot.month } else { &shot.folder };
                let parent = 2 + folders.iter().position(|one| one == folder).unwrap() as u32;
                for part in shot.parts.iter().filter(|part| is_asked(part.handle)) {
                    let print = part.print.iter().map(|print| format!("FPRINT^{print}&")).collect::<String>();
                    let identity = if self.is_recent { format!("RUUID^00000000-0000-0000-0000-{:012X}/L0/001&", shot.id + 1) } else { String::new() };
                    let words = format!("CFN^x&{print}D^4&{identity}ON^{}", part.original);
                    let size = if is_wide { part.size } else { camera_size(part.size) };
                    objects.push((part.handle, told(FILE, size, is_wide, parent, &part.name, &words)));
                }
            }
            objects
        }

        fn renumber(&mut self) {
            if self.shots.is_empty() || !self.dice.is(self.churn) {
                return;
            }
            let (at, all) = (self.dice.roll(self.shots.len()), self.dice.is(20));
            if self.swaps {
                // Just before a delete, nothing could be done about it.
                let other = self.dice.roll(self.shots.len());
                if at != other && !self.is_asked {
                    let handles = [at, other].map(|at| self.shots[at].parts[0].handle);
                    self.shots[at].parts[0].handle = handles[1];
                    self.shots[other].parts[0].handle = handles[0];
                }
                return;
            }
            for (_, shot) in self.shots.iter_mut().enumerate().filter(|(which, _)| all || *which == at) {
                for part in &mut shot.parts {
                    self.next += 1;
                    part.handle = self.next;
                }
            }
        }

        fn answer(&mut self, request: &[u8]) -> Answer {
            self.renumber();
            let number = |at: usize| request.get(at..at + 4).map_or(0, |four| u32::from_le_bytes(four.try_into().unwrap()));
            let (operation, first) = ((number(4) >> 16) as u16, number(12));
            let numbers = |numbers: Vec<u32>| std::iter::once(numbers.len() as u32).chain(numbers).flat_map(u32::to_le_bytes).collect::<Vec<u8>>();
            assert_eq!((number(0) as usize, number(4) as u16), (request.len(), 1));
            self.is_asked = operation == ptp::INFO;
            let (code, data) = match operation {
                ptp::STORAGES => (ptp::OK, numbers(vec![STORAGE])),
                ptp::HANDLES => (ptp::OK, numbers(self.objects(None).into_iter().map(|(handle, _)| handle).collect())),
                ptp::FROM_THE_FIRST | ptp::NEXT_INFOS if !self.is_recent => (0x2005, vec![]),
                ptp::FROM_THE_FIRST => {
                    self.told.clear();
                    (ptp::OK, vec![])
                }
                ptp::NEXT_INFOS => {
                    assert_eq!(first, STORAGE);
                    let mut objects: Vec<_> = self.objects(None).into_iter().filter(|(handle, _)| !self.told.contains(handle)).collect();
                    objects.truncate(1 + self.dice.roll(9));
                    self.told.extend(objects.iter().map(|(handle, _)| handle));
                    let gone = if objects.is_empty() { 0 } else { self.dice.roll(3) as u64 };
                    // Now and then, all it was going to tell of is gone.
                    if self.dice.is(3) { (ptp::OK, list(&[], 2)) } else { (ptp::OK, list(&objects, gone)) }
                }
                ptp::INFO => match self.objects(Some(first)).pop() {
                    Some((_, told)) => (ptp::OK, told),
                    None => (ptp::NO_SUCH_FILE, vec![]),
                },
                0x100B => (self.delete(first), vec![]),
                other => panic!("a request that nobody meant to make: {other:x}"),
            };
            Answer { code: Some(code), data }
        }

        fn delete(&mut self, handle: u32) -> u16 {
            assert!(handle > 1 + self.folders().len() as u32 && handle != u32::MAX, "everything would be gone");
            let Some(at) = self.shots.iter().position(|shot| shot.parts.iter().any(|part| part.handle == handle)) else { return ptp::NO_SUCH_FILE };
            if std::mem::take(&mut self.says_no) || self.keeps.contains(&self.shots[at].id) {
                return 0x200F;
            }
            if self.is_thorough {
                self.shots.remove(at);
                return ptp::OK;
            }
            self.shots[at].parts.retain(|part| part.handle != handle);
            if self.shots[at].parts.is_empty() {
                self.shots.remove(at);
            }
            ptp::OK
        }
    }

    /// Carries the messages between the two until the delete is over.
    fn run(phone: &mut Phone, deletion: &mut Deletion, trouble: bool) -> Summary {
        let mut step = deletion.start(false);
        for _ in 0..200_000 {
            step = match step {
                Step::Ask(_) if trouble && phone.dice.is(1) => deletion.answered(&Answer::default()),
                Step::Ask(request) => {
                    phone.says_no |= trouble && phone.dice.is(1);
                    let is_delete = request[6..8] == [0x0B, 0x10];
                    assert_eq!(is_delete, deletion.target().is_some());
                    let answer = phone.answer(&request);
                    deletion.answered(&answer)
                }
                Step::Pause | Step::Broken => deletion.start(false),
                Step::Refused => deletion.go_on(),
                Step::Done(summary) => return summary,
            };
        }
        panic!("no end");
    }

    /// Deletes some pictures from many a phone, and looks at what is left.
    fn try_out(seeds: std::ops::Range<u64>) {
        let (mut went, mut stayed) = (0, 0);
        for seed in seeds {
            let mut phone = Phone::new(seed);
            let mut dice = Dice(seed * 31 + 5);
            let before = phone.shots.clone();
            // The gallery may not know of all pictures, and of some without a fingerprint.
            let seen: Vec<&Shot> = before.iter().filter(|_| !dice.is(8)).collect();
            let mut all: Vec<(usize, Item)> = seen.iter().flat_map(|shot| shot.items().into_iter().map(|item| (shot.id, item))).collect();
            for (_, item) in all.iter_mut().filter(|_| dice.is(10)) {
                item.files[0].fingerprint = None;
            }
            let has_library = dice.is(80);
            for (_, item) in all.iter_mut().filter(|_| !has_library) {
                item.identity = None;
            }
            let share = [20, 50, 100][dice.roll(3)];
            let wanted: HashSet<usize> = seen.iter().filter(|_| dice.is(share)).map(|shot| shot.id).collect();
            let items: Vec<Item> = all.iter().filter(|(id, _)| wanted.contains(id)).map(|(_, item)| item.clone()).collect();
            let all: Vec<Item> = all.into_iter().map(|(_, item)| item).collect();
            let trouble = dice.is(30);
            // Some were deleted on the phone since. Another one that looks the same can only be told apart by its identity.
            let looks_new = |shot: &Shot| before.iter().any(|other| !seen.iter().any(|one| one.id == other.id) && shot.looks_like(other));
            let has_identities = phone.is_recent && has_library;
            phone.shots.retain(|shot| !(wanted.contains(&shot.id) && dice.is(10) && (has_identities || !looks_new(shot))));
            let on_phone: HashSet<usize> = phone.shots.iter().map(|shot| shot.id).collect();

            let mut deletion = Deletion::new(Wanted::new(&items, &all));
            let summary = run(&mut phone, &mut deletion, trouble);
            let left: HashMap<usize, &Shot> = phone.shots.iter().map(|shot| (shot.id, shot)).collect();
            for shot in before.iter().filter(|shot| !wanted.contains(&shot.id)) {
                let now = left.get(&shot.id).unwrap_or_else(|| panic!("{seed}: {shot:?} is gone"));
                assert_eq!(now.parts.len(), shot.parts.len(), "{seed}: a part of {shot:?} is gone");
            }
            let rest: Vec<&Shot> = before.iter().filter(|shot| wanted.contains(&shot.id) && left.contains_key(&shot.id)).collect();
            let already_gone = wanted.iter().filter(|id| !on_phone.contains(id)).count();
            assert_eq!(summary.pictures, wanted.len());
            // An old phone that shows no real folders does not say what an edited version belongs to,
            // and the list of one that swaps numbers can lack a picture and have another one twice.
            let is_clear = !phone.swaps && (phone.is_thorough || phone.is_recent || !phone.by_month);
            if is_clear {
                assert_eq!(summary.kept + summary.missing, rest.len() + already_gone, "{seed}: {summary:?}, {rest:?}");
            }
            let ambiguous = |shot: &Shot| phone.by_month && !has_identities && before.iter().any(|other| other.id != shot.id && shot.looks_like(other));
            if phone.churn == 0 && !trouble && is_clear {
                for shot in &rest {
                    assert!(phone.keeps.contains(&shot.id) || ambiguous(shot), "{seed}: {shot:?} is still there");
                }
                assert!(summary.missing <= already_gone + rest.iter().filter(|shot| ambiguous(shot)).count(), "{seed}: {summary:?}");
            }
            went += wanted.len() - rest.len() - already_gone;
            stayed += rest.len();
        }
        // Enough of both for the test to mean something.
        assert!(went > 1_000 && stayed > 100, "{went} went, {stayed} stayed");
    }

    #[test]
    fn whatever_the_phone_does_only_what_was_chosen_goes() {
        let parts = [1..700, 700..1400, 1400..2100, 2100..2800];
        for part in parts.map(|seeds| std::thread::spawn(|| try_out(seeds))) {
            part.join().unwrap();
        }
    }

    fn quiet(shots: usize) -> (Phone, Vec<Item>) {
        let shots: Vec<Shot> = (0..shots)
            .map(|id| {
                let name = format!("IMG_{}.HEIC", 3000 + id);
                let part = Part { handle: 100 + id as u32, name: name.clone(), original: name, size: 10, print: None };
                Shot { id, folder: "102APPLE".to_string(), stem: format!("IMG_{}", 3000 + id), month: "202407_a".to_string(), parts: vec![part], is_edited: false }
            })
            .collect();
        let items = shots.iter().flat_map(Shot::items).collect();
        let phone = Phone { dice: Dice(5), shots, by_month: true, is_recent: true, is_thorough: true, churn: 0, swaps: false, is_asked: false, says_no: false, keeps: HashSet::new(), told: HashSet::new(), next: 900 };
        (phone, items)
    }

    #[test]
    fn the_phone_is_asked_for_its_list_then_about_the_file_then_to_delete_it_and_for_its_list_again() {
        let (mut phone, items) = quiet(3);
        phone.dice = Dice(1);
        let mut deletion = Deletion::new(Wanted::new(&items[1..2], &items));
        let mut asked = Vec::new();
        let mut step = deletion.start(false);
        while let Step::Ask(request) = step {
            asked.push((u16::from_le_bytes([request[6], request[7]]), request.get(12).copied()));
            step = deletion.answered(&phone.answer(&request));
        }
        asked.dedup_by_key(|(operation, first)| (*operation == ptp::NEXT_INFOS).then_some(()).ok_or((*operation, *first)));
        let list = [(ptp::STORAGES, None), (ptp::FROM_THE_FIRST, None), (ptp::NEXT_INFOS, Some(1)), (ptp::HANDLES, Some(0xFF))];
        assert_eq!(asked, [&list[..], &[(ptp::INFO, Some(101)), (0x100B, Some(101))], &list[..]].concat());
        assert_eq!(step, Step::Done(Summary { pictures: 1, kept: 0, missing: 0 }));
        assert_eq!(phone.shots.iter().map(|shot| shot.id).collect::<Vec<_>>(), [0, 2]);
    }

    #[test]
    fn a_real_folder_that_is_named_like_a_month_is_not_taken_for_one() {
        let (mut phone, mut items) = quiet(3);
        phone.by_month = false;
        phone.is_recent = false;
        for item in &mut items {
            item.identity = None;
        }
        // The second one was deleted on the phone, and a new one of its name and size is in another folder.
        let new = Shot { folder: "202407_a".to_string(), ..phone.shots.remove(1) };
        phone.shots.push(new.clone());
        // When the others are gone, so is their folder.
        let mut deletion = Deletion::new(Wanted::new(&items, &items));
        assert_eq!(run(&mut phone, &mut deletion, false), Summary { pictures: 3, kept: 0, missing: 1 });
        assert_eq!(phone.shots, [new]);
    }

    #[test]
    fn what_the_phone_does_not_let_go_of_is_reported_and_the_rest_goes() {
        let (mut phone, items) = quiet(40);
        phone.keeps = (0..20).collect();
        let mut deletion = Deletion::new(Wanted::new(&items, &items));
        assert_eq!(run(&mut phone, &mut deletion, false), Summary { pictures: 40, kept: 20, missing: 0 });
        assert_eq!((deletion.gone(), phone.shots.len()), (20, 20));
        // One that keeps everything is not asked for all of it.
        let (mut phone, items) = quiet(1000);
        phone.keeps = (0..1000).collect();
        let mut deletion = Deletion::new(Wanted::new(&items, &items));
        let mut asked = 0;
        let mut step = deletion.start(false);
        loop {
            step = match step {
                Step::Ask(request) => {
                    asked += usize::from(deletion.target().is_some());
                    deletion.answered(&phone.answer(&request))
                }
                Step::Pause => deletion.start(false),
                Step::Refused => deletion.go_on(),
                Step::Broken => panic!(),
                Step::Done(summary) => break assert_eq!(summary, Summary { pictures: 1000, kept: 1000, missing: 0 }),
            };
        }
        assert_eq!(asked, usize::from(REFUSALS_IN_A_ROW));
    }

    #[test]
    fn a_picture_that_was_unclear_once_is_left_alone_for_good() {
        let photo = [plain("102APPLE", "IMG_2060.HEIC", 30)];
        let wanted = Wanted::new(&photo, &photo);
        let mut past = no_past();
        // One of the two is new, and nothing says which.
        let both = List::new(listed(&[("202407__", "IMG_2060.HEIC", "", 30), ("202408__", "IMG_2060.HEIC", "", 30)]).into_iter());
        assert_eq!(wanted.choose(&both, &mut past), []);
        // Now the other one is gone, and this could be either.
        let one = List::new(listed(&[("202408__", "IMG_2060.HEIC", "", 30)]).into_iter());
        assert_eq!(wanted.choose(&one, &mut past), []);
        assert_eq!(wanted.choose(&one, &mut no_past()).len(), 1);
    }

    #[test]
    fn a_list_that_has_a_file_twice_is_read_again() {
        let photo = [plain("102APPLE", "IMG_3000.HEIC", 10)];
        let of = |identity: u8| told(FILE, 10, true, 2, "IMG_3000.HEIC", &format!("RUUID^00000000-0000-0000-0000-{identity:012}/L0/001&ON^IMG_3000.HEIC"));
        let answers = |second: Vec<u8>, live: &[u32]| {
            let mut deletion = Deletion::new(Wanted::new(&photo, &photo));
            deletion.start(false);
            let files = list(&[(2, told(FOLDER, 0, true, 1, "202407_a", "")), (100, of(1)), (102, second)], 0);
            let live = std::iter::once(live.len() as u32).chain(live.iter().copied()).flat_map(u32::to_le_bytes).collect();
            let mut step = Step::Pause;
            for data in [vec![1, 0, 0, 0, 1, 0, 1, 0], vec![], files, vec![0; 8], live] {
                step = deletion.answered(&Answer { code: Some(ptp::OK), data });
            }
            step
        };
        // While the list was read, the number went over to another file, and that one is missing now.
        assert_eq!(answers(of(1), &[2, 100, 102]), Step::Pause);
        // It only got another number itself.
        assert_eq!(answers(of(1), &[2, 102]), Step::Ask(ptp::command(ptp::INFO, &[102])));
        // Two pictures, of which either could be meant.
        assert_eq!(answers(of(2), &[2, 100, 102]), Step::Done(Summary { pictures: 1, kept: 0, missing: 1 }));
    }

    #[test]
    fn a_picture_that_is_not_on_the_list_yet_is_waited_for_only_while_the_list_fills() {
        let (mut phone, items) = quiet(3);
        let late = phone.shots.remove(1);
        let mut deletion = Deletion::new(Wanted::new(&items, &items));
        let mut through = |phone: &mut Phone, is_settling| {
            let mut step = deletion.start(is_settling);
            while let Step::Ask(request) = step {
                step = deletion.answered(&phone.answer(&request));
            }
            step
        };
        assert_eq!(through(&mut phone, true), Step::Pause);
        assert_eq!(phone.shots.len(), 2);
        phone.shots.push(late.clone());
        assert_eq!(through(&mut phone, true), Step::Done(Summary { pictures: 3, kept: 0, missing: 0 }));
        phone.shots.push(late);
        let mut deletion = Deletion::new(Wanted::new(&items, &items));
        assert_eq!(run(&mut phone, &mut deletion, false), Summary { pictures: 3, kept: 0, missing: 2 });
    }

    #[test]
    fn an_answer_that_makes_no_sense_ends_the_session() {
        let (mut phone, items) = quiet(3);
        for after in 0..6 {
            for answer in [Answer::default(), Answer { code: Some(ptp::OK), data: vec![9; 7] }, Answer { code: Some(0x2003), data: vec![] }] {
                let mut deletion = Deletion::new(Wanted::new(&items, &items));
                let mut step = deletion.start(false);
                for _ in 0..after {
                    let Step::Ask(request) = step else { panic!() };
                    step = deletion.answered(&phone.answer(&request));
                }
                let Step::Ask(request) = step else { panic!() };
                assert!(deletion.target().is_none());
                let next = deletion.answered(&answer);
                assert!(deletion.target().is_none());
                let expected = match u16::from_le_bytes([request[6], request[7]]) {
                    _ if answer.code.is_none() => Step::Broken,
                    ptp::STORAGES | ptp::HANDLES => Step::Broken,
                    // Without the long list, each file is asked for on its own.
                    ptp::FROM_THE_FIRST | ptp::NEXT_INFOS => continue,
                    // Of a file that the phone says nothing sensible about, it is not asked to do anything.
                    _ if answer.code == Some(ptp::OK) => continue,
                    _ => Step::Refused,
                };
                assert_eq!(next, expected, "{after} {answer:?}");
            }
        }
    }

    #[cfg(feature = "dev")]
    #[test]
    fn a_rehearsal_finds_the_files_and_deletes_none() {
        let (mut phone, items) = quiet(3);
        let mut deletion = Deletion::new(Wanted::new(&items[1..], &items));
        deletion.rehearse();
        assert_eq!(run(&mut phone, &mut deletion, false), Summary { pictures: 2, kept: 2, missing: 0 });
        assert_eq!(deletion.rehearsed().unwrap(), ["IMG_3001.HEIC=10 by identity", "IMG_3002.HEIC=10 by identity"]);
        assert_eq!(phone.shots.len(), 3);
    }
}

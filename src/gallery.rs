//! The gallery: the photos and videos on the phone, one item for each file.
//!
//! Photos shows one picture where the phone has several files: the original
//! and the edited version, or a raw photo and its JPEG. Here each of them is
//! an item of its own, with its own name and its own size, so that what is
//! listed is what a copy gives. Only the two halves of a Live Photo, the
//! photo and its short video, stay together.
//!
//! Nothing is passed over in silence: a file the library calls hidden is
//! marked, and photos of which the phone has no more than the entry in the
//! library, because the picture itself is in iCloud, are counted.

use crate::afc::{self, Afc};
use crate::digest::Fingerprint;
use crate::library::{Attr, Attrs, Identity};
use crate::{Error, Result};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

/// The folders that hold the folders with the originals: the camera's own,
/// and what a computer put there. A third kind, for photos that came from
/// iCloud, is `CLOUD`.
const PLACES: [&str; 3] = ["DCIM", "PhotoData/Sync", CLOUD];
const CLOUD: &str = "PhotoData/CPLAssets";
const SYNCED: &str = "/PhotoData/Sync/";
/// Below these, the same folders again: with edited versions, and with small pictures.
const EDITS: &str = "/PhotoData/Mutations/";
const PICTURES: &str = "/PhotoData/Thumbnails/V2";
/// What an edited version is called, before its extension.
const RENDER: &str = "FullSizeRender";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Photo,
    Video,
    /// A photo with a short video attached.
    Live,
}

/// One file to copy for an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// Where it is on the phone.
    pub path: String,
    /// The name it gets on the Mac.
    pub name: String,
    pub size: u64,
    /// What a copy has to come to, when the library says.
    pub fingerprint: Option<Fingerprint>,
}

/// Which of several versions of a picture an item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Version {
    /// There is no other.
    #[default]
    Only,
    /// What the camera took; the phone has an edited version as well.
    Original,
    Edited,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// The name of the main file.
    pub name: String,
    pub kind: Kind,
    pub version: Version,
    /// In the Hidden album.
    pub hidden: bool,
    /// When it was taken, in seconds since 1970.
    pub taken: f64,
    /// Length in seconds for a video the library knows; zero otherwise.
    pub duration: f64,
    /// What the photo library calls the picture. All its versions have the same.
    pub identity: Option<Identity>,
    /// The file the phone made its small picture of, when that is not this item's own first one.
    cover: Option<Box<str>>,
    /// The files that belong to the item, the main one first: one, or the two of a Live Photo.
    pub files: Vec<File>,
}

impl Item {
    pub fn size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    /// What tells this item from every other on the phone: where its main file is.
    pub fn id(&self) -> &str {
        self.files.first().map_or("", |file| &file.path)
    }

    /// The folder with the phone's own small pictures of the item.
    pub fn thumbnail(&self) -> String {
        format!("{PICTURES}{}", self.cover.as_deref().unwrap_or(self.id()))
    }

    /// What Photos shows as one picture: its folder, and its name without the
    /// extension. All versions of a picture are of one family, and the phone
    /// deletes them only together.
    pub fn family(&self) -> (&str, &str) {
        let path = self.id();
        let original = path.strip_prefix(EDITS).and_then(|rest| rest.rsplit_once("/Adjustments/")).map(|(original, _)| original);
        let original = original.unwrap_or_else(|| split(path.trim_start_matches('/')).0);
        original.rsplit_once('/').unwrap_or(("", original))
    }

    /// Whether a computer put it on the phone by syncing. Only a sync takes it off again.
    pub fn is_synced(&self) -> bool {
        self.id().starts_with(SYNCED)
    }

    /// An item of these files, of which there is no other version.
    pub fn new(kind: Kind, taken: f64, files: Vec<File>) -> Item {
        let name = files.first().map(|file| file.name.clone()).unwrap_or_default();
        Item { name, kind, version: Version::Only, hidden: false, taken, duration: 0.0, identity: None, cover: None, files }
    }
}

/// Which of the gallery's items are shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Show {
    All,
    Photos,
    Videos,
}

impl Show {
    /// Whether an item of `kind` is shown. A Live Photo is a photo.
    pub fn takes(self, kind: Kind) -> bool {
        match self {
            Show::All => true,
            Show::Photos => kind != Kind::Video,
            Show::Videos => kind == Kind::Video,
        }
    }
}

/// What the gallery is ordered by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    Date,
    Name,
    Size,
}

impl Sort {
    /// The direction an order starts in when it is chosen: the newest, the
    /// first of the alphabet and the largest come first.
    pub fn starts_ascending(self) -> bool {
        self == Sort::Name
    }
}

/// What the gallery shows, and in which order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arrangement {
    pub show: Show,
    pub sort: Sort,
    /// Oldest, A or smallest first.
    pub ascending: bool,
    /// Also what is in the Hidden album.
    pub hidden: bool,
}

impl Default for Arrangement {
    /// Everything, newest first.
    fn default() -> Arrangement {
        Arrangement { show: Show::All, sort: Sort::Date, ascending: false, hidden: false }
    }
}

impl Arrangement {
    /// Whether `item` is among what is shown.
    pub fn takes(self, item: &Item) -> bool {
        self.show.takes(item.kind) && (self.hidden || !item.hidden)
    }
}

/// Compares names the way the Finder lists them: without regard to case,
/// and numbers by their value, so that `IMG_9` comes before `IMG_10`.
pub fn compare_names(a: &str, b: &str) -> Ordering {
    let (x, y) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    while i < x.len() && j < y.len() {
        if x[i].is_ascii_digit() && y[j].is_ascii_digit() {
            let end = |bytes: &[u8], from: usize| from + bytes[from..].iter().take_while(|byte| byte.is_ascii_digit()).count();
            let (m, n) = (end(x, i), end(y, j));
            let zeros = |digits: &[u8]| digits.iter().take_while(|&&byte| byte == b'0').count();
            let (p, q) = (&x[i + zeros(&x[i..m])..m], &y[j + zeros(&y[j..n])..n]);
            // Without their leading zeros, the longer number is the larger.
            let order = p.len().cmp(&q.len()).then_with(|| p.cmp(q));
            if order != Ordering::Equal {
                return order;
            }
            (i, j) = (m, n);
        } else {
            // Both indexes are at the start of a character: they only ever
            // move past whole characters and past digits.
            let (Some(p), Some(q)) = (a[i..].chars().next(), b[j..].chars().next()) else { break };
            let order = p.to_lowercase().cmp(q.to_lowercase());
            if order != Ordering::Equal {
                return order;
            }
            i += p.len_utf8();
            j += q.len_utf8();
        }
    }
    (x.len() - i).cmp(&(y.len() - j)).then_with(|| a.cmp(b))
}

/// The places in `items` of the ones an arrangement shows, in its order.
pub fn arrange(items: &[Item], arrangement: Arrangement) -> Vec<usize> {
    let mut shown: Vec<usize> = (0..items.len()).filter(|&at| arrangement.takes(&items[at])).collect();
    // Sizes are sums over files; they are worked out once, not at every comparison.
    let sizes: Vec<u64> = if arrangement.sort == Sort::Size { items.iter().map(Item::size).collect() } else { Vec::new() };
    shown.sort_by(|&p, &q| {
        let (a, b) = (&items[p], &items[q]);
        let by_name = || compare_names(&a.name, &b.name);
        let by_date = || a.taken.total_cmp(&b.taken);
        let order = match arrangement.sort {
            Sort::Date => by_date().then_with(by_name),
            Sort::Name => by_name().then_with(by_date),
            Sort::Size => sizes[p].cmp(&sizes[q]).then_with(by_name),
        };
        if arrangement.ascending {
            order
        } else {
            order.reverse()
        }
    });
    shown
}

/// One file as the phone lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub size: u64,
    /// Last change, in nanoseconds since 1970.
    pub modified: u64,
}

/// One folder of originals with what is in it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Folder {
    /// Where it is, as the library writes it: `DCIM/102APPLE`.
    pub path: String,
    pub files: Vec<Entry>,
    /// The edited versions, by the original's name without its extension.
    pub edits: HashMap<String, Vec<Entry>>,
}

/// Everything there is in the gallery.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Listing {
    /// Newest first.
    pub items: Vec<Item>,
    /// How many photos and videos the library lists that are not on the phone, but in iCloud.
    pub elsewhere: usize,
    /// Whether the library could not be read. What is in Recently Deleted or
    /// hidden is then listed like everything else.
    pub is_plain: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Class {
    Image,
    Raw,
    Video,
    Other,
    /// Notes the phone keeps beside a picture, such as how it was edited.
    Note,
}

fn split(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot + 1..]),
        _ => (name, ""),
    }
}

fn class(extension: &str) -> Class {
    match extension.to_ascii_lowercase().as_str() {
        "heic" | "heif" | "hif" | "jpg" | "jpeg" | "png" | "gif" | "tif" | "tiff" | "webp" | "avif" | "bmp" | "jxl" | "jp2" | "psd" => Class::Image,
        "dng" | "raw" | "cr2" | "cr3" | "nef" | "nrw" | "arw" | "srf" | "sr2" | "raf" | "orf" | "rw2" | "pef" | "srw" | "3fr" | "iiq" | "gpr" => Class::Raw,
        "mov" | "mp4" | "m4v" | "3gp" | "3g2" | "avi" | "mpg" | "mpeg" | "mts" | "m2ts" | "mkv" | "webm" => Class::Video,
        "aae" | "plist" | "xmp" | "thm" => Class::Note,
        _ => Class::Other,
    }
}

/// Whether a name is one of the numbers programs give out, which says nothing to a person.
fn is_number(stem: &str) -> bool {
    let groups: Vec<&str> = stem.split('-').collect();
    groups.iter().map(|group| group.len()).eq([8, 4, 4, 4, 12]) && groups.iter().all(|group| group.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The name without its extension that the files of one picture share. The
/// video of a Live Photo that came from iCloud has `_3` added to it.
fn shared_stem<'a>(folder: &str, name: &'a str) -> &'a str {
    let stem = split(name).0;
    match stem.strip_suffix("_3") {
        Some(number) if folder.starts_with(CLOUD) && is_number(number) => number,
        _ => stem,
    }
}

/// The name the edited version of `name` gets: an `E` after the first four
/// characters, the way the phone itself names it for a camera import.
fn edited_name(stem: &str, extension: &str) -> String {
    let stem = match stem.strip_prefix("IMG_") {
        Some(rest) => format!("IMG_E{rest}"),
        None => format!("{stem} (Edited)"),
    };
    with_extension(&stem, &extension.to_ascii_uppercase())
}

fn with_extension(stem: &str, extension: &str) -> String {
    if extension.is_empty() {
        stem.to_string()
    } else {
        format!("{stem}.{extension}")
    }
}

/// The folders in `path`, without the ones that are not for people to see.
/// None when there is no such folder on this phone. One that can't be read
/// is an error: it may be full of photos, and nobody would miss them.
fn folders_in(afc: &mut Afc, path: &str) -> Result<Vec<String>> {
    let mut names = match afc.read_dir(path) {
        Ok(names) => names,
        Err(e) if e.is_not_found() => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    names.retain(|name| !name.starts_with('.'));
    let paths: Vec<String> = names.iter().map(|name| afc::join(path, name)).collect();
    let infos = afc.infos(&paths)?;
    Ok(names.into_iter().zip(infos).filter(|(_, info)| info.as_ref().is_ok_and(|info| info.is_dir)).map(|(name, _)| name).collect())
}

/// The files in each of `folders`, in their order. A folder that is gone holds none.
fn files_in(afc: &mut Afc, folders: &[String]) -> Result<Vec<Vec<Entry>>> {
    let listings = afc.read_dirs(folders)?;
    let mut paths = Vec::new();
    let mut whose = Vec::new();
    for (at, names) in listings.into_iter().enumerate() {
        let names = match names {
            Err(e) if e.is_not_found() => continue,
            names => names?,
        };
        for name in names.into_iter().filter(|name| !name.starts_with('.')) {
            paths.push(afc::join(&folders[at], &name));
            whose.push((at, name));
        }
    }
    let mut files = vec![Vec::new(); folders.len()];
    for ((at, name), info) in whose.into_iter().zip(afc.infos(&paths)?) {
        match info {
            Ok(info) if !info.is_dir => files[at].push(Entry { name, size: info.size, modified: info.modified }),
            Ok(_) => {}
            // Gone between the listing and the question.
            Err(e) if e.is_not_found() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(files)
}

/// Lists every original on the phone, with its edited versions.
pub fn scan(afc: &mut Afc) -> Result<Vec<Folder>> {
    let mut found = Vec::new();
    for place in PLACES {
        let names = match folders_in(afc, &format!("/{place}")) {
            // A phone may keep the library's own folders to itself, never the camera's.
            Err(e) if e.is_denied() && place != PLACES[0] => continue,
            names => names?,
        };
        let paths: Vec<String> = names.iter().map(|name| format!("/{place}/{name}")).collect();
        for (name, files) in names.into_iter().zip(files_in(afc, &paths)?) {
            found.push(Folder { path: format!("{place}/{name}"), files, edits: HashMap::new() });
        }
        let edited = format!("{EDITS}{place}");
        let names = match folders_in(afc, &edited) {
            Err(e) if e.is_denied() => continue,
            names => names?,
        };
        for name in names {
            let path = afc::join(&edited, &name);
            let stems = folders_in(afc, &path)?;
            let renders: Vec<String> = stems.iter().map(|stem| format!("{path}/{stem}/Adjustments")).collect();
            let mut edits: HashMap<String, Vec<Entry>> = HashMap::new();
            for (stem, mut files) in stems.into_iter().zip(files_in(afc, &renders)?) {
                files.retain(|file| split(&file.name).0 == RENDER);
                if !files.is_empty() {
                    edits.insert(stem, files);
                }
            }
            let folder = format!("{place}/{name}");
            match found.iter_mut().find(|known| known.path == folder) {
                Some(known) => known.edits = edits,
                None if edits.is_empty() => {}
                None => found.push(Folder { path: folder, files: Vec::new(), edits }),
            }
        }
    }
    Ok(found)
}

/// Sorts the files of one picture into items: the first photo takes the
/// video along, as the two halves of a Live Photo, and every other file is
/// an item of its own. `alone` says that the video is a picture of its own.
fn sort_out<'a>(files: &[&'a Entry], alone: bool) -> Vec<(Kind, Vec<&'a Entry>)> {
    let mut files: Vec<(Class, &Entry)> = files.iter().map(|file| (class(split(&file.name).1), *file)).filter(|(class, _)| *class != Class::Note).collect();
    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
    let is_photo = |class: Class| matches!(class, Class::Image | Class::Raw);
    let videos = files.iter().filter(|(class, _)| *class == Class::Video).count();
    let is_live = !alone && videos == 1 && files.first().is_some_and(|(class, _)| is_photo(*class));
    let mut items: Vec<(Kind, Vec<&Entry>)> = Vec::new();
    for (class, file) in files {
        match class {
            Class::Video if is_live => {
                items[0].0 = Kind::Live;
                items[0].1.push(file);
            }
            Class::Video => items.push((Kind::Video, vec![file])),
            _ => items.push((Kind::Photo, vec![file])),
        }
    }
    items
}

/// Makes the gallery's items out of the listed files, newest first.
///
/// With `attrs`, what is in Recently Deleted is left out, what is hidden is
/// marked, and dates come from the library; without, every file shows and
/// dates are the files' own.
pub fn build(folders: &[Folder], attrs: Option<&Attrs>) -> Listing {
    let mut items = Vec::new();
    // The library's entries whose files were found.
    let mut seen: HashSet<(&str, &str)> = HashSet::new();
    for folder in folders {
        let known = attrs.and_then(|attrs| attrs.get(&folder.path));
        // The library's entry of a picture, by the name its files share.
        let entries: HashMap<&str, (&str, &Attr)> =
            known.iter().flat_map(|known| known.iter()).map(|(name, attr)| (shared_stem(&folder.path, name), (name.as_str(), attr))).collect();
        let mut pictures: BTreeMap<&str, Vec<&Entry>> = BTreeMap::new();
        for file in &folder.files {
            pictures.entry(shared_stem(&folder.path, &file.name)).or_default().push(file);
        }
        // An edited version is there also when its original is not on the phone any more.
        for stem in folder.edits.keys() {
            pictures.entry(stem).or_default();
        }
        for (stem, files) in pictures {
            let entry = entries.get(stem).copied();
            if let Some((name, _)) = entry {
                seen.insert((folder.path.as_str(), name));
            }
            let attr = entry.map(|(_, attr)| attr);
            // The folders for iCloud keep files for a while that are in the library no longer,
            // and those for edited versions keep some whose original was deleted.
            let is_leftover = attrs.is_some() && attr.is_none() && (files.is_empty() || folder.path.starts_with(CLOUD));
            if is_leftover || attr.is_some_and(|attr| attr.trashed) {
                continue;
            }
            let edits = folder.edits.get(stem);
            // The name a person knows, where the phone's own is a number.
            let given = attr.and_then(|attr| attr.given.as_deref()).map(|given| split(given).0).filter(|given| is_number(stem) && !is_number(given) && !given.contains('/'));
            let shown = given.unwrap_or(stem);
            let own_row = |file: &Entry| known.is_some_and(|known| known.contains_key(&file.name));
            let alone = files.iter().filter(|file| own_row(file)).count() > 1;
            let cover = entry.map(|(name, _)| name).or_else(|| files.iter().map(|file| file.name.as_str()).min_by_key(|name| class(split(name).1)));
            let mut add = |kind: Kind, version: Version, files: Vec<(File, u64)>| {
                let Some((main, modified)) = files.first() else { return };
                let cover = cover.map(|name| format!("/{}/{name}", folder.path)).filter(|cover| *cover != main.path);
                let is_unknown = class(split(&main.name).1) == Class::Other;
                items.push(Item {
                    name: main.name.clone(),
                    kind: if is_unknown && attr.is_some_and(|attr| attr.video) { Kind::Video } else { kind },
                    version,
                    hidden: attr.is_some_and(|attr| attr.hidden),
                    taken: attr.map_or(*modified as f64 / 1e9, |attr| attr.taken),
                    duration: attr.map_or(0.0, |attr| attr.duration),
                    identity: attr.and_then(|attr| attr.identity),
                    cover: cover.map(String::into_boxed_str),
                    files: files.into_iter().map(|(file, _)| file).collect(),
                });
            };
            for (kind, files) in sort_out(&files, alone) {
                let file = |file: &Entry| {
                    let name = if given.is_some() { with_extension(shown, split(&file.name).1) } else { file.name.clone() };
                    // The library has one of the file its entry is about, not of the video of a Live Photo.
                    let fingerprint = known.and_then(|known| known.get(&file.name)).and_then(|attr| attr.original);
                    (File { path: format!("/{}/{}", folder.path, file.name), name, size: file.size, fingerprint }, file.modified)
                };
                add(kind, if edits.is_some() { Version::Original } else { Version::Only }, files.into_iter().map(file).collect());
            }
            let renders: Vec<&Entry> = edits.iter().flat_map(|edits| edits.iter()).collect();
            for (kind, files) in sort_out(&renders, false) {
                let main = files.first().map(|file| file.name.clone());
                let file = |file: &Entry| {
                    let name = edited_name(shown, split(&file.name).1);
                    let fingerprint = attr.and_then(|attr| attr.edited).filter(|_| main.as_ref() == Some(&file.name));
                    (File { path: format!("{EDITS}{}/{stem}/Adjustments/{}", folder.path, file.name), name, size: file.size, fingerprint }, file.modified)
                };
                add(kind, Version::Edited, files.into_iter().map(file).collect());
            }
        }
    }
    items.sort_by(|a, b| b.taken.total_cmp(&a.taken).then_with(|| b.name.cmp(&a.name)));
    let is_place = |folder: &str| PLACES.iter().any(|place| folder.strip_prefix(place).is_some_and(|rest| rest.starts_with('/')));
    let elsewhere = attrs.map_or(0, |attrs| {
        let listed = attrs.iter().filter(|(folder, _)| is_place(folder)).flat_map(|(folder, files)| files.iter().map(move |(name, attr)| (folder, name, attr)));
        listed.filter(|(folder, name, attr)| !attr.trashed && !seen.contains(&(folder.as_str(), name.as_str()))).count()
    });
    Listing { items, elsewhere, is_plain: attrs.is_none() }
}

/// Reads an item's small picture from its folder on the phone
/// (`Item::thumbnail`). `None` when the phone has not made one.
pub fn thumbnail(afc: &mut Afc, folder: &str) -> Result<Option<Vec<u8>>> {
    let names = match afc.read_dir(folder) {
        Ok(names) => names,
        Err(e) if e.is_not_found() => return Ok(None),
        Err(e) => return Err(e),
    };
    let Some(name) = names.iter().find(|n| class(split(n).1) == Class::Image) else { return Ok(None) };
    let path = afc::join(folder, name);
    let size = afc.info(&path)?.size;
    if size == 0 || size > 16 << 20 {
        return Ok(None);
    }
    let handle = afc.open(&path, afc::Mode::Read)?;
    let mut data = Vec::with_capacity(size as usize);
    let result = afc.read_through(handle, size, &mut [0; 32 << 10], |piece| {
        data.extend_from_slice(piece);
        Ok(())
    });
    let closed = afc.close(handle);
    match result.and(closed) {
        // Half a picture is none.
        Err(Error::Short) => Ok(None),
        result => result.map(|()| Some(data)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Attr;

    /// A folder of originals from `(name, size, last change in seconds)`.
    fn folder(path: &str, files: &[(&str, u64, u64)]) -> Folder {
        let entry = |&(name, size, modified): &(&str, u64, u64)| Entry { name: name.into(), size, modified: modified * 1_000_000_000 };
        Folder { path: path.into(), files: files.iter().map(entry).collect(), edits: HashMap::new() }
    }

    /// The same with edited versions, each a stem and the renders' names and sizes.
    fn with_edits(mut folder: Folder, edits: &[(&str, &[(&str, u64)])]) -> Folder {
        for (stem, renders) in edits {
            let render = |&(name, size): &(&str, u64)| Entry { name: name.into(), size, modified: 9_000_000_000 };
            folder.edits.insert(stem.to_string(), renders.iter().map(render).collect());
        }
        folder
    }

    #[test]
    fn every_file_gets_the_fingerprint_that_is_its_own() {
        let folders = [with_edits(
            folder("DCIM/100APPLE", &[("IMG_0001.HEIC", 10, 1), ("IMG_0001.MOV", 20, 1), ("IMG_0002.MOV", 30, 2), ("IMG_0003.JPG", 40, 3)]),
            &[("IMG_0001", &[("FullSizeRender.heic", 11), ("FullSizeRender.mov", 21)]), ("IMG_0002", &[("FullSizeRender.mov", 31)])],
        )];
        let row = |n: u8| Attr { original: Some([n; 20]), edited: Some([n + 100; 20]), ..Attr::default() };
        let attrs = known(&[("DCIM/100APPLE", "IMG_0001.HEIC", row(1)), ("DCIM/100APPLE", "IMG_0002.MOV", row(2))]);
        let listing = build(&folders, Some(&attrs));
        let mut prints: Vec<(&str, Option<u8>)> =
            listing.items.iter().flat_map(|item| &item.files).map(|file| (file.name.as_str(), file.fingerprint.map(|print| print[0]))).collect();
        prints.sort_unstable();
        // Of the video of a Live Photo there is none, nor of what the library doesn't know.
        let expected = [
            ("IMG_0001.HEIC", Some(1)),
            ("IMG_0001.MOV", None),
            ("IMG_0002.MOV", Some(2)),
            ("IMG_0003.JPG", None),
            ("IMG_E0001.HEIC", Some(101)),
            ("IMG_E0001.MOV", None),
            ("IMG_E0002.MOV", Some(102)),
        ];
        assert_eq!(prints, expected);
    }

    #[test]
    fn a_folder_that_can_not_be_read_is_not_taken_for_an_empty_one() {
        use crate::afc::standin::StandIn;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::Ordering;
        let root = std::env::temp_dir().join(format!("lug-test-{}-unread", std::process::id()));
        for place in ["DCIM/101TESTS", "DCIM/102TESTS", "PhotoData/Sync/100SYNCD"] {
            std::fs::create_dir_all(root.join(place)).unwrap();
            std::fs::write(root.join(place).join("IMG_0001.JPG"), b"photo").unwrap();
        }
        let phone = StandIn::new(&root);
        let count = || scan(&mut phone.connect().unwrap()).map(|folders| folders.iter().map(|folder| folder.files.len()).sum::<usize>());
        assert_eq!(count().unwrap(), 3);
        for (place, left) in [("DCIM", None), ("DCIM/102TESTS", None), ("PhotoData/Sync", Some(2))] {
            let allow = |mode| std::fs::set_permissions(root.join(place), std::fs::Permissions::from_mode(mode)).unwrap();
            allow(0);
            let counted = count();
            allow(0o755);
            assert_eq!(counted.ok(), left, "{place}");
        }
        // A phone whose file service has too many files open lists nothing, and that is told too.
        phone.faults.most_files.store(1, Ordering::SeqCst);
        let mut worn = phone.connect().unwrap();
        assert!(worn.checksum("/DCIM/101TESTS/IMG_0001.JPG", 0, 5).unwrap().is_some());
        assert!(scan(&mut worn).is_err_and(|error| error.needs_restart()));
        // One without any photos has an empty gallery.
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::create_dir(&root).unwrap();
        phone.faults.most_files.store(0, Ordering::SeqCst);
        assert_eq!(count().unwrap(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn known(entries: &[(&str, &str, Attr)]) -> Attrs {
        let mut attrs = Attrs::new();
        for (folder, name, attr) in entries {
            attrs.entry(folder.to_string()).or_default().insert(name.to_string(), attr.clone());
        }
        attrs
    }

    fn names(listing: &Listing) -> Vec<&str> {
        listing.items.iter().map(|i| i.name.as_str()).collect()
    }

    fn files(item: &Item) -> Vec<(&str, u64)> {
        item.files.iter().map(|f| (f.name.as_str(), f.size)).collect()
    }

    #[test]
    fn files_become_items_newest_first() {
        let folders = [
            folder("DCIM/100APPLE", &[("IMG_0001.HEIC", 10, 100), ("IMG_0002.MOV", 20, 300), ("IMG_0001.AAE", 1, 100)]),
            folder("DCIM/101APPLE", &[("IMG_0003.JPG", 30, 200)]),
        ];
        let listing = build(&folders, None);
        let items = &listing.items;
        assert_eq!(names(&listing), ["IMG_0002.MOV", "IMG_0003.JPG", "IMG_0001.HEIC"]);
        assert_eq!((items[0].kind, items[1].kind), (Kind::Video, Kind::Photo));
        assert_eq!(items[0].files, [File { path: "/DCIM/100APPLE/IMG_0002.MOV".into(), name: "IMG_0002.MOV".into(), size: 20, fingerprint: None }]);
        assert_eq!(items[0].id(), "/DCIM/100APPLE/IMG_0002.MOV");
        assert_eq!(items[0].thumbnail(), "/PhotoData/Thumbnails/V2/DCIM/100APPLE/IMG_0002.MOV");
        assert_eq!(items[0].family(), ("DCIM/100APPLE", "IMG_0002"));
        assert_eq!(items[2].taken, 100.0);
        assert!(listing.is_plain);
    }

    #[test]
    fn a_live_photo_is_one_item_with_two_files() {
        let listing = build(&[folder("DCIM/100APPLE", &[("IMG_0007.MOV", 500, 50), ("IMG_0007.HEIC", 100, 50)])], None);
        assert_eq!(names(&listing), ["IMG_0007.HEIC"]);
        assert_eq!(listing.items[0].kind, Kind::Live);
        assert_eq!(files(&listing.items[0]), [("IMG_0007.HEIC", 100), ("IMG_0007.MOV", 500)]);
        assert_eq!(listing.items[0].size(), 600);
    }

    #[test]
    fn a_photo_and_a_video_the_library_lists_separately_stay_apart() {
        let folders = [folder("DCIM/100APPLE", &[("IMG_0007.MOV", 500, 50), ("IMG_0007.JPG", 100, 50)])];
        let row = || Attr { taken: 50.0, ..Attr::default() };
        let attrs = known(&[("DCIM/100APPLE", "IMG_0007.JPG", row()), ("DCIM/100APPLE", "IMG_0007.MOV", row())]);
        let listing = build(&folders, Some(&attrs));
        assert_eq!(names(&listing), ["IMG_0007.MOV", "IMG_0007.JPG"]);
        assert!(listing.items.iter().all(|item| item.files.len() == 1));
    }

    #[test]
    fn the_same_number_in_two_folders_is_two_items() {
        let folders = [folder("DCIM/100APPLE", &[("IMG_0001.JPG", 1, 1)]), folder("DCIM/101APPLE", &[("IMG_0001.MOV", 1, 2)])];
        let items = build(&folders, None).items;
        assert_eq!(items.len(), 2);
        assert_eq!((items[0].kind, items[1].kind), (Kind::Video, Kind::Photo));
        assert_ne!(items[0].family(), items[1].family());
    }

    #[test]
    fn an_edited_video_and_its_original_are_two_items_of_their_own_size() {
        let original = folder("DCIM/103APPLE", &[("IMG_3280.MOV", 1000, 2), ("IMG_3281.MOV", 7, 1)]);
        let folders = [with_edits(original, &[("IMG_3280", &[("FullSizeRender.mov", 900)])])];
        let attrs = known(&[("DCIM/103APPLE", "IMG_3280.MOV", Attr { taken: 2.0, duration: 12.0, video: true, ..Attr::default() })]);
        for listing in [build(&folders, None), build(&folders, Some(&attrs))] {
            assert_eq!(names(&listing), ["IMG_E3280.MOV", "IMG_3280.MOV", "IMG_3281.MOV"]);
            for (item, size, version) in [(0, 900, Version::Edited), (1, 1000, Version::Original), (2, 7, Version::Only)] {
                let item = &listing.items[item];
                assert_eq!((item.files.len(), item.size(), item.version, item.kind), (1, size, version, Kind::Video));
            }
        }
        let items = build(&folders, Some(&attrs)).items;
        assert_eq!(items[0].id(), "/PhotoData/Mutations/DCIM/103APPLE/IMG_3280/Adjustments/FullSizeRender.mov");
        assert_eq!((items[0].taken, items[0].duration), (2.0, 12.0));
        // Both are the same picture to the phone: it has one small picture of it, and deletes it whole.
        assert_eq!(items[0].thumbnail(), items[1].thumbnail());
        assert_eq!(items[0].family(), ("DCIM/103APPLE", "IMG_3280"));
        assert_eq!(items[0].family(), items[1].family());
    }

    #[test]
    fn every_version_of_a_photo_is_listed() {
        let shot = folder("DCIM/103APPLE", &[("IMG_0009.DNG", 900, 5), ("IMG_0009.JPG", 90, 5), ("IMG_0010.HEIC", 40, 4), ("IMG_0010.MOV", 60, 4)]);
        let renders: [(&str, &[(&str, u64)]); 2] = [
            ("IMG_0009", &[("FullSizeRender.heic", 70), ("FullSizeRender.jpg", 80)]),
            ("IMG_0010", &[("FullSizeRender.mov", 50), ("FullSizeRender.heic", 30)]),
        ];
        let items = build(&[with_edits(shot, &renders)], None).items;
        let mut listed: Vec<_> = items.iter().map(files).collect();
        listed.sort();
        assert_eq!(
            listed,
            [
                vec![("IMG_0009.DNG", 900)],
                vec![("IMG_0009.JPG", 90)],
                vec![("IMG_0010.HEIC", 40), ("IMG_0010.MOV", 60)],
                vec![("IMG_E0009.HEIC", 70)],
                vec![("IMG_E0009.JPG", 80)],
                vec![("IMG_E0010.HEIC", 30), ("IMG_E0010.MOV", 50)],
            ]
        );
    }

    #[test]
    fn what_was_deleted_is_left_out_and_what_is_hidden_is_marked() {
        let shot = |name| (name, 1, 1);
        let folders = [folder("DCIM/100APPLE", &["IMG_0001.HEIC", "IMG_0002.HEIC", "IMG_0003.HEIC", "IMG_0004.HEIC"].map(shot))];
        let attrs = known(&[
            ("DCIM/100APPLE", "IMG_0001.HEIC", Attr { trashed: true, ..Attr::default() }),
            ("DCIM/100APPLE", "IMG_0002.HEIC", Attr { hidden: true, ..Attr::default() }),
            ("DCIM/100APPLE", "IMG_0003.HEIC", Attr { taken: 9000.0, ..Attr::default() }),
        ]);
        let listing = build(&folders, Some(&attrs));
        assert_eq!(names(&listing), ["IMG_0003.HEIC", "IMG_0004.HEIC", "IMG_0002.HEIC"]);
        assert_eq!(listing.items[0].taken, 9000.0);
        assert!(listing.items[2].hidden && !listing.items[1].hidden && !listing.is_plain);
        // Hidden ones come up only when they are asked for.
        assert_eq!(arrange(&listing.items, Arrangement::default()), [0, 1]);
        assert_eq!(arrange(&listing.items, Arrangement { hidden: true, ..Arrangement::default() }), [0, 1, 2]);
        // Without the library nothing can be left out.
        assert_eq!(build(&folders, None).items.len(), 4);
    }

    #[test]
    fn photos_synced_from_a_computer_are_listed() {
        let folders = [folder("PhotoData/Sync/100SYNCD", &[("IMG_0001.JPG", 5, 1)]), folder("DCIM/100APPLE", &[("IMG_0001.JPG", 6, 2)])];
        let number = "0A1B2C3D-0000-4000-8000-0123456789AB.JPEG";
        let attrs = known(&[("PhotoData/Sync/100SYNCD", "IMG_0001.JPG", Attr { taken: 1.0, given: Some(number.into()), ..Attr::default() })]);
        let listing = build(&folders, Some(&attrs));
        // The number it came with says less than the name the phone gave it.
        assert_eq!(names(&listing), ["IMG_0001.JPG", "IMG_0001.JPG"]);
        assert_eq!(listing.items.iter().map(Item::is_synced).collect::<Vec<_>>(), [false, true]);
        assert_eq!(listing.items[1].thumbnail(), "/PhotoData/Thumbnails/V2/PhotoData/Sync/100SYNCD/IMG_0001.JPG");
        assert_eq!(listing.items[1].family(), ("PhotoData/Sync/100SYNCD", "IMG_0001"));
    }

    #[test]
    fn photos_from_icloud_get_their_names_back_and_missing_ones_are_counted() {
        let (one, two, three) = ("0A1B2C3D-0000-4000-8000-0123456789AB", "0A1B2C3D-0000-4000-8000-0123456789AC", "0A1B2C3D-0000-4000-8000-0123456789AD");
        let (photo, video) = (format!("{one}.HEIC"), format!("{one}_3.MOV"));
        let leftover = format!("{two}.JPG");
        let group = "PhotoData/CPLAssets/group12";
        let folders = [folder(group, &[(&photo, 10, 1), (&video, 20, 1), (&leftover, 5, 1)])];
        let row = |given: &str| Attr { given: Some(given.into()), ..Attr::default() };
        let attrs = known(&[
            (group, &photo, row("IMG_4001.HEIC")),
            (group, &format!("{three}.HEIC"), row("IMG_4002.HEIC")),
            ("DCIM/100APPLE", "IMG_0009.HEIC", Attr::default()),
            ("DCIM/100APPLE", "IMG_0010.HEIC", Attr { trashed: true, ..Attr::default() }),
            ("PhotoData/PhotoCloudSharingData/1", "x.JPG", Attr::default()),
        ]);
        let listing = build(&folders, Some(&attrs));
        assert_eq!(listing.items.iter().map(files).collect::<Vec<_>>(), [[("IMG_4001.HEIC", 10), ("IMG_4001.MOV", 20)]]);
        assert_eq!(listing.items[0].kind, Kind::Live);
        assert_eq!(listing.elsewhere, 2);
    }

    #[test]
    fn an_edited_version_without_its_original_is_listed() {
        let folders = [with_edits(folder("DCIM/100APPLE", &[]), &[("IMG_0001", &[("FullSizeRender.jpg", 9)]), ("IMG_0002", &[("FullSizeRender.jpg", 9)])])];
        let attrs = known(&[("DCIM/100APPLE", "IMG_0001.HEIC", Attr { taken: 5.0, ..Attr::default() })]);
        let listing = build(&folders, Some(&attrs));
        assert_eq!(names(&listing), ["IMG_E0001.JPG"]);
        assert_eq!((listing.items[0].taken, listing.elsewhere), (5.0, 0));
    }

    #[test]
    fn files_of_a_kind_that_is_not_known_are_listed_too() {
        let folders = [folder("DCIM/100APPLE", &[("IMG_0001.XYZ", 1, 2), ("IMG_0002.XYZ", 1, 1)])];
        let attrs = known(&[("DCIM/100APPLE", "IMG_0001.XYZ", Attr { video: true, taken: 2.0, ..Attr::default() })]);
        let items = build(&folders, Some(&attrs)).items;
        assert_eq!(items.iter().map(|item| item.kind).collect::<Vec<_>>(), [Kind::Video, Kind::Photo]);
    }

    #[test]
    fn the_phone_is_read_folder_by_folder() {
        let root = std::env::temp_dir().join(format!("lug-test-{}-scan", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (path, size) in [
            ("DCIM/100APPLE/IMG_0001.MOV", 10),
            ("DCIM/100APPLE/.hidden", 1),
            ("DCIM/.MISC/x.JPG", 1),
            ("DCIM/notes.bin", 1),
            ("PhotoData/Sync/100SYNCD/IMG_0001.JPG", 5),
            ("PhotoData/Mutations/DCIM/100APPLE/IMG_0001/Adjustments/FullSizeRender.mov", 9),
            ("PhotoData/Mutations/DCIM/100APPLE/IMG_0001/Adjustments/Adjustments.plist", 2),
            ("PhotoData/Mutations/DCIM/100APPLE/IMG_0002/Adjustments/Adjustments.plist", 2),
            ("PhotoData/Mutations/DCIM/101APPLE/IMG_0003/Adjustments/FullSizeRender.jpg", 3),
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, vec![0; size]).unwrap();
        }
        let phone = crate::afc::standin::StandIn::new(&root);
        let folders = scan(&mut phone.connect().unwrap()).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        let found: Vec<(&str, usize, usize)> = folders.iter().map(|f| (f.path.as_str(), f.files.len(), f.edits.len())).collect();
        assert_eq!(found, [("DCIM/100APPLE", 1, 1), ("DCIM/101APPLE", 0, 1), ("PhotoData/Sync/100SYNCD", 1, 0)]);
        let mut sizes: Vec<_> = build(&folders, None).items.iter().map(|item| (item.name.clone(), item.size())).collect();
        sizes.sort();
        assert_eq!(sizes, [("IMG_0001.JPG".into(), 5), ("IMG_0001.MOV".into(), 10), ("IMG_E0001.MOV".into(), 9), ("IMG_E0003.JPG".into(), 3)]);
    }

    fn item(name: &str, kind: Kind, taken: f64, size: u64) -> Item {
        Item::new(kind, taken, vec![File { path: format!("/DCIM/100APPLE/{name}"), name: name.into(), size, fingerprint: None }])
    }

    fn arranged(items: &[Item], show: Show, sort: Sort, ascending: bool) -> Vec<&str> {
        arrange(items, Arrangement { show, sort, ascending, hidden: false }).into_iter().map(|at| items[at].name.as_str()).collect()
    }

    #[test]
    fn the_gallery_shows_photos_videos_or_both() {
        let items = [
            item("IMG_0001.HEIC", Kind::Photo, 1.0, 10),
            item("IMG_0002.MOV", Kind::Video, 2.0, 20),
            item("IMG_0003.HEIC", Kind::Live, 3.0, 30),
        ];
        assert_eq!(arranged(&items, Show::All, Sort::Date, false), ["IMG_0003.HEIC", "IMG_0002.MOV", "IMG_0001.HEIC"]);
        // A Live Photo is a photo, though one of its files is a video.
        assert_eq!(arranged(&items, Show::Photos, Sort::Date, false), ["IMG_0003.HEIC", "IMG_0001.HEIC"]);
        assert_eq!(arranged(&items, Show::Videos, Sort::Date, false), ["IMG_0002.MOV"]);
        assert!(arrange(&[], Arrangement::default()).is_empty());
    }

    #[test]
    fn the_gallery_is_ordered_by_date_name_or_size_in_either_direction() {
        let items = [
            item("IMG_0010.HEIC", Kind::Photo, 300.0, 5),
            item("IMG_0009.MOV", Kind::Video, 100.0, 900),
            item("img_0002.jpg", Kind::Photo, 200.0, 40),
        ];
        assert_eq!(arranged(&items, Show::All, Sort::Date, false), ["IMG_0010.HEIC", "img_0002.jpg", "IMG_0009.MOV"]);
        assert_eq!(arranged(&items, Show::All, Sort::Date, true), ["IMG_0009.MOV", "img_0002.jpg", "IMG_0010.HEIC"]);
        assert_eq!(arranged(&items, Show::All, Sort::Name, true), ["img_0002.jpg", "IMG_0009.MOV", "IMG_0010.HEIC"]);
        assert_eq!(arranged(&items, Show::All, Sort::Name, false), ["IMG_0010.HEIC", "IMG_0009.MOV", "img_0002.jpg"]);
        assert_eq!(arranged(&items, Show::All, Sort::Size, false), ["IMG_0009.MOV", "img_0002.jpg", "IMG_0010.HEIC"]);
        assert_eq!(arranged(&items, Show::All, Sort::Size, true), ["IMG_0010.HEIC", "img_0002.jpg", "IMG_0009.MOV"]);
        // The order holds within what is shown.
        assert_eq!(arranged(&items, Show::Photos, Sort::Size, false), ["img_0002.jpg", "IMG_0010.HEIC"]);
    }

    #[test]
    fn the_default_arrangement_is_the_order_the_gallery_is_built_in() {
        let folders = [
            folder("DCIM/100APPLE", &[("IMG_0001.HEIC", 10, 100), ("IMG_0002.MOV", 20, 300)]),
            folder("DCIM/101APPLE", &[("IMG_0003.JPG", 30, 200), ("IMG_0004.JPG", 30, 200)]),
        ];
        assert_eq!(arrange(&build(&folders, None).items, Arrangement::default()), [0, 1, 2, 3]);
    }

    #[test]
    fn names_compare_as_the_finder_lists_them() {
        use Ordering::{Equal, Greater, Less};
        assert_eq!(compare_names("IMG_9.JPG", "IMG_10.JPG"), Less);
        assert_eq!(compare_names("IMG_10.JPG", "IMG_9.JPG"), Greater);
        assert_eq!(compare_names("apple", "Banana"), Less);
        assert_eq!(compare_names("Banana", "apple"), Greater);
        assert_eq!(compare_names("a", "ab"), Less);
        assert_eq!(compare_names("same", "same"), Equal);
        // The same number written with more zeros is the same number; the spelling then decides.
        assert_eq!(compare_names("IMG_007", "IMG_7"), Less);
        assert_eq!(compare_names("IMG_007a", "IMG_7b"), Less);
        assert_eq!(compare_names("Éclair 2", "éclair 10"), Less);
        assert_eq!(compare_names("", "a"), Less);
        assert_eq!(compare_names("123456789012345678901234567890", "9"), Greater);
    }

    #[test]
    fn edited_names() {
        assert_eq!(edited_name("IMG_1234", "jpg"), "IMG_E1234.JPG");
        assert_eq!(edited_name("Lake", "mov"), "Lake (Edited).MOV");
        assert_eq!(edited_name("X", ""), "X (Edited)");
    }

    #[test]
    fn numbers_are_told_from_names() {
        assert!(is_number("0A1B2C3D-0000-4000-8000-0123456789ab"));
        for name in ["IMG_0001", "", "0A1B2C3D-0000-4000-8000", "0A1B2C3D-0000-4000-8000-0123456789xy"] {
            assert!(!is_number(name), "{name}");
        }
        let number = "0A1B2C3D-0000-4000-8000-0123456789AB";
        assert_eq!(shared_stem("PhotoData/CPLAssets/group1", &format!("{number}_3.MOV")), number);
        assert_eq!(shared_stem("DCIM/100APPLE", "IMG_3.MOV"), "IMG_3");
        assert_eq!(shared_stem("PhotoData/CPLAssets/group1", "IMG_3.MOV"), "IMG_3");
    }

    #[test]
    fn names_split_at_the_last_dot() {
        assert_eq!(split("IMG_0001.HEIC"), ("IMG_0001", "HEIC"));
        assert_eq!(split("a.b.c"), ("a.b", "c"));
        assert_eq!(split(".hidden"), (".hidden", ""));
        assert_eq!(split("plain"), ("plain", ""));
    }
}

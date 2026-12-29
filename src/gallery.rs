//! The gallery: the files in the phone's camera folders, grouped into the
//! items a person sees in Photos. A Live Photo is one item with two files;
//! an edited photo is one item with the original and the edited version.

use crate::afc::{self, Afc};
use crate::library::Attrs;
use crate::Result;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

const CAMERA: &str = "/DCIM";
const EDITS: &str = "/PhotoData/Mutations/DCIM";
const THUMBNAILS: &str = "/PhotoData/Thumbnails/V2/DCIM";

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
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// The name of the main file.
    pub name: String,
    pub kind: Kind,
    /// When it was taken, in seconds since 1970.
    pub taken: f64,
    /// Length in seconds for a video the library knows; zero otherwise.
    pub duration: f64,
    /// The phone's own small picture of the item.
    pub thumbnail: String,
    /// Every file that belongs to the item, the main one first.
    pub files: Vec<File>,
}

impl Item {
    pub fn size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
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
}

impl Default for Arrangement {
    /// Everything, newest first.
    fn default() -> Arrangement {
        Arrangement { show: Show::All, sort: Sort::Date, ascending: false }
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
    let mut shown: Vec<usize> = (0..items.len()).filter(|&at| arrangement.show.takes(items[at].kind)).collect();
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

/// One file as the camera folders list it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The camera folder, such as `102APPLE`.
    pub folder: String,
    pub name: String,
    pub size: u64,
    /// Last change, in nanoseconds since 1970.
    pub modified: u64,
}

/// The edited version of one item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub path: String,
    pub size: u64,
}

/// Edited versions by camera folder and the item's name without its extension.
pub type Edits = HashMap<(String, String), Vec<Edit>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Class {
    Image,
    Raw,
    Video,
    Other,
}

fn split(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot + 1..]),
        _ => (name, ""),
    }
}

fn class(extension: &str) -> Class {
    match extension.to_ascii_lowercase().as_str() {
        "heic" | "heif" | "jpg" | "jpeg" | "png" | "gif" | "tif" | "tiff" | "webp" | "avif" | "bmp" => Class::Image,
        "dng" | "raw" => Class::Raw,
        "mov" | "mp4" | "m4v" => Class::Video,
        _ => Class::Other,
    }
}

/// A camera folder is three digits and five more characters, such as `100APPLE`.
fn is_camera_folder(name: &str) -> bool {
    name.len() == 8 && name.is_char_boundary(3) && name[..3].bytes().all(|b| b.is_ascii_digit())
}

/// The name the edited version of `name` gets: an `E` after the first four
/// characters, the way the phone itself names it for a camera import.
fn edited_name(stem: &str, extension: &str) -> String {
    let stem = if stem.len() > 4 && stem.is_char_boundary(4) {
        format!("{}E{}", &stem[..4], &stem[4..])
    } else {
        format!("{stem}E")
    };
    if extension.is_empty() {
        stem
    } else {
        format!("{stem}.{}", extension.to_ascii_uppercase())
    }
}

/// Lists every file in the camera folders.
pub fn scan(afc: &mut Afc) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let folders = match afc.read_dir(CAMERA) {
        Ok(folders) => folders,
        Err(e) if e.is_not_found() => return Ok(entries),
        Err(e) => return Err(e),
    };
    for folder in folders.into_iter().filter(|f| is_camera_folder(f)) {
        let path = afc::join(CAMERA, &folder);
        for name in afc.read_dir(&path)? {
            let info = match afc.info(&afc::join(&path, &name)) {
                Ok(info) => info,
                Err(e) if e.is_not_found() => continue,
                Err(e) => return Err(e),
            };
            if !info.is_dir {
                entries.push(Entry { folder: folder.clone(), name, size: info.size, modified: info.modified });
            }
        }
    }
    Ok(entries)
}

/// Finds the edited versions the library keeps beside the originals.
pub fn edits(afc: &mut Afc) -> Result<Edits> {
    let mut edits = Edits::new();
    let folders = match afc.read_dir(EDITS) {
        Ok(folders) => folders,
        Err(e) if e.is_not_found() => return Ok(edits),
        Err(e) => return Err(e),
    };
    for folder in folders.into_iter().filter(|f| is_camera_folder(f)) {
        let path = afc::join(EDITS, &folder);
        for stem in afc.read_dir(&path)? {
            let adjustments = format!("{path}/{stem}/Adjustments");
            let names = match afc.read_dir(&adjustments) {
                Ok(names) => names,
                Err(e) if e.is_not_found() => continue,
                Err(e) => return Err(e),
            };
            let mut found = Vec::new();
            for name in names.iter().filter(|n| split(n).0 == "FullSizeRender") {
                let render = afc::join(&adjustments, name);
                if let Ok(info) = afc.info(&render) {
                    found.push(Edit { path: render, size: info.size });
                }
            }
            if !found.is_empty() {
                edits.insert((folder.clone(), stem), found);
            }
        }
    }
    Ok(edits)
}

/// Of an item's edited renders, the one to copy for a file of class `wanted`.
/// The phone keeps a photo's render as JPEG, as HEIC, or as both.
fn render_for(renders: &[Edit], wanted: Class) -> Option<&Edit> {
    let rank = |edit: &&Edit| match split(&edit.path).1.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => 0,
        _ => 1,
    };
    renders.iter().filter(|e| class(split(&e.path).1) == wanted).min_by_key(rank)
}

/// Groups the listed files into gallery items, newest first.
///
/// With `attrs`, items in Recently Deleted and hidden items are left out, and
/// dates come from the library; without, every file shows and dates are the
/// files' own.
pub fn build(entries: &[Entry], edits: &Edits, attrs: Option<&Attrs>) -> Vec<Item> {
    let mut groups: BTreeMap<(&str, &str), Vec<&Entry>> = BTreeMap::new();
    for entry in entries {
        let (stem, extension) = split(&entry.name);
        if class(extension) != Class::Other {
            groups.entry((entry.folder.as_str(), stem)).or_default().push(entry);
        }
    }
    let mut items = Vec::with_capacity(groups.len());
    for ((folder, stem), mut members) in groups {
        members.sort_by(|a, b| class(split(&a.name).1).cmp(&class(split(&b.name).1)).then_with(|| a.name.cmp(&b.name)));
        let main = members[0];
        let main_class = class(split(&main.name).1);
        let has_video = members.iter().any(|m| class(split(&m.name).1) == Class::Video);
        let kind = match (main_class, has_video) {
            (Class::Video, _) => Kind::Video,
            (_, true) => Kind::Live,
            _ => Kind::Photo,
        };
        let attr = attrs.and_then(|a| a.get(&(folder.to_string(), main.name.clone())));
        if attr.is_some_and(|a| a.trashed || a.hidden) {
            continue;
        }
        let mut files: Vec<File> = members
            .iter()
            .map(|m| File { path: format!("{CAMERA}/{folder}/{}", m.name), name: m.name.clone(), size: m.size })
            .collect();
        if let Some(renders) = edits.get(&(folder.to_string(), stem.to_string())) {
            let mut classes: Vec<Class> = members.iter().map(|m| class(split(&m.name).1)).collect();
            classes.dedup();
            for wanted in classes {
                let wanted = if wanted == Class::Raw { Class::Image } else { wanted };
                if let Some(render) = render_for(renders, wanted) {
                    let name = edited_name(stem, split(&render.path).1);
                    if !files.iter().any(|f| f.name == name) {
                        files.push(File { path: render.path.clone(), name, size: render.size });
                    }
                }
            }
        }
        items.push(Item {
            name: main.name.clone(),
            kind,
            taken: attr.map(|a| a.taken).unwrap_or(main.modified as f64 / 1e9),
            duration: attr.map(|a| a.duration).unwrap_or(0.0),
            thumbnail: format!("{THUMBNAILS}/{folder}/{}", main.name),
            files,
        });
    }
    items.sort_by(|a, b| b.taken.total_cmp(&a.taken).then_with(|| b.name.cmp(&a.name)));
    items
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
    let mut data = vec![0u8; size as usize];
    let mut filled = 0;
    let result = loop {
        if filled == data.len() {
            break Ok(());
        }
        match afc.read(handle, &mut data[filled..]) {
            Ok(0) => break Ok(()),
            Ok(n) => filled += n,
            Err(e) => break Err(e),
        }
    };
    let closed = afc.close(handle);
    result.and(closed)?;
    data.truncate(filled);
    Ok(Some(data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Attr;

    fn entry(folder: &str, name: &str, size: u64, modified_s: u64) -> Entry {
        Entry { folder: folder.into(), name: name.into(), size, modified: modified_s * 1_000_000_000 }
    }

    fn names(items: &[Item]) -> Vec<&str> {
        items.iter().map(|i| i.name.as_str()).collect()
    }

    #[test]
    fn files_become_items_newest_first() {
        let entries = [
            entry("100APPLE", "IMG_0001.HEIC", 10, 100),
            entry("100APPLE", "IMG_0002.MOV", 20, 300),
            entry("101APPLE", "IMG_0003.JPG", 30, 200),
            entry("100APPLE", "IMG_0001.AAE", 1, 100),
            entry("100APPLE", ".DS_Store", 1, 999),
        ];
        let items = build(&entries, &Edits::new(), None);
        assert_eq!(names(&items), ["IMG_0002.MOV", "IMG_0003.JPG", "IMG_0001.HEIC"]);
        assert_eq!(items[0].kind, Kind::Video);
        assert_eq!(items[1].kind, Kind::Photo);
        assert_eq!(items[0].files, [File { path: "/DCIM/100APPLE/IMG_0002.MOV".into(), name: "IMG_0002.MOV".into(), size: 20 }]);
        assert_eq!(items[0].thumbnail, "/PhotoData/Thumbnails/V2/DCIM/100APPLE/IMG_0002.MOV");
        assert_eq!(items[2].taken, 100.0);
    }

    #[test]
    fn a_live_photo_is_one_item_with_two_files() {
        let entries = [entry("100APPLE", "IMG_0007.MOV", 500, 50), entry("100APPLE", "IMG_0007.HEIC", 100, 50)];
        let items = build(&entries, &Edits::new(), None);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, Kind::Live);
        assert_eq!(items[0].name, "IMG_0007.HEIC");
        assert_eq!(items[0].files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["IMG_0007.HEIC", "IMG_0007.MOV"]);
        assert_eq!(items[0].size(), 600);
    }

    #[test]
    fn the_same_number_in_two_folders_is_two_items() {
        let entries = [entry("100APPLE", "IMG_0001.JPG", 1, 1), entry("101APPLE", "IMG_0001.MOV", 1, 2)];
        let items = build(&entries, &Edits::new(), None);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, Kind::Video);
        assert_eq!(items[1].kind, Kind::Photo);
    }

    #[test]
    fn raw_with_its_jpeg_is_one_item_led_by_the_jpeg() {
        let entries = [entry("100APPLE", "IMG_0009.DNG", 900, 5), entry("100APPLE", "IMG_0009.JPG", 90, 5)];
        let items = build(&entries, &Edits::new(), None);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "IMG_0009.JPG");
        assert_eq!(items[0].kind, Kind::Photo);
        assert_eq!(items[0].files.len(), 2);
    }

    #[test]
    fn deleted_and_hidden_items_are_left_out_when_the_library_is_known() {
        let entries = [
            entry("100APPLE", "IMG_0001.HEIC", 1, 1),
            entry("100APPLE", "IMG_0002.HEIC", 1, 2),
            entry("100APPLE", "IMG_0003.HEIC", 1, 3),
            entry("100APPLE", "IMG_0004.HEIC", 1, 4),
        ];
        let mut attrs = Attrs::new();
        let key = |name: &str| ("100APPLE".to_string(), name.to_string());
        attrs.insert(key("IMG_0001.HEIC"), Attr { trashed: true, ..Attr::default() });
        attrs.insert(key("IMG_0002.HEIC"), Attr { hidden: true, ..Attr::default() });
        attrs.insert(key("IMG_0003.HEIC"), Attr { taken: 9000.0, duration: 0.0, ..Attr::default() });
        let items = build(&entries, &Edits::new(), Some(&attrs));
        assert_eq!(names(&items), ["IMG_0003.HEIC", "IMG_0004.HEIC"]);
        assert_eq!(items[0].taken, 9000.0);
        assert_eq!(build(&entries, &Edits::new(), None).len(), 4);
    }

    #[test]
    fn an_edited_item_carries_its_edited_version() {
        let entries = [entry("103APPLE", "IMG_3160.JPG", 100, 1), entry("103APPLE", "IMG_3280.MOV", 1000, 2)];
        let mut edits = Edits::new();
        let base = "/PhotoData/Mutations/DCIM/103APPLE";
        edits.insert(
            ("103APPLE".into(), "IMG_3160".into()),
            vec![
                Edit { path: format!("{base}/IMG_3160/Adjustments/FullSizeRender.heic"), size: 70 },
                Edit { path: format!("{base}/IMG_3160/Adjustments/FullSizeRender.jpg"), size: 80 },
            ],
        );
        edits.insert(
            ("103APPLE".into(), "IMG_3280".into()),
            vec![Edit { path: format!("{base}/IMG_3280/Adjustments/FullSizeRender.mov"), size: 900 }],
        );
        let items = build(&entries, &edits, None);
        let files = |i: usize| items[i].files.iter().map(|f| (f.name.as_str(), f.size)).collect::<Vec<_>>();
        assert_eq!(files(0), [("IMG_3280.MOV", 1000), ("IMG_E3280.MOV", 900)]);
        assert_eq!(files(1), [("IMG_3160.JPG", 100), ("IMG_E3160.JPG", 80)]);
        assert_eq!(items[1].files[1].path, format!("{base}/IMG_3160/Adjustments/FullSizeRender.jpg"));
    }

    fn item(name: &str, kind: Kind, taken: f64, size: u64) -> Item {
        let file = File { path: format!("/DCIM/100APPLE/{name}"), name: name.into(), size };
        Item { name: name.into(), kind, taken, duration: 0.0, thumbnail: name.into(), files: vec![file] }
    }

    fn arranged(items: &[Item], show: Show, sort: Sort, ascending: bool) -> Vec<&str> {
        arrange(items, Arrangement { show, sort, ascending }).into_iter().map(|at| items[at].name.as_str()).collect()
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
        let entries = [
            entry("100APPLE", "IMG_0001.HEIC", 10, 100),
            entry("100APPLE", "IMG_0002.MOV", 20, 300),
            entry("101APPLE", "IMG_0003.JPG", 30, 200),
            entry("101APPLE", "IMG_0004.JPG", 30, 200),
        ];
        let items = build(&entries, &Edits::new(), None);
        assert_eq!(arrange(&items, Arrangement::default()), [0, 1, 2, 3]);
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
        assert_eq!(edited_name("ABCD", "mov"), "ABCDE.MOV");
        assert_eq!(edited_name("X", ""), "XE");
    }

    #[test]
    fn camera_folders_are_recognised() {
        assert!(is_camera_folder("100APPLE"));
        assert!(is_camera_folder("123CLOUD"));
        assert!(!is_camera_folder(".MISC"));
        assert!(!is_camera_folder("APPLE100"));
        assert!(!is_camera_folder("100APPLEX"));
    }

    #[test]
    fn names_split_at_the_last_dot() {
        assert_eq!(split("IMG_0001.HEIC"), ("IMG_0001", "HEIC"));
        assert_eq!(split("a.b.c"), ("a.b", "c"));
        assert_eq!(split(".hidden"), (".hidden", ""));
        assert_eq!(split("plain"), ("plain", ""));
    }
}

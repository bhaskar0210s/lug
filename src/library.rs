//! What the photo library says about each of its files: which ones are in
//! Recently Deleted or hidden, when each was taken, and its fingerprint.
//!
//! The library keeps this in a database on the phone. Lug copies it to the
//! Mac, reads the few columns it needs with the system's SQLite, and deletes
//! the copy. When any of that fails the gallery still works from the file
//! listing alone; it just cannot tell deleted photos apart, and says so.

use crate::afc::{Afc, Mode, CHUNK};
use crate::block::Block;
use crate::digest::{self, Fingerprint};
use crate::{Error, Result};
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const DATABASE: &str = "/PhotoData/Photos.sqlite";
const JOURNAL: &str = "/PhotoData/Photos.sqlite-wal";
/// What the names of the folders for the copy start with.
const SCRATCH: &str = "lug-library-";
const STALE: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Attr {
    /// In Recently Deleted.
    pub trashed: bool,
    /// In the Hidden album.
    pub hidden: bool,
    pub video: bool,
    /// When it was taken, in seconds since 1970.
    pub taken: f64,
    /// Length of a video in seconds; zero for photos.
    pub duration: f64,
    /// The name it came with, when the phone keeps it under another one.
    pub given: Option<Box<str>>,
    /// The fingerprints of the file itself and of its edited version.
    pub original: Option<Fingerprint>,
    pub edited: Option<Fingerprint>,
    pub identity: Option<Identity>,
}

/// The number that a picture has in the photo library, and no other one
/// anywhere. The camera protocol tells it too.
pub type Identity = [u8; 16];

/// Reads an identity the way the phone writes it: 32 digits of base 16, in
/// groups of 8, 4, 4, 4 and 12. `None` for anything else, and for nothing but zeros.
pub fn identity(text: &str) -> Option<Identity> {
    if !text.split('-').map(str::len).eq([8, 4, 4, 4, 12]) {
        return None;
    }
    let mut digits = text.chars().filter(|letter| *letter != '-').map(|letter| letter.to_digit(16));
    let mut identity = Identity::default();
    for byte in &mut identity {
        *byte = (digits.next()?? << 4 | digits.next()??) as u8;
    }
    (identity != Identity::default()).then_some(identity)
}

/// Attributes by folder, such as `DCIM/102APPLE`, and by file name in it.
pub type Attrs = HashMap<String, HashMap<String, Attr>>;

#[link(name = "sqlite3")]
extern "C" {
    fn sqlite3_open_v2(filename: *const c_char, db: *mut *mut c_void, flags: c_int, vfs: *const c_char) -> c_int;
    fn sqlite3_close(db: *mut c_void) -> c_int;
    fn sqlite3_prepare_v2(db: *mut c_void, sql: *const c_char, bytes: c_int, statement: *mut *mut c_void, tail: *mut *const c_char) -> c_int;
    fn sqlite3_step(statement: *mut c_void) -> c_int;
    fn sqlite3_finalize(statement: *mut c_void) -> c_int;
    fn sqlite3_column_text(statement: *mut c_void, column: c_int) -> *const u8;
    fn sqlite3_column_int64(statement: *mut c_void, column: c_int) -> i64;
    fn sqlite3_column_double(statement: *mut c_void, column: c_int) -> f64;
    fn sqlite3_errmsg(db: *mut c_void) -> *const c_char;
}

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READONLY: c_int = 1;

/// Seconds between 1 January 1970 and 1 January 2001, the library's epoch.
const EPOCH_2001: f64 = 978_307_200.0;

/// What to ask the database, in the words of the phone's system version:
/// older ones have other names for the table and for the fingerprints.
/// The names files came with and the fingerprints are in a table of their
/// own, which can be done without.
fn queries() -> impl Iterator<Item = String> {
    const JOIN: &str = "LEFT JOIN ZADDITIONALASSETATTRIBUTES A ON A.ZASSET = S.Z_PK";
    ["ZASSET", "ZGENERICASSET"].into_iter().flat_map(|table| {
        [
            ("S.ZUUID, A.ZORIGINALFILENAME, A.ZORIGINALSTABLEHASH, A.ZADJUSTEDSTABLEHASH", JOIN),
            ("S.ZUUID, A.ZORIGINALFILENAME, A.ZMASTERFINGERPRINT, NULL", JOIN),
            ("S.ZUUID, A.ZORIGINALFILENAME, NULL, NULL", JOIN),
            ("NULL, NULL, NULL, NULL", ""),
        ]
        .map(|(more, join)| {
            format!(
                "SELECT S.ZDIRECTORY, S.ZFILENAME, S.ZTRASHEDSTATE, S.ZHIDDEN, S.ZKIND, S.ZDATECREATED, S.ZDURATION, {more} \
                 FROM {table} S {join} WHERE S.ZDIRECTORY IS NOT NULL AND S.ZFILENAME IS NOT NULL"
            )
        })
    })
}

struct Database(*mut c_void);

impl Drop for Database {
    fn drop(&mut self) {
        // SAFETY: the handle came from sqlite3_open_v2 and is closed once.
        unsafe { sqlite3_close(self.0) };
    }
}

struct Statement(*mut c_void);

impl Drop for Statement {
    fn drop(&mut self) {
        // SAFETY: the statement came from sqlite3_prepare_v2 and is finalized once.
        unsafe { sqlite3_finalize(self.0) };
    }
}

impl Database {
    fn error(&self) -> Error {
        // SAFETY: sqlite3_errmsg returns a NUL-terminated string owned by the handle.
        let message = unsafe { CStr::from_ptr(sqlite3_errmsg(self.0)) };
        Error::Library(message.to_string_lossy().into_owned())
    }
}

/// Reads the attributes out of a copy of the library's database.
pub fn read(database: &Path) -> Result<Attrs> {
    let path = CString::new(database.as_os_str().as_encoded_bytes()).map_err(|_| Error::Library("the path holds a NUL".into()))?;
    let mut handle = std::ptr::null_mut();
    // SAFETY: `path` is NUL-terminated and `handle` receives the connection,
    // which `Database` closes even when opening failed.
    let code = unsafe { sqlite3_open_v2(path.as_ptr(), &mut handle, SQLITE_OPEN_READONLY, std::ptr::null()) };
    let db = Database(handle);
    if code != SQLITE_OK {
        return Err(db.error());
    }
    let mut problem = None;
    for query in queries() {
        match rows(&db, &query) {
            Ok(attrs) => return Ok(attrs),
            // The first problem is the one that tells of a damaged database; the others only of a missing table.
            Err(error) => {
                problem.get_or_insert(error);
            }
        }
    }
    Err(problem.unwrap_or_else(|| db.error()))
}

fn rows(db: &Database, query: &str) -> Result<Attrs> {
    let query = CString::new(query).map_err(|_| Error::Library("the question holds a NUL".into()))?;
    let mut statement = std::ptr::null_mut();
    // SAFETY: the query is NUL-terminated; -1 tells SQLite to read up to the NUL.
    let code = unsafe { sqlite3_prepare_v2(db.0, query.as_ptr(), -1, &mut statement, std::ptr::null_mut()) };
    let statement = Statement(statement);
    if code != SQLITE_OK {
        return Err(db.error());
    }
    let mut attrs = Attrs::new();
    loop {
        // SAFETY: the statement is live until `statement` is dropped.
        match unsafe { sqlite3_step(statement.0) } {
            SQLITE_ROW => {}
            SQLITE_DONE => return Ok(attrs),
            _ => return Err(db.error()),
        }
        let text = |column: c_int| -> Option<String> {
            // SAFETY: a text column is NUL-terminated UTF-8 owned by the statement until the next step.
            let pointer = unsafe { sqlite3_column_text(statement.0, column) };
            if pointer.is_null() {
                return None;
            }
            // SAFETY: as above; the pointer is not null.
            Some(unsafe { CStr::from_ptr(pointer.cast()) }.to_string_lossy().into_owned())
        };
        // SAFETY: integer and real columns can be read from any live row.
        let int = |column: c_int| unsafe { sqlite3_column_int64(statement.0, column) };
        let real = |column: c_int| unsafe { sqlite3_column_double(statement.0, column) };
        let (Some(folder), Some(name)) = (text(0), text(1)) else { continue };
        let attr = Attr {
            trashed: int(2) != 0,
            hidden: int(3) != 0,
            video: int(4) == 1,
            taken: real(5) + EPOCH_2001,
            duration: real(6),
            identity: text(7).and_then(|text| identity(&text)),
            given: text(8).filter(|given| *given != name).map(String::into_boxed_str),
            original: text(9).and_then(|text| digest::fingerprint(&text)),
            edited: text(10).and_then(|text| digest::fingerprint(&text)),
        };
        match attrs.get_mut(&folder) {
            Some(files) => {
                files.insert(name, attr);
            }
            None => {
                attrs.insert(folder, HashMap::from([(name, attr)]));
            }
        }
    }
}

/// A private folder for the copy, removed with everything in it when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Scratch> {
        let temp = std::env::temp_dir();
        // A copy that a run left behind when it was killed half-way is
        // removed once it is an hour old: no read takes that long.
        for entry in fs::read_dir(&temp).into_iter().flatten().flatten() {
            let ours = entry.file_name().to_string_lossy().starts_with(SCRATCH);
            let age = entry.metadata().and_then(|data| data.modified()).ok().and_then(|time| time.elapsed().ok());
            if ours && age.is_some_and(|age| age > STALE) {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
        let path = temp.join(format!("{SCRATCH}{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::DirBuilder::new().mode(0o700).create(&path).map_err(Error::Mac)?;
        Ok(Scratch(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn copy(afc: &mut Afc, from: &str, to: &Path) -> Result<()> {
    let size = afc.info(from)?.size;
    let handle = afc.open(from, Mode::Read)?;
    let result = (|| {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(to).map_err(Error::Mac)?;
        let mut buffer = Block::new(CHUNK)?;
        match afc.read_through(handle, size, &mut buffer, |data| file.write_all(data).map_err(Error::Mac)) {
            // The journal is cut short when the library folds it in.
            Err(Error::Short) => Ok(()),
            result => result,
        }
    })();
    let closed = afc.close(handle);
    result.and(closed)
}

/// Copies the library's database off the phone and reads the attributes.
pub fn fetch(afc: &mut Afc) -> Result<Attrs> {
    match fetch_once(afc) {
        // The phone was writing to it: the copy is of two states at once. The next one won't be.
        Err(Error::Library(_)) => fetch_once(afc),
        result => result,
    }
}

fn fetch_once(afc: &mut Afc) -> Result<Attrs> {
    let scratch = Scratch::new()?;
    let database = scratch.0.join("Photos.sqlite");
    // The library writes changes to a journal beside the database before it
    // folds them in, so the newest state needs both files.
    match copy(afc, JOURNAL, &scratch.0.join("Photos.sqlite-wal")) {
        Ok(()) => {}
        Err(e) if e.is_not_found() => {}
        Err(e) => return Err(e),
    }
    copy(afc, DATABASE, &database)?;
    read(&database)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Builds a small database with the system's `sqlite3` tool.
    fn database(name: &str, sql: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("lug-test-{}-{name}.sqlite", std::process::id()));
        let _ = fs::remove_file(&path);
        let status = Command::new("/usr/bin/sqlite3").arg(&path).arg(sql).status().unwrap();
        assert!(status.success());
        path
    }

    const ASSETS: &str = "(Z_PK INTEGER PRIMARY KEY, ZDIRECTORY TEXT, ZFILENAME TEXT, ZTRASHEDSTATE INTEGER, \
                          ZHIDDEN INTEGER, ZKIND INTEGER, ZDATECREATED REAL, ZDURATION REAL)";

    #[test]
    fn attributes_are_read() {
        let path = database(
            "attrs",
            &format!(
                "CREATE TABLE ZASSET {ASSETS}; CREATE TABLE ZADDITIONALASSETATTRIBUTES (ZASSET INTEGER, ZORIGINALFILENAME TEXT); \
                 INSERT INTO ZASSET VALUES (1, 'DCIM/100APPLE', 'IMG_0001.HEIC', 0, 0, 0, 700000000.5, 0); \
                 INSERT INTO ZASSET VALUES (2, 'DCIM/100APPLE', 'IMG_0002.MOV', 1, 0, 1, 700000001, 12.5); \
                 INSERT INTO ZASSET VALUES (3, 'DCIM/101APPLE', 'IMG_0003.JPG', 0, 1, 0, 700000002, 0); \
                 INSERT INTO ZASSET VALUES (4, 'PhotoData/CPLAssets/group1', 'X.JPG', 0, 0, 0, 0, 0); \
                 INSERT INTO ZASSET VALUES (5, NULL, 'IMG_0005.JPG', 0, 0, 0, 0, 0); \
                 INSERT INTO ZADDITIONALASSETATTRIBUTES VALUES (1, 'IMG_0001.HEIC'); \
                 INSERT INTO ZADDITIONALASSETATTRIBUTES VALUES (4, 'Lake.JPG'); \
                 ALTER TABLE ZASSET ADD COLUMN ZUUID TEXT; UPDATE ZASSET SET ZUUID = '00000000-0000-0000-0000-00000000000A' WHERE Z_PK = 1;"
            ),
        );
        let attrs = read(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(attrs.values().map(HashMap::len).sum::<usize>(), 4);
        let at = |folder: &str, name: &str| attrs[folder][name].clone();
        assert_eq!(at("DCIM/100APPLE", "IMG_0001.HEIC"), Attr { taken: 1_678_307_200.5, identity: Some(10u128.to_be_bytes()), ..Attr::default() });
        assert_eq!(at("DCIM/100APPLE", "IMG_0002.MOV"), Attr { trashed: true, video: true, taken: 1_678_307_201.0, duration: 12.5, ..Attr::default() });
        assert!(at("DCIM/101APPLE", "IMG_0003.JPG").hidden);
        assert_eq!(at("PhotoData/CPLAssets/group1", "X.JPG").given.as_deref(), Some("Lake.JPG"));
    }

    #[test]
    fn fingerprints_are_read_under_either_name() {
        let print = "AYnnoj1r4lMYTs3JP/g7mjGaDCgO";
        for (name, columns, values) in [
            ("stable", "ZORIGINALSTABLEHASH TEXT, ZADJUSTEDSTABLEHASH TEXT", format!("'{print}', '{print}'")),
            ("master", "ZMASTERFINGERPRINT TEXT", format!("'{print}'")),
            ("odd", "ZORIGINALSTABLEHASH TEXT, ZADJUSTEDSTABLEHASH TEXT", "'something else', NULL".to_string()),
        ] {
            let sql = format!(
                "CREATE TABLE ZASSET {ASSETS}; INSERT INTO ZASSET VALUES (1, 'DCIM/100APPLE', 'IMG_0001.HEIC', 0, 0, 0, 0, 0); \
                 CREATE TABLE ZADDITIONALASSETATTRIBUTES (ZASSET INTEGER, ZORIGINALFILENAME TEXT, {columns}); \
                 INSERT INTO ZADDITIONALASSETATTRIBUTES VALUES (1, 'Lake.HEIC', {values}); ALTER TABLE ZASSET ADD COLUMN ZUUID TEXT;"
            );
            let path = database(name, &sql);
            let attrs = read(&path).unwrap();
            let _ = fs::remove_file(&path);
            let attr = &attrs["DCIM/100APPLE"]["IMG_0001.HEIC"];
            assert_eq!(attr.given.as_deref(), Some("Lake.HEIC"));
            let read = digest::fingerprint(print);
            assert!(read.is_some());
            assert_eq!((attr.original, attr.edited), (read.filter(|_| name != "odd"), read.filter(|_| name == "stable")), "{name}");
        }
    }

    #[test]
    fn an_identity_is_read_whole_or_not_at_all() {
        assert_eq!(identity("A1B2C3D4-0000-4000-8000-00000000000F").unwrap()[..5], [0xA1, 0xB2, 0xC3, 0xD4, 0]);
        assert_eq!(identity("a1b2c3d4-0000-4000-8000-00000000000f"), identity("A1B2C3D4-0000-4000-8000-00000000000F"));
        for text in ["", "(null)", "A1B2C3D4", "00000000-0000-0000-0000-000000000000", "A1B2C3D4-0000-4000-8000-00000000000", "G1B2C3D4-0000-4000-8000-00000000000F", "A1B2C3D4-0000-4000-800000000000000F", "é1B2C3D-0000-4000-8000-00000000000F"] {
            assert_eq!(identity(text), None, "{text}");
        }
    }

    #[test]
    fn the_library_of_an_older_phone_is_read_too() {
        let path = database(
            "older",
            &format!("CREATE TABLE ZGENERICASSET {ASSETS}; INSERT INTO ZGENERICASSET VALUES (1, 'DCIM/100APPLE', 'IMG_0001.JPG', 1, 0, 0, 0, 0);"),
        );
        let attrs = read(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert!(attrs["DCIM/100APPLE"]["IMG_0001.JPG"].trashed);
    }

    #[test]
    fn a_database_of_another_shape_is_an_error() {
        let path = database("shape", "CREATE TABLE OTHER (A INTEGER);");
        let result = read(&path);
        let _ = fs::remove_file(&path);
        assert!(matches!(result, Err(Error::Library(_))));
    }

    #[test]
    fn a_file_that_is_no_database_is_an_error() {
        let path = std::env::temp_dir().join(format!("lug-test-{}-junk.sqlite", std::process::id()));
        fs::write(&path, b"this is not a database, not even slightly").unwrap();
        let result = read(&path);
        let _ = fs::remove_file(&path);
        assert!(matches!(result, Err(Error::Library(_))));
        assert!(matches!(read(Path::new("/nonexistent/lug/Photos.sqlite")), Err(Error::Library(_))));
    }
}

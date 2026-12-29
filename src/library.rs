//! What the photo library says about each file in the camera folders: which
//! ones are in Recently Deleted or hidden, and when each was taken.
//!
//! The library keeps this in a database on the phone. Lug copies it to the
//! Mac, reads the few columns it needs with the system's SQLite, and deletes
//! the copy. When any of that fails the gallery still works from the file
//! listing alone; it just cannot tell deleted photos apart.

use crate::afc::{Afc, Mode, CHUNK};
use crate::block::Block;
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

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Attr {
    /// In Recently Deleted.
    pub trashed: bool,
    /// Hidden by the user, or a frame of a burst that the library does not show.
    pub hidden: bool,
    /// When it was taken, in seconds since 1970.
    pub taken: f64,
    /// Length of a video in seconds; zero for photos.
    pub duration: f64,
}

/// Attributes by camera folder and file name, such as `("102APPLE", "IMG_0001.HEIC")`.
pub type Attrs = HashMap<(String, String), Attr>;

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

const QUERY: &CStr = c"SELECT ZDIRECTORY, ZFILENAME, ZTRASHEDSTATE, ZHIDDEN, ZVISIBILITYSTATE, ZDATECREATED, ZDURATION \
                       FROM ZASSET WHERE ZDIRECTORY IS NOT NULL AND ZFILENAME IS NOT NULL";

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
    let mut statement = std::ptr::null_mut();
    // SAFETY: the query is NUL-terminated; -1 tells SQLite to read up to the NUL.
    let code = unsafe { sqlite3_prepare_v2(db.0, QUERY.as_ptr(), -1, &mut statement, std::ptr::null_mut()) };
    let statement = Statement(statement);
    if code != SQLITE_OK {
        return Err(db.error());
    }
    let mut attrs = Attrs::new();
    loop {
        // SAFETY: the statement is live until `statement` is dropped.
        match unsafe { sqlite3_step(statement.0) } {
            SQLITE_ROW => {}
            SQLITE_DONE => break,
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
        let (Some(directory), Some(name)) = (text(0), text(1)) else { continue };
        let Some(folder) = directory.strip_prefix("DCIM/") else { continue };
        // SAFETY: as for `int`.
        let (taken, duration) = unsafe { (sqlite3_column_double(statement.0, 5), sqlite3_column_double(statement.0, 6)) };
        attrs.insert(
            (folder.to_string(), name),
            Attr { trashed: int(2) != 0, hidden: int(3) != 0 || int(4) != 0, taken: taken + EPOCH_2001, duration },
        );
    }
    Ok(attrs)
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
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Scratch(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn copy(afc: &mut Afc, from: &str, to: &Path) -> Result<()> {
    let handle = afc.open(from, Mode::Read)?;
    let result = (|| {
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(to)?;
        let mut buffer = Block::new(CHUNK)?;
        loop {
            let n = afc.read(handle, &mut buffer)?;
            if n == 0 {
                return Ok(());
            }
            file.write_all(&buffer[..n])?;
        }
    })();
    let closed = afc.close(handle);
    result.and(closed)
}

/// Copies the library's database off the phone and reads the attributes.
pub fn fetch(afc: &mut Afc) -> Result<Attrs> {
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

    #[test]
    fn attributes_are_read() {
        let path = database(
            "attrs",
            "CREATE TABLE ZASSET (Z_PK INTEGER PRIMARY KEY, ZDIRECTORY TEXT, ZFILENAME TEXT, ZTRASHEDSTATE INTEGER, \
             ZHIDDEN INTEGER, ZVISIBILITYSTATE INTEGER, ZDATECREATED REAL, ZDURATION REAL); \
             INSERT INTO ZASSET VALUES (1, 'DCIM/100APPLE', 'IMG_0001.HEIC', 0, 0, 0, 700000000.5, 0); \
             INSERT INTO ZASSET VALUES (2, 'DCIM/100APPLE', 'IMG_0002.MOV', 1, 0, 0, 700000001, 12.5); \
             INSERT INTO ZASSET VALUES (3, 'DCIM/101APPLE', 'IMG_0003.JPG', 0, 1, 0, 700000002, 0); \
             INSERT INTO ZASSET VALUES (4, 'DCIM/101APPLE', 'IMG_0004.JPG', 0, 0, 2, 700000003, 0); \
             INSERT INTO ZASSET VALUES (5, NULL, 'IMG_0005.JPG', 0, 0, 0, 0, 0); \
             INSERT INTO ZASSET VALUES (6, 'PhotoData/CPLAssets/group1', 'X.JPG', 0, 0, 0, 0, 0);",
        );
        let attrs = read(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(attrs.len(), 4);
        let at = |folder: &str, name: &str| attrs[&(folder.to_string(), name.to_string())];
        assert_eq!(at("100APPLE", "IMG_0001.HEIC"), Attr { trashed: false, hidden: false, taken: 1_678_307_200.5, duration: 0.0 });
        assert_eq!(at("100APPLE", "IMG_0002.MOV"), Attr { trashed: true, hidden: false, taken: 1_678_307_201.0, duration: 12.5 });
        assert!(at("101APPLE", "IMG_0003.JPG").hidden);
        assert!(at("101APPLE", "IMG_0004.JPG").hidden);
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

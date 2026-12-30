//! What there is to know about the disk a file is on, as far as it matters
//! for how files are copied to it or from it.

use objc2::rc::Retained;
use objc2_foundation::{NSDictionary, NSObject, NSString};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::fs;
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;

/// The system's `struct statfs`.
#[repr(C)]
struct StatFs {
    _sizes: [u32; 2],
    _counts: [u64; 5],
    _identity: [u32; 4],
    flags: u32,
    _subtype: u32,
    kind: [u8; 16],
    _mounted_on: [u8; 1024],
    mounted_from: [u8; 1024],
    _rest: [u32; 8],
}

/// `MNT_LOCAL`: the disk is at this Mac, not across a network.
const LOCAL: u32 = 0x1000;

extern "C" {
    fn fstatfs(fd: c_int, about: *mut StatFs) -> c_int;
    fn fcntl(fd: c_int, command: c_int, ...) -> c_int;
}

/// Has a file read and written without what passes through staying in the
/// Mac's memory. A large file would push out all that other apps have there,
/// and would still have to be written to the disk once it seems complete.
/// Measured with 2 GB from an iPad: 630 MB/s this way, 540 without.
pub fn pass_by_cache(file: &fs::File) {
    const F_NOCACHE: c_int = 48;
    // SAFETY: the descriptor is open for the call, and this command takes one integer.
    // When a disk can't do it, the file is read and written the usual way.
    unsafe { fcntl(file.as_raw_fd(), F_NOCACHE, 1 as c_int) };
}

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOBSDNameMatching(main_port: u32, options: u32, name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingService(main_port: u32, matching: *mut c_void) -> u32;
    fn IORegistryEntrySearchCFProperty(entry: u32, plane: *const c_char, key: &NSString, allocator: *const c_void, options: u32) -> *mut NSObject;
    fn IOObjectRelease(object: u32) -> c_int;
}

/// The disk a file or folder is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disk {
    /// What the system calls the way it is formatted: `apfs`, `msdos`, ….
    kind: String,
    is_local: bool,
    /// It has a head that has to travel between two places.
    is_spinning: bool,
}

impl Disk {
    /// `None` when the system does not say.
    pub fn of(file: &fs::File) -> Option<Disk> {
        let mut about = MaybeUninit::<StatFs>::zeroed();
        // SAFETY: the buffer has the size and layout of the system's structure, for
        // which all zeros is a value, and the descriptor is open for the call.
        let about = unsafe {
            if fstatfs(file.as_raw_fd(), about.as_mut_ptr()) != 0 {
                return None;
            }
            about.assume_init()
        };
        let from = CStr::from_bytes_until_nul(&about.mounted_from).ok()?;
        let name = from.to_bytes_with_nul().strip_prefix(b"/dev/").and_then(|name| CStr::from_bytes_with_nul(name).ok());
        Some(Disk {
            kind: CStr::from_bytes_until_nul(&about.kind).ok()?.to_str().ok()?.to_string(),
            is_local: about.flags & LOCAL != 0,
            is_spinning: name.is_some_and(|name| medium(name).as_deref() == Some("Rotational")),
        })
    }

    /// Whether it gains when several things are done at once. A spinning disk
    /// and one across a network do not, nor do the sticks and cards that come
    /// formatted for every kind of computer.
    pub fn is_nimble(&self) -> bool {
        self.is_local && !self.is_spinning && (self.kind == "apfs" || self.kind == "hfs")
    }

    /// Whether the end of a file can be written before its middle. Where
    /// files have no gaps, such as on a USB stick, all that lies before
    /// would first be filled up.
    pub fn keeps_gaps(&self) -> bool {
        self.kind == "apfs"
    }

    /// Whether a file of `size` bytes can be on it.
    pub fn can_hold(&self, size: u64) -> bool {
        self.kind != "msdos" || size <= u32::MAX.into()
    }
}

/// What the disk with a name such as `disk3s1` is made of, in the system's
/// words: `Solid State` or `Rotational`. Many USB sticks do not say.
fn medium(name: &CStr) -> Option<String> {
    /// `kIORegistryIterateRecursively | kIORegistryIterateParents`: the disk itself, then what it is a part of.
    const UPWARDS: u32 = 1 | 2;
    // SAFETY: the name is a C string. The matching dictionary is handed on to the search, which
    // releases it; what is found is an object of this program until it is released.
    let entry = unsafe {
        let matching = IOBSDNameMatching(0, 0, name.as_ptr());
        if matching.is_null() {
            return None;
        }
        IOServiceGetMatchingService(0, matching)
    };
    if entry == 0 {
        return None;
    }
    // SAFETY: the entry is live until it is released here, the plane is one of the registry's, and
    // the property comes back as an object that belongs to this program, or as null.
    let about = unsafe {
        let about = IORegistryEntrySearchCFProperty(entry, c"IOService".as_ptr(), &NSString::from_str("Device Characteristics"), std::ptr::null(), UPWARDS);
        IOObjectRelease(entry);
        Retained::from_raw(about)?
    };
    let about = about.downcast::<NSDictionary>().ok()?;
    let medium = about.objectForKey(&NSString::from_str("Medium Type"))?;
    medium.downcast::<NSString>().ok().map(|medium| medium.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(kind: &str, is_local: bool, is_spinning: bool) -> Disk {
        Disk { kind: kind.to_string(), is_local, is_spinning }
    }

    #[test]
    fn the_disk_of_a_file_is_known() {
        let folder = fs::File::open(std::env::temp_dir()).unwrap();
        let here = Disk::of(&folder).unwrap();
        assert!(["apfs", "hfs"].contains(&here.kind.as_str()), "{here:?}");
        assert!(here.is_local);
        // Something the system makes up, not a disk at all.
        let devices = Disk::of(&fs::File::open("/dev/null").unwrap()).unwrap();
        assert_eq!((devices.kind.as_str(), devices.is_spinning), ("devfs", false));
        assert_eq!(medium(c"disk999s9"), None);
    }

    #[test]
    fn only_a_disk_that_gains_by_it_does_several_things_at_once() {
        assert!(disk("apfs", true, false).is_nimble());
        assert!(!disk("apfs", true, true).is_nimble());
        assert!(!disk("smbfs", false, false).is_nimble());
        assert!(!disk("exfat", true, false).is_nimble());
        assert!(disk("apfs", true, true).keeps_gaps());
        assert!(!disk("exfat", true, false).keeps_gaps());
    }

    #[test]
    fn a_fat_disk_ends_at_four_gigabytes() {
        assert!(disk("msdos", true, false).can_hold(u32::MAX.into()));
        assert!(!disk("msdos", true, false).can_hold(1 << 32));
        assert!(disk("exfat", true, false).can_hold(1 << 40));
    }
}

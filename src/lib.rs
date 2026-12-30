//! The part of Lug that talks to an iPhone: the multiplexer, the lockdown
//! service, file access over AFC, and the photo and file listings built on
//! top of them. Nothing in here knows about windows.

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
compile_error!("Lug is built for Macs with Apple silicon only.");

pub mod afc;
pub mod apps;
pub mod block;
pub mod deletion;
pub mod device;
pub mod digest;
pub mod disk;
pub mod gallery;
pub mod library;
pub mod lockdown;
pub mod plist;
pub mod ptp;
pub mod tls;
pub mod transfer;
pub mod usbmux;

use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// The connection itself failed: the cable was pulled, or the phone went quiet.
    Io(std::io::Error),
    /// A file or folder on the Mac could not be read or written.
    Mac(std::io::Error),
    /// A property list could not be read.
    Plist(&'static str),
    /// The multiplexer refused a request, with its result number.
    Mux(i64),
    /// The phone's lockdown service answered with this error name.
    Lockdown(String),
    /// The secure session could not be set up.
    Tls(String),
    /// A file operation failed on the phone, with the AFC status number.
    Afc(u64),
    /// A service answered with this error name.
    Service(String),
    /// A reply did not have the expected shape.
    Protocol(&'static str),
    /// This Mac has no pairing with the phone yet.
    NotPaired,
    /// No phone is attached, or not the one the work was for.
    Gone,
    /// What was to be copied is a link to something else.
    Link,
    /// A name that can't be written as text.
    Name,
    /// The copy of the photo library's database could not be read.
    Library(String),
    /// The file was written to while it was being copied.
    Changed,
    /// The phone handed over fewer bytes than it says the file has.
    Short,
    /// What arrived is not what was sent, also after sending it again.
    Differs,
    /// The connection broke every time this one file was copied over it.
    Breaks,
    /// The person stopped the copy.
    Cancelled,
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{}", connection_problem(e)),
            Error::Plist(what) => write!(f, "property list: {what}"),
            Error::Mux(2) => write!(f, "the iPhone is not connected"),
            Error::Mux(3) => write!(f, "the iPhone turned the connection down"),
            Error::Mux(n) => write!(f, "the connection to the iPhone was refused (result {n})"),
            Error::Lockdown(name) => write!(f, "the iPhone answered {name}"),
            Error::Tls(what) => write!(f, "secure session: {what}"),
            Error::Afc(afc::NO_SPACE) => write!(f, "there is no space left on the iPhone"),
            Error::Afc(afc::NO_RESOURCES) => write!(f, "the iPhone can't open any more files until it is restarted"),
            Error::Afc(8) => write!(f, "it is no longer on the iPhone"),
            Error::Afc(10) => write!(f, "the iPhone doesn't allow it"),
            Error::Afc(n) => write!(f, "the iPhone says: {}", afc::status_name(*n)),
            Error::Service(name) => write!(f, "the iPhone's service answered {name}"),
            Error::Protocol(what) => write!(f, "unexpected reply: {what}"),
            Error::NotPaired => write!(f, "this Mac is not paired with the iPhone"),
            Error::Gone => write!(f, "the iPhone is not connected"),
            Error::Link => write!(f, "it is a link to something else"),
            Error::Name => write!(f, "its name can't be read"),
            Error::Library(what) => write!(f, "photo library: {what}"),
            Error::Mac(e) => write!(f, "{}", mac_problem(e)),
            Error::Changed => write!(f, "it changed while it was being copied"),
            Error::Short => write!(f, "the iPhone handed over only a part of it"),
            Error::Differs => write!(f, "the copy did not match the original, so it was not kept"),
            Error::Breaks => write!(f, "the connection to the iPhone broke every time it was copied"),
            Error::Cancelled => write!(f, "stopped"),
        }
    }
}

/// What went wrong with the connection to the phone, in words.
fn connection_problem(error: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => "the iPhone stopped answering".to_string(),
        ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::UnexpectedEof | ErrorKind::NotConnected => {
            "the connection to the iPhone broke".to_string()
        }
        _ => format!("connection: {error}"),
    }
}

/// What went wrong with a file on the Mac, in words.
fn mac_problem(error: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => "the disk on this Mac is full".to_string(),
        ErrorKind::PermissionDenied => "this Mac doesn't allow it".to_string(),
        ErrorKind::ReadOnlyFilesystem => "the disk can only be read".to_string(),
        ErrorKind::FileTooLarge => "the disk can't hold a file this large (a FAT disk ends at 4 GB)".to_string(),
        ErrorKind::NotFound => "it is no longer there".to_string(),
        _ => format!("a problem on this Mac: {error}"),
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::Io(e)
    }
}

impl Error {
    /// True when the phone is reachable but will not talk until it is unlocked.
    pub fn needs_unlock(&self) -> bool {
        matches!(self, Error::Lockdown(name) if name == "PasswordProtected" || name == "DeviceLocked")
    }

    /// True when the phone is waiting for "Trust This Computer", or was never asked.
    pub fn needs_trust(&self) -> bool {
        match self {
            Error::NotPaired => true,
            Error::Lockdown(name) => {
                matches!(name.as_str(), "PairingDialogResponsePending" | "UserDeniedPairing" | "InvalidHostID" | "InvalidPairRecord")
            }
            _ => false,
        }
    }

    /// True when what comes after would fail in the same way: the phone is
    /// gone, or there is no room left on the side that is written to.
    pub fn ends_everything(&self) -> bool {
        use std::io::ErrorKind;
        match self {
            Error::Io(_) | Error::Mux(_) | Error::Lockdown(_) | Error::Tls(_) | Error::NotPaired | Error::Gone | Error::Cancelled => true,
            Error::Afc(code) => matches!(*code, afc::NO_SPACE | afc::NO_RESOURCES),
            Error::Mac(error) => matches!(error.kind(), ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::ReadOnlyFilesystem),
            _ => false,
        }
    }

    /// True for an error that a fresh connection may not repeat.
    pub fn is_broken_connection(&self) -> bool {
        matches!(self, Error::Io(_) | Error::Tls(_) | Error::Mux(_) | Error::Afc(afc::NO_RESOURCES))
    }

    /// True when the phone is there and ready, but turned a connection down.
    pub fn is_refusal(&self) -> bool {
        matches!(self, Error::Lockdown(_) | Error::Service(_)) && !self.needs_unlock() && !self.needs_trust()
    }

    /// True when a connection can serve further requests after this error:
    /// the phone answered, or the work stopped between two requests.
    pub fn is_in_step(&self) -> bool {
        match self {
            Error::Afc(code) => *code != afc::NO_RESOURCES,
            Error::Mac(_) | Error::Changed | Error::Short | Error::Differs | Error::Link | Error::Name | Error::Cancelled => true,
            _ => false,
        }
    }

    /// True when the file or folder named is not on the phone.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Error::Afc(8))
    }

    /// True when the phone keeps it to itself.
    pub fn is_denied(&self) -> bool {
        matches!(self, Error::Afc(10))
    }

    /// True when the phone's file service can open nothing any more.
    pub fn needs_restart(&self) -> bool {
        matches!(self, Error::Afc(afc::NO_RESOURCES))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error as Trouble, ErrorKind};

    #[test]
    fn a_problem_of_one_file_does_not_end_the_rest() {
        assert!(Error::Io(ErrorKind::BrokenPipe.into()).ends_everything());
        assert!(Error::Afc(afc::NO_SPACE).ends_everything());
        assert!(Error::Mac(ErrorKind::StorageFull.into()).ends_everything());
        for one in [Error::Afc(8), Error::Afc(10), Error::Changed, Error::Differs, Error::Mac(ErrorKind::PermissionDenied.into())] {
            assert!(!one.ends_everything(), "{one}");
        }
    }

    #[test]
    fn problems_on_the_mac_are_told_in_words() {
        assert_eq!(Error::Mac(Trouble::from_raw_os_error(28)).to_string(), "the disk on this Mac is full");
        assert_eq!(Error::Mac(Trouble::from_raw_os_error(27)).to_string(), "the disk can't hold a file this large (a FAT disk ends at 4 GB)");
        assert_eq!(Error::Mac(Trouble::from_raw_os_error(13)).to_string(), "this Mac doesn't allow it");
        assert_eq!(Error::Io(ErrorKind::WouldBlock.into()).to_string(), "the iPhone stopped answering");
        assert_eq!(Error::Io(ErrorKind::UnexpectedEof.into()).to_string(), "the connection to the iPhone broke");
        assert!(Error::Io(ErrorKind::BrokenPipe.into()).is_broken_connection());
        assert!(!Error::Mac(ErrorKind::BrokenPipe.into()).is_broken_connection());
        assert!(Error::Mac(ErrorKind::StorageFull.into()).is_in_step());
        assert!(!Error::Protocol("a reply out of place").is_in_step());
        // A connection whose service has too many files open is of no more use; a new one may be.
        let worn = Error::Afc(afc::NO_RESOURCES);
        assert!(worn.is_broken_connection() && !worn.is_in_step() && worn.ends_everything());
        assert_eq!(worn.to_string(), "the iPhone can't open any more files until it is restarted");
    }
}

/// The name this program gives when a service asks who is calling.
pub(crate) const LABEL: &str = env!("CARGO_PKG_NAME");

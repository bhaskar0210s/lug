//! The part of Lug that talks to an iPhone: the multiplexer, the lockdown
//! service, file access over AFC, and the photo and file listings built on
//! top of them. Nothing in here knows about windows.

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
compile_error!("Lug is built for Macs with Apple silicon only.");

pub mod afc;
pub mod apps;
pub mod block;
pub mod device;
pub mod gallery;
pub mod library;
pub mod lockdown;
pub mod plist;
pub mod tls;
pub mod transfer;
pub mod usbmux;

use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// The connection itself failed: the cable was pulled, or the phone went quiet.
    Io(std::io::Error),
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
    /// The copy of the photo library's database could not be read.
    Library(String),
    /// The person stopped the copy.
    Cancelled,
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "connection: {e}"),
            Error::Plist(what) => write!(f, "property list: {what}"),
            Error::Mux(n) => write!(f, "the multiplexer refused the request (result {n})"),
            Error::Lockdown(name) => write!(f, "the iPhone answered {name}"),
            Error::Tls(what) => write!(f, "secure session: {what}"),
            Error::Afc(n) => write!(f, "file access failed on the iPhone: {}", afc::status_name(*n)),
            Error::Service(name) => write!(f, "the iPhone's service answered {name}"),
            Error::Protocol(what) => write!(f, "unexpected reply: {what}"),
            Error::NotPaired => write!(f, "this Mac is not paired with the iPhone"),
            Error::Library(what) => write!(f, "photo library: {what}"),
            Error::Cancelled => write!(f, "stopped"),
        }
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

    /// True when the file or folder named is not on the phone.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Error::Afc(8))
    }
}

/// The name this program gives when a service asks who is calling.
pub(crate) const LABEL: &str = env!("CARGO_PKG_NAME");

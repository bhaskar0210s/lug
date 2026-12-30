//! The checksum the phone's file service can make of a part of a file:
//! SHA-1. The photo library keeps one of every original too, its
//! fingerprint. They serve to find a copy that went wrong; nothing secret
//! depends on them. The Mac's side is computed by the system's own library,
//! which uses the processor's instructions for it.

use std::ffi::{c_int, c_void};

/// How long a checksum is, in bytes.
pub const LENGTH: usize = 20;

/// What the photo library puts before the bytes of a file for its fingerprint.
const SALT: &[u8] = b"com.apple.XattrObjectSalt\0com.apple.DataObjectSalt\0";

/// What a fingerprint of this kind begins with.
const KIND: u8 = 1;

/// The photo library's checksum of a whole file.
pub type Fingerprint = [u8; LENGTH];

/// Reads a fingerprint the way the library writes it: 28 letters of base64,
/// for the kind and the checksum. `None` for any other kind.
pub fn fingerprint(text: &str) -> Option<Fingerprint> {
    let mut bytes = [0u8; LENGTH + 1];
    if text.len() != bytes.len() / 3 * 4 {
        return None;
    }
    for (four, three) in text.as_bytes().chunks(4).zip(bytes.chunks_mut(3)) {
        let mut bits = 0u32;
        for letter in four {
            let value = match letter {
                b'A'..=b'Z' => letter - b'A',
                b'a'..=b'z' => letter - b'a' + 26,
                b'0'..=b'9' => letter - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return None,
            };
            bits = bits << 6 | u32::from(value);
        }
        three.copy_from_slice(&bits.to_be_bytes()[1..]);
    }
    let (kind, digest) = bytes.split_first()?;
    (*kind == KIND).then(|| digest.try_into().ok()).flatten()
}

/// The system's `CC_SHA1_CTX`.
#[repr(C)]
struct State {
    hash: [u32; 5],
    bits: [u32; 2],
    block: [u32; 16],
    used: c_int,
}

extern "C" {
    fn CC_SHA1_Init(state: *mut State) -> c_int;
    fn CC_SHA1_Update(state: *mut State, data: *const c_void, length: u32) -> c_int;
    fn CC_SHA1_Final(digest: *mut u8, state: *mut State) -> c_int;
}

/// A checksum in the making.
pub struct Digest(State);

impl Default for Digest {
    fn default() -> Digest {
        let mut state = State { hash: [0; 5], bits: [0; 2], block: [0; 16], used: 0 };
        // SAFETY: the state is this function's own and has the layout the system declares.
        unsafe { CC_SHA1_Init(&mut state) };
        Digest(state)
    }
}

impl Digest {
    /// One that comes to the photo library's fingerprint of the bytes that are added.
    pub fn for_library() -> Digest {
        let mut digest = Digest::default();
        digest.add(SALT);
        digest
    }

    /// Adds the next bytes.
    pub fn add(&mut self, data: &[u8]) {
        // The length is a 32-bit number there.
        for piece in data.chunks(1 << 30) {
            // SAFETY: the pointer and the length describe `piece`, which is readable for the call.
            unsafe { CC_SHA1_Update(&mut self.0, piece.as_ptr().cast(), piece.len() as u32) };
        }
    }

    /// The checksum of everything that was added.
    pub fn finish(mut self) -> [u8; LENGTH] {
        let mut digest = [0u8; LENGTH];
        // SAFETY: the digest has room for the 20 bytes that are written.
        unsafe { CC_SHA1_Final(digest.as_mut_ptr(), &mut self.0) };
        digest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(digest: [u8; LENGTH]) -> String {
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn checksums_are_the_published_ones() {
        assert_eq!(hex(Digest::default().finish()), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        let mut digest = Digest::default();
        digest.add(b"abc");
        assert_eq!(hex(digest.finish()), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn a_fingerprint_is_read_as_the_library_writes_it() {
        let mut digest = Digest::for_library();
        digest.add(b"abc");
        let ours = digest.finish();
        assert_eq!(hex(ours), "89e7a23d6be253184ecdc93ff83b9a319a0c280e");
        assert_eq!(fingerprint("AYnnoj1r4lMYTs3JP/g7mjGaDCgO"), Some(ours));
        // Another kind, one letter short, and one that is no letter of base64.
        assert_eq!(fingerprint("BYnnoj1r4lMYTs3JP/g7mjGaDCgO"), None);
        assert_eq!(fingerprint("AYnnoj1r4lMYTs3JP/g7mjGaDCg"), None);
        assert_eq!(fingerprint("AYnnoj1r4lMYTs3JP/g7mjGaDCg="), None);
        assert_eq!(fingerprint(""), None);
    }

    #[test]
    fn it_does_not_matter_how_the_bytes_are_cut() {
        let data: Vec<u8> = (0..100_000u32).map(|n| (n * 7 + n / 251) as u8).collect();
        let mut whole = Digest::default();
        whole.add(&data);
        let mut pieces = Digest::default();
        for piece in data.chunks(977) {
            pieces.add(piece);
        }
        assert_eq!(whole.finish(), pieces.finish());
    }
}

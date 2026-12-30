//! The buffer a copy passes file data through.

use crate::{Error, Result};
use std::ffi::{c_int, c_void};
use std::ops::{Deref, DerefMut};
use std::ptr::{null_mut, NonNull};

extern "C" {
    fn mmap(address: *mut c_void, length: usize, protection: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void;
    fn munmap(address: *mut c_void, length: usize) -> c_int;
}

const PROT_READ: c_int = 1;
const PROT_WRITE: c_int = 2;
const MAP_PRIVATE: c_int = 0x0002;
const MAP_ANON: c_int = 0x1000;

/// Memory taken from the system for one copy and given back when the copy
/// ends. A buffer of this size from the heap would stay with the allocator
/// after the copy, counted against the app for as long as it runs.
pub struct Block {
    start: NonNull<u8>,
    length: usize,
}

// SAFETY: the block owns its memory, like a `Vec` does.
unsafe impl Send for Block {}

impl Block {
    /// `length` bytes, all zero.
    pub fn new(length: usize) -> Result<Block> {
        // SAFETY: an anonymous private mapping, placed by the system, backed by no file.
        let address = unsafe { mmap(null_mut(), length, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0) };
        // A failed mapping is reported as the address -1.
        match NonNull::new(address.cast::<u8>()) {
            Some(start) if address as isize != -1 => Ok(Block { start, length }),
            _ => Err(Error::Mac(std::io::Error::last_os_error())),
        }
    }
}

impl Deref for Block {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the mapping is `length` bytes long, readable, and lives as long as `self`.
        unsafe { std::slice::from_raw_parts(self.start.as_ptr(), self.length) }
    }
}

impl DerefMut for Block {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, writable, and borrowed exclusively through `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.start.as_ptr(), self.length) }
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        // SAFETY: the mapping was made by `new` with this address and length and is not used again.
        unsafe { munmap(self.start.as_ptr().cast(), self.length) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_is_zeroed_and_can_be_written() {
        let mut block = Block::new(3 << 20).unwrap();
        assert_eq!(block.len(), 3 << 20);
        assert!(block.iter().all(|&byte| byte == 0));
        block[0] = 7;
        let last = block.len() - 1;
        block[last] = 9;
        assert_eq!((block[0], block[last]), (7, 9));
    }

    #[test]
    fn a_block_of_no_length_is_refused_not_a_crash() {
        assert!(Block::new(0).is_err());
    }
}

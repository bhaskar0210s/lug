//! The camera protocol (PTP), as far as Lug speaks it. It is the only way in
//! which a phone lets go of a photo for good. macOS carries the messages back
//! and forth; here they are put together and read.
//!
//! A phone numbers its files anew whenever something about a picture changes,
//! be it that its own search for faces is through with it. So a number is
//! only good right after it was asked for, and what is behind it is known by
//! the file's name on the phone, its size, and its fingerprint.

use crate::digest::{self, Fingerprint};
use crate::library::{self, Identity};

/// Which storages there are.
pub const STORAGES: u16 = 0x1004;
/// The numbers of all files and folders.
pub const HANDLES: u16 = 0x1007;
/// What one of them is.
pub const INFO: u16 = 0x1008;
const DELETE: u16 = 0x100B;
/// Apple's own: what the files are that were not told of yet, many at a time,
pub const NEXT_INFOS: u16 = 0x900F;
/// and that all of them are to be told of again.
pub const FROM_THE_FIRST: u16 = 0x9010;

/// The phone did what it was asked.
pub const OK: u16 = 0x2001;
/// There is no file of that number, or not any more.
pub const NO_SUCH_FILE: u16 = 0x2009;

const COMMAND: u16 = 1;
const ANSWER: u16 = 3;
const FOLDER: u16 = 0x3001;
/// Stands for everything on the phone.
pub const ALL: u32 = u32::MAX;
/// The most letters a text can have. A longer one is cut.
const LONGEST: usize = 254;

/// What came back for a request.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Answer {
    /// How the phone answered, or `None` when it did not.
    pub code: Option<u16>,
    pub data: Vec<u8>,
}

impl Answer {
    /// Reads what the phone sent along, if it did what it was asked.
    pub fn read<T>(&self, how: impl FnOnce(&[u8]) -> Option<T>) -> Option<T> {
        (self.code == Some(OK)).then(|| how(&self.data)).flatten()
    }
}

/// A file or a folder, as the phone tells of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub handle: u32,
    /// The number of the folder it is in.
    pub parent: u32,
    pub is_folder: bool,
    /// The name it goes by here. What the phone's own camera did not take has
    /// one made up of four letters and four digits.
    pub name: String,
    /// The name it has in the camera folders, when the phone says it.
    pub original: Option<String>,
    pub size: u64,
    pub fingerprint: Option<Fingerprint>,
    /// What the photo library calls the picture that the file is a part of.
    pub identity: Option<Identity>,
}

/// Puts a request together.
pub fn command(operation: u16, parameters: &[u32]) -> Vec<u8> {
    let length = 12 + 4 * parameters.len();
    let mut bytes = Vec::with_capacity(length);
    bytes.extend((length as u32).to_le_bytes());
    bytes.extend(COMMAND.to_le_bytes());
    bytes.extend(operation.to_le_bytes());
    // Its number in the session, which macOS fills in.
    bytes.extend(0u32.to_le_bytes());
    for parameter in parameters {
        bytes.extend(parameter.to_le_bytes());
    }
    bytes
}

/// The request to delete one file. There is none for a folder, which would
/// take along what is in it, and none for the two numbers that do not stand
/// for a file: one of them means everything on the phone.
pub fn delete(object: &Object) -> Option<Vec<u8>> {
    let is_file = !object.is_folder && object.handle != 0 && object.handle != ALL;
    is_file.then(|| command(DELETE, &[object.handle, 0]))
}

/// How the phone answered a request, in one number.
pub fn code(answer: &[u8]) -> Option<u16> {
    let mut answer = Reader(answer);
    answer.u32()?;
    if answer.u16()? != ANSWER {
        return None;
    }
    answer.u16()
}

/// Reads the numbers of storages or files.
pub fn numbers(data: &[u8]) -> Option<Vec<u32>> {
    let mut data = Reader(data);
    let count = data.u32()? as usize;
    let numbers = data.take(count.checked_mul(4)?)?;
    Some(numbers.chunks_exact(4).map(|four| u32::from_le_bytes([four[0], four[1], four[2], four[3]])).collect())
}

/// Reads what the phone says about the one file or folder `handle`.
pub fn info(handle: u32, data: &[u8]) -> Option<Object> {
    object(handle, data, false)
}

/// Reads what the phone says about many files and folders at once. One that
/// can't be read makes all of it worthless.
pub fn infos(data: &[u8]) -> Option<Vec<Object>> {
    let mut data = Reader(data);
    // How many it has told of, those among them that are gone by now. Only the others follow.
    data.take(8)?;
    let mut objects = Vec::new();
    while !data.0.is_empty() {
        let handle = data.u32()?;
        let length = data.u32()? as usize;
        objects.push(object(handle, data.take(length)?, true)?);
    }
    Some(objects)
}

/// `is_wide` says that the size takes eight bytes, not four.
fn object(handle: u32, data: &[u8], is_wide: bool) -> Option<Object> {
    let mut data = Reader(data);
    data.u32()?; // storage
    let format = data.u16()?;
    data.u16()?; // protection
    let size = if is_wide { data.u64()? } else { data.u32()?.into() };
    data.take(2 + 6 * 4)?; // the small picture and the measures of the large one
    let parent = data.u32()?;
    data.take(2 + 4 + 4)?; // kind of folder and place in a sequence
    let name = data.text()?;
    data.text()?; // taken
    data.text()?; // changed
    let mut words = data.text()?;
    if words.encode_utf16().count() >= LONGEST {
        // It may have been cut, and what the phone says in it comes after a name that a person gave.
        words.clear();
    }
    Some(Object {
        handle,
        parent,
        is_folder: format == FOLDER,
        name,
        original: keyword(&words, "ON").map(str::to_string),
        size,
        fingerprint: keyword(&words, "FPRINT").and_then(digest::fingerprint),
        // The identity, and a path that is the same for all.
        identity: keyword(&words, "RUUID").and_then(|text| library::identity(text.split('/').next()?)),
    })
}

/// What the keywords `ONE^text&TWO^text` say under `key`. The first of them
/// is the name a person gave the file, which can hold anything, so of two
/// under one key the last one counts.
fn keyword<'a>(words: &'a str, key: &str) -> Option<&'a str> {
    words.rsplit('&').find_map(|word| word.strip_prefix(key)?.strip_prefix('^')).filter(|text| !text.is_empty())
}

/// Takes a message apart from its front. Every step fails where the message ends too early.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let (front, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(front)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_le_bytes)
    }

    /// A text: how many letters it has with the zero at its end, and the letters.
    fn text(&mut self) -> Option<String> {
        let count = self.take(1)?[0] as usize;
        let letters = self.take(2 * count)?.chunks_exact(2).map(|two| u16::from_le_bytes([two[0], two[1]]));
        let letters: Vec<u16> = letters.take_while(|letter| *letter != 0).collect();
        Some(String::from_utf16_lossy(&letters))
    }
}

/// The phone's side of it, for tests.
#[cfg(test)]
pub(crate) mod testing {
    fn text(text: &str) -> Vec<u8> {
        if text.is_empty() {
            return vec![0];
        }
        let letters: Vec<u16> = text.encode_utf16().chain([0]).collect();
        std::iter::once(letters.len() as u8).chain(letters.iter().flat_map(|letter| letter.to_le_bytes())).collect()
    }

    /// What the phone tells of one file or folder.
    pub fn told(format: u16, size: u64, is_wide: bool, parent: u32, name: &str, words: &str) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend(0x0001_0001u32.to_le_bytes());
        data.extend(format.to_le_bytes());
        data.extend(0u16.to_le_bytes());
        if is_wide {
            data.extend(size.to_le_bytes());
        } else {
            data.extend((size as u32).to_le_bytes());
        }
        data.extend(0x3808u16.to_le_bytes());
        for measure in [1u32, 160, 120, 4032, 3024, 24, parent] {
            data.extend(measure.to_le_bytes());
        }
        data.extend(0u16.to_le_bytes());
        data.extend([0; 8]);
        for one in [name, "20270102T030405.0", "20270102T030405.0", words] {
            data.extend(text(one));
        }
        data
    }

    /// Many of those in one answer; `gone` more were told of and are there no longer.
    pub fn list(objects: &[(u32, Vec<u8>)], gone: u64) -> Vec<u8> {
        let mut data = (objects.len() as u64 + gone).to_le_bytes().to_vec();
        for (handle, told) in objects {
            data.extend(handle.to_le_bytes());
            data.extend((told.len() as u32).to_le_bytes());
            data.extend(told);
        }
        data
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{list, told};
    use super::*;

    const PRINT: &str = "AQAAAAAAAAAAAAAAAAAAAAAAAAAB";

    #[test]
    fn a_request_is_its_length_its_kind_the_operation_and_the_parameters() {
        assert_eq!(command(STORAGES, &[]), [12, 0, 0, 0, 1, 0, 0x04, 0x10, 0, 0, 0, 0]);
        assert_eq!(command(INFO, &[0x0102_0304]), [16, 0, 0, 0, 1, 0, 0x08, 0x10, 0, 0, 0, 0, 4, 3, 2, 1]);
    }

    #[test]
    fn only_a_file_can_be_deleted() {
        let file = info(0x134, &told(0x3801, 9, false, 2, "IMG_0001.HEIC", "")).unwrap();
        assert_eq!(delete(&file).unwrap(), [20, 0, 0, 0, 1, 0, 0x0B, 0x10, 0, 0, 0, 0, 0x34, 1, 0, 0, 0, 0, 0, 0]);
        // Everything on the phone, and nothing at all.
        assert_eq!(delete(&Object { handle: ALL, ..file.clone() }), None);
        assert_eq!(delete(&Object { handle: 0, ..file.clone() }), None);
        // A folder would take along what is in it.
        assert_eq!(delete(&Object { is_folder: true, ..file }), None);
        assert!(info(2, &told(FOLDER, 0, false, 1, "202701_a", "")).unwrap().is_folder);
    }

    #[test]
    fn an_answer_gives_its_code() {
        assert_eq!(code(&[12, 0, 0, 0, 3, 0, 0x09, 0x20, 7, 0, 0, 0]), Some(NO_SUCH_FILE));
        assert_eq!(code(&[12, 0, 0, 0, 3, 0, 0x01, 0x20, 7, 0, 0, 0]), Some(OK));
        // Not an answer, and one that is cut.
        assert_eq!(code(&[12, 0, 0, 0, 2, 0, 0x01, 0x20, 7, 0, 0, 0]), None);
        assert_eq!(code(&[12, 0, 0, 0, 3, 0, 0x01]), None);
        assert_eq!(code(&[]), None);
    }

    #[test]
    fn what_came_with_an_answer_counts_only_when_the_phone_did_as_asked() {
        let data = vec![1, 0, 0, 0, 9, 0, 0, 0];
        assert_eq!(Answer { code: Some(OK), data: data.clone() }.read(numbers), Some(vec![9]));
        assert_eq!(Answer { code: Some(0x2002), data: data.clone() }.read(numbers), None);
        assert_eq!(Answer { code: None, data }.read(numbers), None);
        assert_eq!(Answer { code: Some(OK), data: vec![1] }.read(numbers), None);
    }

    #[test]
    fn numbers_are_read_as_many_as_there_are_said_to_be() {
        assert_eq!(numbers(&[2, 0, 0, 0, 1, 0, 1, 0, 9, 0, 0, 0]), Some(vec![0x0001_0001, 9]));
        assert_eq!(numbers(&[0, 0, 0, 0]), Some(vec![]));
        assert_eq!(numbers(&[2, 0, 0, 0, 1, 0, 1, 0]), None);
        assert_eq!(numbers(&[0xFF, 0xFF, 0xFF, 0xFF, 1, 0, 1, 0]), None);
        assert_eq!(numbers(&[]), None);
    }

    #[test]
    fn a_file_is_told_with_its_name_on_the_phone_its_size_and_its_fingerprint() {
        let words = format!("CFN^Lake.MOV&FPRINT^{PRINT}&D^4&RUUID^00000000-0000-0000-0000-000000000001/L0/001&G^+0.0,+0.0,+0.0&ON^IMG_0917.MOV");
        let file = info(0x13a, &told(0x300D, 6_097_228, false, 2, "ABCD1234.MOV", &words)).unwrap();
        assert_eq!((file.handle, file.parent, file.is_folder, file.size), (0x13a, 2, false, 6_097_228));
        assert_eq!((file.name.as_str(), file.original.as_deref()), ("ABCD1234.MOV", Some("IMG_0917.MOV")));
        assert_eq!(file.fingerprint, digest::fingerprint(PRINT));
        assert!(file.fingerprint.is_some());
        assert_eq!(file.identity.unwrap(), 1u128.to_be_bytes());
        // In the long list, a size can be beyond 4 GB.
        let large = infos(&list(&[(7, told(0x300D, 6_000_000_000, true, 2, "IMG_0918.MOV", "ON^IMG_0918.MOV"))], 0)).unwrap();
        assert_eq!((large[0].size, large[0].original.as_deref(), large[0].fingerprint), (6_000_000_000, Some("IMG_0918.MOV"), None));
    }

    #[test]
    fn a_list_is_read_to_its_end_or_not_at_all() {
        let objects = [(1, told(FOLDER, 0, true, ALL, "DCIM", "")), (2, told(FOLDER, 0, true, 1, "202701_a", "")), (9, told(0x3801, 5, true, 2, "IMG_0001.HEIC", "ON^IMG_0001.HEIC"))];
        let data = list(&objects, 3);
        let read = infos(&data).unwrap();
        assert_eq!(read.iter().map(|object| (object.handle, object.parent, object.is_folder)).collect::<Vec<_>>(), [(1, ALL, true), (2, 1, true), (9, 2, false)]);
        // Nothing new to tell of.
        assert_eq!(infos(&[0; 8]), Some(vec![]));
        assert_eq!(infos(&[]), None);
        for end in 9..data.len() {
            // A list that ends between two files looks whole; within one it doesn't.
            let cut = infos(&data[..end]);
            assert!(cut.is_none() || cut.is_some_and(|cut| cut == read[..cut.len()] && cut.len() < read.len()), "{end}");
        }
    }

    #[test]
    fn what_a_person_named_a_file_is_not_taken_for_what_the_phone_says() {
        let odd = format!("CFN^x&ON^IMG_0666.JPG&FPRINT^AQ&ON^IMG_0667.JPG&FPRINT^{PRINT}&D^4&ON^IMG_0917.MOV");
        let file = info(5, &told(0x300D, 1, false, 2, "ABCD1234.MOV", &odd)).unwrap();
        assert_eq!((file.original.as_deref(), file.fingerprint), (Some("IMG_0917.MOV"), digest::fingerprint(PRINT)));
        // After a name so long that the text is cut, nothing in it is believed.
        for length in [50, 200, 300] {
            let long = format!("CFN^{}&ON^IMG_0666.JPG&FPRINT^{PRINT}&RUUID^00000000-0000-0000-0000-000000000001/L0/001&D^4&G^+0.0,+0.0,+0.0&ON^IMG_0917.MOV", "x".repeat(length));
            let sent: String = long.chars().take(LONGEST).collect();
            let file = info(5, &told(0x300D, 1, false, 2, "ABCD1234.MOV", &sent)).unwrap();
            let is_whole = long.len() < LONGEST;
            assert_eq!(is_whole, length == 50);
            assert_eq!(file.original.as_deref(), is_whole.then_some("IMG_0917.MOV"));
            assert_eq!((file.fingerprint.is_some(), file.identity.is_some()), (is_whole, is_whole));
        }
        assert_eq!(keyword("", "ON"), None);
        assert_eq!(keyword("SON^x&D^4", "ON"), None);
        assert_eq!(keyword("ON^&D^4", "ON"), None);
    }

    #[test]
    fn a_message_of_any_bytes_is_read_without_a_crash() {
        let data = list(&[(9, told(0x3801, 5, true, 2, "IMG_0001.HEIC", "ON^IMG_0001.HEIC"))], 3);
        for at in 0..data.len() {
            for byte in [0, 1, 0x7F, 0xFF] {
                let mut broken = data.clone();
                broken[at] = byte;
                let _ = (infos(&broken), info(1, &broken), numbers(&broken), code(&broken));
            }
        }
    }
}

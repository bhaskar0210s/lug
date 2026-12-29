//! Property lists, in the XML and binary formats.
//!
//! Everything the phone and the multiplexer say arrives as one of these, so
//! the reader treats its input as untrusted: every length is checked, nesting
//! is limited, and a malformed list is an error, never a panic.

use crate::{Error, Result};

/// How deep containers may nest.
const MAX_DEPTH: usize = 64;
/// How many values one list may hold once shared objects are expanded.
const MAX_NODES: usize = 2_000_000;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Dict(Vec<(String, Value)>),
    Array(Vec<Value>),
    String(String),
    Int(i64),
    Real(f64),
    Bool(bool),
    Data(Vec<u8>),
    /// Seconds since 1 January 2001, UTC.
    Date(f64),
}

impl Value {
    pub fn dict<const N: usize>(entries: [(&str, Value); N]) -> Value {
        Value::Dict(entries.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn int(&self) -> Option<i64> {
        match self {
            Value::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn data(&self) -> Option<&[u8]> {
        match self {
            Value::Data(d) => Some(d),
            _ => None,
        }
    }

    pub fn array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn entries(&self) -> Option<&[(String, Value)]> {
        match self {
            Value::Dict(d) => Some(d),
            _ => None,
        }
    }

    /// The string under `key`, when there is one.
    pub fn str_at(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Value::str)
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Value {
        Value::String(s.to_string())
    }
}

impl From<String> for Value {
    fn from(s: String) -> Value {
        Value::String(s)
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Value {
        Value::Bool(b)
    }
}

impl From<i64> for Value {
    fn from(n: i64) -> Value {
        Value::Int(n)
    }
}

/// Reads a property list in either format.
pub fn parse(bytes: &[u8]) -> Result<Value> {
    if bytes.starts_with(b"bplist0") {
        binary::parse(bytes)
    } else {
        xml::parse(bytes)
    }
}

/// Writes a property list as XML.
pub fn to_xml(value: &Value) -> Vec<u8> {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n",
    );
    xml::write(value, &mut out);
    out.push_str("</plist>\n");
    out.into_bytes()
}

fn bad(what: &'static str) -> Error {
    Error::Plist(what)
}

pub(crate) mod base64 {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn encode(data: &[u8]) -> String {
        let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
        for chunk in data.chunks(3) {
            let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            out.push(ALPHABET[(n >> 18) as usize & 63] as char);
            out.push(ALPHABET[(n >> 12) as usize & 63] as char);
            out.push(if chunk.len() > 1 { ALPHABET[(n >> 6) as usize & 63] as char } else { '=' });
            out.push(if chunk.len() > 2 { ALPHABET[n as usize & 63] as char } else { '=' });
        }
        out
    }

    /// Decodes base64, skipping white space. `None` when a character is not base64.
    pub fn decode(text: &str) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(text.len() / 4 * 3);
        let mut acc = 0u32;
        let mut bits = 0u32;
        for c in text.bytes() {
            let v = match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                b'=' | b' ' | b'\n' | b'\r' | b'\t' => continue,
                _ => return None,
            };
            acc = (acc << 6) | u32::from(v);
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
                acc &= (1 << bits) - 1;
            }
        }
        Some(out)
    }
}

/// Days from 1 January 1970 to a date in the Gregorian calendar.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The Gregorian date of a day counted from 1 January 1970.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Seconds between 1 January 1970 and 1 January 2001.
const EPOCH_2001: i64 = 978_307_200;

mod xml {
    use super::{bad, base64, civil_from_days, days_from_civil, Value, EPOCH_2001, MAX_DEPTH, MAX_NODES};
    use crate::Result;
    use std::fmt::Write as _;

    pub fn write(value: &Value, out: &mut String) {
        match value {
            Value::Dict(entries) => {
                out.push_str("<dict>\n");
                for (key, value) in entries {
                    out.push_str("<key>");
                    escape(key, out);
                    out.push_str("</key>\n");
                    write(value, out);
                }
                out.push_str("</dict>\n");
            }
            Value::Array(items) => {
                out.push_str("<array>\n");
                for item in items {
                    write(item, out);
                }
                out.push_str("</array>\n");
            }
            Value::String(s) => {
                out.push_str("<string>");
                escape(s, out);
                out.push_str("</string>\n");
            }
            Value::Int(n) => {
                let _ = writeln!(out, "<integer>{n}</integer>");
            }
            Value::Real(x) => {
                let _ = writeln!(out, "<real>{x}</real>");
            }
            Value::Bool(true) => out.push_str("<true/>\n"),
            Value::Bool(false) => out.push_str("<false/>\n"),
            Value::Data(d) => {
                out.push_str("<data>");
                out.push_str(&base64::encode(d));
                out.push_str("</data>\n");
            }
            Value::Date(t) => {
                let secs = t.floor() as i64 + EPOCH_2001;
                let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
                let s = secs.rem_euclid(86_400);
                let _ = writeln!(
                    out,
                    "<date>{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z</date>",
                    s / 3600,
                    s / 60 % 60,
                    s % 60
                );
            }
        }
    }

    fn escape(text: &str, out: &mut String) {
        for c in text.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                _ => out.push(c),
            }
        }
    }

    enum Tag<'a> {
        Open(&'a str),
        Close(&'a str),
        Empty(&'a str),
    }

    struct Reader<'a> {
        text: &'a str,
        pos: usize,
        nodes: usize,
    }

    pub fn parse(bytes: &[u8]) -> Result<Value> {
        let text = std::str::from_utf8(bytes).map_err(|_| bad("the list is not UTF-8 text"))?;
        let mut r = Reader { text, pos: 0, nodes: 0 };
        match r.tag()? {
            Tag::Open("plist") => {}
            _ => return Err(bad("the list does not start with a plist element")),
        }
        let first = r.tag()?;
        r.value(first, 0)
    }

    impl<'a> Reader<'a> {
        /// The next element tag; text before it, comments, the XML declaration
        /// and the document type are skipped.
        fn tag(&mut self) -> Result<Tag<'a>> {
            loop {
                let rest = &self.text[self.pos..];
                let lt = rest.find('<').ok_or(bad("the list ends too early"))?;
                let rest = &rest[lt..];
                let skip = if rest.starts_with("<!--") {
                    Some(rest.find("-->").ok_or(bad("a comment never ends"))? + 3)
                } else if rest.starts_with("<?") {
                    Some(rest.find("?>").ok_or(bad("a declaration never ends"))? + 2)
                } else if rest.starts_with("<!") {
                    Some(rest.find('>').ok_or(bad("the document type never ends"))? + 1)
                } else {
                    None
                };
                if let Some(n) = skip {
                    self.pos += lt + n;
                    continue;
                }
                let gt = rest.find('>').ok_or(bad("a tag never ends"))?;
                let inner = &rest[1..gt];
                self.pos += lt + gt + 1;
                let name = |s: &'a str| s.split_ascii_whitespace().next().unwrap_or("");
                return Ok(if let Some(closing) = inner.strip_prefix('/') {
                    Tag::Close(name(closing))
                } else if let Some(empty) = inner.strip_suffix('/') {
                    Tag::Empty(name(empty))
                } else {
                    Tag::Open(name(inner))
                });
            }
        }

        /// The text up to the closing tag of `name`, with entities resolved.
        fn text(&mut self, name: &str) -> Result<String> {
            let rest = &self.text[self.pos..];
            let end = rest.find("</").ok_or(bad("an element never closes"))?;
            let raw = &rest[..end];
            self.pos += end;
            match self.tag()? {
                Tag::Close(n) if n == name => {}
                _ => return Err(bad("an element closes with the wrong tag")),
            }
            unescape(raw)
        }

        fn value(&mut self, tag: Tag<'a>, depth: usize) -> Result<Value> {
            if depth > MAX_DEPTH {
                return Err(bad("the list nests too deeply"));
            }
            self.nodes += 1;
            if self.nodes > MAX_NODES {
                return Err(bad("the list is too large"));
            }
            let name = match tag {
                Tag::Empty(name) => {
                    return match name {
                        "true" => Ok(Value::Bool(true)),
                        "false" => Ok(Value::Bool(false)),
                        "dict" => Ok(Value::Dict(Vec::new())),
                        "array" => Ok(Value::Array(Vec::new())),
                        "string" => Ok(Value::String(String::new())),
                        "data" => Ok(Value::Data(Vec::new())),
                        _ => Err(bad("an empty element of a kind that needs a value")),
                    }
                }
                Tag::Close(_) => return Err(bad("a closing tag where a value should be")),
                Tag::Open(name) => name,
            };
            match name {
                "dict" => {
                    let mut entries = Vec::new();
                    loop {
                        match self.tag()? {
                            Tag::Close("dict") => break,
                            Tag::Open("key") => {
                                let key = self.text("key")?;
                                let tag = self.tag()?;
                                entries.push((key, self.value(tag, depth + 1)?));
                            }
                            Tag::Empty("key") => {
                                let tag = self.tag()?;
                                entries.push((String::new(), self.value(tag, depth + 1)?));
                            }
                            _ => return Err(bad("a dictionary entry without a key")),
                        }
                    }
                    Ok(Value::Dict(entries))
                }
                "array" => {
                    let mut items = Vec::new();
                    loop {
                        match self.tag()? {
                            Tag::Close("array") => break,
                            tag => items.push(self.value(tag, depth + 1)?),
                        }
                    }
                    Ok(Value::Array(items))
                }
                "string" => Ok(Value::String(self.text("string")?)),
                "integer" => {
                    let text = self.text("integer")?;
                    let text = text.trim();
                    let n = if let Some(hex) = text.strip_prefix("0x") {
                        u64::from_str_radix(hex, 16).map(|n| n as i64).ok()
                    } else {
                        text.parse::<i64>().ok().or_else(|| text.parse::<u64>().ok().map(|n| n as i64))
                    };
                    n.map(Value::Int).ok_or(bad("an integer that is not a number"))
                }
                "real" => self
                    .text("real")?
                    .trim()
                    .parse::<f64>()
                    .map(Value::Real)
                    .map_err(|_| bad("a real that is not a number")),
                "true" => self.text("true").map(|_| Value::Bool(true)),
                "false" => self.text("false").map(|_| Value::Bool(false)),
                "data" => base64::decode(&self.text("data")?)
                    .map(Value::Data)
                    .ok_or(bad("data that is not base64")),
                "date" => date(self.text("date")?.trim()).map(Value::Date).ok_or(bad("a date in an unknown form")),
                _ => Err(bad("an element of an unknown kind")),
            }
        }
    }

    /// `2024-05-06T07:08:09Z` as seconds since 2001.
    fn date(text: &str) -> Option<f64> {
        let b = text.as_bytes();
        if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
            return None;
        }
        let num = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
        let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
        let (h, min, s) = (num(11..13)?, num(14..16)?, num(17..19)?);
        if !(1..=12).contains(&m) || !(1..=31).contains(&d) || h > 23 || min > 59 || s > 60 {
            return None;
        }
        Some((days_from_civil(y, m, d) * 86_400 + h * 3600 + min * 60 + s - EPOCH_2001) as f64)
    }

    fn unescape(raw: &str) -> Result<String> {
        if !raw.contains('&') && !raw.contains("<![CDATA[") {
            return Ok(raw.to_string());
        }
        let mut out = String::with_capacity(raw.len());
        let mut rest = raw;
        loop {
            let amp = rest.find('&').unwrap_or(usize::MAX);
            let cdata = rest.find("<![CDATA[").unwrap_or(usize::MAX);
            match amp.min(cdata) {
                usize::MAX => {
                    out.push_str(rest);
                    return Ok(out);
                }
                c if c == cdata => {
                    out.push_str(&rest[..c]);
                    let body = &rest[c + 9..];
                    let end = body.find("]]>").ok_or(bad("a CDATA section never ends"))?;
                    out.push_str(&body[..end]);
                    rest = &body[end + 3..];
                }
                a => {
                    out.push_str(&rest[..a]);
                    let body = &rest[a + 1..];
                    let end = body.find(';').ok_or(bad("an entity never ends"))?;
                    let entity = &body[..end];
                    match entity {
                        "amp" => out.push('&'),
                        "lt" => out.push('<'),
                        "gt" => out.push('>'),
                        "quot" => out.push('"'),
                        "apos" => out.push('\''),
                        _ => {
                            let code = if let Some(hex) = entity.strip_prefix("#x") {
                                u32::from_str_radix(hex, 16).ok()
                            } else if let Some(dec) = entity.strip_prefix('#') {
                                dec.parse::<u32>().ok()
                            } else {
                                None
                            };
                            out.push(code.and_then(char::from_u32).ok_or(bad("an unknown entity"))?);
                        }
                    }
                    rest = &body[end + 1..];
                }
            }
        }
    }
}

mod binary {
    use super::{bad, Value, MAX_DEPTH, MAX_NODES};
    use crate::Result;

    struct Reader<'a> {
        bytes: &'a [u8],
        offsets: &'a [u8],
        offset_size: usize,
        ref_size: usize,
        count: usize,
        nodes: usize,
    }

    fn be(bytes: &[u8]) -> u64 {
        bytes.iter().fold(0u64, |n, b| (n << 8) | u64::from(*b))
    }

    pub fn parse(bytes: &[u8]) -> Result<Value> {
        if bytes.len() < 8 + 32 {
            return Err(bad("the binary list is too short"));
        }
        let body = &bytes[..bytes.len() - 32];
        let trailer = &bytes[bytes.len() - 32..];
        let offset_size = trailer[6] as usize;
        let ref_size = trailer[7] as usize;
        let count = be(&trailer[8..16]);
        let top = be(&trailer[16..24]);
        let table = be(&trailer[24..32]);
        if !(1..=8).contains(&offset_size) || !(1..=8).contains(&ref_size) {
            return Err(bad("the binary list has impossible field sizes"));
        }
        if count > body.len() as u64 || table > body.len() as u64 || top >= count {
            return Err(bad("the binary list's table lies outside it"));
        }
        let (count, table) = (count as usize, table as usize);
        let end = table.checked_add(count * offset_size).filter(|end| *end <= body.len());
        let end = end.ok_or(bad("the binary list's table lies outside it"))?;
        let mut r = Reader { bytes: &body[..table], offsets: &body[table..end], offset_size, ref_size, count, nodes: 0 };
        r.object(top as usize, 0)
    }

    impl<'a> Reader<'a> {
        fn slice(&self, at: usize, len: usize) -> Result<&'a [u8]> {
            at.checked_add(len)
                .and_then(|end| self.bytes.get(at..end))
                .ok_or(bad("the binary list points outside itself"))
        }

        /// A length that did not fit in the marker: an integer object follows.
        fn length(&self, at: usize, nibble: u8) -> Result<(usize, usize)> {
            if nibble != 0xF {
                return Ok((nibble as usize, at + 1));
            }
            let marker = self.slice(at + 1, 1)?[0];
            if marker >> 4 != 0x1 {
                return Err(bad("the binary list has a length that is not an integer"));
            }
            let size = 1usize << (marker & 0xF);
            if size > 8 {
                return Err(bad("the binary list has a length that is too long"));
            }
            let n = be(self.slice(at + 2, size)?);
            let n = usize::try_from(n).map_err(|_| bad("the binary list has a length that is too long"))?;
            Ok((n, at + 2 + size))
        }

        fn reference(&self, at: usize) -> Result<usize> {
            let index = be(self.slice(at, self.ref_size)?);
            usize::try_from(index).ok().filter(|i| *i < self.count).ok_or(bad("the binary list names an object it does not have"))
        }

        fn object(&mut self, index: usize, depth: usize) -> Result<Value> {
            if depth > MAX_DEPTH {
                return Err(bad("the list nests too deeply"));
            }
            self.nodes += 1;
            if self.nodes > MAX_NODES {
                return Err(bad("the list is too large"));
            }
            let entry = index * self.offset_size;
            let at = be(&self.offsets[entry..entry + self.offset_size]);
            let at = usize::try_from(at).map_err(|_| bad("the binary list points outside itself"))?;
            let marker = self.slice(at, 1)?[0];
            let (kind, nibble) = (marker >> 4, marker & 0xF);
            match kind {
                0x0 => match nibble {
                    0x8 => Ok(Value::Bool(false)),
                    0x9 => Ok(Value::Bool(true)),
                    _ => Err(bad("the binary list holds a null")),
                },
                0x1 | 0x8 => {
                    let size = if kind == 0x1 { 1usize << nibble } else { nibble as usize + 1 };
                    if size > 16 {
                        return Err(bad("the binary list has an integer that is too long"));
                    }
                    let raw = self.slice(at + 1, size)?;
                    let low = &raw[raw.len().saturating_sub(8)..];
                    Ok(Value::Int(be(low) as i64))
                }
                0x2 => match nibble {
                    2 => Ok(Value::Real(f64::from(f32::from_bits(be(self.slice(at + 1, 4)?) as u32)))),
                    3 => Ok(Value::Real(f64::from_bits(be(self.slice(at + 1, 8)?)))),
                    _ => Err(bad("the binary list has a real of an unknown size")),
                },
                0x3 => Ok(Value::Date(f64::from_bits(be(self.slice(at + 1, 8)?)))),
                0x4 => {
                    let (len, start) = self.length(at, nibble)?;
                    Ok(Value::Data(self.slice(start, len)?.to_vec()))
                }
                0x5 | 0x7 => {
                    let (len, start) = self.length(at, nibble)?;
                    Ok(Value::String(String::from_utf8_lossy(self.slice(start, len)?).into_owned()))
                }
                0x6 => {
                    let (len, start) = self.length(at, nibble)?;
                    let raw = self.slice(start, len.checked_mul(2).ok_or(bad("the binary list has a string that is too long"))?)?;
                    let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                    Ok(Value::String(String::from_utf16_lossy(&units)))
                }
                0xA | 0xC => {
                    let (len, start) = self.length(at, nibble)?;
                    self.slice(start, len.checked_mul(self.ref_size).ok_or(bad("the binary list has an array that is too long"))?)?;
                    let mut items = Vec::with_capacity(len.min(4096));
                    for i in 0..len {
                        let index = self.reference(start + i * self.ref_size)?;
                        items.push(self.object(index, depth + 1)?);
                    }
                    Ok(Value::Array(items))
                }
                0xD => {
                    let (len, start) = self.length(at, nibble)?;
                    let width = len.checked_mul(self.ref_size * 2).ok_or(bad("the binary list has a dictionary that is too long"))?;
                    self.slice(start, width)?;
                    let mut entries = Vec::with_capacity(len.min(4096));
                    for i in 0..len {
                        let key = self.reference(start + i * self.ref_size)?;
                        let value = self.reference(start + (len + i) * self.ref_size)?;
                        let key = match self.object(key, depth + 1)? {
                            Value::String(s) => s,
                            _ => return Err(bad("the binary list has a key that is not a string")),
                        };
                        entries.push((key, self.object(value, depth + 1)?));
                    }
                    Ok(Value::Dict(entries))
                }
                _ => Err(bad("the binary list holds an object of an unknown kind")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        Value::dict([
            ("Name", "A & B <c>".into()),
            ("Count", Value::Int(-42)),
            ("Big", Value::Int(i64::MAX)),
            ("On", true.into()),
            ("Off", false.into()),
            ("Ratio", Value::Real(1.5)),
            ("Blob", Value::Data(vec![0, 1, 2, 253, 254, 255, 7])),
            ("When", Value::Date(725_846_400.0)),
            ("List", Value::Array(vec!["x".into(), Value::Int(7), Value::Array(vec![])])),
            ("Empty", Value::Dict(vec![])),
        ])
    }

    #[test]
    fn xml_survives_a_round_trip() {
        let xml = to_xml(&sample());
        assert_eq!(parse(&xml).unwrap(), sample());
    }

    #[test]
    fn xml_reads_what_the_system_writes() {
        let text = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<!-- a comment -->
<dict>
	<key>MessageType</key>
	<string>Result</string>
	<key>Number</key>
	<integer>0</integer>
	<key>Text</key>
	<string>a &amp; b &#65;&#x42; <![CDATA[<raw>]]></string>
	<key>Blob</key>
	<data>
	AAEC
	/f7/
	</data>
	<key>Flag</key>
	<true/>
	<key>When</key>
	<date>2024-01-01T00:00:00Z</date>
	<key>Nothing</key>
	<string/>
</dict>
</plist>"#;
        let v = parse(text).unwrap();
        assert_eq!(v.str_at("MessageType"), Some("Result"));
        assert_eq!(v.get("Number").and_then(Value::int), Some(0));
        assert_eq!(v.str_at("Text"), Some("a & b AB <raw>"));
        assert_eq!(v.get("Blob").and_then(Value::data), Some(&[0u8, 1, 2, 253, 254, 255][..]));
        assert_eq!(v.get("Flag").and_then(Value::bool), Some(true));
        assert_eq!(v.get("When"), Some(&Value::Date(725_760_000.0)));
        assert_eq!(v.str_at("Nothing"), Some(""));
    }

    /// `{"Name": "Phone", "Apps": ["a", 258, true], "Size": 70000}` as `plutil -convert binary1` writes it.
    const BINARY: &[u8] = &[
        0x62, 0x70, 0x6c, 0x69, 0x73, 0x74, 0x30, 0x30, 0xd3, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x54, 0x53, 0x69, 0x7a,
        0x65, 0x54, 0x4e, 0x61, 0x6d, 0x65, 0x54, 0x41, 0x70, 0x70, 0x73, 0x12, 0x00, 0x01, 0x11, 0x70, 0x55, 0x50, 0x68,
        0x6f, 0x6e, 0x65, 0xa3, 0x07, 0x08, 0x09, 0x51, 0x61, 0x11, 0x01, 0x02, 0x09, 0x08, 0x0f, 0x14, 0x19, 0x1e, 0x23,
        0x29, 0x2d, 0x2f, 0x32, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x0a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x33,
    ];

    #[test]
    fn binary_reads_what_the_system_writes() {
        let v = parse(BINARY).unwrap();
        assert_eq!(v.str_at("Name"), Some("Phone"));
        assert_eq!(v.get("Size").and_then(Value::int), Some(70_000));
        assert_eq!(v.get("Apps").and_then(Value::array), Some(&["a".into(), Value::Int(258), Value::Bool(true)][..]));
    }

    #[test]
    fn damaged_lists_are_errors_not_panics() {
        for cut in 0..BINARY.len() {
            let _ = parse(&BINARY[..cut]);
        }
        let mut flipped = BINARY.to_vec();
        for i in 0..flipped.len() {
            for bit in [0x01u8, 0x10, 0x80, 0xFF] {
                flipped[i] ^= bit;
                let _ = parse(&flipped);
                flipped[i] ^= bit;
            }
        }
        let xml = to_xml(&sample());
        for cut in 0..xml.len() {
            let _ = parse(&xml[..cut]);
        }
        assert!(parse(b"").is_err());
        assert!(parse(b"<plist><dict><key>a</key></dict></plist>").is_err());
    }

    #[test]
    fn nesting_is_limited() {
        let mut deep = String::from("<plist>");
        for _ in 0..10_000 {
            deep.push_str("<array>");
        }
        assert!(parse(deep.as_bytes()).is_err());
    }

    #[test]
    fn a_binary_list_that_contains_itself_is_refused() {
        // One array whose only member is itself.
        let mut b = b"bplist00".to_vec();
        b.extend_from_slice(&[0xA1, 0x00]);
        b.push(0x08);
        b.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 1]);
        b.extend_from_slice(&1u64.to_be_bytes());
        b.extend_from_slice(&0u64.to_be_bytes());
        b.extend_from_slice(&10u64.to_be_bytes());
        assert!(parse(&b).is_err());
    }

    #[test]
    fn base64_round_trip() {
        for len in 0..40usize {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(base64::decode(&base64::encode(&data)).unwrap(), data);
        }
        assert_eq!(base64::encode(b"hello"), "aGVsbG8=");
        assert!(base64::decode("a*b").is_none());
    }

    #[test]
    fn dates_convert_both_ways() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2001, 1, 1) * 86_400, EPOCH_2001);
        for day in [-800_000i64, -1, 0, 59, 60, 11_016, 19_723, 20_000, 2_000_000] {
            let (y, m, d) = civil_from_days(day);
            assert_eq!(days_from_civil(y, m, d), day);
        }
    }
}

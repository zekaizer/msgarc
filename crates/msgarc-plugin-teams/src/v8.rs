//! The V8 ValueSerializer format (`v8/src/objects/value-serializer.cc`, version 14 and later) as a
//! serde `Deserializer`. A payload decodes straight into the type that names the fields its caller
//! reads; every other field is walked, so that its objects get their ids, and dropped.
//!
//! | V8 tag | serde |
//! |---|---|
//! | `_` undefined, `-` hole, `0` null | unit; none for an `Option` |
//! | `T`, `F` | bool |
//! | `I` int32 (zigzag varint), `U` uint32 (varint) | i64, u64 |
//! | `N` double, `D` date (ms since 1970) | f64 |
//! | `Z` bigint | string of its decimal digits; one of more than `MAX_BIGINT_BYTES` bytes is `Error::Shape` |
//! | `"` one-byte (Latin-1), `c` two-byte (UTF-16LE), `S` UTF-8 | string; an unpaired surrogate becomes U+FFFD |
//! | `o`…`{` object, `;`…`:` map | map; an integer key as its decimal text |
//! | `a`…`@` sparse array | seq of its length, a hole read as `-` is; map of its entries, as an object, where a map is asked for or the value is skipped |
//! | `A`…`$` dense array, `'`…`,` set | seq; an array's named properties are dropped |
//! | `B` array buffer, a `V` view after it | bytes: the buffer's, or the view's range of them |
//! | `y` `x` `n` `s` `z` boxed primitive | the primitive |
//! | `R` regexp | string: its pattern |
//! | `^` back reference | the object it refers to, read again from where it began; unit when the value is skipped |
//! | any value, read as a newtype struct | the value it wraps |
//! | `r` Error, `~` resizable array buffer and a `V` view after it, `\` host object `i` or `e` (Blink's Blob or File of the IndexedDB, by the index of its blob entry) | unit where the value is skipped, counted in `Skipped`, an Error's cause walked; else `Error::Format` |
//! | any other host object, any other tag | `Error::Format` |
//!
//! The indices of a sparse array read as a seq ascend and are below its length, else
//! `Error::Format`; V8 writes them so, before the named properties.
//!
//! A `\0` is padding wherever a tag may stand. `?` (verify object count) and its varint are skipped.
//! The version of the header is read and not compared with a newest one: 15 and 16 differ from 14
//! only in tags that are not read here and in the width of numbers, which are varints. A version
//! below 14 is refused: it writes a view without flags, and below 13 strings in other places.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::fmt;

use serde::Deserialize;
use serde::de::{
    self, DeserializeSeed, Expected, IgnoredAny, IntoDeserializer, MapAccess, SeqAccess,
    Unexpected, Visitor,
};

use crate::varint;

/// A value with this many values around it, back references included, is `Error::Format`. A back
/// reference inside the object it refers to would otherwise recurse without end, and every level
/// takes stack, of which the main thread of a Windows process has 1 MB.
const MAX_DEPTH: u32 = 64;

/// How many values one payload may give beyond its length in bytes. Without back references a
/// payload holds fewer values than bytes; following them repeats their objects, and references to
/// references repeat in powers of two. A hole of a sparse array read as a seq counts as a value: its
/// length, up to 2^32 - 1, costs no bytes.
pub(crate) const EXTRA_VALUES: u64 = 1_000_000;

/// The longest bigint read, in bytes of magnitude. Turning one into decimal digits takes time in the
/// square of its length; Teams writes none.
const MAX_BIGINT_BYTES: u64 = 64;

/// Decodes one payload, which starts with its header `FF <version>`, as `T`, with the values that
/// the decoding skipped without reading them.
pub(crate) fn from_slice_skipping<'de, T: Deserialize<'de>>(
    payload: &'de [u8],
) -> Result<(T, Skipped), Error> {
    let header = match payload {
        [0xFF, version @ ..] => varint(version),
        _ => None,
    };
    let Some((version, length)) = header else {
        return Err(Error::Format("no header".to_owned()));
    };
    if version < 14 {
        return Err(Error::Format(format!(
            "version {version}, which is older than 14"
        )));
    }
    let objects = RefCell::new(Vec::new());
    let values = Cell::new(payload.len() as u64 + EXTRA_VALUES);
    let skipped = Cell::new(Skipped::default());
    let mut deserializer = Deserializer {
        input: payload,
        pos: 1 + length,
        objects: &objects,
        assigning: true,
        depth: 0,
        values: &values,
        skipped: &skipped,
    };
    let value = T::deserialize(&mut deserializer)?;
    if deserializer.peek().is_some() {
        return Err(deserializer.error("bytes after the value"));
    }
    Ok((value, skipped.get()))
}

/// As `from_slice_skipping`, without the values skipped.
#[cfg(test)]
pub(crate) fn from_slice<'de, T: Deserialize<'de>>(payload: &'de [u8]) -> Result<T, Error> {
    from_slice_skipping(payload).map(|(value, _)| value)
}

/// The values of a payload that its decoding skipped without reading them, by their tag: those
/// that have no JSON form and stand where nobody reads, an Error, a resizable array buffer, a Blob
/// or a File of Blink's. Each value counts once, however many back references reach it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Skipped {
    pub(crate) errors: u64,
    pub(crate) resizable_buffers: u64,
    pub(crate) blobs: u64,
    pub(crate) files: u64,
}

impl Skipped {
    /// The counts with their tags, as `--stats` names them.
    pub(crate) fn by_tag(&self) -> [(&'static str, u64); 4] {
        [
            ("the V8 tag r (Error)", self.errors),
            (
                "the V8 tag ~ (resizable array buffer)",
                self.resizable_buffers,
            ),
            ("the Blink tag i (Blob)", self.blobs),
            ("the Blink tag e (File)", self.files),
        ]
    }
}

impl std::ops::AddAssign for Skipped {
    fn add_assign(&mut self, other: Skipped) {
        self.errors += other.errors;
        self.resizable_buffers += other.resizable_buffers;
        self.blobs += other.blobs;
        self.files += other.files;
    }
}

/// Why a payload did not decode. Never holds a decoded string: the text reaches stderr, the plugin
/// log and `--stats`.
#[derive(Debug)]
pub(crate) enum Error {
    /// The bytes are not a value this decoder reads: an unknown tag, a length past the end, a count
    /// that does not match, a back reference to an unknown id, nesting of `MAX_DEPTH`.
    Format(String),
    /// The value is well formed but not of the shape the target type asks for.
    Shape(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Format(reason) => write!(f, "not a V8 value that is read: {reason}"),
            Error::Shape(reason) => write!(f, "a value of another shape: {reason}"),
        }
    }
}

impl std::error::Error for Error {}

/// What serde found, without the value it found: "string", never the string.
fn kind(unexpected: Unexpected) -> &'static str {
    match unexpected {
        Unexpected::Bool(_) => "a boolean",
        Unexpected::Unsigned(_) | Unexpected::Signed(_) => "an integer",
        Unexpected::Float(_) => "a floating point number",
        Unexpected::Char(_) | Unexpected::Str(_) => "a string",
        Unexpected::Bytes(_) => "bytes",
        Unexpected::Unit | Unexpected::Option => "null or undefined",
        Unexpected::Seq => "a sequence",
        Unexpected::Map => "a map",
        _ => "a value",
    }
}

impl de::Error for Error {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Error::Shape(msg.to_string())
    }

    /// serde's default text shows the unexpected value, a string's content included; only its kind
    /// is kept.
    fn invalid_type(unexpected: Unexpected, expected: &dyn Expected) -> Self {
        Error::Shape(format!("{} where {expected} is expected", kind(unexpected)))
    }

    /// As `invalid_type`.
    fn invalid_value(unexpected: Unexpected, expected: &dyn Expected) -> Self {
        Error::Shape(format!("{} that is not {expected}", kind(unexpected)))
    }

    /// The variant is a string of the value; only the variants of the target type are kept.
    fn unknown_variant(_variant: &str, expected: &'static [&'static str]) -> Self {
        Error::Shape(format!("a variant that is none of {expected:?}"))
    }

    /// The field is a key of the value; only the fields of the target type are kept.
    fn unknown_field(_field: &str, expected: &'static [&'static str]) -> Self {
        Error::Shape(format!("a field that is none of {expected:?}"))
    }
}

/// Where a value that has an object id began. Ids go to values in the order they begin: objects,
/// arrays, maps, sets, dates, regexps, errors, array buffers, their views, boxed primitives, host
/// objects; strings and numbers get none. A container, an error too, gets its id before its
/// contents.
#[derive(Clone, Copy)]
enum Begun {
    /// The offset of the value's tag. For an array buffer: the buffer alone, without a view that
    /// follows it.
    Value(usize),
    /// The offset of the tag of the array buffer, or of the reference to one, that the view follows.
    View(usize),
}

/// How `value` reads a value.
#[derive(Clone, Copy, PartialEq)]
enum Read {
    /// As it is: a sparse array is a seq.
    Any,
    /// As a map: a sparse array is its entries.
    Map,
    /// Skipped: a back reference is not followed, a sparse array is its entries.
    Skip,
}

struct Deserializer<'de, 'o> {
    input: &'de [u8],
    pos: usize,
    /// By object id.
    objects: &'o RefCell<Vec<Begun>>,
    /// False while a back reference reads its object again: those objects have their ids already.
    assigning: bool,
    depth: u32,
    /// How many more values may be read, back references followed included; one count for the
    /// payload, shared with the readers of its references.
    values: &'o Cell<u64>,
    /// The values skipped without reading them; one count for the payload, shared with the readers
    /// of its references.
    skipped: &'o Cell<Skipped>,
}

impl<'de> Deserializer<'de, '_> {
    fn error(&self, what: &str) -> Error {
        Error::Format(format!("{what}, at byte {}", self.pos))
    }

    /// The next tag after any padding and any `?` with its count, which V8 writes before a value
    /// and which tell nothing of it, left where it is; None at the end of the input. A `?` whose
    /// count does not end is left as the tag.
    fn peek(&mut self) -> Option<u8> {
        loop {
            while self.input.get(self.pos) == Some(&0) {
                self.pos += 1;
            }
            if self.input.get(self.pos) != Some(&b'?') {
                return self.input.get(self.pos).copied();
            }
            let (_, length) = varint(&self.input[self.pos + 1..])?;
            self.pos += 1 + length;
        }
    }

    /// The next tag after any padding.
    fn tag(&mut self) -> Result<u8, Error> {
        let tag = self
            .peek()
            .ok_or_else(|| self.error("the end where a value is expected"))?;
        self.pos += 1;
        Ok(tag)
    }

    /// A varint.
    fn number(&mut self) -> Result<u64, Error> {
        let (number, length) = varint(&self.input[self.pos..])
            .ok_or_else(|| self.error("a number that does not end"))?;
        self.pos += length;
        Ok(number)
    }

    fn take(&mut self, length: u64) -> Result<&'de [u8], Error> {
        let taken = usize::try_from(length)
            .ok()
            .and_then(|length| self.input.get(self.pos..self.pos.checked_add(length)?))
            .ok_or_else(|| self.error("a length past the end"))?;
        self.pos += taken.len();
        Ok(taken)
    }

    /// Eight bytes, little-endian: V8 writes doubles in the byte order of its host.
    fn double(&mut self) -> Result<f64, Error> {
        Ok(f64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    /// The string after `tag`: a varint length in bytes, then the bytes.
    fn string(&mut self, tag: u8) -> Result<Cow<'de, str>, Error> {
        let length = self.number()?;
        let bytes = self.take(length)?;
        match tag {
            b'"' => Ok(match std::str::from_utf8(bytes) {
                Ok(ascii) if bytes.is_ascii() => Cow::Borrowed(ascii),
                _ => Cow::Owned(bytes.iter().map(|byte| char::from(*byte)).collect()),
            }),
            b'c' => {
                let (units, odd) = bytes.as_chunks::<2>();
                if !odd.is_empty() {
                    return Err(self.error("a two-byte string of an odd length"));
                }
                let units = units.iter().map(|unit| u16::from_le_bytes(*unit));
                let text = char::decode_utf16(units)
                    .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER));
                Ok(Cow::Owned(text.collect()))
            }
            b'S' => Ok(String::from_utf8_lossy(bytes)),
            _ => Err(self.error("a tag that is not a string's")),
        }
    }

    /// A bigint: a bit field (bit 0 the sign, the rest the length in bytes), then the magnitude,
    /// little-endian. Read, it is the string of its decimal digits, and one longer than
    /// `MAX_BIGINT_BYTES` is `Error::Shape`; skipped (`follow` false), it is unit at any length.
    fn bigint<V: Visitor<'de>>(&mut self, visitor: V, follow: bool) -> Result<V::Value, Error> {
        let bits = self.number()?;
        let magnitude = self.take(bits >> 1)?;
        if !follow {
            return visitor.visit_unit();
        }
        if magnitude.len() as u64 > MAX_BIGINT_BYTES {
            return Err(Error::Shape(format!(
                "a bigint of more than {MAX_BIGINT_BYTES} bytes"
            )));
        }
        let mut magnitude = magnitude.to_vec();
        let mut digits = Vec::new();
        while let Some(top) = magnitude.iter().rposition(|byte| *byte != 0) {
            magnitude.truncate(top + 1);
            let mut rest = 0;
            for byte in magnitude.iter_mut().rev() {
                let number = rest * 256 + u32::from(*byte);
                *byte = (number / 10) as u8;
                rest = number % 10;
            }
            digits.push(char::from_digit(rest, 10).unwrap());
        }
        if digits.is_empty() {
            digits.push('0');
        } else if bits & 1 == 1 {
            digits.push('-');
        }
        visitor.visit_string(digits.iter().rev().collect())
    }

    /// Takes one from the count of values left.
    fn count(&self, what: &str) -> Result<(), Error> {
        let left = self.values.get().checked_sub(1);
        self.values.set(left.ok_or_else(|| self.error(what))?);
        Ok(())
    }

    /// Counts a value skipped without reading it in the count that `of` picks, unless a back
    /// reference reads it again.
    fn pass(&self, of: fn(&mut Skipped) -> &mut u64) {
        if self.assigning {
            let mut skipped = self.skipped.get();
            *of(&mut skipped) += 1;
            self.skipped.set(skipped);
        }
    }

    /// Records that the object with the next id began at `begun`, unless it has its id already.
    fn begin(&mut self, begun: Begun) {
        if self.assigning {
            self.objects.borrow_mut().push(begun);
        }
    }

    /// Reads the next value into `visitor`. A back reference is read again from where its object
    /// began unless `read` is `Skip`; a value that is skipped gets unit for it, so that a cycle
    /// nobody reads costs nothing.
    fn value<V: Visitor<'de>>(&mut self, visitor: V, read: Read) -> Result<V::Value, Error> {
        if self.depth >= MAX_DEPTH {
            return Err(self.error("values nested too deep"));
        }
        self.count("more values than its references may repeat")?;
        let follow = read != Read::Skip;
        let tag = self.tag()?;
        let at = self.pos - 1;
        match tag {
            b'_' | b'-' | b'0' => visitor.visit_unit(),
            b'T' => visitor.visit_bool(true),
            b'F' => visitor.visit_bool(false),
            b'I' => visitor.visit_i64(zigzag(self.number()?)),
            b'U' => visitor.visit_u64(self.number()?),
            b'N' => visitor.visit_f64(self.double()?),
            b'Z' => self.bigint(visitor, follow),
            b'"' | b'c' | b'S' => visit_text(self.string(tag)?, visitor),
            b'D' | b'n' => {
                self.begin(Begun::Value(at));
                visitor.visit_f64(self.double()?)
            }
            b'y' | b'x' => {
                self.begin(Begun::Value(at));
                visitor.visit_bool(tag == b'y')
            }
            b'z' => {
                self.begin(Begun::Value(at));
                self.bigint(visitor, follow)
            }
            b's' | b'R' => {
                self.begin(Begun::Value(at));
                let string = self.tag()?;
                let text = self.string(string)?;
                if tag == b'R' {
                    // The flags.
                    self.number()?;
                }
                visit_text(text, visitor)
            }
            b'a' if read == Read::Any => {
                self.begin(Begun::Value(at));
                self.sparse(visitor)
            }
            b'o' | b'a' | b';' => {
                self.begin(Begun::Value(at));
                let (end, length) = match tag {
                    b'o' => (b'{', None),
                    b'a' => (b'@', Some(self.number()?)),
                    _ => (b':', None),
                };
                self.depth += 1;
                let mut entries = Entries {
                    de: self,
                    end,
                    read: 0,
                };
                let value = visitor.visit_map(&mut entries)?;
                let read = entries.read;
                self.depth -= 1;
                if self.peek() != Some(end) {
                    return Err(Error::Shape("a map with entries left unread".to_owned()));
                }
                self.pos += 1;
                // A map states its keys and values, an object or an array its properties.
                let stated = self.number()?;
                let counted = if tag == b';' { 2 * read } else { read };
                if stated != counted || (length.is_some() && Some(self.number()?) != length) {
                    return Err(self.error("a count that its entries do not match"));
                }
                Ok(value)
            }
            b'A' => {
                self.begin(Begun::Value(at));
                let length = self.number()?;
                self.depth += 1;
                let mut elements = Elements {
                    de: self,
                    left: Some(length),
                    read: 0,
                };
                let value = visitor.visit_seq(&mut elements)?;
                let left = elements.left;
                self.depth -= 1;
                if left != Some(0) {
                    return Err(Error::Shape(
                        "an array with elements left unread".to_owned(),
                    ));
                }
                let mut properties = 0;
                while self.peek() != Some(b'$') {
                    IgnoredAny::deserialize(Key(&mut *self))?;
                    IgnoredAny::deserialize(&mut *self)?;
                    properties += 1;
                }
                self.pos += 1;
                if self.number()? != properties || self.number()? != length {
                    return Err(self.error("a count that its array does not match"));
                }
                Ok(value)
            }
            b'\'' => {
                self.begin(Begun::Value(at));
                self.depth += 1;
                let mut elements = Elements {
                    de: self,
                    left: None,
                    read: 0,
                };
                let value = visitor.visit_seq(&mut elements)?;
                let read = elements.read;
                self.depth -= 1;
                if self.peek() != Some(b',') {
                    return Err(Error::Shape("a set with elements left unread".to_owned()));
                }
                self.pos += 1;
                if self.number()? != read {
                    return Err(self.error("a count that its set does not match"));
                }
                Ok(value)
            }
            b'B' | b'~' if tag == b'B' || !follow => {
                self.begin(Begun::Value(at));
                if tag == b'~' {
                    self.pass(|skipped| &mut skipped.resizable_buffers);
                }
                let buffer = self.buffer(tag)?;
                self.view(at, buffer, visitor)
            }
            b'r' if !follow => {
                self.begin(Begun::Value(at));
                self.pass(|skipped| &mut skipped.errors);
                self.depth += 1;
                self.skip_error()?;
                self.depth -= 1;
                visitor.visit_unit()
            }
            b'\\' if !follow && matches!(self.input.get(self.pos), Some(b'i' | b'e')) => {
                self.begin(Begun::Value(at));
                if self.input[self.pos] == b'i' {
                    self.pass(|skipped| &mut skipped.blobs);
                } else {
                    self.pass(|skipped| &mut skipped.files);
                }
                self.pos += 1;
                self.number()?;
                visitor.visit_unit()
            }
            b'^' => {
                let begun = usize::try_from(self.number()?)
                    .ok()
                    .and_then(|id| self.objects.borrow().get(id).copied())
                    .ok_or_else(|| self.error("a reference to an object that has not begun"))?;
                let (Begun::Value(offset) | Begun::View(offset)) = begun;
                let mut again = Deserializer {
                    input: self.input,
                    pos: offset,
                    objects: self.objects,
                    assigning: false,
                    depth: self.depth + 1,
                    values: self.values,
                    skipped: self.skipped,
                };
                let referred = self.input[offset];
                match begun {
                    // A view may follow the reference, as it may follow the buffer itself.
                    Begun::Value(_) if referred == b'B' || (referred == b'~' && !follow) => {
                        again.pos += 1;
                        let buffer = again.buffer(referred)?;
                        self.view(at, buffer, visitor)
                    }
                    _ if follow => again.value(visitor, read),
                    _ => visitor.visit_unit(),
                }
            }
            _ => {
                self.pos = at;
                Err(self.error(&format!("the tag 0x{tag:02x}, which is not read")))
            }
        }
    }

    /// The bytes of an array buffer after its tag: its length, for `~` (resizable) its maximum length
    /// next, then the bytes.
    fn buffer(&mut self, tag: u8) -> Result<&'de [u8], Error> {
        let length = self.number()?;
        if tag == b'~' {
            self.number()?;
        }
        self.take(length)
    }

    /// The rest of an Error after its tag, skipped: varint tags up to `.`, each a prototype (`E`
    /// `R` `F` `S` `T` `U`), `m` and the message, `s` and the stack, or `c` and the cause.
    fn skip_error(&mut self) -> Result<(), Error> {
        loop {
            match u8::try_from(self.number()?) {
                Ok(b'.') => return Ok(()),
                Ok(b'E' | b'R' | b'F' | b'S' | b'T' | b'U') => {}
                Ok(b'm' | b's') => {
                    let tag = self.tag()?;
                    self.string(tag)?;
                }
                Ok(b'c') => {
                    IgnoredAny::deserialize(&mut *self)?;
                }
                _ => return Err(self.error("an Error with a tag that is not read")),
            }
        }
    }

    /// The rest of a sparse array after its tag, as a seq: its length, then its elements and named
    /// properties, keyed, up to `@`, the count of them and the length again.
    fn sparse<V: Visitor<'de>>(&mut self, visitor: V) -> Result<V::Value, Error> {
        let length = self.number()?;
        self.depth += 1;
        let mut elements = Sparse {
            de: self,
            length,
            next: 0,
            pending: None,
            read: 0,
        };
        let value = visitor.visit_seq(&mut elements)?;
        if elements.next != length {
            return Err(Error::Shape(
                "an array with elements left unread".to_owned(),
            ));
        }
        // The named properties left: an index among them is past the length, which `index` refuses.
        elements.index()?;
        let read = elements.read;
        self.depth -= 1;
        self.pos += 1;
        if self.number()? != read || self.number()? != length {
            return Err(self.error("a count that its array does not match"));
        }
        Ok(value)
    }

    /// Visits `buffer`, or the range of it that a view after it names: `V`, the kind of the view,
    /// the offset and the length of the range, flags. The view is an object of its own, which
    /// began at `at`, where its buffer or the reference to it stands.
    fn view<V: Visitor<'de>>(
        &mut self,
        at: usize,
        buffer: &'de [u8],
        visitor: V,
    ) -> Result<V::Value, Error> {
        if self.peek() != Some(b'V') {
            return visitor.visit_borrowed_bytes(buffer);
        }
        self.pos += 1;
        self.number()?;
        let (offset, length) = (self.number()?, self.number()?);
        self.number()?;
        self.begin(Begun::View(at));
        let range = usize::try_from(offset)
            .ok()
            .zip(usize::try_from(length).ok())
            .and_then(|(offset, length)| buffer.get(offset..offset.checked_add(length)?))
            .ok_or_else(|| self.error("a view past the end of its buffer"))?;
        visitor.visit_borrowed_bytes(range)
    }
}

/// An int32 as V8 writes it: the sign in the lowest bit.
fn zigzag(number: u64) -> i64 {
    (number >> 1) as i64 ^ -((number & 1) as i64)
}

fn visit_text<'de, V: Visitor<'de>>(text: Cow<'de, str>, visitor: V) -> Result<V::Value, Error> {
    match text {
        Cow::Borrowed(text) => visitor.visit_borrowed_str(text),
        Cow::Owned(text) => visitor.visit_string(text),
    }
}

impl<'de> de::Deserializer<'de> for &mut Deserializer<'de, '_> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.value(visitor, Read::Any)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.value(visitor, Read::Skip)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.value(visitor, Read::Map)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        match self.peek() {
            Some(b'_' | b'-' | b'0') => {
                self.pos += 1;
                visitor.visit_none()
            }
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    /// A string is the name of a unit variant; anything else reads as it is.
    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        match self.peek() {
            Some(tag @ (b'"' | b'c' | b'S')) => {
                self.pos += 1;
                let name = self.string(tag)?.into_owned();
                visitor.visit_enum(name.into_deserializer())
            }
            _ => self.value(visitor, Read::Any),
        }
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf unit
        unit_struct seq tuple tuple_struct struct identifier
    }
}

/// The entries of an object, a map or a sparse array, up to `end`.
struct Entries<'a, 'de, 'o> {
    de: &'a mut Deserializer<'de, 'o>,
    end: u8,
    /// Entries read, for the count after `end`.
    read: u64,
}

impl<'de> MapAccess<'de> for Entries<'_, 'de, '_> {
    type Error = Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Error> {
        if self.de.peek() == Some(self.end) {
            return Ok(None);
        }
        self.read += 1;
        seed.deserialize(Key(&mut *self.de)).map(Some)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, Error> {
        seed.deserialize(&mut *self.de)
    }
}

/// The elements of a sparse array, `length` of them, in the order of their indices.
struct Sparse<'a, 'de, 'o> {
    de: &'a mut Deserializer<'de, 'o>,
    length: u64,
    /// The index of the next element.
    next: u64,
    /// The index of the entry whose key is read and whose value is not.
    pending: Option<u64>,
    /// Entries read, for the count after `@`.
    read: u64,
}

impl Sparse<'_, '_, '_> {
    /// Reads keys up to the next one that is an index, skipping each named property with its
    /// value; None at `@`.
    fn index(&mut self) -> Result<Option<u64>, Error> {
        while self.de.peek() != Some(b'@') {
            self.read += 1;
            match de::Deserializer::deserialize_any(Key(&mut *self.de), Index)? {
                Some(index) if index >= self.next && index < self.length => return Ok(Some(index)),
                Some(_) => {
                    return Err(self
                        .de
                        .error("an index of a sparse array out of order or past its length"));
                }
                None => {
                    IgnoredAny::deserialize(&mut *self.de)?;
                }
            }
        }
        Ok(None)
    }
}

impl<'de> SeqAccess<'de> for Sparse<'_, 'de, '_> {
    type Error = Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        if self.next == self.length {
            return Ok(None);
        }
        if self.pending.is_none() {
            self.pending = self.index()?;
        }
        let index = self.next;
        self.next += 1;
        if self.pending == Some(index) {
            self.pending = None;
            return seed.deserialize(&mut *self.de).map(Some);
        }
        self.de
            .count("more holes than the count of values allows")?;
        seed.deserialize(IntoDeserializer::<Error>::into_deserializer(()))
            .map(Some)
    }
}

/// A property key as an array index: an integer below 2^32 - 1, as a number or as its decimal text
/// without a sign or leading zeros. None for a named property.
struct Index;

impl Visitor<'_> for Index {
    type Value = Option<u64>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a property key")
    }

    fn visit_str<E>(self, key: &str) -> Result<Option<u64>, E> {
        let index = key.parse::<u32>().ok().filter(|index| *index != u32::MAX);
        Ok(index
            .filter(|index| index.to_string() == key)
            .map(u64::from))
    }

    fn visit_f64<E>(self, _key: f64) -> Result<Option<u64>, E> {
        Ok(None)
    }
}

/// The elements of a dense array, `left` of them, or of a set, up to its end `,`.
struct Elements<'a, 'de, 'o> {
    de: &'a mut Deserializer<'de, 'o>,
    left: Option<u64>,
    read: u64,
}

impl<'de> SeqAccess<'de> for Elements<'_, 'de, '_> {
    type Error = Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        match &mut self.left {
            Some(0) => return Ok(None),
            Some(left) => *left -= 1,
            None if self.de.peek() == Some(b',') => return Ok(None),
            None => {}
        }
        self.read += 1;
        seed.deserialize(&mut *self.de).map(Some)
    }
}

/// A property key: an `I`, a `U` or an integral `N` as its decimal text, so that a key reads as
/// JavaScript sees it; any other value as it is.
struct Key<'a, 'de, 'o>(&'a mut Deserializer<'de, 'o>);

impl<'de> de::Deserializer<'de> for Key<'_, 'de, '_> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        let de = self.0;
        let integer = match de.peek() {
            Some(b'I') => {
                de.pos += 1;
                zigzag(de.number()?)
            }
            Some(b'U') => {
                de.pos += 1;
                de.number()? as i64
            }
            // Below 2^53 every integer is a double of its own.
            Some(b'N') => {
                de.pos += 1;
                let number = de.double()?;
                if number.fract() != 0.0 || number.abs() >= 9_007_199_254_740_992.0 {
                    return visitor.visit_f64(number);
                }
                number as i64
            }
            _ => return de.value(visitor, Read::Any),
        };
        visitor.visit_string(integer.to_string())
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        self.0.value(visitor, Read::Skip)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    /// A string is the name of a unit variant; anything else reads as a key.
    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        match self.0.peek() {
            Some(b'"' | b'c' | b'S') => self.0.deserialize_enum(name, variants, visitor),
            _ => self.deserialize_any(visitor),
        }
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option
        unit unit_struct seq tuple tuple_struct map struct identifier
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use serde_json::{Value, json};

    use super::*;

    /// One value that `tests/golden/v8-vectors.mjs` wrote with Node, and what it states about it.
    #[derive(Deserialize)]
    pub(crate) struct Vector {
        name: String,
        reads: String,
        hex: String,
        pub(crate) expect: Value,
        #[serde(default)]
        bytes: BTreeMap<String, Vec<u8>>,
    }

    impl Vector {
        pub(crate) fn payload(&self) -> Vec<u8> {
            (0..self.hex.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&self.hex[at..at + 2], 16).unwrap())
                .collect()
        }
    }

    fn vectors() -> Vec<Vector> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/v8-vectors.json");
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    pub(crate) fn vector(name: &str) -> Vector {
        vectors()
            .into_iter()
            .find(|vector| vector.name == name)
            .unwrap()
    }

    /// Every number as a double: JSON does not tell 4294967296 from 4294967296.0, V8 does.
    fn doubles(value: Value) -> Value {
        match value {
            Value::Number(number) => json!(number.as_f64()),
            Value::Array(list) => list.into_iter().map(doubles).collect(),
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .map(|(key, value)| (key, doubles(value)))
                    .collect(),
            ),
            other => other,
        }
    }

    /// The bytes of an array buffer or of a view of one.
    #[derive(Debug, PartialEq)]
    struct Bytes(Vec<u8>);

    impl<'de> Deserialize<'de> for Bytes {
        fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Bytes, D::Error> {
            struct Borrowed;
            impl Visitor<'_> for Borrowed {
                type Value = Bytes;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("bytes")
                }

                fn visit_bytes<E>(self, bytes: &[u8]) -> Result<Bytes, E> {
                    Ok(Bytes(bytes.to_vec()))
                }
            }
            deserializer.deserialize_bytes(Borrowed)
        }
    }

    /// A payload with the header of version `version`.
    fn written(version: u8, value: &[u8]) -> Vec<u8> {
        [&[0xFF, version], value].concat()
    }

    #[test]
    fn a_value_decodes_to_what_its_generator_states() {
        let vectors: Vec<Vector> = vectors()
            .into_iter()
            .filter(|vector| vector.reads == "value")
            .collect();
        assert_eq!(vectors.len(), 14);
        for vector in vectors {
            let value: Value = from_slice(&vector.payload())
                .unwrap_or_else(|error| panic!("{}: {error}", vector.name));
            assert_eq!(doubles(value), doubles(vector.expect), "{}", vector.name);
        }
    }

    #[test]
    fn a_number_is_what_the_target_type_asks_for() {
        #[derive(Deserialize, Debug, PartialEq)]
        struct Scalars {
            int: u8,
            negative: i32,
            zero: u64,
            double: f32,
            wide: f64,
            yes: bool,
            nothing: Option<String>,
            missing: Option<bool>,
            absent: Option<u8>,
        }
        let scalars: Scalars = from_slice(&vector("scalars").payload()).unwrap();
        let expected = Scalars {
            int: 42,
            negative: -7,
            zero: 0,
            double: 1.5,
            wide: 4294967296.0,
            yes: true,
            nothing: None,
            missing: None,
            absent: None,
        };
        assert_eq!(scalars, expected);
    }

    #[test]
    fn a_view_has_an_object_id_after_its_buffers() {
        #[derive(Deserialize)]
        struct Views {
            bytes: Bytes,
            whole: Option<Bytes>,
            other: Option<Bytes>,
            again: Option<Bytes>,
            first: Value,
            second: Value,
        }
        let vectors: Vec<Vector> = vectors()
            .into_iter()
            .filter(|vector| vector.reads == "views")
            .collect();
        assert_eq!(vectors.len(), 3);
        for vector in vectors {
            let views: Views = from_slice(&vector.payload())
                .unwrap_or_else(|error| panic!("{}: {error}", vector.name));
            let read: BTreeMap<String, Vec<u8>> = [
                ("whole", views.whole),
                ("other", views.other),
                ("again", views.again),
            ]
            .into_iter()
            .chain([("bytes", Some(views.bytes))])
            .filter_map(|(field, bytes)| Some((field.to_owned(), bytes?.0)))
            .collect();
            assert_eq!(read, vector.bytes, "{}", vector.name);
            assert_eq!(
                json!({ "first": views.first, "second": views.second }),
                vector.expect,
                "{}",
                vector.name
            );
        }
    }

    #[test]
    fn a_reference_in_a_field_nobody_reads_is_not_followed() {
        #[derive(Deserialize)]
        struct Kept {
            keep: String,
        }
        let cycle = vector("cycle");
        assert_eq!(cycle.reads, "keep");
        let kept: Kept = from_slice(&cycle.payload()).unwrap();
        assert_eq!(json!({ "keep": kept.keep }), cycle.expect);
    }

    #[test]
    fn an_error_and_a_resizable_buffer_in_fields_nobody_reads_are_skipped_with_their_ids() {
        #[derive(Deserialize)]
        struct Kept {
            keep: Value,
        }
        let vector = vector("error and resizable buffer");
        assert_eq!(vector.reads, "keep");
        let (kept, skipped): (Kept, _) = from_slice_skipping(&vector.payload())
            .unwrap_or_else(|error| panic!("{}: {error}", vector.name));
        assert_eq!(json!({ "keep": kept.keep }), vector.expect);
        // Two Errors and a buffer; the view of the buffer refers to it.
        let expected = Skipped {
            errors: 2,
            resizable_buffers: 1,
            ..Skipped::default()
        };
        assert_eq!(skipped, expected);
        // Read where a value is asked for, an Error is not a value this decoder reads.
        let read = from_slice::<Value>(&vector.payload());
        assert!(matches!(read, Err(Error::Format(_))), "{read:?}");
        // Nor is a resizable buffer, also by a reference from a field that is read:
        // `{a: <~>, keep: ^1}`.
        let referred = written(15, b"o\"\x01a~\x01\x02\x07\"\x04keep^\x01{\x02");
        assert!(matches!(
            from_slice::<Kept>(&referred),
            Err(Error::Format(_))
        ));
        // Skipped, an Error with a tag V8 does not write, or with a message that is no string.
        for error in [&b"rX."[..], b"rmI\x02."] {
            let skipped = from_slice::<IgnoredAny>(&written(15, error));
            assert!(matches!(skipped, Err(Error::Format(_))), "{skipped:?}");
        }
    }

    #[test]
    fn a_blob_or_a_file_of_blink_in_a_field_nobody_reads_is_skipped_with_its_id() {
        #[derive(Deserialize, Debug)]
        struct Kept {
            again: Value,
        }
        // `{blob: <Blob 5>, file: <File 7>, keep: {a: 1}, again: ^3}`: Blink writes a Blob or a File
        // of the IndexedDB as a host object, `\`, then `i` or `e` and the index of its blob entry.
        let value =
            b"o\"\x04blob\\i\x05\"\x04file\\e\x07\"\x04keepo\"\x01aI\x02{\x01\"\x05again^\x03{\x04";
        let (kept, skipped): (Kept, _) = from_slice_skipping(&written(15, value)).unwrap();
        assert_eq!(kept.again, json!({ "a": 1 }));
        let expected = Skipped {
            blobs: 1,
            files: 1,
            ..Skipped::default()
        };
        assert_eq!(skipped, expected);
        // Read, or skipped with a tag of Blink's that is not read, it is not a value.
        let read = from_slice::<Value>(&written(15, value));
        assert!(matches!(read, Err(Error::Format(_))), "{read:?}");
        let other = from_slice::<Kept>(&written(15, b"o\"\x04blob\\b\x05\"\x05againT{\x02"));
        assert!(matches!(other, Err(Error::Format(_))), "{other:?}");
    }

    #[test]
    fn a_value_left_unread_counts_once_whatever_reads_its_object_again() {
        #[derive(Deserialize)]
        struct Inner {}
        #[derive(Deserialize)]
        struct Twice {
            a: Inner,
            b: Inner,
        }
        // `{a: {e: <Error "x">}, b: ^1}`: the reference reads the object of `a` again, and skips
        // its Error again.
        let value = b"o\"\x01ao\"\x01erm\"\x01x.{\x01\"\x01b^\x01{\x02";
        let (
            Twice {
                a: Inner {},
                b: Inner {},
            },
            skipped,
        ) = from_slice_skipping(&written(15, value)).unwrap();
        let expected = Skipped {
            errors: 1,
            ..Skipped::default()
        };
        assert_eq!(skipped, expected);
    }

    /// A varint, as V8 writes lengths.
    pub(crate) fn varint_of(mut number: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        loop {
            let low = (number & 0x7f) as u8;
            number >>= 7;
            if number == 0 {
                bytes.push(low);
                return bytes;
            }
            bytes.push(low | 0x80);
        }
    }

    /// A positive bigint of `length` bytes of magnitude, each 0x01.
    fn bigint_of(length: u64) -> Vec<u8> {
        [
            b"Z".to_vec(),
            varint_of(length << 1),
            vec![1; length as usize],
        ]
        .concat()
    }

    #[test]
    fn a_bigint_is_read_up_to_its_length_limit() {
        // 2^64 + 1: nine bytes, 1 then seven zeros then 1, low byte first.
        let small: Value =
            from_slice(&written(15, b"Z\x12\x01\x00\x00\x00\x00\x00\x00\x00\x01")).unwrap();
        assert_eq!(small, json!("18446744073709551617"));
        from_slice::<Value>(&written(15, &bigint_of(MAX_BIGINT_BYTES))).unwrap();
        let long = from_slice::<Value>(&written(15, &bigint_of(MAX_BIGINT_BYTES + 1)));
        assert!(matches!(long, Err(Error::Shape(_))), "{long:?}");
    }

    #[test]
    fn a_bigint_in_a_field_nobody_reads_is_skipped_at_any_length() {
        #[derive(Deserialize)]
        struct Kept {
            keep: String,
        }
        // `{keep: "x", big: <a bigint of 1 MiB>}`.
        let value = [
            b"o\"\x04keep\"\x01x\"\x03big".to_vec(),
            bigint_of(1 << 20),
            b"{\x02".to_vec(),
        ]
        .concat();
        let kept: Kept = from_slice(&written(15, &value)).unwrap();
        assert_eq!(kept.keep, "x");
    }

    #[test]
    fn a_reference_into_its_own_object_ends_at_the_depth_limit() {
        let read = from_slice::<Value>(&vector("cycle").payload());
        assert!(matches!(read, Err(Error::Format(_))), "{read:?}");
    }

    #[test]
    fn nesting_is_read_up_to_the_depth_limit() {
        let nested = |depth: usize| {
            let value = [
                b"A\x01".repeat(depth),
                b"I\x02".to_vec(),
                b"$\x00\x01".repeat(depth),
            ]
            .concat();
            written(15, &value)
        };
        from_slice::<IgnoredAny>(&nested(MAX_DEPTH as usize - 1)).unwrap();
        let read = from_slice::<IgnoredAny>(&nested(MAX_DEPTH as usize));
        assert!(matches!(read, Err(Error::Format(_))), "{read:?}");
    }

    #[test]
    fn the_deepest_value_reads_within_the_stack_of_a_windows_main_thread() {
        // A Windows main thread has 1 MB of stack; 768 KB leaves the rest to the callers.
        let read = std::thread::Builder::new()
            .stack_size(768 << 10)
            .spawn(|| {
                let deepest = [
                    b"o\"\x01k".to_vec(),
                    b"A\x01".repeat(MAX_DEPTH as usize - 2),
                    b"I\x02".to_vec(),
                    b"$\x00\x01".repeat(MAX_DEPTH as usize - 2),
                    b"{\x01".to_vec(),
                ]
                .concat();
                let payload = written(15, &deepest);
                from_slice::<IgnoredAny>(&payload).unwrap();
                from_slice::<Value>(&payload).unwrap();
                from_slice::<BTreeMap<String, IgnoredAny>>(&payload).unwrap();
            })
            .unwrap()
            .join();
        assert!(read.is_ok());
    }

    #[test]
    fn any_number_of_verify_counts_before_a_value_reads_in_little_stack() {
        // `?` and its count stand before a value that follows; 20,000 of them are 40 KB.
        let read = std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn(|| {
                let counted = [b"?\x01".repeat(20_000), b"T".to_vec()].concat();
                from_slice::<bool>(&written(15, &counted))
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(read.unwrap());
    }

    /// `[L1, ^L1]`, where `L(i)` is `{a: L(i+1), b: ^L(i+1)}` and `L(levels)` is `{}`: each level
    /// refers twice to the next, so that following the references reads 2^levels objects.
    fn doubling(levels: u8) -> Vec<u8> {
        let mut value = b"A\x02".to_vec();
        for _ in 1..levels {
            value.extend(b"o\"\x01a");
        }
        value.extend(b"o{\x00");
        for i in (1..levels).rev() {
            // The array is object 0 and `L(i)` is object `i`.
            value.extend([b'"', 1, b'b', b'^', i + 1, b'{', 2]);
        }
        value.extend(b"^\x01$\x00\x02");
        written(15, &value)
    }

    #[test]
    fn references_that_double_at_every_level_end_at_a_count_of_values() {
        let few = from_slice::<Value>(&doubling(8)).unwrap();
        assert_eq!(few[0]["b"], few[0]["a"], "a reference reads as its object");
        let many = from_slice::<Value>(&doubling(22)).map(|_| "a value");
        assert!(matches!(many, Err(Error::Format(_))), "{many:?}");
        // Skipped, a reference is not followed, so the same value costs its bytes.
        from_slice::<IgnoredAny>(&doubling(60)).unwrap();
    }

    #[test]
    fn a_one_byte_string_is_latin_1() {
        // `"`: one byte a character, 0xE9 is é. The vectors of Node hold ASCII ones only.
        let latin: String = from_slice(&written(15, b"\"\x04caf\xe9")).unwrap();
        assert_eq!(latin, "café");
    }

    #[test]
    fn the_tags_node_does_not_write_are_read_as_v8_states_them() {
        // A dense array of three with a hole: `A`, its length, 1, `-`, 3, `$`, no properties, 3.
        let holes: Vec<Option<i64>> =
            from_slice(&written(15, b"A\x03I\x02-I\x06$\x00\x03")).unwrap();
        assert_eq!(holes, [Some(1), None, Some(3)]);
        // `?` and its count are skipped, as is padding; `U` is a varint: 0x80 0x01 is 128.
        let unsigned: u64 = from_slice(&written(15, b"\x00?\x05\x00U\x80\x01\x00")).unwrap();
        assert_eq!(unsigned, 128);
        // `S` is UTF-8.
        let text: String = from_slice(&written(15, b"S\x06\xea\xb9\x80 ok")).unwrap();
        assert_eq!(text, "김 ok");
    }

    #[test]
    fn a_sparse_array_reads_as_a_sequence_of_its_length_unless_a_map_is_asked_for() {
        let sparse = vector("sparse array").payload();
        let elements: Vec<Option<String>> = from_slice(&sparse).unwrap();
        let (y, x) = (Some("y".to_owned()), Some("x".to_owned()));
        assert_eq!(elements, [None, None, y, None, None, x]);
        // A hole is unit where no `Option` is asked for.
        let strings = from_slice::<Vec<String>>(&sparse);
        assert!(matches!(strings, Err(Error::Shape(_))), "{strings:?}");
        let entries: BTreeMap<String, String> = from_slice(&sparse).unwrap();
        let entry = |index: &str, text: &str| (index.to_owned(), text.to_owned());
        assert_eq!(entries, BTreeMap::from([entry("2", "y"), entry("5", "x")]));
        // A named property is dropped, as from a dense array.
        let named: Vec<Option<String>> =
            from_slice(&vector("sparse array with a named property").payload()).unwrap();
        assert_eq!(named, [Some("a".to_owned()), None, Some("c".to_owned())]);
    }

    #[test]
    fn the_holes_of_a_sparse_array_count_as_values() {
        // `a`, the length 2^32 - 2, no entries, `@`, no properties, the length.
        let length = varint_of(u64::from(u32::MAX) - 1);
        let empty = written(15, &[&b"a"[..], &length, b"@\x00", &length].concat());
        let read = from_slice::<Value>(&empty).map(|_| "a value");
        assert!(matches!(read, Err(Error::Format(_))), "{read:?}");
        // Skipped or read as a map, it is its entries: none.
        from_slice::<IgnoredAny>(&empty).unwrap();
        let entries: BTreeMap<String, Value> = from_slice(&empty).unwrap();
        assert!(entries.is_empty());
    }

    #[test]
    fn indices_of_a_sparse_array_that_do_not_ascend_below_its_length_are_a_format_error() {
        for value in [
            // Index 2, then index 0.
            &b"a\x03I\x04\"\x01cI\x00\"\x01a@\x02\x03"[..],
            // Index 3 of an array of 3.
            b"a\x03I\x06\"\x01d@\x01\x03",
        ] {
            let read = from_slice::<Vec<Option<String>>>(&written(15, value));
            assert!(matches!(read, Err(Error::Format(_))), "{value:?}: {read:?}");
        }
    }

    #[test]
    fn a_header_of_a_newer_version_is_read() {
        // Edge writes version 16 where Node 22 writes 15.
        let value: Value = from_slice(&written(16, b"o\"\x01aI\x02{\x01")).unwrap();
        assert_eq!(value, json!({ "a": 1 }));
        let value: Value = from_slice(&written(40, b"T")).unwrap();
        assert_eq!(value, json!(true));
    }

    #[test]
    fn bytes_that_are_not_one_value_are_a_format_error() {
        for payload in [
            &b""[..],
            b"o\"\x01aI\x02{\x01",
            b"\xff",
            b"\xff\x0c\"\x01a",
            b"\xff\x0dT",
            b"\xff\x0f",
            b"\xff\x0fTT",
            b"\xff\x0f^\x00",
            b"\xff\x0fo\"\x01aI\x02{\x02",
            b"\xff\x0fA\x02I\x02I\x04$\x00\x03",
            b"\xff\x0fc\x03a\x00b",
            b"\xff\x0fB\x02\x01\x02VB\x01\x02\x00",
        ] {
            let read = from_slice::<Value>(payload);
            assert!(
                matches!(read, Err(Error::Format(_))),
                "{payload:?}: {read:?}"
            );
        }
    }

    #[test]
    fn a_newtype_reads_as_the_value_it_wraps() {
        #[derive(Deserialize, Debug, PartialEq)]
        struct Label(String);
        #[derive(Deserialize)]
        struct Strings {
            ascii: Label,
            latin: Option<Label>,
        }
        let strings: Strings = from_slice(&vector("one-byte strings").payload()).unwrap();
        assert_eq!(strings.ascii, Label("plain text".to_owned()));
        assert_eq!(strings.latin, Some(Label("café à la crème".to_owned())));

        #[derive(Deserialize, Debug, PartialEq, Eq, PartialOrd, Ord)]
        struct Index(String);
        let sparse: BTreeMap<Index, Label> = from_slice(&vector("sparse array").payload()).unwrap();
        let entry = |index: &str, label: &str| (Index(index.to_owned()), Label(label.to_owned()));
        assert_eq!(sparse, BTreeMap::from([entry("2", "y"), entry("5", "x")]));
    }

    #[test]
    fn an_enum_reads_its_unit_variants_from_strings() {
        #[derive(Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
        enum Kind {
            Chat,
            Meeting,
        }
        #[derive(Debug, Deserialize, PartialEq)]
        struct Typed {
            kind: Kind,
        }
        let kind: Kind = from_slice(&written(15, b"\"\x07Meeting")).unwrap();
        assert_eq!(kind, Kind::Meeting);
        // `{kind: "Chat"}`, and the key of a map read as an enum.
        let typed: Typed = from_slice(&written(15, b"o\"\x04kind\"\x04Chat{\x01")).unwrap();
        assert_eq!(typed, Typed { kind: Kind::Chat });
        let keyed: BTreeMap<Kind, i64> =
            from_slice(&written(15, b"o\"\x04ChatI\x02{\x01")).unwrap();
        assert_eq!(keyed, BTreeMap::from([(Kind::Chat, 1)]));
        let other = from_slice::<Kind>(&written(15, b"\"\x05Space"));
        assert!(matches!(other, Err(Error::Shape(_))), "{other:?}");
    }

    #[test]
    fn a_format_error_holds_nothing_of_the_value() {
        let strings = vector("one-byte strings").payload();
        let cut = strings
            .windows(5)
            .position(|window| window == b"plain")
            .unwrap()
            + 7;
        let host = vector("host object");
        assert_eq!(host.reads, "nothing");
        for payload in [&strings[..cut], &host.payload()] {
            let Err(error @ Error::Format(_)) = from_slice::<Value>(payload) else {
                panic!("read");
            };
            let text = format!("{error} {error:?}");
            assert!(
                !text.contains("plain") && !text.contains("nobody"),
                "{text}"
            );
        }
    }

    #[test]
    fn a_shape_error_holds_nothing_of_the_value() {
        #[derive(Deserialize, Debug)]
        struct Number {
            #[serde(rename = "ascii")]
            _ascii: u32,
        }
        #[derive(Deserialize, Debug)]
        struct Small {
            #[serde(rename = "ascii")]
            _ascii: char,
        }
        #[derive(Deserialize, Debug)]
        #[serde(deny_unknown_fields)]
        struct Closed {
            #[serde(rename = "empty")]
            _empty: String,
        }
        #[derive(Deserialize, Debug)]
        #[serde(tag = "ascii")]
        enum Tagged {
            Other,
        }
        let strings = vector("one-byte strings").payload();
        let errors = [
            from_slice::<Number>(&strings).unwrap_err(),
            from_slice::<Small>(&strings).unwrap_err(),
            from_slice::<Closed>(&strings).unwrap_err(),
            from_slice::<Tagged>(&strings).unwrap_err(),
        ];
        for error in errors {
            assert!(matches!(error, Error::Shape(_)), "{error:?}");
            let text = format!("{error} {error:?}");
            for part in ["plain", "text", "caf", "latin"] {
                assert!(!text.contains(part), "{text}");
            }
        }
    }
}

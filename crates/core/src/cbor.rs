//! The only CBOR codec used on the wire: RFC 8949 section 4.2.1 core deterministic encoding, with
//! the narrower value rules of `spec/PROTOCOL.md` section 3.
//!
//! The decoder is strict. It accepts exactly the bytes [`encode`] would produce, so
//! `encode(decode(b)) == b` for every accepted `b`. That property is what lets two devices compare
//! encoded operations as bytes, and it is why this is written here instead of taken from a
//! general-purpose crate that also accepts longer forms.

use std::collections::BTreeMap;
use std::fmt;

/// Largest magnitude of an integer on the wire, 2^53 - 1.
pub const MAX_SAFE_INT: i64 = (1 << 53) - 1;
/// Deepest nesting of arrays and maps the decoder follows.
pub const MAX_DEPTH: usize = 32;

/// A value that can appear on the wire.
///
/// Build floats with [`Value::number`]; a `Float` holding an integral or non-finite number does
/// not encode.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Value>),
    /// Keys are text. Order on the wire is bytewise over the *encoded* keys.
    Map(BTreeMap<String, Value>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The number is not finite, or is integral and outside the safe range.
    UnsupportedNumber,
    /// Input ended inside an item.
    Truncated,
    /// Bytes follow the top-level item.
    TrailingBytes,
    /// A valid CBOR item that is not in the deterministic form.
    NotCanonical,
    /// Map keys repeat.
    DuplicateKey,
    /// Text is not valid UTF-8.
    InvalidUtf8,
    /// Tags, undefined, indefinite lengths, non-text keys and unassigned simple values.
    UnsupportedItem,
    /// Nesting exceeds [`MAX_DEPTH`].
    TooDeep,
    /// Well-formed, but not the structure the caller expected.
    Shape(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::UnsupportedNumber => f.write_str("number is not finite or not a safe integer"),
            Error::Truncated => f.write_str("input ended inside an item"),
            Error::TrailingBytes => f.write_str("bytes follow the top-level item"),
            Error::NotCanonical => f.write_str("encoding is not in deterministic form"),
            Error::DuplicateKey => f.write_str("duplicate map key"),
            Error::InvalidUtf8 => f.write_str("text is not valid UTF-8"),
            Error::UnsupportedItem => f.write_str("item type is not used by the protocol"),
            Error::TooDeep => f.write_str("nesting is too deep"),
            Error::Shape(what) => write!(f, "unexpected structure: {what}"),
        }
    }
}

impl std::error::Error for Error {}

impl Value {
    /// Normalizes a number: integral values (including negative zero) become integers.
    pub fn number(n: f64) -> Result<Value, Error> {
        if !n.is_finite() {
            return Err(Error::UnsupportedNumber);
        }
        if n.fract() == 0.0 {
            if n.abs() > MAX_SAFE_INT as f64 {
                return Err(Error::UnsupportedNumber);
            }
            return Ok(Value::Int(n as i64));
        }
        Ok(Value::Float(n))
    }

    pub fn text(s: impl Into<String>) -> Value {
        Value::Text(s.into())
    }

    pub fn bytes(b: impl Into<Vec<u8>>) -> Value {
        Value::Bytes(b.into())
    }

    /// An unsigned number, or an error above 2^53 - 1.
    pub fn uint(n: u64) -> Result<Value, Error> {
        i64::try_from(n)
            .ok()
            .filter(|n| *n <= MAX_SAFE_INT)
            .map(Value::Int)
            .ok_or(Error::UnsupportedNumber)
    }

    pub fn as_uint(&self) -> Result<u64, Error> {
        match self {
            Value::Int(n) if *n >= 0 => Ok(*n as u64),
            _ => Err(Error::Shape("expected an unsigned integer")),
        }
    }

    pub fn as_text(&self) -> Result<&str, Error> {
        match self {
            Value::Text(s) => Ok(s),
            _ => Err(Error::Shape("expected text")),
        }
    }

    pub fn as_array(&self) -> Result<&[Value], Error> {
        match self {
            Value::Array(a) => Ok(a),
            _ => Err(Error::Shape("expected an array")),
        }
    }

    pub fn as_fixed<const N: usize>(&self) -> Result<[u8; N], Error> {
        match self {
            Value::Bytes(b) => b
                .as_slice()
                .try_into()
                .map_err(|_| Error::Shape("byte string has the wrong length")),
            _ => Err(Error::Shape("expected a byte string")),
        }
    }
}

/// Encodes a value in deterministic form.
pub fn encode(value: &Value) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    write(value, &mut out, 0)?;
    Ok(out)
}

fn head(major: u8, n: u64, out: &mut Vec<u8>) {
    let m = major << 5;
    match n {
        0..=23 => out.push(m | n as u8),
        24..=0xff => out.extend_from_slice(&[m | 24, n as u8]),
        0x100..=0xffff => {
            out.push(m | 25);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            out.push(m | 26);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
        _ => {
            out.push(m | 27);
            out.extend_from_slice(&n.to_be_bytes());
        }
    }
}

fn write(value: &Value, out: &mut Vec<u8>, depth: usize) -> Result<(), Error> {
    if depth > MAX_DEPTH {
        return Err(Error::TooDeep);
    }
    match value {
        Value::Null => out.push(0xf6),
        Value::Bool(b) => out.push(0xf4 + u8::from(*b)),
        Value::Int(n) => {
            if n.unsigned_abs() > MAX_SAFE_INT as u64 {
                return Err(Error::UnsupportedNumber);
            }
            if *n >= 0 {
                head(0, *n as u64, out);
            } else {
                head(1, (-1 - *n) as u64, out);
            }
        }
        Value::Float(n) => {
            if !n.is_finite() || n.fract() == 0.0 {
                return Err(Error::UnsupportedNumber);
            }
            write_float(*n, out);
        }
        Value::Bytes(b) => {
            head(2, b.len() as u64, out);
            out.extend_from_slice(b);
        }
        Value::Text(s) => {
            head(3, s.len() as u64, out);
            out.extend_from_slice(s.as_bytes());
        }
        Value::Array(items) => {
            head(4, items.len() as u64, out);
            for item in items {
                write(item, out, depth + 1)?;
            }
        }
        Value::Map(map) => {
            head(5, map.len() as u64, out);
            // The length is part of the encoded key, so shorter keys come first.
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then_with(|| a.0.cmp(b.0)));
            for (key, item) in entries {
                head(3, key.len() as u64, out);
                out.extend_from_slice(key.as_bytes());
                write(item, out, depth + 1)?;
            }
        }
    }
    Ok(())
}

fn write_float(n: f64, out: &mut Vec<u8>) {
    let single = n as f32;
    if f64::from(single) != n {
        out.push(0xfb);
        out.extend_from_slice(&n.to_be_bytes());
    } else if let Some(half) = f32_to_f16_exact(single) {
        out.push(0xf9);
        out.extend_from_slice(&half.to_be_bytes());
    } else {
        out.push(0xfa);
        out.extend_from_slice(&single.to_be_bytes());
    }
}

/// Binary16 bits when the conversion loses nothing. `n` is finite.
fn f32_to_f16_exact(n: f32) -> Option<u16> {
    let bits = n.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exponent = ((bits >> 23) & 0xff) as i32 - 127;
    let mantissa = bits & 0x7f_ffff;
    if n == 0.0 {
        return Some(sign);
    }
    if (-14..=15).contains(&exponent) {
        return (mantissa & 0x1fff == 0)
            .then(|| sign | (((exponent + 15) as u16) << 10) | (mantissa >> 13) as u16);
    }
    if (-24..=-15).contains(&exponent) {
        // Subnormal half: the implicit bit becomes explicit and shifts right.
        let full = mantissa | 0x80_0000;
        let shift = (-exponent - 1) as u32;
        return (full & ((1 << shift) - 1) == 0).then(|| sign | (full >> shift) as u16);
    }
    None
}

fn f16_to_f64(half: u16) -> f64 {
    let sign = if half & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((half >> 10) & 0x1f);
    let mantissa = f64::from(half & 0x3ff);
    match exponent {
        0 => sign * mantissa * 2f64.powi(-24),
        31 if mantissa == 0.0 => sign * f64::INFINITY,
        31 => f64::NAN,
        _ => sign * (1.0 + mantissa / 1024.0) * 2f64.powi(exponent - 15),
    }
}

/// Decodes one item and rejects anything that is not in deterministic form.
pub fn decode(bytes: &[u8]) -> Result<Value, Error> {
    let mut reader = Reader { bytes, at: 0 };
    let value = reader.item(0)?;
    if reader.at != bytes.len() {
        return Err(Error::TrailingBytes);
    }
    Ok(value)
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.at.checked_add(n).ok_or(Error::Truncated)?;
        let slice = self.bytes.get(self.at..end).ok_or(Error::Truncated)?;
        self.at = end;
        Ok(slice)
    }

    fn be(&mut self, n: usize) -> Result<u64, Error> {
        Ok(self
            .take(n)?
            .iter()
            .fold(0, |acc, b| (acc << 8) | u64::from(*b)))
    }

    fn argument(&mut self, info: u8) -> Result<u64, Error> {
        let (n, smallest) = match info {
            0..=23 => return Ok(u64::from(info)),
            24 => (self.be(1)?, 24),
            25 => (self.be(2)?, 0x100),
            26 => (self.be(4)?, 0x1_0000),
            27 => (self.be(8)?, 0x1_0000_0000),
            _ => return Err(Error::UnsupportedItem),
        };
        if n < smallest {
            return Err(Error::NotCanonical);
        }
        Ok(n)
    }

    fn length(&mut self, info: u8) -> Result<usize, Error> {
        usize::try_from(self.argument(info)?).map_err(|_| Error::Truncated)
    }

    fn string(&mut self, info: u8) -> Result<String, Error> {
        let n = self.length(info)?;
        let raw = self.take(n)?;
        std::str::from_utf8(raw)
            .map(str::to_owned)
            .map_err(|_| Error::InvalidUtf8)
    }

    fn item(&mut self, depth: usize) -> Result<Value, Error> {
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        let first = self.take(1)?[0];
        let info = first & 0x1f;
        match first >> 5 {
            0 => safe(self.argument(info)?).map(Value::Int),
            1 => {
                let n = self.argument(info)?;
                // -1 - n must stay at or above -(2^53 - 1).
                if n >= MAX_SAFE_INT as u64 {
                    return Err(Error::UnsupportedNumber);
                }
                Ok(Value::Int(-1 - n as i64))
            }
            2 => {
                let n = self.length(info)?;
                Ok(Value::Bytes(self.take(n)?.to_vec()))
            }
            3 => self.string(info).map(Value::Text),
            4 => {
                let n = self.length(info)?;
                // Every item takes at least one byte, so a huge count cannot reserve memory.
                if n > self.bytes.len() - self.at {
                    return Err(Error::Truncated);
                }
                (0..n)
                    .map(|_| self.item(depth + 1))
                    .collect::<Result<_, _>>()
                    .map(Value::Array)
            }
            5 => {
                let n = self.length(info)?;
                if n > (self.bytes.len() - self.at) / 2 {
                    return Err(Error::Truncated);
                }
                let mut map = BTreeMap::new();
                let mut previous: Option<&[u8]> = None;
                for _ in 0..n {
                    let start = self.at;
                    let first = self.take(1)?[0];
                    if first >> 5 != 3 {
                        return Err(Error::UnsupportedItem);
                    }
                    let key = self.string(first & 0x1f)?;
                    let raw = &self.bytes[start..self.at];
                    match previous.map(|p| p.cmp(raw)) {
                        Some(std::cmp::Ordering::Equal) => return Err(Error::DuplicateKey),
                        Some(std::cmp::Ordering::Greater) => return Err(Error::NotCanonical),
                        _ => previous = Some(raw),
                    }
                    let value = self.item(depth + 1)?;
                    map.insert(key, value);
                }
                Ok(Value::Map(map))
            }
            7 => self.simple(first),
            _ => Err(Error::UnsupportedItem),
        }
    }

    fn simple(&mut self, first: u8) -> Result<Value, Error> {
        let n = match first {
            0xf4 => return Ok(Value::Bool(false)),
            0xf5 => return Ok(Value::Bool(true)),
            0xf6 => return Ok(Value::Null),
            0xf9 => f16_to_f64(self.be(2)? as u16),
            0xfa => f64::from(f32::from_bits(self.be(4)? as u32)),
            0xfb => f64::from_bits(self.be(8)?),
            _ => return Err(Error::UnsupportedItem),
        };
        if !n.is_finite() {
            return Err(Error::UnsupportedNumber);
        }
        if n.fract() == 0.0 {
            // Integral numbers travel as integers.
            return Err(Error::NotCanonical);
        }
        let mut shortest = Vec::with_capacity(9);
        write_float(n, &mut shortest);
        if shortest[0] != first {
            return Err(Error::NotCanonical);
        }
        Ok(Value::Float(n))
    }
}

fn safe(n: u64) -> Result<i64, Error> {
    if n > MAX_SAFE_INT as u64 {
        return Err(Error::UnsupportedNumber);
    }
    Ok(n as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn enc(value: Value) -> String {
        hex(&encode(&value).unwrap())
    }

    #[test]
    fn numbers_use_the_shortest_exact_form() {
        let n = |x| enc(Value::number(x).unwrap());
        assert_eq!(n(1.5), "f93e00");
        assert_eq!(n(1000000.5), "fa49742408");
        assert_eq!(n(1.1), "fb3ff199999999999a");
        assert_eq!(n(-0.0), "00");
        assert_eq!(n(3.0), "03");
        assert_eq!(n(-1.0), "20");
        assert_eq!(n(MAX_SAFE_INT as f64), "1b001fffffffffffff");
        assert_eq!(n(-(MAX_SAFE_INT as f64)), "3b001ffffffffffffe");
    }

    #[test]
    fn unsafe_numbers_are_refused_both_ways() {
        for x in [f64::NAN, f64::INFINITY, 9007199254740992.0, 1e300] {
            assert_eq!(Value::number(x), Err(Error::UnsupportedNumber));
        }
        assert!(encode(&Value::Float(2.0)).is_err());
        assert!(encode(&Value::Int(MAX_SAFE_INT + 1)).is_err());
        assert!(decode(&[0x1b, 0, 0x20, 0, 0, 0, 0, 0, 0]).is_err());
        assert!(decode(&[0x3b, 0, 0x1f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]).is_err());
    }

    #[test]
    fn every_half_float_round_trips_or_is_refused() {
        for half in 0..=u16::MAX {
            let n = f16_to_f64(half);
            let mut bytes = vec![0xf9];
            bytes.extend_from_slice(&half.to_be_bytes());
            match decode(&bytes) {
                Ok(value) => assert_eq!(encode(&value).unwrap(), bytes),
                Err(_) => assert!(!n.is_finite() || n.fract() == 0.0, "{half:04x}"),
            }
        }
    }

    #[test]
    fn map_keys_sort_by_encoded_bytes() {
        let map = ["b", "aa", "a", ""]
            .into_iter()
            .map(|k| (k.to_owned(), Value::Null))
            .collect();
        assert_eq!(enc(Value::Map(map)), "a460f66161f66162f6626161f6");
    }

    #[test]
    fn non_canonical_input_is_refused() {
        let cases: &[(&[u8], Error)] = &[
            (&[0x18, 0x17], Error::NotCanonical),
            (&[0x19, 0x00, 0xff], Error::NotCanonical),
            (&[0xf9, 0x3c, 0x00], Error::NotCanonical), // 1.0 as a float
            (&[0xfa, 0x3f, 0xc0, 0, 0], Error::NotCanonical), // 1.5 as binary32
            (&[0x9f, 0xff], Error::UnsupportedItem),    // indefinite array
            (&[0xc0, 0x60], Error::UnsupportedItem),    // tag
            (&[0xf7], Error::UnsupportedItem),          // undefined
            (&[0xa1, 0x01, 0x01], Error::UnsupportedItem), // integer key
            (&[0xa2, 0x61, 0x61, 0, 0x61, 0x61, 0], Error::DuplicateKey),
            (&[0xa2, 0x61, 0x62, 0, 0x61, 0x61, 0], Error::NotCanonical),
            (&[0x61, 0xff], Error::InvalidUtf8),
            (
                &[0x9b, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0],
                Error::Truncated,
            ),
            (&[0x00, 0x00], Error::TrailingBytes),
            (&[], Error::Truncated),
        ];
        for (bytes, want) in cases {
            assert_eq!(decode(bytes), Err(*want), "{}", hex(bytes));
        }
        assert_eq!(decode(&[0x81; 40]), Err(Error::TooDeep));
    }

    /// Any accepted input re-encodes to itself. Short inputs are covered completely.
    #[test]
    fn accepted_bytes_are_the_only_encoding() {
        let check = |bytes: &[u8]| {
            if let Ok(value) = decode(bytes) {
                assert_eq!(encode(&value).unwrap(), bytes, "{}", hex(bytes));
            }
        };
        for a in 0..=255u8 {
            check(&[a]);
            for b in 0..=255u8 {
                check(&[a, b]);
                for c in 0..=255u8 {
                    check(&[a, b, c]);
                }
            }
        }
    }
}

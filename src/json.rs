//! Minimal strict JSON reader and canonical writer for the native record binding.
//!
//! The reader accepts exactly one RFC 8259 value, refuses duplicate object keys,
//! unpaired surrogates, trailing bytes and nesting beyond [`MAX_DEPTH`]. Numbers
//! retain unsigned integer tokens exactly and expose finite floating-point
//! projections for measurements. A token that binary64 rounds onto a count it
//! does not denote keeps its projection but never reads as an exact count. The
//! writer emits compact, deterministic text.

use std::collections::BTreeMap;
use std::fmt::{self, Write};

/// Deepest nesting the reader accepts.
pub(crate) const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Null,
    Bool(bool),
    UInt(u64),
    Num(f64),
    /// A number token that binary64 rounds onto a count it does not denote,
    /// such as `2.0000000000000001`, `1e-400` or `9007199254740993.0`. It
    /// projects exactly like [`Value::Num`] except through [`Value::exact_count`].
    Rounded(f64),
    Str(String),
    Arr(Vec<Value>),
    Obj(BTreeMap<String, Value>),
}

static NULL: Value = Value::Null;

impl Value {
    /// Field of an object; `Null` for anything absent or for a non-object.
    pub(crate) fn get(&self, key: &str) -> &Value {
        match self {
            Value::Obj(map) => map.get(key).unwrap_or(&NULL),
            _ => &NULL,
        }
    }

    pub(crate) fn has(&self, key: &str) -> bool {
        matches!(self, Value::Obj(map) if map.contains_key(key))
    }

    pub(crate) fn str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub(crate) fn num(&self) -> Option<f64> {
        match self {
            Value::UInt(n) => Some(*n as f64),
            Value::Num(n) | Value::Rounded(n) => Some(*n),
            _ => None,
        }
    }

    /// Exact unsigned integer token, without a float conversion.
    pub(crate) fn uint(&self) -> Option<u64> {
        match self {
            Value::UInt(n) => Some(*n),
            _ => None,
        }
    }

    pub(crate) fn bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// A nonnegative integer exactly representable as `f64`. The projection may
    /// have rounded the token; [`Value::exact_count`] refuses that.
    pub(crate) fn count(&self) -> Option<u64> {
        if let Some(n) = self.uint() {
            return (n <= 1 << 53).then_some(n);
        }
        let n = self.num()?;
        (n >= 0.0 && n.fract() == 0.0 && n <= 9_007_199_254_740_992.0).then_some(n as u64)
    }

    /// A count in `0..=2^53` that the token denotes exactly, in any integer,
    /// decimal or exponent spelling, never one binary64 rounding produced.
    pub(crate) fn exact_count(&self) -> Option<u64> {
        match self {
            Value::Rounded(_) => None,
            value => value.count(),
        }
    }

    pub(crate) fn obj(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Value::Obj(map) => Some(map),
            _ => None,
        }
    }
}

/// Parse exactly one JSON value from UTF-8 bytes.
pub(crate) fn parse(bytes: &[u8]) -> Result<Value, &'static str> {
    let text = std::str::from_utf8(bytes).map_err(|_| "record is not UTF-8")?;
    let mut p = Parser {
        s: text.as_bytes(),
        i: 0,
    };
    p.ws();
    let value = p.value(0)?;
    p.ws();
    if p.i != p.s.len() {
        return Err("record has trailing bytes");
    }
    Ok(value)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while matches!(self.s.get(self.i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn eat(&mut self, literal: &[u8]) -> bool {
        if self.s[self.i..].starts_with(literal) {
            self.i += literal.len();
            true
        } else {
            false
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value, &'static str> {
        if depth > MAX_DEPTH {
            return Err("record nests too deeply");
        }
        match self.s.get(self.i) {
            Some(b'{') => {
                self.i += 1;
                let mut map = BTreeMap::new();
                self.ws();
                if self.eat(b"}") {
                    return Ok(Value::Obj(map));
                }
                loop {
                    self.ws();
                    if self.s.get(self.i) != Some(&b'"') {
                        return Err("object key is not a string");
                    }
                    let key = self.string()?;
                    self.ws();
                    if !self.eat(b":") {
                        return Err("object key has no value");
                    }
                    self.ws();
                    let value = self.value(depth + 1)?;
                    if map.insert(key, value).is_some() {
                        return Err("object repeats a key");
                    }
                    self.ws();
                    if self.eat(b"}") {
                        return Ok(Value::Obj(map));
                    }
                    if !self.eat(b",") {
                        return Err("object is not terminated");
                    }
                }
            }
            Some(b'[') => {
                self.i += 1;
                let mut items = Vec::new();
                self.ws();
                if self.eat(b"]") {
                    return Ok(Value::Arr(items));
                }
                loop {
                    self.ws();
                    items.push(self.value(depth + 1)?);
                    self.ws();
                    if self.eat(b"]") {
                        return Ok(Value::Arr(items));
                    }
                    if !self.eat(b",") {
                        return Err("array is not terminated");
                    }
                }
            }
            Some(b'"') => self.string().map(Value::Str),
            Some(b't') if self.eat(b"true") => Ok(Value::Bool(true)),
            Some(b'f') if self.eat(b"false") => Ok(Value::Bool(false)),
            Some(b'n') if self.eat(b"null") => Ok(Value::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err("record holds no JSON value"),
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.i;
        while matches!(self.s.get(self.i), Some(b'0'..=b'9')) {
            self.i += 1;
        }
        self.i - start
    }

    fn number(&mut self) -> Result<Value, &'static str> {
        let start = self.i;
        self.eat(b"-");
        match self.s.get(self.i) {
            Some(b'0') => self.i += 1,
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => return Err("malformed number"),
        }
        if self.eat(b".") && self.digits() == 0 {
            return Err("malformed number");
        }
        if matches!(self.s.get(self.i), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.s.get(self.i), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if self.digits() == 0 {
                return Err("malformed number");
            }
        }
        let text = std::str::from_utf8(&self.s[start..self.i]).map_err(|_| "malformed number")?;
        if let Ok(n) = text.parse::<u64>() {
            return Ok(Value::UInt(n));
        }
        let n: f64 = text.parse().map_err(|_| "malformed number")?;
        if !n.is_finite() {
            return Err("number is not finite");
        }
        let n = zero(n);
        // Binary64 can round a token onto a count it does not denote: `1e-400`
        // onto 0, `9007199254740993.0` onto 2^53. Only exact counts see the mark.
        Ok(match Value::Num(n).count() {
            Some(count) if exact_integer(text) != Some(count) => Value::Rounded(n),
            _ => Value::Num(n),
        })
    }

    fn hex4(&mut self) -> Result<u32, &'static str> {
        let digits = self
            .s
            .get(self.i..self.i + 4)
            .ok_or("short unicode escape")?;
        let mut n = 0;
        for d in digits {
            n = n * 16
                + (*d as char)
                    .to_digit(16)
                    .ok_or("malformed unicode escape")?;
        }
        self.i += 4;
        Ok(n)
    }

    fn string(&mut self) -> Result<String, &'static str> {
        self.i += 1;
        let mut out = String::new();
        loop {
            let start = self.i;
            while matches!(self.s.get(self.i), Some(c) if *c != b'"' && *c != b'\\' && *c >= 0x20) {
                self.i += 1;
            }
            // Input is valid UTF-8 and the run stops only at ASCII bytes.
            out.push_str(std::str::from_utf8(&self.s[start..self.i]).map_err(|_| "bad string")?);
            match self.s.get(self.i) {
                Some(b'"') => {
                    self.i += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.i += 1;
                    let escape = *self.s.get(self.i).ok_or("unterminated string")?;
                    self.i += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let high = self.hex4()?;
                            let code = if (0xD800..0xDC00).contains(&high) {
                                if !self.eat(b"\\u") {
                                    return Err("unpaired surrogate");
                                }
                                let low = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&low) {
                                    return Err("unpaired surrogate");
                                }
                                0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00)
                            } else if (0xDC00..0xE000).contains(&high) {
                                return Err("unpaired surrogate");
                            } else {
                                high
                            };
                            out.push(char::from_u32(code).ok_or("invalid code point")?);
                        }
                        _ => return Err("invalid string escape"),
                    }
                }
                Some(_) => return Err("control character in string"),
                None => return Err("unterminated string"),
            }
        }
    }
}

/// The integer in `0..=2^53` that a well-formed JSON number token denotes
/// exactly, read from its decimal digits rather than a binary64 projection.
/// Work is linear in the token: the exponent's magnitude drives no loop or
/// allocation, and every exponent and place computation is checked.
fn exact_integer(token: &str) -> Option<u64> {
    let unsigned = token.strip_prefix('-');
    let negative = unsigned.is_some();
    let unsigned = unsigned.unwrap_or(token);
    let (mantissa, exponent) = unsigned.split_once(['e', 'E']).unwrap_or((unsigned, ""));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = || whole.bytes().chain(fraction.bytes());
    let (mut first, mut last) = (None, 0);
    for (i, d) in digits().enumerate() {
        if d != b'0' {
            if first.is_none() {
                first = Some(i);
            }
            last = i;
        }
    }
    // Every zero spelling, signed or scaled, is the count zero.
    let Some(first) = first else {
        return Some(0);
    };
    if negative {
        return None;
    }
    let (minus, magnitude) = match exponent.strip_prefix('-') {
        Some(magnitude) => (true, magnitude),
        None => (false, exponent.strip_prefix('+').unwrap_or(exponent)),
    };
    // Saturation keeps the sign; no token is long enough for the lost
    // magnitude to bring a nonzero digit back into 0..=2^53.
    let magnitude = magnitude.bytes().fold(0_i64, |n, d| {
        n.saturating_mul(10).saturating_add(i64::from(d - b'0'))
    });
    let scale = if minus { -magnitude } else { magnitude };
    // Decimal place of the digit at index `i` of `whole` then `fraction`.
    let place = |i: usize| -> Option<i64> {
        i64::try_from(whole.len())
            .ok()?
            .checked_sub(1)?
            .checked_sub(i64::try_from(i).ok()?)?
            .checked_add(scale)
    };
    let (top, low) = (place(first)?, place(last)?);
    // A nonzero digit below the units place is a fraction, and 10^16 > 2^53.
    if low < 0 || top > 15 {
        return None;
    }
    let mut n = 0_u64;
    for d in digits().skip(first).take(last - first + 1) {
        n = n.checked_mul(10)?.checked_add(u64::from(d - b'0'))?;
    }
    let unit = 10_u64.checked_pow(u32::try_from(low).ok()?)?;
    let n = n.checked_mul(unit)?;
    (n <= 1 << 53).then_some(n)
}

pub(crate) fn zero(value: f64) -> f64 {
    if value == 0.0 { 0.0 } else { value }
}

/// Compact deterministic JSON text builder.
#[derive(Default)]
pub(crate) struct Writer {
    pub(crate) out: String,
    fresh: bool,
    counted: Option<usize>,
    #[cfg(test)]
    pub(crate) integer_trace: Option<Vec<u64>>,
    #[cfg(test)]
    measured_whole: Option<u64>,
}

/// Count the exact UTF-8 fragments emitted by Display, including signs and zeros.
struct ByteCount<'a>(&'a mut usize);

impl fmt::Write for ByteCount<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        *self.0 += text.len();
        Ok(())
    }
}

/// Escape each Display fragment inside a single JSON string.
struct Escaped<'a>(&'a mut Writer);

impl fmt::Write for Escaped<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.0.escape(text);
        Ok(())
    }
}

impl Writer {
    /// Count encoded bytes without growing the output buffer.
    pub(crate) fn measure(write: impl FnOnce(&mut Self)) -> usize {
        let mut w = Self {
            counted: Some(0),
            ..Self::default()
        };
        write(&mut w);
        w.out.len() + w.counted.unwrap()
    }

    fn punctuation(&mut self, c: char) {
        if let Some(n) = &mut self.counted {
            *n += c.len_utf8();
        } else {
            self.out.push(c);
        }
    }
    fn sep(&mut self) {
        if !self.fresh {
            self.punctuation(',');
        }
        self.fresh = false;
    }
    pub(crate) fn open(&mut self, c: char) {
        self.punctuation(c);
        self.fresh = true;
    }
    pub(crate) fn close(&mut self, c: char) {
        self.punctuation(c);
        self.fresh = false;
    }
    pub(crate) fn item(&mut self) {
        self.sep();
    }
    pub(crate) fn key(&mut self, key: &str) {
        self.sep();
        self.quote(key);
        self.punctuation(':');
    }
    pub(crate) fn raw(&mut self, text: &str) {
        if let Some(n) = &mut self.counted {
            *n += text.len();
        } else {
            self.out.push_str(text);
        }
    }
    pub(crate) fn num(&mut self, value: f64) {
        // Inputs are validated finite; Display is the shortest round-trip form.
        if let Some(n) = &mut self.counted {
            // Whole seconds and capacities in the exact integer range have
            // the same decimal width as their unsigned representation.
            let whole = value as u64;
            if whole <= (1_u64 << 53) && whole as f64 == value {
                #[cfg(test)]
                {
                    self.measured_whole = Some(whole);
                }
                *n += whole.max(1).ilog10() as usize + 1;
            } else {
                write!(ByteCount(n), "{}", zero(value)).expect("byte counting cannot fail");
            }
        } else {
            write!(self.out, "{}", zero(value)).expect("writing to a String cannot fail");
        }
    }
    pub(crate) fn int(&mut self, value: u64) {
        #[cfg(test)]
        if let Some(trace) = &mut self.integer_trace {
            trace.push(value);
        }
        if let Some(n) = &mut self.counted {
            *n += value.max(1).ilog10() as usize + 1;
        } else {
            write!(self.out, "{value}").expect("writing to a String cannot fail");
        }
    }
    pub(crate) fn bool(&mut self, value: bool) {
        self.raw(if value { "true" } else { "false" });
    }
    pub(crate) fn str(&mut self, text: &str) {
        self.quote(text);
    }
    pub(crate) fn opt_str(&mut self, text: Option<&str>) {
        match text {
            Some(t) => self.quote(t),
            None => self.raw("null"),
        }
    }
    pub(crate) fn strs(&mut self, values: &[String]) {
        self.open('[');
        for v in values {
            self.item();
            self.quote(v);
        }
        self.close(']');
    }
    /// Bytes as a JSON array of numbers (the serde form of `Vec<u8>`).
    pub(crate) fn bytes(&mut self, values: &[u8]) {
        self.open('[');
        for b in values {
            self.item();
            self.int(u64::from(*b));
        }
        self.close(']');
    }
    pub(crate) fn quoted_display(&mut self, value: &impl fmt::Display) {
        self.punctuation('"');
        write!(Escaped(self), "{value}").expect("writing a diagnostic cannot fail");
        self.punctuation('"');
    }

    fn quote(&mut self, text: &str) {
        self.punctuation('"');
        self.escape(text);
        self.punctuation('"');
    }

    fn escape(&mut self, text: &str) {
        if let Some(n) = &mut self.counted {
            *n += text.len();
            *n += text
                .bytes()
                .map(|b| match b {
                    b'"' | b'\\' | b'\n' | b'\r' | b'\t' => 1,
                    0..=31 => 5,
                    _ => 0,
                })
                .sum::<usize>();
            return;
        }
        for c in text.chars() {
            match c {
                '"' => self.out.push_str("\\\""),
                '\\' => self.out.push_str("\\\\"),
                '\n' => self.out.push_str("\\n"),
                '\r' => self.out.push_str("\\r"),
                '\t' => self.out.push_str("\\t"),
                c if (c as u32) < 0x20 => {
                    write!(self.out, "\\u{:04x}", c as u32)
                        .expect("writing to a String cannot fail");
                }
                c => self.out.push(c),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_strict_values() {
        let v = parse(br#" {"a":[1,-2.5e1,true,null],"b":"x\u00e9\ud83d\ude00\n"} "#).unwrap();
        assert_eq!(
            v.get("a"),
            &Value::Arr(vec![
                Value::UInt(1),
                Value::Num(-25.0),
                Value::Bool(true),
                Value::Null
            ])
        );
        assert_eq!(v.get("b").str(), Some("x\u{e9}\u{1f600}\n"));
        assert_eq!(v.get("missing"), &Value::Null);
        assert_eq!(parse(b"-0").unwrap(), Value::Num(0.0));
    }

    #[test]
    fn refuses_malformed_records() {
        for bad in [
            &b""[..],
            b"{\"a\":1,\"a\":2}",
            b"{\"a\":1} x",
            b"01",
            b"1.",
            b"1e",
            b"\"\\ud800\"",
            b"\"\\udc00\"",
            b"\"a\x01\"",
            b"[1,]",
            b"{\"a\"}",
            b"1e999",
            b"tru",
            b"\xff",
        ] {
            assert!(
                parse(bad).is_err(),
                "accepted {:?}",
                String::from_utf8_lossy(bad)
            );
        }
        let deep = format!("{}{}", "[".repeat(MAX_DEPTH + 2), "]".repeat(MAX_DEPTH + 2));
        assert!(parse(deep.as_bytes()).is_err());
    }

    #[test]
    fn counts_are_exact_nonnegative_integers() {
        let large = parse(b"9007199254740993").unwrap();
        assert_eq!(large.uint(), Some(9_007_199_254_740_993));
        assert_eq!(large.count(), None);
        assert_eq!(Value::Num(3.0).count(), Some(3));
        assert_eq!(Value::Num(3.5).count(), None);
        assert_eq!(Value::Num(-1.0).count(), None);
        assert_eq!(Value::Str("3".into()).count(), None);
    }

    #[test]
    fn exact_counts_refuse_tokens_rounded_onto_counts() {
        for (token, exact) in [
            ("2", 2_u64),
            ("2.0", 2),
            ("20e-1", 2),
            ("0.2E+1", 2),
            ("100100e-2", 1001),
            ("0", 0),
            ("-0", 0),
            ("-0.0", 0),
            ("0e-400", 0),
            ("-0.000E99999999999999999999", 0),
            ("9007199254740992", 1 << 53),
            ("9007199254740992.0", 1 << 53),
            ("9.007199254740992e15", 1 << 53),
            ("90071992547409920E-1", 1 << 53),
        ] {
            let v = parse(token.as_bytes()).unwrap();
            assert!(!matches!(v, Value::Rounded(_)), "{token}");
            assert_eq!(
                (v.count(), v.exact_count()),
                (Some(exact), Some(exact)),
                "{token}"
            );
        }
        for (token, rounded) in [
            ("2.0000000000000001", 2_u64),
            ("0.99999999999999999", 1),
            ("1e-400", 0),
            ("-1e-400", 0),
            ("1e-99999999999999999999", 0),
            ("9007199254740993.0", 1 << 53),
            ("9007199254740992.5", 1 << 53),
            ("90071992547409925e-1", 1 << 53),
        ] {
            let v = parse(token.as_bytes()).unwrap();
            // Every projection but the exact count is what it was.
            assert_eq!(v, Value::Rounded(rounded as f64), "{token}");
            assert_eq!(v.num(), Some(rounded as f64), "{token}");
            assert_eq!((v.uint(), v.count()), (None, Some(rounded)), "{token}");
            assert_eq!(v.exact_count(), None, "{token}");
        }
        for token in [
            "2.5",
            "-2",
            "1e16",
            "5e-324",
            "9007199254740994.0",
            "9007199254740993",
        ] {
            let v = parse(token.as_bytes()).unwrap();
            assert!(!matches!(v, Value::Rounded(_)), "{token}");
            assert_eq!((v.count(), v.exact_count()), (None, None), "{token}");
        }
    }

    #[test]
    fn writer_escapes_strings_bytes_and_negative_zero() {
        let mut w = Writer::default();
        w.open('[');
        w.item();
        w.str("a\"b\\c\n\u{1}");
        w.item();
        w.num(-0.0);
        w.item();
        w.bytes(b"hi");
        w.close(']');
        assert_eq!(w.out, r#"["a\"b\\c\n\u0001",0,[104,105]]"#);
    }

    #[test]
    fn float_sizing_uses_integer_width_only_in_the_exact_range() {
        // Matching widths alone cannot distinguish Display from a saturating
        // cast. In particular, u64::MAX rounds to 2^64 when cast back to f64.
        let limit = 1_u64 << 53;
        let edge = limit as f64;
        let saturated = u64::MAX as f64;
        for (value, expected) in [
            (0.0, Some(0)),
            (-0.0, Some(0)),
            (1.0, Some(1)),
            (1.5, None),
            (-1.0, None),
            (edge.next_down(), Some(limit - 1)),
            (edge, Some(limit)),
            (edge.next_up(), None),
            (-edge, None),
            (saturated.next_down(), None),
            (saturated, None),
            (saturated.next_up(), None),
        ] {
            let len = Writer::measure(|w| {
                w.num(value);
                assert_eq!(w.measured_whole, expected, "{value:?}");
            });
            assert_eq!(len, zero(value).to_string().len(), "{value:?}");
        }
    }

    #[test]
    fn measured_floats_match_display_without_retaining_digits() {
        let check = |v: f64| {
            let expected = if v == 0.0 { "0".into() } else { v.to_string() };
            let mut writer = Writer::default();
            writer.num(v);
            assert_eq!(writer.out, expected);
            let len = Writer::measure(|w| {
                w.num(v);
                assert!(w.out.is_empty());
            });
            assert_eq!(len, expected.len(), "{v:?}");
        };
        for v in [0.0, 0.1, 1.5, f64::MIN_POSITIVE, f64::MAX] {
            check(v);
            check(-v);
        }
        // Adjacent values straddle every binary exponent transition.
        for exponent in 1..2047_u64 {
            let bits = exponent << 52;
            for raw in [bits - 1, bits, bits + 1] {
                let v = f64::from_bits(raw);
                check(v);
                check(-v);
            }
        }
        for exponent in 0..=16 {
            let bits = (10_u64.pow(exponent) as f64).to_bits();
            for raw in [bits - 1, bits, bits + 1] {
                check(f64::from_bits(raw));
                check(-f64::from_bits(raw));
            }
        }
        check(f64::from_bits(1));
        check(-f64::from_bits(1));
    }

    #[test]
    fn integer_measurement_tracks_decimal_width_changes() {
        let check = |v: u64| {
            let expected = v.to_string();
            let mut writer = Writer::default();
            writer.int(v);
            assert_eq!(writer.out, expected);
            assert_eq!(Writer::measure(|w| w.int(v)), expected.len(), "{v}");
        };
        for exponent in 0..=19 {
            let power = 10_u64.pow(exponent);
            for value in [power - 1, power, power + 1] {
                check(value);
            }
        }
        check(u64::MAX);
    }

    #[test]
    fn measured_json_matches_written_bytes_for_all_escapes_and_utf8() {
        let mut text: String = (0..=127).map(char::from).collect();
        text.push_str("\u{e9}\u{20ac}\u{1f600}");
        for c in text.chars() {
            let value = c.to_string();
            let write = |w: &mut Writer| {
                w.open('{');
                w.key(&value);
                w.str(&text);
                w.key("");
                w.raw("[true,null]");
                w.key("n");
                w.open('[');
                w.item();
                w.num(-0.25);
                w.item();
                w.int(u64::MAX);
                w.item();
                w.bool(false);
                w.item();
                w.opt_str(None);
                w.item();
                w.opt_str(Some(&value));
                w.item();
                w.strs(&[value.clone(), text.clone()]);
                w.item();
                w.bytes(b"\x00\xff");
                w.close(']');
                w.close('}');
            };
            let mut w = Writer::default();
            write(&mut w);
            let n = Writer::measure(|m| {
                write(m);
                assert_eq!(m.out.capacity(), 0, "{c:?}");
            });
            assert_eq!(n, w.out.len(), "{c:?}");
        }
    }

    #[test]
    fn measure_nested_empty_containers_and_literals() {
        let write = |w: &mut Writer| {
            w.open('[');
            w.item();
            w.open('{');
            w.close('}');
            w.item();
            w.strs(&[]);
            w.item();
            w.bool(true);
            w.item();
            w.bool(false);
            w.item();
            w.opt_str(None);
            w.close(']');
        };
        let mut rendered = Writer::default();
        write(&mut rendered);
        assert_eq!(rendered.out, "[{},[],true,false,null]");
        let len = Writer::measure(|w| {
            write(w);
            assert_eq!(w.out.capacity(), 0);
        });
        assert_eq!(len, rendered.out.len());
    }
}

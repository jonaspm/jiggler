//! Hand-rolled JSON value, parser, and writer replacing `serde_json`.
//!
//! Why owned: the wire/envelope schemas carry only null/bool/int/string/
//! array/object data (no floats are ever emitted; floats parse only so patch
//! type checks can reject them exactly like `serde_json` did). Dropping
//! serde_json removes ~60-110 KB from the portable binary (design section
//! 3.1). Field order is insertion order, matching the pinned fixtures, and
//! non-ASCII strings are emitted as raw UTF-8, also matching serde_json.

/// Maximum nesting accepted by the parser. Inputs are bounded (64 KiB
/// request / 256 KiB response), and no legitimate payload nests anywhere
/// near this deep; the cap makes hostile `[[[[...` input fail fast instead
/// of overflowing the stack through recursion.
pub const MAX_DEPTH: usize = 64;

/// JSON value model mirroring the subset of `serde_json::Value` this app uses.
#[derive(Debug, Clone)]
pub enum Json {
    /// JSON `null`.
    Null,
    /// JSON boolean.
    Bool(bool),
    /// Signed 64-bit integer (negative numbers, and positive numbers that
    /// fit `i64` when parsed from a negative-looking token stream).
    Int(i64),
    /// Unsigned 64-bit integer.
    UInt(u64),
    /// Floating point. Parsed for type-error fidelity only; the app never
    /// constructs or emits floats.
    Float(f64),
    /// JSON string (owned UTF-8; lone surrogates are rejected at parse).
    Str(String),
    /// JSON array.
    Arr(Vec<Json>),
    /// JSON object as insertion-ordered entries. Duplicate keys are
    /// replaced on insert (last wins), matching `serde_json::Map`.
    Obj(Vec<(String, Json)>),
}

/// Numeric equality crosses Int/UInt (serde_json `Number` equality is by
/// value, so a parsed `9182` equals a constructed `9182u32`); floats only
/// equal floats (this app never emits floats, so cross-kind float equality
/// is unreachable in fixtures).
impl PartialEq for Json {
    fn eq(&self, other: &Json) -> bool {
        match (self, other) {
            (Json::Int(a), Json::UInt(b)) | (Json::UInt(b), Json::Int(a)) => {
                *a >= 0 && (*a as u64) == *b
            }
            (Json::Null, Json::Null) => true,
            (Json::Bool(a), Json::Bool(b)) => a == b,
            (Json::Int(a), Json::Int(b)) => a == b,
            (Json::UInt(a), Json::UInt(b)) => a == b,
            (Json::Float(a), Json::Float(b)) => a == b,
            (Json::Str(a), Json::Str(b)) => a == b,
            (Json::Arr(a), Json::Arr(b)) => a == b,
            (Json::Obj(a), Json::Obj(b)) => a == b,
            _ => false,
        }
    }
}

impl Json {
    /// Build an object from ordered entries (duplicate keys: last wins,
    /// position of the first occurrence kept, as in `serde_json::Map`).
    pub fn obj(entries: Vec<(String, Json)>) -> Json {
        let mut value = Json::Obj(Vec::new());
        for (key, entry) in entries {
            value.insert(key, entry);
        }
        value
    }

    /// Build an array.
    pub fn arr(items: Vec<Json>) -> Json {
        Json::Arr(items)
    }

    /// Build a string value.
    pub fn s(text: impl Into<String>) -> Json {
        Json::Str(text.into())
    }

    /// Build an unsigned integer value.
    pub fn u64(value: u64) -> Json {
        Json::UInt(value)
    }

    /// Build a signed integer value.
    pub fn i64(value: i64) -> Json {
        Json::Int(value)
    }

    /// Parse a complete JSON document, rejecting trailing garbage.
    pub fn parse(text: &str) -> Result<Json, String> {
        let mut parser = Parser {
            bytes: text.as_bytes(),
            pos: 0,
        };
        parser.skip_ws();
        let value = parser.parse_value(0)?;
        parser.skip_ws();
        if parser.pos != parser.bytes.len() {
            return Err(format!("trailing characters at byte {}", parser.pos));
        }
        Ok(value)
    }

    /// Serialize compactly, preserving insertion order and raw UTF-8.
    pub fn encode(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    /// Append the compact encoding to `out`.
    fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(true) => out.push_str("true"),
            Json::Bool(false) => out.push_str("false"),
            Json::Int(value) => out.push_str(&value.to_string()),
            Json::UInt(value) => out.push_str(&value.to_string()),
            // Floats are never emitted by this app (see type docs); Display
            // formatting is adequate for the parse-only values that exist
            // solely so patch type checks reject them. Non-finite values
            // (only constructible in code — parse_number rejects them)
            // encode as null, never as invalid JSON tokens like `inf`.
            Json::Float(value) if value.is_finite() => out.push_str(&value.to_string()),
            Json::Float(_) => out.push_str("null"),
            Json::Str(text) => write_escaped(text, out),
            Json::Arr(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Json::Obj(entries) => {
                out.push('{');
                for (index, (key, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    write_escaped(key, out);
                    out.push(':');
                    value.write(out);
                }
                out.push('}');
            }
        }
    }

    /// Object member lookup by key.
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Mutable object member lookup by key.
    pub fn get_mut(&mut self, key: &str) -> Option<&mut Json> {
        match self {
            Json::Obj(entries) => entries.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Insert or replace an object member (last wins, first position kept).
    /// No-op on non-objects, mirroring the tolerant call sites that build
    /// detail objects incrementally.
    pub fn insert(&mut self, key: impl Into<String>, value: Json) {
        if let Json::Obj(entries) = self {
            let key = key.into();
            if let Some(existing) = entries.iter_mut().find(|(k, _)| *k == key) {
                existing.1 = value;
            } else {
                entries.push((key, value));
            }
        }
    }

    /// Borrow as a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(text) => Some(text),
            _ => None,
        }
    }

    /// Borrow as a bool.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(value) => Some(*value),
            _ => None,
        }
    }

    /// Borrow as `u64`; signed values count only when non-negative and
    /// floats never count (serde_json `Number::as_u64` semantics).
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Json::UInt(value) => Some(*value),
            Json::Int(value) if *value >= 0 => Some(*value as u64),
            _ => None,
        }
    }

    /// Borrow as `i64`; unsigned values count only when they fit, floats
    /// never count (serde_json `Number::as_i64` semantics).
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Json::Int(value) => Some(*value),
            Json::UInt(value) => i64::try_from(*value).ok(),
            _ => None,
        }
    }

    /// Borrow object entries.
    pub fn as_object(&self) -> Option<&Vec<(String, Json)>> {
        match self {
            Json::Obj(entries) => Some(entries),
            _ => None,
        }
    }

    /// Borrow object entries mutably.
    pub fn as_object_mut(&mut self) -> Option<&mut Vec<(String, Json)>> {
        match self {
            Json::Obj(entries) => Some(entries),
            _ => None,
        }
    }

    /// Borrow array items.
    pub fn as_array(&self) -> Option<&Vec<Json>> {
        match self {
            Json::Arr(items) => Some(items),
            _ => None,
        }
    }

    /// Borrow array items mutably (used by bounded response truncation).
    pub fn as_array_mut(&mut self) -> Option<&mut Vec<Json>> {
        match self {
            Json::Arr(items) => Some(items),
            _ => None,
        }
    }

    /// True for JSON `null`.
    pub fn is_null(&self) -> bool {
        matches!(self, Json::Null)
    }

    /// True for JSON objects (serde_json `Value::is_object` parity).
    pub fn is_object(&self) -> bool {
        matches!(self, Json::Obj(_))
    }

    /// True for JSON arrays.
    pub fn is_array(&self) -> bool {
        matches!(self, Json::Arr(_))
    }

    /// True for JSON strings (serde_json `Value::is_string` parity).
    pub fn is_string(&self) -> bool {
        matches!(self, Json::Str(_))
    }
}

impl std::ops::Index<&str> for Json {
    type Output = Json;

    /// Index by key, returning `null` for missing keys / non-objects.
    ///
    /// serde_json's `Value` indexing panics for missing keys on read in some
    /// configurations; our call sites only read keys they built themselves,
    /// and returning `null` keeps read paths total on untrusted shapes.
    fn index(&self, key: &str) -> &Json {
        static NULL: Json = Json::Null;
        self.get(key).unwrap_or(&NULL)
    }
}

impl std::ops::IndexMut<&str> for Json {
    /// Index by key for assignment, inserting `null` when absent.
    ///
    /// Panics on non-objects: every assignment site builds the object
    /// itself immediately before, so a non-object here is a programming
    /// error, not user input. Never reached from argv/pipe parsing.
    fn index_mut(&mut self, key: &str) -> &mut Json {
        match self {
            Json::Obj(entries) => {
                if let Some(position) = entries.iter().position(|(k, _)| k == key) {
                    &mut entries[position].1
                } else {
                    entries.push((key.to_owned(), Json::Null));
                    &mut entries.last_mut().expect("just pushed").1
                }
            }
            _ => panic!("cannot index non-object JSON value with key {key:?}"),
        }
    }
}

/// Append a quoted, escaped JSON string (serde_json-compatible escapes;
/// non-ASCII emitted raw).
fn write_escaped(text: &str, out: &mut String) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            ch if (ch as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

// --- From conversions so converted `json!` sites read as Json::from(expr) ---

impl From<bool> for Json {
    fn from(value: bool) -> Json {
        Json::Bool(value)
    }
}

impl From<&str> for Json {
    fn from(value: &str) -> Json {
        Json::Str(value.to_owned())
    }
}

impl From<String> for Json {
    fn from(value: String) -> Json {
        Json::Str(value)
    }
}

impl From<u64> for Json {
    fn from(value: u64) -> Json {
        Json::UInt(value)
    }
}

impl From<i64> for Json {
    fn from(value: i64) -> Json {
        Json::Int(value)
    }
}

impl From<i32> for Json {
    fn from(value: i32) -> Json {
        Json::Int(i64::from(value))
    }
}

impl From<u32> for Json {
    fn from(value: u32) -> Json {
        Json::UInt(u64::from(value))
    }
}

impl From<usize> for Json {
    fn from(value: usize) -> Json {
        Json::UInt(value as u64)
    }
}

impl From<Vec<String>> for Json {
    fn from(value: Vec<String>) -> Json {
        Json::Arr(value.into_iter().map(Json::Str).collect())
    }
}

impl From<Vec<Json>> for Json {
    fn from(value: Vec<Json>) -> Json {
        Json::Arr(value)
    }
}

impl From<&bool> for Json {
    fn from(value: &bool) -> Json {
        Json::Bool(*value)
    }
}

impl From<&u64> for Json {
    fn from(value: &u64) -> Json {
        Json::UInt(*value)
    }
}

impl From<&i64> for Json {
    fn from(value: &i64) -> Json {
        Json::Int(*value)
    }
}

impl From<&i32> for Json {
    fn from(value: &i32) -> Json {
        Json::Int(i64::from(*value))
    }
}

impl From<&usize> for Json {
    fn from(value: &usize) -> Json {
        Json::UInt(*value as u64)
    }
}

impl From<&u32> for Json {
    fn from(value: &u32) -> Json {
        Json::UInt(u64::from(*value))
    }
}

impl From<&String> for Json {
    fn from(value: &String) -> Json {
        Json::Str(value.clone())
    }
}

impl From<&Vec<String>> for Json {
    fn from(value: &Vec<String>) -> Json {
        Json::Arr(value.iter().cloned().map(Json::Str).collect())
    }
}

impl From<&Vec<Json>> for Json {
    fn from(value: &Vec<Json>) -> Json {
        Json::Arr(value.clone())
    }
}

impl From<&[&str]> for Json {
    fn from(value: &[&str]) -> Json {
        Json::Arr(value.iter().map(|s| Json::Str((*s).to_owned())).collect())
    }
}

impl<const N: usize> From<[&str; N]> for Json {
    fn from(value: [&str; N]) -> Json {
        Json::Arr(value.iter().map(|s| Json::Str((*s).to_owned())).collect())
    }
}

impl<T: Into<Json>> From<Option<T>> for Json {
    fn from(value: Option<T>) -> Json {
        match value {
            Some(inner) => inner.into(),
            None => Json::Null,
        }
    }
}

/// Byte-oriented recursive-descent parser. Depth-capped; see [`MAX_DEPTH`].
struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    /// Skip JSON whitespace (space, tab, LF, CR only).
    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    /// Current byte without consuming it.
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    /// Parse any JSON value at the current position.
    fn parse_value(&mut self, depth: usize) -> Result<Json, String> {
        if depth > MAX_DEPTH {
            return Err("maximum nesting depth exceeded".to_owned());
        }
        match self.peek() {
            Some(b'{') => self.parse_object(depth),
            Some(b'[') => self.parse_array(depth),
            Some(b'"') => Ok(Json::Str(self.parse_string()?)),
            Some(b't') => self.parse_literal("true", Json::Bool(true)),
            Some(b'f') => self.parse_literal("false", Json::Bool(false)),
            Some(b'n') => self.parse_literal("null", Json::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(other) => Err(format!(
                "unexpected byte 0x{other:02x} at byte {}",
                self.pos
            )),
            None => Err("unexpected end of input".to_owned()),
        }
    }

    /// Parse a fixed keyword literal.
    fn parse_literal(&mut self, literal: &str, value: Json) -> Result<Json, String> {
        if self.bytes[self.pos..].starts_with(literal.as_bytes()) {
            self.pos += literal.len();
            Ok(value)
        } else {
            Err(format!("invalid literal at byte {}", self.pos))
        }
    }

    /// Parse an object; duplicate keys replace (last wins) via `insert`.
    fn parse_object(&mut self, depth: usize) -> Result<Json, String> {
        self.pos += 1; // consume '{'
        let mut object = Json::Obj(Vec::new());
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(object);
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(format!("expected object key at byte {}", self.pos));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' at byte {}", self.pos));
            }
            self.pos += 1;
            self.skip_ws();
            let value = self.parse_value(depth + 1)?;
            object.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(object);
                }
                _ => return Err(format!("expected ',' or '}}' at byte {}", self.pos)),
            }
        }
    }

    /// Parse an array.
    fn parse_array(&mut self, depth: usize) -> Result<Json, String> {
        self.pos += 1; // consume '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Json::Arr(items));
        }
        loop {
            self.skip_ws();
            items.push(self.parse_value(depth + 1)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Arr(items));
                }
                _ => return Err(format!("expected ',' or ']' at byte {}", self.pos)),
            }
        }
    }

    /// Parse a string with full escape handling, including `\uXXXX`
    /// surrogate pairs. Lone surrogates and raw control characters are
    /// errors (serde_json rejects both).
    fn parse_string(&mut self) -> Result<String, String> {
        // Caller verified the opening quote.
        self.pos += 1;
        let mut out = String::new();
        loop {
            let byte = self
                .peek()
                .ok_or_else(|| "unterminated string".to_owned())?;
            match byte {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    self.parse_escape(&mut out)?;
                }
                0x00..=0x1f => {
                    return Err(format!("control character in string at byte {}", self.pos));
                }
                _ => {
                    // Decode ONLY the next char: validate a <=4-byte slice
                    // sized by the leading byte. (Validating the whole
                    // remaining input per char made parsing O(n^2) — a
                    // 256 KiB diagnostics string could take seconds.)
                    // Input is &str so pos is always on a char boundary;
                    // the slice check keeps this sound regardless.
                    let first = self.bytes[self.pos];
                    let len = if first < 0x80 {
                        1
                    } else if first >= 0xf0 {
                        4
                    } else if first >= 0xe0 {
                        3
                    } else {
                        2
                    };
                    let end = (self.pos + len).min(self.bytes.len());
                    let slice = std::str::from_utf8(&self.bytes[self.pos..end])
                        .map_err(|_| "invalid UTF-8 in string".to_owned())?;
                    let ch = slice
                        .chars()
                        .next()
                        .ok_or_else(|| "unterminated string".to_owned())?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
    }

    /// Handle one escape sequence after the backslash.
    fn parse_escape(&mut self, out: &mut String) -> Result<(), String> {
        let escaped = self
            .peek()
            .ok_or_else(|| "unterminated escape".to_owned())?;
        self.pos += 1;
        match escaped {
            b'"' => out.push('"'),
            b'\\' => out.push('\\'),
            b'/' => out.push('/'),
            b'b' => out.push('\u{08}'),
            b'f' => out.push('\u{0c}'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'u' => {
                let first = self.parse_hex4()?;
                if (0xd800..0xdc00).contains(&first) {
                    // High surrogate: a low surrogate escape must follow.
                    if self.bytes[self.pos..].starts_with(b"\\u") {
                        self.pos += 2;
                        let second = self.parse_hex4()?;
                        if !(0xdc00..0xe000).contains(&second) {
                            return Err("invalid low surrogate in string escape".to_owned());
                        }
                        let combined =
                            0x1_0000 + (((first - 0xd800) as u32) << 10) + (second - 0xdc00) as u32;
                        let ch = char::from_u32(combined)
                            .ok_or_else(|| "invalid unicode escape".to_owned())?;
                        out.push(ch);
                    } else {
                        return Err("lone surrogate in string escape".to_owned());
                    }
                } else if (0xdc00..0xe000).contains(&first) {
                    return Err("lone low surrogate in string escape".to_owned());
                } else {
                    let ch = char::from_u32(first as u32)
                        .ok_or_else(|| "invalid unicode escape".to_owned())?;
                    out.push(ch);
                }
            }
            _ => return Err(format!("invalid escape at byte {}", self.pos - 1)),
        }
        Ok(())
    }

    /// Read exactly four hex digits as a `u16`.
    fn parse_hex4(&mut self) -> Result<u16, String> {
        let mut value: u16 = 0;
        for _ in 0..4 {
            let byte = self
                .peek()
                .ok_or_else(|| "unterminated unicode escape".to_owned())?;
            let digit = (byte as char)
                .to_digit(16)
                .ok_or_else(|| format!("invalid hex digit at byte {}", self.pos))?;
            value = (value << 4) | digit as u16;
            self.pos += 1;
        }
        Ok(value)
    }

    /// Parse a number. Integer syntax becomes `Int`/`UInt` (overflow falls
    /// back to `Float`); fraction/exponent syntax becomes `Float` so that
    /// `as_u64`/`as_i64` reject it exactly like serde_json floats.
    fn parse_number(&mut self) -> Result<Json, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        // Integer part: '0' alone, or [1-9][0-9]* (JSON forbids leading zeros).
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("invalid number at byte {start}")),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("invalid number fraction at byte {start}"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("invalid number exponent at byte {start}"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid number encoding".to_owned())?;
        if !is_float {
            if let Ok(value) = text.parse::<u64>() {
                return Ok(Json::UInt(value));
            }
            if let Ok(value) = text.parse::<i64>() {
                return Ok(Json::Int(value));
            }
            // Magnitude beyond u64/i64: fall through to float, matching
            // serde_json's arbitrary-precision-off fallback for huge ints.
        }
        let value: f64 = text
            .parse()
            .map_err(|_| format!("invalid number at byte {start}"))?;
        // Reject overflow to infinity (e.g. 1e400): `inf` is not JSON, and
        // accepting it would let encode() emit an invalid token.
        if !value.is_finite() {
            return Err(format!("number out of range at byte {start}"));
        }
        Ok(Json::Float(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Escapes round-trip, including `\uXXXX` BMP and surrogate pairs.
    #[test]
    fn escapes_and_surrogate_pairs_round_trip() {
        let value = Json::parse(r#"{"a":"x\n\t\"\\Aé😀"}"#).unwrap();
        assert_eq!(value.get("a").and_then(Json::as_str), Some("x\n\t\"\\Aé😀"));
        assert_eq!(value.encode(), r#"{"a":"x\n\t\"\\Aé😀"}"#);
    }

    /// Lone surrogates (both halves) are parse errors, never replacement chars.
    #[test]
    fn lone_surrogates_are_rejected() {
        assert!(Json::parse(r#""\ud800""#).is_err());
        assert!(Json::parse(r#""\udc00""#).is_err());
        assert!(Json::parse(r#""\ud800A""#).is_err());
        assert!(Json::parse(r#""\ud800\n""#).is_err());
    }

    /// Raw control characters and trailing garbage are rejected.
    #[test]
    fn control_chars_and_trailing_garbage_rejected() {
        assert!(Json::parse("\"a\u{01}b\"").is_err());
        assert!(Json::parse("{} garbage").is_err());
        assert!(Json::parse("").is_err());
        assert!(Json::parse("[1,]").is_err());
    }

    /// Nesting beyond MAX_DEPTH fails instead of recursing unbounded.
    #[test]
    fn depth_cap_rejects_hostile_nesting() {
        let hostile = "[".repeat(MAX_DEPTH + 10) + &"]".repeat(MAX_DEPTH + 10);
        assert!(Json::parse(&hostile).is_err());
        let ok = "[".repeat(10) + &"]".repeat(10);
        assert!(Json::parse(&ok).is_ok());
    }

    /// Floats parse as Float and are rejected by integer accessors, matching
    /// serde_json-based patch validation (no coercion of 1.5 or 1e2).
    #[test]
    fn floats_are_rejected_by_integer_accessors() {
        let value = Json::parse(r#"{"n":1.5,"e":1e2,"i":-3,"u":7}"#).unwrap();
        assert_eq!(value.get("n").and_then(Json::as_u64), None);
        assert_eq!(value.get("n").and_then(Json::as_i64), None);
        assert_eq!(value.get("e").and_then(Json::as_u64), None);
        assert_eq!(value.get("i").and_then(Json::as_i64), Some(-3));
        assert_eq!(value.get("i").and_then(Json::as_u64), None);
        assert_eq!(value.get("u").and_then(Json::as_u64), Some(7));
        // Negative zero integer syntax is an integer, not a float.
        assert_eq!(Json::parse("-0").unwrap().as_i64(), Some(0));
        // Leading zeros are invalid JSON numbers.
        assert!(Json::parse("01").is_err());
    }

    /// Duplicate keys: last value wins, first position kept (serde Map parity).
    #[test]
    fn duplicate_keys_last_wins_first_position_kept() {
        let value = Json::parse(r#"{"a":1,"b":2,"a":3}"#).unwrap();
        assert_eq!(value.encode(), r#"{"a":3,"b":2}"#);
    }

    /// Pinned-fixture parity: a status-shaped payload encodes byte-identically
    /// to the serde_json-produced envelope shape (raw UTF-8, compact, ordered).
    #[test]
    fn envelope_shaped_payload_round_trips_byte_identically() {
        let text = r#"{"ok":true,"schema":"jiggler.cli.v1","command":"status","dry_run":false,"data":{"enabled":false,"pid":9182,"config_path":"C:\\Users\\x\\config.toml"},"error":null}"#;
        let value = Json::parse(text).unwrap();
        assert_eq!(value.encode(), text);
    }

    /// Builders and insert-replace semantics used by converted call sites.
    #[test]
    fn builders_and_insert_replace() {
        let mut value = Json::obj(vec![
            ("a".to_owned(), Json::u64(1)),
            ("b".to_owned(), Json::s("x")),
        ]);
        value.insert("a", Json::Bool(true));
        value["c"] = Json::from(3_i32);
        assert_eq!(value.encode(), r#"{"a":true,"b":"x","c":3}"#);
        assert_eq!(value["missing"], Json::Null);
    }

    /// Integer overflow falls back to Float rather than erroring, like serde_json.
    #[test]
    fn huge_integer_falls_back_to_float() {
        let value = Json::parse("99999999999999999999999999").unwrap();
        assert!(matches!(value, Json::Float(_)));
        assert_eq!(value.as_u64(), None);
    }

    /// Non-finite floats are rejected at parse (1e400 overflows f64) and a
    /// hand-built non-finite Float encodes as null, never invalid `inf`.
    #[test]
    fn non_finite_floats_never_parse_or_encode() {
        assert!(Json::parse("1e400").is_err());
        assert!(Json::parse("-1e400").is_err());
        assert_eq!(Json::Float(f64::INFINITY).encode(), "null");
        assert_eq!(Json::Float(f64::NAN).encode(), "null");
        assert_eq!(Json::parse("1.5").unwrap().encode(), "1.5");
    }

    /// A >=256 KiB single string (diagnostics-tail scale) parses and
    /// re-encodes at full size. Size-based sanity (not wall-clock): with
    /// the old validate-remainder-per-char parser this input is O(n^2);
    /// completing at all within the test budget proves the linear decode.
    #[test]
    fn large_single_string_parses_and_round_trips() {
        let body = "x".repeat(200 * 1024) + &"é".repeat(40 * 1024);
        let text = format!("\"{body}\"");
        assert!(text.len() >= 256 * 1024);
        let value = Json::parse(&text).unwrap();
        assert_eq!(value.as_str().unwrap().chars().count(), 240 * 1024);
        assert_eq!(value.encode(), text);
    }
}

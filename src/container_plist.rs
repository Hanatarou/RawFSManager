//! A small reader for XML property lists: the resource table of a DMG and
//! the `Info.plist` of a sparse bundle. It knows dictionaries, arrays,
//! strings, integers, booleans and base64 data, and skips what it does not
//! need (dates, reals). Nesting and input size are bounded.

use std::ops::Range;

const MAX_DEPTH: usize = 24;

/// One value of a property list.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Dict(Vec<(String, Value)>),
    Array(Vec<Value>),
    Str(String),
    Int(i64),
    /// Decoded bytes, and where their base64 text is in the input (so a
    /// caller can write new bytes of the same length in the same place).
    Data(Vec<u8>, Range<usize>),
    /// Reals and dates.
    Other,
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    /// An integer (also one written as a string, as some tools do).
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            Value::Str(s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    pub fn as_data(&self) -> Option<(&[u8], Range<usize>)> {
        match self {
            Value::Data(d, r) => Some((d, r.clone())),
            _ => None,
        }
    }
}

struct Parser<'a> {
    s: &'a [u8],
    at: usize,
}

type Res<T> = Result<T, &'static str>;

/// Parses the root value of the `<plist>` in `text`.
pub fn parse(text: &[u8]) -> Res<Value> {
    let mut p = Parser { s: text, at: 0 };
    let (name, _) = p.open_tag()?.ok_or("no plist element")?;
    if name != "plist" {
        return Err("not a property list");
    }
    p.value(0)
}

impl Parser<'_> {
    fn skip_space(&mut self) {
        while self.s.get(self.at).is_some_and(u8::is_ascii_whitespace) {
            self.at += 1;
        }
    }

    fn starts(&self, pat: &[u8]) -> bool {
        self.s[self.at..].starts_with(pat)
    }

    /// Skips a construct that ends with `end`.
    fn skip_until(&mut self, end: &[u8]) -> Res<()> {
        match self.s[self.at..].windows(end.len()).position(|w| w == end) {
            Some(i) => {
                self.at += i + end.len();
                Ok(())
            }
            None => Err("unterminated markup"),
        }
    }

    /// Moves past comments, declarations and spaces to the next `<`.
    fn next_markup(&mut self) -> Res<()> {
        loop {
            self.skip_space();
            if self.starts(b"<?") {
                self.skip_until(b"?>")?;
            } else if self.starts(b"<!--") {
                self.skip_until(b"-->")?;
            } else if self.starts(b"<!") {
                self.skip_until(b">")?;
            } else {
                return Ok(());
            }
        }
    }

    /// Reads a start tag; `Some((name, self_closing))`, `None` at the end.
    fn open_tag(&mut self) -> Res<Option<(String, bool)>> {
        self.next_markup()?;
        if self.at >= self.s.len() {
            return Ok(None);
        }
        if self.s[self.at] != b'<' || self.starts(b"</") {
            return Err("unexpected text");
        }
        let end = self.s[self.at..]
            .iter()
            .position(|&b| b == b'>')
            .ok_or("unterminated tag")?;
        let inner = &self.s[self.at + 1..self.at + end];
        self.at += end + 1;
        let closing = inner.last() == Some(&b'/');
        let inner = if closing { &inner[..inner.len() - 1] } else { inner };
        let name_end = inner
            .iter()
            .position(u8::is_ascii_whitespace)
            .unwrap_or(inner.len());
        let name = std::str::from_utf8(&inner[..name_end]).map_err(|_| "bad tag")?;
        Ok(Some((name.to_string(), closing)))
    }

    /// Reads the text up to `</name>` and returns it with its position.
    fn text_of(&mut self, name: &str) -> Res<(Range<usize>, &[u8])> {
        let start = self.at;
        let close = format!("</{name}>");
        self.skip_until(close.as_bytes())?;
        let end = self.at - close.len();
        Ok((start..end, &self.s[start..end]))
    }

    fn value(&mut self, depth: usize) -> Res<Value> {
        if depth > MAX_DEPTH {
            return Err("nesting too deep");
        }
        let (name, empty) = self.open_tag()?.ok_or("missing value")?;
        match name.as_str() {
            "dict" => {
                let mut items = Vec::new();
                if !empty {
                    loop {
                        self.next_markup()?;
                        if self.starts(b"</dict>") {
                            self.at += 7;
                            break;
                        }
                        let (k, _) = self.open_tag()?.ok_or("unterminated dict")?;
                        if k != "key" {
                            return Err("dict without a key");
                        }
                        let (_, raw) = self.text_of("key")?;
                        let key = unescape(raw)?;
                        let v = self.value(depth + 1)?;
                        items.push((key, v));
                    }
                }
                Ok(Value::Dict(items))
            }
            "array" => {
                let mut items = Vec::new();
                if !empty {
                    loop {
                        self.next_markup()?;
                        if self.starts(b"</array>") {
                            self.at += 8;
                            break;
                        }
                        items.push(self.value(depth + 1)?);
                    }
                }
                Ok(Value::Array(items))
            }
            "string" if empty => Ok(Value::Str(String::new())),
            "string" => {
                let (_, raw) = self.text_of("string")?;
                Ok(Value::Str(unescape(raw)?))
            }
            "integer" if !empty => {
                let (_, raw) = self.text_of("integer")?;
                let t = std::str::from_utf8(raw).map_err(|_| "bad integer")?.trim();
                let v = match t.strip_prefix("0x") {
                    Some(h) => i64::from_str_radix(h, 16),
                    None => t.parse(),
                };
                Ok(Value::Int(v.map_err(|_| "bad integer")?))
            }
            // No reader needs the value of these.
            "true" | "false" => Ok(Value::Other),
            "data" if empty => Ok(Value::Data(Vec::new(), self.at..self.at)),
            "data" => {
                let (span, raw) = self.text_of("data")?;
                Ok(Value::Data(base64(raw)?, span))
            }
            "real" | "date" => {
                if !empty {
                    self.text_of(&name)?;
                }
                Ok(Value::Other)
            }
            _ => Err("unknown element"),
        }
    }
}

fn unescape(raw: &[u8]) -> Res<String> {
    let s = std::str::from_utf8(raw).map_err(|_| "text is not UTF-8")?;
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i + 1..];
        let end = rest.find(';').ok_or("bad entity")?;
        let ent = &rest[..end];
        match ent {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                let n = match ent.strip_prefix("#x") {
                    Some(h) => u32::from_str_radix(h, 16),
                    None => ent.strip_prefix('#').ok_or("bad entity")?.parse(),
                };
                out.push(char::from_u32(n.map_err(|_| "bad entity")?).ok_or("bad entity")?);
            }
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn b64_value(c: u8) -> Option<u32> {
    match c {
        b'A'..=b'Z' => Some(u32::from(c - b'A')),
        b'a'..=b'z' => Some(u32::from(c - b'a') + 26),
        b'0'..=b'9' => Some(u32::from(c - b'0') + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Base64 text (white space allowed anywhere) to bytes.
pub fn base64(text: &[u8]) -> Res<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut acc = 0u32;
    let mut n = 0u32;
    let mut pad = 0u32;
    for &c in text.iter().filter(|c| !c.is_ascii_whitespace()) {
        if c == b'=' {
            pad += 1;
            continue;
        }
        if pad > 0 {
            return Err("bad base64");
        }
        acc = (acc << 6) | b64_value(c).ok_or("bad base64")?;
        n += 1;
        if n == 4 {
            out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8, acc as u8]);
            acc = 0;
            n = 0;
        }
    }
    match (n, pad) {
        (0, 0) => {}
        (2, 0 | 2) => out.push((acc >> 4) as u8),
        (3, 0 | 1) => out.extend_from_slice(&[(acc >> 10) as u8, (acc >> 2) as u8]),
        _ => return Err("bad base64"),
    }
    Ok(out)
}

/// Bytes to base64 text without line breaks.
pub fn base64_encode(data: &[u8]) -> Vec<u8> {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let v = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        out.push(A[(v >> 18) as usize & 63]);
        out.push(A[(v >> 12) as usize & 63]);
        out.push(if c.len() > 1 { A[(v >> 6) as usize & 63] } else { b'=' });
        out.push(if c.len() > 2 { A[v as usize & 63] } else { b'=' });
    }
    out
}

/// `text` (the base64 of a data element, with any white space it had) with
/// `data` written in place of the old bytes, keeping every white space where
/// it was. `data` must be as long as the old bytes were.
pub fn reencode(text: &[u8], data: &[u8]) -> Res<Vec<u8>> {
    let enc = base64_encode(data);
    if enc.len() != text.iter().filter(|c| !c.is_ascii_whitespace()).count() {
        return Err("data length changed");
    }
    let mut next = enc.into_iter();
    Ok(text
        .iter()
        .map(|&c| {
            if c.is_ascii_whitespace() {
                c
            } else {
                next.next().unwrap_or(c)
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>resource-fork</key>
	<dict>
		<key>blkx</key>
		<array>
			<dict>
				<key>Attributes</key><string>0x0050</string>
				<key>CFName</key><string>disk image (Apple_HFS : 3) &amp; &#x41;</string>
				<key>Data</key>
				<data>
				SGVs
				bG8=
				</data>
				<key>ID</key><string>-1</string>
			</dict>
		</array>
	</dict>
	<key>n</key><integer>512</integer>
	<key>flag</key><true/>
	<key>empty</key><dict/>
	<key>when</key><date>2020-01-01T00:00:00Z</date>
</dict>
</plist>"#;

    #[test]
    fn parses_a_dmg_style_plist() {
        let v = parse(SAMPLE.as_bytes()).unwrap();
        let blkx = v.get("resource-fork").unwrap().get("blkx").unwrap();
        let e = &blkx.as_array().unwrap()[0];
        assert_eq!(e.get("ID").unwrap().as_int(), Some(-1));
        assert_eq!(
            e.get("CFName").unwrap().as_str(),
            Some("disk image (Apple_HFS : 3) & A")
        );
        let (d, span) = e.get("Data").unwrap().as_data().unwrap();
        assert_eq!(d, b"Hello");
        assert_eq!(
            reencode(&SAMPLE.as_bytes()[span], b"World").unwrap(),
            b"\n\t\t\t\tV29y\n\t\t\t\tbGQ=\n\t\t\t\t"
        );
        assert_eq!(v.get("n").unwrap().as_int(), Some(512));
        assert_eq!(v.get("flag"), Some(&Value::Other));
        assert_eq!(v.get("empty"), Some(&Value::Dict(Vec::new())));
    }

    #[test]
    fn base64_round_trip() {
        for n in 0..40usize {
            let d: Vec<u8> = (0..n).map(|i| (i * 37 + 5) as u8).collect();
            assert_eq!(base64(&base64_encode(&d)).unwrap(), d);
        }
        assert!(base64(b"ab!d").is_err());
        assert!(base64(b"a").is_err());
        assert!(base64(b"ab=c").is_err());
    }

    #[test]
    fn bad_input_is_an_error() {
        let mut deep = String::from("<plist>");
        for _ in 0..100 {
            deep.push_str("<array>");
        }
        assert!(parse(deep.as_bytes()).is_err());
        for t in ["", "<plist>", "<plist><dict><key>a", "<plist><dict><string>x</string></dict></plist>", "<x/>", "<plist><integer>zz</integer></plist>", "<plist><string>&bogus;</string></plist>"] {
            assert!(parse(t.as_bytes()).is_err(), "{t}");
        }
    }
}

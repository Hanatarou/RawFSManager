//! The JSON of a LUKS2 header: a small reader for hostile input.

// ------------------------------------------------------------------- JSON

#[derive(Debug, Clone)]
pub(super) enum J {
    Null,
    /// true or false (no field read here is one).
    Bool,
    Num(f64),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

impl J {
    pub(super) fn get(&self, k: &str) -> Option<&J> {
        match self {
            J::Obj(v) => v.iter().find(|x| x.0 == k).map(|x| &x.1),
            _ => None,
        }
    }
    pub(super) fn str(&self) -> Option<&str> {
        match self {
            J::Str(s) => Some(s),
            _ => None,
        }
    }
    /// LUKS2 writes 64-bit numbers as strings.
    pub(super) fn u64(&self) -> Option<u64> {
        match self {
            // a number above 2^53 is not held exactly by an f64
            J::Num(n) if (0.0..=9_007_199_254_740_992.0).contains(n) && n.fract() == 0.0 => {
                Some(*n as u64)
            }
            J::Str(s) => s.parse().ok(),
            _ => None,
        }
    }
    pub(super) fn items(&self) -> Vec<&J> {
        match self {
            J::Arr(a) => a.iter().collect(),
            _ => Vec::new(),
        }
    }
}

pub(super) struct JP<'a> {
    pub(super) b: &'a [u8],
    pub(super) i: usize,
}

impl JP<'_> {
    /// A string, from its opening quote.
    fn string(&mut self) -> Option<J> {
        self.i += 1;
        let mut s = Vec::new();
        loop {
            let c = *self.b.get(self.i)?;
            self.i += 1;
            match c {
                b'"' => return Some(J::Str(String::from_utf8(s).ok()?)),
                b'\\' => self.escape(&mut s)?,
                o => s.push(o),
            }
        }
    }

    /// What follows a backslash in a string.
    fn escape(&mut self, s: &mut Vec<u8>) -> Option<()> {
        let e = *self.b.get(self.i)?;
        self.i += 1;
        match e {
            b'n' => s.push(b'\n'),
            b't' => s.push(b'\t'),
            b'r' => s.push(b'\r'),
            b'b' => s.push(8),
            b'f' => s.push(12),
            b'u' => {
                let c = self.unicode()?;
                let mut tmp = [0u8; 4];
                s.extend_from_slice(c.encode_utf8(&mut tmp).as_bytes());
            }
            o => s.push(o),
        }
        Some(())
    }

    /// The character of a `\u` escape.
    fn unicode(&mut self) -> Option<char> {
        let mut code = self.hex4()?;
        // A character past the BMP is written as a surrogate pair.
        if (0xD800..0xDC00).contains(&code) {
            if self.b.get(self.i..self.i + 2) != Some(b"\\u") {
                return None;
            }
            self.i += 2;
            let low = self.hex4()?;
            if !(0xDC00..0xE000).contains(&low) {
                return None;
            }
            code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
        }
        char::from_u32(code)
    }

    /// The four hex digits of a `\u` escape.
    fn hex4(&mut self) -> Option<u32> {
        let h = std::str::from_utf8(self.b.get(self.i..self.i + 4)?).ok()?;
        self.i += 4;
        u32::from_str_radix(h, 16).ok()
    }

    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    pub(super) fn val(&mut self, depth: u32) -> Option<J> {
        if depth > 32 {
            return None;
        }
        self.ws();
        match *self.b.get(self.i)? {
            b'{' => {
                self.i += 1;
                let mut v = Vec::new();
                loop {
                    self.ws();
                    if self.b.get(self.i) == Some(&b'}') {
                        self.i += 1;
                        return Some(J::Obj(v));
                    }
                    if !v.is_empty() {
                        if self.b.get(self.i) != Some(&b',') {
                            return None;
                        }
                        self.i += 1;
                        self.ws();
                    }
                    let J::Str(k) = self.val(depth + 1)? else {
                        return None;
                    };
                    self.ws();
                    if self.b.get(self.i) != Some(&b':') {
                        return None;
                    }
                    self.i += 1;
                    v.push((k, self.val(depth + 1)?));
                }
            }
            b'[' => {
                self.i += 1;
                let mut v = Vec::new();
                loop {
                    self.ws();
                    if self.b.get(self.i) == Some(&b']') {
                        self.i += 1;
                        return Some(J::Arr(v));
                    }
                    if !v.is_empty() {
                        if self.b.get(self.i) != Some(&b',') {
                            return None;
                        }
                        self.i += 1;
                    }
                    v.push(self.val(depth + 1)?);
                }
            }
            b'"' => self.string(),
            b't' if self.b[self.i..].starts_with(b"true") => {
                self.i += 4;
                Some(J::Bool)
            }
            b'f' if self.b[self.i..].starts_with(b"false") => {
                self.i += 5;
                Some(J::Bool)
            }
            b'n' if self.b[self.i..].starts_with(b"null") => {
                self.i += 4;
                Some(J::Null)
            }
            _ => {
                let s = self.i;
                while self.i < self.b.len()
                    && (self.b[self.i].is_ascii_digit() || b"+-.eE".contains(&self.b[self.i]))
                {
                    self.i += 1;
                }
                std::str::from_utf8(&self.b[s..self.i]).ok()?.parse().ok().map(J::Num)
            }
        }
    }
}

pub(super) fn b64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

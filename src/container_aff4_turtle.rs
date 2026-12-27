//! The subset of Turtle an AFF4 volume's `information.turtle` uses: `@prefix`
//! lines, subjects with `;` and `,` lists, IRIs, prefixed names, `a`, quoted
//! literals (with a datatype or language tag, which are dropped) and bare
//! numbers. Blank nodes and collections are not part of AFF4 metadata and are
//! refused.

use std::collections::HashMap;

/// An object of a triple.
#[derive(Clone, PartialEq, Debug)]
pub(super) enum Obj {
    Iri(String),
    Lit(String),
}

#[derive(Debug)]
pub(super) struct Triple {
    pub(super) s: String,
    pub(super) p: String,
    pub(super) o: Obj,
}

pub(super) const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

struct Parser<'a> {
    t: &'a [u8],
    at: usize,
    prefixes: HashMap<String, String>,
    base: String,
    out: Vec<Triple>,
}

type Res<T> = Result<T, &'static str>;

/// The triples of a document.
pub(super) fn parse(text: &str) -> Res<Vec<Triple>> {
    let mut p = Parser {
        t: text.as_bytes(),
        at: 0,
        prefixes: HashMap::new(),
        base: String::new(),
        out: Vec::new(),
    };
    loop {
        p.skip();
        if p.at >= p.t.len() {
            return Ok(p.out);
        }
        if p.t[p.at] == b'@' {
            p.directive()?;
        } else if p.word_is(b"PREFIX") {
            p.at += 6;
            p.prefix_decl()?;
        } else {
            p.statement()?;
        }
    }
}

/// The full form of `iri`, which the document may write relative to its
/// `@base` (RFC 3986). Without a base it stays as written.
fn resolve(base: &str, iri: &str) -> String {
    let scheme = iri.split(['/', '?', '#']).next().is_some_and(|s| s.contains(':'));
    let Some((name, rest)) = base.split_once("://") else { return iri.to_string() };
    if scheme {
        iri.to_string()
    } else if iri.is_empty() || iri.starts_with('#') {
        format!("{base}{iri}")
    } else if iri.starts_with("//") {
        format!("{name}:{iri}")
    } else if iri.starts_with('/') {
        let host = rest.split('/').next().unwrap_or(rest);
        format!("{name}://{host}{iri}")
    } else {
        let folder = match rest.rfind('/') {
            Some(end) => &rest[..end],
            None => rest,
        };
        format!("{name}://{folder}/{iri}")
    }
}

impl Parser<'_> {
    /// Skips spaces and comments.
    fn skip(&mut self) {
        while let Some(&c) = self.t.get(self.at) {
            if c == b'#' {
                while self.t.get(self.at).is_some_and(|&c| c != b'\n') {
                    self.at += 1;
                }
            } else if c.is_ascii_whitespace() {
                self.at += 1;
            } else {
                break;
            }
        }
    }

    fn word_is(&self, w: &[u8]) -> bool {
        self.t.get(self.at..self.at + w.len()) == Some(w)
            && self.t.get(self.at + w.len()).is_some_and(|c| c.is_ascii_whitespace())
    }

    fn expect(&mut self, c: u8) -> Res<()> {
        self.skip();
        if self.t.get(self.at) == Some(&c) {
            self.at += 1;
            Ok(())
        } else {
            Err("turtle syntax error")
        }
    }

    fn directive(&mut self) -> Res<()> {
        self.at += 1;
        if self.word_is(b"prefix") {
            self.at += 6;
            self.prefix_decl()?;
            self.expect(b'.')
        } else if self.word_is(b"base") {
            self.at += 4;
            self.skip();
            self.base = self.iri_ref()?;
            self.expect(b'.')
        } else {
            Err("turtle directive is not supported")
        }
    }

    /// `name: <iri>` after the keyword.
    fn prefix_decl(&mut self) -> Res<()> {
        self.skip();
        let start = self.at;
        while self.t.get(self.at).is_some_and(|&c| c != b':' && !c.is_ascii_whitespace()) {
            self.at += 1;
        }
        let name = String::from_utf8_lossy(&self.t[start..self.at]).into_owned();
        self.expect(b':')?;
        self.skip();
        let iri = self.iri_ref()?;
        self.prefixes.insert(name, iri);
        Ok(())
    }

    fn iri_ref(&mut self) -> Res<String> {
        if self.t.get(self.at) != Some(&b'<') {
            return Err("turtle syntax error");
        }
        let start = self.at + 1;
        let len = self.t[start..]
            .iter()
            .position(|&c| c == b'>')
            .ok_or("turtle IRI is not closed")?;
        self.at = start + len + 1;
        Ok(resolve(&self.base, &String::from_utf8_lossy(&self.t[start..start + len])))
    }

    /// A subject or predicate or object that is an IRI or a prefixed name.
    fn name(&mut self) -> Res<String> {
        self.skip();
        match self.t.get(self.at) {
            Some(b'<') => self.iri_ref(),
            Some(_) => {
                let start = self.at;
                while self
                    .t
                    .get(self.at)
                    .is_some_and(|&c| !c.is_ascii_whitespace() && !b";,()[]\"'<>".contains(&c))
                {
                    self.at += 1;
                }
                // A trailing dot ends the statement.
                while self.at > start && self.t[self.at - 1] == b'.' {
                    self.at -= 1;
                }
                let word = std::str::from_utf8(&self.t[start..self.at]).map_err(|_| "turtle syntax error")?;
                if word == "a" {
                    return Ok(RDF_TYPE.to_string());
                }
                let (pfx, local) = word.split_once(':').ok_or("turtle name has no prefix")?;
                let base = self.prefixes.get(pfx).ok_or("turtle prefix is not declared")?;
                Ok(format!("{base}{local}"))
            }
            None => Err("turtle ends inside a statement"),
        }
    }

    fn object(&mut self) -> Res<Obj> {
        self.skip();
        match self.t.get(self.at) {
            Some(b'"') => {
                let s = self.string()?;
                // A datatype or language tag follows the literal.
                if self.t.get(self.at) == Some(&b'^') && self.t.get(self.at + 1) == Some(&b'^') {
                    self.at += 2;
                    self.name()?;
                } else if self.t.get(self.at) == Some(&b'@') {
                    while self.t.get(self.at).is_some_and(|&c| !c.is_ascii_whitespace() && !b";,.".contains(&c)) {
                        self.at += 1;
                    }
                }
                Ok(Obj::Lit(s))
            }
            Some(b'[' | b'(') => Err("turtle blank nodes are not supported"),
            Some(c) if c.is_ascii_digit() || *c == b'-' || *c == b'+' => {
                let start = self.at;
                while self.t.get(self.at).is_some_and(|&c| c.is_ascii_alphanumeric() || b"+-.".contains(&c)) {
                    self.at += 1;
                }
                while self.at > start && self.t[self.at - 1] == b'.' {
                    self.at -= 1;
                }
                Ok(Obj::Lit(String::from_utf8_lossy(&self.t[start..self.at]).into_owned()))
            }
            _ => {
                for word in ["true", "false"] {
                    if self.word_end(word) {
                        self.at += word.len();
                        return Ok(Obj::Lit(word.to_string()));
                    }
                }
                self.name().map(Obj::Iri)
            }
        }
    }

    /// Whether `word` is here, followed by something that ends a word.
    fn word_end(&self, word: &str) -> bool {
        self.t.get(self.at..self.at + word.len()) == Some(word.as_bytes())
            && self
                .t
                .get(self.at + word.len())
                .is_none_or(|c| c.is_ascii_whitespace() || b";,.".contains(c))
    }

    /// A quoted string (`"..."` or `"""..."""`) with its escapes.
    fn string(&mut self) -> Res<String> {
        let long = self.t.get(self.at..self.at + 3) == Some(b"\"\"\"");
        self.at += if long { 3 } else { 1 };
        let mut out: Vec<u8> = Vec::new();
        loop {
            let c = *self.t.get(self.at).ok_or("turtle string is not closed")?;
            self.at += 1;
            match c {
                b'"' if !long => break,
                b'"' if self.t.get(self.at..self.at + 2) == Some(b"\"\"") => {
                    self.at += 2;
                    break;
                }
                b'\\' => {
                    let e = *self.t.get(self.at).ok_or("turtle string is not closed")?;
                    self.at += 1;
                    out.push(match e {
                        b'n' => b'\n',
                        b't' => b'\t',
                        b'r' => b'\r',
                        b'b' => 0x08,
                        b'f' => 0x0c,
                        b'"' | b'\'' | b'\\' => e,
                        b'u' | b'U' => {
                            let c = self.code_point(if e == b'u' { 4 } else { 8 })?;
                            out.extend_from_slice(c.encode_utf8(&mut [0u8; 4]).as_bytes());
                            continue;
                        }
                        _ => return Err("unknown escape in a turtle string"),
                    });
                }
                b'\n' if !long => return Err("turtle string is not closed"),
                _ => out.push(c),
            }
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// The character of a `\u` or `\U` escape of `digits` hex digits.
    fn code_point(&mut self, digits: usize) -> Res<char> {
        let c = self
            .t
            .get(self.at..self.at + digits)
            .and_then(|d| std::str::from_utf8(d).ok())
            .filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|d| u32::from_str_radix(d, 16).ok())
            .and_then(char::from_u32)
            .ok_or("unknown escape in a turtle string")?;
        self.at += digits;
        Ok(c)
    }

    /// `subject verb object (, object)* (; verb object ...)* .`
    fn statement(&mut self) -> Res<()> {
        let s = self.name()?;
        loop {
            let p = self.name()?;
            loop {
                let o = self.object()?;
                self.out.push(Triple { s: s.clone(), p: p.clone(), o });
                self.skip();
                if self.t.get(self.at) == Some(&b',') {
                    self.at += 1;
                } else {
                    break;
                }
            }
            self.skip();
            match self.t.get(self.at) {
                Some(b';') => {
                    // Several semicolons and a last one before the dot are allowed.
                    while self.t.get(self.at) == Some(&b';') {
                        self.at += 1;
                        self.skip();
                    }
                    if self.t.get(self.at) == Some(&b'.') {
                        self.at += 1;
                        return Ok(());
                    }
                }
                Some(b'.') => {
                    self.at += 1;
                    return Ok(());
                }
                _ => return Err("turtle syntax error"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evimetry_style_document() {
        let doc = r#"
@prefix :      <aff4://685e> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix aff4:  <http://aff4.org/Schema#> .

<aff4://c215>
        a                          aff4:ImageStream ;
        aff4:chunkSize             "32768"^^xsd:int ;
        aff4:compressionMethod     <http://code.google.com/p/snappy/> ;
        aff4:hash                  "fb"^^aff4:SHA1 , "d5"^^aff4:MD5 ;
        aff4:stored                : ;
        aff4:notes "line \"one\"\n" .

:       a                  aff4:ZipVolume ;
        aff4:contains      <aff4://c1a6> , <aff4://c215> ;
        aff4:size 12 ;
        aff4:flag true .
"#;
        let t = parse(doc).unwrap();
        assert_eq!(t.len(), 12);
        assert_eq!(t[0].p, RDF_TYPE);
        assert_eq!(t[0].o, Obj::Iri("http://aff4.org/Schema#ImageStream".into()));
        assert_eq!(t[1].o, Obj::Lit("32768".into()));
        assert_eq!(t[2].o, Obj::Iri("http://code.google.com/p/snappy/".into()));
        assert_eq!(t[5].o, Obj::Iri("aff4://685e".into()));
        assert_eq!(t[6].o, Obj::Lit("line \"one\"\n".into()));
        assert_eq!(t[7].s, "aff4://685e");
        assert_eq!(t[9].o, Obj::Iri("aff4://c215".into()));
        assert_eq!(t[10].o, Obj::Lit("12".into()));
        assert_eq!(t[11].o, Obj::Lit("true".into()));
    }

    #[test]
    fn bad_documents_are_errors() {
        assert!(parse("<a> <b> <c>").is_err());
        assert!(parse("<a> x:y <c> .").is_err());
        assert!(parse("<a> <b> [ <c> <d> ] .").is_err());
        assert!(parse("<a> <b> \"open").is_err());
        assert!(parse("@prefix a <x> .").is_err());
        assert!(parse("").unwrap().is_empty());
    }
}

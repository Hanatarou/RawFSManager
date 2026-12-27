//! The search of the volume on screen: what a term means and how it is
//! matched, with no volume in it (the walk is in `app_search.rs`).
//!
//! A term is a wildcard pattern (`*` any run, `?` one character) or, when
//! asked, a regular expression. Case is ignored. It is looked for in the
//! names of files and folders, in their whole path when the term has a
//! slash, or in the contents of the files.
//!
//! - Wildcard with `*` or `?`: the whole name (or path) has to fit it. A
//!   path pattern that does not start with `/` may start anywhere in it.
//! - Plain text (no wildcard): found anywhere in the name or path.
//! - Regular expression: found anywhere (use `^` and `$` to anchor).
//! - Contents: the term is found anywhere in the bytes of a file, read in
//!   blocks; a match longer than [`OVERLAP`] bytes that spans two blocks is
//!   not seen.

use regex::bytes::Regex as BytesRegex;
use regex::{Regex, RegexBuilder};

/// Bytes of a block kept for the next one, so a short match on the edge of
/// two blocks is still found.
pub const OVERLAP: usize = 4096;

/// Bytes read at a time when searching contents.
pub const BLOCK: usize = 1 << 20;

/// What to look for and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    /// The text typed.
    pub term: String,
    /// The term is a regular expression (otherwise a wildcard pattern).
    pub regex: bool,
    /// Look in the contents of the files, not in the names.
    pub content: bool,
}

/// A query ready to be run.
pub struct Matcher {
    /// Names and paths (unused for contents).
    text: Option<Regex>,
    /// Contents.
    bytes: Option<BytesRegex>,
    /// The term has a slash: compare with the whole path.
    by_path: bool,
}

/// Turns a wildcard pattern into a regular expression.
fn wild_to_regex(term: &str, whole: bool, by_path: bool) -> String {
    let has_wild = term.contains(['*', '?']);
    let mut out = String::new();
    if has_wild && whole {
        out.push('^');
        // A path pattern that is not absolute may start anywhere.
        if by_path && !term.starts_with(['/', '\\']) {
            out.push_str(".*");
        }
    }
    for c in term.chars() {
        match c {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            '\\' if by_path => out.push('/'),
            c => out.push_str(&regex::escape(c.encode_utf8(&mut [0; 4]))),
        }
    }
    if has_wild && whole {
        out.push('$');
    }
    out
}

impl Matcher {
    /// Compiles `q`; the error is the reason the term is not valid.
    pub fn new(q: &Query) -> Result<Matcher, String> {
        let term = q.term.trim();
        if term.is_empty() {
            return Err("empty".into());
        }
        // In a regular expression a backslash is an escape, not a separator.
        let by_path = !q.content && term.contains(if q.regex { &['/'][..] } else { &['/', '\\'][..] });
        let pattern = if q.regex {
            term.to_string()
        } else {
            wild_to_regex(term, !q.content, by_path)
        };
        // `.` also crosses line ends when the contents are searched.
        let flags = if q.content { "(?s)" } else { "" };
        let pattern = format!("{flags}{pattern}");
        let err = |e: regex::Error| e.to_string();
        if q.content {
            let r = regex::bytes::RegexBuilder::new(&pattern)
                .case_insensitive(true)
                .size_limit(10 << 20)
                .build()
                .map_err(err)?;
            Ok(Matcher { text: None, bytes: Some(r), by_path: false })
        } else {
            let r = RegexBuilder::new(&pattern)
                .case_insensitive(true)
                .size_limit(10 << 20)
                .build()
                .map_err(err)?;
            Ok(Matcher { text: Some(r), bytes: None, by_path })
        }
    }

    /// Whether the contents are what is searched.
    pub fn is_content(&self) -> bool {
        self.bytes.is_some()
    }

    /// Whether the entry `name` at `path` (absolute, `/` separated) fits.
    pub fn name_fits(&self, name: &str, path: &str) -> bool {
        self.text.as_ref().is_some_and(|r| r.is_match(if self.by_path { path } else { name }))
    }

    /// Whether `block` holds the term.
    pub fn bytes_fit(&self, block: &[u8]) -> bool {
        self.bytes.as_ref().is_some_and(|r| r.is_match(block))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(term: &str, regex: bool, content: bool) -> Matcher {
        Matcher::new(&Query { term: term.into(), regex, content }).unwrap()
    }

    fn name(mt: &Matcher, n: &str) -> bool {
        mt.name_fits(n, &format!("/a/b/{n}"))
    }

    #[test]
    fn plain_text_is_found_anywhere_and_ignores_case() {
        let mt = m("report", false, false);
        assert!(name(&mt, "Annual-REPORT-2023.pdf"));
        assert!(!name(&mt, "readme"));
    }

    #[test]
    fn a_wildcard_has_to_fit_the_whole_name() {
        let mt = m("*.jpg", false, false);
        assert!(name(&mt, "a.JPG"));
        assert!(!name(&mt, "a.jpg.bak"));
        let mt = m("rep?rt*", false, false);
        assert!(name(&mt, "report.txt"));
        assert!(!name(&mt, "my-report.txt"));
    }

    #[test]
    fn special_characters_of_regex_are_plain_in_a_wildcard() {
        let mt = m("a+b(1).txt", false, false);
        assert!(name(&mt, "a+b(1).txt"));
        assert!(!name(&mt, "aab1.txt"));
    }

    #[test]
    fn a_slash_makes_the_term_match_the_path() {
        let mt = m("fotos/2023/*.jpg", false, false);
        assert!(mt.name_fits("x.jpg", "/home/u/fotos/2023/x.jpg"));
        assert!(!mt.name_fits("x.jpg", "/home/u/fotos/2022/x.jpg"));
        let mt = m("/fotos/*", false, false);
        assert!(mt.name_fits("x", "/fotos/x"));
        assert!(!mt.name_fits("x", "/home/fotos/x"));
        let mt = m("fotos/2023", false, false);
        assert!(mt.name_fits("x.jpg", "/home/u/fotos/2023/x.jpg"));
        let mt = m("fotos\\2023\\*", false, false);
        assert!(mt.name_fits("x", "/a/fotos/2023/x"));
    }

    #[test]
    fn a_regex_is_found_anywhere_unless_anchored() {
        let mt = m(r"\d{4}-\d{2}", true, false);
        assert!(name(&mt, "backup-2023-11.tar"));
        assert!(!name(&mt, "backup.tar"));
        let mt = m(r"^[a-c]+\.txt$", true, false);
        assert!(name(&mt, "abc.txt"));
        assert!(!name(&mt, "abcd.txt"));
        let mt = m(r"^/home/.*/\.ssh/", true, false);
        assert!(mt.name_fits("id_rsa", "/home/u/.ssh/id_rsa"));
        assert!(!mt.name_fits("id_rsa", "/root/.ssh/id_rsa"));
    }

    #[test]
    fn bad_terms_say_why() {
        assert!(Matcher::new(&Query { term: "(".into(), regex: true, content: false }).is_err());
        assert!(Matcher::new(&Query { term: "  ".into(), regex: false, content: false }).is_err());
    }

    #[test]
    fn contents_are_searched_as_bytes() {
        let mt = m("pass*word", false, true);
        assert!(mt.is_content());
        assert!(mt.bytes_fit(b"\x00\x01My PASSxyzWORD=1\xff"));
        assert!(!mt.bytes_fit(b"nothing here"));
        let mt = m("n.t.i.g", true, true);
        assert!(mt.bytes_fit(b"nothing"));
        // A wildcard crosses line ends in contents.
        let mt = m("a*z", false, true);
        assert!(mt.bytes_fit(b"a\nb\nz"));
    }
}

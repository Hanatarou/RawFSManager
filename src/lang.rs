//! Localization layer.
//!
//! Dictionaries live in `lang/<locale>.toml` and are embedded at compile
//! time. At runtime an external `lang/<locale>.toml` next to the executable
//! overrides the embedded strings — the same portable scheme used by the
//! reference project. English (`en-US`) is the fallback for missing keys.

use std::collections::HashMap;

/// Locale tags supported by the embedded dictionaries, in menu order.
pub const SUPPORTED: &[&str] = &[
    "en-US", "pt-BR", "es-ES", "fr-FR", "de-DE", "it-IT", "nl-NL", "ru-RU", "zh-CN", "ja-JP",
    "hi-IN", "ar-SA", "bn-BD", "id-ID", "tr-TR", "ko-KR", "vi-VN", "pl-PL", "uk-UA", "zh-TW", "pt-PT", "he-IL", "th-TH", "cs-CZ", "sv-SE", "fa-IR",
];

/// Names shown in the language menu, in each language itself.
pub const DISPLAY_NAMES: &[&str] = &[
    "English",
    "Português (Brasil)",
    "Español",
    "Français",
    "Deutsch",
    "Italiano",
    "Nederlands",
    "Русский",
    "中文（简体）",
    "日本語",
    "हिन्दी",
    "العربية",
    "বাংলা",
    "Bahasa Indonesia",
    "Türkçe",
    "한국어",
    "Tiếng Việt",
    "Polski",
    "Українська",
    "中文（繁體）",
    "Português (Portugal)",
    "עברית",
    "ไทย",
    "Čeština",
    "Svenska",
    "فارسی",
];

// The language files, deflated by `build.rs` (OUT_DIR/lang/<tag>.z): the executable carries
// them compressed and unpacks the two it needs when a language is loaded.
const EMBEDDED_EN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/en-US.z"));
const EMBEDDED_PT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/pt-BR.z"));
const EMBEDDED_ES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/es-ES.z"));
const EMBEDDED_FR: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/fr-FR.z"));
const EMBEDDED_DE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/de-DE.z"));
const EMBEDDED_IT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/it-IT.z"));
const EMBEDDED_NL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/nl-NL.z"));
const EMBEDDED_RU: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/ru-RU.z"));
const EMBEDDED_ZH: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/zh-CN.z"));
const EMBEDDED_JA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/ja-JP.z"));
const EMBEDDED_HI: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/hi-IN.z"));
const EMBEDDED_AR: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/ar-SA.z"));
const EMBEDDED_BN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/bn-BD.z"));
const EMBEDDED_ID: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/id-ID.z"));
const EMBEDDED_TR: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/tr-TR.z"));
const EMBEDDED_KO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/ko-KR.z"));
const EMBEDDED_VI: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/vi-VN.z"));
const EMBEDDED_PL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/pl-PL.z"));
const EMBEDDED_UK: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/uk-UA.z"));
const EMBEDDED_ZH_TW: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/zh-TW.z"));
const EMBEDDED_PT_PT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/pt-PT.z"));
const EMBEDDED_HE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/he-IL.z"));
const EMBEDDED_TH: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/th-TH.z"));
const EMBEDDED_CS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/cs-CZ.z"));
const EMBEDDED_SV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/sv-SE.z"));
const EMBEDDED_FA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lang/fa-IR.z"));

/// The compressed file of `locale`; English for a tag without one.
fn compressed(locale: &str) -> &'static [u8] {
    match locale {
        "pt-BR" => EMBEDDED_PT,
        "es-ES" => EMBEDDED_ES,
        "fr-FR" => EMBEDDED_FR,
        "de-DE" => EMBEDDED_DE,
        "it-IT" => EMBEDDED_IT,
        "nl-NL" => EMBEDDED_NL,
        "ru-RU" => EMBEDDED_RU,
        "zh-CN" => EMBEDDED_ZH,
        "ja-JP" => EMBEDDED_JA,
        "hi-IN" => EMBEDDED_HI,
        "ar-SA" => EMBEDDED_AR,
        "bn-BD" => EMBEDDED_BN,
        "id-ID" => EMBEDDED_ID,
        "tr-TR" => EMBEDDED_TR,
        "ko-KR" => EMBEDDED_KO,
        "vi-VN" => EMBEDDED_VI,
        "pl-PL" => EMBEDDED_PL,
        "uk-UA" => EMBEDDED_UK,
        "zh-TW" => EMBEDDED_ZH_TW,
        "pt-PT" => EMBEDDED_PT_PT,
        "he-IL" => EMBEDDED_HE,
        "th-TH" => EMBEDDED_TH,
        "cs-CZ" => EMBEDDED_CS,
        "sv-SE" => EMBEDDED_SV,
        "fa-IR" => EMBEDDED_FA,
        _ => EMBEDDED_EN,
    }
}

fn unpack(z: &[u8]) -> Option<String> {
    String::from_utf8(miniz_oxide::inflate::decompress_to_vec_zlib(z).ok()?).ok()
}

/// The text of the embedded file of `locale`. A file that does not unpack gives English; if
/// English does not either (it cannot with a build that went through), nothing.
fn embedded(locale: &str) -> String {
    unpack(compressed(locale))
        .or_else(|| unpack(EMBEDDED_EN))
        .unwrap_or_default()
}

/// Largest translation file read from beside the program.
const MAX_LANG_BYTES: usize = 4 << 20;

/// A loaded dictionary.
#[derive(Debug, Clone)]
pub struct Lang {
    /// The locale tag this dictionary was loaded for.
    #[cfg(test)]
    tag: String,
    strings: HashMap<String, String>,
    /// The engine's error messages, as the engine writes them (English).
    errors: Vec<Pattern>,
}

/// A message with numbered holes: the literal pieces around them.
#[derive(Debug, Clone)]
struct Pattern {
    key: String,
    /// One more than `holes`.
    lits: Vec<String>,
    holes: Vec<usize>,
}

impl Pattern {
    fn new(key: &str, template: &str) -> Pattern {
        let (mut lits, mut holes) = (vec![String::new()], Vec::new());
        let mut rest = template;
        while let Some(c) = rest.chars().next() {
            let hole = rest.strip_prefix('{').and_then(|t| {
                let j = t.find('}')?;
                Some((t[..j].parse::<usize>().ok()?, &t[j + 1..]))
            });
            if let Some((n, after)) = hole {
                holes.push(n);
                lits.push(String::new());
                rest = after;
            } else {
                if let Some(last) = lits.last_mut() {
                    last.push(c);
                }
                rest = &rest[c.len_utf8()..];
            }
        }
        Pattern {
            key: key.to_string(),
            lits,
            holes,
        }
    }

    fn literal_len(&self) -> usize {
        self.lits.iter().map(String::len).sum()
    }

    /// What fills each hole, when `text` is this message.
    fn captures<'a>(&self, text: &'a str) -> Option<Vec<(usize, &'a str)>> {
        let mut rest = text.strip_prefix(self.lits[0].as_str())?;
        let mut out = Vec::new();
        for (i, &hole) in self.holes.iter().enumerate() {
            let lit = self.lits[i + 1].as_str();
            if i + 1 == self.holes.len() {
                out.push((hole, rest.strip_suffix(lit)?));
                rest = "";
            } else if lit.is_empty() {
                return None;
            } else {
                let j = rest.find(lit)?;
                out.push((hole, &rest[..j]));
                rest = &rest[j + lit.len()..];
            }
        }
        rest.is_empty().then_some(out)
    }
}

/// Replaces `old` where it follows a number ("3 files").
fn swap_counted(text: &str, old: &str, new: &str) -> String {
    if old.is_empty() {
        return text.to_string();
    }
    let needle = format!(" {old}");
    let mut parts = text.split(needle.as_str());
    let mut out = parts.next().unwrap_or("").to_string();
    for part in parts {
        let number = out.ends_with(|c: char| c.is_ascii_digit());
        out.push(' ');
        out.push_str(if number { new } else { old });
        out.push_str(part);
    }
    out
}

/// The patterns of the keys `wanted`, the most specific first.
fn patterns(strings: &HashMap<String, String>, wanted: impl Fn(&str) -> bool) -> Vec<Pattern> {
    let mut out: Vec<Pattern> = strings
        .iter()
        .filter(|(k, _)| wanted(k))
        .map(|(k, v)| Pattern::new(k, v))
        .filter(|p| p.literal_len() >= 3)
        .collect();
    out.sort_by(|a, b| {
        b.literal_len()
            .cmp(&a.literal_len())
            .then_with(|| a.key.cmp(&b.key))
    });
    out
}

impl Lang {
    /// Loads a locale: embedded baseline, then external overrides from
    /// `lang/<locale>.toml` next to the executable when present.
    pub fn load(locale: &str) -> Lang {
        let english: HashMap<String, String> = parse(&embedded("en-US")).into_iter().collect();
        let mut strings = english.clone();
        for (k, v) in parse(&embedded(locale)) {
            strings.insert(k, v);
        }
        // the tag comes from the settings file: it is never more than a name
        if !locale.is_empty()
            && locale.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            && let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent() {
                let p = dir.join("lang").join(format!("{locale}.toml"));
                // bounded, as the settings file beside it is
                if let Some(text) = crate::settings::read_capped(&p, MAX_LANG_BYTES).and_then(|b| String::from_utf8(b).ok()) {
                    for (k, v) in parse(&text) {
                        strings.insert(k, v);
                    }
                }
            }
        let errors = patterns(&english, |k| k.starts_with("err."));
        Lang {
            #[cfg(test)]
            tag: locale.to_string(),
            strings,
            errors,
        }
    }

    /// The locale tag this dictionary was loaded for (`ar-SA`).
    #[cfg(test)]
    pub(crate) fn tag(&self) -> &str {
        &self.tag
    }

    /// Whether the language is written right to left: the interface is
    /// mirrored and the text runs from the right.
    #[cfg(test)]
    pub fn rtl(&self) -> bool {
        is_rtl_tag(&self.tag)
    }

    /// The message `key` of this language with each hole filled by what
    /// `fill` makes of the capture of the same number.
    fn render(&self, key: &str, caps: &[(usize, &str)], fill: impl Fn(&str) -> String) -> String {
        let target = Pattern::new(key, &self.tr(key));
        let mut out = target.lits[0].clone();
        for (i, hole) in target.holes.iter().enumerate() {
            if let Some((_, cap)) = caps.iter().find(|(h, _)| h == hole) {
                out.push_str(&fill(cap));
            }
            out.push_str(&target.lits[i + 1]);
        }
        out
    }

    /// English fallback instance.
    #[cfg(test)]
    pub fn english() -> Lang {
        Lang::load("en-US")
    }

    /// Translates a key; returns the key itself when missing.
    pub fn tr(&self, key: &str) -> String {
        self.strings
            .get(key)
            .cloned()
            .unwrap_or_else(|| key.to_string())
    }

    /// `text` rewritten in this language, when it is one of `from`'s
    /// messages; what fills its holes is rewritten too.
    fn rewrite(&self, from: &[Pattern], text: &str, depth: u32) -> Option<String> {
        if depth > 4 {
            return None;
        }
        // A pattern that opens with a hole would swallow the prefix of a
        // longer message ("corrupted structure: ..."): the others go first,
        // and these only serve for what fills the hole of another message.
        let found = from
            .iter()
            .filter(|p| !p.lits[0].is_empty())
            .chain(from.iter().filter(|p| depth > 0 && p.lits[0].is_empty()))
            .find_map(|p| p.captures(text).map(|c| (p, c)));
        let (p, caps) = found?;
        let out = self.render(&p.key, &caps, |cap| self.rewrite(from, cap, depth + 1).unwrap_or_else(|| cap.to_string()));
        Some(out)
    }

    /// A message for the screen: the engine's English error at its end (the
    /// whole of it, or what follows a ": ") is put in this language.
    pub fn shown(&self, text: &str) -> String {
        let wide = '\u{FF1A}'; // the colon of Chinese and Japanese text
        let starts = std::iter::once(0)
            .chain(text.match_indices(": ").map(|(i, _)| i + 2))
            .chain(text.match_indices(wide).map(|(i, _)| i + wide.len_utf8()));
        for start in starts {
            let tail = &text[start..];
            // A pattern that opens with a hole would swallow any prefix; it
            // only matters inside another message.
            let opens = self
                .errors
                .iter()
                .any(|p| !p.lits[0].is_empty() && tail.starts_with(p.lits[0].as_str()));
            if !opens {
                continue;
            }
            if let Some(t) = self.rewrite(&self.errors, tail, 0) {
                return format!("{}{t}", &text[..start]);
            }
        }
        text.to_string()
    }

    /// A fixed message of `old`, in this language.
    fn same(&self, old: &Lang, text: &str) -> Option<String> {
        let key = old
            .strings
            .iter()
            .filter(|(k, v)| !k.starts_with("err.") && v.as_str() == text)
            .map(|(k, _)| k)
            .min_by_key(|k| (!k.starts_with("status."), k.as_str()))?;
        Some(self.tr(key))
    }

    /// A log line or status written while `old` was the language, put in
    /// this one. Engine errors stay as stored (English): `shown` translates
    /// them when they are drawn.
    pub fn relocalize(&self, old: &Lang, text: &str) -> String {
        // "[name of a view] message"
        if let Some((name, rest)) = text.strip_prefix('[').and_then(|t| t.split_once("] ")) {
            return format!("[{name}] {}", self.relocalize(old, rest));
        }
        let is_error = self
            .errors
            .iter()
            .any(|p| !p.lits[0].is_empty() && p.captures(text).is_some());
        if is_error {
            return text.to_string();
        }
        if let Some(t) = self.same(old, text) {
            return t;
        }
        // Messages of the log and of the status line first; other texts with
        // holes only when enough of them is fixed to be told apart.
        let said = |k: &str| ["log.", "ui.log_", "status.", "badge."].iter().any(|p| k.starts_with(p));
        let mut from = patterns(&old.strings, |k| !k.starts_with("err."));
        from.retain(|p| said(&p.key) || p.literal_len() >= 8);
        let found = from
            .iter()
            .filter(|p| !p.holes.is_empty())
            .find_map(|p| p.captures(text).map(|c| (p, c)));
        if let Some((p, caps)) = found {
            let out = self.render(&p.key, &caps, |cap| self.same(old, cap).unwrap_or_else(|| cap.to_string()));
            return out;
        }
        // Put together on the fly: a fixed message followed by details.
        let head = old
            .strings
            .iter()
            .filter(|(k, v)| {
                (k.starts_with("status.") || (k.starts_with("ui.") && v.len() >= 8))
                    && !v.is_empty()
                    && text
                        .strip_prefix(v.as_str())
                        .is_some_and(|r| r.starts_with(' ') || r.starts_with(':'))
            })
            .max_by_key(|(_, v)| v.len());
        let (mut out, counted) = match head {
            Some((k, v)) => (
                format!("{}{}", self.tr(k), &text[v.len()..]),
                k == "status.imported" || k == "status.extracted",
            ),
            None => (
                text.to_string(),
                text.starts_with(|c: char| c.is_ascii_digit()),
            ),
        };
        if counted {
            for key in [
                "status.items",
                "ui.files_word",
                "ui.folders_word",
                "ui.skipped_word",
            ] {
                out = swap_counted(&out, &old.tr(key), &self.tr(key));
            }
        }
        out
    }
}

/// Parses the minimal TOML subset used by the dictionaries:
/// `[section]` headers prefix keys and `key = "value"` lines carry strings.
fn parse(text: &str) -> Vec<(String, String)> {
    // a file saved with a byte order mark
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut out = Vec::new();
    let mut section = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let mut value = v.trim().to_string();
        if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
            value = value[1..value.len() - 1].to_string();
        }
        let value = unescape(&value);
        let full = if section.is_empty() {
            key.to_string()
        } else {
            format!("{section}.{key}")
        };
        out.push((full, value));
    }
    out
}

/// The escapes of a value, read in one pass: `\n`, `\"`, `\\` and `\uXXXX`
/// (four hex digits; the warning mark of the write dialogs is `\u0001`). An
/// unknown escape stays as written.
fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('u') => {
                let hex: String = chars.clone().take(4).collect();
                // from_str_radix alone would take a leading '+'
                match u32::from_str_radix(&hex, 16)
                    .ok()
                    .filter(|_| hex.len() == 4 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
                    .and_then(char::from_u32)
                {
                    Some(ch) => {
                        out.push(ch);
                        chars.nth(3);
                    }
                    None => out.push_str("\\u"),
                }
            }
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// `text` with `{0}`, `{1}`... replaced by `args`, in one pass: a value that
/// holds braces (a file name) is left alone, and a hole with no argument
/// stays as written.
pub fn fill_text(text: &str, args: &[&dyn std::fmt::Display]) -> String {
    let mut out = String::with_capacity(text.len() + 32);
    let mut rest = text;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 1..];
        let arg = tail.find('}').and_then(|j| {
            let n: usize = tail[..j].parse().ok()?;
            Some((args.get(n)?, j))
        });
        if let Some((a, j)) = arg {
            out.push_str(&a.to_string());
            rest = &tail[j + 1..];
        } else {
            out.push('{');
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// Whether the language of `tag` is written right to left (Arabic, Hebrew,
/// Persian, and the other RTL languages).
pub fn is_rtl_tag(tag: &str) -> bool {
    let lang = tag
        .split(['_', '-', '.'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        lang.as_str(),
        "ar" | "he" | "iw" | "fa" | "ur" | "ps" | "sd" | "ug" | "yi" | "ckb" | "dv"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_text_is_one_pass() {
        // A value holding a hole is not filled again; a hole with no
        // argument and a lone brace stay as written.
        assert_eq!(fill_text("{0} -> {1}", &[&"{1}", &"b"]), "{1} -> b");
        assert_eq!(fill_text("{2} { x", &[&1]), "{2} { x");
        assert_eq!(fill_text("none", &[]), "none");
    }

    #[test]
    fn escapes_of_a_value() {
        assert_eq!(unescape(r"a\nb"), "a\nb");
        assert_eq!(unescape(r#"say \"hi\""#), "say \"hi\"");
        assert_eq!(unescape(r"C:\\x"), r"C:\x");
        assert_eq!(unescape(r"\u0001Careful"), "\u{1}Careful");
        assert_eq!(unescape(r"\u00e9"), "é");
        // A backslash and an n that follow an escaped backslash stay apart.
        assert_eq!(unescape(r"\\n"), r"\n");
        // Broken or unknown escapes stay as written.
        assert_eq!(unescape(r"\u12"), r"\u12");
        assert_eq!(unescape(r"\uZZZZ"), r"\uZZZZ");
        assert_eq!(unescape(r"\q"), r"\q");
        assert_eq!(unescape("end\\"), "end\\");
    }

    #[test]
    fn engine_errors_follow_the_language() {
        let fr = Lang::load("fr-FR");
        let shown = fr.shown("ext4: write refused for safety: directory is not empty");
        assert!(shown.starts_with("ext4: écriture refusée"), "{shown}");
        assert!(!shown.contains("directory"), "{shown}");
        let again = fr.relocalize(&Lang::english(), "3 disk(s) visible");
        assert_eq!(again, "3 disque(s) visible(s)");
        let error = "write refused for safety: directory is not empty";
        assert_eq!(fr.relocalize(&Lang::english(), error), error);
        let status = Lang::english().relocalize(&fr, &fr.tr("status.verify_ok"));
        assert_eq!(status, Lang::english().tr("status.verify_ok"));
    }

    /// Fills the holes of `template` with distinct numbers (hole n gets 9n).
    fn filled(template: &str) -> String {
        let mut out = String::new();
        let mut rest = template;
        while let Some(c) = rest.chars().next() {
            let hole = rest.strip_prefix('{').and_then(|t| {
                let j = t.find('}')?;
                Some((t[..j].parse::<usize>().ok()?, &t[j + 1..]))
            });
            match hole {
                Some((n, after)) => {
                    out.push_str(&format!("9{n}"));
                    rest = after;
                }
                None => {
                    out.push(c);
                    rest = &rest[c.len_utf8()..];
                }
            }
        }
        out
    }

    fn hole_list(template: &str) -> Vec<usize> {
        let mut v = Pattern::new("x", template).holes;
        v.sort_unstable();
        v
    }

    /// The messages of the newer engines (keys after e214): every language
    /// translates each one, keeps its holes, and no other pattern shadows it.
    #[test]
    fn newer_engine_errors_are_translated_everywhere() {
        let english: Vec<(String, String)> = parse(&embedded("en-US"))
            .into_iter()
            .filter(|(k, _)| {
                k.strip_prefix("err.e")
                    .and_then(|n| n.parse::<u32>().ok())
                    .is_some_and(|n| n >= 215)
            })
            .collect();
        assert!(english.len() > 200, "only {} messages", english.len());
        let mut seen = std::collections::HashSet::new();
        for (k, v) in &english {
            assert!(seen.insert(v.clone()), "{k}: duplicate message {v}");
        }
        let mut same = 0;
        // A language whose file is still the copy of English the translators
        // start from has nothing to check yet.
        for tag in SUPPORTED
            .iter()
            .filter(|t| **t != "en-US" && embedded(t) != embedded("en-US"))
        {
            let lang = Lang::load(tag);
            let own: HashMap<String, String> = parse(&embedded(tag)).into_iter().collect();
            for (k, en) in &english {
                let tr = own.get(k).unwrap_or_else(|| panic!("{tag}: {k} missing"));
                assert_eq!(hole_list(en), hole_list(tr), "{tag} {k}: {en} -> {tr}");
                let pattern = Pattern::new(k, en);
                // A message that is only a few technical words around its
                // holes ("xfs: {0}", "checkpoint {0}: {1}") can read the
                // same in a language.
                let wrapper = !pattern.holes.is_empty() && pattern.literal_len() <= 24;
                if tr == en {
                    assert!(wrapper, "{tag} {k}: not translated: {en}");
                    same += 1;
                }
                let input = filled(en);
                let expected = filled(tr);
                // A message that opens with a hole is only found inside
                // another one, as `write refused for safety: ...`.
                let opens_with_hole = en.starts_with('{');
                let text = if opens_with_hole {
                    format!("write refused for safety: {input}")
                } else {
                    input.clone()
                };
                let shown = lang.shown(&text);
                if opens_with_hole {
                    assert!(
                        shown.ends_with(&expected),
                        "{tag} {k}: {shown} / {expected}"
                    );
                } else {
                    assert_eq!(shown, expected, "{tag} {k}: {en}");
                }
                if tr != en {
                    assert_ne!(shown, text, "{tag} {k}");
                }
                // Inside the usual wrappers too.
                let wrapped = lang.shown(&format!("corrupted structure: {text}"));
                assert!(wrapped.ends_with(&expected), "{tag} {k}: {wrapped}");
                assert!(
                    !wrapped.contains("corrupted structure"),
                    "{tag} {k}: {wrapped}"
                );
            }
        }
        assert!(
            same < 60 * (SUPPORTED.len() - 1),
            "{same} messages left in English"
        );
        assert!(
            SUPPORTED
                .iter()
                .any(|t| *t != "en-US" && embedded(t) != embedded("en-US")),
            "no translated language was checked"
        );
    }

    #[test]
    fn english_has_all_sections() {
        let lang = Lang::english();
        assert_ne!(lang.tr("menu.file"), "menu.file");
        assert_ne!(lang.tr("menu.help.about"), "menu.help.about");
        assert_ne!(lang.tr("toolbar.open"), "toolbar.open");
    }

    #[test]
    fn every_locale_covers_english_keys() {
        let en: Vec<String> = parse(&embedded("en-US")).into_iter().map(|(k, _)| k).collect();
        let en_set: std::collections::HashSet<&String> = en.iter().collect();
        assert_eq!(en_set.len(), en.len(), "en-US repeats a key");
        for tag in SUPPORTED {
            let keys: Vec<String> = parse(&embedded(tag)).into_iter().map(|(k, _)| k).collect();
            let set: std::collections::HashSet<&String> = keys.iter().collect();
            assert_eq!(set.len(), keys.len(), "locale {tag} repeats a key");
            let missing: Vec<&&String> = en_set.difference(&set).take(5).collect();
            let extra: Vec<&&String> = set.difference(&en_set).take(5).collect();
            assert!(missing.is_empty(), "locale {tag} lacks keys: {missing:?}");
            assert!(extra.is_empty(), "locale {tag} has extra keys: {extra:?}");
        }
    }

    /// Every `{n}` hole of a message must survive translation, or the
    /// program would print the number in the wrong place or not at all.
    #[test]
    fn translations_keep_the_holes_of_english() {
        let en: HashMap<String, String> = parse(&embedded("en-US")).into_iter().collect();
        for tag in SUPPORTED {
            for (k, v) in parse(&embedded(tag)) {
                let Some(base) = en.get(&k) else { continue };
                assert_eq!(hole_list(base), hole_list(&v), "{tag} {k}");
            }
        }
    }

    #[test]
    fn supported_names_and_files_agree() {
        assert_eq!(SUPPORTED.len(), 26);
        assert_eq!(SUPPORTED.len(), DISPLAY_NAMES.len());
        assert_eq!(SUPPORTED[0], "en-US");
        let mut seen = std::collections::HashSet::new();
        for (tag, name) in SUPPORTED.iter().zip(DISPLAY_NAMES) {
            assert!(seen.insert(*tag), "{tag} twice");
            assert!(!name.is_empty());
            // `embedded` answers with the file of that very tag: it is not
            // the English fallback unless the tag is English or a file that
            // is still a copy of it.
            let own = std::fs::read_to_string(format!(
                "{}/lang/{tag}.toml",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap_or_else(|e| panic!("lang/{tag}.toml: {e}"));
            assert_eq!(embedded(tag), own, "{tag}: embedded is not lang/{tag}.toml");
            assert_eq!(Lang::load(tag).tag(), *tag);
        }
        // Names in their own script.
        let names: HashMap<&str, &str> = SUPPORTED
            .iter()
            .copied()
            .zip(DISPLAY_NAMES.iter().copied())
            .collect();
        for (tag, name) in [
            ("hi-IN", "हिन्दी"),
            ("ar-SA", "العربية"),
            ("bn-BD", "বাংলা"),
            ("id-ID", "Bahasa Indonesia"),
            ("tr-TR", "Türkçe"),
            ("ko-KR", "한국어"),
            ("vi-VN", "Tiếng Việt"),
            ("pl-PL", "Polski"),
            ("uk-UA", "Українська"),
            ("zh-TW", "中文（繁體）"),
            ("pt-PT", "Português (Portugal)"),
            ("he-IL", "עברית"),
            ("th-TH", "ไทย"),
            ("cs-CZ", "Čeština"),
            ("sv-SE", "Svenska"),
            ("fa-IR", "فارسی"),
        ] {
            assert_eq!(names[tag], name, "{tag}");
        }
    }

    #[test]
    fn right_to_left_languages() {
        for tag in SUPPORTED {
            let rtl = matches!(*tag, "ar-SA" | "he-IL" | "fa-IR");
            assert_eq!(is_rtl_tag(tag), rtl, "{tag}");
            assert_eq!(Lang::load(tag).rtl(), rtl, "{tag}");
        }
        assert!(is_rtl_tag("iw"));
        assert!(is_rtl_tag("ur-PK"));
        assert!(!is_rtl_tag("en-US"));
        assert!(!is_rtl_tag(""));
    }

    #[test]
    fn the_translation_notice_is_in_every_language() {
        for tag in SUPPORTED {
            let notice = Lang::load(tag).tr("about.translation_notice");
            assert_ne!(notice, "about.translation_notice", "{tag}");
            assert!(notice.contains("toml"), "{tag}: {notice}");
        }
    }
}

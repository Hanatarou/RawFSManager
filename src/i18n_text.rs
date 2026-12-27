//! Text helpers of the language layer that need no Windows: where a text may
//! be cut (extended grapheme clusters, so a combining mark, a surrogate pair,
//! a ZWJ emoji or an Indic conjunct is never split), how to shorten a text to
//! a pixel width with an ellipsis, and which fonts and charset each language
//! wants. The GUI measures with GDI and calls these for the decisions.

/// Ranges (inclusive) of the code points of category Mn, Me and Mc: the
/// marks that never start a cluster (Unicode 15.1).
const MARKS: &[(u32, u32)] = &[
    (0x0300, 0x036F),
    (0x0483, 0x0489),
    (0x0591, 0x05BD),
    (0x05BF, 0x05BF),
    (0x05C1, 0x05C2),
    (0x05C4, 0x05C5),
    (0x05C7, 0x05C7),
    (0x0610, 0x061A),
    (0x064B, 0x065F),
    (0x0670, 0x0670),
    (0x06D6, 0x06DC),
    (0x06DF, 0x06E4),
    (0x06E7, 0x06E8),
    (0x06EA, 0x06ED),
    (0x0711, 0x0711),
    (0x0730, 0x074A),
    (0x07A6, 0x07B0),
    (0x07EB, 0x07F3),
    (0x07FD, 0x07FD),
    (0x0816, 0x0819),
    (0x081B, 0x0823),
    (0x0825, 0x0827),
    (0x0829, 0x082D),
    (0x0859, 0x085B),
    (0x0898, 0x089F),
    (0x08CA, 0x08E1),
    (0x08E3, 0x0903),
    (0x093A, 0x093C),
    (0x093E, 0x094F),
    (0x0951, 0x0957),
    (0x0962, 0x0963),
    (0x0981, 0x0983),
    (0x09BC, 0x09BC),
    (0x09BE, 0x09C4),
    (0x09C7, 0x09C8),
    (0x09CB, 0x09CD),
    (0x09D7, 0x09D7),
    (0x09E2, 0x09E3),
    (0x09FE, 0x09FE),
    (0x0A01, 0x0A03),
    (0x0A3C, 0x0A3C),
    (0x0A3E, 0x0A42),
    (0x0A47, 0x0A48),
    (0x0A4B, 0x0A4D),
    (0x0A51, 0x0A51),
    (0x0A70, 0x0A71),
    (0x0A75, 0x0A75),
    (0x0A81, 0x0A83),
    (0x0ABC, 0x0ABC),
    (0x0ABE, 0x0AC5),
    (0x0AC7, 0x0AC9),
    (0x0ACB, 0x0ACD),
    (0x0AE2, 0x0AE3),
    (0x0AFA, 0x0AFF),
    (0x0B01, 0x0B03),
    (0x0B3C, 0x0B3C),
    (0x0B3E, 0x0B44),
    (0x0B47, 0x0B48),
    (0x0B4B, 0x0B4D),
    (0x0B55, 0x0B57),
    (0x0B62, 0x0B63),
    (0x0B82, 0x0B82),
    (0x0BBE, 0x0BC2),
    (0x0BC6, 0x0BC8),
    (0x0BCA, 0x0BCD),
    (0x0BD7, 0x0BD7),
    (0x0C00, 0x0C04),
    (0x0C3C, 0x0C3C),
    (0x0C3E, 0x0C44),
    (0x0C46, 0x0C48),
    (0x0C4A, 0x0C4D),
    (0x0C55, 0x0C56),
    (0x0C62, 0x0C63),
    (0x0C81, 0x0C83),
    (0x0CBC, 0x0CBC),
    (0x0CBE, 0x0CC4),
    (0x0CC6, 0x0CC8),
    (0x0CCA, 0x0CCD),
    (0x0CD5, 0x0CD6),
    (0x0CE2, 0x0CE3),
    (0x0CF3, 0x0CF3),
    (0x0D00, 0x0D03),
    (0x0D3B, 0x0D3C),
    (0x0D3E, 0x0D44),
    (0x0D46, 0x0D48),
    (0x0D4A, 0x0D4D),
    (0x0D57, 0x0D57),
    (0x0D62, 0x0D63),
    (0x0D81, 0x0D83),
    (0x0DCA, 0x0DCA),
    (0x0DCF, 0x0DD4),
    (0x0DD6, 0x0DD6),
    (0x0DD8, 0x0DDF),
    (0x0DF2, 0x0DF3),
    (0x0E31, 0x0E31),
    (0x0E34, 0x0E3A),
    (0x0E47, 0x0E4E),
    (0x0EB1, 0x0EB1),
    (0x0EB4, 0x0EBC),
    (0x0EC8, 0x0ECE),
    (0x0F18, 0x0F19),
    (0x0F35, 0x0F35),
    (0x0F37, 0x0F37),
    (0x0F39, 0x0F39),
    (0x0F3E, 0x0F3F),
    (0x0F71, 0x0F84),
    (0x0F86, 0x0F87),
    (0x0F8D, 0x0F97),
    (0x0F99, 0x0FBC),
    (0x0FC6, 0x0FC6),
    (0x102B, 0x103E),
    (0x1056, 0x1059),
    (0x105E, 0x1060),
    (0x1062, 0x1064),
    (0x1067, 0x106D),
    (0x1071, 0x1074),
    (0x1082, 0x108D),
    (0x108F, 0x108F),
    (0x109A, 0x109D),
    (0x135D, 0x135F),
    (0x1712, 0x1715),
    (0x1732, 0x1734),
    (0x1752, 0x1753),
    (0x1772, 0x1773),
    (0x17B4, 0x17D3),
    (0x17DD, 0x17DD),
    (0x180B, 0x180D),
    (0x180F, 0x180F),
    (0x1885, 0x1886),
    (0x18A9, 0x18A9),
    (0x1920, 0x192B),
    (0x1930, 0x193B),
    (0x1A17, 0x1A1B),
    (0x1A55, 0x1A5E),
    (0x1A60, 0x1A7C),
    (0x1A7F, 0x1A7F),
    (0x1AB0, 0x1ACE),
    (0x1B00, 0x1B04),
    (0x1B34, 0x1B44),
    (0x1B6B, 0x1B73),
    (0x1B80, 0x1B82),
    (0x1BA1, 0x1BAD),
    (0x1BE6, 0x1BF3),
    (0x1C24, 0x1C37),
    (0x1CD0, 0x1CD2),
    (0x1CD4, 0x1CE8),
    (0x1CED, 0x1CED),
    (0x1CF4, 0x1CF4),
    (0x1CF7, 0x1CF9),
    (0x1DC0, 0x1DFF),
    (0x20D0, 0x20F0),
    (0x2CEF, 0x2CF1),
    (0x2D7F, 0x2D7F),
    (0x2DE0, 0x2DFF),
    (0x302A, 0x302F),
    (0x3099, 0x309A),
    (0xA66F, 0xA672),
    (0xA674, 0xA67D),
    (0xA69E, 0xA69F),
    (0xA6F0, 0xA6F1),
    (0xA802, 0xA802),
    (0xA806, 0xA806),
    (0xA80B, 0xA80B),
    (0xA823, 0xA827),
    (0xA82C, 0xA82C),
    (0xA880, 0xA881),
    (0xA8B4, 0xA8C5),
    (0xA8E0, 0xA8F1),
    (0xA8FF, 0xA8FF),
    (0xA926, 0xA92D),
    (0xA947, 0xA953),
    (0xA980, 0xA983),
    (0xA9B3, 0xA9C0),
    (0xA9E5, 0xA9E5),
    (0xAA29, 0xAA36),
    (0xAA43, 0xAA43),
    (0xAA4C, 0xAA4D),
    (0xAA7B, 0xAA7D),
    (0xAAB0, 0xAAB0),
    (0xAAB2, 0xAAB4),
    (0xAAB7, 0xAAB8),
    (0xAABE, 0xAABF),
    (0xAAC1, 0xAAC1),
    (0xAAEB, 0xAAEF),
    (0xAAF5, 0xAAF6),
    (0xABE3, 0xABEA),
    (0xABEC, 0xABED),
    (0xFB1E, 0xFB1E),
    (0xFE00, 0xFE0F),
    (0xFE20, 0xFE2F),
    (0x101FD, 0x101FD),
    (0x102E0, 0x102E0),
    (0x10376, 0x1037A),
    (0x10A01, 0x10A03),
    (0x10A05, 0x10A06),
    (0x10A0C, 0x10A0F),
    (0x10A38, 0x10A3A),
    (0x10A3F, 0x10A3F),
    (0x10AE5, 0x10AE6),
    (0x10D24, 0x10D27),
    (0x10EAB, 0x10EAC),
    (0x10EFD, 0x10EFF),
    (0x10F46, 0x10F50),
    (0x10F82, 0x10F85),
    (0x11000, 0x11002),
    (0x11038, 0x11046),
    (0x11070, 0x11070),
    (0x11073, 0x11074),
    (0x1107F, 0x11082),
    (0x110B0, 0x110BA),
    (0x110C2, 0x110C2),
    (0x11100, 0x11102),
    (0x11127, 0x11134),
    (0x11145, 0x11146),
    (0x11173, 0x11173),
    (0x11180, 0x11182),
    (0x111B3, 0x111C0),
    (0x111C9, 0x111CC),
    (0x111CE, 0x111CF),
    (0x1122C, 0x11237),
    (0x1123E, 0x1123E),
    (0x11241, 0x11241),
    (0x112DF, 0x112EA),
    (0x11300, 0x11303),
    (0x1133B, 0x1133C),
    (0x1133E, 0x11344),
    (0x11347, 0x11348),
    (0x1134B, 0x1134D),
    (0x11357, 0x11357),
    (0x11362, 0x11363),
    (0x11366, 0x1136C),
    (0x11370, 0x11374),
    (0x11435, 0x11446),
    (0x1145E, 0x1145E),
    (0x114B0, 0x114C3),
    (0x115AF, 0x115B5),
    (0x115B8, 0x115C0),
    (0x115DC, 0x115DD),
    (0x11630, 0x11640),
    (0x116AB, 0x116B7),
    (0x1171D, 0x1172B),
    (0x1182C, 0x1183A),
    (0x11930, 0x11935),
    (0x11937, 0x11938),
    (0x1193B, 0x1193E),
    (0x11940, 0x11940),
    (0x11942, 0x11943),
    (0x119D1, 0x119D7),
    (0x119DA, 0x119E0),
    (0x119E4, 0x119E4),
    (0x11A01, 0x11A0A),
    (0x11A33, 0x11A39),
    (0x11A3B, 0x11A3E),
    (0x11A47, 0x11A47),
    (0x11A51, 0x11A5B),
    (0x11A8A, 0x11A99),
    (0x11C2F, 0x11C36),
    (0x11C38, 0x11C3F),
    (0x11C92, 0x11CA7),
    (0x11CA9, 0x11CB6),
    (0x11D31, 0x11D36),
    (0x11D3A, 0x11D3A),
    (0x11D3C, 0x11D3D),
    (0x11D3F, 0x11D45),
    (0x11D47, 0x11D47),
    (0x11D8A, 0x11D8E),
    (0x11D90, 0x11D91),
    (0x11D93, 0x11D97),
    (0x11EF3, 0x11EF6),
    (0x11F00, 0x11F01),
    (0x11F03, 0x11F03),
    (0x11F34, 0x11F3A),
    (0x11F3E, 0x11F42),
    (0x13440, 0x13440),
    (0x13447, 0x13455),
    (0x16AF0, 0x16AF4),
    (0x16B30, 0x16B36),
    (0x16F4F, 0x16F4F),
    (0x16F51, 0x16F87),
    (0x16F8F, 0x16F92),
    (0x16FE4, 0x16FE4),
    (0x16FF0, 0x16FF1),
    (0x1BC9D, 0x1BC9E),
    (0x1CF00, 0x1CF2D),
    (0x1CF30, 0x1CF46),
    (0x1D165, 0x1D169),
    (0x1D16D, 0x1D172),
    (0x1D17B, 0x1D182),
    (0x1D185, 0x1D18B),
    (0x1D1AA, 0x1D1AD),
    (0x1D242, 0x1D244),
    (0x1DA00, 0x1DA36),
    (0x1DA3B, 0x1DA6C),
    (0x1DA75, 0x1DA75),
    (0x1DA84, 0x1DA84),
    (0x1DA9B, 0x1DA9F),
    (0x1DAA1, 0x1DAAF),
    (0x1E000, 0x1E006),
    (0x1E008, 0x1E018),
    (0x1E01B, 0x1E021),
    (0x1E023, 0x1E024),
    (0x1E026, 0x1E02A),
    (0x1E08F, 0x1E08F),
    (0x1E130, 0x1E136),
    (0x1E2AE, 0x1E2AE),
    (0x1E2EC, 0x1E2EF),
    (0x1E4EC, 0x1E4EF),
    (0x1E8D0, 0x1E8D6),
    (0x1E944, 0x1E94A),
    (0xE0100, 0xE01EF),
];

/// Start of a Prepend-like range: joins to what follows it.
const PREPEND: &[(u32, u32)] = &[
    (0x0600, 0x0605),
    (0x06DD, 0x06DD),
    (0x070F, 0x070F),
    (0x0890, 0x0891),
    (0x08E2, 0x08E2),
    (0x0D4E, 0x0D4E),
    (0x110BD, 0x110BD),
    (0x110CD, 0x110CD),
    (0x111C2, 0x111C3),
    (0x1193F, 0x1193F),
    (0x11941, 0x11941),
    (0x11A3A, 0x11A3A),
    (0x11A84, 0x11A89),
    (0x11D46, 0x11D46),
    (0x11F02, 0x11F02),
];

/// Code points that extend a cluster although they are not marks: ZWNJ,
/// ZWJ, the emoji skin tones, the tag characters, Thai SARA AM and Lao
/// AM (spacing vowels that are letters).
const EXTRA_EXTEND: &[(u32, u32)] = &[
    (0x0E33, 0x0E33),
    (0x0EB3, 0x0EB3),
    (0x200C, 0x200D),
    (0x1F3FB, 0x1F3FF),
    (0xE0020, 0xE007F),
];

/// Pictographs that a ZWJ glues to the one before it.
const PICTO: &[(u32, u32)] = &[
    (0x00A9, 0x00A9),
    (0x00AE, 0x00AE),
    (0x203C, 0x203C),
    (0x2049, 0x2049),
    (0x2122, 0x2122),
    (0x2139, 0x2139),
    (0x2194, 0x21AA),
    (0x231A, 0x23FA),
    (0x24C2, 0x24C2),
    (0x25AA, 0x25FE),
    (0x2600, 0x27BF),
    (0x2934, 0x2935),
    (0x2B05, 0x2B55),
    (0x3030, 0x3030),
    (0x303D, 0x303D),
    (0x3297, 0x3299),
    (0x1F000, 0x1FAFF),
    (0x1FC00, 0x1FFFD),
];

/// Virama signs: a consonant, a virama and another consonant form one
/// conjunct (Unicode 15.1, rule GB9c).
const LINKERS: &[u32] = &[0x094D, 0x09CD, 0x0ACD, 0x0B4D, 0x0C4D, 0x0D4D];

/// Consonants of the scripts that have conjuncts (Devanagari, Bengali,
/// Gujarati, Oriya, Telugu, Malayalam).
const CONSONANTS: &[(u32, u32)] = &[
    (0x0915, 0x0939),
    (0x0958, 0x095F),
    (0x0978, 0x097F),
    (0x0995, 0x09A8),
    (0x09AA, 0x09B0),
    (0x09B2, 0x09B2),
    (0x09B6, 0x09B9),
    (0x09DC, 0x09DD),
    (0x09DF, 0x09DF),
    (0x09F0, 0x09F1),
    (0x0A95, 0x0AA8),
    (0x0AAA, 0x0AB0),
    (0x0AB2, 0x0AB3),
    (0x0AB5, 0x0AB9),
    (0x0AF9, 0x0AF9),
    (0x0B15, 0x0B28),
    (0x0B2A, 0x0B30),
    (0x0B32, 0x0B33),
    (0x0B35, 0x0B39),
    (0x0B5C, 0x0B5D),
    (0x0B5F, 0x0B5F),
    (0x0B71, 0x0B71),
    (0x0C15, 0x0C28),
    (0x0C2A, 0x0C39),
    (0x0C58, 0x0C5A),
    (0x0D15, 0x0D3A),
];

fn in_ranges(table: &[(u32, u32)], c: u32) -> bool {
    table
        .binary_search_by(|&(lo, hi)| {
            if c < lo {
                std::cmp::Ordering::Greater
            } else if c > hi {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

fn is_extend(c: char) -> bool {
    let c = c as u32;
    in_ranges(MARKS, c) || in_ranges(EXTRA_EXTEND, c)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hangul {
    L,
    V,
    T,
    Lv,
    Lvt,
}

fn hangul(c: char) -> Option<Hangul> {
    match c as u32 {
        0x1100..=0x115F | 0xA960..=0xA97C => Some(Hangul::L),
        0x1160..=0x11A7 | 0xD7B0..=0xD7C6 => Some(Hangul::V),
        0x11A8..=0x11FF | 0xD7CB..=0xD7FB => Some(Hangul::T),
        n @ 0xAC00..=0xD7A3 => Some(if (n - 0xAC00) % 28 == 0 {
            Hangul::Lv
        } else {
            Hangul::Lvt
        }),
        _ => None,
    }
}

fn is_regional(c: char) -> bool {
    matches!(c as u32, 0x1F1E6..=0x1F1FF)
}

fn is_control(c: char) -> bool {
    (c.is_control() || matches!(c as u32, 0x200B | 0x2028 | 0x2029)) && c != '\u{200C}' && c != '\u{200D}'
}

/// Where the clusters of `s` end: byte offsets, the last one is `s.len()`
/// (empty for an empty text). A cluster is what a reader sees as one
/// character: the pieces are never cut apart.
pub fn cluster_ends(s: &str) -> Vec<usize> {
    let mut ends = Vec::new();
    let mut prev: Option<char> = None;
    // Regional indicators seen in a row at the end of the current cluster.
    let mut regional = 0usize;
    // Indic conjunct: 0 none, 1 after a consonant, 2 after a virama of one.
    let mut incb = 0u8;
    // A pictograph followed by marks and a ZWJ: the next pictograph joins.
    let mut picto_zwj = false;
    let mut picto_run = false;
    for (i, c) in s.char_indices() {
        let join = match prev {
            None => true,
            Some(p) => {
                let both_regional = is_regional(p) && is_regional(c) && regional % 2 == 1;
                if p == '\r' && c == '\n' {
                    true
                } else if is_control(p) || is_control(c) {
                    false
                } else if let (Some(a), Some(b)) = (hangul(p), hangul(c)) {
                    matches!(
                        (a, b),
                        (Hangul::L, Hangul::L | Hangul::V | Hangul::Lv | Hangul::Lvt)
                            | (Hangul::Lv | Hangul::V, Hangul::V | Hangul::T)
                            | (Hangul::Lvt | Hangul::T, Hangul::T)
                    )
                } else {
                    // Marks and joiners stay with what is before them, a
                    // prepended sign with what follows, a pictograph joins
                    // after a ZWJ, a consonant after a virama, and flags
                    // pair up.
                    is_extend(c)
                        || in_ranges(PREPEND, p as u32)
                        || (picto_zwj && in_ranges(PICTO, c as u32))
                        || (incb == 2 && in_ranges(CONSONANTS, c as u32))
                        || both_regional
                }
            }
        };
        if !join && i > 0 {
            ends.push(i);
            regional = 0;
            incb = 0;
            picto_zwj = false;
            picto_run = false;
        }
        let cp = c as u32;
        if is_regional(c) {
            regional += 1;
        }
        // State of the conjunct and of the emoji sequence at this point.
        if in_ranges(CONSONANTS, cp) {
            incb = 1;
        } else if LINKERS.contains(&cp) {
            incb = if incb >= 1 { 2 } else { 0 };
        } else if !is_extend(c) {
            incb = 0;
        }
        if in_ranges(PICTO, cp) {
            picto_run = true;
            picto_zwj = false;
        } else if c == '\u{200D}' {
            picto_zwj = picto_run;
        } else if !is_extend(c) {
            picto_run = false;
            picto_zwj = false;
        }
        prev = Some(c);
    }
    if !s.is_empty() {
        ends.push(s.len());
    }
    ends
}

/// The clusters of `s`.
#[cfg(test)]
pub fn clusters(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut from = 0;
    for end in cluster_ends(s) {
        out.push(&s[from..end]);
        from = end;
    }
    out
}

/// The longest prefix of `s` (in bytes, ending at a cluster boundary) whose
/// width is at most `max`; at least the first cluster when nothing fits, so
/// a caller that cuts in a loop always makes progress. `width` measures a
/// piece of text in pixels (it must not decrease as the text grows).
pub fn longest_fit(s: &str, max: i32, mut width: impl FnMut(&str) -> i32) -> usize {
    let ends = cluster_ends(s);
    let (mut lo, mut hi) = (0usize, ends.len());
    // Invariant: the prefix ending at ends[lo - 1] fits (or lo == 0).
    while lo < hi {
        let mid = (lo + hi) / 2;
        if width(&s[..ends[mid]]) <= max {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    match lo {
        0 => ends.first().copied().unwrap_or(0),
        n => ends[n - 1],
    }
}

/// `s` shortened to `max` pixels: the text itself when it fits, else the
/// longest cluster-aligned prefix that leaves room for `ellipsis`, with the
/// spaces before the ellipsis dropped. Just the ellipsis when no cluster
/// fits next to it.
pub fn truncate_fit(
    s: &str,
    max: i32,
    ellipsis: &str,
    mut width: impl FnMut(&str) -> i32,
) -> String {
    if width(s) <= max {
        return s.to_string();
    }
    let ends = cluster_ends(s);
    let (mut lo, mut hi) = (0usize, ends.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        let candidate = format!("{}{ellipsis}", &s[..ends[mid]]);
        if width(&candidate) <= max {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let keep = if lo == 0 { 0 } else { ends[lo - 1] };
    format!("{}{ellipsis}", s[..keep].trim_end())
}

/// The fonts and the charset the interface uses for a language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FontPlan {
    /// Faces in order of preference: the first one installed is used.
    pub faces: &'static [&'static str],
    /// `lfCharSet` of the logical font (1 = DEFAULT_CHARSET).
    pub charset: u8,
}

const DEFAULT_CHARSET: u8 = 1;

/// The fonts of language `tag` (`en-US`, `ar-SA`...): a face that has the
/// script itself (so no font linking is needed) and the charset that face
/// supports. Unknown tags get the Latin plan.
pub fn font_plan(tag: &str) -> FontPlan {
    let (faces, charset): (&'static [&'static str], u8) = match tag {
        "hi-IN" | "bn-BD" => (&["Nirmala UI", "Segoe UI"], DEFAULT_CHARSET),
        "ar-SA" | "fa-IR" => (&["Segoe UI", "Tahoma", "Arial"], 178),
        "he-IL" => (&["Segoe UI", "Tahoma", "Arial"], 177),
        "th-TH" => (&["Leelawadee UI", "Tahoma", "Segoe UI"], 222),
        "ko-KR" => (&["Malgun Gothic", "Segoe UI"], 129),
        "zh-TW" => (&["Microsoft JhengHei UI", "Microsoft JhengHei", "Segoe UI"], 136),
        "zh-CN" => (&["Microsoft YaHei UI", "Microsoft YaHei", "Segoe UI"], 134),
        "ja-JP" => (&["Yu Gothic UI", "Meiryo UI", "Segoe UI"], 128),
        "vi-VN" => (&["Segoe UI", "Tahoma"], 163),
        "tr-TR" => (&["Segoe UI"], 162),
        "pl-PL" | "cs-CZ" => (&["Segoe UI"], 238),
        "ru-RU" | "uk-UA" => (&["Segoe UI"], 204),
        _ => (&["Segoe UI"], DEFAULT_CHARSET),
    };
    FontPlan { faces, charset }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pieces(s: &str) -> Vec<&str> {
        clusters(s)
    }

    #[test]
    fn ascii_and_crlf() {
        assert_eq!(pieces("ab"), ["a", "b"]);
        assert_eq!(pieces("a\r\nb"), ["a", "\r\n", "b"]);
        assert!(cluster_ends("").is_empty());
    }

    #[test]
    fn surrogate_pairs_stay_whole() {
        // U+1F600 is one char in Rust (two UTF-16 units in GDI).
        assert_eq!(pieces("a\u{1F600}b"), ["a", "\u{1F600}", "b"]);
        assert_eq!(pieces("\u{20BB7}\u{20BB7}"), ["\u{20BB7}", "\u{20BB7}"]);
    }

    #[test]
    fn combining_marks_join_their_base() {
        // e + combining acute, Vietnamese a + breve + acute.
        assert_eq!(pieces("e\u{301}x"), ["e\u{301}", "x"]);
        assert_eq!(pieces("a\u{306}\u{301}b"), ["a\u{306}\u{301}", "b"]);
    }

    #[test]
    fn thai_marks_and_sara_am() {
        // ก + mai ek (0E48) + ำ (0E33, a letter that spaces) + ป
        assert_eq!(pieces("\u{0E01}\u{0E48}\u{0E33}\u{0E1B}"), ["\u{0E01}\u{0E48}\u{0E33}", "\u{0E1B}"]);
        // น้ำ: base + tone mark + sara am; ที่: base + sara ii + tone mark.
        assert_eq!(pieces("\u{0E17}\u{0E35}\u{0E48}"), ["\u{0E17}\u{0E35}\u{0E48}"]);
    }

    #[test]
    fn arabic_marks_and_hebrew_points() {
        // ب + fatha + shadda, then ك.
        assert_eq!(pieces("\u{0628}\u{064E}\u{0651}\u{0643}"), ["\u{0628}\u{064E}\u{0651}", "\u{0643}"]);
        // Hebrew shin + shin dot + qamats.
        assert_eq!(pieces("\u{05E9}\u{05C1}\u{05B8}\u{05D1}"), ["\u{05E9}\u{05C1}\u{05B8}", "\u{05D1}"]);
        // Arabic number sign (prepend) joins the digit after it.
        assert_eq!(pieces("\u{0600}1"), ["\u{0600}1"]);
    }

    #[test]
    fn indic_vowel_signs_and_conjuncts() {
        // हिन्दी: ह + vowel sign i | न + virama + द | ी (vowel sign)
        let hindi = "\u{0939}\u{093F}\u{0928}\u{094D}\u{0926}\u{0940}";
        assert_eq!(pieces(hindi), ["\u{0939}\u{093F}", "\u{0928}\u{094D}\u{0926}\u{0940}"]);
        // Bengali conjunct ক্ষ stays whole, then a letter.
        assert_eq!(pieces("\u{0995}\u{09CD}\u{09B7}\u{09BE}\u{0995}"), ["\u{0995}\u{09CD}\u{09B7}\u{09BE}", "\u{0995}"]);
        // A virama that ends a word does not glue the next letter after a
        // space.
        assert_eq!(pieces("\u{0915}\u{094D} \u{0916}"), ["\u{0915}\u{094D}", " ", "\u{0916}"]);
    }

    #[test]
    fn zwj_emoji_and_flags() {
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        assert_eq!(pieces(family), [family]);
        // Skin tone modifier, keycap.
        assert_eq!(pieces("\u{1F44D}\u{1F3FD}!"), ["\u{1F44D}\u{1F3FD}", "!"]);
        assert_eq!(pieces("1\u{FE0F}\u{20E3}"), ["1\u{FE0F}\u{20E3}"]);
        // Two flags are two clusters of two regional indicators.
        let flags = "\u{1F1E7}\u{1F1F7}\u{1F1FA}\u{1F1F8}";
        assert_eq!(pieces(flags), ["\u{1F1E7}\u{1F1F7}", "\u{1F1FA}\u{1F1F8}"]);
        // ZWNJ (Persian) is part of the cluster before it.
        assert_eq!(pieces("\u{0645}\u{200C}\u{06CC}"), ["\u{0645}\u{200C}", "\u{06CC}"]);
    }

    #[test]
    fn hangul_jamo_sequences() {
        // Conjoining jamo L V T form one syllable; precomposed LV + T too.
        assert_eq!(pieces("\u{1112}\u{1161}\u{11AB}"), ["\u{1112}\u{1161}\u{11AB}"]);
        assert_eq!(pieces("\u{AC00}\u{11A8}\u{AC00}"), ["\u{AC00}\u{11A8}", "\u{AC00}"]);
        assert_eq!(pieces("한국어"), ["한", "국", "어"]);
    }

    #[test]
    fn every_cut_is_a_char_boundary_and_covers_the_text() {
        for s in [
            "plain",
            "e\u{301}\u{1F600}\u{0E01}\u{0E48}x",
            "\u{0939}\u{093F}\u{0928}\u{094D}\u{0926}",
            "\u{1F468}\u{200D}\u{1F469}",
        ] {
            let ends = cluster_ends(s);
            assert_eq!(ends.last().copied(), Some(s.len()));
            assert!(ends.windows(2).all(|w| w[0] < w[1]));
            assert!(ends.iter().all(|&e| s.is_char_boundary(e)));
        }
    }

    /// Every char is 10 px wide, a combining mark has no width: the way a
    /// shaped run measures.
    fn mock_width(s: &str) -> i32 {
        clusters(s).len() as i32 * 10
    }

    #[test]
    fn longest_fit_cuts_at_clusters() {
        let s = "ab\u{0E01}\u{0E48}cd";
        assert_eq!(longest_fit(s, 25, mock_width), 2);
        assert_eq!(longest_fit(s, 30, mock_width), 8);
        // Nothing fits: still the first cluster, so a loop moves on.
        assert_eq!(longest_fit(s, 0, mock_width), 1);
        assert_eq!(longest_fit("", 10, mock_width), 0);
        assert_eq!(longest_fit(s, 1000, mock_width), s.len());
    }

    #[test]
    fn truncation_keeps_clusters_and_room_for_the_ellipsis() {
        let s = "ab\u{0E01}\u{0E48}cdef";
        assert_eq!(truncate_fit(s, 100, "\u{2026}", mock_width), s);
        // 3 clusters + the ellipsis = 40 px.
        let cut = truncate_fit(s, 40, "\u{2026}", mock_width);
        assert_eq!(cut, "ab\u{0E01}\u{0E48}\u{2026}");
        // A cut never leaves a lone mark.
        for max in 0..80 {
            let cut = truncate_fit(s, max, "\u{2026}", mock_width);
            assert!(!cut.starts_with('\u{0E48}'));
            assert!(cut.chars().filter(|&c| c == '\u{0E48}').count() <= 1);
            if let Some(i) = cut.find('\u{0E48}') {
                assert!(cut[..i].ends_with('\u{0E01}'), "{cut}");
            }
        }
        // Spaces before the ellipsis are dropped; a tiny box gets just it.
        assert_eq!(truncate_fit("ab   cdef", 40, "\u{2026}", mock_width), "ab\u{2026}");
        assert_eq!(truncate_fit("abcdef", 10, "\u{2026}", mock_width), "\u{2026}");
    }

    #[test]
    fn font_plans() {
        assert_eq!(font_plan("en-US").faces[0], "Segoe UI");
        assert_eq!(font_plan("hi-IN").faces[0], "Nirmala UI");
        assert_eq!(font_plan("bn-BD").faces[0], "Nirmala UI");
        assert_eq!(font_plan("th-TH").charset, 222);
        assert_eq!(font_plan("ar-SA").charset, 178);
        assert_eq!(font_plan("fa-IR").charset, 178);
        assert_eq!(font_plan("he-IL").charset, 177);
        assert_eq!(font_plan("ko-KR").faces[0], "Malgun Gothic");
        assert_eq!(font_plan("zh-TW").faces[0], "Microsoft JhengHei UI");
        assert_eq!(font_plan("zh-CN").faces[0], "Microsoft YaHei UI");
        assert_eq!(font_plan("ja-JP").faces[0], "Yu Gothic UI");
        assert_eq!(font_plan("xx-XX").charset, DEFAULT_CHARSET);
        // Every plan ends in a face that every Windows has, and the lists
        // are never empty.
        for tag in crate::lang::SUPPORTED {
            let p = font_plan(tag);
            assert!(!p.faces.is_empty(), "{tag}");
            assert!(p.faces.iter().all(|f| f.len() < 32), "{tag}: LF_FACESIZE");
        }
    }

    #[test]
    fn tables_are_sorted_for_the_search() {
        for table in [MARKS, PREPEND, EXTRA_EXTEND, PICTO, CONSONANTS] {
            assert!(table.windows(2).all(|w| w[0].1 < w[1].0));
            assert!(table.iter().all(|&(lo, hi)| lo <= hi));
        }
    }
}

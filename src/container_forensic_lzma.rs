//! An LZMA1 decoder for AFF pages (`AF_PAGE_COMP_ALG_LZMA`). AFFLIB stores
//! a page as the `.lzma` ("LZMA alone") layout: the properties byte, the
//! dictionary size, the size of the page as 64 bits, then the range coded
//! stream without an end marker. `xz --format=lzma` writes the same layout
//! with an unknown size and an end marker; both are read.
//!
//! The whole output is the dictionary, so memory is the page and the model
//! (at most 6 MiB), whatever the dictionary size says. The range coder must
//! end exactly flushed (`code == 0`), which also catches most damage a
//! stream without a checksum would otherwise hide.

/// Probability of a bit being 0, 11 bits, starting at one half.
const HALF: u16 = 1 << 10;
const STATES: usize = 12;
const POS_STATES: usize = 16;
const END_MARKER: u32 = 0xFFFF_FFFF;

struct Rc<'a> {
    src: &'a [u8],
    pos: usize,
    range: u32,
    code: u32,
    /// A byte was wanted past the end of the input.
    overrun: bool,
}

impl<'a> Rc<'a> {
    fn new(src: &'a [u8]) -> Result<Rc<'a>, &'static str> {
        if src.len() < 5 || src[0] != 0 {
            return Err("lzma stream does not start with a range coder");
        }
        Ok(Rc {
            src,
            pos: 5,
            range: u32::MAX,
            code: u32::from_be_bytes([src[1], src[2], src[3], src[4]]),
            overrun: false,
        })
    }

    fn normalize(&mut self) {
        if self.range < 1 << 24 {
            self.range <<= 8;
            let b = if let Some(&b) = self.src.get(self.pos) { b } else {
                self.overrun = true;
                0
            };
            self.pos += 1;
            self.code = (self.code << 8) | b as u32;
        }
    }

    fn bit(&mut self, prob: &mut u16) -> u32 {
        let bound = (self.range >> 11) * *prob as u32;
        let bit = if self.code < bound {
            self.range = bound;
            *prob += (2048 - *prob) >> 5;
            0
        } else {
            self.range -= bound;
            self.code -= bound;
            *prob -= *prob >> 5;
            1
        };
        self.normalize();
        bit
    }

    fn direct(&mut self, bits: u32) -> u32 {
        let mut res = 0u32;
        for _ in 0..bits {
            self.range >>= 1;
            self.code = self.code.wrapping_sub(self.range);
            let t = 0u32.wrapping_sub(self.code >> 31);
            self.code = self.code.wrapping_add(self.range & t);
            self.normalize();
            res = (res << 1).wrapping_add(t).wrapping_add(1);
        }
        res
    }

    fn tree(&mut self, probs: &mut [u16], bits: u32) -> u32 {
        let mut m = 1usize;
        for _ in 0..bits {
            m = (m << 1) + self.bit(&mut probs[m]) as usize;
        }
        (m - (1 << bits)) as u32
    }

    fn tree_reverse(&mut self, probs: &mut [u16], bits: u32) -> u32 {
        let (mut m, mut sym) = (1usize, 0u32);
        for i in 0..bits {
            let b = self.bit(&mut probs[m]);
            m = (m << 1) + b as usize;
            sym |= b << i;
        }
        sym
    }
}

/// The length coder of matches and of repeated matches.
struct LenCoder {
    choice: u16,
    choice2: u16,
    low: [u16; POS_STATES << 3],
    mid: [u16; POS_STATES << 3],
    high: [u16; 256],
}

impl LenCoder {
    fn new() -> LenCoder {
        LenCoder {
            choice: HALF,
            choice2: HALF,
            low: [HALF; POS_STATES << 3],
            mid: [HALF; POS_STATES << 3],
            high: [HALF; 256],
        }
    }

    fn decode(&mut self, rc: &mut Rc, pos_state: usize) -> usize {
        let at = pos_state << 3;
        if rc.bit(&mut self.choice) == 0 {
            return rc.tree(&mut self.low[at..at + 8], 3) as usize;
        }
        if rc.bit(&mut self.choice2) == 0 {
            return 8 + rc.tree(&mut self.mid[at..at + 8], 3) as usize;
        }
        16 + rc.tree(&mut self.high, 8) as usize
    }
}

/// Decodes a `.lzma` stream whose output is at most `limit` bytes.
pub(super) fn decode(src: &[u8], limit: usize) -> Result<Vec<u8>, &'static str> {
    if src.len() < 13 {
        return Err("lzma header is truncated");
    }
    let props = src[0] as usize;
    if props >= 9 * 5 * 5 {
        return Err("lzma properties are invalid");
    }
    let (lc, lp, pb) = (props % 9, (props / 9) % 5, props / 45);
    let size = u64::from_le_bytes([
        src[5], src[6], src[7], src[8], src[9], src[10], src[11], src[12],
    ]);
    let known = size != u64::MAX;
    if known && size > limit as u64 {
        return Err("lzma page is larger than a page");
    }
    let total = if known { size as usize } else { limit };
    let mut out: Vec<u8> = Vec::with_capacity(total.min(limit));
    let mut rc = Rc::new(&src[13..])?;

    let mut literal = vec![HALF; 0x300 << (lc + lp)];
    let mut is_match = [HALF; STATES * POS_STATES];
    let mut is_rep = [HALF; STATES];
    let mut is_rep_g0 = [HALF; STATES];
    let mut is_rep_g1 = [HALF; STATES];
    let mut is_rep_g2 = [HALF; STATES];
    let mut is_rep0_long = [HALF; STATES * POS_STATES];
    let mut pos_slot = [[HALF; 64]; 4];
    let mut pos_special = [HALF; 115];
    let mut align = [HALF; 16];
    let mut len_coder = LenCoder::new();
    let mut rep_len_coder = LenCoder::new();
    let (mut state, mut rep0, mut rep1, mut rep2, mut rep3) = (0usize, 0u32, 0u32, 0u32, 0u32);
    let pb_mask = (1usize << pb) - 1;
    let lp_mask = (1usize << lp) - 1;

    loop {
        let reached = known && out.len() == total;
        if reached && rc.code == 0 {
            break;
        }
        if rc.overrun {
            return Err("lzma stream is truncated");
        }
        // After the size is reached only an end marker may follow.
        let pos_state = out.len() & pb_mask;
        if rc.bit(&mut is_match[(state << 4) + pos_state]) == 0 {
            if reached || out.len() >= total {
                return Err("lzma stream has data past its size");
            }
            let prev = out.last().copied().unwrap_or(0) as usize;
            let lit_state = ((out.len() & lp_mask) << lc) + (prev >> (8 - lc));
            let probs = &mut literal[0x300 * lit_state..0x300 * (lit_state + 1)];
            let mut symbol = 1usize;
            if state >= 7 {
                let back = rep0 as usize;
                let mut match_byte = *out
                    .len()
                    .checked_sub(back + 1)
                    .and_then(|i| out.get(i))
                    .ok_or("lzma match points before the start")? as usize;
                while symbol < 0x100 {
                    let match_bit = (match_byte >> 7) & 1;
                    match_byte <<= 1;
                    let bit = rc.bit(&mut probs[((1 + match_bit) << 8) + symbol]) as usize;
                    symbol = (symbol << 1) | bit;
                    if match_bit != bit {
                        break;
                    }
                }
            }
            while symbol < 0x100 {
                symbol = (symbol << 1) | rc.bit(&mut probs[symbol]) as usize;
            }
            out.push(symbol as u8);
            state = match state {
                0..=3 => 0,
                4..=9 => state - 3,
                _ => state - 6,
            };
            continue;
        }
        let len;
        if rc.bit(&mut is_rep[state]) != 0 {
            if out.is_empty() {
                return Err("lzma repeat before any data");
            }
            if rc.bit(&mut is_rep_g0[state]) == 0 {
                if rc.bit(&mut is_rep0_long[(state << 4) + pos_state]) == 0 {
                    // A one byte match at the last distance.
                    if reached || out.len() >= total {
                        return Err("lzma stream has data past its size");
                    }
                    let b = *out
                        .len()
                        .checked_sub(rep0 as usize + 1)
                        .and_then(|i| out.get(i))
                        .ok_or("lzma match points before the start")?;
                    out.push(b);
                    state = if state < 7 { 9 } else { 11 };
                    continue;
                }
            } else {
                let dist;
                if rc.bit(&mut is_rep_g1[state]) == 0 {
                    dist = rep1;
                } else {
                    if rc.bit(&mut is_rep_g2[state]) == 0 {
                        dist = rep2;
                    } else {
                        dist = rep3;
                        rep3 = rep2;
                    }
                    rep2 = rep1;
                }
                rep1 = rep0;
                rep0 = dist;
            }
            len = rep_len_coder.decode(&mut rc, pos_state);
            state = if state < 7 { 8 } else { 11 };
        } else {
            rep3 = rep2;
            rep2 = rep1;
            rep1 = rep0;
            len = len_coder.decode(&mut rc, pos_state);
            state = if state < 7 { 7 } else { 10 };
            let slot = rc.tree(&mut pos_slot[len.min(3)], 6);
            rep0 = if slot < 4 {
                slot
            } else {
                let direct_bits = (slot >> 1) - 1;
                let base = (2 | (slot & 1)) << direct_bits;
                if slot < 14 {
                    let at = (base - slot) as usize;
                    base + rc.tree_reverse(&mut pos_special[at..], direct_bits)
                } else {
                    let high = rc.direct(direct_bits - 4) << 4;
                    base.wrapping_add(high)
                        .wrapping_add(rc.tree_reverse(&mut align, 4))
                }
            };
            if rep0 == END_MARKER {
                break;
            }
        }
        if reached {
            return Err("lzma stream has data past its size");
        }
        let len = len + 2;
        if rep0 as usize >= out.len() || out.len() + len > total {
            return Err("lzma match is out of range");
        }
        for _ in 0..len {
            let b = out[out.len() - rep0 as usize - 1];
            out.push(b);
        }
    }
    if rc.overrun || rc.code != 0 {
        return Err("lzma stream is damaged");
    }
    if known && out.len() != total {
        return Err("lzma stream ended before its size");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_core::unhex;
    use sha2::{Digest, Sha256};

    fn sha(data: &[u8]) -> String {
        Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn text() -> Vec<u8> {
        let mut v = b"RawFSManager forensic LZMA vector. ".repeat(6);
        v.extend(0..64u8);
        v.extend(b"tail tail tail tail!");
        v
    }

    /// `xz --format=lzma -6` of `text()`: unknown size and an end marker.
    fn xz_vector() -> Vec<u8> {
        unhex(concat!(
        "5d00008000ffffffffffffffff0029184ae464ac1ab0495203078ba6e4dbbffb3293f4c7683a34fdc002db5ae271f8d1",
        "495b71fada5a6816216d62c8f2cf5eed7a12cc1458b065d3d57f74694e5d3d282c474a6bab7db3b3bc8f5366f412b818",
        "696d666737b5e99842ce858951408b9fbdc39cd75ec46f34e2553fffff16ac0000",
        ))
    }

    /// Page 1 of the test image as `affconvert -L -s64k` (AFFLIB) stored it:
    /// known size, no end marker.
    fn afflib_page() -> Vec<u8> {
        unhex(concat!(
        "5d00000001000001000000000000600ec329b4068a6d7bd6dc255a9c622b78a48a56c7ae3b84ceb4e61a67e28ad0fce5",
        "312d6af091211e75755d7fbb2bdd2948b51648dc7e912a3949d29d9eab9890230eb47ce4f1d8956ebbdbdb44a927a0e0",
        "6bf57306505e2b18ecf279c0541efa99a542e7e748a502b544837fdf5d997396291506eb087165024df260b4d6491258",
        "1bb66efc398c6d5c265538a81f38a74240921f09da1116c2666fb1a8505f5b7e4604202bf463db5ea3d0d0e4d7c03d52",
        "4ef5546381e4078a2ee3e4f980752e390ae34e00baaa7d248ba176b9d893f3da9503102a374656f10bd730f9ea86f0f6",
        "07c0e6d72f33bb505f1d57f8c86897fe28a0c3dfca329aae5e04ee4709667c2cacdc93a992bb3abbfbb8b414189e7ff2",
        "bcb2734428779b1fb9c0c0f0b08f7d64d7636c0d7f5292af46da6925c3ea0578c800",
        ))
    }

    #[test]
    fn xz_lzma_stream_with_end_marker() {
        assert_eq!(decode(&xz_vector(), 1000).unwrap(), text());
    }

    #[test]
    fn known_size_with_an_end_marker_after_it() {
        let mut v = xz_vector();
        v[5..13].copy_from_slice(&(text().len() as u64).to_le_bytes());
        assert_eq!(decode(&v, 1000).unwrap(), text());
        // A size that is too small leaves data behind, a larger one runs out.
        v[5..13].copy_from_slice(&10u64.to_le_bytes());
        assert!(decode(&v, 1000).is_err());
        v[5..13].copy_from_slice(&(text().len() as u64 + 5).to_le_bytes());
        assert!(decode(&v, 1000).is_err());
    }

    #[test]
    fn afflib_page_without_end_marker() {
        let page = decode(&afflib_page(), 1 << 16).unwrap();
        assert_eq!(page.len(), 1 << 16);
        assert_eq!(
            sha(&page),
            "a1f13c3b01cd35919e807f2d0e8a6d29688525adee46232dda36abe7863317a3",
        );
    }

    #[test]
    fn damage_is_an_error() {
        let v = afflib_page();
        assert!(decode(&v, 1 << 15).is_err(), "page larger than the limit");
        assert!(decode(&v[..v.len() - 3], 1 << 16).is_err(), "truncated");
        assert!(decode(&v[..12], 1 << 16).is_err(), "no stream");
        for at in [13, 14, 40, 100, 200, v.len() - 2] {
            let mut w = v.clone();
            w[at] ^= 0x10;
            match decode(&w, 1 << 16) {
                Err(_) => {}
                Ok(page) => assert_ne!(
                    sha(&page),
                    "a1f13c3b01cd35919e807f2d0e8a6d29688525adee46232dda36abe7863317a3",
                    "a flipped byte at {at} went unnoticed"
                ),
            }
        }
        let mut bad_props = v.clone();
        bad_props[0] = 225;
        assert!(decode(&bad_props, 1 << 16).is_err());
    }
}

//! bzip2 decoder (the chunks of UDBZ disk images): the block-sorting inverse
//! transform, Huffman tables, the two run-length layers, several blocks and
//! several concatenated streams, with the block and stream CRCs checked.
//! Every count read from the data is validated; bad data is an error, never
//! a panic, and the output never grows past the limit the caller gives.

type Res<T> = Result<T, &'static str>;

const BLOCK_MAGIC: u64 = 0x3141_5926_5359;
const END_MAGIC: u64 = 0x1772_4538_5090;
const MAX_SELECTORS: usize = 18002;
const MAX_CODE_LEN: usize = 20;
const GROUP_SIZE: usize = 50;
const MAX_ALPHA: usize = 258;
const RUN_A: u16 = 0;
const RUN_B: u16 = 1;
const TRUNCATED: &str = "truncated stream";
const BAD_DATA: &str = "damaged block";
const TOO_BIG: &str = "output larger than expected";

/// The pseudo-random numbers of the (obsolete) randomised blocks.
const R_NUMS: [u16; 512] = [
    619, 720, 127, 481, 931, 816, 813, 233, 566, 247, 985, 724, 205, 454, 863, 491, 741, 242,
    949, 214, 733, 859, 335, 708, 621, 574, 73, 654, 730, 472, 419, 436, 278, 496, 867, 210, 399,
    680, 480, 51, 878, 465, 811, 169, 869, 675, 611, 697, 867, 561, 862, 687, 507, 283, 482, 129,
    807, 591, 733, 623, 150, 238, 59, 379, 684, 877, 625, 169, 643, 105, 170, 607, 520, 932, 727,
    476, 693, 425, 174, 647, 73, 122, 335, 530, 442, 853, 695, 249, 445, 515, 909, 545, 703, 919,
    874, 474, 882, 500, 594, 612, 641, 801, 220, 162, 819, 984, 589, 513, 495, 799, 161, 604,
    958, 533, 221, 400, 386, 867, 600, 782, 382, 596, 414, 171, 516, 375, 682, 485, 911, 276, 98,
    553, 163, 354, 666, 933, 424, 341, 533, 870, 227, 730, 475, 186, 263, 647, 537, 686, 600,
    224, 469, 68, 770, 919, 190, 373, 294, 822, 808, 206, 184, 943, 795, 384, 383, 461, 404, 758,
    839, 887, 715, 67, 618, 276, 204, 918, 873, 777, 604, 560, 951, 160, 578, 722, 79, 804, 96,
    409, 713, 940, 652, 934, 970, 447, 318, 353, 859, 672, 112, 785, 645, 863, 803, 350, 139, 93,
    354, 99, 820, 908, 609, 772, 154, 274, 580, 184, 79, 626, 630, 742, 653, 282, 762, 623, 680,
    81, 927, 626, 789, 125, 411, 521, 938, 300, 821, 78, 343, 175, 128, 250, 170, 774, 972, 275,
    999, 639, 495, 78, 352, 126, 857, 956, 358, 619, 580, 124, 737, 594, 701, 612, 669, 112, 134,
    694, 363, 992, 809, 743, 168, 974, 944, 375, 748, 52, 600, 747, 642, 182, 862, 81, 344, 805,
    988, 739, 511, 655, 814, 334, 249, 515, 897, 955, 664, 981, 649, 113, 974, 459, 893, 228,
    433, 837, 553, 268, 926, 240, 102, 654, 459, 51, 686, 754, 806, 760, 493, 403, 415, 394, 687,
    700, 946, 670, 656, 610, 738, 392, 760, 799, 887, 653, 978, 321, 576, 617, 626, 502, 894,
    679, 243, 440, 680, 879, 194, 572, 640, 724, 926, 56, 204, 700, 707, 151, 457, 449, 797, 195,
    791, 558, 945, 679, 297, 59, 87, 824, 713, 663, 412, 693, 342, 606, 134, 108, 571, 364, 631,
    212, 174, 643, 304, 329, 343, 97, 430, 751, 497, 314, 983, 374, 822, 928, 140, 206, 73, 263,
    980, 736, 876, 478, 430, 305, 170, 514, 364, 692, 829, 82, 855, 953, 676, 246, 369, 970, 294,
    750, 807, 827, 150, 790, 288, 923, 804, 378, 215, 828, 592, 281, 565, 555, 710, 82, 896, 831,
    547, 261, 524, 462, 293, 465, 502, 56, 661, 821, 976, 991, 658, 869, 905, 758, 745, 193, 768,
    550, 608, 933, 378, 286, 215, 979, 792, 961, 61, 688, 793, 644, 986, 403, 106, 366, 905, 644,
    372, 567, 466, 434, 645, 210, 389, 550, 919, 135, 780, 773, 635, 389, 707, 100, 626, 958,
    165, 504, 920, 176, 193, 713, 857, 265, 203, 50, 668, 108, 645, 990, 626, 197, 510, 357, 358,
    850, 858, 364, 936, 638,
];

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 24;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000_0000 != 0 {
                (c << 1) ^ 0x04C1_1DB7
            } else {
                c << 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
static CRC_TABLE: [u32; 256] = crc_table();

/// The CRC of bzip2 (CRC-32, most significant bit first).
fn crc(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = (c << 8) ^ CRC_TABLE[((c >> 24) as u8 ^ b) as usize];
    }
    !c
}

/// Most significant bit first reader.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    acc: u64,
    n: u32,
}

impl Bits<'_> {
    fn get(&mut self, k: u32) -> Res<u32> {
        while self.n < k {
            let b = *self.data.get(self.pos).ok_or(TRUNCATED)?;
            self.pos += 1;
            self.acc = (self.acc << 8) | u64::from(b);
            self.n += 8;
        }
        self.n -= k;
        Ok(((self.acc >> self.n) & ((1u64 << k) - 1)) as u32)
    }

    fn bit(&mut self) -> Res<bool> {
        Ok(self.get(1)? == 1)
    }

    /// Drops the bits left of the current byte.
    fn align(&mut self) {
        self.n = 0;
    }
}

/// The decoding tables of one Huffman code.
struct Code {
    min_len: usize,
    limit: [i32; MAX_CODE_LEN + 2],
    base: [i32; MAX_CODE_LEN + 2],
    perm: [u16; MAX_ALPHA],
    /// The symbols of the alphabet: places of `perm` in use.
    used: usize,
}

impl Code {
    fn new(len: &[u8]) -> Code {
        let min = usize::from(len.iter().copied().min().unwrap_or(1));
        let max = usize::from(len.iter().copied().max().unwrap_or(1));
        let mut code = Code {
            min_len: min,
            limit: [-1; MAX_CODE_LEN + 2],
            base: [0; MAX_CODE_LEN + 2],
            perm: [0; MAX_ALPHA],
            used: len.len(),
        };
        let mut pp = 0;
        for l in min..=max {
            for (sym, &sl) in len.iter().enumerate() {
                if usize::from(sl) == l {
                    code.perm[pp] = sym as u16;
                    pp += 1;
                }
            }
        }
        // below[l]: how many symbols have a code shorter than l bits.
        let mut below = [0i32; MAX_CODE_LEN + 2];
        for &l in len {
            below[usize::from(l) + 1] += 1;
        }
        for i in 1..below.len() {
            below[i] += below[i - 1];
        }
        let mut vec = 0i32;
        for l in min..=max {
            vec += below[l + 1] - below[l];
            code.limit[l] = vec - 1;
            vec <<= 1;
        }
        for (l, &shorter) in below.iter().enumerate().take(max + 1).skip(min + 1) {
            code.base[l] = ((code.limit[l - 1] + 1) << 1) - shorter;
        }
        code
    }

    fn symbol(&self, bits: &mut Bits) -> Res<u16> {
        let mut n = self.min_len;
        let mut v = bits.get(n as u32)? as i32;
        loop {
            if n > MAX_CODE_LEN {
                return Err(BAD_DATA);
            }
            if v <= self.limit[n] {
                let at = v - self.base[n];
                if !(0..self.used as i32).contains(&at) {
                    return Err(BAD_DATA);
                }
                return Ok(self.perm[at as usize]);
            }
            n += 1;
            v = (v << 1) | bits.get(1)? as i32;
        }
    }
}

/// Decodes every stream of `input` (one or several, one after the other) and
/// returns the bytes they hold; fails when that would be more than `limit`.
pub fn decode(input: &[u8], limit: usize) -> Res<Vec<u8>> {
    let mut out = Vec::new();
    let mut at = 0usize;
    let mut tt: Vec<u32> = Vec::new();
    loop {
        let rest = &input[at..];
        if rest.len() >= 4 && rest.starts_with(b"BZh") {
            at += stream(rest, &mut out, limit, &mut tt)?;
        } else if at > 0 && rest.iter().all(|&b| b == 0) {
            return Ok(out);
        } else {
            return Err(if at == 0 {
                "not a bzip2 stream"
            } else {
                "data after the last stream"
            });
        }
        if at >= input.len() {
            return Ok(out);
        }
    }
}

/// One stream; returns the bytes it took.
fn stream(data: &[u8], out: &mut Vec<u8>, limit: usize, tt: &mut Vec<u32>) -> Res<usize> {
    let level = data[3].wrapping_sub(b'0');
    if !(1..=9).contains(&level) {
        return Err("bad block size");
    }
    let block_max = usize::from(level) * 100_000;
    tt.clear();
    tt.resize(block_max, 0);
    let mut bits = Bits {
        data,
        pos: 4,
        acc: 0,
        n: 0,
    };
    let mut combined = 0u32;
    loop {
        let magic = (u64::from(bits.get(24)?) << 24) | u64::from(bits.get(24)?);
        let stored = bits.get(32)?;
        if magic == END_MAGIC {
            if stored != combined {
                return Err("stream CRC mismatch");
            }
            bits.align();
            return Ok(bits.pos);
        }
        if magic != BLOCK_MAGIC {
            return Err("bad block header");
        }
        let start = out.len();
        block(&mut bits, tt, out, limit)?;
        let got = crc(&out[start..]);
        if got != stored {
            return Err("block CRC mismatch");
        }
        combined = combined.rotate_left(1) ^ got;
    }
}

/// What precedes the symbols of a block: the byte values it uses, the
/// table to use for every group of 50 symbols, and the tables.
struct Header {
    used: Vec<u8>,
    selectors: Vec<u8>,
    codes: Vec<Code>,
}

fn header(bits: &mut Bits) -> Res<Header> {
    let ranges = bits.get(16)?;
    let mut used = Vec::new();
    for hi in 0..16u32 {
        if ranges & (0x8000 >> hi) != 0 {
            let map = bits.get(16)?;
            for lo in 0..16u32 {
                if map & (0x8000 >> lo) != 0 {
                    used.push((hi * 16 + lo) as u8);
                }
            }
        }
    }
    if used.is_empty() {
        return Err(BAD_DATA);
    }
    let alpha = used.len() + 2;
    let groups = bits.get(3)? as usize;
    if !(2..=6).contains(&groups) {
        return Err(BAD_DATA);
    }
    let n_sel = bits.get(15)? as usize;
    if n_sel == 0 || n_sel > MAX_SELECTORS {
        return Err(BAD_DATA);
    }
    let mut order: Vec<u8> = (0..groups as u8).collect();
    let mut selectors = Vec::new();
    for _ in 0..n_sel {
        let mut j = 0usize;
        while bits.bit()? {
            j += 1;
            if j >= groups {
                return Err(BAD_DATA);
            }
        }
        // Undo the move-to-front of the selector.
        let v = order[j];
        order.copy_within(0..j, 1);
        order[0] = v;
        selectors.push(v);
    }
    let mut codes = Vec::with_capacity(groups);
    for _ in 0..groups {
        let mut cur = bits.get(5)? as i32;
        let mut len = vec![0u8; alpha];
        for l in &mut len {
            loop {
                if !(1..=MAX_CODE_LEN as i32).contains(&cur) {
                    return Err(BAD_DATA);
                }
                if !bits.bit()? {
                    break;
                }
                cur += if bits.bit()? { -1 } else { 1 };
            }
            *l = cur as u8;
        }
        codes.push(Code::new(&len));
    }
    Ok(Header {
        used,
        selectors,
        codes,
    })
}

/// One block: Huffman and move-to-front symbols, the inverse block sort, the
/// first run-length layer; the bytes go to `out`.
fn block(bits: &mut Bits, tt: &mut [u32], out: &mut Vec<u8>, limit: usize) -> Res<()> {
    let block_max = tt.len();
    let randomised = bits.bit()?;
    let orig_ptr = bits.get(24)? as usize;
    let h = header(bits)?;
    let eob = (h.used.len() + 1) as u16;
    let mut mtf: Vec<u8> = (0..=255u8).take(h.used.len()).collect();
    let mut counts = [0usize; 256];
    let mut n = 0usize;
    let mut group = 0usize;
    let mut left = 0usize;
    let mut code = &h.codes[0];
    let mut run = 0usize;
    let mut run_unit = 1usize;
    loop {
        if left == 0 {
            let sel = *h.selectors.get(group).ok_or(BAD_DATA)?;
            code = &h.codes[usize::from(sel)];
            group += 1;
            left = GROUP_SIZE;
        }
        left -= 1;
        let sym = code.symbol(bits)?;
        if sym == RUN_A || sym == RUN_B {
            // The run length is written in bijective base 2 (RUNA = 1, RUNB = 2).
            run += run_unit << sym;
            run_unit <<= 1;
            if run_unit > 1 << 21 {
                return Err(BAD_DATA);
            }
            continue;
        }
        if run > 0 {
            let b = h.used[usize::from(mtf[0])];
            if run > block_max - n {
                return Err(BAD_DATA);
            }
            counts[usize::from(b)] += run;
            tt[n..n + run].fill(u32::from(b));
            n += run;
            run = 0;
            run_unit = 1;
        }
        if sym == eob {
            break;
        }
        if n >= block_max {
            return Err(BAD_DATA);
        }
        let j = usize::from(sym) - 1;
        let v = mtf[j];
        mtf.copy_within(0..j, 1);
        mtf[0] = v;
        let b = h.used[usize::from(v)];
        counts[usize::from(b)] += 1;
        tt[n] = u32::from(b);
        n += 1;
    }
    if orig_ptr >= n {
        return Err(BAD_DATA);
    }
    // The inverse block sort: link every position to the next one.
    let mut start = [0usize; 256];
    let mut sum = 0usize;
    for (s, c) in start.iter_mut().zip(counts) {
        *s = sum;
        sum += c;
    }
    for i in 0..n {
        let b = (tt[i] & 0xFF) as usize;
        tt[start[b]] |= (i as u32) << 8;
        start[b] += 1;
    }
    unsort(&tt[..n], orig_ptr, randomised, out, limit)
}

/// Follows the links from `orig_ptr` and undoes the first run-length layer
/// (four equal bytes are followed by a count of more copies).
fn unsort(
    tt: &[u32],
    orig_ptr: usize,
    randomised: bool,
    out: &mut Vec<u8>,
    limit: usize,
) -> Res<()> {
    let mut pos = (tt[orig_ptr] >> 8) as usize;
    let mut r_to_go = 0u16;
    let mut r_pos = 0usize;
    let mut prev = 256u32;
    let mut same = 0u32;
    for _ in 0..tt.len() {
        let e = *tt.get(pos).ok_or(BAD_DATA)?;
        let mut b = e as u8;
        pos = (e >> 8) as usize;
        if randomised {
            if r_to_go == 0 {
                r_to_go = R_NUMS[r_pos];
                r_pos = (r_pos + 1) % R_NUMS.len();
            }
            r_to_go -= 1;
            b ^= u8::from(r_to_go == 1);
        }
        if same == 4 {
            let extra = usize::from(b);
            if extra > limit.saturating_sub(out.len()) {
                return Err(TOO_BIG);
            }
            out.resize(out.len() + extra, prev as u8);
            same = 0;
            prev = 256;
            continue;
        }
        if u32::from(b) == prev {
            same += 1;
        } else {
            prev = u32::from(b);
            same = 1;
        }
        if out.len() >= limit {
            return Err(TOO_BIG);
        }
        out.push(b);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    /// `bzip2 -LEVEL` of `data`, or None when the tool is not installed.
    fn tool(data: &[u8], level: u8) -> Option<Vec<u8>> {
        let mut child = Command::new("bzip2")
            .arg(format!("-{level}"))
            .arg("-c")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let mut stdin = child.stdin.take()?;
        let input = data.to_vec();
        let writer = std::thread::spawn(move || stdin.write_all(&input));
        let out = child.wait_with_output().ok()?;
        writer.join().ok()?.ok()?;
        Some(out.stdout)
    }

    fn sample(n: usize, seed: u32) -> Vec<u8> {
        let mut x = seed | 1;
        (0..n)
            .map(|i| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                // Text-like with runs, so that every layer is exercised.
                match (x >> 8) % 7 {
                    0 => b'a' + (i % 3) as u8,
                    1 | 2 => b' ',
                    3 => 0,
                    4 => (x >> 16) as u8,
                    _ => b"bzip2 data "[i % 11],
                }
            })
            .collect()
    }

    // Made by `printf hello | bzip2 -9` and `bzip2 -1 </dev/null`.
    const HELLO: [u8; 41] = [
        0x42, 0x5a, 0x68, 0x39, 0x31, 0x41, 0x59, 0x26, 0x53, 0x59, 0x19, 0x31, 0x65, 0x3d, 0x00,
        0x00, 0x00, 0x81, 0x00, 0x02, 0x44, 0xa0, 0x00, 0x21, 0x9a, 0x68, 0x33, 0x4d, 0x07, 0x33,
        0x8b, 0xb9, 0x22, 0x9c, 0x28, 0x48, 0x0c, 0x98, 0xb2, 0x9e, 0x80,
    ];
    const EMPTY: [u8; 14] = [
        0x42, 0x5a, 0x68, 0x31, 0x17, 0x72, 0x45, 0x38, 0x50, 0x90, 0x00, 0x00, 0x00, 0x00,
    ];

    // Made by tools/make_bzip2_randomised.py (one block, randomised, judged by `bzip2 -dc`).
    const RANDOMISED: [u8; 244] = [
        0x42, 0x5a, 0x68, 0x39, 0x31, 0x41, 0x59, 0x26, 0x53, 0x59, 0xe3, 0x24, 0x45, 0x0f, 0x80,
        0x00, 0xa2, 0xbf, 0x80, 0x00, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xe0, 0x3f,
        0x6f, 0xde, 0x10, 0x20, 0x00, 0xa0, 0x38, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0xe0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x60, 0x88,
        0x84, 0x80, 0x04, 0x0c, 0x10, 0x20, 0x4b, 0x81, 0x02, 0x08, 0x08, 0x10, 0xa0, 0x00, 0x93,
        0x02, 0x04, 0x40, 0x91, 0x42, 0xc6, 0x0d, 0x1c, 0x3c, 0x81, 0x12, 0x51, 0x40, 0x81, 0x28,
        0x38, 0x80, 0x10, 0x25, 0x48, 0x96, 0x2f, 0x28, 0x08, 0x13, 0x25, 0x8d, 0x1b, 0x38, 0x74,
        0xf1, 0xf4, 0x08, 0x51, 0x23, 0x48, 0x95, 0x32, 0x75, 0x0a, 0x55, 0x2b, 0x58, 0xb5, 0x72,
        0xf6, 0x0c, 0x59, 0x33, 0x68, 0xd5, 0xb3, 0x77, 0x0e, 0x5d, 0x3b, 0x78, 0xf5, 0xf3, 0xf9,
        0x60, 0x40, 0xaf, 0x02, 0x05, 0xe8, 0x10, 0x32, 0xc0, 0x81, 0x04, 0x04, 0x08, 0x20, 0x20,
        0x41, 0x81, 0x03, 0x2c, 0x08, 0x19, 0xa0, 0x40, 0xc9, 0x02, 0x04, 0x38, 0x10, 0x32, 0x40,
        0x81, 0x9a, 0x04, 0x0c, 0xc0, 0x20, 0x45, 0x01, 0x02, 0x1c, 0x08, 0x19, 0xe0, 0x40, 0xce,
        0x02, 0x06, 0x68, 0x10, 0x23, 0x40, 0x81, 0x9a, 0x04, 0x08, 0x20, 0x20, 0x66, 0x81, 0x02,
        0x20, 0x08, 0x11, 0x20, 0x40, 0x8a, 0x02, 0x06, 0x50, 0x10, 0x33, 0x80, 0x81, 0x0a, 0x00,
        0x0c, 0xe9, 0xe0, 0x40, 0x84, 0x02, 0x04, 0x50, 0x10, 0x24, 0xc0, 0x81, 0x0c, 0x04, 0x08,
        0xa0, 0x20, 0x47, 0x81, 0x02, 0x14, 0x08, 0x1a, 0x02, 0xee, 0x48, 0xa7, 0x0a, 0x12, 0x1c,
        0x64, 0x88, 0xa1, 0xe0,
    ];

    #[test]
    fn known_vectors() {
        assert!(decode(&EMPTY, 0).unwrap().is_empty());
        if let Some(real) = tool(b"hello", 9) {
            assert_eq!(real, HELLO);
        }
        assert_eq!(decode(&HELLO, 5).unwrap(), b"hello");
        assert!(decode(&HELLO, 4).is_err());
    }

    #[test]
    fn randomised_block() {
        let want: Vec<u8> = b"randomised block, the obsolete bzip2 feature. "
            .repeat(7)
            .into_iter()
            .chain(30..90)
            .take(400)
            .collect();
        assert_eq!(decode(&RANDOMISED, want.len()).unwrap(), want);
    }

    #[test]
    fn matches_the_tool_at_every_level() {
        for level in 1..=9u8 {
            let data = sample(1_000 + usize::from(level) * 37_000, u32::from(level));
            let Some(packed) = tool(&data, level) else {
                eprintln!("skipping: bzip2 is not installed");
                return;
            };
            assert_eq!(decode(&packed, data.len()).unwrap(), data, "level {level}");
        }
    }

    #[test]
    fn several_blocks_and_streams() {
        let data = sample(450_000, 9);
        let Some(one) = tool(&data, 1) else {
            return;
        };
        // 450 000 bytes at -1 are five blocks.
        assert_eq!(decode(&one, data.len()).unwrap(), data);
        let two = [one.clone(), one].concat();
        let want = [data.clone(), data].concat();
        assert_eq!(decode(&two, want.len()).unwrap(), want);
        assert!(decode(&two, want.len() - 1).is_err());
    }

    #[test]
    fn long_runs() {
        for data in [vec![b'a'; 1000], vec![0u8; 300_000], vec![7u8; 5]] {
            let Some(packed) = tool(&data, 9) else {
                return;
            };
            assert_eq!(decode(&packed, data.len()).unwrap(), data);
        }
    }

    #[test]
    fn damage_is_an_error() {
        let data = sample(200_000, 3);
        let Some(packed) = tool(&data, 9) else {
            return;
        };
        for at in (4..packed.len() - 1).step_by(997) {
            let mut bad = packed.clone();
            bad[at] ^= 0x10;
            assert!(decode(&bad, data.len() + 10).is_err(), "byte {at}");
        }
        for cut in [0, 3, 10, packed.len() / 2, packed.len() - 1] {
            assert!(decode(&packed[..cut], data.len()).is_err(), "cut {cut}");
        }
        assert!(decode(b"BZh0", 10).is_err());
        assert!(decode(b"hello world", 10).is_err());
    }
}

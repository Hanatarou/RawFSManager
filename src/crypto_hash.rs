//! SHA-1 (local; the `sha2` crate has no SHA-1), MD5, SHA-3, CRC-16/T10-DIF,
//! HMAC, HKDF and PBKDF2.

use sha2::Digest;

/// The hashes the supported formats need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlg {
    /// SHA-1 (ZFS passphrase derivation).
    Sha1,
    /// SHA-256 (APFS key derivation, fscrypt tool).
    Sha256,
    /// SHA-512 (fscrypt HKDF, ZFS keys, APFS).
    Sha512,
    /// RIPEMD-160 (LUKS1 hash specification `ripemd160`).
    Ripemd160,
}

impl HashAlg {
    /// Digest length in bytes.
    pub fn digest_len(self) -> usize {
        match self {
            HashAlg::Sha1 | HashAlg::Ripemd160 => 20,
            HashAlg::Sha256 => 32,
            HashAlg::Sha512 => 64,
        }
    }
    /// Internal block size in bytes.
    pub fn block_len(self) -> usize {
        match self {
            HashAlg::Sha1 | HashAlg::Sha256 | HashAlg::Ripemd160 => 64,
            HashAlg::Sha512 => 128,
        }
    }
}

/// Feeds `data` to a Merkle-Damgård hash of 64-byte blocks: whole blocks go
/// to `compress`, the rest waits in `buf`, `fill` bytes of it.
pub(super) fn absorb(buf: &mut [u8; 64], fill: &mut usize, mut data: &[u8], mut compress: impl FnMut(&[u8])) {
    if *fill > 0 {
        let n = (64 - *fill).min(data.len());
        buf[*fill..*fill + n].copy_from_slice(&data[..n]);
        *fill += n;
        data = &data[n..];
        if *fill == 64 {
            compress(buf);
            *fill = 0;
        }
    }
    let mut blocks = data.chunks_exact(64);
    for block in &mut blocks {
        compress(block);
    }
    let rest = blocks.remainder();
    if !rest.is_empty() {
        buf[..rest.len()].copy_from_slice(rest);
        *fill = rest.len();
    }
}

/// The bytes before the length that end a message of a Merkle-Damgard hash
/// with 64-byte blocks, `fill` of the last one being taken.
pub(crate) fn md_padding(fill: usize) -> Vec<u8> {
    let used = (fill + 1) % 64;
    let zeros = if used <= 56 { 56 - used } else { 120 - used };
    let mut pad = vec![0u8; 1 + zeros];
    pad[0] = 0x80;
    pad
}

/// Incremental SHA-1.
#[derive(Clone)]
pub struct Sha1 {
    h: [u32; 5],
    buf: [u8; 64],
    fill: usize,
    total: u64,
}

impl Default for Sha1 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha1 {
    /// New state.
    pub fn new() -> Sha1 {
        Sha1 {
            h: [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0],
            buf: [0; 64],
            fill: 0,
            total: 0,
        }
    }

    fn compress(h: &mut [u32; 5], blk: &[u8]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([blk[4 * i], blk[4 * i + 1], blk[4 * i + 2], blk[4 * i + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = *h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i / 20 {
                0 => ((b & c) | (!b & d), 0x5A827999u32),
                1 => (b ^ c ^ d, 0x6ED9EBA1),
                2 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    /// Feeds data.
    pub fn update(&mut self, data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        absorb(&mut self.buf, &mut self.fill, data, |b| Self::compress(&mut self.h, b));
    }

    /// Finishes and returns the digest.
    pub fn finalize(mut self) -> [u8; 20] {
        let bits = self.total.wrapping_mul(8);
        let mut pad = md_padding(self.fill);
        pad.extend_from_slice(&bits.to_be_bytes());
        self.update(&pad);
        let mut out = [0u8; 20];
        for i in 0..5 {
            out[4 * i..4 * i + 4].copy_from_slice(&self.h[i].to_be_bytes());
        }
        out
    }
}

#[derive(Clone)]
enum State {
    S1(Sha1),
    S256(sha2::Sha256),
    S512(sha2::Sha512),
    R160(super::ripemd::Ripemd160),
}

/// An incremental hash of any of the three algorithms.
#[derive(Clone)]
pub struct Hasher(State);

impl Hasher {
    /// New hash of `alg`.
    pub fn new(alg: HashAlg) -> Hasher {
        Hasher(match alg {
            HashAlg::Sha1 => State::S1(Sha1::new()),
            HashAlg::Sha256 => State::S256(sha2::Sha256::new()),
            HashAlg::Sha512 => State::S512(sha2::Sha512::new()),
            HashAlg::Ripemd160 => State::R160(super::ripemd::Ripemd160::new()),
        })
    }
    /// Feeds data.
    pub fn update(&mut self, d: &[u8]) {
        match &mut self.0 {
            State::S1(s) => s.update(d),
            State::S256(s) => Digest::update(s, d),
            State::S512(s) => Digest::update(s, d),
            State::R160(s) => s.update(d),
        }
    }
    /// Digest.
    pub fn finalize(self) -> Vec<u8> {
        match &self.0 {
            State::S1(s) => s.clone().finalize().to_vec(),
            State::S256(s) => s.clone().finalize().to_vec(),
            State::S512(s) => s.clone().finalize().to_vec(),
            State::R160(s) => s.clone().finalize().to_vec(),
        }
    }
}

impl Drop for Hasher {
    fn drop(&mut self) {
        // The state can hold key material (the pads of an HMAC, the input of
        // a key derivation): a fresh one is written over it.
        let fresh = match &self.0 {
            State::S1(_) => State::S1(Sha1::new()),
            State::S256(_) => State::S256(sha2::Sha256::new()),
            State::S512(_) => State::S512(sha2::Sha512::new()),
            State::R160(_) => State::R160(super::ripemd::Ripemd160::new()),
        };
        self.0 = fresh;
        // As in `crypto::wipe`: the store is kept without `unsafe`.
        std::hint::black_box(&self.0);
    }
}

/// One-shot digest.
pub fn digest(alg: HashAlg, data: &[u8]) -> Vec<u8> {
    let mut h = Hasher::new(alg);
    h.update(data);
    h.finalize()
}

/// HMAC with precomputed pad states, reusable for many messages (PBKDF2).
#[derive(Clone)]
pub struct Hmac {
    inner: Hasher,
    outer: Hasher,
}

impl Hmac {
    /// Keys the HMAC.
    pub fn new(alg: HashAlg, key: &[u8]) -> Hmac {
        let bl = alg.block_len();
        let mut k = if key.len() > bl {
            digest(alg, key)
        } else {
            key.to_vec()
        };
        k.resize(bl, 0);
        let mut inner = Hasher::new(alg);
        let mut outer = Hasher::new(alg);
        let ip: Vec<u8> = k.iter().map(|b| b ^ 0x36).collect();
        let op: Vec<u8> = k.iter().map(|b| b ^ 0x5c).collect();
        inner.update(&ip);
        outer.update(&op);
        super::wipe(&mut k);
        Hmac { inner, outer }
    }
    /// MAC of the concatenation of `parts`.
    pub fn mac(&self, parts: &[&[u8]]) -> Vec<u8> {
        let mut i = self.inner.clone();
        for p in parts {
            i.update(p);
        }
        let mut o = self.outer.clone();
        o.update(&i.finalize());
        o.finalize()
    }
}

/// One-shot HMAC.
pub fn hmac(alg: HashAlg, key: &[u8], data: &[u8]) -> Vec<u8> {
    Hmac::new(alg, key).mac(&[data])
}

/// HKDF-Extract + Expand (RFC 5869). `out_len` at most 255 digests.
pub fn hkdf(alg: HashAlg, salt: &[u8], ikm: &[u8], info: &[u8], out_len: usize) -> Vec<u8> {
    let salt = if salt.is_empty() {
        vec![0u8; alg.digest_len()]
    } else {
        salt.to_vec()
    };
    let prk = hmac(alg, &salt, ikm);
    hkdf_expand(alg, &prk, info, out_len)
}

/// HKDF-Expand only (fscrypt derives its keys from the master key with an
/// empty-salt extract plus a prefixed info; see `fs_crypt`).
pub fn hkdf_expand(alg: HashAlg, prk: &[u8], info: &[u8], out_len: usize) -> Vec<u8> {
    // RFC 5869: more blocks would repeat the counter, and with it the keys.
    // Every length asked for is a key size fixed in the program.
    // Too long a request gets no key at all, which every cipher refuses.
    if out_len > 255 * alg.digest_len() {
        return Vec::new();
    }
    let m = Hmac::new(alg, prk);
    let mut out = Vec::with_capacity(out_len);
    let mut t: Vec<u8> = Vec::new();
    let mut i = 1u8;
    while out.len() < out_len {
        t = m.mac(&[&t, info, &[i]]);
        out.extend_from_slice(&t);
        i = i.wrapping_add(1);
    }
    out.truncate(out_len);
    out
}

/// PBKDF2 (RFC 8018) with HMAC-`alg`.
pub fn pbkdf2(alg: HashAlg, password: &[u8], salt: &[u8], iters: u32, out_len: usize) -> Vec<u8> {
    let m = Hmac::new(alg, password);
    let mut out = Vec::with_capacity(out_len);
    let mut block = 1u32;
    while out.len() < out_len {
        let mut u = m.mac(&[salt, &block.to_be_bytes()]);
        let mut t = u.clone();
        for _ in 1..iters.max(1) {
            u = m.mac(&[&u]);
            for (a, b) in t.iter_mut().zip(&u) {
                *a ^= *b;
            }
        }
        out.extend_from_slice(&t);
        block += 1;
    }
    out.truncate(out_len);
    out
}

/// CRC-16/T10-DIF (dm-integrity tags).
pub(crate) fn crct10dif(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x8BB7 } else { crc << 1 };
        }
    }
    crc
}

/// MD5 (dm-integrity tags).
pub(crate) fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14,
        20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6,
        10, 15, 21,
    ];
    // floor(|sin(i + 1)| * 2^32)
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    let (mut a0, mut b0, mut c0, mut d0) = (0x6745_2301u32, 0xefcd_ab89u32, 0x98ba_dcfeu32, 0x1032_5476u32);
    // The whole blocks come from `data`; the padding and the length make one
    // or two more.
    let rest = data.chunks_exact(64).remainder();
    let mut tail = [0u8; 128];
    tail[..rest.len()].copy_from_slice(rest);
    tail[rest.len()] = 0x80;
    let end = if rest.len() < 56 { 64 } else { 128 };
    tail[end - 8..end].copy_from_slice(&((data.len() as u64).wrapping_mul(8)).to_le_bytes());
    for chunk in data.chunks_exact(64).chain(tail[..end].chunks_exact(64)) {
        let m: Vec<u32> = chunk.chunks(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64usize {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f2 = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f2.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    for (i, v) in [a0, b0, c0, d0].iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

fn keccak_f(a: &mut [u64; 25]) {
    let mut lfsr: u8 = 1;
    for _ in 0..24 {
        let mut rc = 0u64;
        for j in 0..7 {
            let bit = lfsr & 1 != 0;
            lfsr = if lfsr & 0x80 != 0 { (lfsr << 1) ^ 0x71 } else { lfsr << 1 };
            if bit {
                rc |= 1u64 << ((1u32 << j) - 1);
            }
        }
        let mut c = [0u64; 5];
        for x in 0..5 {
            c[x] = a[x] ^ a[x + 5] ^ a[x + 10] ^ a[x + 15] ^ a[x + 20];
        }
        for x in 0..5 {
            let d = c[(x + 4) % 5] ^ c[(x + 1) % 5].rotate_left(1);
            for y in 0..5 {
                a[x + 5 * y] ^= d;
            }
        }
        let mut cur = a[1];
        let (mut x, mut y) = (1usize, 0usize);
        for t in 0..24usize {
            let (nx, ny) = (y, (2 * x + 3 * y) % 5);
            let tmp = a[nx + 5 * ny];
            a[nx + 5 * ny] = cur.rotate_left((((t + 1) * (t + 2) / 2) % 64) as u32);
            cur = tmp;
            x = nx;
            y = ny;
        }
        for y in 0..5 {
            let row = [a[5 * y], a[5 * y + 1], a[5 * y + 2], a[5 * y + 3], a[5 * y + 4]];
            for x in 0..5 {
                a[x + 5 * y] = row[x] ^ (!row[(x + 1) % 5] & row[(x + 2) % 5]);
            }
        }
        a[0] ^= rc;
    }
}

/// SHA3 with an output of `out_len` bytes (empty for a size SHA3 cannot give).
pub(crate) fn sha3(data: &[u8], out_len: usize) -> Vec<u8> {
    if !(1..100).contains(&out_len) {
        return Vec::new();
    }
    let rate = 200 - 2 * out_len;
    let mut msg = data.to_vec();
    msg.push(0x06);
    while !msg.len().is_multiple_of(rate) {
        msg.push(0);
    }
    let last = msg.len() - 1;
    msg[last] |= 0x80;
    let mut st = [0u64; 25];
    for block in msg.chunks(rate) {
        for (i, w) in block.chunks(8).enumerate() {
            let mut b = [0u8; 8];
            b[..w.len()].copy_from_slice(w);
            st[i] ^= u64::from_le_bytes(b);
        }
        keccak_f(&mut st);
    }
    let mut out = Vec::with_capacity(out_len);
    for w in &st {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out.truncate(out_len);
    out
}

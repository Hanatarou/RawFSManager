//! BLAKE2b and Argon2, the key derivation of LUKS2.

use super::unsup;
use blake2::Blake2bVarCore;
use blake2::digest::block_api::{Buffer, UpdateCore, VariableOutputCore};
use crate::disk::le64;
use crate::fs_core::Result;

// ---------------------------------------------------------------- BLAKE2b

/// BLAKE2b with an output of 1 to 64 bytes (Argon2's longer ones are chained
/// by `h_prime`).
pub(super) fn blake2b(out_len: usize, data: &[u8]) -> Vec<u8> {
    let mut core = Blake2bVarCore::new(out_len).expect("a BLAKE2b output length");
    let mut buffer = Buffer::<Blake2bVarCore>::default();
    buffer.digest_blocks(data, |blocks| core.update_blocks(blocks));
    let mut out = Default::default();
    core.finalize_variable_core(&mut buffer, &mut out);
    out[..out_len].to_vec()
}

// ----------------------------------------------------------------- Argon2

type Block = [u64; 128];

fn h_prime(out_len: usize, x: &[u8]) -> Vec<u8> {
    let mut input = (out_len as u32).to_le_bytes().to_vec();
    input.extend_from_slice(x);
    if out_len <= 64 {
        return blake2b(out_len, &input);
    }
    let r = out_len.div_ceil(32) - 2;
    let mut v = blake2b(64, &input);
    let mut out = v[..32].to_vec();
    for _ in 1..r {
        v = blake2b(64, &v);
        out.extend_from_slice(&v[..32]);
    }
    v = blake2b(out_len - 32 * r, &v);
    out.extend_from_slice(&v);
    out
}

fn gb(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize) {
    let mul = |x: u64, y: u64| 2u64.wrapping_mul(x & 0xffff_ffff).wrapping_mul(y & 0xffff_ffff);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(mul(v[a], v[b]));
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = v[c].wrapping_add(v[d]).wrapping_add(mul(v[c], v[d]));
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(mul(v[a], v[b]));
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]).wrapping_add(mul(v[c], v[d]));
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}

fn perm(v: &mut [u64; 16]) {
    gb(v, 0, 4, 8, 12);
    gb(v, 1, 5, 9, 13);
    gb(v, 2, 6, 10, 14);
    gb(v, 3, 7, 11, 15);
    gb(v, 0, 5, 10, 15);
    gb(v, 1, 6, 11, 12);
    gb(v, 2, 7, 8, 13);
    gb(v, 3, 4, 9, 14);
}

/// Argon2's compression function G(x, y).
fn fill_g(x: &Block, y: &Block) -> Block {
    let mut r = [0u64; 128];
    for i in 0..128 {
        r[i] = x[i] ^ y[i];
    }
    let mut z = r;
    for i in 0..8 {
        let mut v = [0u64; 16];
        v.copy_from_slice(&z[16 * i..16 * i + 16]);
        perm(&mut v);
        z[16 * i..16 * i + 16].copy_from_slice(&v);
    }
    for i in 0..8 {
        let idx: [usize; 16] = [
            2 * i,
            2 * i + 1,
            2 * i + 16,
            2 * i + 17,
            2 * i + 32,
            2 * i + 33,
            2 * i + 48,
            2 * i + 49,
            2 * i + 64,
            2 * i + 65,
            2 * i + 80,
            2 * i + 81,
            2 * i + 96,
            2 * i + 97,
            2 * i + 112,
            2 * i + 113,
        ];
        let mut v = [0u64; 16];
        for (k, &j) in idx.iter().enumerate() {
            v[k] = z[j];
        }
        perm(&mut v);
        for (k, &j) in idx.iter().enumerate() {
            z[j] = v[k];
        }
    }
    for i in 0..128 {
        z[i] ^= r[i];
    }
    z
}

/// The Argon2 variants LUKS2 names (their numbers in the algorithm).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArgonKind {
    I = 1,
    Id = 2,
}

/// Where in the lanes a block is being made.
struct Position {
    pass: u32,
    slice: usize,
    i: usize,
    /// The reference block comes from the same lane.
    same: bool,
    seg_len: usize,
    lane_len: usize,
}

impl Position {
    /// The place in its lane of the block that `j1` picks (RFC 9106, 3.4.1.2).
    fn reference(&self, j1: u64) -> usize {
        let &Position { pass, slice, i, same, seg_len, lane_len } = self;
        let area: i64 = if pass == 0 {
            if slice == 0 {
                i as i64 - 1
            } else if same {
                (slice * seg_len + i) as i64 - 1
            } else {
                (slice * seg_len) as i64 - if i == 0 { 1 } else { 0 }
            }
        } else if same {
            (lane_len - seg_len + i) as i64 - 1
        } else {
            (lane_len - seg_len) as i64 - if i == 0 { 1 } else { 0 }
        };
        let x = (j1 * j1) >> 32;
        let rel = (area as u64) - 1 - ((area as u64 * x) >> 32);
        let start = if pass != 0 && slice != 3 { (slice + 1) * seg_len } else { 0 };
        (start as u64 + rel) as usize % lane_len
    }
}

/// Argon2 (version 0x13).
pub(super) fn argon2(kind: ArgonKind, pw: &[u8], salt: &[u8], t: u32, m: u32, p: u32, out_len: usize) -> Result<Vec<u8>> {
    // BLAKE2b has no empty output
    if out_len == 0 {
        return Err(crate::fs_core::FsError::Corrupt("argon2: empty key".into()));
    }
    let p = p.max(1);
    let m_prime = (4 * p * (m / (4 * p))).max(8 * p) as usize;
    let lane_len = m_prime / p as usize;
    let seg_len = lane_len / 4;
    let mut h0in = Vec::new();
    for v in [p, out_len as u32, m, t, 0x13, kind as u32] {
        h0in.extend_from_slice(&v.to_le_bytes());
    }
    h0in.extend_from_slice(&(pw.len() as u32).to_le_bytes());
    h0in.extend_from_slice(pw);
    h0in.extend_from_slice(&(salt.len() as u32).to_le_bytes());
    h0in.extend_from_slice(salt);
    h0in.extend_from_slice(&0u32.to_le_bytes());
    h0in.extend_from_slice(&0u32.to_le_bytes());
    let h0 = blake2b(64, &h0in);
    crate::crypto::wipe(&mut h0in);
    // up to 4 GiB: a machine without it gets an answer, not an abort
    let mut mem: Vec<Block> = Vec::new();
    if mem.try_reserve_exact(m_prime).is_err() {
        return Err(unsup(format!("this key slot needs {} MiB of memory, more than is free", m_prime / 1024)));
    }
    mem.resize(m_prime, [0u64; 128]);
    let to_block = |b: &[u8]| {
        let mut o = [0u64; 128];
        for (i, w) in o.iter_mut().enumerate() {
            *w = le64(b, i * 8);
        }
        o
    };
    for l in 0..p as usize {
        for i in 0..2u32 {
            let mut x = h0.clone();
            x.extend_from_slice(&i.to_le_bytes());
            x.extend_from_slice(&(l as u32).to_le_bytes());
            mem[l * lane_len + i as usize] = to_block(&h_prime(1024, &x));
        }
    }
    let zero = [0u64; 128];
    for pass in 0..t {
        for slice in 0..4usize {
            for lane in 0..p as usize {
                let indep = kind == ArgonKind::I || (pass == 0 && slice < 2);
                let mut input = [0u64; 128];
                let mut addr = [0u64; 128];
                let next_addr = |input: &mut Block, addr: &mut Block| {
                    input[6] += 1;
                    let a = fill_g(&zero, input);
                    *addr = fill_g(&zero, &a);
                };
                if indep {
                    input[0] = pass as u64;
                    input[1] = lane as u64;
                    input[2] = slice as u64;
                    input[3] = m_prime as u64;
                    input[4] = t as u64;
                    input[5] = kind as u64;
                }
                let mut start = 0;
                if pass == 0 && slice == 0 {
                    start = 2;
                    if indep {
                        next_addr(&mut input, &mut addr);
                    }
                }
                let mut cur = lane * lane_len + slice * seg_len + start;
                let mut prev = if cur.is_multiple_of(lane_len) { cur + lane_len - 1 } else { cur - 1 };
                for i in start..seg_len {
                    let rand = if indep {
                        if i % 128 == 0 {
                            next_addr(&mut input, &mut addr);
                        }
                        addr[i % 128]
                    } else {
                        mem[prev][0]
                    };
                    let (j1, j2) = (rand & 0xffff_ffff, rand >> 32);
                    let ref_lane =
                        if pass == 0 && slice == 0 { lane } else { (j2 % p as u64) as usize };
                    let same = ref_lane == lane;
                    let at = Position { pass, slice, i, same, seg_len, lane_len };
                    let refi = ref_lane * lane_len + at.reference(j1);
                    let mut nb = fill_g(&mem[prev], &mem[refi]);
                    if pass != 0 {
                        for k in 0..128 {
                            nb[k] ^= mem[cur][k];
                        }
                    }
                    mem[cur] = nb;
                    cur += 1;
                    prev = cur - 1;
                }
            }
        }
    }
    let mut c = mem[lane_len - 1];
    for l in 1..p as usize {
        for k in 0..128 {
            c[k] ^= mem[l * lane_len + lane_len - 1][k];
        }
    }
    let mut bytes = Vec::with_capacity(1024);
    for w in c {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    let out = h_prime(out_len, &bytes);
    // the working memory is key material
    crate::crypto::wipe(&mut bytes);
    for b in &mut mem {
        b.fill(std::hint::black_box(0));
    }
    std::hint::black_box(&mem);
    Ok(out)
}

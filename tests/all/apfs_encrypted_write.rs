//! Writing on an encrypted APFS volume made by macOS (`diskutil apfs
//! encryptVolume`, passphrase `rawfs-test-1`, fixtures/apfs-mac/
//! macos-encrypted.bin.gz: a whole disk with a GPT, APFS at byte 20480).
//!
//! The judges, none of them the engine's own decryption:
//!
//! * the engine reads everything back (a second open, partial reads);
//! * a straightforward AES-128-XTS written in this file (textbook AES, the
//!   tweak of IEEE 1619 by 128 bit arithmetic) derives the volume key from
//!   the keybags and decrypts the written image into a plain twin: the tree
//!   nodes the object map flags as encrypted and the data of every file
//!   extent (tweak: crypto id times eight plus the 512 byte unit). The twin
//!   is read by the engine as an unencrypted volume and checked by `apfsck`
//!   (apfsprogs does not understand encrypted volumes: "Software encryption:
//!   not supported"), so the structure and the counts are judged by a real
//!   checker and the decrypted content by this file's own cipher;
//! * file names and contents must not appear in the clear on the disk;
//! * the keybags and the key fields of the container are byte for byte what
//!   macOS wrote.
//!
//! With `RAWFS_JUDGE_OUT=DIR` the written image is kept as
//! `DIR/apfs_enc_written.img.gz` with `DIR/apfs_enc_written.sums` (SHA-256 of
//! every file, `sha256  /path`) for Apple's `fsck_apfs` on a Mac.

use rawfscore::fs_core::unhex;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use rawfscore::crypto::hash::{HashAlg, digest, pbkdf2};
use rawfscore::crypto::wrap;
use rawfscore::fs_apfs::ApfsFs;
use rawfscore::fs_core::{FileSystem, FsError};
use rawfscore::fs_engine::Engine;

use crate::apfs_common::{checkers, fletcher, sha256};
use crate::apfs_roundtrip::pattern;

const PASS: &str = "rawfs-test-1";
const BS: usize = 4096;
/// SHA-256 of random.bin, as macOS printed it after mounting the fixture.
const RANDOM_BIN_SHA: &str = "36619741b1760a618533130d18160fc0b6d501473f5c301dd682a44a2e919327";

fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

// ------------------------------------------------ a textbook AES-XTS ----

fn gmul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    while b != 0 {
        if b & 1 != 0 {
            p ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1b;
        }
        b >>= 1;
    }
    p
}

struct Aes128 {
    rk: [[u8; 16]; 11],
    sbox: [u8; 256],
    inv: [u8; 256],
}

/// Adds a round key to a block.
fn xor_key(b: &mut [u8; 16], k: &[u8; 16]) {
    for (x, y) in b.iter_mut().zip(k) {
        *x ^= y;
    }
}

impl Aes128 {
    fn new(key: &[u8]) -> Aes128 {
        assert_eq!(key.len(), 16);
        let mut sbox = [0u8; 256];
        let mut inv = [0u8; 256];
        for (x, slot) in sbox.iter_mut().enumerate() {
            let y = (1..=255u8).find(|c| gmul(x as u8, *c) == 1).unwrap_or(0);
            let mut r = y;
            for k in 1..5 {
                r ^= y.rotate_left(k);
            }
            r ^= 0x63;
            *slot = r;
            inv[r as usize] = x as u8;
        }
        let mut w = [[0u8; 4]; 44];
        for i in 0..4 {
            w[i].copy_from_slice(&key[4 * i..4 * i + 4]);
        }
        let mut rcon = 1u8;
        for i in 4..44 {
            let mut t = w[i - 1];
            if i % 4 == 0 {
                t = [sbox[t[1] as usize] ^ rcon, sbox[t[2] as usize], sbox[t[3] as usize], sbox[t[0] as usize]];
                rcon = gmul(rcon, 2);
            }
            for j in 0..4 {
                w[i][j] = w[i - 4][j] ^ t[j];
            }
        }
        let mut rk = [[0u8; 16]; 11];
        for r in 0..11 {
            for c in 0..4 {
                rk[r][4 * c..4 * c + 4].copy_from_slice(&w[4 * r + c]);
            }
        }
        Aes128 { rk, sbox, inv }
    }

    fn encrypt(&self, b: &mut [u8; 16]) {
        xor_key(b, &self.rk[0]);
        for round in 1..=10 {
            for x in b.iter_mut() {
                *x = self.sbox[*x as usize];
            }
            let o = *b;
            for r in 0..4 {
                for c in 0..4 {
                    b[r + 4 * c] = o[r + 4 * ((c + r) % 4)];
                }
            }
            if round != 10 {
                for c in 0..4 {
                    let s = [b[4 * c], b[4 * c + 1], b[4 * c + 2], b[4 * c + 3]];
                    b[4 * c] = gmul(s[0], 2) ^ gmul(s[1], 3) ^ s[2] ^ s[3];
                    b[4 * c + 1] = s[0] ^ gmul(s[1], 2) ^ gmul(s[2], 3) ^ s[3];
                    b[4 * c + 2] = s[0] ^ s[1] ^ gmul(s[2], 2) ^ gmul(s[3], 3);
                    b[4 * c + 3] = gmul(s[0], 3) ^ s[1] ^ s[2] ^ gmul(s[3], 2);
                }
            }
            xor_key(b, &self.rk[round]);
        }
    }

    fn decrypt(&self, b: &mut [u8; 16]) {
        xor_key(b, &self.rk[10]);
        for round in (0..10).rev() {
            let o = *b;
            for r in 0..4 {
                for c in 0..4 {
                    b[r + 4 * ((c + r) % 4)] = o[r + 4 * c];
                }
            }
            for x in b.iter_mut() {
                *x = self.inv[*x as usize];
            }
            xor_key(b, &self.rk[round]);
            if round != 0 {
                for c in 0..4 {
                    let s = [b[4 * c], b[4 * c + 1], b[4 * c + 2], b[4 * c + 3]];
                    b[4 * c] = gmul(s[0], 14) ^ gmul(s[1], 11) ^ gmul(s[2], 13) ^ gmul(s[3], 9);
                    b[4 * c + 1] = gmul(s[0], 9) ^ gmul(s[1], 14) ^ gmul(s[2], 11) ^ gmul(s[3], 13);
                    b[4 * c + 2] = gmul(s[0], 13) ^ gmul(s[1], 9) ^ gmul(s[2], 14) ^ gmul(s[3], 11);
                    b[4 * c + 3] = gmul(s[0], 11) ^ gmul(s[1], 13) ^ gmul(s[2], 9) ^ gmul(s[3], 14);
                }
            }
        }
    }
}

struct RefXts {
    data: Aes128,
    tweak: Aes128,
}

impl RefXts {
    fn new(key: &[u8]) -> RefXts {
        assert_eq!(key.len(), 32);
        RefXts { data: Aes128::new(&key[..16]), tweak: Aes128::new(&key[16..]) }
    }

    /// `unit` is the 128 bit tweak (a 64 bit number, little endian).
    fn run(&self, unit: u64, data: &mut [u8], enc: bool) {
        assert_eq!(data.len() % 16, 0);
        let mut t0 = [0u8; 16];
        t0[..8].copy_from_slice(&unit.to_le_bytes());
        self.tweak.encrypt(&mut t0);
        let mut t = u128::from_le_bytes(t0);
        for chunk in data.chunks_exact_mut(16) {
            let tb = t.to_le_bytes();
            let mut blk = [0u8; 16];
            for i in 0..16 {
                blk[i] = chunk[i] ^ tb[i];
            }
            if enc {
                self.data.encrypt(&mut blk);
            } else {
                self.data.decrypt(&mut blk);
            }
            for i in 0..16 {
                chunk[i] = blk[i] ^ tb[i];
            }
            let carry = t >> 127;
            t <<= 1;
            if carry != 0 {
                t ^= 0x87;
            }
        }
    }

    /// `data` in 512 byte units whose first has number `first`.
    fn units(&self, first: u64, data: &mut [u8], enc: bool) {
        for (i, u) in data.chunks_mut(512).enumerate() {
            self.run(first + i as u64, u, enc);
        }
    }
}

#[test]
fn apfs_enc_write_reference_cipher_known_answers() {
    // IEEE 1619-2007 vectors 1 and 2 (AES-128-XTS)
    let x = RefXts::new(&[0u8; 32]);
    let mut d = [0u8; 32];
    x.run(0, &mut d, true);
    assert_eq!(d.to_vec(), unhex("917cf69ebd68b2ec9b9fe9a3eadda692cd43d2f59598ed858c02c2652fbf922e"));
    x.run(0, &mut d, false);
    assert_eq!(d, [0u8; 32]);
    let mut key = vec![0x11u8; 16];
    key.extend_from_slice(&[0x22u8; 16]);
    let x = RefXts::new(&key);
    let mut d = [0x44u8; 32];
    x.run(0x33_3333_3333, &mut d, true);
    assert_eq!(d.to_vec(), unhex("c454185e6a16936e39334038acef838bfb186fff7480adc4289382ecd6d394f0"));
    // FIPS 197 appendix C.1
    let a = Aes128::new(&unhex("000102030405060708090a0b0c0d0e0f"));
    let mut b: [u8; 16] = unhex("00112233445566778899aabbccddeeff").try_into().unwrap();
    a.encrypt(&mut b);
    assert_eq!(b.to_vec(), unhex("69c4e0d86a7b0430d8cdb78070b4c55a"));
    a.decrypt(&mut b);
    assert_eq!(b.to_vec(), unhex("00112233445566778899aabbccddeeff"));
}

// ------------------------------------------------ checksums and keys ----

fn seal(b: &mut [u8]) {
    let c = fletcher(b);
    b[0..8].copy_from_slice(&c.to_le_bytes());
}

fn sum_ok(b: &[u8]) -> bool {
    fletcher(b) == le64(b, 0)
}

/// The entries (uuid, tag, data) of a decrypted keybag block.
fn bag_entries(b: &[u8]) -> Vec<([u8; 16], u16, Vec<u8>)> {
    let n = u16::from_le_bytes([b[0x22], b[0x23]]) as usize;
    let mut at = 0x30;
    let mut out = Vec::new();
    for _ in 0..n {
        let len = u16::from_le_bytes([b[at + 18], b[at + 19]]) as usize;
        out.push((
            b[at..at + 16].try_into().unwrap(),
            u16::from_le_bytes([b[at + 16], b[at + 17]]),
            b[at + 24..at + 24 + len].to_vec(),
        ));
        at += (len + 24 + 15) & !15;
    }
    out
}

/// The (tag, content) list of a DER structure at one level.
fn tlvs(b: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut at = 0;
    let mut out = Vec::new();
    while at + 2 <= b.len() {
        let tag = b[at];
        let (len, hdr) = if b[at + 1] < 0x80 {
            (b[at + 1] as usize, 2)
        } else {
            let n = (b[at + 1] & 0x7f) as usize;
            (b[at + 2..at + 2 + n].iter().fold(0usize, |a, x| (a << 8) | *x as usize), 2 + n)
        };
        out.push((tag, b[at + hdr..at + hdr + len].to_vec()));
        at += hdr + len;
    }
    out
}

/// The fields of a key record: `30 { 80, 81, 82, a3 { 80 int, 81 uuid, 82
/// info, 83 wrapped key, 84 iterations, 85 salt } }`; those of the inner
/// sequence.
fn der_fields(b: &[u8], out: &mut Vec<(u8, Vec<u8>)>) {
    let outer = tlvs(b);
    let seq = tlvs(&outer[0].1);
    let inner = seq.iter().find(|x| x.0 == 0xa3).expect("a3");
    out.extend(tlvs(&inner.1));
}

fn field(f: &[(u8, Vec<u8>)], tag: u8) -> Vec<u8> {
    f.iter().find(|x| x.0 == tag).map(|x| x.1.clone()).unwrap_or_default()
}

/// The 32 byte volume key, found the way the Apple File System Reference
/// describes it, with this file's cipher: the container keybag (AES-XTS
/// keyed by the container UUID twice) names the volume's keybag and holds
/// the wrapped volume key; the volume keybag holds the passphrase record.
fn volume_key(cont: &[u8]) -> ([u8; 32], [u8; 16]) {
    let uuid: [u8; 16] = cont[0x48..0x58].try_into().unwrap();
    let (kstart, kcount) = (le64(cont, 0x510) as usize, le64(cont, 0x518) as usize);
    assert_eq!(kcount, 1);
    let decrypt = |blockno: usize, owner: &[u8; 16]| {
        let mut key = owner.to_vec();
        key.extend_from_slice(owner);
        let x = RefXts::new(&key);
        let mut b = cont[blockno * BS..(blockno + 1) * BS].to_vec();
        x.units((blockno * 8) as u64, &mut b, false);
        assert!(sum_ok(&b), "keybag checksum");
        b
    };
    let cbag = bag_entries(&decrypt(kstart, &uuid));
    let vek = cbag.iter().find(|e| e.1 == 2).expect("volume key record");
    let vol = vek.0;
    let range = cbag.iter().find(|e| e.1 == 3 && e.0 == vol).expect("volume keybag range");
    let vbag = bag_entries(&decrypt(le64(&range.2, 0) as usize, &vol));
    let rec = vbag.iter().find(|e| e.1 == 3).expect("unlock record");
    let (mut kf, mut vf) = (Vec::new(), Vec::new());
    der_fields(&rec.2, &mut kf);
    der_fields(&vek.2, &mut vf);
    let iters = field(&kf, 0x84).iter().fold(0u32, |a, x| (a << 8) | u32::from(*x));
    let dk = pbkdf2(HashAlg::Sha256, PASS.as_bytes(), &field(&kf, 0x85), iters, 32);
    let short = field(&kf, 0x82)[0] & 2 != 0;
    let (klen, wlen) = if short { (16, 24) } else { (32, 40) };
    let kek = wrap::unwrap(&dk[..klen], &field(&kf, 0x83)[..wlen]).expect("KEK");
    let wv = field(&vf, 0x83);
    let mut out = [0u8; 32];
    if short {
        let k = wrap::unwrap(&kek, &wv[..24]).expect("VEK");
        let mut seed = k.clone();
        seed.extend_from_slice(&vol);
        let h = digest(HashAlg::Sha256, &seed);
        out[..16].copy_from_slice(&k);
        out[16..].copy_from_slice(&h[..16]);
    } else {
        out.copy_from_slice(&wrap::unwrap(&kek, &wv[..40]).expect("VEK"));
    }
    (out, vol)
}

// ------------------------------------------------------- the image ----

struct Img {
    path: PathBuf,
    off: u64,
}

impl Drop for Img {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn fixture_gz() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for d in ["fixtures", "fixtures/fixtures"] {
        let p = root.join(d).join("apfs-mac/macos-encrypted.bin.gz");
        if p.exists() {
            return Some(p);
        }
    }
    eprintln!("skipping: fixtures/apfs-mac/macos-encrypted.bin.gz missing");
    crate::strict::missing("apfs-mac/macos-encrypted.bin.gz");
    None
}

/// A fresh copy of the macOS image.
fn unpack(tag: &str) -> Option<Img> {
    let gz = fixture_gz()?;
    let dir = std::env::temp_dir().join("rawfs-apfs-tests");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("encw-{tag}-{}.img", std::process::id()));
    crate::sparse::gunzip_to(&gz, &p).unwrap();
    let raw = std::fs::read(&p).unwrap();
    let off = if raw.len() > 1056 && &raw[512..520] == b"EFI PART" { le64(&raw, 1024 + 32) * 512 } else { 0 };
    Some(Img { path: p, off })
}

fn open_with(img: &Img, write: bool) -> ApfsFs {
    let src = if write {
        rawfscore::disk::FileSource::open_rw(img.path.to_str().unwrap())
    } else {
        rawfscore::disk::FileSource::open(img.path.to_str().unwrap())
    }
    .expect("open image");
    unlock(ApfsFs::open(Box::new(src), img.off, write).expect("open"), write)
}

fn unlock(mut fs: ApfsFs, write: bool) -> ApfsFs {
    let parts = fs.locked();
    assert_eq!(parts.len(), 1, "one locked volume");
    fs.unlock(&parts[0].id, PASS).expect("unlock");
    assert!(fs.locked().is_empty());
    if write {
        assert!(fs.writable(), "writable: {:?} {:?}", fs.info().warnings, fs.info().features);
        assert!(fs.info().features.iter().any(|f| f.contains("encrypted (unlocked)")));
    }
    fs
}

fn open_rw(img: &Img) -> ApfsFs {
    open_with(img, true)
}
fn open_ro(img: &Img) -> ApfsFs {
    open_with(img, false)
}

fn put(fs: &mut ApfsFs, path: &str, data: &[u8]) {
    let mut r = data;
    fs.write_from(path, data.len() as u64, &mut r).unwrap_or_else(|e| panic!("write {path}: {e}"));
}

// ------------------------------------------------------ the model ----

#[derive(Default, Clone)]
struct Model {
    files: BTreeMap<String, Vec<u8>>,
    dirs: BTreeSet<String>,
    links: BTreeMap<String, String>,
    xattrs: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
}

impl Model {
    fn rename(&mut self, from: &str, to: &str) {
        let re = |p: &str| -> Option<String> {
            if p == from {
                Some(to.to_string())
            } else {
                p.strip_prefix(&format!("{from}/")).map(|r| format!("{to}/{r}"))
            }
        };
        self.files = std::mem::take(&mut self.files).into_iter().map(|(k, v)| (re(&k).unwrap_or(k), v)).collect();
        self.dirs = std::mem::take(&mut self.dirs).into_iter().map(|k| re(&k).unwrap_or(k)).collect();
        self.links = std::mem::take(&mut self.links).into_iter().map(|(k, v)| (re(&k).unwrap_or(k), v)).collect();
        self.xattrs = std::mem::take(&mut self.xattrs).into_iter().map(|(k, v)| (re(&k).unwrap_or(k), v)).collect();
    }
    fn remove(&mut self, p: &str) {
        let under = format!("{p}/");
        self.files.retain(|k, _| k != p && !k.starts_with(&under));
        self.dirs.retain(|k| k != p && !k.starts_with(&under));
        self.links.retain(|k, _| k != p && !k.starts_with(&under));
        self.xattrs.retain(|k, _| k != p && !k.starts_with(&under));
    }
}

fn walk(fs: &ApfsFs, dir: &str, files: &mut BTreeSet<String>, dirs: &mut BTreeSet<String>, links: &mut BTreeSet<String>) {
    for e in fs.list(if dir.is_empty() { "/" } else { dir }).unwrap() {
        let p = format!("{dir}/{}", e.name);
        if e.is_symlink {
            links.insert(p);
        } else if e.is_dir {
            dirs.insert(p.clone());
            walk(fs, &p, files, dirs, links);
        } else {
            files.insert(p);
        }
    }
}

/// The whole tree of the volume against the model: names, contents, link
/// targets, attributes; every file read twice (whole, and in pieces that
/// start and end inside 512 byte units).
fn check(fs: &ApfsFs, m: &Model, when: &str) {
    let (mut files, mut dirs, mut links) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    walk(fs, "", &mut files, &mut dirs, &mut links);
    assert_eq!(files, m.files.keys().cloned().collect::<BTreeSet<_>>(), "{when}: files");
    assert_eq!(dirs, m.dirs, "{when}: folders");
    assert_eq!(links, m.links.keys().cloned().collect::<BTreeSet<_>>(), "{when}: links");
    for (p, want) in &m.files {
        let got = fs.read_file_all(p, 1 << 28).unwrap_or_else(|e| panic!("{when}: read {p}: {e}"));
        assert!(got == *want, "{when}: {p} differs ({} bytes, want {})", got.len(), want.len());
        assert_eq!(fs.lookup(p).unwrap().size, want.len() as u64, "{when}: size of {p}");
        if want.len() > 1500 {
            let mut part = vec![0u8; 1301];
            let at = (want.len() as u64 / 2) | 3;
            let n = fs.read_file(p, at, &mut part).unwrap();
            assert_eq!(&part[..n], &want[at as usize..at as usize + n], "{when}: partial read of {p}");
        }
    }
    for (p, t) in &m.links {
        assert_eq!(fs.lookup(p).unwrap().size, t.len() as u64, "{when}: link {p}");
        assert_eq!(fs.read_file_all(p, 4096).unwrap(), t.as_bytes(), "{when}: link target {p}");
    }
    for p in m.files.keys().chain(m.dirs.iter()) {
        let got: BTreeMap<String, Vec<u8>> = fs
            .attributes(p)
            .unwrap()
            .into_iter()
            .filter(|(n, _)| n.starts_with("user."))
            .collect();
        assert_eq!(got, m.xattrs.get(p).cloned().unwrap_or_default(), "{when}: attributes of {p}");
    }
}

// ------------------------------------------------- the plain twin ----

/// The leaf records of a fixed-size key/value B-tree (an object map):
/// (block of the node, index in it, oid, xid, flags, paddr).
fn omap_leaves(c: &[u8], node: usize, out: &mut Vec<(usize, usize, u64, u64, u32, u64)>) {
    let b = &c[node * BS..(node + 1) * BS];
    assert!(sum_ok(b), "omap node {node}");
    let flags = u16::from_le_bytes([b[32], b[33]]);
    let level = u16::from_le_bytes([b[34], b[35]]);
    let n = le32(b, 36) as usize;
    let toff = u16::from_le_bytes([b[40], b[41]]) as usize;
    let tlen = u16::from_le_bytes([b[42], b[43]]) as usize;
    let ks = 56 + toff + tlen;
    let vend = BS - if flags & 1 != 0 { 40 } else { 0 };
    for i in 0..n {
        let ko = u16::from_le_bytes([b[56 + toff + 4 * i], b[57 + toff + 4 * i]]) as usize;
        let vo = u16::from_le_bytes([b[58 + toff + 4 * i], b[59 + toff + 4 * i]]) as usize;
        let (oid, xid) = (le64(b, ks + ko), le64(b, ks + ko + 8));
        if level == 0 {
            let v = vend - vo;
            out.push((node, i, oid, xid, le32(b, v), le64(b, v + 8)));
        } else {
            omap_leaves(c, le64(b, vend - vo) as usize, out);
        }
    }
}

/// Removes the crypto state record of the volume key (object 4, type 7)
/// from a decrypted leaf node of the file-system tree, keeping the node
/// valid: the table of contents closes the gap, the key and the value go on
/// the free lists. False when the node has no such record.
fn remove_crypto_state(b: &mut [u8]) -> bool {
    let flags = u16::from_le_bytes([b[32], b[33]]);
    let n = le32(b, 36) as usize;
    let toff = u16::from_le_bytes([b[40], b[41]]) as usize;
    let ks = 56 + toff + u16::from_le_bytes([b[42], b[43]]) as usize;
    let vend = BS - if flags & 1 != 0 { 40 } else { 0 };
    let want = (7u64 << 60) | 4;
    for i in 0..n {
        let t = 56 + toff + 8 * i;
        let ko = u16::from_le_bytes([b[t], b[t + 1]]) as usize;
        let kl = u16::from_le_bytes([b[t + 2], b[t + 3]]) as usize;
        let vo = u16::from_le_bytes([b[t + 4], b[t + 5]]) as usize;
        let vl = u16::from_le_bytes([b[t + 6], b[t + 7]]) as usize;
        if kl != 8 || le64(b, ks + ko) != want {
            continue;
        }
        assert_eq!(vl, 24, "crypto state value");
        assert_eq!(le32(b, vend - vo), 1, "the reference count macOS keeps is one");
        // the lists must be empty to put the only entries on them
        assert_eq!(u16::from_le_bytes([b[50], b[51]]), 0, "key free list is empty");
        assert_eq!(u16::from_le_bytes([b[54], b[55]]), 0, "value free list is empty");
        b.copy_within(t + 8..56 + toff + 8 * n, t);
        b[56 + toff + 8 * (n - 1)..56 + toff + 8 * n].fill(0);
        b[36..40].copy_from_slice(&((n - 1) as u32).to_le_bytes());
        // free list entries live in the freed space: next offset, length
        b[ks + ko..ks + ko + 2].copy_from_slice(&0xffffu16.to_le_bytes());
        b[ks + ko + 2..ks + ko + 4].copy_from_slice(&8u16.to_le_bytes());
        b[48..50].copy_from_slice(&(ko as u16).to_le_bytes());
        b[50..52].copy_from_slice(&8u16.to_le_bytes());
        b[vend - vo..vend - vo + 2].copy_from_slice(&0xffffu16.to_le_bytes());
        b[vend - vo + 2..vend - vo + 4].copy_from_slice(&24u16.to_le_bytes());
        b[52..54].copy_from_slice(&(vo as u16).to_le_bytes());
        b[54..56].copy_from_slice(&24u16.to_le_bytes());
        return true;
    }
    false
}

/// Turns the encrypted container `cont` (every block as written) into the
/// plain volume it holds, with this file's cipher alone: nodes and file data
/// decrypted, the flags and keys that say "encrypted" cleared. Returns how
/// many tree nodes and data blocks were decrypted.
fn plain_twin(cont: &mut [u8], key: &[u8; 32]) -> (usize, usize) {
    let x = RefXts::new(key);
    let nblocks = cont.len() / BS;
    // the newest checkpoint superblock: the one with the highest transaction
    // id in the checkpoint descriptor area (block zero may be a write behind)
    assert_eq!(&cont[32..36], b"NXSB");
    assert_eq!(le32(cont, 0x68) >> 31, 0, "contiguous descriptor area");
    let (dbase, dn) = (le64(cont, 0x70) as usize, le32(cont, 0x68) as usize);
    let nx: Vec<u8> = (dbase..dbase + dn)
        .map(|n| &cont[n * BS..(n + 1) * BS])
        .filter(|b| &b[32..36] == b"NXSB" && sum_ok(b))
        .max_by_key(|b| le64(b, 16))
        .expect("a checkpoint")
        .to_vec();
    let nx_omap = le64(&nx, 0xa0) as usize;
    let mut cl = Vec::new();
    omap_leaves(cont, le64(&cont[nx_omap * BS..], 0x30) as usize, &mut cl);
    let vol_oid = le64(&nx, 0xb8);
    let vsb = cl.iter().filter(|e| e.2 == vol_oid).max_by_key(|e| e.3).expect("volume").5 as usize;
    let vom = le64(&cont[vsb * BS..], 0x80) as usize;
    let mut vl = Vec::new();
    omap_leaves(cont, le64(&cont[vom * BS..], 0x30) as usize, &mut vl);
    let mut nodes = 0;
    let mut dropped_state: Option<usize> = None;
    let mut extents: BTreeMap<usize, (usize, u64)> = BTreeMap::new();
    for e in vl.iter().filter(|e| e.4 & 4 != 0) {
        let p = e.5 as usize;
        assert!(p < nblocks);
        let mut blk = cont[p * BS..(p + 1) * BS].to_vec();
        x.units((p * 8) as u64, &mut blk, false);
        assert!(sum_ok(&blk), "tree node at {p} does not decrypt to a valid object");
        nodes += 1;
        let flags = u16::from_le_bytes([blk[32], blk[33]]);
        let level = u16::from_le_bytes([blk[34], blk[35]]);
        if flags & 2 != 0 && level == 0 {
            let n = le32(&blk, 36) as usize;
            let toff = u16::from_le_bytes([blk[40], blk[41]]) as usize;
            let tlen = u16::from_le_bytes([blk[42], blk[43]]) as usize;
            let ks = 56 + toff + tlen;
            let vend = BS - if flags & 1 != 0 { 40 } else { 0 };
            for i in 0..n {
                let t = 56 + toff + 8 * i;
                let ko = u16::from_le_bytes([blk[t], blk[t + 1]]) as usize;
                let vo = u16::from_le_bytes([blk[t + 4], blk[t + 5]]) as usize;
                let vlen = u16::from_le_bytes([blk[t + 6], blk[t + 7]]) as usize;
                if le64(&blk, ks + ko) >> 60 != 8 || vlen != 24 {
                    continue;
                }
                let v = vend - vo;
                let (word, pblock, crypto) = (le64(&blk, v), le64(&blk, v + 8), le64(&blk, v + 16));
                if pblock == 0 {
                    assert_eq!((word >> 56, crypto), (0, 0), "a hole has no crypto id");
                    continue;
                }
                assert_eq!(crypto, pblock, "the crypto id is the number of the extent's first block");
                assert_eq!(word >> 56, 1, "the crypto id is flagged as embedded");
                let len = (word & 0x00ff_ffff_ffff_ffff) as usize;
                assert_eq!(len % BS, 0);
                let old = extents.insert(pblock as usize, (len, crypto));
                assert!(old.is_none() || old == Some((len, crypto)), "two different extents at one block");
                blk[v..v + 8].copy_from_slice(&(word & 0x00ff_ffff_ffff_ffff).to_le_bytes());
                blk[v + 16..v + 24].copy_from_slice(&0u64.to_le_bytes());
            }
        }
        // The crypto state of the volume key is how a volume says it is
        // encrypted; the checker of a plain volume refuses it, so the twin
        // drops it (record, table entry, free lists, record count).
        if flags & 2 != 0 && level == 0 && remove_crypto_state(&mut blk) {
            assert_eq!(dropped_state, None, "one crypto state record");
            dropped_state = Some(p);
        }
        // the plain twin is not encrypted: its nodes lose OBJ_ENCRYPTED too
        let t = le32(&blk, 24) & !0x1000_0000;
        blk[24..28].copy_from_slice(&t.to_le_bytes());
        seal(&mut blk);
        cont[p * BS..(p + 1) * BS].copy_from_slice(&blk);
    }
    // the record count in the footer of the root of the tree
    let root_oid = le64(&cont[vsb * BS..], 0x88);
    let root = vl.iter().filter(|e| e.2 == root_oid).max_by_key(|e| e.3).expect("root").5 as usize;
    if dropped_state.is_some() {
        let b = &mut cont[root * BS..(root + 1) * BS];
        assert_eq!(u16::from_le_bytes([b[32], b[33]]) & 1, 1, "root flag");
        let at = BS - 40 + 24;
        let n = le64(b, at);
        b[at..at + 8].copy_from_slice(&(n - 1).to_le_bytes());
        seal(b);
    }
    // file data; the extents are disjoint (a block belongs to one extent)
    let mut data_blocks = 0;
    let mut last_end = 0usize;
    for (&pb, &(len, crypto)) in &extents {
        assert!(pb >= last_end, "extents overlap at {pb}");
        last_end = pb + len / BS;
        x.units(crypto * 8, &mut cont[pb * BS..pb * BS + len], false);
        data_blocks += len / BS;
    }
    // object map entries: not encrypted any more
    for e in vl.iter().filter(|e| e.4 & 4 != 0) {
        let n = e.0;
        let b = &mut cont[n * BS..(n + 1) * BS];
        let toff = u16::from_le_bytes([b[40], b[41]]) as usize;
        let vo = u16::from_le_bytes([b[58 + toff + 4 * e.1], b[59 + toff + 4 * e.1]]) as usize;
        let vend = BS - if u16::from_le_bytes([b[32], b[33]]) & 1 != 0 { 40 } else { 0 };
        let f = le32(b, vend - vo) & !4;
        b[vend - vo..vend - vo + 4].copy_from_slice(&f.to_le_bytes());
        seal(b);
    }
    // volume superblocks: no longer encrypted; container superblocks: no keybag
    for n in 0..nblocks {
        let b = &mut cont[n * BS..(n + 1) * BS];
        if &b[32..36] == b"APSB" && sum_ok(b) {
            let f = (le64(b, 0x108) | 1) & !8;
            b[0x108..0x110].copy_from_slice(&f.to_le_bytes());
            seal(b);
        }
    }
    // The container keybag: apfsck understands only the keybags of iOS
    // images (entries without padding, the 40 byte wrapped key), so the twin
    // gets such a keybag, in the clear, naming the same volume keybag block.
    let (kstart, _) = (le64(cont, 0x510) as usize, 1);
    let uuid: [u8; 16] = cont[0x48..0x58].try_into().unwrap();
    let kb = RefXts::new(&[uuid, uuid].concat());
    let mut old = cont[kstart * BS..(kstart + 1) * BS].to_vec();
    kb.units((kstart * 8) as u64, &mut old, false);
    let entries = bag_entries(&old);
    let vol = entries.iter().find(|e| e.1 == 2).expect("vek").0;
    let range = entries.iter().find(|e| e.1 == 3).expect("range").2.clone();
    let mut nb = vec![0u8; BS];
    nb[8..16].fill(0);
    nb[16..24].copy_from_slice(&le64(&old, 16).to_le_bytes());
    nb[24..28].copy_from_slice(&0x6b65_7973u32.to_le_bytes());
    nb[0x20..0x22].copy_from_slice(&2u16.to_le_bytes());
    nb[0x22..0x24].copy_from_slice(&2u16.to_le_bytes());
    let mut at = 0x30;
    for (tag, data) in [(2u16, vec![0x5au8; 0x28]), (3u16, range)] {
        nb[at..at + 16].copy_from_slice(&vol);
        nb[at + 16..at + 18].copy_from_slice(&tag.to_le_bytes());
        nb[at + 18..at + 20].copy_from_slice(&(data.len() as u16).to_le_bytes());
        nb[at + 24..at + 24 + data.len()].copy_from_slice(&data);
        at += 24 + data.len();
    }
    at += 24;
    nb[0x24..0x28].copy_from_slice(&((at - 0x30) as u32).to_le_bytes());
    seal(&mut nb);
    cont[kstart * BS..(kstart + 1) * BS].copy_from_slice(&nb);
    (nodes, data_blocks)
}

/// The container of a whole-disk image.
fn container(img: &Img) -> Vec<u8> {
    let raw = std::fs::read(&img.path).unwrap();
    let c = &raw[img.off as usize..];
    let n = le32(c, 0x24) as usize * le64(c, 0x28) as usize;
    c[..n.min(c.len())].to_vec()
}

/// Judges a written image: the engine and `apfsck` on the plain twin made
/// with this file's cipher. `model` is what the volume must hold.
fn judge_twin(img: &Img, model: &Model, when: &str) {
    let cont = container(img);
    let (key, _) = volume_key(&cont);
    let mut twin = cont.clone();
    let (nodes, blocks) = plain_twin(&mut twin, &key);
    assert!(nodes > 0 && blocks > 0, "{when}: nothing was encrypted?");
    let dir = std::env::temp_dir().join("rawfs-apfs-tests");
    let p = dir.join(format!("encw-twin-{}-{}.img", std::process::id(), when.replace([' ', ':', ','], "_")));
    crate::sparse::write(&p, &twin).unwrap();
    {
        let src = rawfscore::disk::FileSource::open(p.to_str().unwrap()).unwrap();
        let fs = ApfsFs::open(Box::new(src), 0, false).unwrap_or_else(|e| panic!("{when}: twin: {e}"));
        assert!(fs.locked().is_empty(), "{when}: the twin is plain");
        check(&fs, model, &format!("{when} (plain twin)"));
    }
    for ck in checkers() {
        let o = Command::new(&ck).arg("-w").arg(&p).output().expect("apfsck");
        let out = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        assert!(o.status.success() && out.trim().is_empty(), "{when}: {ck} -w on the plain twin:\n{out}");
    }
    if checkers().is_empty() {
        eprintln!("skipped: apfsck missing (the twin was still read and compared)");
        assert!(!crate::strict::required("RAWFS_REQUIRE_TOOLS"), "apfsck missing (RAWFS_REQUIRE_TOOLS)");
    }
    let _ = std::fs::remove_file(&p);
}

fn count(hay: &[u8], needle: &[u8]) -> usize {
    hay.windows(needle.len()).filter(|w| *w == needle).count()
}

/// Neither names nor contents appear in the clear anywhere on the disk.
fn assert_no_clear_text(img: &Img, needles: &[&[u8]], when: &str) {
    let raw = std::fs::read(&img.path).unwrap();
    for n in needles {
        assert_eq!(count(&raw, n), 0, "{when}: {:?} is on the disk in the clear", String::from_utf8_lossy(n));
    }
}

fn keybag_blocks(img: &Img) -> (Vec<u8>, Vec<u8>) {
    let c = container(img);
    let (start, n) = (le64(&c, 0x510) as usize, le64(&c, 0x518) as usize);
    let cb = c[start * BS..(start + n) * BS].to_vec();
    // the volume keybag: the block range the container keybag names
    let (key, vol) = volume_key(&c);
    let _ = key;
    let mut k = c[0x48..0x58].to_vec();
    k.extend_from_slice(&c[0x48..0x58]);
    let x = RefXts::new(&k);
    let mut b = cb.clone();
    x.units((start * 8) as u64, &mut b, false);
    let range = bag_entries(&b).into_iter().find(|e| e.1 == 3 && e.0 == vol).unwrap();
    let vs = le64(&range.2, 0) as usize;
    (cb, c[vs * BS..(vs + 1) * BS].to_vec())
}

// ------------------------------------------------------ the tests ----

fn initial_model(fs: &ApfsFs) -> Model {
    let mut m = Model::default();
    let secret = fs.read_file_all("/secret.txt", 1 << 20).unwrap();
    assert_eq!(String::from_utf8_lossy(&secret).trim(), "rawfs encrypted sample");
    let random = fs.read_file_all("/random.bin", 1 << 20).unwrap();
    assert_eq!(sha256(&random), RANDOM_BIN_SHA);
    m.files.insert("/secret.txt".into(), secret);
    m.files.insert("/random.bin".into(), random);
    m
}

/// Every kind of change, one after the other, each checked by a fresh open;
/// the final image is judged by the plain twin and `apfsck`, and kept for
/// Apple's `fsck_apfs` when `RAWFS_JUDGE_OUT` is set.
#[test]
fn apfs_encrypted_volume_is_written_like_macos() {
    let Some(img) = unpack("all") else { return };
    let (cb0, vb0) = keybag_blocks(&img);
    let nx_keys0: Vec<u8> = container(&img)[0x510..0x520].to_vec();
    let mut m = initial_model(&open_ro(&img));
    let mut step = 0;
    let mut fs = open_rw(&img);
    let mut done = |fs: ApfsFs, m: &Model, what: &str| -> ApfsFs {
        step += 1;
        drop(fs);
        check(&open_ro(&img), m, &format!("step {step} ({what})"));
        open_rw(&img)
    };

    // 1 a small file, 2 a large one
    let hello = b"hello from RawFSManager, written to an encrypted APFS volume".to_vec();
    put(&mut fs, "/hello.txt", &hello);
    m.files.insert("/hello.txt".into(), hello);
    fs = done(fs, &m, "small file");
    let big = pattern(3_000_001, 11);
    put(&mut fs, "/big.bin", &big);
    m.files.insert("/big.bin".into(), big.clone());
    fs = done(fs, &m, "large file");

    // 3 folders, 4 many files (more than one tree node holds)
    fs.make_dir("/docs").unwrap();
    fs.make_dir("/docs/sub").unwrap();
    m.dirs.insert("/docs".into());
    m.dirs.insert("/docs/sub".into());
    fs = done(fs, &m, "folders");
    for i in 0..160 {
        let d = pattern(40 + i * 37 % 9000, 100 + i as u64);
        let p = format!("/docs/n{i:03}-zz-unique-name-xyz");
        put(&mut fs, &p, &d);
        m.files.insert(p, d);
    }
    fs = done(fs, &m, "many files");

    // 5 overwrite a file macOS made, with something shorter
    let s2 = b"the secret changed".to_vec();
    put(&mut fs, "/secret.txt", &s2);
    m.files.insert("/secret.txt".into(), s2);
    fs = done(fs, &m, "overwrite a macOS file");
    // 6 append (the app reads the old data and writes it back with more)
    let mut longer = big.clone();
    longer.extend_from_slice(&pattern(777_777, 12));
    put(&mut fs, "/big.bin", &longer);
    m.files.insert("/big.bin".into(), longer.clone());
    fs = done(fs, &m, "append");
    // 7 truncate, 8 an empty file, 9 a sparse file (zero blocks are holes)
    let cut = longer[..1_234_567].to_vec();
    put(&mut fs, "/big.bin", &cut);
    m.files.insert("/big.bin".into(), cut);
    put(&mut fs, "/empty", b"");
    m.files.insert("/empty".into(), Vec::new());
    let mut sparse = pattern(300_000, 13);
    sparse[40_000..200_000].fill(0);
    put(&mut fs, "/sparse.bin", &sparse);
    m.files.insert("/sparse.bin".into(), sparse);
    fs = done(fs, &m, "truncate, empty, sparse");

    // 10 delete a file macOS made (its extent has a crypto id), 11 a folder
    fs.delete("/random.bin", false).unwrap();
    m.remove("/random.bin");
    fs.delete("/docs/n010-zz-unique-name-xyz", false).unwrap();
    m.remove("/docs/n010-zz-unique-name-xyz");
    fs = done(fs, &m, "delete files");

    // 12 rename and move files and folders
    fs.rename("/hello.txt", "/docs/hello2.txt").unwrap();
    m.rename("/hello.txt", "/docs/hello2.txt");
    fs.rename("/docs/sub", "/docs/sub2").unwrap();
    m.rename("/docs/sub", "/docs/sub2");
    put(&mut fs, "/docs/sub2/in.bin", &pattern(70_000, 14));
    m.files.insert("/docs/sub2/in.bin".into(), pattern(70_000, 14));
    fs.rename("/docs/sub2", "/moved").unwrap();
    m.rename("/docs/sub2", "/moved");
    fs = done(fs, &m, "rename and move");

    // 13 attributes: small, large (a stream), replaced, removed
    fs.set_attribute("/big.bin", "user.small", Some(b"tiny")).unwrap();
    fs.set_attribute("/big.bin", "user.large", Some(&pattern(20_000, 15))).unwrap();
    fs.set_attribute("/docs", "user.dir", Some(b"on a folder")).unwrap();
    fs.set_attribute("/big.bin", "user.gone", Some(&pattern(9_000, 16))).unwrap();
    fs.set_attribute("/big.bin", "user.gone", None).unwrap();
    fs.set_attribute("/big.bin", "user.small", Some(&pattern(5_000, 17))).unwrap();
    let xs = m.xattrs.entry("/big.bin".into()).or_default();
    xs.insert("user.large".into(), pattern(20_000, 15));
    xs.insert("user.small".into(), pattern(5_000, 17));
    m.xattrs.entry("/docs".into()).or_default().insert("user.dir".into(), b"on a folder".to_vec());
    fs = done(fs, &m, "attributes");

    // 14 links, 15 permissions and owner, 16 replace by rename
    fs.symlink("/link", "docs/hello2.txt").unwrap();
    m.links.insert("/link".into(), "docs/hello2.txt".into());
    fs.hard_link("/docs/hello2.txt", "/docs/hl").unwrap();
    let h = m.files["/docs/hello2.txt"].clone();
    m.files.insert("/docs/hl".into(), h);
    fs.set_permissions("/docs/hl", 0o600).unwrap();
    fs.set_owner("/big.bin", 501, 20).unwrap();
    put(&mut fs, "/victim", b"to be replaced");
    put(&mut fs, "/winner", &pattern(10_000, 18));
    fs.rename_over("/winner", "/victim").unwrap();
    m.files.insert("/victim".into(), pattern(10_000, 18));
    fs = done(fs, &m, "links, permissions, replace by rename");

    // 17 recursive delete of a folder with folders and files in it, then
    // reuse of the space
    fs.make_dir("/trash").unwrap();
    fs.make_dir("/trash/deep").unwrap();
    for i in 0..25 {
        put(&mut fs, &format!("/trash/deep/t{i}"), &pattern(5_000 + i * 700, 200 + i as u64));
    }
    put(&mut fs, "/trash/big", &pattern(400_000, 230));
    fs.delete("/trash", true).unwrap();
    fs = done(fs, &m, "recursive delete");
    let again = pattern(2_500_000, 19);
    put(&mut fs, "/again.bin", &again);
    m.files.insert("/again.bin".into(), again);
    // a name nobody should see on the disk, and a file to keep for the Mac
    put(&mut fs, "/plain-marker.txt", b"MARKER-0123456789-ABCDEFGHIJKLMNOPQRSTUVWXYZ-MARKER");
    m.files.insert("/plain-marker.txt".into(), b"MARKER-0123456789-ABCDEFGHIJKLMNOPQRSTUVWXYZ-MARKER".to_vec());
    put(&mut fs, "/docs-restored.txt", &pattern(33_333, 20));
    m.files.insert("/docs-restored.txt".into(), pattern(33_333, 20));
    let _ = done(fs, &m, "reuse of space");
    assert!(step >= 12);

    // the key fields macOS wrote are untouched
    let (cb1, vb1) = keybag_blocks(&img);
    assert!(cb0 == cb1 && vb0 == vb1, "the keybags changed");
    assert_eq!(container(&img)[0x510..0x520], nx_keys0[..], "nx_keylocker changed");
    // nothing readable on the disk
    assert_no_clear_text(
        &img,
        &[
            b"MARKER-0123456789-ABCDEFGHIJKLMNOPQRSTUVWXYZ",
            b"zz-unique-name-xyz",
            b"plain-marker.txt",
            b"hello from RawFSManager",
            b"the secret changed",
        ],
        "after all changes",
    );
    // the plain twin made with the reference cipher: same tree, and apfsck
    judge_twin(&img, &m, "final state");
    // read it all again, in a second engine instance
    check(&open_ro(&img), &m, "final reopen");
    keep_for_judge(&img, &m);
}

/// With RAWFS_JUDGE_OUT=DIR the written image is kept for `fsck_apfs`.
fn keep_for_judge(img: &Img, m: &Model) {
    let Ok(dir) = std::env::var("RAWFS_JUDGE_OUT") else { return };
    std::fs::create_dir_all(&dir).unwrap();
    let to = Path::new(&dir).join("apfs_enc_written.img.gz");
    let o = Command::new("sh")
        .args(["-c", &format!("gzip -9 -c '{}' > '{}'", img.path.display(), to.display())])
        .status()
        .unwrap();
    assert!(o.success());
    let mut sums = String::new();
    for (p, d) in &m.files {
        sums.push_str(&format!("{}  {}\n", sha256(d), p));
    }
    // a symbolic link reads as its target (the Mac follows it)
    for (p, t) in &m.links {
        let target = m.files[&format!("/{}", t.trim_start_matches('/'))].clone();
        sums.push_str(&format!("{}  {}\n", sha256(&target), p));
    }
    std::fs::write(Path::new(&dir).join("apfs_enc_written.sums"), sums).unwrap();
}

// --------------------------------------------------- refusals ----

/// Rewrites the volume superblocks of an image (the flags field).
fn patch_flags(img: &Img, f: impl Fn(u64) -> u64) {
    let mut raw = std::fs::read(&img.path).unwrap();
    let base = img.off as usize;
    let mut n = 0;
    for b in raw[base..].chunks_mut(BS) {
        if b.len() == BS && &b[32..36] == b"APSB" && sum_ok(b) {
            let v = f(le64(b, 0x108));
            b[0x108..0x110].copy_from_slice(&v.to_le_bytes());
            seal(b);
            n += 1;
        }
    }
    assert!(n > 0);
    crate::sparse::write(&img.path, raw).unwrap();
}

fn refused_with(fs: &mut ApfsFs, what: &str) {
    assert!(!fs.writable());
    for r in [
        fs.write_from("/new", 1, &mut &b"x"[..]),
        fs.make_dir("/d"),
        fs.delete("/secret.txt", false),
        fs.rename("/secret.txt", "/renamed"),
        fs.set_attribute("/secret.txt", "user.a", Some(b"b")),
    ] {
        match r {
            Err(FsError::WriteRefused(m)) => assert!(m.contains(what), "{m}"),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn apfs_encrypted_volume_without_one_volume_key_is_refused() {
    // Per-file keys (class keys wrapped by the Secure Enclave or the T2 chip,
    // effaceable storage) cannot be made without that hardware; such a volume
    // is read when its keys open, and never written.
    for (tag, flags) in [("no-onekey", 0u64), ("effaceable", 2)] {
        let Some(img) = unpack(tag) else { return };
        patch_flags(&img, |f| (f & !8) | flags | if flags != 0 { 8 } else { 0 });
        let before = sha256(&std::fs::read(&img.path).unwrap());
        let src = rawfscore::disk::FileSource::open_rw(img.path.to_str().unwrap()).unwrap();
        let mut fs = ApfsFs::open(Box::new(src), img.off, true).unwrap();
        let part = fs.locked().remove(0);
        fs.unlock(&part.id, PASS).unwrap();
        refused_with(&mut fs, "per-file or hardware-bound keys");
        assert_eq!(fs.read_file_all("/secret.txt", 1 << 20).unwrap().len(), 23, "still read");
        drop(fs);
        assert_eq!(before, sha256(&std::fs::read(&img.path).unwrap()), "{tag}: nothing was written");
    }
}

#[test]
fn apfs_encrypted_volume_that_is_locked_or_sealed_is_refused() {
    let Some(img) = unpack("locked") else { return };
    let before = sha256(&std::fs::read(&img.path).unwrap());
    let src = rawfscore::disk::FileSource::open_rw(img.path.to_str().unwrap()).unwrap();
    let mut fs = ApfsFs::open(Box::new(src), img.off, true).unwrap();
    // locked: nothing can be written
    assert!(fs.make_dir("/d").is_err());
    // a wrong passphrase changes nothing and the volume stays locked
    let part = fs.locked().remove(0);
    for bad in ["", "wrong", "rawfs-test-2"] {
        assert!(matches!(fs.unlock(&part.id, bad), Err(FsError::WriteRefused(_))));
        assert!(!fs.writable());
        assert!(fs.write_from("/x", 1, &mut &b"x"[..]).is_err());
    }
    drop(fs);
    assert_eq!(before, sha256(&std::fs::read(&img.path).unwrap()), "nothing was written");
    // sealed (and encrypted): read, never written
    patch_incompat(&img, 0x20);
    let src = rawfscore::disk::FileSource::open_rw(img.path.to_str().unwrap()).unwrap();
    let mut fs = ApfsFs::open(Box::new(src), img.off, true).unwrap();
    let part = fs.locked().remove(0);
    fs.unlock(&part.id, PASS).unwrap();
    assert!(!fs.writable());
    match fs.make_dir("/d") {
        Err(FsError::WriteRefused(m)) => assert!(m.contains("sealed") || m.contains("integrity"), "{m}"),
        other => panic!("{other:?}"),
    }
}

fn patch_incompat(img: &Img, bits: u64) {
    let mut raw = std::fs::read(&img.path).unwrap();
    for b in raw[img.off as usize..].chunks_mut(BS) {
        if b.len() == BS && &b[32..36] == b"APSB" && sum_ok(b) {
            let v = le64(b, 0x38) | bits;
            b[0x38..0x40].copy_from_slice(&v.to_le_bytes());
            seal(b);
        }
    }
    crate::sparse::write(&img.path, raw).unwrap();
}

// -------------------------------------------------- power cuts ----

fn open_cut(path: &Path, off: u64, left: usize) -> ApfsFs {
    let src = crate::cut::cut_source(path, left);
    unlock(ApfsFs::open(Box::new(src), off, true).expect("open"), true)
}

/// The power fails after every single write of a change: the volume holds
/// the old state or the new one, never a mix, and the plain twin of the cut
/// image passes `apfsck` every time.
#[test]
fn apfs_encrypted_changes_interrupted_anywhere() {
    let Some(img) = unpack("cut") else { return };
    let old = pattern(150_000, 31);
    let new = pattern(260_000, 32);
    let mut m_old = initial_model(&open_ro(&img));
    {
        let mut fs = open_rw(&img);
        put(&mut fs, "/f", &old);
        fs.make_dir("/d").unwrap();
        for i in 0..40 {
            put(&mut fs, &format!("/d/{i:02}"), b"small");
        }
        fs.set_attribute("/f", "user.big", Some(&pattern(9_000, 33))).unwrap();
    }
    m_old.files.insert("/f".into(), old.clone());
    m_old.dirs.insert("/d".into());
    for i in 0..40 {
        m_old.files.insert(format!("/d/{i:02}"), b"small".to_vec());
    }
    m_old.xattrs.entry("/f".into()).or_default().insert("user.big".into(), pattern(9_000, 33));
    check(&open_ro(&img), &m_old, "setup");
    judge_twin(&img, &m_old, "cut setup");
    let copy = Img { path: img.path.with_extension("cut"), off: img.off };

    type Work = Box<dyn Fn(&mut ApfsFs) -> bool>;
    let mut cases: Vec<(&str, Work, Model)> = Vec::new();
    let mut m_new = m_old.clone();
    m_new.files.insert("/f".into(), new.clone());
    {
        let new = new.clone();
        cases.push((
            "overwrite",
            Box::new(move |fs| fs.write_from("/f", new.len() as u64, &mut &new[..]).is_ok()),
            m_new,
        ));
    }
    let mut m_del = m_old.clone();
    m_del.remove("/d");
    cases.push(("recursive delete", Box::new(|fs| fs.delete("/d", true).is_ok()), m_del));
    let mut m_mv = m_old.clone();
    m_mv.rename("/d/07", "/moved");
    cases.push(("rename", Box::new(|fs| fs.rename("/d/07", "/moved").is_ok()), m_mv));
    let mut m_x = m_old.clone();
    m_x.xattrs.remove("/f");
    cases.push(("attribute", Box::new(|fs| fs.set_attribute("/f", "user.big", None).is_ok()), m_x));

    for (what, work, m_done) in &cases {
        let mut cuts = 0;
        crate::cut::until_done(what, 100_000, |cut, when| {
            cuts += 1;
            let done = crate::cut::cut_round(&img.path, &copy.path, cut, |p, left| open_cut(p, img.off, left), |fs| work(fs));
            let fs = open_ro(&copy);
            // old or new, nothing in between
            let new_state = {
                let mut t = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
                walk(&fs, "", &mut t.0, &mut t.1, &mut t.2);
                t.0 != m_old.files.keys().cloned().collect::<BTreeSet<_>>()
                    || t.1 != m_old.dirs
                    || fs.read_file_all("/f", 1 << 24).unwrap() != old
                    || fs.attributes("/f").unwrap().iter().all(|(n, _)| n != "user.big")
            };
            let m = if new_state { m_done } else { &m_old };
            assert!(!done || new_state, "{when}: the change finished but the volume holds the old state");
            check(&fs, m, when);
            drop(fs);
            // the checker, every few cuts (each judging copies the container)
            if cut % 3 == 0 || done {
                judge_twin(&copy, m, &format!("{what} cut {cut}"));
            }
            done
        });
        assert!(cuts > 3, "{what}: only {cuts} writes");
    }
}

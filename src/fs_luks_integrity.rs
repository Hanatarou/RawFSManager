//! LUKS2 segments with integrity (authenticated disk encryption): dm-crypt
//! on top of a dm-integrity device that holds the authentication tags.
//!
//! The superblock (`integrt`) is at the start of the segment, followed by the
//! journal and then the data, interleaved with the tag areas
//! (`drivers/md/dm-integrity.c`). What LUKS2 asks of dm-crypt is in
//! `libcryptsetup` (`lib/luks2`, `lib/integrity`): the tuple stored for a
//! sector is `[authentication tag][IV]` (the IV only for the `random` IV
//! mode), the associated data is `le64(sector) || IV`, and with
//! `authenc(hmac(H), enc)` the tag is `HMAC(AAD || ciphertext)`.
//!
//! Reads verify the tag of every sector: a mismatch is an I/O error, never
//! plaintext. Writes follow the dm-integrity journal protocol: the blocks go
//! into journal sections with their tags and commit ids first (the kernel
//! replays them after a crash), then to their place, and the journal returns
//! to the state of a freshly formatted one. A journal a crash left behind is
//! replayed (reads) and applied (before the first write) as `replay_journal`
//! does.
//!
//! Authentication types: `hmac(sha1|sha256|sha512)` and `cmac(aes)` over
//! xts/cbc/ctr, `aead` with AES-GCM (`capi:gcm(aes)-random`) or AES-CCM
//! (`rfc4309(ccm(aes))`), `poly1305` (`rfc7539(chacha20,poly1305)`) and none.
//! Only `phmac` is refused: it needs a protected key of the kernel.
//!
//! Not served, with the reason: bitmap mode (`DIRTY_BITMAP`), recalculation,
//! and a journal MAC are read-only here (writing them needs state of the
//! kernel driver); inline mode keeps its tags in device metadata that an
//! image does not have. LUKS2 never sets an internal hash, so `crc32c`,
//! `sha1`, `sha256` and `xxhash64` as a superblock algorithm do not occur
//! (`INTEGRITY_key_size` rejects them as a LUKS2 integrity type).

use crate::sync_util::unpoisoned;
use crate::disk::{le32, le64};
use super::{dm_iv, Alg, CipherBlock as Block, Iv, Seg, XtsAny, bad, parse_iv, unsup};
use crate::crypto::aead::{ccm_decrypt, ccm_encrypt, ct_eq, gcm_decrypt, gcm_encrypt};
use crate::crypto::chacha::{aes_cmac, chapoly_decrypt, chapoly_encrypt};
use crate::crypto::hash::{HashAlg, Hmac};
use crate::crypto::modes::{cbc_decrypt, cbc_encrypt, ctr_crypt};
use crate::disk::{DiskSource, read_exact_at, write_all_at};
use crate::fs_core::Result;
use std::collections::BTreeMap;
use crate::dm_integrity::*;
use std::io;
use std::sync::Mutex;


fn ioe(m: impl Into<String>) -> io::Error {
    io::Error::other(format!("luks: {}", m.into()))
}

// -------------------------------------------------------------- geometry

/// What a crash left in the journal of the device at `g.start` of `inner`.
fn scan_source(inner: &dyn DiskSource, g: &Geo) -> io::Result<Scan> {
    scan_journal(g, &mut |i, buf| read_exact_at(inner, g.start + g.journal_pos() + i * g.section_bytes() as u64, buf))
}

struct Sb {
    version: u8,
    l2i: u8,
    tag_size: u16,
    journal_sections: u32,
    provided: u64,
    flags: u32,
    l2spb: u8,
    recalc_sector: u64,
}

fn parse_sb(b: &[u8]) -> Result<Sb> {
    if b.len() < 64 || &b[..8] != SB_MAGIC {
        return Err(bad("integrity: no dm-integrity superblock"));
    }
    Ok(Sb {
        version: b[8],
        l2i: b[9],
        tag_size: u16::from_le_bytes([b[10], b[11]]),
        journal_sections: le32(b, 12),
        provided: le64(b, 16),
        flags: le32(b, 24),
        l2spb: b[28],
        recalc_sector: le64(b, 32),
    })
}

/// The geometry the superblock describes, checked against the device.
fn geometry(sb: &Sb, start: u64, dev_size: u64) -> Result<Geo> {
    if !(1..=7).contains(&sb.version) {
        return Err(unsup(format!("dm-integrity superblock version {}", sb.version)));
    }
    if sb.flags & FLAG_INLINE != 0 {
        return Err(unsup(
            "dm-integrity inline mode (the tags live in the metadata of the device, which an image does not hold)",
        ));
    }
    if !(3..=31).contains(&sb.l2i) || sb.l2spb > 3 || sb.l2spb > sb.l2i {
        return Err(bad("integrity: block or interleave size"));
    }
    if sb.tag_size == 0 || sb.tag_size > 255 || sb.journal_sections == 0 {
        return Err(bad("integrity: tag size or journal"));
    }
    let tag_size = sb.tag_size as usize;
    let spb = 1u64 << sb.l2spb;
    let space = if sb.flags & FLAG_HAVE_JOURNAL_MAC != 0 { 496 } else { 504 };
    let JournalLayout { entry_size, section_entries, section_sectors, journal_sectors } =
        JournalLayout::of(tag_size, sb.l2spb, space, sb.journal_sections)
            .ok_or_else(|| bad("integrity: tag size or journal"))?;
    if journal_sectors * 512 > MAX_JOURNAL_BYTES {
        return Err(unsup("dm-integrity journal larger than 256 MiB"));
    }
    let initial_sectors = SB_SECTORS + journal_sectors;
    let dev_sectors = dev_size / 512;
    if initial_sectors + 8 >= dev_sectors {
        return Err(bad("integrity: the journal does not fit the device"));
    }
    let pad: u64 = if sb.flags & FLAG_FIXED_PADDING != 0 { 4096 } else { 131072 };
    let run = ((tag_size as u64) << (sb.l2i - sb.l2spb)).div_ceil(pad) * pad / 512;
    let g = Geo {
        meta_dev: false,
        start,
        l2spb: sb.l2spb as u32,
        l2i: sb.l2i as u32,
        tag_size,
        journal_sections: sb.journal_sections as u64,
        entry_size,
        section_entries,
        section_sectors,
        initial_sectors,
        run,
        provided: sb.provided,
    };
    if sb.provided == 0 || sb.provided > (1 << 50) {
        return Err(bad("integrity: provided sectors"));
    }
    // the last data block must be on the device
    if sb.provided < spb {
        return Err(bad("integrity: provided sectors"));
    }
    let (area, off) = g.area_offset(sb.provided - spb);
    let last = g
        .data_sector(area, off)
        .and_then(|s| s.checked_add(spb))
        .ok_or_else(|| bad("integrity: size"))?;
    if last > dev_sectors {
        return Err(bad("integrity: the device is smaller than the superblock says"));
    }
    Ok(g)
}

// ---------------------------------------------------------------- cipher

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Auth {
    None,
    Hmac(HashAlg),
    Cmac,
    Gcm,
    Ccm,
    Poly,
}

enum Enc {
    Xts(Box<XtsAny>),
    Cbc(Block),
    Ctr(Block),
    Gcm(Vec<u8>),
    /// `rfc4309(ccm(aes))`: AES key and the 3-byte salt of the nonce.
    Ccm(Vec<u8>, [u8; 3]),
    /// `rfc7539(chacha20,poly1305)`.
    Cha([u8; 32]),
}

/// The per-sector transform dm-crypt applies.
struct Crypt {
    enc: Enc,
    auth: Auth,
    mac: Option<Hmac>,
    cmac_key: Vec<u8>,
    iv: Iv,
    iv_size: usize,
    iv_tweak: u64,
    auth_len: usize,
}

impl Drop for Crypt {
    fn drop(&mut self) {
        match &mut self.enc {
            Enc::Gcm(k) | Enc::Ccm(k, _) => crate::crypto::wipe(k),
            Enc::Cha(k) => crate::crypto::wipe(k),
            _ => {}
        }
        crate::crypto::wipe(&mut self.cmac_key);
    }
}

fn parse_hmac(kind: &str) -> Option<HashAlg> {
    match kind {
        "hmac(sha1)" => Some(HashAlg::Sha1),
        "hmac(sha256)" => Some(HashAlg::Sha256),
        "hmac(sha512)" => Some(HashAlg::Sha512),
        _ => None,
    }
}

/// What authenticates the sectors: from the integrity type and the chain
/// mode of the cipher.
fn parse_auth(kind: &str, chain: &str) -> Result<Auth> {
    Ok(match (kind, chain) {
        ("aead", "ccm") => Auth::Ccm,
        ("aead", _) => Auth::Gcm,
        ("poly1305", _) => Auth::Poly,
        ("cmac(aes)", _) => Auth::Cmac,
        ("none", _) => Auth::None,
        (k, _) => match parse_hmac(k) {
            Some(h) => Auth::Hmac(h),
            None => {
                return Err(unsup(format!(
                    "integrity '{k}' (supported: aead, poly1305, cmac(aes), hmac(sha1|sha256|sha512), none; \
                     phmac needs a protected key of the kernel keyring)"
                )));
            }
        },
    })
}

/// The cipher of the sectors keyed with `ekey`, and the size of its IV.
fn make_enc(name: &str, kind: &str, chain: &str, auth: Auth, ekey: &[u8]) -> Result<(Enc, usize)> {
    let aes_alg = |what: &str| -> Result<Alg> {
        Alg::from_name(name).filter(|a| *a == Alg::Aes || what != "aead").ok_or_else(|| {
            unsup(format!("cipher '{name}' with integrity '{}' (AES, and Serpent and Twofish in xts/cbc/ctr)", kind))
        })
    };
    let iv_size;
    let enc = match (chain, auth) {
        ("gcm", Auth::Gcm) => {
            aes_alg("aead")?;
            if ![16, 24, 32].contains(&ekey.len()) {
                return Err(bad("integrity: gcm key length"));
            }
            iv_size = 12;
            Enc::Gcm(ekey.to_vec())
        }
        ("ccm", Auth::Ccm) => {
            aes_alg("aead")?;
            if ![19, 27, 35].contains(&ekey.len()) {
                return Err(bad("integrity: rfc4309 key length (AES key and 3 bytes of salt)"));
            }
            let (k, salt) = ekey.split_at(ekey.len() - 3);
            iv_size = 8;
            Enc::Ccm(k.to_vec(), [salt[0], salt[1], salt[2]])
        }
        ("chacha20", Auth::Poly) => {
            let k: [u8; 32] = ekey.try_into().map_err(|_| bad("integrity: chacha20 takes a 32-byte key"))?;
            iv_size = 12;
            Enc::Cha(k)
        }
        ("xts", Auth::Hmac(_) | Auth::Cmac | Auth::None) => {
            let alg = aes_alg("")?;
            iv_size = 16;
            Enc::Xts(Box::new(XtsAny::new(alg, ekey).map_err(|e| bad(format!("key: {e}")))?))
        }
        ("cbc", Auth::Hmac(_) | Auth::Cmac | Auth::None) => {
            let alg = aes_alg("")?;
            iv_size = 16;
            Enc::Cbc(Block::new(alg, ekey).map_err(|e| bad(format!("key: {e}")))?)
        }
        ("ctr", Auth::Hmac(_) | Auth::Cmac | Auth::None) => {
            let alg = aes_alg("")?;
            iv_size = 16;
            Enc::Ctr(Block::new(alg, ekey).map_err(|e| bad(format!("key: {e}")))?)
        }
        (c, _) => {
            return Err(unsup(format!("cipher mode '{c}' with integrity '{}'", kind)));
        }
    };
    Ok((enc, iv_size))
}

impl Crypt {
    /// Reads the cipher of an integrity segment: returns it with the tag
    /// size the dm-integrity device must have.
    fn new(seg: &Seg, key: &[u8]) -> Result<(Crypt, usize)> {
        let integ = seg.integrity.as_ref().ok_or_else(|| bad("integrity segment"))?;
        if integ.journal_encryption != "none" || integ.journal_integrity != "none" {
            return Err(unsup("an encrypted or authenticated dm-integrity journal (LUKS2 does not use one)"));
        }
        let mut it = seg.enc.splitn(3, '-');
        let (name, a, b) = (it.next().unwrap_or(""), it.next().unwrap_or(""), it.next().unwrap_or(""));
        // cryptsetup writes the cipher of poly1305 as "chacha20-random"
        let (chain, ivs) = if name == "chacha20" { ("chacha20", a) } else { (a, b) };
        let iv = parse_iv(ivs).ok_or_else(|| unsup(format!("IV mode '{ivs}' with integrity")))?;
        if matches!(iv, Iv::EssivSha256 | Iv::Benbi) {
            return Err(unsup(format!("IV mode '{ivs}' with authenticated encryption")));
        }
        let auth = parse_auth(&integ.kind, chain)?;
        let mac_len = match auth {
            // an empty key would fail every read as a damaged one
            Auth::Hmac(_) if integ.key_size == Some(0) => return Err(bad("integrity: the hmac key size is zero")),
            Auth::Hmac(h) => integ.key_size.map_or(h.digest_len(), |x| x as usize),
            Auth::Cmac => 16,
            _ => 0,
        };
        if auth == Auth::Cmac && integ.key_size.is_some_and(|x| x != 16) {
            return Err(bad("integrity: cmac(aes) takes a 16-byte key"));
        }
        if key.len() <= mac_len || mac_len > 128 {
            return Err(bad("integrity: the volume key is too short for the integrity key"));
        }
        let (ekey, akey) = key.split_at(key.len() - mac_len);
        let (enc, iv_size) = make_enc(name, &integ.kind, chain, auth, ekey)?;
        let mac = match auth {
            Auth::Hmac(h) => Some(Hmac::new(h, akey)),
            _ => None,
        };
        let cmac_key = if auth == Auth::Cmac { akey.to_vec() } else { Vec::new() };
        let auth_len = match auth {
            Auth::None => 0,
            Auth::Gcm | Auth::Ccm | Auth::Poly | Auth::Cmac => 16,
            // the key length (mac_len) does not shorten the tag: dm-crypt
            // stores the whole digest
            Auth::Hmac(h) => h.digest_len(),
        };
        let iv_tag = if iv == Iv::Random { iv_size } else { 0 };
        let c = Crypt { enc, auth, mac, cmac_key, iv, iv_size, iv_tweak: seg.iv_tweak, auth_len };
        Ok((c, auth_len + iv_tag))
    }

    /// The IV dm-crypt generates for the sector `rel` (512-byte units from
    /// the start of the segment).
    fn gen_iv(&self, rel: u64) -> io::Result<[u8; 16]> {
        let n = self.iv_tweak.wrapping_add(rel);
        Ok(match self.iv {
            Iv::Random => {
                let mut iv = [0u8; 16];
                crate::sysrand::fill(&mut iv[..self.iv_size])?;
                iv
            }
            Iv::EssivSha256 | Iv::Benbi => [0u8; 16],
            kind => dm_iv(kind, n, self.iv_size),
        })
    }

    fn aad(&self, rel: u64, iv: &[u8; 16]) -> Vec<u8> {
        let mut a = rel.to_le_bytes().to_vec();
        a.extend_from_slice(&iv[..self.iv_size]);
        a
    }

    /// The tag of the MAC types (hmac, cmac) over `aad || data`.
    fn mac_tag(&self, aad: &[u8], data: &[u8]) -> io::Result<Option<Vec<u8>>> {
        if let Some(m) = &self.mac {
            return Ok(Some(m.mac(&[aad, data])[..self.auth_len].to_vec()));
        }
        if self.auth == Auth::Cmac {
            let mut msg = aad.to_vec();
            msg.extend_from_slice(data);
            let t = aes_cmac(&self.cmac_key, &msg).map_err(|e| ioe(format!("{e}")))?;
            return Ok(Some(t.to_vec()));
        }
        Ok(None)
    }

    fn ccm_nonce(salt: &[u8; 3], iv: &[u8; 16]) -> [u8; 11] {
        let mut n = [0u8; 11];
        n[..3].copy_from_slice(salt);
        n[3..].copy_from_slice(&iv[..8]);
        n
    }

    /// Encrypts one block in place and returns its tuple.
    fn seal(&self, rel: u64, data: &mut [u8]) -> io::Result<Vec<u8>> {
        let iv = self.gen_iv(rel)?;
        let aad = self.aad(rel, &iv);
        let ce = |e: crate::crypto::CryptoError| ioe(format!("{e}"));
        let mut tuple = Vec::with_capacity(self.auth_len + self.iv_size);
        match &self.enc {
            Enc::Gcm(k) => {
                let tag = gcm_encrypt(k, &iv[..12], &aad, data).map_err(ce)?;
                tuple.extend_from_slice(&tag);
            }
            // rfc4309 hands the sector number (the AAD without the IV) to ccm
            Enc::Ccm(k, salt) => {
                let tag = ccm_encrypt(k, &Self::ccm_nonce(salt, &iv), &aad[..8], data, 16).map_err(ce)?;
                tuple.extend_from_slice(&tag);
            }
            Enc::Cha(k) => {
                let mut n = [0u8; 12];
                n.copy_from_slice(&iv[..12]);
                tuple.extend_from_slice(&chapoly_encrypt(k, &n, &aad, data));
            }
            Enc::Xts(x) => x.encrypt(&iv, data).map_err(ce)?,
            Enc::Cbc(b) => cbc_encrypt(b, &iv, data).map_err(ce)?,
            Enc::Ctr(b) => ctr_crypt(b, &iv, data),
        }
        if let Some(t) = self.mac_tag(&aad, data)? {
            tuple.extend_from_slice(&t);
        }
        if self.iv == Iv::Random {
            tuple.extend_from_slice(&iv[..self.iv_size]);
        }
        Ok(tuple)
    }

    /// Verifies the tuple of one block and decrypts it in place. On a
    /// mismatch `data` is left as it was.
    fn open(&self, rel: u64, data: &mut [u8], tuple: &[u8]) -> io::Result<()> {
        let mut iv = [0u8; 16];
        if self.iv == Iv::Random {
            iv[..self.iv_size].copy_from_slice(&tuple[self.auth_len..self.auth_len + self.iv_size]);
        } else {
            iv = self.gen_iv(rel)?;
        }
        let aad = self.aad(rel, &iv);
        let ce = |e: crate::crypto::CryptoError| ioe(format!("{e}"));
        let fail = || ioe(format!("integrity check failed (authentication tag of sector {rel} does not match)"));
        if let Some(t) = self.mac_tag(&aad, data)?
            && !ct_eq(&t, &tuple[..self.auth_len]) {
                return Err(fail());
            }
        match &self.enc {
            Enc::Gcm(k) => gcm_decrypt(k, &iv[..12], &aad, data, &tuple[..16]).map_err(|_| fail()),
            Enc::Ccm(k, salt) => {
                ccm_decrypt(k, &Self::ccm_nonce(salt, &iv), &aad[..8], data, &tuple[..16]).map_err(|_| fail())
            }
            Enc::Cha(k) => {
                let mut n = [0u8; 12];
                n.copy_from_slice(&iv[..12]);
                chapoly_decrypt(k, &n, &aad, data, &tuple[..16]).map_err(|_| fail())
            }
            Enc::Xts(x) => x.decrypt(&iv, data).map_err(ce),
            Enc::Cbc(b) => cbc_decrypt(b, &iv, data).map_err(ce),
            Enc::Ctr(b) => {
                ctr_crypt(b, &iv, data);
                Ok(())
            }
        }
    }
}

// --------------------------------------------------------------- journal

// ---------------------------------------------------------------- source

struct State {
    overlay: BTreeMap<u64, (Vec<u8>, Vec<u8>)>,
    /// The journal must be applied and reset before the first write.
    normalize: bool,
}

/// An integrity segment: reads verify, writes go through the journal.
pub(super) struct IntegritySource {
    inner: Box<dyn DiskSource>,
    geo: Geo,
    crypt: Crypt,
    state: Mutex<State>,
    size: u64,
    refuse: Option<&'static str>,
    recalc: Option<u64>,
}

/// Opens the integrity segment `seg` of the container at `base`.
pub(super) fn open(inner: Box<dyn DiskSource>, base: u64, seg: &Seg, key: &[u8]) -> Result<IntegritySource> {
    let (crypt, want_tag) = Crypt::new(seg, key)?;
    let start = base.checked_add(seg.offset).ok_or_else(|| bad("segment offset"))?;
    let mut sbb = [0u8; 512];
    read_exact_at(&*inner, start, &mut sbb)
        .map_err(|e| crate::fs_core::eof_or(e, || bad("integrity: the device ends before the superblock")))?;
    let sb = parse_sb(&sbb)?;
    let dev = inner.size()?;
    let geo = geometry(&sb, start, dev.saturating_sub(start))?;
    if geo.tag_size != want_tag {
        return Err(bad(format!(
            "integrity: the tag size {} does not fit the cipher (it makes {want_tag})",
            geo.tag_size
        )));
    }
    if 512u64 << sb.l2spb != seg.sector_size as u64 {
        return Err(unsup("dm-crypt sector size different from the dm-integrity block size"));
    }
    let refuse = if sb.flags & FLAG_HAVE_JOURNAL_MAC != 0 {
        Some("the dm-integrity journal has a MAC (its key is not in the LUKS2 header)")
    } else if sb.flags & FLAG_RECALCULATING != 0 {
        Some("the dm-integrity device is being recalculated")
    } else if sb.flags & FLAG_DIRTY_BITMAP != 0 {
        Some("the dm-integrity device was used in bitmap mode, which needs the kernel driver")
    } else {
        None
    };
    let recalc = (sb.flags & FLAG_RECALCULATING != 0).then_some(sb.recalc_sector);
    let (overlay, normalize) = if sb.flags & FLAG_HAVE_JOURNAL_MAC != 0 {
        (BTreeMap::new(), false)
    } else {
        let s = scan_source(&*inner, &geo)?;
        (s.overlay, !s.pristine)
    };
    let provided = geo.provided.checked_mul(512).ok_or_else(|| bad("integrity: size"))?;
    let bs = geo.block_bytes() as u64;
    let size = match seg.size {
        Some(x) => x.min(provided),
        None => provided,
    } / bs
        * bs;
    Ok(IntegritySource {
        inner,
        geo,
        crypt,
        state: Mutex::new(State { overlay, normalize }),
        size,
        refuse,
        recalc,
    })
}

impl IntegritySource {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        unpoisoned(&self.state)
    }

    /// The raw blocks `first..first+n` (ciphertext and tuples), as the
    /// device holds them after the journal.
    fn raw(&self, st: &State, first: u64, n: u64) -> io::Result<(Vec<u8>, Vec<u8>)> {
        let g = &self.geo;
        let bs = g.block_bytes();
        let ts = g.tag_size;
        let mut ct = vec![0u8; n as usize * bs];
        let mut tags = vec![0u8; n as usize * ts];
        let mut b = first;
        let end = first + n;
        while b < end {
            let sec = b * g.spb();
            let (area, off) = g.area_offset(sec);
            // blocks of this run stay inside the area
            let left = ((1u64 << g.l2i) - off) >> g.l2spb;
            let run = left.min(end - b);
            let ds = g.data_sector(area, off).ok_or_else(|| ioe("integrity: sector out of range"))?;
            let tp = g.tag_pos(area, off).ok_or_else(|| ioe("integrity: sector out of range"))?;
            let i0 = (b - first) as usize;
            read_exact_at(&*self.inner, g.start + ds * 512, &mut ct[i0 * bs..(i0 + run as usize) * bs])?;
            read_exact_at(&*self.inner, g.start + tp, &mut tags[i0 * ts..(i0 + run as usize) * ts])?;
            b += run;
        }
        for i in 0..n {
            if let Some((d, t)) = st.overlay.get(&((first + i) * g.spb())) {
                let i = i as usize;
                ct[i * bs..(i + 1) * bs].copy_from_slice(d);
                tags[i * ts..(i + 1) * ts].copy_from_slice(t);
            }
        }
        Ok((ct, tags))
    }

    /// Verified plaintext of the blocks `first..first+n`.
    fn plain(&self, st: &State, first: u64, n: u64) -> io::Result<Vec<u8>> {
        let g = &self.geo;
        if let Some(r) = self.recalc
            && (first + n) * g.spb() > r {
                return Err(ioe("integrity: the device is being recalculated and these sectors have no tag yet"));
            }
        let (mut ct, tags) = self.raw(st, first, n)?;
        let bs = g.block_bytes();
        for i in 0..n as usize {
            let rel = (first + i as u64) * g.spb();
            self.crypt.open(rel, &mut ct[i * bs..(i + 1) * bs], &tags[i * g.tag_size..(i + 1) * g.tag_size])?;
        }
        Ok(ct)
    }
}

impl JournalStore for IntegritySource {
    fn geo(&self) -> &Geo {
        &self.geo
    }

    fn write_data(&self, at: u64, bytes: &[u8]) -> io::Result<()> {
        write_all_at(&*self.inner, self.geo.start + at, bytes)
    }

    fn write_meta(&self, at: u64, bytes: &[u8]) -> io::Result<()> {
        self.write_data(at, bytes)
    }

    fn flush_all(&self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl DiskSource for IntegritySource {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.size || buf.is_empty() {
            return Ok(0);
        }
        let bs = self.geo.block_bytes() as u64;
        let len = (buf.len() as u64).min(self.size - offset);
        let first = offset / bs;
        let last = (offset + len - 1) / bs;
        let st = self.lock();
        let mut done = 0usize;
        let mut b = first;
        // up to 1 MiB of blocks at a time
        let step = ((1u64 << 20) / bs).max(1);
        while b <= last {
            let n = step.min(last - b + 1);
            let mut p = self.plain(&st, b, n)?;
            let from = if b == first { (offset - first * bs) as usize } else { 0 };
            let take = (p.len() - from).min(len as usize - done);
            buf[done..done + take].copy_from_slice(&p[from..from + take]);
            crate::crypto::wipe(&mut p);
            done += take;
            b += n;
        }
        Ok(done)
    }

    // The state lock is held to the end, commits and their flushes included:
    // the journal has one writer, and a reader must not see a block whose tag
    // is still on the way. Reads wait meanwhile.
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if let Some(r) = self.refuse {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("luks: writing is refused: {r}")));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        if offset.checked_add(buf.len() as u64).is_none_or(|end| end > self.size) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "luks: write past the payload"));
        }
        let g = &self.geo;
        let bs = g.block_bytes() as u64;
        let first = offset / bs;
        let last = (offset + buf.len() as u64 - 1) / bs;
        let mut st = self.lock();
        let mut done = 0usize;
        let mut b = first;
        let step = ((1u64 << 20) / bs).max(1);
        while b <= last {
            let n = step.min(last - b + 1);
            let mut pt = vec![0u8; (n * bs) as usize];
            // a block that is only partly overwritten keeps the rest
            let head = b == first && !offset.is_multiple_of(bs);
            let tail = b + n - 1 == last && !(offset + buf.len() as u64).is_multiple_of(bs);
            if head {
                let p = self.plain(&st, b, 1)?;
                pt[..bs as usize].copy_from_slice(&p);
            }
            if tail && !(head && n == 1) {
                let p = self.plain(&st, b + n - 1, 1)?;
                let at = ((n - 1) * bs) as usize;
                pt[at..at + bs as usize].copy_from_slice(&p);
            }
            let from = if b == first { (offset - first * bs) as usize } else { 0 };
            let take = (pt.len() - from).min(buf.len() - done);
            pt[from..from + take].copy_from_slice(&buf[done..done + take]);
            let mut blocks = Vec::with_capacity(n as usize);
            for i in 0..n {
                let sec = (b + i) * g.spb();
                let mut d = pt[(i * bs) as usize..((i + 1) * bs) as usize].to_vec();
                let t = self.crypt.seal(sec, &mut d)?;
                blocks.push((sec, d, t));
            }
            crate::crypto::wipe(&mut pt);
            let state = &mut *st;
            commit_after(self, &mut state.overlay, &mut state.normalize, &blocks)?;
            done += take;
            b += n;
        }
        Ok(buf.len())
    }

    fn flush(&self) -> io::Result<()> {
        self.inner.flush()
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.size)
    }
}

#[cfg(test)]
mod tests {
    use crate::test_disk::{Mem, Shared};
    use super::*;
    use super::super::SegIntegrity;



    fn seg(enc: &str, kind: &str, key_size: Option<u64>, sector: u32) -> Seg {
        Seg {
            id: 0,
            linear: false,
            offset: 4096,
            size: None,
            iv_tweak: 0,
            mode: None,
            enc: enc.to_string(),
            sector_size: sector,
            flags: Vec::new(),
            integrity: Some(SegIntegrity {
                kind: kind.to_string(),
                key_size,
                journal_encryption: "none".to_string(),
                journal_integrity: "none".to_string(),
            }),
        }
    }

    /// A formatted dm-integrity device the way `integritysetup format`
    /// leaves it (journal sections reset), `data` sectors of data, at 4096.
    fn format_image(tag_size: u16, l2spb: u8, data: u64) -> std::sync::Arc<Mem> {
        let mut sb = [0u8; 512];
        sb[..8].copy_from_slice(SB_MAGIC);
        sb[8] = 3;
        sb[9] = 15;
        sb[10..12].copy_from_slice(&tag_size.to_le_bytes());
        sb[12..16].copy_from_slice(&4u32.to_le_bytes());
        sb[16..24].copy_from_slice(&data.to_le_bytes());
        sb[24..28].copy_from_slice(&FLAG_FIXED_PADDING.to_le_bytes());
        sb[28] = l2spb;
        let parsed = parse_sb(&sb).unwrap();
        let g = geometry(&parsed, 4096, 1 << 40).unwrap();
        let (a, o) = g.area_offset(data - 1);
        let end = (g.data_sector(a, o).unwrap() + g.spb()) * 512 + 4096;
        let m = std::sync::Arc::new(Mem::new(vec![0u8; end as usize]));
        m.write_at(4096, &sb).unwrap();
        reset_journal(&m, &g);
        m
    }

    /// Writes a fresh journal without needing a cipher.
    fn reset_journal(m: &Mem, g: &Geo) {
        let mut s = vec![0u8; g.section_bytes()];
        for i in 0..g.journal_sections {
            g.build_section(&[], i, 0, &mut s);
            m.write_at(g.start + g.journal_pos() + i * s.len() as u64, &s).unwrap();
        }
    }

    fn open_image(m: &std::sync::Arc<Mem>, s: &Seg, key: &[u8]) -> IntegritySource {
        open(Box::new(Shared(m.clone())), 0, s, key).unwrap_or_else(|e| panic!("{e}"))
    }

    fn pattern(n: usize, seed: u8) -> Vec<u8> {
        (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
    }

    #[test]
    fn hmac_xts_round_trip_tamper_and_journal_replay() {
        // aes-xts-plain64 + hmac(sha256): tag 32 bytes, 4096-byte blocks
        let key = pattern(64 + 32, 9);
        let s = seg("aes-xts-plain64", "hmac(sha256)", Some(32), 4096);
        let m = format_image(32, 3, 4096);
        let src = open_image(&m, &s, &key);
        assert_eq!(src.size, 4096 * 512);
        // a fresh device holds no valid tags: the whole range is written first
        // (cryptsetup wipes the device after formatting it)
        src.write_at(0, &vec![0u8; 24576]).unwrap();
        let p = pattern(20_000, 3);
        assert_eq!(src.write_at(1000, &p).unwrap(), p.len());
        let mut got = vec![0u8; p.len()];
        assert_eq!(src.read_at(1000, &mut got).unwrap(), p.len());
        assert_eq!(got, p);
        // the journal is back in the fresh state
        assert!(scan_source(&Shared(m.clone()), &src.geo).unwrap().pristine);
        // a flipped ciphertext bit is an error, not noise
        let (area, off) = src.geo.area_offset(8);
        let ds = src.geo.data_sector(area, off).unwrap();
        let mut b = [0u8; 1];
        m.read_at(4096 + ds * 512 + 5, &mut b).unwrap();
        b[0] ^= 1;
        m.write_at(4096 + ds * 512 + 5, &b).unwrap();
        let mut one = vec![0u8; 16];
        assert!(src.read_at(4096, &mut one).is_err());
        // the neighbours still read
        assert_eq!(src.read_at(8192, &mut one).unwrap(), 16);

        // a crash after the journal commit: the data is only in the journal
        let m = format_image(32, 3, 4096);
        let src = open_image(&m, &s, &key);
        src.write_at(0, &vec![0u8; 16384]).unwrap();
        let mut d = pattern(4096, 77);
        let tuple = src.crypt.seal(16, &mut d).unwrap();
        let mut sec = vec![0u8; src.geo.section_bytes()];
        src.geo.build_section(&[(16, d, tuple)], 0, 1, &mut sec);
        m.write_at(src.geo.start + src.geo.journal_pos(), &sec).unwrap();
        let again = open_image(&m, &s, &key);
        let mut got = vec![0u8; 4096];
        // sector 16 is block 2: the replayed block is visible to reads
        assert_eq!(again.read_at(2 * 4096, &mut got).unwrap(), 4096);
        assert_eq!(got, pattern(4096, 77));
        // the first write applies the journal and resets it
        assert_eq!(again.write_at(0, &[1u8; 4096]).unwrap(), 4096);
        assert!(scan_source(&Shared(m.clone()), &again.geo).unwrap().pristine);
        let third = open_image(&m, &s, &key);
        assert_eq!(third.read_at(2 * 4096, &mut got).unwrap(), 4096);
        assert_eq!(got, pattern(4096, 77));
    }

    #[test]
    fn gcm_random_iv_and_refusals() {
        let key = pattern(32, 5);
        let s = seg("aes-gcm-random", "aead", None, 512);
        // tag: 16 authentication + 12 IV
        let m = format_image(28, 0, 2048);
        let src = open_image(&m, &s, &key);
        src.write_at(0, &vec![0u8; 4096]).unwrap();
        let p = pattern(3000, 1);
        src.write_at(100, &p).unwrap();
        let mut got = vec![0u8; 3000];
        src.read_at(100, &mut got).unwrap();
        assert_eq!(got, p);
        // two writes of the same data give different IVs, hence different ciphertext
        let (area, off) = src.geo.area_offset(1);
        let ds = src.geo.data_sector(area, off).unwrap();
        let mut c1 = vec![0u8; 512];
        m.read_at(4096 + ds * 512, &mut c1).unwrap();
        src.write_at(100, &p).unwrap();
        let mut c2 = vec![0u8; 512];
        m.read_at(4096 + ds * 512, &mut c2).unwrap();
        assert_ne!(c1, c2);
        // wrong tag size for the cipher
        let m2 = format_image(32, 0, 2048);
        assert!(open(Box::new(Shared(m2)), 0, &s, &key).is_err());
        // unsupported integrity types are refused with a reason
        let e = seg("aes-xts-plain64", "phmac(sha256)", None, 512);
        assert!(Crypt::new(&e, &pattern(64, 0)).is_err());
    }

    /// `cmac(aes)` against the kernel. `cryptsetup` cannot format it, so the
    /// two device-mapper targets are set up by hand, the way it sets them up
    /// for the other types. Needs root and `dmsetup`; skips without them unless
    /// `RAWFS_REQUIRE_TOOLS` asks for everything.
    #[cfg(target_os = "linux")]
    #[test]
    fn cmac_matches_the_kernel() {
        use std::process::Command;
        let out = |c: &str, a: &str| Command::new(c).arg(a).output().ok().filter(|o| o.status.success());
        let root = out("id", "-u").is_some_and(|o| o.stdout == b"0\n");
        if !root || out("dmsetup", "targets").is_none() {
            assert!(
                std::env::var_os("RAWFS_REQUIRE_TOOLS").is_none_or(|v| v == "0"),
                "root and dmsetup are required (RAWFS_REQUIRE_TOOLS)"
            );
            eprintln!("skipping: cmac(aes) against the kernel needs root and dmsetup");
            return;
        }
        fn run(cmd: &str, args: &[&str]) -> String {
            let o = Command::new(cmd).args(args).output().unwrap();
            assert!(o.status.success(), "{cmd} {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        }
        // direct I/O: nothing may be answered from the cache of the mapping
        fn copy(from: &str, to: &str, flags: &[&str]) {
            let (i, o) = (format!("if={from}"), format!("of={to}"));
            let mut a = vec![i.as_str(), o.as_str(), "bs=512", "status=none"];
            a.extend_from_slice(flags);
            run("dd", &a);
        }
        let dir = std::env::temp_dir().join(format!("rawfs-cmac-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |n: &str| dir.join(n).to_str().unwrap().to_string();
        // (IV mode, tag bytes per sector: the MAC, plus the IV when it is stored)
        for (iv, tag) in [("plain64", 16u32), ("random", 32)] {
            let (img, plain) = (file("img"), file("plain"));
            std::fs::write(&img, vec![0u8; 64 << 20]).unwrap();
            let dev = run("losetup", &["-f", "--show", "-o", "4096", &img]);
            let id = std::process::id();
            let (int, crypt) = (format!("rawfs-cmac-int-{id}"), format!("rawfs-cmac-{id}"));
            let int_table = |sectors: u64| format!("0 {sectors} integrity {dev} 0 {tag} J 0");
            // a zeroed device is formatted by its first activation
            run("dmsetup", &["create", &int, "--table", &int_table(8)]);
            run("dmsetup", &["remove", "--retry", &int]);
            let sb = std::fs::read(&img).unwrap();
            let sectors = u64::from_le_bytes(sb[4096 + 16..4096 + 24].try_into().unwrap());
            let key = pattern(64 + 16, 4);
            let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
            let crypt_table = format!(
                "0 {sectors} crypt capi:authenc(cmac(aes),xts(aes))-{iv} {hex} 0 /dev/mapper/{int} 0 1 integrity:{tag}:aead"
            );
            let open_both = || {
                run("dmsetup", &["create", &int, "--table", &int_table(sectors)]);
                run("dmsetup", &["create", &crypt, "--table", &crypt_table]);
            };
            let close_both = || {
                run("dmsetup", &["remove", "--retry", &crypt]);
                run("dmsetup", &["remove", "--retry", &int]);
            };
            let map = format!("/dev/mapper/{crypt}");

            let kernel = pattern(1 << 20, 3);
            std::fs::write(&plain, &kernel).unwrap();
            open_both();
            copy(&plain, &map, &["oflag=direct"]);
            close_both();

            let s = seg(&format!("aes-xts-{iv}"), "cmac(aes)", None, 512);
            let m = std::sync::Arc::new(Mem::new(std::fs::read(&img).unwrap()));
            let src = open_image(&m, &s, &key);
            let mut got = vec![0u8; kernel.len()];
            assert_eq!(src.read_at(0, &mut got).unwrap(), got.len());
            assert!(got == kernel, "{iv}: the engine's read differs from what the kernel wrote");
            let new = pattern(30_000, 8);
            assert_eq!(src.write_at(100_001, &new).unwrap(), new.len());
            src.flush().unwrap();
            drop(src);
            let mut all = vec![0u8; m.size().unwrap() as usize];
            m.read_at(0, &mut all).unwrap();
            std::fs::write(&img, all).unwrap();

            open_both();
            copy(&map, &plain, &["iflag=direct", "count=2048"]);
            close_both();
            let mut want = kernel;
            want[100_001..130_001].copy_from_slice(&new);
            assert!(std::fs::read(&plain).unwrap() == want, "{iv}: the kernel reads something else");
            run("losetup", &["-d", &dev]);
            eprintln!("cmac(aes) with {iv}: the kernel and the engine agree");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chacha_ccm_and_cmac_round_trip() {
        // (cipher, integrity, key length, tag size of the device)
        for (enc, kind, klen, tag) in [
            ("chacha20-random", "poly1305", 32usize, 28u16),
            ("aes-ccm-random", "aead", 35, 24),
            ("aes-xts-plain64", "cmac(aes)", 64 + 16, 16),
            ("aes-cbc-random", "hmac(sha1)", 32 + 20, 36),
        ] {
            let key = pattern(klen, 4);
            let s = seg(enc, kind, None, 512);
            let m = format_image(tag, 0, 2048);
            let src = open_image(&m, &s, &key);
            src.write_at(0, &vec![0u8; 4096]).unwrap();
            let p = pattern(1500, 2);
            src.write_at(77, &p).unwrap();
            let mut got = vec![0u8; 1500];
            src.read_at(77, &mut got).unwrap();
            assert_eq!(got, p, "{enc} {kind}");
            let (area, off) = src.geo.area_offset(1);
            let ds = src.geo.data_sector(area, off).unwrap();
            let mut b = [0u8; 1];
            m.read_at(4096 + ds * 512, &mut b).unwrap();
            b[0] ^= 1;
            m.write_at(4096 + ds * 512, &b).unwrap();
            let mut one = [0u8; 8];
            assert!(src.read_at(512, &mut one).is_err(), "{enc} {kind}: tamper");
        }
    }

    #[test]
    fn geometry_matches_the_kernel_formulas() {
        let mut sb = [0u8; 512];
        sb[..8].copy_from_slice(SB_MAGIC);
        sb[8] = 3;
        sb[9] = 15;
        sb[10..12].copy_from_slice(&32u16.to_le_bytes());
        sb[12..16].copy_from_slice(&8u32.to_le_bytes());
        sb[16..24].copy_from_slice(&(1u64 << 20).to_le_bytes());
        sb[24..28].copy_from_slice(&FLAG_FIXED_PADDING.to_le_bytes());
        sb[28] = 3;
        let g = geometry(&parse_sb(&sb).unwrap(), 0, 1 << 40).unwrap();
        // entry: 8 + 8*8 + 32 = 104; 504 / 104 = 4 entries per sector
        assert_eq!(g.entry_size, 104);
        assert_eq!(g.section_entries, 32);
        assert_eq!(g.section_sectors, (32 << 3) + 8);
        assert_eq!(g.initial_sectors, 8 + 8 * g.section_sectors);
        // tags of a 2^15-sector area: 2^12 blocks * 32 bytes = 128 KiB
        assert_eq!(g.run, 256);
        let (a, o) = g.area_offset(40000);
        assert_eq!((a, o), (1, 40000 - 32768));
        assert_eq!(g.data_sector(a, o).unwrap(), 32768 + 2 * 256 + g.initial_sectors + o);
        assert_eq!(g.tag_pos(a, o).unwrap(), (g.initial_sectors + 32768 + 256) * 512 + (o >> 3) * 32);
    }

    #[test]
    fn commit_ids_follow_the_kernel() {
        assert_eq!(commit_id(0, 0, 0), 0x1111_1111_1111_1111);
        assert_eq!(commit_id(1, 2, 3), 0x2222_2222_2222_2222 ^ (2u64 << 32) ^ 3);
        assert_eq!(prev_seq(0), 3);
        assert_eq!(next_seq(3), 0);
    }
}

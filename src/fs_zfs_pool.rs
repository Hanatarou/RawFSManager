//! fs_zfs_pool — the SPA layer of the ZFS engine: vdev labels, the
//! uberblock ring, the vdev tree (disk, mirror, raidz), block pointers and
//! the verified, decompressed read of any block (gang and embedded included).

use crate::sync_util::unpoisoned;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use super::comp;
use super::hash;
use super::nvlist::{self, NvList};
use super::rz;
use crate::disk::{DiskSource, le64};
use crate::fs_core::{FsError, Result};

/// A buffer and the (index, offset) pairs found in it.
type Found = (Vec<u8>, Vec<(usize, u64)>);

pub const LABEL_SIZE: u64 = 256 << 10;
/// Labels 0 and 1 plus the boot area: where allocatable space begins.
pub const LABEL_START: u64 = 4 << 20;
pub const UB_RING: u64 = 128 << 10;
pub const UB_MAGIC: u64 = 0x00ba_b10c;
pub const ECK_MAGIC: u64 = 0x0210_da7a_b10c_7a11;
/// Largest block the engine accepts (16 MiB, the ZFS maximum).
pub const MAX_BLOCK: u64 = 16 << 20;

pub fn corrupt(what: impl Into<String>) -> FsError {
    FsError::Corrupt(format!("zfs: {}", what.into()))
}

pub fn unsupported(what: impl Into<String>) -> FsError {
    FsError::Unsupported(format!("zfs: {}", what.into()))
}

/// Reads a u64 in the given byte order (`be` = big-endian). A field past the
/// end of a short (damaged) buffer reads as zero, which the checks of its
/// user reject; never a panic. `r32` and `r16` do the same.
#[inline]
pub fn r64(b: &[u8], at: usize, be: bool) -> u64 {
    let a: [u8; 8] = b.get(at..).and_then(|r| r.first_chunk().copied()).unwrap_or_default();
    if be {
        u64::from_be_bytes(a)
    } else {
        u64::from_le_bytes(a)
    }
}

#[inline]
pub fn r32(b: &[u8], at: usize, be: bool) -> u32 {
    let a: [u8; 4] = b.get(at..).and_then(|r| r.first_chunk().copied()).unwrap_or_default();
    if be {
        u32::from_be_bytes(a)
    } else {
        u32::from_le_bytes(a)
    }
}

#[inline]
pub fn r16(b: &[u8], at: usize, be: bool) -> u16 {
    let a: [u8; 2] = b.get(at..).and_then(|r| r.first_chunk().copied()).unwrap_or_default();
    if be {
        u16::from_be_bytes(a)
    } else {
        u16::from_le_bytes(a)
    }
}

#[inline]
pub fn w64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

#[inline]
pub fn w32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline]
pub fn w16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

/// Data virtual address: where one copy of a block lives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Dva {
    pub vdev: u64,
    pub grid: u8,
    /// Allocated size in bytes (with raidz parity and padding).
    pub asize: u64,
    /// Byte offset in the top-level vdev's allocatable space.
    pub offset: u64,
    pub gang: bool,
}

impl Dva {
    pub fn is_empty(&self) -> bool {
        self.asize == 0 && self.offset == 0 && self.vdev == 0 && !self.gang
    }

    pub fn decode(w0: u64, w1: u64) -> Dva {
        Dva {
            vdev: w0 >> 32,
            grid: (w0 >> 24) as u8,
            asize: (w0 & 0xff_ffff) << 9,
            // past 2^64 bytes: no device reaches it, the reads refuse it
            offset: (w1 & !(1 << 63)).saturating_mul(512),
            gang: w1 >> 63 != 0,
        }
    }

    pub fn encode(&self) -> (u64, u64) {
        (
            (self.vdev << 32) | ((self.grid as u64) << 24) | (self.asize >> 9),
            (self.offset >> 9) | ((self.gang as u64) << 63),
        )
    }
}

/// A decoded block pointer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Bp {
    pub dva: [Dva; 3],
    pub lsize: u64,
    pub psize: u64,
    pub comp: u8,
    pub embedded: bool,
    /// Embedded data type (only for embedded pointers).
    pub etype: u8,
    pub cksum: u8,
    pub ty: u8,
    pub level: u8,
    pub crypt: bool,
    pub dedup: bool,
    /// Byte order of the block it points to: true = little-endian.
    pub little: bool,
    pub phys_birth: u64,
    pub birth: u64,
    pub fill: u64,
    pub sum: [u64; 4],
    /// The 16 words as decoded (the payload of embedded pointers).
    pub words: [u64; 16],
}

pub const BP_SIZE: usize = 128;

impl Bp {
    /// Decodes the 128 bytes at `b`, stored in the byte order `be`.
    pub fn decode(b: &[u8], be: bool) -> Bp {
        let mut w = [0u64; 16];
        for (i, x) in w.iter_mut().enumerate() {
            *x = r64(b, i * 8, be);
        }
        let prop = w[6];
        let embedded = (prop >> 39) & 1 != 0;
        let mut bp = Bp {
            comp: ((prop >> 32) & 0x7f) as u8,
            embedded,
            ty: (prop >> 48) as u8,
            level: ((prop >> 56) & 0x1f) as u8,
            crypt: (prop >> 61) & 1 != 0,
            dedup: (prop >> 62) & 1 != 0,
            little: (prop >> 63) != 0,
            birth: w[10],
            words: w,
            ..Bp::default()
        };
        if embedded {
            bp.etype = (prop >> 40) as u8;
            bp.lsize = (prop & 0x1ff_ffff) + 1;
            bp.psize = ((prop >> 25) & 0x7f) + 1;
            bp.fill = 1;
        } else {
            for i in 0..3 {
                bp.dva[i] = Dva::decode(w[i * 2], w[i * 2 + 1]);
            }
            bp.lsize = ((prop & 0xffff) + 1) << 9;
            bp.psize = (((prop >> 16) & 0xffff) + 1) << 9;
            bp.cksum = (prop >> 40) as u8;
            bp.phys_birth = w[9];
            bp.fill = w[11];
            bp.sum = [w[12], w[13], w[14], w[15]];
            if bp.crypt && bp.level == 0 && super::crypt::type_encrypted(bp.ty) {
                // Encrypted block: the third DVA slot holds the salt and the
                // IV, the high half of the fill count the rest of the IV, and
                // the last two checksum words the MAC (`words` keeps them).
                bp.dva[2] = Dva::default();
                bp.fill &= 0xffff_ffff;
            }
        }
        bp
    }

    /// A hole: no data (the whole pointer is zero, or only a birth txg is
    /// set when the hole_birth feature recorded when it was punched).
    pub fn is_hole(&self) -> bool {
        !self.embedded && self.dva[0].is_empty()
    }

    pub fn asize(&self) -> u64 {
        if self.embedded {
            return 0;
        }
        self.dva.iter().map(|d| d.asize).sum()
    }

    /// Encodes the pointer little-endian (the writer's byte order).
    pub fn encode(&self) -> [u8; BP_SIZE] {
        let mut out = [0u8; BP_SIZE];
        if self.is_zero() {
            return out;
        }
        if self.embedded {
            // Kept as read: the payload lives in the words themselves.
            for (i, x) in self.words.iter().enumerate() {
                w64(&mut out, i * 8, *x);
            }
            return out;
        }
        let mut w = [0u64; 16];
        for i in 0..3 {
            let (a, b) = self.dva[i].encode();
            w[i * 2] = a;
            w[i * 2 + 1] = b;
        }
        w[6] = ((self.lsize >> 9).saturating_sub(1))
            | ((self.psize >> 9).saturating_sub(1) << 16)
            | ((self.comp as u64 & 0x7f) << 32)
            | ((self.cksum as u64) << 40)
            | ((self.ty as u64) << 48)
            | ((self.level as u64 & 0x1f) << 56)
            | ((self.crypt as u64) << 61)
            | ((self.dedup as u64) << 62)
            | ((self.little as u64) << 63);
        w[7] = self.words[7];
        w[8] = self.words[8];
        w[9] = self.phys_birth;
        w[10] = self.birth;
        w[11] = self.fill;
        if self.crypt && self.level == 0 && super::crypt::type_encrypted(self.ty) {
            // Salt and IV of an encrypted block live where a third copy
            // would, and in the high half of the fill count.
            w[4] = self.words[4];
            w[5] = self.words[5];
            w[11] = (self.fill & 0xffff_ffff) | (self.words[11] & 0xffff_ffff_0000_0000);
        }
        w[12..16].copy_from_slice(&self.sum);
        for (i, x) in w.iter().enumerate() {
            w64(&mut out, i * 8, *x);
        }
        out
    }

    pub fn is_zero(&self) -> bool {
        self.is_hole() && self.birth == 0 && self.lsize == 0
    }

    /// The payload of an embedded pointer (psize bytes).
    fn embedded_payload(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.psize as usize);
        for (i, w) in self.words.iter().enumerate() {
            if i == 6 || i == 10 {
                continue;
            }
            out.extend_from_slice(&w.to_le_bytes());
        }
        out.truncate(self.psize as usize);
        out
    }
}

/// One device of the pool as given to the engine.
pub struct Member {
    pub src: Box<dyn DiskSource>,
    pub base: u64,
    /// Device size rounded down to whole labels.
    pub psize: u64,
    pub guid: u64,
    pub label: NvList,
    pub label_txg: u64,
}

impl Member {
    /// Where byte `off` of the member lies on its source.
    fn at(&self, off: u64) -> Result<u64> {
        self.base.checked_add(off).ok_or_else(|| corrupt("block address out of range"))
    }

    pub fn read(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        let mut got = 0;
        while got < buf.len() {
            let at = self.at(off.saturating_add(got as u64))?;
            let n = self.src.read_at(at, &mut buf[got..])?;
            if n == 0 {
                return Err(corrupt(format!(
                    "read past the end of a device at {}",
                    off + got as u64
                )));
            }
            got += n;
        }
        Ok(())
    }

    pub fn write(&self, off: u64, buf: &[u8]) -> Result<()> {
        crate::disk::write_all_at(&*self.src, self.at(off)?, buf)?;
        Ok(())
    }
}

/// The vdev tree below a top-level vdev.
#[derive(Debug, Clone)]
pub enum Vdev {
    /// A leaf device: index in `Pool::members`, or None when absent.
    Disk {
        guid: u64,
        member: Option<usize>,
    },
    Mirror(Vec<Vdev>),
    Raidz {
        nparity: u64,
        children: Vec<Vdev>,
    },
    /// A dRAID vdev: its geometry and its children (the disks, and the
    /// distributed spares' replacement structures below them).
    Draid {
        cfg: std::sync::Arc<rz::DraidCfg>,
        children: Vec<Vdev>,
    },
    /// A distributed spare (`dspare`): a virtual leaf whose bytes live on
    /// the children of the dRAID vdev it belongs to.
    DraidSpare {
        guid: u64,
        id: u64,
    },
}

impl Vdev {
    fn from_config(c: &NvList, members: &[Member]) -> Result<Vdev> {
        let ty = c.str("type").unwrap_or("");
        let guid = c.u64("guid").unwrap_or(0);
        let kids = || -> Result<Vec<Vdev>> {
            c.lists("children")
                .unwrap_or(&[])
                .iter()
                .map(|k| Vdev::from_config(k, members))
                .collect()
        };
        Ok(match ty {
            "disk" | "file" => Vdev::Disk {
                guid,
                member: members.iter().position(|m| m.guid == guid),
            },
            // A replacing or spare vdev reads like a mirror of its halves.
            "mirror" | "replacing" | "spare" => {
                let kids = kids()?;
                if kids.is_empty() {
                    return Err(corrupt("a mirror vdev without children"));
                }
                Vdev::Mirror(kids)
            }
            "raidz" => {
                let (nparity, children) = (c.u64("nparity").unwrap_or(1), kids()?);
                if !(1..=3).contains(&nparity) || nparity >= children.len() as u64 {
                    return Err(corrupt("a raidz vdev with an impossible parity"));
                }
                Vdev::Raidz { nparity, children }
            }
            "draid" => {
                let children = kids()?;
                Vdev::Draid {
                    cfg: std::sync::Arc::new(rz::DraidCfg::from_config(c, children.len())?),
                    children,
                }
            }
            "dspare" => {
                // The id is in the config; older writers only named it in
                // the path (`draid1-0-s2`: the number after the last `s`).
                let id = c.u64("spare_id").or_else(|| {
                    let path = c.str("path")?;
                    path.rsplit_once('s')?.1.parse().ok()
                });
                Vdev::DraidSpare {
                    guid,
                    id: id.ok_or_else(|| corrupt("a distributed spare without an id"))?,
                }
            }
            other => return Err(unsupported(format!("vdev type '{other}' is not supported"))),
        })
    }

    /// Leaf member indexes below this vdev (None for absent leaves).
    pub fn leaves(&self, out: &mut Vec<Option<usize>>) {
        match self {
            Vdev::Disk { member, .. } => out.push(*member),
            Vdev::Mirror(k) | Vdev::Raidz { children: k, .. } | Vdev::Draid { children: k, .. } => {
                k.iter().for_each(|v| v.leaves(out));
            }
            // Virtual: its bytes are on children of the dRAID parent.
            Vdev::DraidSpare { .. } => {}
        }
    }

    pub fn guid_sum(&self) -> u64 {
        match self {
            Vdev::Disk { guid, .. } | Vdev::DraidSpare { guid, .. } => *guid,
            Vdev::Mirror(k) | Vdev::Raidz { children: k, .. } | Vdev::Draid { children: k, .. } => {
                k.iter().fold(0u64, |a, v| a.wrapping_add(v.guid_sum()))
            }
        }
    }
}

/// A top-level vdev with its allocation parameters.
#[derive(Debug, Clone)]
pub struct TopVdev {
    pub id: u64,
    pub guid: u64,
    pub ashift: u32,
    pub asize: u64,
    pub ms_array: u64,
    pub ms_shift: u32,
    pub tree: Vdev,
    pub is_log: bool,
    /// RAID-Z expansion history (None for other vdevs and never expanded).
    pub expand: Option<rz::Expand>,
}

/// A removed top-level vdev: its blocks are found through a mapping.
#[derive(Debug, Clone)]
pub struct IndirectCfg {
    pub id: u64,
    pub guid: u64,
    pub ashift: u32,
    pub asize: u64,
    /// MOS object of the mapping.
    pub object: u64,
    pub prev: Option<u64>,
}

/// One extent of a removed vdev: where it was and where it went.
#[derive(Debug, Clone, Copy)]
pub struct IndirectEntry {
    pub src: u64,
    pub len: u64,
    pub dst: Dva,
}

/// The mapping of a removed vdev, sorted by source offset.
#[derive(Debug, Clone, Default)]
pub struct IndirectMap {
    pub entries: Vec<IndirectEntry>,
}

impl IndirectMap {
    /// Decodes the mapping object's data (24-byte entries) and bonus.
    pub fn parse(data: &[u8], bonus: &[u8], be: bool) -> Result<IndirectMap> {
        if bonus.len() < 24 {
            return Err(corrupt("indirect mapping without its header"));
        }
        let num = r64(bonus, 16, be);
        if num.checked_mul(24).is_none_or(|n| n > data.len() as u64) {
            return Err(corrupt("indirect mapping shorter than its entry count"));
        }
        let mut entries = Vec::with_capacity(num as usize);
        for i in 0..num as usize {
            let e = &data[i * 24..i * 24 + 24];
            let dst = Dva::decode(r64(e, 8, be), r64(e, 16, be));
            let src = (r64(e, 0, be) & !(1 << 63))
                .checked_mul(512)
                .filter(|s| s.checked_add(dst.asize).is_some() && dst.offset.checked_add(dst.asize).is_some())
                .ok_or_else(|| corrupt("indirect mapping entry out of range"))?;
            entries.push(IndirectEntry { src, len: dst.asize, dst });
        }
        // no sum overflows: each was checked above
        if entries.windows(2).any(|w| w[0].src + w[0].len > w[1].src) {
            return Err(corrupt("indirect mapping entries overlap or are not sorted"));
        }
        Ok(IndirectMap { entries })
    }

    /// The entry that holds `offset`.
    pub fn find(&self, offset: u64) -> Option<&IndirectEntry> {
        let i = self.entries.partition_point(|e| e.src + e.len <= offset);
        self.entries.get(i).filter(|e| e.src <= offset)
    }
}

/// Places inside `uberblock_t` read straight from its bytes.
pub(crate) const UB_MMP_MAGIC: usize = 176;
pub(crate) const UB_MMP_DELAY: usize = 184;
pub(crate) const UB_RAIDZ_REFLOW: usize = 208;

/// The chosen uberblock and where it was found.
#[derive(Clone, Debug)]
pub struct Uberblock {
    pub be: bool,
    pub version: u64,
    pub txg: u64,
    pub guid_sum: u64,
    pub timestamp: u64,
    pub rootbp: Bp,
    /// The raw slot as read (the writer copies the fields it keeps).
    pub raw: Vec<u8>,
    pub checkpoint_txg: u64,
}

/// Verifies an embedded checksum (labels, uberblocks, gang headers): the
/// trailing 40-byte zio_eck_t holds a magic and a SHA-256 computed with the
/// checksum field set to `verifier`.
pub fn eck_verify(buf: &[u8], verifier: [u64; 4]) -> Option<bool> {
    let n = buf.len();
    if n < 40 {
        return None;
    }
    let magic = le64(buf, n - 40);
    let be = if magic == ECK_MAGIC {
        false
    } else if magic.swap_bytes() == ECK_MAGIC {
        true
    } else {
        return None;
    };
    let mut stored = [0u64; 4];
    for (i, s) in stored.iter_mut().enumerate() {
        *s = r64(buf, n - 32 + i * 8, be);
    }
    // The sum is over the buffer with the verifier in the checksum's place.
    let mut seed = [0u8; 32];
    for (out, v) in seed.chunks_exact_mut(8).zip(verifier) {
        out.copy_from_slice(&if be { v.to_be_bytes() } else { v.to_le_bytes() });
    }
    Some(hash::sha256_parts(&[&buf[..n - 32], &seed]) == stored)
}

/// Fills the trailing zio_eck_t of `buf` (little-endian) for `verifier`.
pub fn eck_seal(buf: &mut [u8], verifier: [u64; 4]) {
    let n = buf.len();
    w64(buf, n - 40, ECK_MAGIC);
    for (i, v) in verifier.iter().enumerate() {
        w64(buf, n - 32 + i * 8, *v);
    }
    let sum = hash::sha256(buf);
    for (i, v) in sum.iter().enumerate() {
        w64(buf, n - 32 + i * 8, *v);
    }
}

/// Offset of label `l` (0..4) on a device of `psize` bytes.
pub fn label_offset(psize: u64, l: u64) -> u64 {
    if l < 2 {
        l * LABEL_SIZE
    } else {
        psize - (4 - l) * LABEL_SIZE
    }
}

/// `vdev_raidz_map_alloc`: single-parity RAID-Z swaps the parity column with
/// the first data column in every other megabyte, so that stripes spanning all
/// disks do not always put their parity on the same one. Part of the format.
pub(crate) const RAIDZ1_PARITY_SWAP: u64 = 1 << 20;

/// Whether the first two columns of a RAIDZ stripe at `offset` change places:
/// with one parity, it moves every other megabyte.
pub(super) fn raidz1_swaps(nparity: u64, offset: u64) -> bool {
    nparity == 1 && offset & RAIDZ1_PARITY_SWAP != 0
}

/// The `ashift` of a top-level vdev of the label configuration. Sector sizes
/// are shifted, divided by and multiplied throughout: nothing outside what
/// `zpool create` accepts gets further.
pub(crate) fn vdev_ashift(c: &NvList) -> Result<u32> {
    match c.u64("ashift").unwrap_or(9) {
        a @ 9..=16 => Ok(a as u32),
        a => Err(corrupt(format!("vdev with ashift {a}"))),
    }
}

/// log2 of the smallest and largest slot of the uberblock ring (1 KiB to
/// 8 KiB, whatever the sector size).
const UB_SHIFT_MIN: u32 = 10;
const UB_SHIFT_MAX: u32 = 13;

pub fn ub_shift(ashift: u32) -> u32 {
    ashift.clamp(UB_SHIFT_MIN, UB_SHIFT_MAX)
}

/// What a device's labels say, without assembling a pool.
pub struct LabelInfo {
    pub config: NvList,
    pub txg: u64,
    pub psize: u64,
}

/// Reads the newest valid label configuration of a device.
pub fn read_label(src: &dyn DiskSource, base: u64) -> Result<LabelInfo> {
    let size = src.size()?.saturating_sub(base);
    let psize = size & !(LABEL_SIZE - 1);
    if psize < 4 * LABEL_SIZE {
        return Err(FsError::BadImage("zfs: device too small for labels".into()));
    }
    let mut best: Option<LabelInfo> = None;
    let mut buf = vec![0u8; 112 << 10];
    for l in 0..4 {
        let off = label_offset(psize, l) + (16 << 10);
        let mut got = 0;
        while got < buf.len() {
            match src.read_at(base.saturating_add(off + got as u64), &mut buf[got..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => got += n,
            }
        }
        if got < buf.len() || eck_verify(&buf, [off, 0, 0, 0]) != Some(true) {
            continue;
        }
        let Ok(config) = nvlist::decode(&buf[..buf.len() - 40]) else {
            continue;
        };
        let txg = config.u64("txg").unwrap_or(0);
        if best.as_ref().is_none_or(|b| txg > b.txg) {
            best = Some(LabelInfo { config, txg, psize });
        }
    }
    best.ok_or_else(|| FsError::BadImage("zfs: no valid vdev label".into()))
}

/// Block cache: decoded logical blocks by (vdev, offset, birth).
struct Cache {
    map: HashMap<(u64, u64, u64), std::sync::Arc<Vec<u8>>>,
    /// The keys of `map`, oldest first.
    order: VecDeque<(u64, u64, u64)>,
    bytes: usize,
}

impl Cache {
    /// Keeps `data`, the oldest blocks making room.
    fn put(&mut self, key: (u64, u64, u64), data: std::sync::Arc<Vec<u8>>) {
        let len = data.len();
        match self.map.insert(key, data) {
            Some(old) => self.bytes -= old.len(),
            None => self.order.push_back(key),
        }
        self.bytes += len;
        while self.bytes > CACHE_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.map.remove(&oldest) {
                self.bytes -= old.len();
            }
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.bytes = 0;
    }
}

const CACHE_BYTES: usize = 48 << 20;

/// What the configs say of the top-level vdevs.
struct Tops {
    tops: Vec<Option<TopVdev>>,
    indirect_cfg: Vec<IndirectCfg>,
    hole_guids: Vec<u64>,
}

pub struct Pool {
    pub members: Vec<Member>,
    pub tops: Vec<Option<TopVdev>>,
    pub pool_guid: u64,
    pub name: String,
    pub version: u64,
    pub ub: Uberblock,
    /// Leaves that the configuration names but that were not given.
    pub missing: Vec<u64>,
    pub salt: [u8; 32],
    cache: Mutex<Cache>,
    pub hostid: u64,
    /// Removed top-level vdevs (their ids have no entry in `tops`).
    pub indirect_cfg: Vec<IndirectCfg>,
    /// Guids of the holes (removed top-level vdevs that left no mapping).
    pub hole_guids: Vec<u64>,
    /// Their mappings, once the MOS has been read (`set_indirect`).
    indirect_maps: std::sync::RwLock<HashMap<u64, std::sync::Arc<IndirectMap>>>,
}

/// `BP_GET_PHYSICAL_BIRTH`: the txg that decides a block's RAID-Z layout.
pub fn phys_birth(bp: &Bp) -> u64 {
    if bp.phys_birth != 0 { bp.phys_birth } else { bp.birth }
}

/// Whether a gang header (or any block with a trailing `zio_eck_t`) was
/// written big-endian, by the byte order of the magic.
fn eck_is_be(h: &[u8]) -> bool {
    le64(h, h.len() - 40) != ECK_MAGIC
}

impl Pool {
    /// Assembles the pool from its devices: labels, vdev tree, best uberblock.
    pub fn assemble(sources: Vec<(Box<dyn DiskSource>, u64)>) -> Result<Pool> {
        let mut members: Vec<Member> = Vec::new();
        for (src, base) in sources {
            let li = read_label(src.as_ref(), base)?;
            let guid = li.config.u64("guid").unwrap_or(0);
            if members.iter().any(|m| m.guid == guid) {
                continue;
            }
            members.push(Member {
                src,
                base,
                psize: li.psize,
                guid,
                label_txg: li.txg,
                label: li.config,
            });
        }
        Self::build(&mut members)
    }

    /// Assembles the pool again from devices already read once (after a commit): their labels
    /// are read anew. On an error the devices stay in `members`.
    pub fn reassemble(members: &mut Vec<Member>) -> Result<Pool> {
        for m in members.iter_mut() {
            let li = read_label(m.src.as_ref(), m.base)?;
            m.psize = li.psize;
            m.label_txg = li.txg;
            m.label = li.config;
        }
        Self::build(members)
    }

    /// The config of each top-level vdev, from the labels of the members.
    fn top_configs(members: &[Member], nchildren: usize) -> Result<Vec<Option<(u64, NvList)>>> {
        // Each member's label carries the tree of its own top-level vdev;
        // the newest label of each top-level vdev wins.
        let mut configs: Vec<Option<(u64, NvList)>> = vec![None; nchildren];
        for m in members {
            let Some(t) = m.label.list("vdev_tree") else {
                continue;
            };
            let id = t.u64("id").unwrap_or(0) as usize;
            if id >= 1 << 16 {
                return Err(corrupt("a top-level vdev with an impossible id"));
            }
            if id >= configs.len() {
                configs.resize(id + 1, None);
            }
            if configs[id]
                .as_ref()
                .is_none_or(|(txg, _)| m.label_txg > *txg)
            {
                configs[id] = Some((m.label_txg, t.clone()));
            }
        }
        Ok(configs)
    }

    /// The top-level vdevs the configs describe.
    fn tops_from(configs: &[Option<(u64, NvList)>], members: &[Member]) -> Result<Tops> {
        let mut tops = Vec::new();
        let mut indirect_cfg = Vec::new();
        let mut hole_guids = Vec::new();
        for (id, c) in configs.iter().enumerate() {
            let Some((_, c)) = c else {
                tops.push(None);
                continue;
            };
            let ty = c.str("type").unwrap_or("");
            if ty == "hole" {
                hole_guids.push(c.u64("guid").unwrap_or(0));
                tops.push(None);
                continue;
            }
            if ty == "indirect" {
                indirect_cfg.push(IndirectCfg {
                    id: id as u64,
                    guid: c.u64("guid").unwrap_or(0),
                    ashift: vdev_ashift(c)?,
                    asize: c.u64("asize").unwrap_or(0),
                    object: c.u64("com.delphix:indirect_object").unwrap_or(0),
                    prev: c.u64("com.delphix:prev_indirect_vdev"),
                });
                tops.push(None);
                continue;
            }
            let expand = (ty == "raidz").then(|| {
                let mut txgs = match c.get("raidz_expand_txgs") {
                    Some(nvlist::NvValue::U64Array(v)) => v.clone(),
                    _ => Vec::new(),
                };
                txgs.sort_unstable();
                rz::Expand {
                    txgs,
                    expanding: c.get("raidz_expanding").is_some(),
                }
            });
            let tree = Vdev::from_config(c, members)?;
            // The label's expansion list decides the width the vdev is taken
            // to have had; it cannot leave fewer columns than parity and data.
            if let (Some(e), Vdev::Raidz { nparity, children }) = (&expand, &tree)
                && (e.txgs.len() as u64 + u64::from(e.expanding)).saturating_add(*nparity) >= children.len() as u64
            {
                return Err(corrupt("RAID-Z expansion history exceeds the vdev"));
            }
            // the writer keeps the vdev number above bit 56 of an offset
            if c.u64("asize").is_some_and(|a| a >= 1 << 56) {
                return Err(corrupt("a vdev with an impossible size"));
            }
            let ms_shift = c.u64("metaslab_shift").unwrap_or(0);
            if ms_shift > 40 {
                return Err(corrupt("a vdev with an impossible metaslab size"));
            }
            tops.push(Some(TopVdev {
                id: id as u64,
                guid: c.u64("guid").unwrap_or(0),
                ashift: vdev_ashift(c)?,
                asize: c.u64("asize").unwrap_or(0),
                ms_array: c.u64("metaslab_array").unwrap_or(0),
                ms_shift: ms_shift as u32,
                tree,
                is_log: c.u64("is_log").unwrap_or(0) != 0,
                expand,
            }));
        }
        Ok(Tops {
            tops,
            indirect_cfg,
            hole_guids,
        })
    }

    /// The vdev tree and the best uberblock from the labels of `members`; they move into the
    /// pool only on success.
    fn build(members: &mut Vec<Member>) -> Result<Pool> {
        let pool_guid = members
            .first()
            .ok_or_else(|| FsError::BadImage("zfs: no device".into()))?
            .label
            .u64("pool_guid")
            .unwrap_or(0);
        members.retain(|m| m.label.u64("pool_guid") == Some(pool_guid));
        let first = members
            .first()
            .ok_or_else(|| FsError::BadImage("zfs: no device".into()))?;
        let state = first.label.u64("state").unwrap_or(0);
        if state == 2 {
            return Err(unsupported("this pool was destroyed"));
        }
        if first.label.get("vdev_tree").is_none() {
            return Err(unsupported(
                "this device is a spare or cache device, not a pool member",
            ));
        }
        let name = first.label.str("name").unwrap_or("").to_string();
        let version = first.label.u64("version").unwrap_or(0);
        let hostid = first.label.u64("hostid").unwrap_or(0);
        let nchildren = first.label.u64("vdev_children").unwrap_or(1).min(1 << 16) as usize;

        let configs = Self::top_configs(members, nchildren)?;
        let Tops {
            tops,
            indirect_cfg,
            hole_guids,
        } = Self::tops_from(&configs, members)?;
        let mut missing = Vec::new();
        for t in tops.iter().flatten() {
            fn walk(v: &Vdev, out: &mut Vec<u64>) {
                match v {
                    Vdev::Disk { guid, member: None } => out.push(*guid),
                    Vdev::Disk { .. } | Vdev::DraidSpare { .. } => {}
                    Vdev::Mirror(k)
                    | Vdev::Raidz { children: k, .. }
                    | Vdev::Draid { children: k, .. } => k.iter().for_each(|c| walk(c, out)),
                }
            }
            walk(&t.tree, &mut missing);
        }
        let ub = best_uberblock(members, &tops)?;
        Ok(Pool {
            members: std::mem::take(members),
            tops,
            pool_guid,
            name,
            version,
            ub,
            missing,
            salt: [0; 32],
            cache: Mutex::new(Cache {
                order: VecDeque::new(),
                map: HashMap::new(),
                bytes: 0,
            }),
            hostid,
            indirect_cfg,
            hole_guids,
            indirect_maps: std::sync::RwLock::new(HashMap::new()),
        })
    }

    /// Installs the mapping of removed vdev `id` (read from the MOS).
    pub fn set_indirect(&self, id: u64, map: IndirectMap) {
        self.indirect_maps
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, std::sync::Arc::new(map));
    }

    /// The mapping of removed vdev `id`, when loaded.
    pub fn indirect_map(&self, id: u64) -> Option<std::sync::Arc<IndirectMap>> {
        self.indirect_maps
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
    }

    pub fn top(&self, id: u64) -> Result<&TopVdev> {
        self.tops
            .get(id as usize)
            .and_then(|t| t.as_ref())
            .ok_or_else(|| corrupt(format!("block on vdev {id}, which this pool does not have")))
    }

    /// Whether the uberblock's guid sum matches the vdevs this pool knows:
    /// false means a top-level vdev is unknown (its device was not given).
    pub fn all_tops_known(&self) -> bool {
        let mut sum = self.pool_guid;
        for t in self.tops.iter().flatten() {
            sum = sum.wrapping_add(t.guid);
            match &t.tree {
                Vdev::Disk { .. } => {}
                other => {
                    let inner = other.guid_sum();
                    sum = sum.wrapping_add(inner);
                }
            }
        }
        for i in &self.indirect_cfg {
            sum = sum.wrapping_add(i.guid);
        }
        for g in &self.hole_guids {
            sum = sum.wrapping_add(*g);
        }
        sum == self.ub.guid_sum
    }

    /// Reads `buf.len()` bytes at `offset` of a vdev, choosing among mirror
    /// halves with `good`. `ctx` is the dRAID vdev around a distributed
    /// spare (None elsewhere); `depth` bounds nested spares.
    fn read_vdev(
        &self,
        v: &Vdev,
        rd: Rd,
        offset: u64,
        buf: &mut [u8],
        good: &dyn Fn(&[u8]) -> bool,
    ) -> Result<()> {
        let Rd { ashift, ctx, depth } = rd;
        if depth > 24 {
            return Err(corrupt("vdevs nested too deep"));
        }
        match v {
            Vdev::Disk { member, .. } => {
                let m = member.ok_or_else(|| unsupported("a device of the pool is missing"))?;
                // A column of an interrupted RAID-Z expansion lives in the
                // scratch area: the boot area before the allocatable space.
                let at = if offset & rz::SCRATCH_BIT != 0 {
                    LABEL_START - rz::BOOT_SIZE + (offset & !rz::SCRATCH_BIT)
                } else {
                    LABEL_START.checked_add(offset).ok_or_else(|| corrupt("block address out of range"))?
                };
                self.members[m].read(at, buf)?;
                // A plain disk has no other half to fall back on here, but the
                // caller does (the ditto copies of the block pointer): report
                // bad bytes instead of handing them on unchecked.
                if good(buf) {
                    Ok(())
                } else {
                    Err(corrupt("checksum mismatch"))
                }
            }
            Vdev::Mirror(kids) => {
                let mut last = Err(unsupported("every device of a mirror is missing"));
                for k in kids {
                    last = self.read_vdev(k, rd.deeper(), offset, buf, good);
                    if last.is_ok() && good(buf) {
                        return Ok(());
                    }
                    if last.is_ok() {
                        last = Err(corrupt("checksum mismatch on every mirror half"));
                    }
                }
                last
            }
            Vdev::Raidz { nparity, children } => {
                // Beyond one lost column: the general reconstruction.
                let first = self.read_raidz(*nparity, children, rd, offset, buf, good);
                if first.is_ok() || *nparity == 0 || *nparity >= children.len() as u64 {
                    return first;
                }
                let row = rz::raidz_plain_row(offset, buf.len() as u64, ashift, children.len() as u64, *nparity);
                self.read_stripes(&[row], children, Rd { ctx: None, ..rd }, buf, good)
            }
            Vdev::Draid { cfg, children } => {
                let rows = cfg.rows(ashift, offset, buf.len() as u64)?;
                let dctx = DraidCtx { cfg, kids: children };
                self.read_stripes(&rows, children, Rd { ctx: Some(&dctx), ..rd }, buf, good)
            }
            Vdev::DraidSpare { id, .. } => {
                let c = ctx.ok_or_else(|| unsupported("a distributed spare outside its dRAID vdev"))?;
                let idx = c.cfg.spare_child(*id, offset & !rz::SCRATCH_BIT);
                let k = c
                    .kids
                    .get(idx)
                    .ok_or_else(|| corrupt("a distributed spare maps outside its dRAID vdev"))?;
                self.read_vdev(k, rd.deeper(), offset, buf, good)
            }
        }
    }

    /// Writes `buf` at `offset` of vdev `v`: a disk is written (an absent
    /// one is skipped, as a degraded pool is written), a mirror, replacing
    /// or spare node gets every half, and a distributed spare goes to the
    /// child of its dRAID vdev that holds that offset (`ctx`).
    pub fn write_vdev(
        &self,
        v: &Vdev,
        ctx: Option<&DraidCtx>,
        offset: u64,
        buf: &[u8],
        depth: u32,
    ) -> Result<()> {
        if depth > 24 {
            return Err(corrupt("vdevs nested too deep"));
        }
        match v {
            Vdev::Disk { member, .. } => {
                if let Some(m) = member {
                    let at = LABEL_START.checked_add(offset).ok_or_else(|| corrupt("block address out of range"))?;
                    self.members[*m].write(at, buf)?;
                }
                Ok(())
            }
            Vdev::Mirror(kids) => {
                for k in kids {
                    self.write_vdev(k, ctx, offset, buf, depth + 1)?;
                }
                Ok(())
            }
            Vdev::DraidSpare { id, .. } => {
                let c = ctx.ok_or_else(|| unsupported("a distributed spare outside its dRAID vdev"))?;
                let idx = c.cfg.spare_child(*id, offset);
                let k = c
                    .kids
                    .get(idx)
                    .ok_or_else(|| corrupt("a distributed spare maps outside its dRAID vdev"))?;
                self.write_vdev(k, ctx, offset, buf, depth + 1)
            }
            Vdev::Raidz { .. } | Vdev::Draid { .. } => {
                Err(unsupported("a RAID vdev nested inside a stripe column"))
            }
        }
    }

    /// Reads `rows` (stripe rows of one block) from `kids`, rebuilding from
    /// parity what cannot be read or does not verify.
    fn read_stripes(
        &self,
        rows: &[rz::Row],
        kids: &[Vdev],
        rd: Rd,
        buf: &mut [u8],
        good: &dyn Fn(&[u8]) -> bool,
    ) -> Result<()> {
        let leaf = |dev: usize, off: u64, b: &mut [u8]| -> Result<()> {
            let k = kids
                .get(dev)
                .ok_or_else(|| corrupt("a stripe column on a device the vdev does not have"))?;
            self.read_vdev(k, rd.deeper(), off, b, &|_| true)
        };
        let out = rz::read_rows(rows, buf.len(), &leaf, good)?;
        buf.copy_from_slice(&out);
        Ok(())
    }

    fn read_raidz(
        &self,
        nparity: u64,
        kids: &[Vdev],
        rd: Rd,
        offset: u64,
        buf: &mut [u8],
        good: &dyn Fn(&[u8]) -> bool,
    ) -> Result<()> {
        let ashift = rd.ashift;
        // The layout comes from the label: a damaged one must not divide by 0.
        if kids.is_empty() || nparity == 0 || nparity >= kids.len() as u64 {
            return Err(corrupt("a RAID-Z group with an impossible parity"));
        }
        let cols = raidz_map(offset, buf.len() as u64, ashift, kids.len() as u64, nparity);
        let np = nparity as usize;
        // Data columns, in order, make up the block.
        let mut at = 0usize;
        let mut missing = false;
        for col in cols.iter().skip(np) {
            let n = col.size as usize;
            if n == 0 {
                continue;
            }
            let r = self.read_vdev(
                &kids[col.dev as usize],
                Rd { ctx: None, ..rd }.deeper(),
                col.offset,
                &mut buf[at..at + n],
                &|_| true,
            );
            if r.is_err() {
                missing = true;
            }
            at += n;
        }
        if !missing && good(buf) {
            return Ok(());
        }
        // the caller rebuilds from parity
        Err(corrupt("raidz block checksum mismatch"))
    }

    /// Reads a block of an expanded (or expanding) RAID-Z vdev whose
    /// logical width differs from the physical one.
    fn read_raidz_expanded(
        &self,
        top: &TopVdev,
        (nparity, kids): (u64, &[Vdev]),
        logical: u64,
        offset: u64,
        buf: &mut [u8],
        good: &dyn Fn(&[u8]) -> bool,
    ) -> Result<()> {
        let expanding = top.expand.as_ref().is_some_and(|e| e.expanding);
        let reflow = expanding.then(|| {
            // ub_raidz_reflow_info follows ub_checkpoint_txg in the uberblock.
            let info = self
                .ub
                .raw
                .get(UB_RAIDZ_REFLOW..UB_RAIDZ_REFLOW + 8)
                .map_or(0, |b| r64(b, 0, self.ub.be));
            rz::Reflow::from_info(info)
        });
        let rows = rz::raidz_expanded_rows(
            offset,
            buf.len() as u64,
            top.ashift,
            kids.len() as u64,
            logical,
            nparity,
            reflow,
        )?;
        self.read_stripes(&rows, kids, Rd::top(top.ashift), buf, good)
    }

    /// Reads `size` bytes at `offset` of a removed vdev through its mapping:
    /// each extent from where it went (`copy` picks the mirror half to read
    /// when the destination has several).
    fn read_indirect_copy(
        &self,
        id: u64,
        offset: u64,
        size: u64,
        copy: &dyn Fn(usize) -> usize,
        depth: u32,
    ) -> Result<Found> {
        if depth > 8 {
            return Err(corrupt("indirect vdevs nested too deep"));
        }
        let map = self
            .indirect_map(id)
            .ok_or_else(|| unsupported("a block on a removed device whose mapping is not loaded"))?;
        if size > MAX_BLOCK {
            return Err(corrupt("block size out of range"));
        }
        let mut out = vec![0u8; size as usize];
        let mut at = 0u64;
        // (destination vdev, number of copies) of each extent that was read.
        let mut parts: Vec<(usize, u64)> = Vec::new();
        let mut split = 0usize;
        while at < size {
            let off = offset
                .checked_add(at)
                .ok_or_else(|| corrupt("block past the end of a removed device"))?;
            let e = map
                .find(off)
                .ok_or_else(|| corrupt("block in an unmapped range of a removed device"))?;
            let within = off - e.src;
            let take = (size - at).min(e.len - within);
            let dst_off = e.dst.offset + within;
            let seg = &mut out[at as usize..(at + take) as usize];
            let n = if let Some(top) = self.tops.get(e.dst.vdev as usize).and_then(|t| t.as_ref()) {
                let tree = match &top.tree {
                    Vdev::Mirror(k) => {
                        let c = copy(split) % k.len().max(1);
                        k.get(c).ok_or_else(|| corrupt("empty mirror"))?
                    }
                    other => other,
                };
                if !matches!(tree, Vdev::Disk { .. } | Vdev::Mirror(_)) {
                    return Err(unsupported("a removed device was mapped onto a RAID-Z vdev"));
                }
                self.read_vdev(tree, Rd { ashift: top.ashift, ctx: None, depth: depth + 1 }, dst_off, seg, &|_| true)?;
                match &top.tree {
                    Vdev::Mirror(k) => k.len(),
                    _ => 1,
                }
            } else {
                // Moved again: through the next mapping.
                let (d, _) = self.read_indirect_copy(e.dst.vdev, dst_off, take, copy, depth + 1)?;
                seg.copy_from_slice(&d);
                1
            };
            parts.push((n, take));
            split += 1;
            at += take;
        }
        Ok((out, parts))
    }

    /// Reads a block of a removed vdev: the extents are gathered from their
    /// new homes; when the checksum fails other mirror halves are tried one
    /// extent at a time (`vdev_indirect_reconstruct_io`).
    fn read_indirect(
        &self,
        id: u64,
        offset: u64,
        size: u64,
        good: &dyn Fn(&[u8]) -> bool,
    ) -> Result<Vec<u8>> {
        let (first, parts) = self.read_indirect_copy(id, offset, size, &|_| 0, 0)?;
        if good(&first) {
            return Ok(first);
        }
        let maxcopies = parts.iter().map(|p| p.0).max().unwrap_or(1);
        // Every extent from the same alternative half, then one extent at
        // a time from another half.
        for alt in 1..maxcopies {
            if let Ok((d, _)) = self.read_indirect_copy(id, offset, size, &|_| alt, 0)
                && good(&d) {
                    return Ok(d);
                }
        }
        if parts.len() > 1 && parts.len() <= 64 {
            for (s, part) in parts.iter().enumerate() {
                for alt in 1..part.0 {
                    if let Ok((d, _)) =
                        self.read_indirect_copy(id, offset, size, &|i| if i == s { alt } else { 0 }, 0)
                        && good(&d) {
                            return Ok(d);
                        }
                }
            }
        }
        Err(corrupt("checksum mismatch on a block of a removed device"))
    }

    /// Reads the bytes of one DVA, `size` bytes long, checked with `good`.
    /// `birth` is the block's (physical) birth txg: an expanded RAID-Z vdev
    /// lays blocks out by the width it had then.
    pub fn read_dva_b(
        &self,
        dva: &Dva,
        size: u64,
        birth: u64,
        good: &dyn Fn(&[u8]) -> bool,
    ) -> Result<Vec<u8>> {
        let Some(Some(top)) = self.tops.get(dva.vdev as usize) else {
            if let Some(i) = self.indirect_cfg.iter().find(|i| i.id == dva.vdev) {
                let a = 1u64 << i.ashift;
                let rsize = size.div_ceil(a) * a;
                let mut v = self.read_indirect(dva.vdev, dva.offset, rsize, &|b: &[u8]| {
                    good(&b[..(size as usize).min(b.len())])
                })?;
                v.truncate(size as usize);
                return Ok(v);
            }
            return Err(corrupt(format!(
                "block on vdev {}, which this pool does not have",
                dva.vdev
            )));
        };
        let align = 1u64 << top.ashift;
        let stripes = matches!(top.tree, Vdev::Raidz { .. } | Vdev::Draid { .. });
        let rsize = if stripes {
            size.div_ceil(align) * align
        } else {
            size
        };
        if rsize > MAX_BLOCK || dva.offset.checked_add(rsize).is_none() {
            return Err(corrupt("block size out of range"));
        }
        let mut buf = vec![0u8; rsize as usize];
        let n = size as usize;
        let good_n = |b: &[u8]| good(&b[..n]);
        // An expanded RAID-Z vdev: the logical width at the block's birth.
        if let (Vdev::Raidz { nparity, children }, Some(ex)) = (&top.tree, &top.expand) {
            let physical = children.len() as u64;
            let logical = ex.width_at(physical, birth);
            if logical != physical {
                self.read_raidz_expanded(top, (*nparity, children), logical, dva.offset, &mut buf, &good_n)?;
                buf.truncate(n);
                return Ok(buf);
            }
        }
        self.read_vdev(&top.tree, Rd::top(top.ashift), dva.offset, &mut buf, &good_n)?;
        buf.truncate(n);
        Ok(buf)
    }

    /// Verifies the checksum of a block's physical bytes.
    pub fn checksum_ok(&self, bp: &Bp, data: &[u8]) -> bool {
        match bp.cksum {
            hash::CK_OFF | hash::CK_NOPARITY => true,
            ck => {
                let swapped = !bp.little;
                match hash::compute(ck, data, swapped, &self.salt) {
                    Some(mut sum) if bp.crypt && bp.ty != super::dmu::ot::OBJSET => {
                        // Protected blocks: half of the checksum is the MAC,
                        // checked when decrypting; a weak checksum is folded
                        // so that no entropy is lost (zio_checksum_error).
                        hash::fold_protected(ck, &mut sum);
                        sum[0] == bp.sum[0] && sum[1] == bp.sum[1]
                    }
                    Some(sum) => sum == bp.sum,
                    None => false,
                }
            }
        }
    }

    /// The verified header block of one gang copy.
    fn gang_header(&self, bp: &Bp, dva: &Dva) -> Result<Vec<u8>> {
        let top = self.top(dva.vdev)?;
        let verifier = [dva.vdev, dva.offset, bp.birth, 0];
        let plain = Dva {
            gang: false,
            ..*dva
        };
        for size in [512u64, 1u64 << top.ashift] {
            if let Ok(h) = self.read_dva_b(&plain, size, phys_birth(bp), &|b: &[u8]| {
                eck_verify(b, verifier) == Some(true)
            })
                && eck_verify(&h, verifier) == Some(true) {
                    return Ok(h);
                }
        }
        Err(corrupt("damaged gang block header"))
    }

    /// The child pointers of a gang block (one copy's header).
    pub fn gang_children(&self, bp: &Bp, dva: &Dva) -> Result<Vec<Bp>> {
        let h = self.gang_header(bp, dva)?;
        let be = eck_is_be(&h);
        Ok((0..(h.len() - 40) / BP_SIZE)
            .map(|i| Bp::decode(&h[i * BP_SIZE..], be))
            .filter(|c| !c.is_hole())
            .collect())
    }

    fn read_gang(&self, bp: &Bp, dva: &Dva, depth: usize) -> Result<Vec<u8>> {
        if depth > 8 {
            return Err(corrupt("gang blocks nested too deep"));
        }
        let mut data = Vec::with_capacity(bp.psize as usize);
        for child in self.gang_children(bp, dva)? {
            let part = self.read_physical(&child, depth + 1)?;
            data.extend_from_slice(&part);
            if data.len() as u64 > bp.psize {
                return Err(corrupt("gang block larger than its pointer"));
            }
        }
        if data.len() as u64 != bp.psize || !self.checksum_ok(bp, &data) {
            return Err(corrupt("gang block checksum mismatch"));
        }
        Ok(data)
    }

    /// The physical (still compressed) bytes of a block, verified.
    fn read_physical(&self, bp: &Bp, depth: usize) -> Result<Vec<u8>> {
        if bp.psize > MAX_BLOCK || bp.lsize > MAX_BLOCK {
            return Err(corrupt("block size out of range"));
        }
        let mut last = Err(corrupt("block pointer without a valid copy"));
        for dva in bp.dva.iter().filter(|d| d.asize != 0) {
            let r = if dva.gang {
                self.read_gang(bp, dva, depth)
            } else {
                self.read_dva_b(dva, bp.psize, phys_birth(bp), &|b: &[u8]| self.checksum_ok(bp, b))
            };
            match r {
                Ok(d) => return Ok(d),
                Err(e) => last = Err(e),
            }
        }
        last.map_err(|e| match e {
            FsError::Corrupt(m) => FsError::Corrupt(format!(
                "{m} (block of type {}, level {}, txg {})",
                bp.ty, bp.level, bp.birth
            )),
            other => other,
        })
    }

    /// Reads a block: verified, decompressed, `lsize` bytes long. Holes read
    /// as zeros.
    pub fn read_block(&self, bp: &Bp) -> Result<std::sync::Arc<Vec<u8>>> {
        self.read_block_k(bp, None)
    }

    /// Like `read_block`, with the key of the dataset the block belongs to
    /// (needed for the encrypted blocks of an encrypted dataset).
    pub fn read_block_k(
        &self,
        bp: &Bp,
        zkey: Option<&super::crypt::ZioKey>,
    ) -> Result<std::sync::Arc<Vec<u8>>> {
        let encrypted = super::crypt::needs_key(bp);
        if encrypted && zkey.is_none() {
            return Err(unsupported(
                "encrypted block: the dataset is locked (unlock it with its key)",
            ));
        }
        if (bp.embedded || bp.is_hole()) && bp.lsize > MAX_BLOCK {
            return Err(corrupt(format!("block of {} bytes", bp.lsize)));
        }
        if bp.embedded {
            if bp.etype == 2 {
                // BP_EMBEDDED_TYPE_REDACTED: the block was left out of a
                // redacted send; the kernel answers every read with EIO.
                return Err(FsError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "zfs: this block was redacted from the send stream it was received from (EIO)",
                )));
            }
            if bp.etype != 0 {
                return Err(unsupported(format!("embedded block of type {}", bp.etype)));
            }
            let payload = bp.embedded_payload();
            return Ok(std::sync::Arc::new(comp::decompress(
                bp.comp,
                &payload,
                bp.lsize as usize,
            )?));
        }
        if bp.is_hole() {
            return Ok(std::sync::Arc::new(vec![0u8; bp.lsize as usize]));
        }
        let key = (bp.dva[0].vdev, bp.dva[0].offset, bp.birth);
        if let Some(hit) = unpoisoned(&self.cache)
            .map
            .get(&key)
            && hit.len() as u64 == bp.lsize {
                return Ok(hit.clone());
            }
        let mut phys = self.read_physical(bp, 0)?;
        if let (true, Some(k)) = (encrypted, zkey) {
            phys = k.decrypt(bp, phys)?;
        } else if let (true, Some(k)) = (bp.crypt && bp.ty != super::dmu::ot::OBJSET && bp.level == 0, zkey) {
            // Unencrypted object types are only authenticated (their
            // physical bytes).
            k.check_authenticated(bp, &phys)?;
        }
        let data = std::sync::Arc::new(
            if bp.comp == comp::C_OFF
                || bp.comp == comp::C_INHERIT
                || bp.comp == comp::C_ON && bp.psize == bp.lsize
            {
                if (phys.len() as u64) < bp.lsize {
                    return Err(corrupt("an uncompressed block shorter than its size"));
                }
                phys
            } else {
                comp::decompress(bp.comp, &phys, bp.lsize as usize)?
            },
        );
        if let (true, Some(k)) = (bp.crypt && bp.level > 0, zkey) {
            // Indirect blocks keep a checksum of their children's MACs.
            k.check_authenticated(bp, &data)?;
        }
        let mut c = unpoisoned(&self.cache);
        c.put(key, data.clone());
        Ok(data)
    }

    /// Reads a block for a walk that only needs its block pointers
    /// (`TRAVERSE_NO_DECRYPT`): the dnode blocks of an encrypted dataset
    /// keep their block pointers in the clear (only the bonus buffers are
    /// enciphered), so they are read as they lie on the disk when there is
    /// no key. The result is not cached: it is not the plain text.
    pub fn read_block_clear(
        &self,
        bp: &Bp,
        zkey: Option<&super::crypt::ZioKey>,
    ) -> Result<std::sync::Arc<Vec<u8>>> {
        if zkey.is_some() || !super::crypt::needs_key(bp) {
            return self.read_block_k(bp, zkey);
        }
        if bp.ty != super::dmu::ot::DNODE || (bp.comp != comp::C_OFF && bp.comp != comp::C_EMPTY) {
            return Err(unsupported("encrypted block: the dataset is locked (unlock it with its key)"));
        }
        let phys = self.read_physical(bp, 0)?;
        if phys.len() as u64 != bp.lsize {
            return Err(corrupt("a dnode block of an encrypted dataset has an odd size"));
        }
        Ok(std::sync::Arc::new(phys))
    }

    /// Forgets cached blocks (after the writer reused space).
    pub fn clear_cache(&self) {
        unpoisoned(&self.cache).clear();
    }
}

/// Where a vdev read stands: the sector shift, the dRAID vdev around a
/// distributed spare (none elsewhere) and how deeply the vdevs nest.
#[derive(Clone, Copy)]
struct Rd<'a> {
    ashift: u32,
    ctx: Option<&'a DraidCtx<'a>>,
    depth: u32,
}

impl<'a> Rd<'a> {
    fn top(ashift: u32) -> Self {
        Rd { ashift, ctx: None, depth: 0 }
    }

    fn deeper(self) -> Self {
        Rd { depth: self.depth + 1, ..self }
    }
}

/// The dRAID vdev around a distributed spare being read.
pub struct DraidCtx<'a> {
    pub cfg: &'a rz::DraidCfg,
    pub kids: &'a [Vdev],
}

/// One column of a raidz row: device index, offset on it and size.
#[derive(Debug, Clone, Copy)]
pub struct RaidzCol {
    pub dev: u64,
    pub offset: u64,
    pub size: u64,
}

/// The raidz map of a block of `size` bytes at `offset` (bytes, multiple of
/// the sector): parity columns first, then data columns.
pub fn raidz_map(offset: u64, size: u64, ashift: u32, dcols: u64, nparity: u64) -> Vec<RaidzCol> {
    let b = offset >> ashift;
    let s = size >> ashift;
    let f = b % dcols;
    let o = (b / dcols) << ashift;
    let q = s / (dcols - nparity);
    let r = s - q * (dcols - nparity);
    let bc = if r == 0 { 0 } else { r + nparity };
    let acols = if q == 0 { bc } else { dcols };
    let mut cols = Vec::with_capacity(acols as usize);
    for c in 0..acols {
        let mut col = f + c;
        let mut coff = o;
        if col >= dcols {
            col -= dcols;
            coff += 1 << ashift;
        }
        let size = if c < bc {
            (q + 1) << ashift
        } else {
            q << ashift
        };
        cols.push(RaidzCol {
            dev: col,
            offset: coff,
            size,
        });
    }
    if raidz1_swaps(nparity, offset) && cols.len() >= 2 {
        // only the places change over; the rows' sizes stay where they are
        let (first, rest) = cols.split_at_mut(1);
        std::mem::swap(&mut first[0].dev, &mut rest[0].dev);
        std::mem::swap(&mut first[0].offset, &mut rest[0].offset);
    }
    cols
}

/// Every uberblock of the rings of all labels of all devices whose embedded
/// checksum is valid, in the order found (one per slot).
pub(crate) fn all_uberblocks(members: &[Member], tops: &[Option<TopVdev>]) -> Vec<Uberblock> {
    let mut found = Vec::new();
    let mut ring = vec![0u8; UB_RING as usize];
    for m in members {
        let id = m
            .label
            .list("vdev_tree")
            .and_then(|t| t.u64("id"))
            .unwrap_or(0);
        let ashift = tops
            .get(id as usize)
            .and_then(|t| t.as_ref())
            .map(|t| t.ashift)
            .unwrap_or(9);
        let ubs = 1usize << ub_shift(ashift);
        for l in 0..4 {
            let off = label_offset(m.psize, l) + UB_RING;
            if m.read(off, &mut ring).is_err() {
                continue;
            }
            for (i, slot) in ring.chunks_exact(ubs).enumerate() {
                let magic = le64(slot, 0);
                let be = if magic == UB_MAGIC {
                    false
                } else if magic.swap_bytes() == UB_MAGIC {
                    true
                } else {
                    continue;
                };
                let sl = off + (i * ubs) as u64;
                if eck_verify(slot, [sl, 0, 0, 0]) != Some(true) {
                    continue;
                }
                let ub = Uberblock {
                    be,
                    version: r64(slot, 8, be),
                    txg: r64(slot, 16, be),
                    guid_sum: r64(slot, 24, be),
                    timestamp: r64(slot, 32, be),
                    rootbp: Bp::decode(&slot[40..168], be),
                    checkpoint_txg: r64(slot, 200, be),
                    raw: slot.to_vec(),
                };
                found.push(ub);
            }
        }
    }
    found
}

/// Picks the best uberblock over all labels of all devices: the highest
/// txg (then timestamp) whose embedded checksum is valid.
fn best_uberblock(members: &[Member], tops: &[Option<TopVdev>]) -> Result<Uberblock> {
    let mut best: Option<Uberblock> = None;
    // the next transaction group of a number at the end of the range would wrap
    for u in all_uberblocks(members, tops).into_iter().filter(|u| u.txg < u64::MAX / 2) {
        if best.as_ref().is_none_or(|b| (u.txg, u.timestamp) > (b.txg, b.timestamp)) {
            best = Some(u);
        }
    }
    best.ok_or_else(|| FsError::BadImage("zfs: no valid uberblock".into()))
}

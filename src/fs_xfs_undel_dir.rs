//! Names that are still in directory blocks (the space of an unlinked entry
//! keeps its name, its inode number and its tag), in short-form directories
//! (the bytes after the live entries) and in logged copies of directory
//! blocks.

use crate::disk::lax::{be16, be32, be64};
use crate::fs_xfs::Sb;
use crate::fs_xfs::dir::{
    DIR2_BLOCK_MAGIC, DIR2_DATA_MAGIC, DIR3_BLOCK_MAGIC, DIR3_DATA_MAGIC, data_entsize, data_hdr, parse_sf,
};

/// Weights of a name: the more a leftover says, the higher.
pub(super) const W_SHORTFORM: u8 = 2;
pub(super) const W_UNUSED: u8 = 3;
pub(super) const W_OLD_BLOCK: u8 = 4;
pub(super) const W_LOGGED: u8 = 5;

/// One name found.
#[derive(Clone, Debug)]
pub(super) struct Entry {
    /// The inode number; only its low 32 bits when `full` is false (the high
    /// ones were overwritten by the free-space tag).
    pub ino: u64,
    pub full: bool,
    pub name: Vec<u8>,
    pub ftype: u8,
    /// The directory it was in (0 = not known).
    pub parent: u64,
    pub weight: u8,
    /// Where it is in its block (0 for short-form names).
    pub off: usize,
}

/// Whether a block starts like a directory data or single block.
pub(super) fn is_dir_block(sb: &Sb, b: &[u8]) -> bool {
    if b.len() < 4 {
        return false;
    }
    let m = be32(b, 0);
    if sb.crc() {
        m == DIR3_DATA_MAGIC || m == DIR3_BLOCK_MAGIC
    } else {
        m == DIR2_DATA_MAGIC || m == DIR2_BLOCK_MAGIC
    }
}

/// The directory a block of a V5 volume says it belongs to (0 when not
/// known).
pub(super) fn block_owner(sb: &Sb, b: &[u8]) -> u64 {
    if sb.crc() && is_dir_block(sb, b) && b.len() >= 48 {
        be64(b, 40)
    } else {
        0
    }
}

/// The entry that starts at `q` of `b`, `base` being the offset of `b` in its
/// block: (entry, size). The tag at its end must be its own offset.
fn entry_at(sb: &Sb, b: &[u8], base: usize, q: usize) -> Option<(Entry, usize)> {
    let nl = usize::from(*b.get(q + 8)?);
    if nl == 0 {
        return None;
    }
    let ftype = sb.has_ftype();
    let esz = data_entsize(nl, ftype);
    if q + esz > b.len() || usize::from(be16(b, q + esz - 2)) != base + q {
        return None;
    }
    let name = &b[q + 9..q + 9 + nl];
    if name.iter().any(|&c| c == 0 || c == b'/') || name == b"." || name == b".." {
        return None;
    }
    let ft = if ftype { b[q + 9 + nl] } else { 0 };
    if ftype && !(1..=7).contains(&ft) {
        return None;
    }
    let (ino, full) = if be16(b, q) == 0xFFFF {
        (u64::from(be32(b, q + 4)), false)
    } else {
        (be64(b, q), true)
    };
    if ino == 0 || (full && !sb.ino_valid(ino)) {
        return None;
    }
    Some((
        Entry {
            ino,
            full,
            name: name.to_vec(),
            ftype: ft,
            parent: 0,
            weight: 0,
            off: base + q,
        },
        esz,
    ))
}

/// Every entry that looks whole in `b` (a block, or a logged piece of one
/// that starts at `base`).
pub(super) fn scan_buf(sb: &Sb, b: &[u8], base: usize, parent: u64, weight: u8, out: &mut Vec<Entry>) {
    let mut q = data_hdr(sb.crc()).saturating_sub(base).next_multiple_of(8);
    while q + 12 <= b.len() {
        match entry_at(sb, b, base, q) {
            Some((mut e, esz)) => {
                e.parent = parent;
                e.weight = weight;
                out.push(e);
                q += esz;
            }
            None => q += 8,
        }
    }
}

/// The unused regions of a data or single block, from its structure. `None`
/// when the structure cannot be followed.
fn free_regions(sb: &Sb, b: &[u8]) -> Option<Vec<(usize, usize)>> {
    let hdr = data_hdr(sb.crc());
    let m = be32(b, 0);
    let end = if m == DIR3_BLOCK_MAGIC || m == DIR2_BLOCK_MAGIC {
        let count = be32(b, b.len().checked_sub(8)?) as usize;
        b.len().checked_sub(8usize.checked_add(count.checked_mul(8)?)?).filter(|&e| e >= hdr)?
    } else {
        b.len()
    };
    let ftype = sb.has_ftype();
    let mut out = Vec::new();
    let mut at = hdr;
    while at < end {
        if at + 4 > end {
            return None;
        }
        if be16(b, at) == 0xFFFF {
            let len = usize::from(be16(b, at + 2));
            if len < 8 || len % 8 != 0 || at + len > end {
                return None;
            }
            out.push((at, at + len));
            at += len;
        } else {
            let nl = usize::from(*b.get(at + 8)?);
            let sz = data_entsize(nl, ftype);
            if nl == 0 || at + sz > end {
                return None;
            }
            at += sz;
        }
    }
    Some(out)
}

/// The names in one directory block. `live` says the block belongs to a
/// directory that exists: only its unused space is searched (the entries in
/// use name living files). A block that belongs to nobody now is searched
/// whole, its entries in use being names the directory had when it was freed.
pub(super) fn scan_block(sb: &Sb, b: &[u8], parent_hint: u64, live: bool, out: &mut Vec<Entry>) {
    if !is_dir_block(sb, b) {
        return;
    }
    let owner = block_owner(sb, b);
    let parent = if owner != 0 { owner } else { parent_hint };
    let mut found = Vec::new();
    scan_buf(sb, b, 0, parent, W_UNUSED, &mut found);
    let regions = free_regions(sb, b);
    for mut e in found {
        let in_free = regions
            .as_ref()
            .is_none_or(|r| r.iter().any(|&(s, t)| e.off >= s && e.off < t));
        if in_free {
            out.push(e);
        } else if !live {
            e.weight = W_OLD_BLOCK;
            out.push(e);
        }
    }
}

/// Names in the bytes of a short-form directory fork that the live entries do
/// not use (from `from`): `want` says which inode numbers matter. `parent` is
/// the directory, `wide` whether its numbers are 8 bytes (the header says).
pub(super) fn scan_shortform(
    sb: &Sb,
    fork: &[u8],
    from: usize,
    parent: u64,
    want: &dyn Fn(u64) -> bool,
    out: &mut Vec<Entry>,
) {
    let ftype = sb.has_ftype();
    let isz = if fork.get(1) == Some(&1) { 8 } else { 4 };
    // The first entry of the equivalent block: header, "." and "..".
    let first = (if sb.crc() { 64 } else { 16 }) + 2 * data_entsize(1, ftype);
    for q in from.max(2 + isz)..fork.len() {
        let nl = usize::from(fork[q]);
        let tail = 3 + nl + usize::from(ftype);
        if nl == 0 || q + tail + isz > fork.len() {
            continue;
        }
        let off = usize::from(be16(fork, q + 1));
        if off < first || off % 8 != 0 {
            continue;
        }
        let ino = if isz == 4 {
            u64::from(be32(fork, q + tail))
        } else {
            be64(fork, q + tail)
        };
        let ft = if ftype { fork[q + 3 + nl] } else { 0 };
        let name = &fork[q + 3..q + 3 + nl];
        if ino == 0
            || !sb.ino_valid(ino)
            || !want(ino)
            || (ftype && !(1..=7).contains(&ft))
            || name.iter().any(|&c| c == 0 || c == b'/')
        {
            continue;
        }
        out.push(Entry {
            ino,
            full: true,
            name: name.to_vec(),
            ftype: ft,
            parent,
            weight: W_SHORTFORM,
            off: 0,
        });
    }
}

/// The names a short-form directory inode lists (every one was live in it).
pub(super) fn shortform_names(sb: &Sb, i: &crate::fs_xfs::inode::Inode, weight: u8) -> Vec<Entry> {
    let size = (i.size() as usize).min(i.dfork().len());
    match parse_sf(&i.dfork()[..size], sb.has_ftype(), size as u64) {
        Ok(sf) => sf
            .ents
            .into_iter()
            .map(|e| Entry {
                ino: e.ino,
                full: true,
                name: e.name,
                ftype: e.ftype,
                parent: i.ino,
                weight,
                off: 0,
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

//! Read-only walks of the per-AG B-trees for the deleted file search: the
//! free-space tree (what is free now), the reverse-mapping tree (who owns
//! what), the reference-count tree (what is shared) and the inode tree.
//! Block numbers are filesystem block numbers (`agno << agblklog | agbno`).

use crate::disk::lax::{be16, be32, be64};
use crate::fs_core::{FsError, Result};
use crate::fs_xfs::Vol;
use crate::fs_xfs::alloc::{
    AGF_BNO_LEVEL, AGF_BNO_ROOT, AGF_REFC_LEVEL, AGF_REFC_ROOT, AGF_RMAP_LEVEL, AGF_RMAP_ROOT, AGI_LEVEL, AGI_ROOT,
};
use crate::fs_xfs::btree::{Block, Tree};
use crate::undel_xf::touches;

/// Most records any one of these walks keeps.
const MAX_RECORDS: usize = 1 << 25;

/// The AG header sector (`agf`, `agi`) after its magic and number check.
fn header(vol: &Vol, agno: u32, agi: bool) -> Result<Vec<u8>> {
    let off = if agi { vol.agi_off(agno) } else { vol.agf_off(agno) };
    let b = vol.read_vec(off, 512)?;
    let want = if agi { 0x5841_4749 } else { 0x5841_4746 };
    if be32(&b, 0) != want || be32(&b, 8) != agno {
        return Err(FsError::Corrupt(format!("AG {agno}: bad header")));
    }
    Ok(b)
}

/// Calls `f` with every record of the tree rooted at block `root` of AG
/// `agno` (`levels` high), in key order; `f` answers `false` to stop.
fn walk(
    vol: &Vol,
    agno: u32,
    tree: Tree,
    root: u32,
    levels: u32,
    f: &mut dyn FnMut(&[u8]) -> bool,
) -> Result<()> {
    if root == 0 || root == 0xFFFF_FFFF || levels == 0 || levels > 10 {
        return Ok(());
    }
    let crc = vol.sb.crc();
    let bs = vol.sb.bs();
    let ag_len = vol.sb.ag_len(agno);
    // a block reached twice is damage: without this a few blocks that point at
    // one another would be read over and over
    let mut seen = std::collections::HashSet::new();
    let mut todo: Vec<(u32, u32)> = vec![(root, levels - 1)];
    let bad = || FsError::Corrupt(format!("{tree:?} tree of AG {agno}: bad block"));
    while let Some((blk, level)) = todo.pop() {
        if blk == 0 || blk >= ag_len || !seen.insert(blk) {
            return Err(bad());
        }
        let b = vol.read_vec(vol.sb.agb_byte(agno, blk), bs)?;
        let block = Block::parse(&b, tree, agno, crc).map_err(|_| bad())?;
        if u32::from(block.level) != level {
            return Err(bad());
        }
        if level == 0 {
            for r in block.items {
                if !f(r) {
                    return Ok(());
                }
            }
        } else {
            todo.extend(block.ptrs.iter().rev().map(|&p| (p, level - 1)));
        }
    }
    Ok(())
}

/// Every free extent of the volume as sorted, joined `(from, to)` block ranges.
pub(super) fn free_extents(vol: &Vol) -> Result<Vec<(u64, u64)>> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for agno in 0..vol.sb.agcount {
        let h = header(vol, agno, false)?;
        let mut full = false;
        walk(vol, agno, Tree::Bno, be32(&h, AGF_BNO_ROOT), be32(&h, AGF_BNO_LEVEL), &mut |r| {
            let s = vol.sb.agb_to_fsb(agno, be32(r, 0));
            let len = u64::from(be32(r, 4));
            if len > 0 {
                out.push((s, s + len));
            }
            full = out.len() > MAX_RECORDS;
            !full
        })?;
        if full {
            return Err(FsError::Unsupported("too many free extents".into()));
        }
    }
    Ok(crate::undel_xf::merged(out))
}

/// The reverse mappings that touch `want` (sorted, joined ranges): `(from,
/// to, owner)`.
pub(super) fn rmap_hits(vol: &Vol, want: &[(u64, u64)]) -> Result<Vec<(u64, u64, u64)>> {
    let mut out = Vec::new();
    for agno in 0..vol.sb.agcount {
        let h = header(vol, agno, false)?;
        walk(vol, agno, Tree::Rmap, be32(&h, AGF_RMAP_ROOT), be32(&h, AGF_RMAP_LEVEL), &mut |r| {
            let s = vol.sb.agb_to_fsb(agno, be32(r, 0));
            let e = s + u64::from(be32(r, 4));
            if touches(want, s, e) && out.len() < MAX_RECORDS {
                out.push((s, e, be64(r, 8)));
            }
            true
        })?;
    }
    Ok(out)
}

/// The shared ranges (reference count 2 or more, not copy-on-write staging)
/// that touch `want`.
pub(super) fn shared_hits(vol: &Vol, want: &[(u64, u64)]) -> Result<Vec<(u64, u64)>> {
    let mut out = Vec::new();
    if !vol.sb.has_reflink() {
        return Ok(out);
    }
    for agno in 0..vol.sb.agcount {
        let h = header(vol, agno, false)?;
        walk(vol, agno, Tree::Refc, be32(&h, AGF_REFC_ROOT), be32(&h, AGF_REFC_LEVEL), &mut |r| {
            let (sb, cnt) = (be32(r, 0), be32(r, 8));
            if sb & 0x8000_0000 == 0 && cnt & 0x8000_0000 == 0 && cnt >= 2 {
                let s = vol.sb.agb_to_fsb(agno, sb);
                let e = s + u64::from(be32(r, 4));
                if touches(want, s, e) && out.len() < MAX_RECORDS {
                    out.push((s, e));
                }
            }
            true
        })?;
    }
    Ok(crate::undel_xf::merged(out))
}

/// One record of the inode tree: where the chunk starts, which inodes are
/// free, which are holes (sparse chunks).
#[derive(Clone, Copy, Debug)]
pub(super) struct Chunk {
    pub agno: u32,
    pub start: u32,
    pub free: u64,
    pub holes: u64,
}

/// Every inode chunk of the volume, and the unlinked-list heads of each AG.
pub(super) fn inode_chunks(vol: &Vol, agno: u32, out: &mut Vec<Chunk>) -> Result<Vec<u32>> {
    let h = header(vol, agno, true)?;
    let sparse = vol.sb.has_sparse();
    walk(vol, agno, Tree::Ino, be32(&h, AGI_ROOT), be32(&h, AGI_LEVEL), &mut |r| {
        let mut holes = 0u64;
        if sparse {
            let m = be16(r, 4);
            for i in 0..16 {
                if m & (1 << i) != 0 {
                    holes |= 0xF << (i * 4);
                }
            }
        }
        out.push(Chunk {
            agno,
            start: be32(r, 0),
            free: be64(r, 8),
            holes,
        });
        out.len() < MAX_RECORDS
    })?;
    Ok((0..64).map(|i| be32(&h, 40 + i * 4)).filter(|&a| a != 0xFFFF_FFFF).collect())
}

/// Claims on blocks `(from, to, owner)`, searchable by range.
#[derive(Default)]
pub(super) struct Hits {
    v: Vec<(u64, u64, u64)>,
    maxend: Vec<u64>,
}

impl Hits {
    pub fn new(mut v: Vec<(u64, u64, u64)>) -> Hits {
        v.sort_unstable();
        let mut m = 0u64;
        let maxend = v
            .iter()
            .map(|x| {
                m = m.max(x.1);
                m
            })
            .collect();
        Hits { v, maxend }
    }

    /// The claims that touch `[s, e)`.
    pub fn over(&self, s: u64, e: u64) -> impl Iterator<Item = &(u64, u64, u64)> {
        let from = self.maxend.partition_point(|&m| m <= s);
        self.v[from..].iter().take_while(move |x| x.0 < e).filter(move |x| x.1 > s)
    }
}

//! The data of one deleted inode: its address slots and the nodes below it,
//! found by node id and owner, and which of its blocks are still intact.

use crate::disk::lax::le32;
use super::scan::{Found, Owner, Sit, Ssa};
use super::*;
use crate::undel_xf::{clip, touches};

/// Most node blocks followed for one file.
const MAX_NODE_VISITS: u64 = 1 << 21;

/// What is known of the blocks in use and of their owners.
pub(super) struct Ctx<'a> {
    pub g: &'a Geo,
    pub sit: &'a Sit,
    pub ssa: &'a Ssa<'a>,
    pub found: &'a Found,
    pub vol: &'a Vol,
}

/// Whether a data block still holds what the file wrote.
enum Verdict {
    Good,
    Lost,
    /// Nothing contradicts it, but the summary cannot confirm it.
    Unknown,
}

/// The result for one inode.
#[derive(Default)]
pub(super) struct Tree {
    pub runs: Vec<Run>,
    pub clusters: Vec<Cluster>,
    pub inline: Option<Vec<u8>>,
    /// Node blocks found below the inode (xattr node included).
    pub nodes: u64,
    /// Data addresses the nodes hold (intact or not).
    pub addrs: u64,
    /// Some blocks could not be confirmed by their summary.
    pub unknown: bool,
    /// Two different copies of a node had the same newest version.
    pub ambiguous: bool,
    /// A node below the inode was not found.
    pub incomplete: bool,
}

impl Tree {
    /// (blocks of content, blocks of those that cannot be read).
    pub fn tally(&self) -> (u64, u64) {
        let runs = self.runs.iter().fold((0, 0), |(t, l), r| (t + r.len, l + if r.lost { r.len } else { 0 }));
        self.clusters.iter().fold(runs, |(t, l), c| {
            let n = c.blocks.len() as u64;
            (t + n, l + if c.lost { n } else { 0 })
        })
    }
}

/// Reads the nodes of a file through the NAT (the volume as it is), or from
/// the copies the sweep found.
pub(super) struct Source<'a> {
    pub ctx: &'a Ctx<'a>,
    /// The inode is live (an orphan): its nodes are where the NAT says.
    pub owned: bool,
}

impl Source<'_> {
    /// Node `nid` of inode `ino`: the block, and whether the newest copies
    /// disagree.
    fn fetch(&self, nid: u32, ino: u32) -> Option<(Vec<u8>, bool)> {
        let vol = self.ctx.vol;
        let f = self.ctx.g.footer();
        if self.owned {
            let b = vol.read_node(nid).ok()?;
            return (le32(&b, f + 4) == ino).then_some((b, false));
        }
        let copies: Vec<_> = self.ctx.found.nodes.get(&nid)?.iter().filter(|c| c.ino == ino).collect();
        let best = copies.iter().max_by_key(|c| (c.ver, c.blk))?;
        let b = vol.read_block(best.blk).ok()?;
        if le32(&b, f) != nid || le32(&b, f + 4) != ino {
            return None;
        }
        let mut clash = false;
        for c in copies.iter().filter(|c| c.ver == best.ver && c.blk != best.blk) {
            clash |= vol.read_block(c.blk).ok().is_none_or(|o| o[..f] != b[..f]);
        }
        Some((b, clash))
    }

    fn verdict(&self, addr: u32, nid: u32, slot: usize) -> Verdict {
        let g = self.ctx.g;
        if !g.in_main(addr) || self.ctx.sit.valid(g, addr) != self.owned {
            return Verdict::Lost;
        }
        match self.ctx.ssa.owner(addr) {
            Some(Owner::Is(n, v, s)) if n == nid && usize::from(s) == slot => {
                // Removing a node counts up its version in the NAT; blocks
                // written for the node carry the version it had before.
                let freed = self.ctx.vol.nat_committed(nid).ok().filter(|e| e.blk == NULL_ADDR);
                match freed {
                    Some(e) if !self.owned && v != e.version.wrapping_sub(1) => Verdict::Lost,
                    _ => Verdict::Good,
                }
            }
            Some(Owner::Is(..)) => Verdict::Lost,
            _ => Verdict::Unknown,
        }
    }
}

struct Walk<'a> {
    src: &'a Source<'a>,
    inode: &'a Inode,
    nblocks: u64,
    visits: u64,
    /// Addresses checked so far: a file cannot hold more of them than the
    /// volume has blocks.
    judged: u64,
    t: Tree,
}

/// Reads the whole address tree of `inode`.
pub(super) fn resolve(src: &Source, inode: &Inode) -> Tree {
    let g = src.ctx.g;
    let mut w = Walk {
        src,
        inode,
        nblocks: inode.size.div_ceil(g.bs as u64),
        visits: 0,
        judged: 0,
        t: Tree::default(),
    };
    if inode.inline & INLINE_DATA != 0 {
        let (a, b) = inode.inline_span(g);
        let n = (inode.size as usize).min(b - a);
        w.t.inline = Some(inode.raw[a..a + n].to_vec());
        return w.t;
    }
    let api = inode.addrs_per_inode(g);
    let apb = inode.addrs_per_block(g) as u64;
    let npb = g.nids_per_block() as u64;
    let own: Vec<u32> = (0..api).map(|i| inode.addr(i)).collect();
    w.leaf(inode.ino, 0, &own);
    let first = api as u64;
    let bases = [
        first,
        first + apb,
        first + 2 * apb,
        first + 2 * apb + apb * npb,
        first + 2 * apb + 2 * apb * npb,
    ];
    for (k, base) in bases.into_iter().enumerate() {
        let level = [1, 1, 2, 2, 3][k];
        w.descend(inode.i_nid(g, k), level, base);
    }
    if inode.xattr_nid != 0 {
        match src.fetch(inode.xattr_nid, inode.ino) {
            Some(_) => w.t.nodes += 1,
            None => w.t.incomplete = true,
        }
    }
    w.t
}

impl Walk<'_> {
    /// File blocks one node of `level` maps.
    fn span(&self, level: u32) -> u64 {
        let g = self.src.ctx.g;
        self.inode.addrs_per_block(g) as u64 * (g.nids_per_block() as u64).saturating_pow(level - 1)
    }

    fn descend(&mut self, nid: u32, level: u32, base: u64) {
        if nid == 0 || base >= self.nblocks {
            return;
        }
        if self.visits >= MAX_NODE_VISITS || self.judged > self.src.ctx.g.block_count {
            self.t.incomplete = true;
            return;
        }
        self.visits += 1;
        let g = self.src.ctx.g;
        let Some((b, clash)) = self.src.fetch(nid, self.inode.ino) else {
            let len = self.span(level).min(self.nblocks - base);
            self.t.runs.push(Run { fofs: base, addr: 0, len, lost: true });
            self.t.incomplete = true;
            return;
        };
        self.t.nodes += 1;
        self.t.ambiguous |= clash;
        if level == 1 {
            let n = self.inode.addrs_per_block(g);
            let v: Vec<u32> = (0..n).map(|i| le32(&b, 4 * i)).collect();
            self.leaf(nid, base, &v);
        } else {
            let sub = self.span(level - 1);
            for k in 0..g.nids_per_block() {
                self.descend(le32(&b, 4 * k), level - 1, base + k as u64 * sub);
            }
        }
    }

    /// The addresses of one inode or direct node, from file block `base`.
    fn leaf(&mut self, nid: u32, base: u64, addrs: &[u32]) {
        let cl = self.inode.cluster_log;
        let cs = cl.map_or(1, |l| 1usize << l);
        for (c, chunk) in addrs.chunks(cs).enumerate() {
            let fofs = base + (c * cs) as u64;
            if fofs >= self.nblocks {
                break;
            }
            if cl.is_some() && chunk[0] == COMPRESS_ADDR {
                let blocks: Vec<u32> = chunk[1..].iter().copied().take_while(|&a| a != NULL_ADDR && a != NEW_ADDR).collect();
                let mut lost = false;
                for (i, &a) in blocks.iter().enumerate() {
                    lost |= self.judge(a, nid, c * cs + 1 + i);
                }
                self.t.addrs += blocks.len() as u64;
                self.t.clusters.push(Cluster { fofs, blocks, lost });
                continue;
            }
            for (i, &a) in chunk.iter().enumerate() {
                let f = fofs + i as u64;
                if f >= self.nblocks {
                    break;
                }
                if a == NULL_ADDR || a == COMPRESS_ADDR {
                    continue;
                }
                // Reserved blocks count in the inode's block count, hold nothing.
                self.t.addrs += 1;
                if a == NEW_ADDR {
                    continue;
                }
                let lost = self.judge(a, nid, c * cs + i);
                self.push(f, a, lost);
            }
        }
    }

    /// Whether the block is lost (and notes what could not be confirmed).
    fn judge(&mut self, a: u32, nid: u32, slot: usize) -> bool {
        self.judged += 1;
        match self.src.verdict(a, nid, slot) {
            Verdict::Good => false,
            Verdict::Lost => true,
            Verdict::Unknown => {
                self.t.unknown = true;
                false
            }
        }
    }

    fn push(&mut self, fofs: u64, addr: u32, lost: bool) {
        if let Some(r) = self.t.runs.last_mut()
            && r.lost == lost
            && r.addr != 0
            && r.fofs + r.len == fofs
            && u64::from(r.addr) + r.len == u64::from(addr)
        {
            r.len += 1;
            return;
        }
        self.t.runs.push(Run { fofs, addr, len: 1, lost });
    }
}

/// Marks the blocks in `lost` (sorted, joined ranges of addresses) as lost.
pub(super) fn apply_lost(t: &mut Tree, lost: &[(u64, u64)]) {
    if lost.is_empty() {
        return;
    }
    let mut runs = Vec::with_capacity(t.runs.len());
    for r in t.runs.drain(..) {
        if r.lost || r.addr == 0 || !touches(lost, u64::from(r.addr), u64::from(r.addr) + r.len) {
            runs.push(r);
            continue;
        }
        let (s, e) = (u64::from(r.addr), u64::from(r.addr) + r.len);
        let mut at = s;
        for (ls, le) in clip(lost, s, e).into_iter().chain(std::iter::once((e, e))) {
            if ls > at {
                runs.push(Run { fofs: r.fofs + (at - s), addr: at as u32, len: ls - at, lost: false });
            }
            if le > ls {
                runs.push(Run { fofs: r.fofs + (ls - s), addr: ls as u32, len: le - ls, lost: true });
            }
            at = le.max(at);
        }
    }
    t.runs = runs;
    for c in &mut t.clusters {
        if !c.lost && c.blocks.iter().any(|&b| touches(lost, u64::from(b), u64::from(b) + 1)) {
            c.lost = true;
        }
    }
}

/// The address ranges the intact blocks of a tree claim, for the rule that
/// settles two files claiming one block.
pub(super) fn claims(t: &Tree, who: usize, out: &mut Vec<(u64, u64, usize)>) {
    for r in t.runs.iter().filter(|r| !r.lost) {
        out.push((u64::from(r.addr), u64::from(r.addr) + r.len, who));
    }
    for c in t.clusters.iter().filter(|c| !c.lost) {
        out.extend(c.blocks.iter().map(|&b| (u64::from(b), u64::from(b) + 1, who)));
    }
}

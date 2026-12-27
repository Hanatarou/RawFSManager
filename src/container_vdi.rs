//! VDI images (VirtualBox): dynamic ("normal"), fixed and differencing
//! disks, read and written.
//!
//! The file is a text pre-header, the header (version 1.1; 1.0 and the old
//! version 0 layout are read too), the block map (one `u32` per block) and
//! the blocks. A new block goes to the end of the data, then the count of
//! allocated blocks in the header is raised and last the map entry is
//! written, so a cut leaves at worst a block nobody points to. The count is
//! redundant with the map: when a cut left them apart the next open for
//! writing puts it right.

pub(super) use crate::disk::lax::{le32, le64};
use super::imgio::read_table;
use super::imgio::{DepthGuard, pieces};
use crate::sync_util::unpoisoned;
use super::vhd::{
    bad, ctx, open_file, parent_missing, read_exact_at, read_parent_or_zero,
    set_len, write_all_at,
};
use super::{Container, Probe, any_overlap};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(super) const PROBE: Probe = Probe {
    name: "VDI",
    extensions: &["vdi"],
    writable: true,
    open,
};

const NAME: &str = "VDI";
const SIGNATURE: u32 = 0xBEDA_107F;
const FREE: u32 = 0xFFFF_FFFF;
const ZERO: u32 = 0xFFFF_FFFE;
const NORMAL: u32 = 1;
const FIXED: u32 = 2;
const DIFFERENCING: u32 = 4;
const MAX_BLOCK: u64 = 64 << 20;
const MAX_EXTRA: u64 = 1 << 20;
/// Files looked at when the parent of a differencing image is searched.
const SEARCH_LIMIT: usize = 2048;

struct Header {
    kind: u32,
    off_blocks: u64,
    off_data: u64,
    disk_size: u64,
    block_size: u64,
    block_extra: u64,
    blocks: u64,
    allocated: u32,
    /// Where `allocated` sits in the file.
    allocated_at: u64,
    create: [u8; 16],
    linkage: [u8; 16],
}

fn id_at(b: &[u8], o: usize) -> [u8; 16] {
    let mut id = [0u8; 16];
    if let Some(s) = b.get(o..o + 16) {
        id.copy_from_slice(s);
    }
    id
}

/// The header in the first 512 bytes of `b`; `Ok(None)` when the signature
/// is not VDI's.
fn parse_header(b: &[u8; 512]) -> io::Result<Option<Header>> {
    if le32(b, 64) != SIGNATURE {
        return Ok(None);
    }
    let version = le32(b, 68);
    let h = match version >> 16 {
        1 => {
            // Version 1.x: the header says how long it is.
            let len = u64::from(le32(b, 72));
            if !(384..=440).contains(&len) {
                return Err(bad(NAME, "unsupported header size"));
            }
            Header {
                kind: le32(b, 76),
                off_blocks: u64::from(le32(b, 340)),
                off_data: u64::from(le32(b, 344)),
                disk_size: le64(b, 368),
                block_size: u64::from(le32(b, 376)),
                block_extra: u64::from(le32(b, 380)),
                blocks: u64::from(le32(b, 384)),
                allocated: le32(b, 388),
                allocated_at: 388,
                create: id_at(b, 392),
                linkage: id_at(b, 424),
            }
        }
        0 => {
            let blocks = u64::from(le32(b, 364));
            Header {
                kind: le32(b, 72),
                off_blocks: 512,
                off_data: (512 + blocks * 4).div_ceil(512) * 512,
                disk_size: le64(b, 352),
                block_size: u64::from(le32(b, 360)),
                block_extra: 0,
                blocks,
                allocated: le32(b, 368),
                allocated_at: 368,
                create: id_at(b, 372),
                linkage: id_at(b, 404),
            }
        }
        _ => return Err(bad(NAME, "unsupported version")),
    };
    Ok(Some(h))
}

struct State {
    map: Vec<u32>,
    /// Blocks with data; the next block goes to this index.
    used: u32,
}

struct Vdi {
    file: File,
    writable: bool,
    kind: u32,
    size: u64,
    block_size: u64,
    stride: u64,
    off_blocks: u64,
    off_data: u64,
    blocks: u64,
    allocated_at: u64,
    /// Whether the block indexes are 0..used without gaps (so a new block
    /// can take the index `used`).
    dense: bool,
    parent: Option<Box<Vdi>>,
    state: Mutex<State>,
}

fn open(path: &Path, write: bool) -> io::Result<Option<Box<dyn Container>>> {
    Ok(Vdi::open_path(path, write)?.map(|v| Box::new(v) as Box<dyn Container>))
}

impl Vdi {
    fn open_path(path: &Path, write: bool) -> io::Result<Option<Vdi>> {
        let file = open_file(path, false)?;
        let len = file.metadata()?.len();
        let mut b = [0u8; 512];
        if len < 512 || read_exact_at(&file, 0, &mut b).is_err() {
            return Ok(None);
        }
        let Some(h) = parse_header(&b)? else {
            return Ok(None);
        };
        if !matches!(h.kind, NORMAL | FIXED | DIFFERENCING) {
            return Err(bad(NAME, "unsupported image type (undo images are not supported)"));
        }
        if h.disk_size == 0 {
            return Err(bad(NAME, "the disk size is zero"));
        }
        if h.block_size == 0
            || h.block_size % 512 != 0
            || h.block_size > MAX_BLOCK
            || h.block_extra > MAX_EXTRA
        {
            return Err(bad(NAME, "invalid block size"));
        }
        let stride = h.block_size + h.block_extra;
        let needed = h.disk_size.div_ceil(h.block_size);
        if needed > h.blocks || h.blocks >= u64::from(ZERO) {
            return Err(bad(NAME, "the block map is smaller than the disk"));
        }
        let map_end = h.off_blocks.saturating_add(needed * 4);
        let table_end = h.off_blocks.saturating_add(h.blocks * 4);
        if h.off_blocks < 512 || map_end > len || h.off_data < table_end || h.off_data > len {
            return Err(bad(NAME, "the block map or the data lies outside the file"));
        }
        // more blocks in use than the file has room for must share one
        let room = (len - h.off_data) / stride;
        let mut seen: Vec<u32> = Vec::new();
        let map = read_table(
            NAME,
            needed,
            4,
            |at, buf| read_exact_at(&file, h.off_blocks + at, buf).map_err(ctx(NAME)),
            |c| {
                let e = le32(c, 0);
                if e < ZERO {
                    if seen.len() as u64 >= room {
                        return Err(bad(NAME, "a block lies outside the file"));
                    }
                    seen.try_reserve(1).map_err(|_| bad(NAME, "the block map is too large for the memory there is"))?;
                    seen.push(e);
                }
                Ok(e)
            },
        )?;
        if any_overlap(&mut seen, |e| (u64::from(e), 1)) {
            return Err(bad(NAME, "two map entries share a block"));
        }
        if let Some(&top) = seen.last() {
            let stop = h.off_data.saturating_add((u64::from(top) + 1) * stride);
            if u64::from(top) >= h.blocks || stop > len {
                return Err(bad(NAME, "a block lies outside the file"));
            }
        }
        let used = seen.len() as u32;
        let dense = seen.last().is_none_or(|&t| t + 1 == used);
        if u64::from(h.allocated) > h.blocks {
            return Err(bad(NAME, "the count of allocated blocks is out of range"));
        }
        let parent = if h.kind == DIFFERENCING {
            Some(Box::new(Self::open_parent(path, &h)?))
        } else {
            None
        };
        let me = Vdi {
            file: if write { open_file(path, true)? } else { file },
            writable: write,
            kind: h.kind,
            size: h.disk_size,
            block_size: h.block_size,
            stride,
            off_blocks: h.off_blocks,
            off_data: h.off_data,
            blocks: h.blocks,
            allocated_at: h.allocated_at,
            dense,
            parent,
            state: Mutex::new(State { map, used }),
        };
        if write && dense && h.allocated != used {
            // A cut between the count and the map entry: the map is right.
            write_all_at(&me.file, h.allocated_at, &used.to_le_bytes()).map_err(ctx(NAME))?;
            me.file.sync_data().map_err(ctx(NAME))?;
        }
        Ok(Some(me))
    }

    /// The image whose creation UUID the header names as its link, found
    /// next to the child (its folder, the folder above and their
    /// `Snapshots` folders).
    fn open_parent(path: &Path, h: &Header) -> io::Result<Vdi> {
        let Some(_level) = DepthGuard::enter() else {
            return Err(bad(NAME, "the chain of parent images is too long"));
        };
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
        let up = dir.join("..");
        let places: [PathBuf; 4] = [
            dir.to_path_buf(),
            up.clone(),
            dir.join("Snapshots"),
            up.join("Snapshots"),
        ];
        let mut looked = 0usize;
        for place in &places {
            let Ok(entries) = std::fs::read_dir(place) else {
                continue;
            };
            for e in entries.flatten() {
                let p = e.path();
                let is_vdi = p
                    .extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case("vdi"));
                if !is_vdi || !p.is_file() {
                    continue;
                }
                looked += 1;
                if looked > SEARCH_LIMIT {
                    return Err(parent_missing(NAME));
                }
                if Self::creation_id(&p).is_some_and(|id| id == h.linkage) {
                    return Self::open_path(&p, false)?
                        .ok_or_else(|| bad(NAME, "the parent image is not a VDI"));
                }
            }
        }
        Err(parent_missing(NAME))
    }

    /// The creation UUID of the VDI at `p` (only the header is read).
    fn creation_id(p: &Path) -> Option<[u8; 16]> {
        let f = File::open(p).ok()?;
        let mut b = [0u8; 512];
        read_exact_at(&f, 0, &mut b).ok()?;
        Some(parse_header(&b).ok()??.create)
    }

    fn read_locked(&self, st: &State, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        for p in pieces(offset, buf.len(), self.block_size) {
            let chunk = &mut buf[p.range];
            match st.map[p.index as usize] {
                FREE => read_parent_or_zero(
                    self.parent.as_deref().map(|p| p as &dyn Container),
                    p.pos,
                    chunk,
                )?,
                ZERO => chunk.fill(0),
                idx => read_exact_at(&self.file, self.block_at(idx) + p.within, chunk)
                    .map_err(ctx(NAME))?,
            }
        }
        Ok(())
    }

    fn block_at(&self, idx: u32) -> u64 {
        self.off_data + u64::from(idx) * self.stride
    }

    /// Writes `chunk` at `boff` of `block`, taking a new block when it has
    /// none: data first, then the count in the header, then the map entry.
    fn write_block(&self, st: &mut State, block: usize, boff: u64, chunk: &[u8]) -> io::Result<()> {
        let e = st.map[block];
        if e < ZERO {
            return write_all_at(&self.file, self.block_at(e) + boff, chunk).map_err(ctx(NAME));
        }
        if !self.dense {
            return Err(bad(
                NAME,
                "the block map has gaps; a new block cannot be placed safely",
            ));
        }
        let idx = st.used;
        if u64::from(idx) >= self.blocks {
            return Err(bad(NAME, "the block map has no free slot left"));
        }
        let at = self.block_at(idx);
        // Whatever lies past the last block (the block of a cut) goes: the
        // new block starts as zeros.
        set_len(&self.file, at).map_err(ctx(NAME))?;
        set_len(&self.file, at + self.stride).map_err(ctx(NAME))?;
        match (&self.parent, e) {
            (Some(_), FREE) => {
                // The new block starts as the parent's data.
                let mut data = vec![0u8; self.block_size as usize];
                read_parent_or_zero(
                    self.parent.as_deref().map(|p| p as &dyn Container),
                    block as u64 * self.block_size,
                    &mut data,
                )?;
                data[boff as usize..boff as usize + chunk.len()].copy_from_slice(chunk);
                write_all_at(&self.file, at, &data).map_err(ctx(NAME))?;
            }
            _ => write_all_at(&self.file, at + boff, chunk).map_err(ctx(NAME))?,
        }
        self.file.sync_data().map_err(ctx(NAME))?;
        write_all_at(&self.file, self.allocated_at, &(idx + 1).to_le_bytes())
            .map_err(ctx(NAME))?;
        write_all_at(
            &self.file,
            self.off_blocks + block as u64 * 4,
            &idx.to_le_bytes(),
        )
        .map_err(ctx(NAME))?;
        st.map[block] = idx;
        st.used = idx + 1;
        Ok(())
    }
}

impl Container for Vdi {
    fn format(&self) -> String {
        let kind = match self.kind {
            FIXED => "fixed",
            DIFFERENCING => "differencing",
            _ => "dynamic",
        };
        format!("{NAME} ({kind})")
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let n = crate::container::read_len(self.size, offset, buf.len());
        if n == 0 {
            return Ok(0);
        }
        let st = unpoisoned(&self.state);
        self.read_locked(&st, offset, &mut buf[..n])?;
        Ok(n)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let n = super::write_span(NAME, self.writable, self.size, offset, buf.len())?;
        if n == 0 {
            return Ok(0);
        }
        let mut st = unpoisoned(&self.state);
        for p in pieces(offset, n, self.block_size) {
            self.write_block(&mut st, p.index as usize, p.within, &buf[p.range])?;
        }
        Ok(n)
    }

    fn flush(&self) -> io::Result<()> {
        if self.writable {
            self.file.sync_data().map_err(ctx(NAME))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BS: usize = 1 << 20;

    fn put32(h: &mut [u8], o: usize, v: u32) {
        h[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }

    /// A VDI of three 1 MiB blocks (data, free, zero flag) in the layout of
    /// a header version: 1.1, 1.0 (both with a header length) or the old one.
    fn image(version: u32, old_layout: bool, kind: u32) -> Vec<u8> {
        let mut f = vec![0u8; 1024 + BS];
        f[..39].copy_from_slice(b"<<< Oracle VM VirtualBox Disk Image >>>");
        put32(&mut f, 64, SIGNATURE);
        put32(&mut f, 68, version);
        let disk = 3 * BS as u64;
        if old_layout {
            put32(&mut f, 72, kind);
            f[352..360].copy_from_slice(&disk.to_le_bytes());
            put32(&mut f, 360, BS as u32);
            put32(&mut f, 364, 3);
            put32(&mut f, 368, 1);
        } else {
            put32(&mut f, 72, 384);
            put32(&mut f, 76, kind);
            put32(&mut f, 340, 512);
            put32(&mut f, 344, 1024);
            f[368..376].copy_from_slice(&disk.to_le_bytes());
            put32(&mut f, 376, BS as u32);
            put32(&mut f, 384, 3);
            put32(&mut f, 388, 1);
        }
        put32(&mut f, 512, 0);
        put32(&mut f, 516, FREE);
        put32(&mut f, 520, ZERO);
        f[1024..].fill(0xAB);
        f
    }

    fn temp(tag: &str, data: &[u8]) -> PathBuf {
        let p = std::env::temp_dir().join(format!("rawfs-vdi-unit-{}-{tag}.vdi", std::process::id()));
        std::fs::write(&p, data).unwrap();
        p
    }

    fn open_it(p: &Path, write: bool) -> io::Result<Box<dyn Container>> {
        open(p, write)?.ok_or_else(|| io::Error::other("not a VDI"))
    }

    #[test]
    fn every_header_layout_reads_and_writes() {
        for (version, old) in [(0x0001_0001, false), (0x0001_0000, false), (0x0000_0001, true)] {
            let p = temp(&format!("layout{version:x}"), &image(version, old, NORMAL));
            let c = open_it(&p, false).unwrap();
            assert_eq!((c.format().as_str(), c.size()), ("VDI (dynamic)", 3 << 20));
            let mut b = vec![0u8; 3 * BS];
            assert_eq!(c.read_at(0, &mut b).unwrap(), 3 * BS);
            assert!(b[..BS].iter().all(|&x| x == 0xAB) && b[BS..].iter().all(|&x| x == 0));
            drop(c);
            let c = open_it(&p, true).unwrap();
            assert_eq!(c.write_at(BS as u64 + 5, b"hello").unwrap(), 5);
            assert_eq!(c.write_at(2 * BS as u64, b"zero flag").unwrap(), 9);
            drop(c);
            let f = std::fs::read(&p).unwrap();
            let at = if old { 368 } else { 388 };
            assert_eq!(le32(&f, at), 3, "the count of blocks was raised");
            let c = open_it(&p, false).unwrap();
            c.read_at(BS as u64, &mut b[..16]).unwrap();
            assert_eq!(&b[..16], b"\0\0\0\0\0hello\0\0\0\0\0\0");
            c.read_at(2 * BS as u64, &mut b[..10]).unwrap();
            assert_eq!(&b[..10], b"zero flag\0");
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn a_wrong_count_is_mended_for_writing_only() {
        let mut f = image(0x0001_0001, false, NORMAL);
        put32(&mut f, 388, 0);
        let p = temp("count", &f);
        drop(open_it(&p, false).unwrap());
        assert_eq!(le32(&std::fs::read(&p).unwrap(), 388), 0, "a read-only open writes nothing");
        drop(open_it(&p, true).unwrap());
        assert_eq!(le32(&std::fs::read(&p).unwrap(), 388), 1);
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn damaged_headers_say_vdi_and_why() {
        let mut dup = image(0x0001_0001, false, NORMAL);
        put32(&mut dup, 516, 0);
        let mut undo = image(0x0001_0001, false, 3);
        put32(&mut undo, 76, 3);
        let mut short = image(0x0001_0001, false, NORMAL);
        short.truncate(2000);
        let mut huge = image(0x0001_0001, false, NORMAL);
        huge[368..376].copy_from_slice(&(u64::MAX / 2).to_le_bytes());
        let mut version = image(0x0001_0001, false, NORMAL);
        put32(&mut version, 68, 0x0009_0000);
        let mut block = image(0x0001_0001, false, NORMAL);
        put32(&mut block, 376, 3);
        for (tag, data) in [("dup", dup), ("undo", undo), ("short", short), ("huge", huge), ("version", version), ("block", block)] {
            let p = temp(tag, &data);
            let e = open_it(&p, false).err().unwrap_or_else(|| panic!("{tag} opened"));
            assert!(e.to_string().starts_with("VDI: "), "{tag}: {e}");
            let _ = std::fs::remove_file(p);
        }
        // Not a VDI at all.
        let p = temp("raw", &vec![0u8; 4096]);
        assert!(open(&p, false).unwrap().is_none());
        let _ = std::fs::remove_file(p);
    }
}

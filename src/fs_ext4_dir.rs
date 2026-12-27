//! ext2/3/4 directories: entry parsing, lookup and listing.

use crate::disk::DiskSource;
use crate::fs_core::{Entry, FsError, Result};

use crate::fs_ext4::Ext4Fs;
#[cfg(any(test, feature = "testing"))]
use crate::fs_ext4::extents;
use crate::fs_ext4::inode::{FLAG_INLINE, Inode, ROOT_INO};

#[derive(Debug, Clone)]
pub struct RawDirEntry {
    pub ino: u32,
    pub name: String,
}

/// Parses the valid entries of a directory block.
/// The (hash, minor hash) the kernel stores after the name of each entry of
/// a folder that is both encrypted and casefolded (its names cannot be
/// hashed without the key): SipHash-2-4 of the casefolded plain name (the
/// plain name itself when it cannot be folded) under the folder's dirhash
/// key. The upper 32 bits are the hash, with the low bit cleared as for the
/// other hash kinds, and the lower 32 bits the minor hash.
pub fn encrypted_casefold_hashes(key: [u64; 2], name: &[u8]) -> (u32, u32) {
    let folded = super::casefold::folded(name);
    let s = crate::fs_crypt::siphash24(key, folded.as_deref().unwrap_or(name));
    let mut hash = ((s >> 32) as u32) & !1;
    hash = super::htree::clamp_hash(hash);
    (hash, s as u32)
}

/// The length of a record as the kernel decodes it (blocks of 64 KiB store
/// it folded, 0 and 0xFFFF standing for the whole block).
pub fn rec_len_from_disk(raw: u16, bs: usize) -> usize {
    if bs < 65536 {
        return usize::from(raw);
    }
    if raw == 0 || raw == u16::MAX {
        return bs;
    }
    (usize::from(raw) & 65532) | ((usize::from(raw) & 3) << 16)
}

/// The stored form of a record length (`ext4_rec_len_to_disk`).
pub fn rec_len_to_disk(len: usize, bs: usize) -> u16 {
    if len < 65536 {
        return len as u16;
    }
    if len == bs && bs == 65536 {
        return u16::MAX;
    }
    if len == bs {
        return 0;
    }
    ((len & 65532) | ((len >> 16) & 3)) as u16
}

/// One record of a directory block, as stored.
#[derive(Debug, Clone, Copy)]
pub struct Record {
    /// Where it starts in the block.
    pub off: usize,
    /// Inode number (0: unused).
    pub ino: u32,
    /// Length of the record, decoded.
    pub rec: usize,
    /// Length of the name.
    pub name_len: usize,
    /// File type byte.
    pub ftype: u8,
}

/// The records of `b[start..end]`, one after the other. Stops at the first
/// that is too short or runs past `end`: a caller that must have the chain
/// whole checks where the last one finished.
pub fn records(b: &[u8], start: usize, end: usize) -> impl Iterator<Item = Record> + '_ {
    let end = end.min(b.len());
    let mut p = start;
    std::iter::from_fn(move || {
        if p + 8 > end {
            return None;
        }
        let rec = rec_len_from_disk(crate::fs_ext4::util::le16(b, p + 4), b.len());
        if rec < 8 || p + rec > end {
            return None;
        }
        let r = Record {
            off: p,
            ino: crate::fs_ext4::util::le32(b, p),
            rec,
            name_len: usize::from(b[p + 6]),
            ftype: b[p + 7],
        };
        p += rec;
        Some(r)
    })
}

pub fn parse_dir_block(b: &[u8]) -> Vec<RawDirEntry> {
    let mut out = Vec::new();
    for r in records(b, 0, b.len()) {
        if r.ino != 0 && r.name_len > 0 && 8 + r.name_len <= r.rec {
            let name = &b[r.off + 8..r.off + 8 + r.name_len];
            out.push(RawDirEntry {
                ino: r.ino,
                name: String::from_utf8_lossy(name).into_owned(),
            });
        }
    }
    out
}

impl Ext4Fs {
    /// Lists the valid entries of a directory given by its inode.
    pub fn list_dir_ino(&self, dir: &Inode) -> Result<Vec<(u32, String)>> {
        if !dir.is_dir() {
            return Err(FsError::NotADirectory(format!("inode {}", dir.number)));
        }
        if self.is_encrypted(dir) {
            return self.list_encrypted_dir(dir);
        }
        let bs = self.block_size as usize;
        let mut buf = vec![0u8; bs];
        let mut out = Vec::new();
        if dir.flags & FLAG_INLINE != 0 {
            // The parent's number, then entries; more of them in the
            // attribute that continues the inode.
            let all = self.inline_content(dir)?;
            out.push((dir.number, ".".to_string()));
            out.push((crate::fs_ext4::util::le32(&all, 0), "..".to_string()));
            let end = (dir.size as usize).clamp(4, all.len());
            for part in [&all[4..end.min(60)], &all[60.min(end)..end]] {
                for e in parse_dir_block(part) {
                    out.push((e.ino, e.name));
                }
            }
            return Ok(out);
        }
        self.dir_block_count(dir)?;
        let mut off: u64 = 0;
        while off < dir.size {
            let n = self.read_inode_range(dir, off, &mut buf)?;
            if n == 0 {
                break;
            }
            for e in parse_dir_block(&buf[..n]) {
                out.push((e.ino, e.name));
            }
            off += n as u64;
        }
        Ok(out)
    }

    /// Searches for an exact name inside the directory; returns the child's inode.
    pub fn find_in_dir(&self, dir: &Inode, name: &str) -> Result<Option<u32>> {
        if name.len() > 255 {
            return Err(FsError::Unsupported("name longer than 255 bytes".into()));
        }
        let fold = dir.flags & super::inode::FLAG_CASEFOLD != 0;
        for (cino, cname) in self.list_dir_ino(dir)? {
            if cname == name || (fold && super::casefold::same(&cname, name)) {
                return Ok(Some(cino));
            }
        }
        Ok(None)
    }

    /// Resolves an absolute path; returns (inode, name of the last component).
    pub fn lookup_inode(&self, path: &str) -> Result<(u32, String)> {
        let comps = crate::fs_core::split_path(path)?;
        let mut cur = ROOT_INO;
        let mut last_name = String::from("/");
        for c in comps {
            let d = self.read_inode(cur)?;
            if !d.is_dir() {
                return Err(FsError::NotADirectory(format!("/{}", c)));
            }
            match self.find_in_dir(&d, &c)? {
                Some(i) => {
                    cur = i;
                    last_name = c;
                }
                None => return Err(FsError::NotFound(c)),
            }
        }
        Ok((cur, last_name))
    }

    /// Resolves the parent of a path (for writing): (parent inode, final name).
    pub fn lookup_parent(&self, path: &str) -> Result<(u32, String)> {
        let comps = crate::fs_core::split_path(path)?;
        let Some(name) = comps.last() else {
            return Err(FsError::WriteRefused(
                "root path cannot be a write target".into(),
            ));
        };
        let (parent, _) = self.lookup_inode(&parent_str(path))?;
        Ok((parent, name.clone()))
    }

    pub fn entry_from_inode(&self, ino: u32, name: String) -> Result<Entry> {
        let i = self.read_inode(ino)?;
        Ok(Entry {
            name,
            inode: ino.into(),
            is_dir: i.is_dir(),
            is_symlink: i.is_symlink(),
            size: i.size,
            mode: i.mode as u32,
            marks: u8::from(i.flags & crate::fs_ext4::inode::FLAG_IMMUTABLE != 0)
                | (u8::from(i.flags & crate::fs_ext4::inode::FLAG_APPEND != 0) << 1),
            times: i.times(),
        })
    }

    /// Blocks of a folder. No real one is near the limit: a damaged size must
    /// not reserve memory nor be walked block by block.
    pub(crate) fn dir_block_count(&self, dir: &Inode) -> Result<u64> {
        if dir.size > 1 << 28 {
            return Err(FsError::Corrupt(format!("directory {} is implausibly large", dir.number)));
        }
        Ok(dir.size.div_ceil(self.block_size))
    }

    #[cfg(any(test, feature = "testing"))]
    /// Physical blocks + contents of all directory blocks (writing).
    pub(crate) fn dir_blocks(&self, dir: &Inode) -> Result<Vec<(u64, Vec<u8>)>> {
        let bs = self.block_size as usize;
        let nblocks = self.dir_block_count(dir)?;
        let mut out = Vec::with_capacity(nblocks as usize);
        let mut scratch = vec![0u8; bs];
        for b in 0..nblocks {
            match self.resolve_logical(dir, b)? {
                extents::Hit::Data(p) => {
                    self.read_phys_block(p, &mut scratch)?;
                    out.push((p, scratch.clone()));
                }
                _ => {
                    return Err(FsError::Corrupt(format!(
                        "block {} of directory {} is a hole",
                        b, dir.number
                    )));
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn write_phys(&self, phys: u64, data: &[u8]) -> Result<()> {
        if phys >= self.sb.blocks_count {
            return Err(FsError::Corrupt(format!("block {phys} is outside the volume")));
        }
        let off = self.base + phys * self.block_size;
        self.src
            .write_at(off, data)
            .map_err(FsError::Io)
            .and_then(|n| {
                if n < data.len() {
                    Err(FsError::Corrupt("short write to the device".into()))
                } else {
                    Ok(())
                }
            })
    }
}

fn parent_str(path: &str) -> String {
    let comps = crate::fs_core::split_path(path).unwrap_or_default();
    if comps.len() <= 1 {
        return "/".to_string();
    }
    let mut s = String::new();
    for c in &comps[..comps.len() - 1] {
        s.push('/');
        s.push_str(c);
    }
    s
}

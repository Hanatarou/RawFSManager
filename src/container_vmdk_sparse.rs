//! The sparse extents of VMDK: hosted sparse (`KDMV`, versions 1 to 3, with
//! deflate grains and markers for streamOptimized), the ESX redo log
//! (`COWD`, vmfsSparse) and seSparse. A grain directory points to grain
//! tables, a grain table to grains; unallocated grains read from the parent
//! disk, or as zeros.

use super::{FMT, MAX_GRAIN_SECTORS};
use crate::container::imgio::{ImgFile, Lru, bad, coalesce, inflate, read_full};
use crate::container::Container;
use crate::disk::{le16, le32, le64};
use std::io;

const SECTOR: u64 = 512;
const FLAG_NEWLINE_CHECK: u32 = 1;
const FLAG_REDUNDANT: u32 = 1 << 1;
const FLAG_ZERO_GRAIN: u32 = 1 << 2;
const FLAG_MARKERS: u32 = 1 << 17;
/// `gdOffset` of a streamOptimized file whose directory is at the end.
const GD_AT_END: u64 = u64::MAX;
const MARKER_EOS: u32 = 0;
const MARKER_FOOTER: u32 = 3;
const SE_MAGIC: u64 = 0xcafe_babe;
const SE_VOLATILE_MAGIC: u64 = 0xcafe_cafe;
/// The most grain directory entries (as QEMU: 32 M of them).
const MAX_L1: u64 = 32 << 20;

/// What the first bytes of a file say about a sparse extent.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Flavor {
    /// Hosted sparse (`KDMV`).
    Hosted,
    /// ESX redo log (`COWD`).
    Cowd,
    /// seSparse.
    Se,
}

pub(super) fn flavor_of(head: &[u8]) -> Option<Flavor> {
    if head.starts_with(b"KDMV") {
        Some(Flavor::Hosted)
    } else if head.starts_with(b"COWD") {
        Some(Flavor::Cowd)
    } else if head.len() >= 8 && le64(head, 0) == SE_MAGIC {
        Some(Flavor::Se)
    } else {
        None
    }
}

/// Where a grain is.
enum Grain {
    Unalloc,
    Zero,
    /// Byte offset in the extent file (of the marker, when compressed).
    At(u64),
}

pub(super) struct Sparse {
    pub(super) file: ImgFile,
    pub(super) flavor: Flavor,
    pub(super) version: u32,
    /// Sectors of the disk this extent holds.
    pub(super) capacity: u64,
    /// Sectors of a grain.
    pub(super) grain: u64,
    /// Grain table entries in a table.
    pub(super) gtes: u64,
    /// Bytes of a grain directory or grain table entry.
    entry: u64,
    pub(super) gd_off: u64,
    pub(super) gd: Vec<u64>,
    pub(super) rgd_off: u64,
    pub(super) rgd: Vec<u64>,
    pub(super) compressed: bool,
    markers: bool,
    pub(super) zero_grain: bool,
    /// The file was not closed cleanly (`uncleanShutdown`).
    pub(super) unclean: bool,
    /// seSparse: where the grain tables and the grains start (sectors).
    se_tables: u64,
    se_grains: u64,
    gts: Lru<Vec<u8>>,
    grains: Lru<Vec<u8>>,
    /// The first sector past everything in the file, aligned to a grain.
    pub(super) next_free: u64,
    /// Whether something was written since the last sync.
    pub(super) unsynced: bool,
    /// The embedded descriptor: byte offset and the text.
    pub(super) embedded: Option<(u64, String)>,
}

/// The descriptor a hosted sparse header points to, if it has one.
fn embedded_descriptor(file: &ImgFile, h: &[u8; 512], file_len: u64) -> io::Result<Option<(u64, String)>> {
    let (desc_off, desc_size) = (le64(h, 28), le64(h, 36));
    if desc_off == 0 || desc_size == 0 {
        return Ok(None);
    }
    let at = sectors_to_bytes(desc_off)?;
    let len = sectors_to_bytes(desc_size)?.min(1 << 20);
    if at.saturating_add(len) > file_len {
        return Err(bad(FMT, "the embedded descriptor is outside the file"));
    }
    let mut buf = vec![0u8; len as usize];
    file.read_exact_at(at, &mut buf)?;
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    buf.truncate(end);
    Ok(Some((at, String::from_utf8_lossy(&buf).into_owned())))
}

fn sectors_to_bytes(s: u64) -> io::Result<u64> {
    s.checked_mul(SECTOR)
        .ok_or_else(|| bad(FMT, "an offset is too large"))
}

impl Sparse {
    /// The embedded descriptor of a sparse file whose header holds no disk
    /// (capacity 0): its byte offset in the file and its text.
    pub(super) fn open_descriptor_only(file: &ImgFile) -> io::Result<(u64, String)> {
        let file_len = file.len()?;
        let mut h = [0u8; 512];
        if file.read_upto(0, &mut h)? < h.len() {
            return Err(bad(FMT, "a sparse extent has a truncated header"));
        }
        embedded_descriptor(file, &h, file_len)?
            .ok_or_else(|| bad(FMT, "a sparse file holds neither a disk nor a descriptor"))
    }

    /// Parses the header of the extent file `file` (of `flavor`).
    pub(super) fn open(file: ImgFile, flavor: Flavor) -> io::Result<Sparse> {
        let file_len = file.len()?;
        let mut h = [0u8; 512];
        if file.read_upto(0, &mut h)? < h.len() {
            return Err(bad(FMT, "a sparse extent has a truncated header"));
        }
        match flavor {
            Flavor::Hosted => Self::open_hosted(file, file_len, h),
            Flavor::Cowd => Self::open_cowd(file, file_len, &h),
            Flavor::Se => Self::open_se(file, file_len, &h),
        }
    }

    fn open_hosted(file: ImgFile, file_len: u64, mut h: [u8; 512]) -> io::Result<Sparse> {
        // the descriptor is found by the header at the start of the file
        let orig = h;
        if le64(&h, 56) == GD_AT_END {
            // The directory is at the end: the footer (a copy of the header,
            // with the real offsets) sits before the end-of-stream marker.
            let end = file_len.div_ceil(SECTOR) * SECTOR;
            if end < 1536 {
                return Err(bad(FMT, "a streamOptimized extent is too short"));
            }
            let mut foot = [0u8; 1536];
            file.read_exact_at(end - 1536, &mut foot)
                .map_err(|_| bad(FMT, "the footer of a streamOptimized extent is missing"))?;
            let ok = foot[512..516] == *b"KDMV"
                && le32(&foot, 8) == 0
                && le32(&foot, 12) == MARKER_FOOTER
                && le64(&foot, 1024) == 0
                && le32(&foot, 1032) == 0
                && le32(&foot, 1036) == MARKER_EOS;
            if !ok {
                return Err(bad(FMT, "the footer of a streamOptimized extent is damaged"));
            }
            h.copy_from_slice(&foot[512..1024]);
        }
        let version = le32(&h, 4);
        let flags = le32(&h, 8);
        let capacity = le64(&h, 12);
        let grain = le64(&h, 20);
        let gtes = u64::from(le32(&h, 44));
        let rgd_off = le64(&h, 48);
        let gd_off = le64(&h, 56);
        let overhead = le64(&h, 64);
        if !(1..=3).contains(&version) {
            return Err(bad(FMT, "unsupported sparse extent version"));
        }
        if flags & FLAG_NEWLINE_CHECK != 0 && h[73..77] != [0x0a, 0x20, 0x0d, 0x0a] {
            return Err(bad(FMT, "a sparse extent was damaged by a line ending conversion"));
        }
        let compress = le16(&h, 77);
        if compress > 1 {
            return Err(bad(FMT, "unknown compression of a sparse extent"));
        }
        let mut sp = Sparse::new(file, Flavor::Hosted, version, capacity, grain, gtes, 4)?;
        sp.compressed = compress == 1;
        sp.markers = flags & FLAG_MARKERS != 0;
        sp.zero_grain = flags & FLAG_ZERO_GRAIN != 0;
        sp.unclean = h[72] != 0;
        if overhead.saturating_mul(SECTOR) > file_len {
            return Err(bad(FMT, "a sparse extent file is truncated"));
        }
        sp.load_gd(file_len, gd_off, if flags & FLAG_REDUNDANT != 0 { rgd_off } else { 0 })?;
        sp.embedded = embedded_descriptor(&sp.file, &orig, file_len)?;
        sp.set_next_free(file_len);
        Ok(sp)
    }

    fn open_cowd(file: ImgFile, file_len: u64, h: &[u8; 512]) -> io::Result<Sparse> {
        let granularity = u64::from(le32(h, 16));
        let capacity = u64::from(le32(h, 12));
        let l1 = u64::from(le32(h, 24));
        let mut sp = Sparse::new(file, Flavor::Cowd, le32(h, 4), capacity, granularity, 4096, 4)?;
        let needed = capacity.div_ceil(sp.grain * sp.gtes);
        if l1 < needed {
            return Err(bad(FMT, "the grain directory of a sparse extent is too short"));
        }
        sp.load_gd_n(file_len, u64::from(le32(h, 20)), 0, l1)?;
        sp.set_next_free(file_len);
        Ok(sp)
    }

    fn open_se(file: ImgFile, file_len: u64, h: &[u8; 512]) -> io::Result<Sparse> {
        let u = |at: usize| le64(h, at);
        let unsupported = |why: &str| bad(FMT, format!("seSparse: {why}"));
        if u(8) != 0x0000_0002_0000_0001 {
            return Err(unsupported("unsupported version"));
        }
        if u(24) != 8 || u(32) != 64 || u(40) != 0 {
            return Err(unsupported("unsupported grain size, table size or flags"));
        }
        if h[48..80].iter().any(|b| *b != 0) || h[208..].iter().any(|b| *b != 0) {
            return Err(unsupported("reserved fields are not zero"));
        }
        let vol = sectors_to_bytes(u(80))?;
        let mut v = [0u8; 512];
        if vol.saturating_add(512) > file_len || file.read_upto(vol, &mut v)? < 512 {
            return Err(unsupported("the volatile header is outside the file"));
        }
        if le64(&v, 0) != SE_VOLATILE_MAGIC {
            return Err(unsupported("the volatile header is damaged"));
        }
        if le64(&v, 24) != 0 {
            return Err(unsupported("the journal was not replayed (the image is dirty)"));
        }
        let gtes = 64 * SECTOR / 8;
        let mut sp = Sparse::new(file, Flavor::Se, 1, u(16), 8, gtes, 8)?;
        sp.se_tables = u(144);
        sp.se_grains = u(192);
        if sectors_to_bytes(sp.se_tables)? > file_len || sectors_to_bytes(sp.se_grains)? > file_len {
            return Err(unsupported("the grain tables or grains start past the end of the file"));
        }
        let l1 = u(136).saturating_mul(SECTOR) / 8;
        sp.load_gd_n(file_len, u(128), 0, l1)?;
        sp.set_next_free(file_len);
        Ok(sp)
    }

    fn new(
        file: ImgFile,
        flavor: Flavor,
        version: u32,
        capacity: u64,
        grain: u64,
        gtes: u64,
        entry: u64,
    ) -> io::Result<Sparse> {
        if grain == 0 || grain > MAX_GRAIN_SECTORS || gtes == 0 || gtes > 4096 {
            return Err(bad(FMT, "a sparse extent has a wrong grain or table size"));
        }
        if capacity == 0 || capacity > 1 << 53 {
            return Err(bad(FMT, "a sparse extent has a wrong size"));
        }
        let slots = ((4 << 20) / (grain * SECTOR)).clamp(4, 32) as usize;
        Ok(Sparse {
            file,
            flavor,
            version,
            capacity,
            grain,
            gtes,
            entry,
            gd_off: 0,
            gd: Vec::new(),
            rgd_off: 0,
            rgd: Vec::new(),
            compressed: false,
            markers: false,
            zero_grain: false,
            unclean: false,
            se_tables: 0,
            se_grains: 0,
            gts: Lru::new(slots),
            grains: Lru::new(slots.min(8)),
            next_free: 0,
            unsynced: false,
            embedded: None,
        })
    }

    fn load_gd(&mut self, file_len: u64, gd_off: u64, rgd_off: u64) -> io::Result<()> {
        let n = self.capacity.div_ceil(self.gtes * self.grain);
        self.load_gd_n(file_len, gd_off, rgd_off, n)
    }

    /// Reads the grain directory (`n` entries at sector `gd_off`) and the
    /// redundant one.
    fn load_gd_n(&mut self, file_len: u64, gd_off: u64, rgd_off: u64, n: u64) -> io::Result<()> {
        if n > MAX_L1 {
            return Err(bad(FMT, "a sparse extent has too large a grain directory"));
        }
        let read = |off: u64| -> io::Result<Vec<u64>> {
            let at = sectors_to_bytes(off)?;
            if off == 0 || at.saturating_add(n * self.entry) > file_len {
                return Err(bad(FMT, "a grain directory is outside the file"));
            }
            let mut raw = vec![0u8; (n * self.entry) as usize];
            self.file.read_exact_at(at, &mut raw)?;
            Ok((0..n as usize)
                .map(|i| {
                    if self.entry == 8 {
                        le64(&raw, i * 8)
                    } else {
                        u64::from(le32(&raw, i * 4))
                    }
                })
                .collect())
        };
        self.gd = read(gd_off)?;
        self.gd_off = gd_off;
        if rgd_off != 0 {
            self.rgd = read(rgd_off)?;
            self.rgd_off = rgd_off;
        }
        Ok(())
    }

    fn set_next_free(&mut self, file_len: u64) {
        self.next_free = file_len.div_ceil(SECTOR).div_ceil(self.grain) * self.grain;
    }

    /// Bytes in a grain.
    pub(super) fn grain_bytes(&self) -> u64 {
        self.grain * SECTOR
    }

    /// The grain table at `sector`, from the cache or read now.
    pub(super) fn table(&mut self, sector: u64) -> io::Result<&mut Vec<u8>> {
        let (file, len) = (&self.file, self.gtes * self.entry);
        self.gts
            .get_or_load(sector, || {
                let at = sectors_to_bytes(sector)?;
                if sector == 0 || at.saturating_add(len) > file.len()? {
                    return Err(bad(FMT, "a grain table is outside the file"));
                }
                let mut t = vec![0u8; len as usize];
                file.read_exact_at(at, &mut t)?;
                Ok(t)
            })
    }

    /// The grain table sector of directory slot `l1` (0: none).
    pub(super) fn table_sector(&self, l1: u64) -> io::Result<u64> {
        let e = *self
            .gd
            .get(l1 as usize)
            .ok_or_else(|| bad(FMT, "a grain is outside the directory"))?;
        if self.flavor != Flavor::Se || e == 0 {
            return Ok(e);
        }
        // seSparse: 0x1000000000000000 | table number
        if e >> 32 != 0x1000_0000 {
            return Err(bad(FMT, "seSparse: a grain directory entry is wrong"));
        }
        let size = self.gtes * 8 / SECTOR;
        (e & 0xffff_ffff)
            .checked_mul(size)
            .and_then(|at| at.checked_add(self.se_tables))
            .ok_or_else(|| bad(FMT, "seSparse: a grain table is out of range"))
    }

    fn grain_at(&mut self, g: u64) -> io::Result<Grain> {
        let (l1, l2) = (g / self.gtes, (g % self.gtes) as usize);
        let sector = self.table_sector(l1)?;
        if sector == 0 {
            return Ok(Grain::Unalloc);
        }
        let entry = self.entry as usize;
        let (flavor, zero_grain, grain, se_grains) =
            (self.flavor, self.zero_grain, self.grain, self.se_grains);
        let t = self.table(sector)?;
        if flavor == Flavor::Se {
            let e = le64(t, l2 * entry);
            return match e >> 60 {
                0 if e == 0 => Ok(Grain::Unalloc),
                1 | 2 => Ok(Grain::Zero),
                3 => {
                    let n = ((e & 0x0fff_0000_0000_0000) >> 48) | ((e & 0xffff_ffff_ffff) << 12);
                    let sector = n
                        .checked_mul(grain)
                        .and_then(|s| s.checked_add(se_grains))
                        .ok_or_else(|| bad(FMT, "seSparse: a grain offset is too large"))?;
                    Ok(Grain::At(sectors_to_bytes(sector)?))
                }
                _ => Err(bad(FMT, "seSparse: a grain table entry is wrong")),
            };
        }
        let e = u64::from(le32(t, l2 * entry));
        Ok(match e {
            0 => Grain::Unalloc,
            1 if zero_grain => Grain::Zero,
            _ => Grain::At(e * SECTOR),
        })
    }

    /// The expanded grain whose marker (or data) is at byte `off`.
    fn inflate_grain(&mut self, off: u64) -> io::Result<&Vec<u8>> {
        let (gb, markers, file) = (self.grain_bytes() as usize, self.markers, &mut self.file);
        self.grains
            .get_or_load(off, || -> io::Result<Vec<u8>> {
                // a marker (LBA, size), then the zlib data; the data of a
                // grain is not larger than the grain by much
                let (skip, want) = if markers {
                    let mut m = [0u8; 12];
                    file.read_zero_padded(off, &mut m)?;
                    let size = le32(&m, 8) as usize;
                    if size == 0 || size > 2 * gb + 64 {
                        return Err(bad(FMT, "a compressed grain has a wrong size"));
                    }
                    (12u64, size)
                } else {
                    (0, 2 * gb)
                };
                let mut raw = vec![0u8; want];
                file.read_zero_padded(off + skip, &mut raw)?;
                inflate(&raw, gb, true)
                    .filter(|o| o.len() == gb)
                    .ok_or_else(|| bad(FMT, "a compressed grain is damaged"))
            })
            .map(|v| &*v)
    }

    /// Reads bytes of this extent (`rel` bytes from its start). What is not
    /// allocated comes from `parent` at the disk offset `base + rel`.
    pub(super) fn read(
        &mut self,
        rel: u64,
        out: &mut [u8],
        parent: Option<&dyn Container>,
        base: u64,
    ) -> io::Result<()> {
        let gb = self.grain_bytes();
        let mut done = 0usize;
        while done < out.len() {
            let pos = rel + done as u64;
            let (g, inoff) = (pos / gb, pos % gb);
            let mut n = (out.len() - done).min((gb - inoff) as usize);
            match self.grain_at(g)? {
                Grain::Unalloc => match parent {
                    Some(p) => {
                        let got = read_full(p, base + pos, &mut out[done..done + n])?;
                        out[done + got..done + n].fill(0);
                    }
                    None => out[done..done + n].fill(0),
                },
                Grain::Zero => out[done..done + n].fill(0),
                Grain::At(off) if self.compressed => {
                    let data = self.inflate_grain(off)?;
                    out[done..done + n].copy_from_slice(&data[inoff as usize..inoff as usize + n]);
                }
                Grain::At(off) => {
                    // grains stored one after the other are read at once (`n` is
                    // the length taken so far, so `inoff + n` is where the next
                    // grain must start, counted from this one)
                    n = coalesce::<io::Error>(pos, n, out.len() - done, gb, |next, n| {
                        Ok(matches!(self.grain_at(next)?, Grain::At(o) if o == off + (inoff + n as u64)))
                    })?;
                    self.file.read_zero_padded(off + inoff, &mut out[done..done + n])?;
                }
            }
            done += n;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_bytes_name_the_flavor() {
        assert_eq!(flavor_of(b"KDMV\x01\0\0\0"), Some(Flavor::Hosted));
        assert_eq!(flavor_of(b"COWD\x01\0\0\0"), Some(Flavor::Cowd));
        assert_eq!(flavor_of(&[0xbe, 0xba, 0xfe, 0xca, 0, 0, 0, 0]), Some(Flavor::Se));
        assert_eq!(flavor_of(b"# Disk DescriptorFile"), None);
        assert_eq!(flavor_of(b"KDM"), None);
    }
}

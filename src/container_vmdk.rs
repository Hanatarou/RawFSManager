//! VMDK images (VMware virtual disks), read and written: the descriptor
//! (a text file, or embedded in a sparse file) with its extents (FLAT, ZERO,
//! hosted SPARSE, VMFS, VMFSSPARSE, SESPARSE), monolithic and split (2 GB)
//! disks, streamOptimized, and differencing disks that follow their parent
//! by name and CID.
//!
//! Extents are looked up in the folder of the file that was opened, by the
//! plain file name of the descriptor line (a path in it is cut to its last
//! part). Writes go to FLAT extents and to hosted sparse extents (grains and
//! tables are added in the order that keeps the file readable after a power
//! cut). A streamOptimized extent makes the whole disk read-only, also when
//! other extents are flat.
//! cut). The rest is read-only by design or by format: streamOptimized (the
//! grains are compressed and appended, with the directory at the end),
//! vmfsSparse and seSparse (ESX redo logs), version 3 sparse extents (they
//! belong to change tracking), RDONLY and NOACCESS extents.

use crate::sync_util::unpoisoned;
use super::imgio::{ImgFile, bad, open_backing};
use crate::disk::le64;
use super::{Container, Probe, read_only};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

#[path = "container_vmdk_sparse.rs"]
mod sparse;
#[path = "container_vmdk_write.rs"]
mod write;

use sparse::{Flavor, Sparse, flavor_of};

pub(super) const PROBE: Probe = Probe {
    name: "VMDK",
    extensions: &["vmdk"],
    writable: true,
    open,
};

const FMT: &str = "VMDK";
const SECTOR: u64 = 512;
/// The largest grain (sectors) that is accepted: a grain is read and
/// written whole.
const MAX_GRAIN_SECTORS: u64 = 16384;
/// The largest descriptor read.
const MAX_DESCRIPTOR: u64 = 1 << 20;
/// The most extents of one disk.
const MAX_EXTENTS: usize = 4096;
/// `CID` and `parentCID` of a disk that has no parent.
const NO_PARENT: u32 = 0xffff_ffff;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Access {
    Rw,
    Rdonly,
    Denied,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ExtType {
    Flat,
    Sparse,
    Zero,
    Vmfs,
    VmfsSparse,
    SeSparse,
}

struct ExtLine {
    access: Access,
    sectors: u64,
    kind: ExtType,
    file: Option<String>,
    /// FLAT: sectors to skip in the file.
    offset: u64,
}

#[derive(Default)]
struct Desc {
    create_type: String,
    cid: Option<u32>,
    /// Byte offset in the descriptor text of the digits of the `CID`.
    cid_at: Option<usize>,
    cid_digits: u32,
    parent_cid: Option<u32>,
    parent_hint: Option<String>,
    change_tracking: bool,
    extents: Vec<ExtLine>,
}

enum Kind {
    Zero,
    NoAccess,
    Flat { file: ImgFile, offset: u64 },
    Sparse(Box<Sparse>),
}

struct Extent {
    /// Sector of the disk where this extent starts.
    start: u64,
    sectors: u64,
    access: Access,
    kind: Kind,
}

/// Where the `CID` of the disk is written.
struct CidSlot {
    file: ImgFile,
    at: u64,
    /// Number of hex digits the descriptor gives the CID: the new one must fit.
    digits: u32,
    cid: u32,
}

struct Disk {
    exts: Vec<Extent>,
    parent: Option<Box<dyn Container>>,
    cid: Option<CidSlot>,
    /// Whether the CID was changed since the disk was opened.
    cid_changed: bool,
}

struct Vmdk {
    d: Mutex<Disk>,
    size: u64,
    text: String,
    writable: bool,
    /// The name used in the error of a write to a read-only disk.
    stream: bool,
}

impl Vmdk {
    fn lock(&self) -> MutexGuard<'_, Disk> {
        unpoisoned(&self.d)
    }
}

impl Container for Vmdk {
    fn format(&self) -> String {
        self.text.clone()
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.lock().read(offset, buf)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if super::write_span("VMDK", self.writable, self.size, offset, buf.len())? == 0 {
            return Ok(0);
        }
        if self.stream {
            return Err(read_only("VMDK (streamOptimized)"));
        }
        self.lock().write(offset, buf)?;
        Ok(buf.len())
    }

    fn flush(&self) -> io::Result<()> {
        if !self.writable {
            return Ok(());
        }
        self.lock().sync()
    }
}

// ------------------------------------------------------------- descriptor

fn split_token(s: &str) -> (&str, &str) {
    let s = s.trim_start();
    match s.find(char::is_whitespace) {
        Some(i) => (&s[..i], &s[i..]),
        None => (s, ""),
    }
}

/// The last part of a name that may carry a path (of any style).
fn plain_name(name: &str) -> Option<&str> {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    (!last.is_empty() && last != "." && last != ".." && !last.contains('\0')).then_some(last)
}

fn parse_extent(line: &str) -> io::Result<Option<ExtLine>> {
    let (access, rest) = split_token(line);
    let access = match access {
        "RW" => Access::Rw,
        "RDONLY" => Access::Rdonly,
        "NOACCESS" => Access::Denied,
        _ => return Ok(None),
    };
    let malformed = || bad(FMT, "an extent line of the descriptor is malformed");
    let (sectors, rest) = split_token(rest);
    let sectors: u64 = sectors.parse().map_err(|_| malformed())?;
    let (kind, rest) = split_token(rest);
    let kind = match kind {
        "FLAT" => ExtType::Flat,
        "SPARSE" => ExtType::Sparse,
        "ZERO" => ExtType::Zero,
        "VMFS" => ExtType::Vmfs,
        "VMFSSPARSE" => ExtType::VmfsSparse,
        "SESPARSE" => ExtType::SeSparse,
        "VMFSRAW" | "VMFSRDM" => {
            return Err(bad(FMT, "raw device mappings are not supported"));
        }
        _ => return Err(malformed()),
    };
    let rest = rest.trim();
    let (file, rest) = if let Some(q) = rest.strip_prefix('"') {
        let end = q.find('"').ok_or_else(malformed)?;
        (Some(q[..end].to_string()), &q[end + 1..])
    } else {
        (None, rest)
    };
    if file.is_none() && kind != ExtType::Zero {
        return Err(malformed());
    }
    let offset = match rest.trim() {
        "" => 0,
        n => n.parse().map_err(|_| malformed())?,
    };
    // the offset is turned into bytes and added to; nothing near 2^64 exists
    if u64::checked_add(offset, sectors).and_then(|end| end.checked_mul(SECTOR)).is_none() {
        return Err(malformed());
    }
    Ok(Some(ExtLine {
        access,
        sectors,
        kind,
        file,
        offset,
    }))
}

fn parse_descriptor(text: &str) -> io::Result<Desc> {
    let mut d = Desc::default();
    let mut pos = 0usize;
    for raw in text.split_inclusive('\n') {
        let line_at = pos;
        pos += raw.len();
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(e) = parse_extent(line)? {
            if e.sectors > 0 {
                if d.extents.len() >= MAX_EXTENTS {
                    return Err(bad(FMT, "the descriptor has too many extents"));
                }
                d.extents.push(e);
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim().trim_matches('"'));
        let hex = || u32::from_str_radix(value, 16).ok();
        match key {
            "createType" => d.create_type = value.to_string(),
            "CID" => {
                d.cid = hex();
                if (1..=8).contains(&value.len()) && d.cid.is_some() {
                    // `value` is a slice of `raw`: its distance from the
                    // start of the line is where the digits are written.
                    d.cid_at = Some(line_at + (value.as_ptr() as usize - raw.as_ptr() as usize));
                    d.cid_digits = value.len() as u32;
                }
            }
            "parentCID" => d.parent_cid = hex(),
            "parentFileNameHint" => d.parent_hint = Some(value.to_string()),
            "changeTrackPath" => d.change_tracking = !value.is_empty(),
            _ => {}
        }
    }
    Ok(d)
}

/// Whether the file starts like a descriptor.
fn is_descriptor(head: &[u8]) -> bool {
    let head = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
    head.starts_with(b"# Disk DescriptorFile")
}

// ------------------------------------------------------------------ open

fn open(path: &Path, write: bool) -> io::Result<Option<Box<dyn Container>>> {
    if !path.is_file() {
        return Ok(None);
    }
    // A read that fails is an error of the disk, not an unknown format.
    let f = ImgFile::open(path, false)?;
    let mut head = [0u8; 512];
    let n = f.read_upto(0, &mut head)?;
    let head = &head[..n];
    if let Some(flavor) = flavor_of(head) {
        // an extent of a split disk is opened through its descriptor
        if let Some(desc) = descriptor_for_extent(path)? {
            return open_descriptor_file(&desc, write).map(Some);
        }
        return open_sparse_file(path, flavor, write).map(Some);
    }
    if is_descriptor(head) {
        return open_descriptor_file(path, write).map(Some);
    }
    // the data file of a flat disk is a plain image; its descriptor is the disk
    match descriptor_for_extent(path)? {
        Some(desc) => open_descriptor_file(&desc, write).map(Some),
        None => Ok(None),
    }
}

/// The name of a descriptor that may list the extent file `path`: the name
/// without its `-flat`, `-delta`, `-sNNN` or `-fNNN` part.
fn descriptor_for_extent(path: &Path) -> io::Result<Option<PathBuf>> {
    let Some(candidate) = descriptor_name(path) else {
        return Ok(None);
    };
    // No such file, or one that is something else: the extent stands alone.
    let Ok(f) = ImgFile::open(&candidate, false) else {
        return Ok(None);
    };
    let mut head = [0u8; 512];
    let n = f.read_upto(0, &mut head)?;
    if !is_descriptor(&head[..n]) {
        return Ok(None);
    }
    let desc = parse_descriptor(&read_text(&f, 0)?)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let listed = desc
        .extents
        .iter()
        .any(|e| {
            e.file
                .as_deref()
                .and_then(plain_name)
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        });
    Ok(listed.then_some(candidate))
}

/// `x.vmdk` for `x-flat.vmdk`, `x-s001.vmdk` and the like.
fn descriptor_name(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    let stem = name.get(..name.len().checked_sub(5)?).filter(|_| {
        name.get(name.len() - 5..)
            .is_some_and(|e| e.eq_ignore_ascii_case(".vmdk"))
    })?;
    let cut = stem.rfind('-')?;
    let tail = &stem[cut + 1..];
    let numbered = tail.len() >= 3
        && matches!(tail.as_bytes()[0], b'f' | b's')
        && tail[1..].bytes().all(|b| b.is_ascii_digit());
    if !(tail == "flat" || tail == "delta" || numbered) {
        return None;
    }
    Some(path.with_file_name(format!("{}.vmdk", &stem[..cut])))
}

/// The descriptor text of a file, up to the first NUL.
fn read_text(f: &ImgFile, at: u64) -> io::Result<String> {
    let len = f.len()?.saturating_sub(at);
    if len > MAX_DESCRIPTOR {
        return Err(bad(FMT, "the descriptor is too large"));
    }
    let mut buf = vec![0u8; len as usize];
    f.read_exact_at(at, &mut buf)?;
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    buf.truncate(end);
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn dir_of(path: &Path) -> &Path {
    path.parent().unwrap_or_else(|| Path::new("."))
}

fn open_descriptor_file(path: &Path, write: bool) -> io::Result<Box<dyn Container>> {
    let f = ImgFile::open(path, false)?;
    let text = read_text(&f, 0)?;
    build(path, &parse_descriptor(&text)?, None, 0, write)
}

fn open_sparse_file(path: &Path, flavor: Flavor, write: bool) -> io::Result<Box<dyn Container>> {
    let file = ImgFile::open(path, write)?;
    // a header without capacity holds a descriptor that names the extents
    let mut cap = [0u8; 20];
    file.read_exact_at(0, &mut cap)
        .map_err(|_| bad(FMT, "a sparse extent has a truncated header"))?;
    if flavor == Flavor::Hosted && le64(&cap, 12) == 0 {
        let sp = Sparse::open_descriptor_only(&file)?;
        return build(path, &parse_descriptor(&sp.1)?, None, sp.0, write);
    }
    let sp = Sparse::open(file, flavor)?;
    let (desc, base) = match &sp.embedded {
        Some((at, text)) => (parse_descriptor(text)?, *at),
        None => (Desc::default(), 0),
    };
    build(path, &desc, Some(sp), base, write)
}

/// A sparse extent file of this disk, for a descriptor line.
fn open_extent(dir: &Path, line: &ExtLine, write: bool) -> io::Result<Extent> {
    let writable = write && line.access == Access::Rw;
    let missing = || bad(FMT, "an extent file is missing or cannot be opened");
    let name = match &line.file {
        Some(n) => Some(plain_name(n).ok_or_else(|| bad(FMT, "an extent has no usable file name"))?),
        None => None,
    };
    let kind = match (line.kind, line.access, name) {
        // NOACCESS first: it holds for an extent of any type
        (_, Access::Denied, _) => Kind::NoAccess,
        (ExtType::Zero, ..) => Kind::Zero,
        (_, _, None) => return Err(missing()),
        (ExtType::Flat | ExtType::Vmfs, _, Some(n)) => Kind::Flat {
            file: ImgFile::open(&dir.join(n), writable).map_err(|_| missing())?,
            offset: line.offset,
        },
        (_, _, Some(n)) => {
            let file = ImgFile::open(&dir.join(n), writable).map_err(|_| missing())?;
            let mut head = [0u8; 8];
            let got = file.read_upto(0, &mut head)?;
            let flavor = flavor_of(&head[..got])
                .ok_or_else(|| bad(FMT, "a sparse extent has no sparse header"))?;
            let want = (line.kind == ExtType::SeSparse) == (flavor == Flavor::Se);
            if !want {
                return Err(bad(FMT, "an extent file does not match its type in the descriptor"));
            }
            Kind::Sparse(Box::new(Sparse::open(file, flavor)?))
        }
    };
    Ok(Extent {
        start: 0,
        sectors: line.sectors,
        access: line.access,
        kind,
    })
}

/// The disk of a descriptor. `first` is the sparse extent the descriptor
/// was found in (monolithic sparse), whose descriptor starts `desc_at`
/// bytes into `path`.
fn build(
    path: &Path,
    desc: &Desc,
    first: Option<Sparse>,
    desc_at: u64,
    write: bool,
) -> io::Result<Box<dyn Container>> {
    let dir = dir_of(path);
    let create_type = match (desc.create_type.as_str(), &first) {
        ("", Some(sp)) if sp.compressed => "streamOptimized".to_string(),
        ("", _) => "monolithicSparse".to_string(),
        (t, _) => t.to_string(),
    };
    match create_type.as_str() {
        "monolithicSparse" | "monolithicFlat" | "twoGbMaxExtentSparse" | "twoGbMaxExtentFlat"
        | "streamOptimized" | "vmfs" | "vmfsSparse" | "seSparse" | "vmfsThin"
        | "vmfsEagerZeroedThick" | "vmfsPreallocated" => {}
        "fullDevice" | "partitionedDevice" | "vmfsRaw" | "vmfsRawDeviceMap"
        | "vmfsPassthroughRawDeviceMap" => {
            return Err(bad(FMT, "physical disks and raw device mappings are not supported"));
        }
        _ => return Err(bad(FMT, "this disk type is not known")),
    }
    let mut exts: Vec<Extent> = Vec::new();
    if let Some(sp) = first {
        let sectors = sp.capacity;
        exts.push(Extent {
            start: 0,
            sectors,
            access: Access::Rw,
            kind: Kind::Sparse(Box::new(sp)),
        });
    } else {
        if desc.extents.is_empty() {
            return Err(bad(FMT, "the descriptor lists no extent"));
        }
        for line in &desc.extents {
            exts.push(open_extent(dir, line, write)?);
        }
    }
    let mut total = 0u64;
    for e in &mut exts {
        e.start = total;
        if let Kind::Sparse(sp) = &e.kind
            && sp.capacity != e.sectors
        {
            return Err(bad(FMT, "the size of an extent does not match its descriptor line"));
        }
        total = total
            .checked_add(e.sectors)
            .filter(|t| *t <= 1 << 53)
            .ok_or_else(|| bad(FMT, "the disk is too large"))?;
    }
    if write {
        if desc.change_tracking {
            return Err(bad(
                FMT,
                "the disk has change tracking (CBT) files that a write would make stale; delete them first",
            ));
        }
        for e in &exts {
            if let Kind::Sparse(sp) = &e.kind
                && sp.unclean
            {
                return Err(bad(
                    FMT,
                    "the disk was not closed cleanly (uncleanShutdown); repair it with vmware-vdiskmanager -R before writing",
                ));
            }
        }
    }
    // flat and zero extents say nothing about it
    let mut sparse = exts
        .iter()
        .filter_map(|e| match &e.kind {
            Kind::Sparse(sp) => Some(sp.compressed),
            _ => None,
        })
        .peekable();
    let stream = sparse.peek().is_some() && sparse.all(|compressed| compressed);
    let parent = open_parent(path, desc)?;
    let cid = match (write, desc.cid, desc.cid_at) {
        (true, Some(cid), Some(at)) => Some(CidSlot {
            file: ImgFile::open(path, true)?,
            at: desc_at + at as u64,
            digits: desc.cid_digits,
            cid,
        }),
        _ => None,
    };
    let mut text = format!("VMDK ({create_type}");
    if parent.is_some() {
        text.push_str(", differencing");
    }
    if stream {
        text.push_str(", read-only");
    }
    text.push(')');
    let size = capacity(&exts);
    Ok(Box::new(Vmdk {
        d: Mutex::new(Disk {
            exts,
            parent,
            cid,
            cid_changed: false,
        }),
        size,
        text,
        writable: write,
        stream,
    }))
}

/// The CID of the VMDK at `path` (a descriptor, or a sparse file with one).
fn read_cid(path: &Path) -> Option<u32> {
    let f = ImgFile::open(path, false).ok()?;
    let mut head = [0u8; 512];
    let n = f.read_upto(0, &mut head).ok()?;
    let text = if flavor_of(&head[..n]) == Some(Flavor::Hosted) {
        let sp = Sparse::open_descriptor_only(&f).ok()?;
        sp.1
    } else if is_descriptor(&head[..n]) {
        read_text(&f, 0).ok()?
    } else {
        return None;
    };
    parse_descriptor(&text).ok()?.cid
}

/// The parent of a differencing disk, when its CID is the one this disk was
/// made from.
fn open_parent(child: &Path, desc: &Desc) -> io::Result<Option<Box<dyn Container>>> {
    let Some(want) = desc.parent_cid.filter(|c| *c != NO_PARENT) else {
        return Ok(None);
    };
    let name = desc
        .parent_hint
        .as_deref()
        .and_then(plain_name)
        .ok_or_else(|| bad(FMT, "a differencing disk does not name its parent"))?;
    let dir = child.parent().unwrap_or_else(|| Path::new("."));
    let parent = open_backing(FMT, "parent disk", child, name, false)?;
    if read_cid(&dir.join(name)) != Some(want) {
        return Err(bad(
            FMT,
            "the parent disk is not the one this disk was made from (its CID changed or it is not a VMDK)",
        ));
    }
    Ok(Some(parent))
}

// ------------------------------------------------------------------ read

/// Bytes of the disk the extents make.
fn capacity(exts: &[Extent]) -> u64 {
    exts.last().map_or(0, |e| (e.start + e.sectors) * SECTOR)
}

/// The extent that holds the byte `pos` of the disk (`pos` is inside).
fn extent_index(exts: &[Extent], pos: u64) -> usize {
    exts.partition_point(|e| (e.start + e.sectors) * SECTOR <= pos)
}

impl Disk {
    fn read(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let size = capacity(&self.exts);
        if offset >= size {
            return Ok(0);
        }
        let want = super::read_len(size, offset, buf.len());
        let Disk { exts, parent, .. } = self;
        let mut done = 0usize;
        while done < want {
            let pos = offset + done as u64;
            let i = extent_index(exts, pos);
            let e = &mut exts[i];
            let base = e.start * SECTOR;
            let rel = pos - base;
            let n = (want - done).min((e.sectors * SECTOR - rel) as usize);
            let out = &mut buf[done..done + n];
            match &mut e.kind {
                Kind::Zero => out.fill(0),
                Kind::NoAccess => {
                    return Err(bad(FMT, "an extent cannot be read (NOACCESS)"));
                }
                Kind::Flat { file, offset } => {
                    // a file cut short is an error, never made-up zeros
                    file.read_exact_at(*offset * SECTOR + rel, out).map_err(|e| match e.kind() {
                        io::ErrorKind::UnexpectedEof => bad(FMT, "an extent file is cut short"),
                        _ => e,
                    })?;
                }
                Kind::Sparse(sp) => sp.read(rel, out, parent.as_deref(), base)?,
            }
            done += n;
        }
        Ok(want)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESC: &str = "# Disk DescriptorFile\nversion=1\nencoding=\"UTF-8\"\nCID=fffffffe\nparentCID=ffffffff\ncreateType=\"twoGbMaxExtentSparse\"\n\n# Extent description\nRW 4192256 SPARSE \"disk-s001.vmdk\"\nRW 8 SPARSE \"disk-s002.vmdk\"\nRDONLY 16 FLAT \"disk-flat.vmdk\" 32\nRW 100 ZERO\nNOACCESS 5 FLAT \"gone.vmdk\" 0\n\nddb.virtualHWVersion = \"4\"\n";

    #[test]
    fn a_descriptor_is_parsed() {
        let d = parse_descriptor(DESC).unwrap();
        assert_eq!(d.create_type, "twoGbMaxExtentSparse");
        assert_eq!((d.cid, d.parent_cid), (Some(0xffff_fffe), Some(NO_PARENT)));
        assert_eq!(d.extents.len(), 5);
        assert_eq!(d.extents[0].sectors, 4_192_256);
        assert_eq!(d.extents[2].access, Access::Rdonly);
        assert_eq!((d.extents[2].offset, d.extents[2].kind), (32, ExtType::Flat));
        assert_eq!(d.extents[3].kind, ExtType::Zero);
        assert_eq!(d.extents[4].access, Access::Denied);
        let at = d.cid_at.unwrap();
        assert_eq!(&DESC[at..at + 8], "fffffffe");
    }

    #[test]
    fn broken_extent_lines_are_errors() {
        for line in [
            "RW x SPARSE \"a\"",
            "RW 8 SPARSE a",
            "RW 8 FLAT \"a\" b",
            "RW 8 BOGUS \"a\"",
            "RW 8 SPARSE \"a",
            "RW 8 VMFSRDM \"a\"",
        ] {
            assert!(parse_extent(line).is_err(), "{line}");
        }
        assert!(parse_extent("# RW 8 FLAT \"a\" 0").unwrap().is_none());
        assert!(parse_extent("createType=\"x\"").unwrap().is_none());
    }

    #[test]
    fn names_are_cut_to_their_last_part() {
        assert_eq!(plain_name("a.vmdk"), Some("a.vmdk"));
        assert_eq!(plain_name("/vmfs/volumes/x/a-flat.vmdk"), Some("a-flat.vmdk"));
        assert_eq!(plain_name("..\\..\\a.vmdk"), Some("a.vmdk"));
        assert_eq!(plain_name("dir/.."), None);
        assert_eq!(plain_name(".."), None);
        assert_eq!(plain_name(""), None);
        assert_eq!(plain_name("dir/"), None);
    }

    #[test]
    fn descriptors_are_recognized() {
        assert!(is_descriptor(b"# Disk DescriptorFile\nversion=1"));
        assert!(is_descriptor(b"\xef\xbb\xbf# Disk DescriptorFile\n"));
        assert!(!is_descriptor(b"KDMV"));
        assert!(!is_descriptor(b"\0\0\0\0"));
    }

    #[test]
    fn the_cid_position_follows_the_line_endings() {
        let text = "# Disk DescriptorFile\r\nversion=1\r\nCID=12345678\r\nparentCID=ffffffff\r\n";
        let d = parse_descriptor(text).unwrap();
        let at = d.cid_at.unwrap();
        assert_eq!(&text[at..at + 8], "12345678");
    }
}

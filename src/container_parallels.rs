//! Parallels disks, read and written: an expanding `.hds` file on its own, or a
//! `.hdd` folder whose `DiskDescriptor.xml` names one or more images, split
//! parts and snapshot layers.
//!
//! An expanding image is a header, a table of clusters and the clusters. A
//! snapshot layer only holds the clusters written since it was taken; the rest
//! comes from the layer below. Only the top layer is ever written: the file
//! grows, the new cluster is written and flushed, and only then the table
//! entry that points at it, so a cut leaves at worst a cluster nobody points
//! to. While writes are pending the header says "in use", as Parallels does,
//! and an image found that way is not written to.

pub(super) use crate::disk::lax::{le32, le64};
use super::imgio::{allow_parent, bad, is_network_path, pieces, read_padded, read_table, set_len, write_all_at};
use super::vhd::{ctx, open_file, read_exact_at};
use super::{Container, Probe, any_overlap};
use crate::sync_util::unpoisoned;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(super) const PROBE: Probe = Probe {
    name: "Parallels",
    extensions: &["hds", "hdd"],
    writable: true,
    open,
};

const NAME: &str = "Parallels";
/// The file that makes a folder a Parallels disk.
pub(crate) const DESCRIPTOR: &str = "DiskDescriptor.xml";
const MAGIC_OLD: &[u8; 16] = b"WithoutFreeSpace";
const MAGIC_EXT: &[u8; 16] = b"WithouFreSpacExt";
const IN_USE: u32 = 0x746F_6E59;
const IN_USE_AT: u64 = 44;
const FLAGS_AT: u64 = 52;
const EMPTY: u32 = 1;
const SECTOR: u64 = 512;
const MAX_CLUSTER: u64 = 64 << 20;
const MAX_XML: u64 = 4 << 20;
const MAX_LAYERS: usize = 256;
const MAX_STORAGES: usize = 4096;
/// The top snapshot when the descriptor names none.
const TOP_GUID: &str = "{5fbaabe3-6958-40ff-92a7-860e329aab41}";

fn fail(why: impl std::fmt::Display) -> io::Error {
    bad(NAME, why.to_string())
}

// ---- one expanding image ----------------------------------------------------

struct State {
    /// The file offset of each cluster, 0 when the image does not hold it.
    table: Vec<u64>,
    /// Where the next new cluster goes.
    next: u64,
    /// The header says "in use" because of us.
    marked: bool,
    /// The header still says the image is empty.
    empty: bool,
}

struct Expanding {
    file: File,
    size: u64,
    cluster: u64,
    /// The unit of a table entry: a cluster, or a sector in the old layout.
    unit: u64,
    /// The state field as found, put back on closing: each program has its
    /// own value for "closed" (Parallels Desktop writes "pd17").
    closed: u32,
    flags: u32,
    /// Why this image may not be written, when it may not.
    locked: Option<&'static str>,
    state: Mutex<State>,
}

impl Expanding {
    fn open(path: &Path, write: bool) -> io::Result<Expanding> {
        let file = open_file(path, false)?;
        let len = file.metadata()?.len();
        let mut h = [0u8; 64];
        read_exact_at(&file, 0, &mut h).map_err(ctx(NAME))?;
        let ext = &h[..16] == MAGIC_EXT;
        if !ext && &h[..16] != MAGIC_OLD {
            return Err(fail("not an expanding image"));
        }
        if le32(&h, 16) != 2 {
            return Err(fail("unsupported version"));
        }
        let sectors = if ext { le64(&h, 36) } else { u64::from(le32(&h, 36)) };
        let cluster = u64::from(le32(&h, 28)) * SECTOR;
        let entries = u64::from(le32(&h, 32));
        if cluster == 0 || cluster > MAX_CLUSTER {
            return Err(fail("invalid cluster size"));
        }
        let size = sectors.checked_mul(SECTOR).filter(|&s| s > 0).ok_or_else(|| fail("invalid disk size"))?;
        if size.div_ceil(cluster) > entries {
            return Err(fail("the cluster table is smaller than the disk"));
        }
        let table_end = 64 + entries * 4;
        let data = match u64::from(le32(&h, 48)) * SECTOR {
            0 if !ext => table_end.div_ceil(SECTOR) * SECTOR,
            d => d,
        };
        if table_end > len || data < table_end || (ext && data % cluster != 0) {
            return Err(fail("the cluster table or the data lies outside the file"));
        }
        let unit = if ext { cluster } else { SECTOR };
        let mut used: Vec<u64> = Vec::new();
        let table = read_table(
            NAME,
            size.div_ceil(cluster),
            4,
            |at, buf| read_exact_at(&file, 64 + at, buf).map_err(ctx(NAME)),
            |c| {
                let at = u64::from(le32(c, 0)) * unit;
                if at != 0 {
                    if at < data || at >= len || (at - data) % cluster != 0 {
                        return Err(fail("a cluster lies outside the file or out of place"));
                    }
                    used.try_reserve(1).map_err(|_| fail("the cluster table is too large for the memory there is"))?;
                    used.push(at);
                }
                Ok(at)
            },
        )?;
        if any_overlap(&mut used, |at| (at, cluster)) {
            return Err(fail("two table entries share a cluster"));
        }
        let next = used.last().map_or(data, |&at| at + cluster);
        let in_use = le32(&h, IN_USE_AT as usize);
        let flags = le32(&h, FLAGS_AT as usize);
        // A new disk of Parallels says it is empty until something is written.
        let empty = flags & EMPTY != 0;
        let locked = if in_use == IN_USE {
            Some("the image is in use or was not closed properly; open it in Parallels first")
        } else if le64(&h, 56) != 0 {
            Some("the image carries extra data (such as a change-tracking bitmap) that a write would make wrong")
        } else if empty && !used.is_empty() {
            Some("the image is marked as empty but holds data")
        } else {
            None
        };
        Ok(Expanding {
            file: if write && locked.is_none() { open_file(path, true)? } else { file },
            size,
            cluster,
            unit,
            closed: in_use,
            flags,
            locked,
            state: Mutex::new(State { table, next, marked: false, empty }),
        })
    }

    /// Where cluster `index` is in the file, when this image holds it.
    fn find(&self, index: u64) -> Option<u64> {
        let st = unpoisoned(&self.state);
        usize::try_from(index).ok().and_then(|i| st.table.get(i).copied()).filter(|&at| at != 0)
    }

    fn mark(&self, st: &mut State) -> io::Result<()> {
        if !st.marked {
            write_all_at(&self.file, IN_USE_AT, &IN_USE.to_le_bytes()).map_err(ctx(NAME))?;
            if st.empty {
                let flags = self.flags & !EMPTY;
                write_all_at(&self.file, FLAGS_AT, &flags.to_le_bytes()).map_err(ctx(NAME))?;
                st.empty = false;
            }
            self.file.sync_data().map_err(ctx(NAME))?;
            st.marked = true;
        }
        Ok(())
    }

    /// Writes `chunk` at `within` of cluster `index`. A new cluster starts as
    /// what `below` gives for it.
    fn write(
        &self,
        index: u64,
        within: u64,
        chunk: &[u8],
        below: &dyn Fn(u64, &mut [u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut st = unpoisoned(&self.state);
        self.mark(&mut st)?;
        let i = usize::try_from(index).ok().filter(|&i| i < st.table.len()).ok_or_else(|| fail("write past the table"))?;
        if st.table[i] != 0 {
            return write_all_at(&self.file, st.table[i] + within, chunk).map_err(ctx(NAME));
        }
        let at = st.next;
        let entry = u32::try_from(at / self.unit).map_err(|_| fail("the image cannot grow any further"))?;
        let mut data = vec![0u8; self.cluster as usize];
        let start = index * self.cluster;
        let in_disk = (self.size - start).min(self.cluster) as usize;
        if chunk.len() < in_disk {
            below(start, &mut data[..in_disk])?;
        }
        data[within as usize..within as usize + chunk.len()].copy_from_slice(chunk);
        // Whatever lies past the last cluster (the cluster of a cut) goes.
        set_len(&self.file, at).map_err(ctx(NAME))?;
        set_len(&self.file, at + self.cluster).map_err(ctx(NAME))?;
        write_all_at(&self.file, at, &data).map_err(ctx(NAME))?;
        self.file.sync_data().map_err(ctx(NAME))?;
        write_all_at(&self.file, 64 + index * 4, &entry.to_le_bytes()).map_err(ctx(NAME))?;
        st.table[i] = at;
        st.next = at + self.cluster;
        Ok(())
    }

    fn close(&self) -> io::Result<()> {
        let mut st = unpoisoned(&self.state);
        if st.marked {
            self.file.sync_data().map_err(ctx(NAME))?;
            write_all_at(&self.file, IN_USE_AT, &self.closed.to_le_bytes()).map_err(ctx(NAME))?;
            self.file.sync_data().map_err(ctx(NAME))?;
            st.marked = false;
        }
        Ok(())
    }
}

// ---- the disk: parts and layers ---------------------------------------------

enum Image {
    Expanding(Expanding),
    /// A raw file of the part's bytes.
    Plain(File),
}

struct Part {
    start: u64,
    end: u64,
    /// The top layer first.
    layers: Vec<Image>,
}

impl Part {
    /// Reads at `off` of the part, from layer `level` down.
    fn read(&self, level: usize, off: u64, buf: &mut [u8]) -> io::Result<()> {
        match self.layers.get(level) {
            None => buf.fill(0),
            Some(Image::Plain(f)) => read_padded(f, off, buf).map_err(ctx(NAME))?,
            Some(Image::Expanding(e)) => {
                for p in pieces(off, buf.len(), e.cluster) {
                    let chunk = &mut buf[p.range];
                    match e.find(p.index) {
                        Some(at) => read_padded(&e.file, at + p.within, chunk).map_err(ctx(NAME))?,
                        None => self.read(level + 1, p.pos, chunk)?,
                    }
                }
            }
        }
        Ok(())
    }

    fn write(&self, off: u64, buf: &[u8]) -> io::Result<()> {
        match &self.layers[0] {
            Image::Plain(f) => write_all_at(f, off, buf).map_err(ctx(NAME)),
            Image::Expanding(e) => {
                for p in pieces(off, buf.len(), e.cluster) {
                    e.write(p.index, p.within, &buf[p.range], &|at, data| self.read(1, at, data))?;
                }
                Ok(())
            }
        }
    }
}

struct Disk {
    kind: String,
    size: u64,
    parts: Vec<Part>,
    writable: bool,
    locked: Option<&'static str>,
}

impl Container for Disk {
    fn format(&self) -> String {
        format!("{NAME} ({})", self.kind)
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let n = crate::container::read_len(self.size, offset, buf.len());
        let mut done = 0usize;
        while done < n {
            let pos = offset + done as u64;
            let part = &self.parts[self.parts.partition_point(|p| p.end <= pos)];
            let len = (n - done).min(usize::try_from(part.end - pos).unwrap_or(usize::MAX));
            part.read(0, pos - part.start, &mut buf[done..done + len])?;
            done += len;
        }
        Ok(n)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let n = super::write_span(NAME, self.writable, self.size, offset, buf.len())?;
        if let Some(why) = self.locked {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{NAME}: {why}")));
        }
        let mut done = 0usize;
        while done < n {
            let pos = offset + done as u64;
            let part = &self.parts[self.parts.partition_point(|p| p.end <= pos)];
            let len = (n - done).min(usize::try_from(part.end - pos).unwrap_or(usize::MAX));
            part.write(pos - part.start, &buf[done..done + len])?;
            done += len;
        }
        Ok(n)
    }

    fn flush(&self) -> io::Result<()> {
        // A locked disk has nothing to save, and Windows refuses to flush a
        // file opened only for reading.
        if !self.writable || self.locked.is_some() {
            return Ok(());
        }
        for part in &self.parts {
            match &part.layers[0] {
                Image::Plain(f) => f.sync_data().map_err(ctx(NAME))?,
                Image::Expanding(e) => e.close()?,
            }
        }
        Ok(())
    }
}

impl Drop for Disk {
    fn drop(&mut self) {
        // What cannot be closed stays marked "in use", which is the truth.
        let _ = self.flush();
    }
}

// ---- opening ----------------------------------------------------------------

fn open(path: &Path, write: bool) -> io::Result<Option<Box<dyn Container>>> {
    let boxed = |d: Disk| Some(Box::new(d) as Box<dyn Container>);
    if path.is_dir() {
        let xml = path.join(DESCRIPTOR);
        return if xml.is_file() { open_descriptor(&xml, write).map(boxed) } else { Ok(None) };
    }
    if path.file_name().is_some_and(|n| n.eq_ignore_ascii_case(DESCRIPTOR)) {
        return open_descriptor(path, write).map(boxed);
    }
    // An image that belongs to a disk is never taken on its own: a layer alone
    // shows wrong data, and writing to it would break the layers above.
    if let Some(xml) = descriptor_of(path)? {
        let d = Descriptor::read(&xml)?;
        let name = path.file_name();
        let is_top = d.chain()?.first().is_some_and(|top| {
            d.storages.iter().any(|s| s.image(top).is_some_and(|i| Path::new(&file_part(&i.file)).file_name() == name))
        });
        if !is_top {
            return Err(fail("this file is a snapshot layer of a disk; open its DiskDescriptor.xml instead"));
        }
        return open_descriptor(&xml, write).map(boxed);
    }
    let file = open_file(path, false)?;
    let mut magic = [0u8; 16];
    if file.metadata()?.len() < 64 || read_exact_at(&file, 0, &mut magic).is_err() {
        return Ok(None);
    }
    if &magic != MAGIC_OLD && &magic != MAGIC_EXT {
        return Ok(None);
    }
    drop(file);
    let image = Expanding::open(path, write)?;
    let (size, locked) = (image.size, image.locked);
    Ok(boxed(Disk {
        kind: "expanding".to_string(),
        size,
        parts: vec![Part { start: 0, end: size, layers: vec![Image::Expanding(image)] }],
        writable: write,
        locked,
    }))
}

/// The descriptor beside `path` that names it, when there is one.
fn descriptor_of(path: &Path) -> io::Result<Option<PathBuf>> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(None);
    };
    let xml = dir.join(DESCRIPTOR);
    if !xml.is_file() {
        return Ok(None);
    }
    let d = Descriptor::read(&xml)?;
    let named = d.storages.iter().flat_map(|s| &s.images).any(|i| Path::new(&file_part(&i.file)).file_name() == Some(name));
    Ok(named.then_some(xml))
}

/// A path written by any system, with `/` between its parts.
fn file_part(file: &str) -> String {
    file.replace('\\', "/")
}

/// The file of an image: the one of that name in the folder, else the path as
/// written (asking before anything outside the folder is opened).
fn image_path(xml: &Path, file: &str) -> io::Result<PathBuf> {
    let text = file_part(file);
    let dir = xml.parent().unwrap_or_else(|| Path::new(""));
    let beside = Path::new(&text).file_name().map(|n| dir.join(n));
    let written = (!text.is_empty() && !is_network_path(&text)).then(|| dir.join(&text));
    let found = written
        .filter(|p| p.is_file())
        .or_else(|| beside.filter(|p| p.is_file()))
        .ok_or_else(|| fail("an image named by the descriptor is missing"))?;
    allow_parent(NAME, xml, &found)?;
    Ok(found)
}

fn open_descriptor(xml: &Path, write: bool) -> io::Result<Disk> {
    let d = Descriptor::read(xml)?;
    let chain = d.chain()?;
    let size = d.sectors.checked_mul(SECTOR).filter(|&s| s > 0).ok_or_else(|| fail("invalid disk size"))?;
    let mut parts = Vec::new();
    let mut locked = None;
    // A layer with layers above it must not change under them.
    if d.shots.iter().any(|(_, parent)| *parent == chain[0]) {
        locked = Some("the current state of this disk has snapshots built on it");
    }
    let mut end = 0u64;
    for s in &d.storages {
        if s.start != end || s.end <= s.start || s.end > d.sectors {
            return Err(fail("the parts of the disk leave a gap or overlap"));
        }
        end = s.end;
        let bytes = (s.end - s.start) * SECTOR;
        let mut layers = Vec::new();
        for (level, guid) in chain.iter().enumerate() {
            let image = s.image(guid).ok_or_else(|| fail("a part of the disk has no image for a snapshot"))?;
            let path = image_path(xml, &image.file)?;
            let top = level == 0 && write && locked.is_none();
            if image.plain {
                if level + 1 != chain.len() {
                    return Err(fail("a plain image can only be the first one of a disk"));
                }
                let f = open_file(&path, top)?;
                if top && f.metadata()?.len() < bytes {
                    return Err(fail("a plain image is shorter than its part of the disk"));
                }
                layers.push(Image::Plain(f));
            } else {
                let e = Expanding::open(&path, top)?;
                if e.size < bytes {
                    return Err(fail("an image is smaller than its part of the disk"));
                }
                if level == 0 {
                    locked = locked.or(e.locked);
                }
                layers.push(Image::Expanding(e));
            }
        }
        parts.push(Part { start: s.start * SECTOR, end: s.end * SECTOR, layers });
    }
    if end != d.sectors {
        return Err(fail("the parts of the disk do not cover it"));
    }
    let mut kind = String::from(match parts[0].layers[0] {
        Image::Plain(_) => "plain",
        Image::Expanding(_) => "expanding",
    });
    if parts.len() > 1 {
        kind.push_str(", split");
    }
    if chain.len() > 1 {
        kind.push_str(", with snapshots");
    }
    // Nothing is written through a disk that is locked as a whole.
    Ok(Disk { kind, size, parts, writable: write, locked })
}

// ---- the descriptor ---------------------------------------------------------

struct ImageEntry {
    guid: String,
    plain: bool,
    file: String,
}

struct Storage {
    start: u64,
    end: u64,
    images: Vec<ImageEntry>,
}

impl Storage {
    fn image(&self, guid: &str) -> Option<&ImageEntry> {
        self.images.iter().find(|i| i.guid == guid)
    }
}

struct Descriptor {
    sectors: u64,
    storages: Vec<Storage>,
    /// `(snapshot, its parent)`.
    shots: Vec<(String, String)>,
    top: Option<String>,
}

impl Descriptor {
    fn read(path: &Path) -> io::Result<Descriptor> {
        let file = open_file(path, false)?;
        let len = file.metadata()?.len();
        if len > MAX_XML {
            return Err(fail("the descriptor is too large"));
        }
        let mut text = vec![0u8; len as usize];
        read_exact_at(&file, 0, &mut text).map_err(ctx(NAME))?;
        let text = String::from_utf8(text).map_err(|_| fail("the descriptor is not UTF-8"))?;
        let root = xml::parse(&text).map_err(fail)?;
        if root.name != "Parallels_disk_image" {
            return Err(fail("the descriptor is not of a Parallels disk"));
        }
        let number = |e: &xml::Element, name: &str| {
            e.text_of(name).and_then(|t| t.parse::<u64>().ok()).ok_or_else(|| fail(format!("the descriptor has no valid {name}")))
        };
        let params = root.child("Disk_Parameters").ok_or_else(|| fail("the descriptor has no disk parameters"))?;
        let sectors = number(params, "Disk_size")?;
        if params.child("Encryption").and_then(|e| e.text_of("Engine")).is_some_and(|g| g.chars().any(|c| c.is_ascii_hexdigit() && c != '0')) {
            return Err(fail("encrypted disks are not supported"));
        }
        let mut storages = Vec::new();
        for s in root.child("StorageData").map(|d| d.all("Storage")).into_iter().flatten() {
            let mut images = Vec::new();
            for i in s.all("Image") {
                let plain = match i.text_of("Type") {
                    Some("Plain") => true,
                    Some("Compressed") => false,
                    _ => return Err(fail("an image has an unknown type")),
                };
                images.push(ImageEntry {
                    guid: i.text_of("GUID").ok_or_else(|| fail("an image has no GUID"))?.to_ascii_lowercase(),
                    plain,
                    file: i.text_of("File").ok_or_else(|| fail("an image has no file"))?.to_string(),
                });
            }
            if storages.len() >= MAX_STORAGES || images.len() > MAX_LAYERS * 4 {
                return Err(fail("the descriptor lists too many images"));
            }
            storages.push(Storage { start: number(s, "Start")?, end: number(s, "End")?, images });
        }
        if storages.is_empty() {
            return Err(fail("the descriptor names no image"));
        }
        storages.sort_by_key(|s| s.start);
        let snapshots = root.child("Snapshots");
        let shots = snapshots
            .map(|s| s.all("Shot"))
            .into_iter()
            .flatten()
            .take(MAX_LAYERS * 4)
            .filter_map(|s| Some((s.text_of("GUID")?.to_ascii_lowercase(), s.text_of("ParentGUID")?.to_ascii_lowercase())))
            .collect();
        let top = snapshots.and_then(|s| s.text_of("TopGUID")).map(str::to_ascii_lowercase);
        Ok(Descriptor { sectors, storages, shots, top })
    }

    /// The snapshots that make the current disk, from the top one down.
    fn chain(&self) -> io::Result<Vec<String>> {
        let top = self.top.clone().unwrap_or_else(|| TOP_GUID.to_string());
        let none = |g: &str| g.chars().all(|c| !c.is_ascii_hexdigit() || c == '0');
        if self.shots.is_empty() {
            // No snapshot list: a disk of one image per part.
            return match self.storages[0].images.as_slice() {
                [only] => Ok(vec![only.guid.clone()]),
                _ => Err(fail("the descriptor does not say which image is the current one")),
            };
        }
        let mut chain: Vec<String> = Vec::new();
        let mut at = top;
        while !none(&at) {
            if chain.len() >= MAX_LAYERS || chain.contains(&at) {
                return Err(fail("the chain of snapshots is too long or loops"));
            }
            let parent = self.shots.iter().find(|(g, _)| *g == at).map(|(_, p)| p.clone());
            chain.push(at);
            at = parent.ok_or_else(|| fail("a snapshot of the chain is not listed"))?;
        }
        if chain.is_empty() {
            return Err(fail("the descriptor has no current snapshot"));
        }
        Ok(chain)
    }
}

/// Just enough XML for the descriptor: elements and their text.
mod xml {
    const MAX_DEPTH: usize = 32;

    #[derive(Default)]
    pub struct Element {
        pub name: String,
        pub text: String,
        children: Vec<Element>,
    }

    impl Element {
        pub fn child(&self, name: &str) -> Option<&Element> {
            self.children.iter().find(|c| c.name == name)
        }

        pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> {
            self.children.iter().filter(move |c| c.name == name)
        }

        pub fn text_of(&self, name: &str) -> Option<&str> {
            self.child(name).map(|c| c.text.trim())
        }
    }

    fn unescape(s: &str) -> String {
        s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
    }

    /// The root element of `text`.
    pub fn parse(text: &str) -> Result<Element, &'static str> {
        let mut open: Vec<Element> = vec![Element::default()];
        let mut rest = text.trim_start_matches('\u{feff}');
        while let Some(at) = rest.find('<') {
            if let Some(top) = open.last_mut() {
                top.text.push_str(&unescape(&rest[..at]));
            }
            rest = &rest[at..];
            if let Some(after) = rest.strip_prefix("<!--") {
                rest = &after[after.find("-->").ok_or("the descriptor has an open comment")? + 3..];
                continue;
            }
            let end = rest.find('>').ok_or("the descriptor has an open tag")?;
            let tag = &rest[1..end];
            rest = &rest[end + 1..];
            if tag.starts_with('?') || tag.starts_with('!') {
                continue;
            }
            if let Some(name) = tag.strip_prefix('/') {
                let done = open.pop().filter(|e| e.name == name.trim()).ok_or("the descriptor closes the wrong tag")?;
                open.last_mut().ok_or("the descriptor closes the wrong tag")?.children.push(done);
                continue;
            }
            let empty = tag.ends_with('/');
            let name = tag.trim_end_matches('/').split_ascii_whitespace().next().ok_or("the descriptor has an empty tag")?;
            let e = Element { name: name.to_string(), ..Element::default() };
            if empty {
                open.last_mut().ok_or("the descriptor closes the wrong tag")?.children.push(e);
            } else {
                if open.len() > MAX_DEPTH {
                    return Err("the descriptor is nested too deeply");
                }
                open.push(e);
            }
        }
        match (open.pop(), open.is_empty()) {
            (Some(mut doc), true) if !doc.children.is_empty() => Ok(doc.children.swap_remove(0)),
            _ => Err("the descriptor is cut short"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::imgio::CUT;

    const CS: usize = 4096;
    const DISK: usize = 16 * CS;
    const G1: &str = "{11111111-0000-0000-0000-000000000001}";
    const ROOT: &str = "{00000000-0000-0000-0000-000000000000}";
    /// What Parallels Desktop leaves in the state field of a closed image.
    const PD17: u32 = u32::from_le_bytes(*b"pd17");

    fn put32(h: &mut [u8], o: usize, v: u32) {
        h[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }

    /// An expanding image of 16 clusters that holds `held` (index, byte).
    fn image(ext: bool, held: &[(usize, u8)]) -> Vec<u8> {
        let mut f = vec![0u8; CS];
        f[..16].copy_from_slice(if ext { MAGIC_EXT } else { MAGIC_OLD });
        put32(&mut f, 16, 2);
        put32(&mut f, 28, (CS / 512) as u32);
        put32(&mut f, 32, 16);
        put32(&mut f, 36, (DISK / 512) as u32);
        put32(&mut f, 44, PD17);
        put32(&mut f, 48, (CS / 512) as u32);
        for (n, &(index, byte)) in held.iter().enumerate() {
            let cluster = n + 1;
            let entry = if ext { cluster } else { cluster * CS / 512 };
            put32(&mut f, 64 + index * 4, entry as u32);
            f.resize((cluster + 1) * CS, byte);
        }
        f
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Dir {
            let d = std::env::temp_dir().join(format!("rawfs-prl-unit-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
        fn put(&self, name: &str, data: &[u8]) -> PathBuf {
            let p = self.0.join(name);
            std::fs::write(&p, data).unwrap();
            p
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    type Images<'a> = &'a [(&'a str, &'a str, &'a str)];

    /// A descriptor: `parts` of (first sector, past the last, (GUID, type, file)).
    fn descriptor(sectors: usize, parts: &[(usize, usize, Images)], shots: &[(&str, &str)]) -> String {
        let storages: String = parts
            .iter()
            .map(|(a, b, images)| {
                let images: String = images
                    .iter()
                    .map(|(g, t, f)| format!("<Image><GUID>{g}</GUID><Type>{t}</Type><File>{f}</File></Image>"))
                    .collect();
                format!("<Storage><Start>{a}</Start><End>{b}</End><Blocksize>8</Blocksize>{images}</Storage>")
            })
            .collect();
        let shots: String =
            shots.iter().map(|(g, p)| format!("<Shot><GUID>{g}</GUID><ParentGUID>{p}</ParentGUID></Shot>")).collect();
        format!(
            "\u{feff}<?xml version='1.0' encoding='UTF-8'?>\n<!-- test -->\n<Parallels_disk_image Version=\"1.0\">\
             <Disk_Parameters><Disk_size>{sectors}</Disk_size><Encryption><Engine>{ROOT}</Engine></Encryption></Disk_Parameters>\
             <StorageData>{storages}</StorageData><Snapshots>{shots}</Snapshots></Parallels_disk_image>"
        )
    }

    fn open_it(p: &Path, write: bool) -> io::Result<Box<dyn Container>> {
        open(p, write)?.ok_or_else(|| io::Error::other("not Parallels"))
    }

    fn whole(c: &dyn Container) -> Vec<u8> {
        let mut b = vec![0u8; c.size() as usize];
        assert_eq!(c.read_at(0, &mut b).unwrap(), b.len());
        b
    }

    fn refuses(c: &dyn Container, why: &str) {
        let e = c.write_at(0, b"x").unwrap_err().to_string();
        assert!(e.contains(why), "{e}");
        c.flush().unwrap();
    }

    #[test]
    fn both_layouts_read_grow_and_close() {
        for ext in [false, true] {
            let d = Dir::new(&format!("layout{ext}"));
            let p = d.put("a.hds", &image(ext, &[(1, 0xAB)]));
            let c = open_it(&p, true).unwrap();
            assert_eq!((c.format().as_str(), c.size()), ("Parallels (expanding)", DISK as u64));
            let mut want = vec![0u8; DISK];
            want[CS..2 * CS].fill(0xAB);
            assert!(whole(&*c) == want);
            // Across two clusters, one held and one new.
            assert_eq!(c.write_at(2 * CS as u64 - 3, b"hello!").unwrap(), 6);
            want[2 * CS - 3..2 * CS + 3].copy_from_slice(b"hello!");
            assert!(whole(&*c) == want);
            assert_eq!(le32(&std::fs::read(&p).unwrap(), 44), IN_USE, "marked while writes are pending");
            c.flush().unwrap();
            let f = std::fs::read(&p).unwrap();
            assert_eq!((le32(&f, 44), f.len()), (PD17, 3 * CS));
            assert_eq!(le32(&f, 64 + 8), if ext { 2 } else { 16 });
            drop(c);
            assert!(whole(&*open_it(&p, false).unwrap()) == want);
        }
    }

    #[test]
    fn images_that_must_not_change_are_read_only() {
        let d = Dir::new("locked");
        for (tag, at, value, why) in [("open", 44, IN_USE, "in use"), ("extra", 56, 8, "extra data"), ("empty", 52, 1, "empty but holds data")] {
            let mut f = image(true, &[(0, 7)]);
            put32(&mut f, at, value);
            let p = d.put(&format!("{tag}.hds"), &f);
            let c = open_it(&p, true).unwrap();
            assert_eq!(whole(&*c)[0], 7);
            refuses(&*c, why);
            drop(c);
            assert!(std::fs::read(&p).unwrap() == f, "{tag}: the file changed");
        }
    }

    #[test]
    fn a_new_empty_disk_takes_writes() {
        let d = Dir::new("new");
        let mut f = image(false, &[]);
        put32(&mut f, 52, EMPTY);
        let p = d.put("n.hds", &f);
        let c = open_it(&p, true).unwrap();
        c.write_at(0, b"first").unwrap();
        drop(c);
        let f = std::fs::read(&p).unwrap();
        assert_eq!((le32(&f, 44), le32(&f, 52)), (PD17, 0));
        assert_eq!(&whole(&*open_it(&p, false).unwrap())[..5], b"first");
    }

    #[test]
    fn layers_and_parts() {
        let d = Dir::new("layers");
        let half = DISK / 2 / 512;
        // Each part is half the disk: a plain base and one snapshot above it.
        let part = |held: &[(usize, u8)]| {
            let mut f = image(true, held);
            put32(&mut f, 32, 8);
            put32(&mut f, 36, half as u32);
            f
        };
        d.put("base0", &vec![1u8; DISK / 2]);
        d.put("base1", &vec![2u8; DISK / 2]);
        let top0 = d.put("top0.hds", &part(&[(3, 9)]));
        d.put("top1.hds", &part(&[]));
        let first: Images = &[(TOP_GUID, "Compressed", "C:\\elsewhere\\top0.hds"), (G1, "Plain", "base0")];
        let second: Images = &[(TOP_GUID, "Compressed", "top1.hds"), (G1, "Plain", "base1")];
        let parts = [(0, half, first), (half, 2 * half, second)];
        let xml = d.put(DESCRIPTOR, descriptor(2 * half, &parts, &[(TOP_GUID, G1), (G1, ROOT)]).as_bytes());

        let mut want = vec![1u8; DISK];
        want[DISK / 2..].fill(2);
        want[3 * CS..4 * CS].fill(9);
        for from in [&d.0, &xml, &top0] {
            let c = open_it(from, false).unwrap();
            assert_eq!(c.format(), "Parallels (expanding, split, with snapshots)");
            assert!(whole(&*c) == want);
        }
        let c = open_it(&d.0, true).unwrap();
        let at = DISK / 2 - 5;
        c.write_at(at as u64, b"both parts").unwrap();
        want[at..at + 10].copy_from_slice(b"both parts");
        assert!(whole(&*c) == want);
        drop(c);
        assert!(whole(&*open_it(&xml, false).unwrap()) == want);
        assert!(std::fs::read(d.0.join("base0")).unwrap() == vec![1u8; DISK / 2], "the lower layer is untouched");

        // The same folder rolled back to the base: it has a snapshot above it.
        let text = std::fs::read_to_string(&xml).unwrap();
        std::fs::write(&xml, text.replace("<Snapshots>", &format!("<Snapshots><TopGUID>{G1}</TopGUID>"))).unwrap();
        let c = open_it(&xml, true).unwrap();
        assert_eq!(c.format(), "Parallels (plain, split)");
        refuses(&*c, "snapshots built on it");
        // Folder, descriptor and image are one disk for the claim of a writer.
        for member in [&d.0, &xml, &top0] {
            assert_eq!(crate::container::parallels_folder(member), Some(d.0.clone()));
        }
        assert!(crate::container::parallels_folder(&d.0.join("base0")).is_none());
        // And a layer file alone is not a disk.
        let e = open_it(&top0, false).err().unwrap().to_string();
        assert!(e.contains("snapshot layer"), "{e}");
    }

    #[test]
    fn damage_is_refused_with_the_reason() {
        let d = Dir::new("damage");
        let with = |at: usize, v: u32| {
            let mut f = image(true, &[(0, 1), (1, 2)]);
            put32(&mut f, at, v);
            f
        };
        let mut short = image(true, &[(0, 1)]);
        short.truncate(100);
        for (tag, data) in [
            ("version", with(16, 3)),
            ("cluster0", with(28, 0)),
            ("clusterhuge", with(28, u32::MAX)),
            ("entries", with(32, 3)),
            ("size", with(36, 0)),
            ("data", with(48, 3)),
            ("shared", with(68, 1)),
            ("outside", with(72, 1000)),
            ("short", short),
        ] {
            let p = d.put(&format!("{tag}.hds"), &data);
            let e = open_it(&p, false).err().unwrap_or_else(|| panic!("{tag} opened"));
            assert!(e.to_string().starts_with("Parallels: "), "{tag}: {e}");
        }
        d.put("a.hds", &image(true, &[]));
        let good: Images = &[(TOP_GUID, "Compressed", "a.hds")];
        let ok = descriptor(DISK / 512, &[(0, DISK / 512, good)], &[(TOP_GUID, ROOT)]);
        let xml = d.put(DESCRIPTOR, ok.as_bytes());
        open_it(&xml, false).unwrap();
        for (tag, text) in [
            ("gap", ok.replace("<Start>0<", "<Start>8<")),
            ("cover", ok.replace("<End>128<", "<End>120<")),
            ("big", ok.replace("128", "99999999999999999")),
            ("type", ok.replace("Compressed", "Other")),
            ("missing", ok.replace("a.hds", "b.hds")),
            ("crypt", ok.replace(&format!("<Engine>{ROOT}"), "<Engine>{aa}")),
            ("loop", ok.replace(&format!("<ParentGUID>{ROOT}"), &format!("<ParentGUID>{TOP_GUID}"))),
            ("cut", ok[..ok.len() / 2].to_string()),
            ("other", "<a></a>".to_string()),
            ("deep", "<a>".repeat(100_000)),
        ] {
            std::fs::write(&xml, text).unwrap();
            let e = open_it(&xml, false).err().unwrap_or_else(|| panic!("{tag} opened"));
            assert!(e.to_string().starts_with("Parallels: "), "{tag}: {e}");
        }
    }

    /// A power cut after every write: each sector is the old one or the new
    /// one, and an image left open is not written to again.
    #[test]
    fn power_cut_after_every_write() {
        for ext in [false, true] {
            let d = Dir::new(&format!("cut{ext}"));
            let pristine = image(ext, &[(2, 0xAB)]);
            let p = d.put("a.hds", &pristine);
            let old = whole(&*open_it(&p, false).unwrap());
            let writes = [(5 * CS + 5, vec![3u8; 2 * CS]), (2 * CS + 100, vec![4u8; 2 * CS]), (DISK - 10, vec![5u8; 10])];
            let mut new = old.clone();
            for (at, data) in &writes {
                new[*at..*at + data.len()].copy_from_slice(data);
            }
            for cut in 0.. {
                assert!(cut < 100, "never finished");
                std::fs::write(&p, &pristine).unwrap();
                let c = open_it(&p, true).unwrap();
                CUT.with(|c| c.set(Some(cut)));
                let done = writes.iter().all(|(at, data)| c.write_at(*at as u64, data).is_ok()) && c.flush().is_ok();
                CUT.with(|c| c.set(Some(0)));
                drop(c);
                CUT.with(|c| c.set(None));
                let c = open_it(&p, true).unwrap_or_else(|e| panic!("cut {cut}: {e}"));
                let after = whole(&*c);
                for s in 0..DISK / 512 {
                    let r = s * 512..(s + 1) * 512;
                    assert!(after[r.clone()] == old[r.clone()] || after[r.clone()] == new[r], "cut {cut}: sector {s}");
                }
                if done {
                    assert!(after == new);
                    break;
                }
                if le32(&std::fs::read(&p).unwrap(), 44) == IN_USE {
                    refuses(&*c, "in use");
                }
            }
        }
    }

    /// qemu-img as the judge: it reads what we read, and accepts and reads
    /// back what we wrote.
    #[test]
    fn qemu_agrees() {
        let run = |args: &[&str]| std::process::Command::new(args[0]).args(&args[1..]).output().ok().filter(|o| o.status.success());
        if run(&["qemu-io", "--version"]).is_none() {
            return;
        }
        let d = Dir::new("qemu");
        let p = d.0.join("q.hds");
        let raw = d.0.join("q.raw");
        let (p, raw) = (p.to_str().unwrap(), raw.to_str().unwrap());
        for cluster in ["64k", "1M"] {
            let size = format!("cluster_size={cluster}");
            run(&["qemu-img", "create", "-q", "-f", "parallels", "-o", &size, p, "8M"]).expect("create");
            run(&["qemu-io", "-f", "parallels", "-c", "write -P 90 3M 200k", p]).expect("write");
            let c = open_it(Path::new(p), true).unwrap();
            let mut want = whole(&*c);
            assert_eq!(want.iter().filter(|&&b| b == 90).count(), 200 * 1024);
            for (at, len) in [(0usize, 700usize), (3 << 20, 100_000), ((8 << 20) - 10, 10), (5_000_000, 1_500_000)] {
                let data = vec![(len % 251) as u8; len];
                c.write_at(at as u64, &data).unwrap();
                want[at..at + len].copy_from_slice(&data);
            }
            drop(c);
            run(&["qemu-img", "check", "-f", "parallels", p]).expect("check");
            run(&["qemu-img", "convert", "-f", "parallels", "-O", "raw", p, raw]).expect("convert");
            assert!(std::fs::read(raw).unwrap() == want, "{cluster}: qemu reads another disk");
        }
    }
}

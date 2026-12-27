//! Apple sparse disk images: the `.sparsebundle` folder (a table of band
//! files) and the `.sparseimage` file (`sprs`: a band table and the bands
//! one after the other). Bands that are not there read as zeros; both are
//! written in place, a band at a time.
//!
//! Crash order. Bundle: every change is a write inside one band file (a new
//! band file is made at its full size first, so it reads as zeros until
//! data is in it). Image: a new band is added at the end of the file and
//! made durable before its entry in the table is written, so a cut leaves
//! either no band (zeros) or the whole new one.

use super::imgio::{Lru, cut_point, pieces, read_exact_at, set_len, write_all_at};
use crate::sync_util::unpoisoned;
use super::dmg::{be32, plist};
use super::imgio::read_padded;
use super::imgio::bad;
use super::{Container, Probe};
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard};

pub(super) const PROBE: Probe = Probe {
    name: "Sparse bundle / sparse image",
    extensions: &["sparsebundle", "sparseimage"],
    writable: true,
    open,
};

const SECTOR: u64 = 512;
const BUNDLE_TYPE: &str = "com.apple.diskimage.sparsebundle";
const MAX_BAND: u64 = 1 << 30;
const MAX_DISK: u64 = 1 << 50;
const MAX_BANDS: u64 = 1 << 22;
const IMAGE_HEADER: u64 = 4096;
const TABLE_AT: u64 = 64;
const MAX_INFO: u64 = 1 << 20;

fn open(path: &Path, write: bool) -> io::Result<Option<Box<dyn Container>>> {
    if path.is_dir() {
        return open_bundle(path, write);
    }
    if path.file_name().is_some_and(|n| n == "Info.plist") {
        if let Some(dir) = path.parent() {
            return open_bundle(dir, write);
        }
        return Ok(None);
    }
    open_image(path, write)
}

// ---- sparse bundle ----------------------------------------------------

/// The read of an image cut into bands: `one` fills the part of band `idx`
/// that starts `within` it.
fn read_bands(
    size: u64,
    offset: u64,
    buf: &mut [u8],
    band: u64,
    mut one: impl FnMut(u64, u64, &mut [u8]) -> io::Result<()>,
) -> io::Result<usize> {
    if offset >= size {
        return Ok(0);
    }
    let want = super::read_len(size, offset, buf.len());
    for p in pieces(offset, want, band) {
        one(p.index, p.within, &mut buf[p.range])?;
    }
    Ok(want)
}

struct Bundle {
    dir: PathBuf,
    version: i64,
    band: u64,
    size: u64,
    write: bool,
    dirty: Mutex<BTreeSet<u64>>,
    /// Bands open for reading (a large disk is read many times per band).
    open: Mutex<Lru<Arc<File>>>,
    flushing: Mutex<()>,
    /// One writer at a time: pieces of two writes never mix in a band.
    writing: Mutex<()>,
}

/// Most band files kept open at a time.
const MAX_OPEN_BANDS: usize = 64;

fn open_bundle(dir: &Path, write: bool) -> io::Result<Option<Box<dyn Container>>> {
    const WHAT: &str = "Sparse bundle";
    let Ok(file) = File::open(dir.join("Info.plist")) else {
        return Ok(None);
    };
    let len = file.metadata()?.len();
    if len > MAX_INFO {
        return Ok(None);
    }
    let mut text = vec![0u8; len as usize];
    read_exact_at(&file, 0, &mut text)?;
    let Ok(info) = plist::parse(&text) else {
        return Ok(None);
    };
    if info.get("diskimage-bundle-type").and_then(plist::Value::as_str) != Some(BUNDLE_TYPE) {
        return Ok(None);
    }
    let int = |key: &str| info.get(key).and_then(plist::Value::as_int);
    let version = int("bundle-backing-version")
        .or_else(|| int("bundle-backingstore-version"))
        .unwrap_or(1);
    if !(1..=2).contains(&version) {
        return Err(bad(WHAT, "unsupported bundle version"));
    }
    let band = int("band-size").and_then(|v| u64::try_from(v).ok());
    let size = int("size").and_then(|v| u64::try_from(v).ok());
    let (Some(band), Some(size)) = (band, size) else {
        return Err(bad(WHAT, "Info.plist has no valid size and band size"));
    };
    if band == 0 || band % SECTOR != 0 || band > MAX_BAND {
        return Err(bad(WHAT, "unsupported band size"));
    }
    if size % SECTOR != 0 || size > MAX_DISK {
        return Err(bad(WHAT, "unsupported disk size"));
    }
    Ok(Some(Box::new(Bundle {
        dir: dir.to_path_buf(),
        version,
        band,
        size,
        write,
        dirty: Mutex::new(BTreeSet::new()),
        open: Mutex::new(Lru::new(MAX_OPEN_BANDS)),
        flushing: Mutex::default(),
        writing: Mutex::default(),
    })))
}

impl Bundle {
    fn band_path(&self, idx: u64) -> PathBuf {
        self.dir.join("bands").join(format!("{idx:x}"))
    }

    /// The part of band `idx` the disk has (the last band can be short).
    fn band_len(&self, idx: u64) -> u64 {
        self.band.min(self.size - idx * self.band)
    }

    /// The band file when it exists. A missing one is asked for again the
    /// next time: a write may make it.
    fn band_for_read(&self, idx: u64) -> io::Result<Option<Arc<File>>> {
        if let Some(f) = unpoisoned(&self.open).get(idx) {
            return Ok(Some(f.clone()));
        }
        let file = match File::open(self.band_path(idx)) {
            Ok(f) => Arc::new(f),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        unpoisoned(&self.open).put(idx, file.clone());
        Ok(Some(file))
    }

    /// The band file, made (full size, so it reads as zeros) when it is not
    /// there.
    fn band_for_write(&self, idx: u64) -> io::Result<File> {
        let path = self.band_path(idx);
        let rw = || OpenOptions::new().read(true).write(true).open(&path);
        match rw() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            other => return other,
        }
        cut_point()?;
        match std::fs::create_dir(self.dir.join("bands")) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        cut_point()?;
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(f) => {
                set_len(&f, self.band_len(idx))?;
                Ok(f)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => rw(),
            Err(e) => Err(e),
        }
    }
}

impl Container for Bundle {
    fn format(&self) -> String {
        format!("Sparse bundle (v{})", self.version)
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        read_bands(self.size, offset, buf, self.band, |idx, within, out| {
            match self.band_for_read(idx)? {
                Some(f) => read_padded(&f, within, out),
                None => {
                    out.fill(0);
                    Ok(())
                }
            }
        })
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if !self.write {
            return Err(super::opened_read_only("Sparse bundle"));
        }
        super::check_span("Sparse bundle", self.size, offset, buf.len())?;
        let _writing = unpoisoned(&self.writing);
        for p in pieces(offset, buf.len(), self.band) {
            let (idx, within) = (p.index, p.within);
            let n = p.range.len();
            let part = &buf[p.range];
            let file = self.band_for_write(idx)?;
            if file.metadata()?.len() < within + n as u64 {
                set_len(&file, self.band_len(idx))?;
            }
            write_all_at(&file, within, part)?;
            unpoisoned(&self.dirty).insert(idx);
        }
        Ok(buf.len())
    }

    fn flush(&self) -> io::Result<()> {
        if !self.write {
            return Ok(());
        }
        // Not synced under the lock of `dirty`: writers go on meanwhile. One
        // flush at a time, so none answers before what it saw is on disk.
        let _flushing = unpoisoned(&self.flushing);
        let dirty = std::mem::take(&mut *unpoisoned(&self.dirty));
        let synced = dirty.iter().try_for_each(|&idx| {
            OpenOptions::new().write(true).open(self.band_path(idx))?.sync_data()
        });
        if synced.is_err() {
            unpoisoned(&self.dirty).extend(dirty);
        }
        synced?;
        // Made files are only there after a power cut once the folder is
        // written too (not every system lets a folder be opened).
        if let Ok(d) = File::open(self.dir.join("bands")) {
            let _ = d.sync_all();
        }
        Ok(())
    }
}

// ---- sparse image -----------------------------------------------------

struct Image {
    path: PathBuf,
    write: bool,
    band: u64,
    size: u64,
    /// Read by any number at a time; written only to move to a new file or
    /// to record a new band.
    state: RwLock<State>,
    /// Held by the one writer at a time.
    writing: Mutex<()>,
}

struct State {
    file: File,
    /// The header: 64 bytes, the band table, zeros to a multiple of 4096.
    /// It is as small as the bands in the file need, and grows by 4096.
    header: u64,
    /// For every band of the disk: its place in the file plus one, 0 for none.
    slot: Vec<u32>,
    /// The first place past every band in the file.
    next: u64,
}

impl State {
    fn capacity(&self) -> u64 {
        (self.header - TABLE_AT) / 4
    }

    fn slot_at(&self, band: u64, slot: u32) -> u64 {
        self.header + (u64::from(slot) - 1) * band
    }
}

/// The band table of a header `header` bytes long, if the file is one: its
/// entries are numbers of bands of the disk, the bands the file holds follow
/// the header, and what the table does not use is zero.
/// The band table of an image whose header has one of the lengths up to
/// `longest`: the smallest one that makes the file add up. The table is read
/// once, however many lengths are tried.
fn read_table(file: &File, len: u64, longest: u64, band: u64, bands: u64) -> Option<State> {
    let mut table = vec![0u8; usize::try_from(longest.min(len).saturating_sub(TABLE_AT)).ok()?];
    read_exact_at(file, TABLE_AT, &mut table).ok()?;
    let values: Vec<u32> = table.chunks_exact(4).map(|c| be32(c, 0)).collect();
    // The first slot no table can hold: a band out of range or named twice.
    let mut seen = vec![false; usize::try_from(bands).ok()?];
    let first_bad = values
        .iter()
        .position(|&v| {
            v != 0
                && seen
                    .get_mut(v as usize - 1)
                    .is_none_or(|s| std::mem::replace(s, true))
        })
        .unwrap_or(values.len()) as u64;
    let (mut last, mut scanned) = (None, 0usize);
    let mut header = IMAGE_HEADER;
    while header <= longest {
        let used = len.checked_sub(header)?.div_ceil(band);
        let slots = ((header - TABLE_AT) / 4) as usize;
        let new = values.get(scanned..slots)?;
        if let Some(i) = new.iter().rposition(|&v| v != 0) {
            last = Some(scanned + i);
        }
        scanned = slots;
        // every band of the file has a slot, and nothing lies past them
        if TABLE_AT + 4 * used <= header && used <= first_bad && last.is_none_or(|l| (l as u64) < used) {
            let mut slot = vec![0u32; seen.len()];
            for (s, &v) in values.iter().take(used as usize).enumerate() {
                if v != 0 {
                    slot[v as usize - 1] = s as u32 + 1;
                }
            }
            return Some(State {
                file: file.try_clone().ok()?,
                header,
                slot,
                next: used,
            });
        }
        header += IMAGE_HEADER;
    }
    None
}

fn open_image(path: &Path, write: bool) -> io::Result<Option<Box<dyn Container>>> {
    const WHAT: &str = "Sparse image";
    let Ok(file) = File::open(path) else {
        return Ok(None);
    };
    let len = file.metadata()?.len();
    let mut head = [0u8; 64];
    if len < head.len() as u64 {
        return Ok(None);
    }
    read_exact_at(&file, 0, &mut head)?;
    if &head[..4] != b"sprs" {
        return Ok(None);
    }
    if be32(&head, 4) != 3 {
        return Err(bad(WHAT, "unsupported version"));
    }
    let per_band = u64::from(be32(&head, 8));
    let sectors = u64::from(be32(&head, 16));
    if per_band == 0 || sectors == 0 || per_band * SECTOR > MAX_BAND {
        return Err(bad(WHAT, "damaged header"));
    }
    let band = per_band * SECTOR;
    let bands = sectors.div_ceil(per_band);
    if bands > MAX_BANDS {
        return Err(bad(WHAT, "too many bands"));
    }
    // The header is as long as the bands in the file need: the smallest one
    // that makes the file add up.
    let longest = (TABLE_AT + 4 * bands.min(len / band + 1)).div_ceil(IMAGE_HEADER) * IMAGE_HEADER;
    let Some(mut state) = read_table(&file, len, longest.max(IMAGE_HEADER), band, bands) else {
        return Err(bad(WHAT, "damaged band table"));
    };
    if write {
        state.file = OpenOptions::new().read(true).write(true).open(path)?;
    }
    Ok(Some(Box::new(Image {
        path: path.to_path_buf(),
        write,
        band,
        size: sectors * SECTOR,
        state: RwLock::new(state),
        writing: Mutex::new(()),
    })))
}

impl Image {
    fn shared(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes room for one more band in the table: the file is copied with a
    /// longer header to a new file that replaces it at once, so a cut leaves
    /// the old file or the new one.
    /// The caller holds `writing`.
    fn grow(&self) -> io::Result<()> {
        let st = self.shared();
        let mut name = self.path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        name.push(".grow");
        let tmp = self.path.with_file_name(name);
        let _ = std::fs::remove_file(&tmp);
        cut_point()?;
        let new = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        let len = st.file.metadata()?.len();
        let mut buf = vec![0u8; 1 << 20];
        let mut at = 0u64;
        while at < len {
            let n = buf.len().min((len - at) as usize);
            read_exact_at(&st.file, at, &mut buf[..n])?;
            // The new header: the old one and 4096 more bytes of zeros.
            let to = if at < st.header { at } else { at + IMAGE_HEADER };
            let n = if at < st.header { n.min((st.header - at) as usize) } else { n };
            write_all_at(&new, to, &buf[..n])?;
            at += n as u64;
        }
        write_all_at(&new, st.header, &[0u8; IMAGE_HEADER as usize])?;
        cut_point()?;
        new.sync_all()?;
        cut_point()?;
        drop(st);
        let mut st = self.state.write().unwrap_or_else(PoisonError::into_inner);
        std::fs::rename(&tmp, &self.path)?;
        let dir = self.path.parent().filter(|d| !d.as_os_str().is_empty());
        if let Ok(d) = File::open(dir.unwrap_or(Path::new("."))) {
            let _ = d.sync_all();
        }
        st.file = new;
        st.header += IMAGE_HEADER;
        Ok(())
    }
}

impl Container for Image {
    fn format(&self) -> String {
        "Sparse image".to_string()
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let st = self.shared();
        read_bands(self.size, offset, buf, self.band, |idx, within, out| {
            match st.slot.get(idx as usize).copied().unwrap_or(0) {
                0 => {
                    out.fill(0);
                    Ok(())
                }
                slot => read_padded(&st.file, st.slot_at(self.band, slot) + within, out),
            }
        })
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        if !self.write {
            return Err(super::opened_read_only("Sparse image"));
        }
        super::check_span("Sparse image", self.size, offset, buf.len())?;
        let _writing = unpoisoned(&self.writing);
        for p in pieces(offset, buf.len(), self.band) {
            let (idx, within) = (p.index as usize, p.within);
            let part = &buf[p.range];
            let st = self.shared();
            let known = st.slot.get(idx).copied().unwrap_or(0);
            if known != 0 {
                write_all_at(&st.file, st.slot_at(self.band, known) + within, part)?;
                continue;
            }
            let full = st.next >= st.capacity();
            drop(st);
            if full {
                self.grow()?;
            }
            // Only this writer changes the state, so it is read and then
            // written; readers never look past the bands recorded.
            let st = self.shared();
            let slot = st.next as u32 + 1;
            let start = st.slot_at(self.band, slot);
            // Whatever a cut left past the bands is dropped: the new band
            // starts as zeros.
            set_len(&st.file, start)?;
            set_len(&st.file, start + self.band)?;
            write_all_at(&st.file, start + within, part)?;
            cut_point()?;
            st.file.sync_data()?;
            write_all_at(&st.file, TABLE_AT + u64::from(slot - 1) * 4, &(idx as u32 + 1).to_be_bytes())?;
            drop(st);
            let mut st = self.state.write().unwrap_or_else(PoisonError::into_inner);
            st.slot[idx] = slot;
            st.next += 1;
        }
        Ok(buf.len())
    }

    fn flush(&self) -> io::Result<()> {
        if self.write {
            self.shared().file.sync_data()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::imgio::CUT;

    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Dir {
            let p = std::env::temp_dir().join(format!("rawfs-sparse-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Dir(p)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn bundle(dir: &Path, band: u64, size: u64, version: u32) {
        std::fs::create_dir_all(dir.join("bands")).unwrap();
        let info = format!(
            "<?xml version=\"1.0\"?>\n<plist version=\"1.0\">\n<dict>\n<key>band-size</key>\n<integer>{band}</integer>\n<key>bundle-backing-version</key>\n<integer>{version}</integer>\n<key>diskimage-bundle-type</key>\n<string>{BUNDLE_TYPE}</string>\n<key>size</key>\n<integer>{size}</integer>\n</dict>\n</plist>\n"
        );
        std::fs::write(dir.join("Info.plist"), info).unwrap();
        std::fs::write(dir.join("token"), b"").unwrap();
    }

    fn pattern(n: usize, seed: u8) -> Vec<u8> {
        (0..n).map(|i| (i as u8).wrapping_mul(13).wrapping_add(seed)).collect()
    }

    fn all(c: &dyn Container) -> Vec<u8> {
        let mut v = vec![0u8; c.size() as usize];
        assert_eq!(c.read_at(0, &mut v).unwrap(), v.len());
        v
    }

    #[test]
    fn bundle_reads_missing_bands_as_zeros_and_writes_in_place() {
        let d = Dir::new("b1");
        bundle(&d.0, 8192, 40_960, 2);
        std::fs::write(d.0.join("bands/1"), pattern(8192, 1)).unwrap();
        std::fs::write(d.0.join("bands/4"), pattern(100, 9)).unwrap();
        let c = open(&d.0, true).unwrap().unwrap();
        assert_eq!(c.format(), "Sparse bundle (v2)");
        assert_eq!(c.size(), 40_960);
        let v = all(c.as_ref());
        assert!(v[..8192].iter().all(|&b| b == 0));
        assert_eq!(&v[8192..16384], &pattern(8192, 1)[..]);
        assert_eq!(&v[32768..32868], &pattern(100, 9)[..]);
        assert!(v[32868..].iter().all(|&b| b == 0));
        // The Info.plist path opens the same bundle.
        assert!(open(&d.0.join("Info.plist"), false).unwrap().is_some());
        // A write over three bands makes the missing ones.
        let data = pattern(20_000, 77);
        assert_eq!(c.write_at(5000, &data).unwrap(), 20_000);
        c.flush().unwrap();
        let v2 = all(c.as_ref());
        assert_eq!(&v2[5000..25_000], &data[..]);
        assert_eq!(&v2[..5000], &v[..5000]);
        assert_eq!(&v2[25_000..], &v[25_000..]);
        assert!(d.0.join("bands/0").exists() && d.0.join("bands/2").exists());
        assert!(c.write_at(c.size() - 1, &[1, 2]).is_err());
        assert!(open(&d.0, false).unwrap().unwrap().write_at(0, b"x").is_err());
    }

    #[test]
    fn bundle_checks_info_plist() {
        let d = Dir::new("b2");
        assert!(open(&d.0, false).unwrap().is_none());
        std::fs::write(d.0.join("Info.plist"), b"<plist><dict></dict></plist>").unwrap();
        assert!(open(&d.0, false).unwrap().is_none());
        for (band, size, ver) in [(0u64, 4096u64, 2u32), (100, 4096, 2), (4096, 100, 2), (4096, 4096, 9), (u64::MAX / 2, 4096, 1)] {
            bundle(&d.0, band, size, ver);
            let e = open(&d.0, false).err().unwrap();
            assert!(e.to_string().starts_with("Sparse bundle: "), "{e}");
        }
    }

    /// The disk after the writes, sector by sector: old or new.
    fn old_or_new(now: &[u8], old: &[u8], new: &[u8]) -> bool {
        now.chunks(512)
            .zip(old.chunks(512).zip(new.chunks(512)))
            .all(|(n, (o, w))| n == o || n == w)
    }

    #[test]
    fn bundle_power_cuts_leave_old_or_new() {
        let base = Dir::new("b3");
        bundle(&base.0, 4096, 16_384, 2);
        std::fs::write(base.0.join("bands/1"), pattern(4096, 5)).unwrap();
        let old = all(open(&base.0, false).unwrap().unwrap().as_ref());
        let data = pattern(9000, 3);
        let mut new = old.clone();
        new[3000..12_000].copy_from_slice(&data);
        for cut in 0..40 {
            let d = Dir::new("b3c");
            bundle(&d.0, 4096, 16_384, 2);
            std::fs::write(d.0.join("bands/1"), pattern(4096, 5)).unwrap();
            let c = open(&d.0, true).unwrap().unwrap();
            CUT.with(|x| x.set(Some(cut)));
            let r = c.write_at(3000, &data);
            CUT.with(|x| x.set(None));
            let now = all(open(&d.0, false).unwrap().unwrap().as_ref());
            assert!(old_or_new(&now, &old, &new), "cut {cut}");
            if r.is_ok() {
                assert_eq!(now, new);
                break;
            }
        }
    }

    fn image(path: &Path, per_band: u32, sectors: u32, bands: &[(u32, Vec<u8>)]) {
        let mut f = vec![0u8; IMAGE_HEADER as usize];
        f[..4].copy_from_slice(b"sprs");
        f[4..8].copy_from_slice(&3u32.to_be_bytes());
        f[8..12].copy_from_slice(&per_band.to_be_bytes());
        f[12..16].copy_from_slice(&1u32.to_be_bytes());
        f[16..20].copy_from_slice(&sectors.to_be_bytes());
        for (slot, (disk, data)) in bands.iter().enumerate() {
            f[64 + slot * 4..68 + slot * 4].copy_from_slice(&(disk + 1).to_be_bytes());
            let mut band = data.clone();
            band.resize(per_band as usize * 512, 0);
            f.extend_from_slice(&band);
        }
        std::fs::write(path, f).unwrap();
    }

    #[test]
    fn image_reads_and_allocates_bands() {
        let d = Dir::new("i1");
        let p = d.0.join("x.sparseimage");
        image(&p, 8, 64, &[(3, pattern(4096, 1)), (0, pattern(4096, 2))]);
        let c = open(&p, true).unwrap().unwrap();
        assert_eq!(c.format(), "Sparse image");
        assert_eq!(c.size(), 64 * 512);
        let v = all(c.as_ref());
        assert_eq!(&v[..4096], &pattern(4096, 2)[..]);
        assert_eq!(&v[3 * 4096..4 * 4096], &pattern(4096, 1)[..]);
        assert!(v[4096..3 * 4096].iter().all(|&b| b == 0));
        let data = pattern(6000, 40);
        c.write_at(10_000, &data).unwrap();
        c.flush().unwrap();
        let mut want = v.clone();
        want[10_000..16_000].copy_from_slice(&data);
        assert_eq!(all(c.as_ref()), want);
        drop(c);
        // Reopened: the table on disk has the new bands.
        let c = open(&p, false).unwrap().unwrap();
        assert_eq!(all(c.as_ref()), want);
        assert!(c.write_at(0, b"x").is_err());
    }

    #[test]
    fn image_power_cuts_leave_old_or_new() {
        let d = Dir::new("i2");
        let p = d.0.join("x.sparseimage");
        let setup = |p: &Path| image(p, 8, 64, &[(0, pattern(4096, 2))]);
        setup(&p);
        let old = all(open(&p, false).unwrap().unwrap().as_ref());
        let data = pattern(9000, 3);
        let mut new = old.clone();
        new[3000..12_000].copy_from_slice(&data);
        for cut in 0..40 {
            setup(&p);
            let c = open(&p, true).unwrap().unwrap();
            CUT.with(|x| x.set(Some(cut)));
            let r = c.write_at(3000, &data);
            CUT.with(|x| x.set(None));
            drop(c);
            let now = all(open(&p, false).unwrap().unwrap().as_ref());
            assert!(old_or_new(&now, &old, &new), "cut {cut}");
            // Writing again after the cut works and the result is right.
            let c = open(&p, true).unwrap().unwrap();
            c.write_at(3000, &data).unwrap();
            assert_eq!(all(c.as_ref()), new, "retry after cut {cut}");
            if r.is_ok() {
                break;
            }
        }
    }

    /// An image of 1 sector bands whose table is full (1008 bands).
    fn full_table(path: &Path) -> Vec<(u32, Vec<u8>)> {
        let bands: Vec<(u32, Vec<u8>)> = (0..1008).map(|i| (i, pattern(512, i as u8))).collect();
        image(path, 1, 4000, &bands);
        bands
    }

    #[test]
    fn image_grows_its_header_and_keeps_every_band() {
        let d = Dir::new("i4");
        let p = d.0.join("x.sparseimage");
        let bands = full_table(&p);
        let c = open(&p, true).unwrap().unwrap();
        c.write_at(1500 * 512 + 3, b"grown").unwrap();
        c.write_at(2000 * 512, &[9; 1000]).unwrap();
        c.flush().unwrap();
        drop(c);
        assert!(!d.0.join("x.sparseimage.grow").exists());
        // 1010 bands now: the header is 8192 bytes.
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 8192 + 1010 * 512 + 512);
        let c = open(&p, false).unwrap().unwrap();
        let v = all(c.as_ref());
        for (i, b) in &bands {
            assert_eq!(&v[*i as usize * 512..(*i as usize + 1) * 512], &b[..], "band {i}");
        }
        assert_eq!(&v[1500 * 512 + 3..1500 * 512 + 8], b"grown");
        assert!(v[2000 * 512..2000 * 512 + 1000].iter().all(|&b| b == 9));
    }

    #[test]
    fn image_growth_is_cut_proof() {
        let d = Dir::new("i5");
        let p = d.0.join("x.sparseimage");
        let bands = full_table(&p);
        let old = all(open(&p, false).unwrap().unwrap().as_ref());
        let mut new = old.clone();
        new[1500 * 512..1500 * 512 + 100].fill(7);
        let mut tried = 0;
        for cut in 0..60 {
            full_table(&p);
            let _ = std::fs::remove_file(d.0.join("x.sparseimage.grow"));
            let c = open(&p, true).unwrap().unwrap();
            CUT.with(|x| x.set(Some(cut)));
            let r = c.write_at(1500 * 512, &[7; 100]);
            CUT.with(|x| x.set(None));
            drop(c);
            let now = all(open(&p, false).unwrap().unwrap().as_ref());
            assert!(old_or_new(&now, &old, &new), "cut {cut}");
            tried += 1;
            if r.is_ok() {
                assert_eq!(now, new);
                break;
            }
        }
        assert!(tried > 8);
        assert_eq!(bands.len(), 1008);
    }

    #[test]
    fn damaged_headers_are_errors_never_panics() {
        let d = Dir::new("i3");
        let p = d.0.join("x.sparseimage");
        image(&p, 8, 64, &[(3, pattern(4096, 1)), (0, pattern(4096, 2))]);
        let good = std::fs::read(&p).unwrap();
        let mut x = 99u32;
        for _ in 0..500 {
            let mut bad = good.clone();
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let at = if x.is_multiple_of(2) { x as usize % 200 } else { x as usize % bad.len() };
            bad[at] = bad[at].wrapping_add(1 + (x >> 24) as u8 % 200);
            std::fs::write(&p, &bad).unwrap();
            if let Ok(Some(c)) = open(&p, true) {
                let mut buf = vec![0u8; 8192];
                let _ = c.read_at(0, &mut buf);
                let _ = c.write_at(100, &[1; 100]);
            }
        }
        std::fs::write(&p, &good[..100]).unwrap();
        assert!(open(&p, false).is_err());
    }
}

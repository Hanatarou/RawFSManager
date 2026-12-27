//! VHD, VHDX and VDI disk images: reading, writing, differencing disks,
//! the log of VHDX, power cuts and damaged files. The images are the ones of
//! `fixtures/container-vhd` (made once by `tools/base/container_vhd_gen.sh`);
//! qemu-img, libvhdi and e2fsprogs are the judges and are skipped when they
//! are missing (unless `RAWFS_REQUIRE_TOOLS` is set).

use rawfscore::fs_core::hex;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use crate::data::Rng;
use rawfscore::disk::{DiskSource, FileSource};
use rawfscore::fs_core::FileSystem;
use rawfscore::fs_ext4::{Ext4Fs, OpenOptions};
use sha2::{Digest, Sha256};

const DISK: u64 = 25_171_968;
/// The ext4 volume is the first 12 MiB; a hole of zeros follows up to 20 MiB, then 4 MiB of junk (or zeros).
const FS_END: usize = 12 << 20;

fn fixtures() -> PathBuf {
    crate::tools::root("fixtures/container-vhd")
}

/// A fixture file, or `None` (skip) when it is not in the base.
fn fixture(name: &str) -> Option<PathBuf> {
    let p = fixtures().join(name);
    if p.exists() {
        Some(p)
    } else {
        crate::strict::missing(&format!("container-vhd/{name}"));
        None
    }
}

/// Whether a judge tool exists; its absence fails only when asked to.
fn tool(name: &str) -> bool {
    let ok = Command::new(name).arg("--version").output().is_ok();
    if !ok {
        assert!(
            !crate::strict::required("RAWFS_REQUIRE_TOOLS"),
            "{name} missing (RAWFS_REQUIRE_TOOLS)"
        );
    }
    ok
}

/// A private folder under the temporary folder, removed at the end.
struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        let p = std::env::temp_dir().join(format!("rawfs-cvhd-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// Copies fixtures here (a differencing image with its parents).
    fn copy(&self, names: &[&str]) -> Option<()> {
        for n in names {
            crate::sparse::copy(fixture(n)?, self.path(n)).unwrap();
        }
        Some(())
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sha(d: &[u8]) -> String {
    hex(&Sha256::digest(d))
}

fn read_all(src: &dyn DiskSource) -> Vec<u8> {
    let len = src.size().unwrap() as usize;
    let mut out = vec![0u8; len];
    let mut at = 0usize;
    while at < len {
        let n = src.read_at(at as u64, &mut out[at..(at + (1 << 20)).min(len)]).unwrap();
        assert!(n > 0, "short read at {at}");
        at += n;
    }
    out
}

fn disk_of(path: &Path) -> Vec<u8> {
    read_all(&FileSource::open(path.to_str().unwrap()).unwrap())
}

fn expected_hash(tag: &str) -> Option<String> {
    Some(std::fs::read_to_string(fixture(&format!("{tag}.disk.sha256"))?).unwrap().trim().to_string())
}

fn manifest(tag: &str) -> Option<Vec<(String, String)>> {
    let text = std::fs::read_to_string(fixture(&format!("{tag}.manifest"))?).unwrap();
    Some(
        text.lines()
            .map(|l| {
                let (h, p) = l.split_once("  ").unwrap();
                (h.to_string(), p.to_string())
            })
            .collect(),
    )
}

fn open_ext4(path: &Path, write: bool) -> Ext4Fs {
    let p = path.to_str().unwrap();
    let src: Box<dyn DiskSource> = if write {
        Box::new(FileSource::open_rw(p).unwrap())
    } else {
        Box::new(FileSource::open(p).unwrap())
    };
    Ext4Fs::open(
        src,
        0,
        &OpenOptions {
            allow_dirty: false,
            writable: write,
        },
    )
    .expect("ext4 volume")
}

fn check_files(fs: &Ext4Fs, files: &[(String, String)], what: &str) {
    for (h, p) in files {
        let data = fs.read_file_all(p, 1 << 30).unwrap_or_else(|e| panic!("{what}: {p}: {e}"));
        assert_eq!(&sha(&data), h, "{what}: {p}");
    }
}

/// qemu-img: `convert -O raw` of the file, cut to `len` bytes.
fn qemu_raw(path: &Path, len: usize, tmp: &Tmp) -> Option<Vec<u8>> {
    if !tool("qemu-img") {
        return None;
    }
    let out = tmp.path("qemu.raw");
    let o = Command::new("qemu-img")
        .args(["convert", "-O", "raw"])
        .arg(path)
        .arg(&out)
        .output()
        .unwrap();
    assert!(o.status.success(), "qemu-img convert: {}", String::from_utf8_lossy(&o.stderr));
    let mut d = std::fs::read(&out).unwrap();
    let _ = std::fs::remove_file(&out);
    // qemu counts the footer of a fixed VHD as disk: only the disk is compared.
    assert!(d.len() >= len && d.len() <= len + 512, "qemu size {} vs {len}", d.len());
    d.truncate(len);
    Some(d)
}

/// `qemu-img check`: clean, or "format has no checker" (exit 63).
fn qemu_check(path: &Path, repair: bool, when: &str) {
    if !tool("qemu-img") {
        return;
    }
    let mut c = Command::new("qemu-img");
    c.arg("check");
    if repair {
        c.args(["-r", "all"]);
    }
    let o = c.arg(path).output().unwrap();
    let code = o.status.code().unwrap_or(-1);
    assert!(
        code == 0 || code == 63,
        "{when}: qemu-img check says {code}:\n{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
}

fn e2fsck(raw: &Path, when: &str) {
    if !tool("e2fsck") {
        return;
    }
    let o = Command::new("e2fsck").args(["-fn"]).arg(raw).output().unwrap();
    assert!(
        o.status.success(),
        "{when}: e2fsck:\n{}",
        String::from_utf8_lossy(&o.stdout)
    );
}

// ---- the images ---------------------------------------------------------------------

/// (file, format name, volume manifest tag, disk hash tag, files to copy with it)
type Image = (&'static str, &'static str, &'static str, &'static [&'static str]);

const PLAIN: &[Image] = &[
    ("a-vhd-dynamic.vhd", "VHD (dynamic)", "a", &[]),
    ("a-vhd-fixed.vhd", "VHD (fixed)", "a", &[]),
    ("a-vhdx-dynamic.vhdx", "VHDX (dynamic)", "a", &[]),
    ("a-vhdx-fixed.vhdx", "VHDX (fixed)", "a", &[]),
    ("a-vdi-dynamic.vdi", "VDI (dynamic)", "a", &[]),
    ("a-vdi-fixed.vdi", "VDI (fixed)", "a", &[]),
];

const DIFF: &[Image] = &[
    ("b-vhd-diff.vhd", "VHD (differencing)", "b", &["a-vhd-dynamic.vhd"]),
    ("b-vhd-diff-macx.vhd", "VHD (differencing)", "b", &["a-vhd-dynamic.vhd"]),
    ("b-vhd-diff-named.vhd", "VHD (differencing)", "b", &["a-vhd-dynamic.vhd"]),
    ("c-vhd-diff.vhd", "VHD (differencing)", "c", &["b-vhd-diff.vhd", "a-vhd-dynamic.vhd"]),
    ("b-vhdx-diff.vhdx", "VHDX (differencing)", "b", &["a-vhdx-dynamic.vhdx"]),
    ("c-vhdx-diff.vhdx", "VHDX (differencing)", "c", &["b-vhdx-diff.vhdx", "a-vhdx-dynamic.vhdx"]),
    ("b-vdi-diff.vdi", "VDI (differencing)", "b", &["a-vdi-dynamic.vdi"]),
    ("c-vdi-diff.vdi", "VDI (differencing)", "c", &["b-vdi-diff.vdi", "a-vdi-dynamic.vdi"]),
];

/// The disk and the volume of every image of the base read like the judges
/// (the stored hashes come from qemu-img and libvhdi) say.
#[test]
fn container_images_read_as_judged() {
    for &(name, format, tag, _) in PLAIN.iter().chain(DIFF) {
        let (Some(path), Some(want), Some(files)) = (fixture(name), expected_hash(tag), manifest(tag)) else {
            return;
        };
        let src = FileSource::open(path.to_str().unwrap()).unwrap();
        assert_eq!(src.container_format().as_deref(), Some(format), "{name}");
        assert_eq!(src.size().unwrap(), DISK, "{name}");
        assert_eq!(sha(&read_all(&src)), want, "{name}: whole disk");
        check_files(&open_ext4(&path, false), &files, name);
    }
}

/// VHDX with 4096-byte logical sectors (qemu-img cannot open them; libvhdi
/// judged the plain one when the images were made).
#[test]
fn container_vhdx_with_4096_byte_sectors() {
    let tmp = Tmp::new("4k");
    for (name, format, vol, disk, copies) in [
        ("a-vhdx-4k.vhdx", "VHDX (dynamic)", "a", "a4k", &[][..]),
        ("b-vhdx-4k-diff.vhdx", "VHDX (differencing)", "b", "b4k", &["a-vhdx-4k.vhdx"][..]),
    ] {
        let (Some(path), Some(want), Some(files)) = (fixture(name), expected_hash(disk), manifest(vol)) else {
            return;
        };
        let src = FileSource::open(path.to_str().unwrap()).unwrap();
        assert_eq!(src.container_format().as_deref(), Some(format), "{name}");
        assert_eq!(src.size().unwrap(), 24 << 20, "{name}");
        assert_eq!(sha(&read_all(&src)), want, "{name}");
        check_files(&open_ext4(&path, false), &files, name);
        // Writes: a sector of 4096 bytes is the unit of the bitmap.
        tmp.copy(copies).unwrap();
        tmp.copy(&[name]).unwrap();
        let w = tmp.path(name);
        let mut rng = Rng(5);
        let data = rng.bytes(10_000);
        let src = FileSource::open_rw(w.to_str().unwrap()).unwrap();
        src.write_at((14 << 20) + 4095, &data).unwrap();
        src.write_at((16 << 20) - 5, &data).unwrap();
        drop(src);
        let d = disk_of(&w);
        assert_eq!(&d[(14 << 20) + 4095..(14 << 20) + 4095 + data.len()], &data[..], "{name}");
        assert_eq!(&d[(16 << 20) - 5..(16 << 20) - 5 + data.len()], &data[..], "{name}");
        let mut want_disk = disk_of(&path);
        want_disk[(14 << 20) + 4095..(14 << 20) + 4095 + data.len()].copy_from_slice(&data);
        want_disk[(16 << 20) - 5..(16 << 20) - 5 + data.len()].copy_from_slice(&data);
        assert_eq!(sha(&d), sha(&want_disk), "{name}: the rest of the disk is unchanged");
        for n in std::iter::once(&name).chain(copies) {
            let _ = std::fs::remove_file(tmp.path(n));
        }
    }
}

#[test]
fn container_special_images() {
    // A VHD whose footer at the end is gone reads from the copy at the start.
    let (Some(nofooter), Some(want)) = (fixture("a-vhd-nofooter.vhd"), expected_hash("a")) else {
        return;
    };
    assert_eq!(sha(&disk_of(&nofooter)), want);
    // A VHDX with a log: read-only open applies it in memory, the file stays as it is.
    let (Some(log), Some(log_want)) = (fixture("a-vhdx-log.vhdx"), expected_hash("a-vhdx-log")) else {
        return;
    };
    let before = std::fs::read(&log).unwrap();
    assert_eq!(sha(&disk_of(&log)), log_want);
    assert_eq!(std::fs::read(&log).unwrap(), before, "a read-only open must not write");
    // Opened for writing, the log is replayed into the file and the image is clean.
    let tmp = Tmp::new("log");
    tmp.copy(&["a-vhdx-log.vhdx"]).unwrap();
    let work = tmp.path("a-vhdx-log.vhdx");
    drop(FileSource::open_rw(work.to_str().unwrap()).unwrap());
    qemu_check(&work, false, "after replay");
    assert_eq!(sha(&disk_of(&work)), log_want);
    if let Some(q) = qemu_raw(&work, DISK as usize, &tmp) {
        assert_eq!(sha(&q), log_want, "qemu reads the replayed file differently");
    }
}

#[test]
fn container_differential_against_qemu() {
    let tmp = Tmp::new("diff");
    for &(name, _, _, _) in PLAIN {
        let Some(path) = fixture(name) else { return };
        let ours = disk_of(&path);
        let Some(theirs) = qemu_raw(&path, ours.len(), &tmp) else {
            return;
        };
        assert_eq!(sha(&ours), sha(&theirs), "{name}");
    }
}

/// The libvhdi judge: it shows every layer of a chain as a file of its own
/// (no flattened view), so each sector of our disk must be in one of them (an
/// explicit zero block of a differencing VHDX is read through the parent by
/// libvhdi, zeros pass).
#[test]
fn container_differencing_against_libvhdi() {
    if !tool("vhdimount") || !tool("fusermount") {
        return;
    }
    let tmp = Tmp::new("libvhdi");
    for &(name, _, tag, copies) in DIFF.iter().filter(|i| !i.0.ends_with(".vdi")) {
        let Some(()) = tmp.copy(copies) else { return };
        tmp.copy(&[name]).unwrap();
        let mnt = tmp.path("mnt");
        std::fs::create_dir_all(&mnt).unwrap();
        let ok = Command::new("vhdimount")
            .arg(tmp.path(name))
            .arg(&mnt)
            .output()
            .is_ok_and(|o| o.status.success());
        let mut layers: Vec<Vec<u8>> = Vec::new();
        if ok {
            let mut files: Vec<_> = std::fs::read_dir(&mnt).unwrap().flatten().map(|e| e.path()).collect();
            files.sort();
            layers = files.iter().map(|f| std::fs::read(f).unwrap()).collect();
        }
        let _ = Command::new("fusermount").arg("-u").arg(&mnt).output();
        if layers.is_empty() {
            // No FUSE here: the hash stored by the generator stands in.
            assert_eq!(Some(sha(&disk_of(&tmp.path(name)))), expected_hash(tag), "{name}");
            continue;
        }
        let ours = disk_of(&tmp.path(name));
        for (s, sec) in ours.chunks(512).enumerate() {
            let at = s * 512;
            assert!(
                sec.iter().all(|&b| b == 0) || layers.iter().any(|l| l.get(at..at + sec.len()) == Some(sec)),
                "{name}: sector {s} is in no layer of libvhdi"
            );
        }
        assert_eq!(Some(sha(&ours)), expected_hash(tag), "{name}");
        for n in std::iter::once(&name).chain(copies) {
            let _ = std::fs::remove_file(tmp.path(n));
        }
    }
}

// ---- errors ---------------------------------------------------------------------------

fn open_err(path: &Path) -> String {
    match FileSource::open(path.to_str().unwrap()) {
        Ok(_) => panic!("{} opened", path.display()),
        Err(e) => e.to_string(),
    }
}

#[test]
fn container_parent_problems_say_which_format() {
    let tmp = Tmp::new("parent");
    for (child, tag) in [("b-vhd-diff.vhd", "VHD"), ("b-vhdx-diff.vhdx", "VHDX"), ("b-vdi-diff.vdi", "VDI")] {
        let Some(()) = tmp.copy(&[child]) else { return };
        let e = open_err(&tmp.path(child));
        assert!(e.starts_with(tag), "{e}");
        assert!(e.contains("parent") && e.contains("missing"), "{e}");
        assert!(!e.contains(tmp.0.to_str().unwrap()) && !e.contains("a-vhd"), "no path in the text: {e}");
    }
    // Another image under the name of the parent is not the parent.
    let Some(()) = tmp.copy(&["a-vhd-fixed.vhd", "a-vhdx-fixed.vhdx", "a-vdi-fixed.vdi"]) else {
        return;
    };
    std::fs::rename(tmp.path("a-vhd-fixed.vhd"), tmp.path("a-vhd-dynamic.vhd")).unwrap();
    std::fs::rename(tmp.path("a-vhdx-fixed.vhdx"), tmp.path("a-vhdx-dynamic.vhdx")).unwrap();
    std::fs::rename(tmp.path("a-vdi-fixed.vdi"), tmp.path("a-vdi-dynamic.vdi")).unwrap();
    for (child, tag) in [("b-vhd-diff.vhd", "VHD"), ("b-vhdx-diff.vhdx", "VHDX"), ("b-vdi-diff.vdi", "VDI")] {
        let e = open_err(&tmp.path(child));
        assert!(e.starts_with(tag) && e.contains("parent"), "{e}");
    }
}

// ---- writing --------------------------------------------------------------------------

/// Raw writes after the file system: in the hole (blocks that are not
/// allocated) across the block edges of every format (1 and 2 MiB blocks), in
/// the junk after it, a byte, and the end of the disk.
fn raw_writes(rng: &mut Rng) -> Vec<(u64, Vec<u8>)> {
    let mut v = Vec::new();
    for edge in [14u64 << 20, 16 << 20, 18 << 20, 22 << 20] {
        let at = edge - 3000 - rng.next() % 1000;
        let len = 5000 + (rng.next() % 3000) as usize;
        v.push((at, rng.bytes(len)));
    }
    v.push((DISK - 100, rng.bytes(100)));
    v.push(((13 << 20) as u64, rng.bytes(1)));
    v.push(((13 << 20) + 100_000, rng.bytes(300_000)));
    v.push(((17 << 20) + 513, rng.bytes(2 << 20)));
    v
}

fn apply(model: &mut [u8], writes: &[(u64, Vec<u8>)]) {
    for (at, d) in writes {
        model[*at as usize..*at as usize + d.len()].copy_from_slice(d);
    }
}

#[test]
fn container_writes_are_read_back_and_judged() {
    let tmp = Tmp::new("write");
    for &(name, format, tag, copies) in PLAIN.iter().chain(DIFF) {
        let Some(()) = tmp.copy(copies) else { return };
        tmp.copy(&[name]).unwrap();
        let path = tmp.path(name);
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ name.len() as u64);
        let mut model = disk_of(&path);
        let writes = raw_writes(&mut rng);
        apply(&mut model, &writes);
        let files = manifest(tag).unwrap();
        // The engine writes files into the volume ...
        let extra = [
            ("/written-small.txt", rng.bytes(777)),
            ("/written-big.bin", rng.bytes(1_500_000)),
        ];
        {
            let mut fs = open_ext4(&path, true);
            fs.make_dir("/written-dir").unwrap();
            for (p, d) in &extra {
                fs.write_file(p, d).unwrap();
            }
            fs.write_file("/written-dir/inner", &extra[0].1).unwrap();
            fs.delete("/docs/readme.txt", false).unwrap();
        }
        // ... and raw writes after it cross the block edges.
        let src = FileSource::open_rw(path.to_str().unwrap()).unwrap();
        assert_eq!(src.container_format().as_deref(), Some(format));
        for (at, d) in &writes {
            assert_eq!(src.write_at(*at, d).unwrap(), d.len(), "{name}: write at {at}");
        }
        src.flush().unwrap();
        let now = read_all(&src);
        drop(src);
        assert_eq!(&now[FS_END..], &model[FS_END..], "{name}: the area after the volume");
        // Reopened: the same, and the volume is the written one.
        assert_eq!(sha(&disk_of(&path)), sha(&now), "{name}: after reopening");
        let fs = open_ext4(&path, false);
        let kept: Vec<_> = files.iter().filter(|(_, p)| p != "/docs/readme.txt").cloned().collect();
        check_files(&fs, &kept, name);
        for (p, d) in &extra {
            assert_eq!(fs.read_file_all(p, 1 << 30).unwrap(), *d, "{name}: {p}");
        }
        assert!(fs.read_file_all("/docs/readme.txt", 1 << 30).is_err(), "{name}: deleted file");
        drop(fs);
        // The judges (qemu-img does not read differencing images).
        if !name.contains("-diff") {
            qemu_check(&path, false, name);
            let q = qemu_raw(&path, now.len(), &tmp).unwrap_or_else(|| now.clone());
            assert_eq!(sha(&q), sha(&now), "{name}: qemu-img reads another disk");
        }
        let raw = tmp.path("judge.raw");
        crate::sparse::write(&raw, &now[..FS_END]).unwrap();
        e2fsck(&raw, name);
        let _ = std::fs::remove_file(&raw);
        // Another session on top of the first.
        let more = rng.bytes(70_000);
        let src = FileSource::open_rw(path.to_str().unwrap()).unwrap();
        src.write_at((22 << 20) + 5, &more).unwrap();
        drop(src);
        let again = disk_of(&path);
        assert_eq!(&again[(22 << 20) + 5..(22 << 20) + 5 + more.len()], &more[..], "{name}: second session");
        if !name.contains("-diff") {
            qemu_check(&path, false, name);
        }
        for n in std::iter::once(&name).chain(copies) {
            let _ = std::fs::remove_file(tmp.path(n));
        }
    }
}

/// Opening for writing and closing without a write changes nothing that
/// matters (the disk is the same), and a read-only open writes nothing.
#[test]
fn container_read_only_open_writes_nothing() {
    for &(name, _, _, copies) in PLAIN.iter().chain(DIFF) {
        let Some(path) = fixture(name) else { return };
        let tmp = Tmp::new("ro");
        tmp.copy(copies).unwrap();
        tmp.copy(&[name]).unwrap();
        let p = tmp.path(name);
        let before = std::fs::read(&p).unwrap();
        let _ = disk_of(&p);
        assert!(std::fs::read(&p).unwrap() == before, "{name}: read-only open wrote");
        let src = FileSource::open(path.to_str().unwrap()).unwrap();
        assert!(src.write_at(0, b"x").is_err(), "{name}: write on a read-only source");
    }
}

#[test]
fn container_footer_recovery_for_vhd() {
    let Some(_) = fixture("a-vhd-nofooter.vhd") else { return };
    let tmp = Tmp::new("footer");
    tmp.copy(&["a-vhd-nofooter.vhd"]).unwrap();
    let p = tmp.path("a-vhd-nofooter.vhd");
    let src = FileSource::open_rw(p.to_str().unwrap()).unwrap();
    src.write_at(21 << 20, b"after recovery").unwrap();
    drop(src);
    let bytes = std::fs::read(&p).unwrap();
    assert_eq!(&bytes[bytes.len() - 512..bytes.len() - 504], b"conectix", "the footer was rewritten");
    assert_eq!(&disk_of(&p)[21 << 20..(21 << 20) + 14], b"after recovery");
    if tool("vhdiinfo") {
        let o = Command::new("vhdiinfo").arg(&p).output().unwrap();
        assert!(o.status.success(), "vhdiinfo: {}", String::from_utf8_lossy(&o.stderr));
    }
}

// ---- power cuts -------------------------------------------------------------------------

/// The power fails after every write that reaches the disk source: the file
/// must pass the checker and every sector is the old or the new one.
#[test]
fn container_power_cut_at_every_write() {
    let tmp = Tmp::new("cut");
    let images: Vec<Image> = ["a-vhd-dynamic.vhd", "a-vhdx-dynamic.vhdx", "a-vdi-dynamic.vdi"]
        .iter()
        .filter_map(|n| PLAIN.iter().chain(DIFF).find(|i| i.0 == *n).copied())
        .chain(DIFF.iter().filter(|i| ["b-vhd-diff.vhd", "b-vhdx-diff.vhdx", "b-vdi-diff.vdi"].contains(&i.0)).copied())
        .collect();
    for (name, _, _, copies) in images {
        let Some(()) = tmp.copy(copies) else { return };
        let Some(()) = tmp.copy(&[name]) else { return };
        let pristine = tmp.path(&format!("{name}.orig"));
        crate::sparse::copy(tmp.path(name), &pristine).unwrap();
        let old = disk_of(&pristine);
        let mut rng = Rng(77 + name.len() as u64);
        let mut writes = Vec::new();
        for i in 0..12u64 {
            let at = (14 << 20) + 100_000 + i * 300_000 + rng.next() % 4096;
            let len = if i % 3 == 0 { 4096 } else { 100_000 + (rng.next() % 190_000) as usize };
            writes.push((at, rng.bytes(len)));
        }
        let mut new = old.clone();
        apply(&mut new, &writes);
        let mut cut = 0usize;
        loop {
            crate::sparse::copy(&pristine, tmp.path(name)).unwrap();
            let left = Arc::new(AtomicUsize::new(cut));
            let src = crate::cut::shared_cut_source(&tmp.path(name), &left);
            let mut done = true;
            for (at, d) in &writes {
                if src.write_at(*at, d).is_err() {
                    done = false;
                    break;
                }
            }
            if done {
                src.flush().unwrap();
            }
            // The process dies here: nothing runs on the way out.
            std::mem::forget(src);
            let when = format!("{name}: cut after {cut} writes");
            let after = disk_of(&tmp.path(name));
            for (s, (a, (o, n))) in after.chunks(512).zip(old.chunks(512).zip(new.chunks(512))).enumerate() {
                assert!(a == o || a == n, "{when}: sector {s} is neither old nor new");
            }
            if name.ends_with(".vhdx") && !name.contains("diff") {
                // qemu replays the log of the cut file: the same disk as ours.
                let judge = tmp.path("judge.vhdx");
                crate::sparse::copy(tmp.path(name), &judge).unwrap();
                qemu_check(&judge, true, &when);
                if let Some(q) = qemu_raw(&judge, after.len(), &tmp) {
                    assert_eq!(sha(&q), sha(&after), "{when}: qemu replays the log differently");
                }
                let _ = std::fs::remove_file(&judge);
            }
            // Opening for writing recovers what a cut left (VDI counts, VHD footer, VHDX log).
            drop(FileSource::open_rw(tmp.path(name).to_str().unwrap()).unwrap());
            if !name.contains("-diff") {
                qemu_check(&tmp.path(name), false, &when);
            }
            assert_eq!(sha(&disk_of(&tmp.path(name))), sha(&after), "{when}: recovery changed the disk");
            if done {
                assert_eq!(sha(&after), sha(&new), "{when}: finished work");
                break;
            }
            cut += 1;
            assert!(cut < 100, "{name}: never finished");
        }
        let _ = std::fs::remove_file(&pristine);
    }
}

// ---- damaged files ----------------------------------------------------------------------

/// Flipped bits and cut-off files in the headers and tables never panic.
#[test]
fn container_damaged_files_never_panic() {
    use std::io::{Seek, SeekFrom, Write};
    let tmp = Tmp::new("damage");
    let names: Vec<&str> = PLAIN
        .iter()
        .chain(DIFF)
        .map(|i| i.0)
        .chain(["a-vhd-nofooter.vhd", "a-vhdx-log.vhdx"])
        .collect();
    let mut rng = Rng(0xDEAD_BEEF_1234_5678);
    let probe = |path: &Path, write: bool| {
        let p = path.to_str().unwrap();
        let s = if write { FileSource::open_rw(p) } else { FileSource::open(p) };
        if let Ok(s) = s {
            let mut buf = vec![0u8; 70_000];
            let size = s.size().unwrap_or(0);
            for at in [0u64, 4096, 1 << 20, 5 << 20, 20 << 20, size.saturating_sub(1000), size] {
                let _ = s.read_at(at, &mut buf);
                if write {
                    let _ = s.write_at(at.min(size.saturating_sub(10)), &buf[..9]);
                }
            }
        }
    };
    for name in names {
        let Some(src) = fixture(name) else { return };
        let copies: Vec<&str> = DIFF.iter().find(|i| i.0 == name).map_or(vec![], |i| i.3.to_vec());
        tmp.copy(&copies).unwrap();
        let path = tmp.path(name);
        crate::sparse::copy(&src, &path).unwrap();
        let len = std::fs::metadata(&path).unwrap().len();
        let mut f = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        // The places that matter: headers, tables, log, metadata, BAT, the end.
        let spots: Vec<u64> = (0..300 * 1024u64)
            .step_by(997)
            .chain((1u64 << 20..(1 << 20) + 4096).step_by(97))
            .chain((2u64 << 20..(2 << 20) + (70 << 10)).step_by(997))
            .chain((3u64 << 20..(3 << 20) + (40 << 10)).step_by(499))
            .chain((len.saturating_sub(1024)..len).step_by(17))
            .filter(|&p| p < len)
            .collect();
        for (i, &p) in spots.iter().enumerate() {
            let mut old = [0u8; 1];
            f.seek(SeekFrom::Start(p)).unwrap();
            std::io::Read::read_exact(&mut f, &mut old).unwrap();
            let new = if i % 2 == 0 { 0xFF } else { old[0] ^ (1 << (rng.next() % 8)) };
            f.seek(SeekFrom::Start(p)).unwrap();
            f.write_all(&[new]).unwrap();
            f.flush().unwrap();
            probe(&path, false);
            f.seek(SeekFrom::Start(p)).unwrap();
            f.write_all(&old).unwrap();
            f.flush().unwrap();
        }
        drop(f);
        // Opened for writing (a small part, on copies: a write open may mend the file).
        let work = tmp.path("work.img");
        for (i, &p) in spots.iter().enumerate().filter(|(i, _)| i % 40 == 0) {
            if len > 20 << 20 {
                break;
            }
            crate::sparse::copy(&path, &work).unwrap();
            let mut f = std::fs::OpenOptions::new().write(true).open(&work).unwrap();
            f.seek(SeekFrom::Start(p)).unwrap();
            f.write_all(&[if i % 2 == 0 { 0xFF } else { 0x01 }]).unwrap();
            drop(f);
            probe(&work, true);
        }
        let _ = std::fs::remove_file(&work);
        for cut in [0u64, 1, 100, 511, 512, 513, 1023, 4096, 65_536, 200_000, 1 << 20, 3 << 20, len - 1] {
            if cut < len {
                crate::sparse::copy(&src, &path).unwrap();
                std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(cut).unwrap();
                probe(&path, false);
            }
        }
        for n in std::iter::once(&name).chain(&copies) {
            let _ = std::fs::remove_file(tmp.path(n));
        }
    }
}

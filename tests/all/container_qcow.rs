//! QCOW2 and VMDK disk images, opened the way the program opens them
//! (`FileSource`): the fixtures of `fixtures/container-qcow` are made by
//! qemu-img and hold a real ext4 volume; the judges are qemu-img (`check`,
//! `convert -O raw`) and e2fsck. A missing judge skips its test unless
//! `RAWFS_REQUIRE_TOOLS` is set.

pub use crate::tools::sha256;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use rawfscore::disk::{DiskSource, FileSource};
use rawfscore::fs_core::FileSystem;
use rawfscore::fs_ext4::{Ext4Fs, OpenOptions};

use crate::data::Rng;

const MIB: usize = 1 << 20;

// ---------------------------------------------------------------- helpers

pub fn fixture_dir() -> PathBuf {
    crate::tools::root("fixtures/container-qcow")
}

/// One line of `<family>-images.tsv`.
#[derive(Clone)]
pub struct Row {
    pub name: String,
    pub tree: String,
    pub sha: String,
    pub note: String,
}

pub fn rows(family: &str) -> Vec<Row> {
    let path = fixture_dir().join(format!("{family}-images.tsv"));
    let Ok(text) = std::fs::read_to_string(&path) else {
        crate::strict::missing(&format!("container-qcow {family} fixtures"));
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| {
            let c: Vec<&str> = l.split('\t').collect();
            (c.len() == 4).then(|| Row {
                name: c[0].into(),
                tree: c[1].into(),
                sha: c[2].into(),
                note: c[3].into(),
            })
        })
        .collect()
}

pub fn tool(name: &str) -> bool {
    let ok = Command::new(name)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success() || !o.stdout.is_empty() || !o.stderr.is_empty());
    if !ok && crate::strict::required("RAWFS_REQUIRE_TOOLS") {
        panic!("{name} is missing (RAWFS_REQUIRE_TOOLS is set)");
    }
    if !ok {
        eprintln!("skipping: {name} is not installed");
    }
    ok
}

/// The files of a tree: (sha256, size, path).
pub fn manifest(tree: &str) -> Vec<(String, usize, String)> {
    let tree = tree.split('+').next().unwrap_or(tree);
    let text = std::fs::read_to_string(fixture_dir().join(format!("{tree}.manifest")))
        .unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            let mut p = l.splitn(3, "  ");
            Some((p.next()?.into(), p.next()?.parse().ok()?, p.next()?.into()))
        })
        .collect()
}

/// A folder that is removed when the test ends.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new() -> Scratch {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rawfs-container-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).expect("scratch folder");
        Scratch(dir)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The files an image refers to, besides the image itself: (name, whether
/// the writes of the tests may reach it, so it is copied and not linked).
pub fn deps(name: &str) -> Vec<(String, bool)> {
    let link = |l: &[&str]| l.iter().map(|s| (s.to_string(), false)).collect();
    let copy = |l: &[&str]| l.iter().map(|s| (s.to_string(), true)).collect();
    match name {
        "q2-mid-raw.qcow2" => link(&["t0.raw"]),
        "q2-leaf.qcow2" => link(&["q2-mid.qcow2", "q2-base.qcow2"]),
        "q2-datafile.qcow2" => copy(&["q2-datafile.data"]),
        "q2-datafile-raw.qcow2" => copy(&["q2-datafile-raw.data"]),
        n if n.starts_with("q2-mid") => link(&["q2-base.qcow2"]),
        "v-mono-flat.vmdk" => copy(&["v-mono-flat-flat.vmdk"]),
        "v-2gb-sparse.vmdk" => copy(&["v-2gb-sparse-s001.vmdk", "v-2gb-sparse-s002.vmdk"]),
        "v-2gb-flat.vmdk" => copy(&["v-2gb-flat-f001.vmdk", "v-2gb-flat-f002.vmdk"]),
        "v-vmfs.vmdk" => copy(&["v-vmfs-flat.vmdk"]),
        "v-flat-offset.vmdk" => copy(&["v-flat-offset-flat.vmdk"]),
        "v-mixed.vmdk" => copy(&["v-mixed-a.vmdk", "v-mixed-b.vmdk"]),
        "v-noaccess.vmdk" => copy(&["v-noaccess-flat.vmdk"]),
        "v-rdonly.vmdk" => copy(&["v-rdonly-flat.vmdk"]),
        "v-paths.vmdk" => copy(&["v-paths-flat.vmdk"]),
        "v-cbt.vmdk" => copy(&["v-cbt-flat.vmdk", "v-cbt-ctk.vmdk"]),
        "v-escape.vmdk" => link(&["t0.raw"]),
        "v-vmfssparse.vmdk" => link(&["v-vmfssparse-delta.vmdk"]),
        "v-sesparse.vmdk" => link(&["v-sesparse-delta.vmdk"]),
        "v-child-flatparent.vmdk" => link(&["v-mono-flat.vmdk", "v-mono-flat-flat.vmdk"]),
        "v-grand.vmdk" => link(&["v-child.vmdk", "v-base.vmdk"]),
        "v-child.vmdk" | "v-child-stale.vmdk" | "v-child-noparent.vmdk" => link(&["v-base.vmdk"]),
        _ => Vec::new(),
    }
}

/// Copies a file keeping its holes (the 2 GB images are sparse).
fn copy_sparse(from: &Path, to: &Path) {
    let ok = Command::new("cp")
        .arg("--sparse=always")
        .arg(from)
        .arg(to)
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "cp {} failed", from.display());
}

/// A scratch copy of image `name` (and what it needs). The image and the
/// files the tests write are copied, files only read are linked.
pub fn copy_set(name: &str) -> Option<Scratch> {
    let src = fixture_dir().join(name);
    if !src.exists() {
        crate::strict::missing(name);
        return None;
    }
    let s = Scratch::new();
    copy_sparse(&src, &s.path(name));
    for (d, written) in deps(name) {
        let from = fixture_dir().join(&d);
        let to = s.path(&d);
        if written {
            copy_sparse(&from, &to);
        } else {
            std::fs::hard_link(&from, &to)
                .or_else(|_| crate::sparse::copy(&from, &to).map(|_| ()))
                .expect("link dependency");
        }
    }
    Some(s)
}

pub fn open_ro(path: &Path) -> FileSource {
    FileSource::open(path.to_str().expect("utf-8 path")).unwrap_or_else(|e| panic!("open: {e}"))
}

pub fn open_rw(path: &Path) -> FileSource {
    FileSource::open_rw(path.to_str().expect("utf-8 path")).unwrap_or_else(|e| panic!("open rw: {e}"))
}

/// The whole disk as the program reads it.
pub fn disk_bytes(path: &Path) -> Vec<u8> {
    let src = open_ro(path);
    let size = src.size().expect("size") as usize;
    let mut out = vec![0u8; size];
    let mut at = 0usize;
    while at < size {
        let n = (size - at).min(MIB);
        let got = src.read_at(at as u64, &mut out[at..at + n]).expect("read");
        assert!(got > 0, "the disk ended early at {at} of {size}");
        at += got;
    }
    out
}

/// What `qemu-img convert -O raw` makes of the image.
pub fn judge_raw(path: &Path, raw: &Path) -> Vec<u8> {
    let st = Command::new("qemu-img")
        .current_dir(path.parent().unwrap_or(Path::new(".")))
        .args(["convert", "-O", "raw"])
        .arg(path)
        .arg(raw)
        .output()
        .expect("run qemu-img");
    assert!(st.status.success(), "qemu-img convert: {}", String::from_utf8_lossy(&st.stderr));
    let v = std::fs::read(raw).expect("read converted image");
    let _ = std::fs::remove_file(raw);
    v
}

/// `qemu-img check`: its exit code and text.
pub fn qemu_check(path: &Path) -> (i32, String) {
    let o = Command::new("qemu-img")
        .current_dir(path.parent().unwrap_or(Path::new(".")))
        .args(["check"])
        .arg(path)
        .output()
        .expect("run qemu-img check");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    (o.status.code().unwrap_or(-1), text)
}

/// A file system check of a raw volume image; the text when it fails.
pub fn e2fsck(raw: &Path) -> Option<String> {
    let o = Command::new("e2fsck").arg("-fn").arg(raw).output().expect("run e2fsck");
    (!o.status.success()).then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

pub fn ext4_ro(src: FileSource) -> Ext4Fs {
    Ext4Fs::open(
        Box::new(src),
        0,
        &OpenOptions {
            allow_dirty: false,
            writable: false,
        },
    )
    .unwrap_or_else(|e| panic!("ext4 open: {e}"))
}

pub fn ext4_rw(src: FileSource) -> Ext4Fs {
    Ext4Fs::open(
        Box::new(src),
        0,
        &OpenOptions {
            allow_dirty: false,
            writable: true,
        },
    )
    .unwrap_or_else(|e| panic!("ext4 open rw: {e}"))
}

/// Every file of `tree` reads back with the recorded SHA-256.
pub fn check_files(fs: &Ext4Fs, tree: &str, what: &str) {
    let files = manifest(tree);
    assert!(!files.is_empty(), "no manifest for {tree}");
    for (sha, size, path) in files {
        let data = fs
            .read_file_all(&path, 8 << 20)
            .unwrap_or_else(|e| panic!("{what}: read {path}: {e}"));
        assert_eq!(data.len(), size, "{what}: size of {path}");
        assert_eq!(sha256(&data), sha, "{what}: content of {path}");
    }
}

// ------------------------------------------------------ QCOW2: reading

fn qcow2_rows() -> Vec<Row> {
    rows("qcow2")
}

/// The part of `format()` a variant must show.
fn want_format(name: &str) -> &'static str {
    match name {
        n if n.contains("datafile") => "external data file",
        n if n.contains("extl2") => "extended L2",
        n if n.contains("zstd") => "zstd",
        "q2-mid-v2.qcow2" => "QCOW2 v2 (backing file)",
        n if n.starts_with("q2-mid") || n == "q2-leaf.qcow2" => "backing file",
        n if n.starts_with("q2-v2") => "QCOW2 v2",
        _ => "QCOW2 v3",
    }
}

/// The images that open and hold a tree.
fn readable(r: &Row) -> bool {
    r.tree != "-" && !r.name.contains("corrupt")
}

#[test]
fn qcow2_every_variant_reads_its_ext4_volume() {
    let mut n = 0;
    for r in qcow2_rows().iter().filter(|r| readable(r) && r.name.ends_with(".qcow2")) {
        let path = fixture_dir().join(&r.name);
        let src = open_ro(&path);
        let fmt = src.container_format().unwrap_or_default();
        assert!(fmt.starts_with("QCOW2"), "{}: format {fmt:?}", r.name);
        assert!(fmt.contains(want_format(&r.name)), "{}: format {fmt:?}", r.name);
        assert_eq!(src.size().unwrap(), 16 << 20, "{}: size", r.name);
        let fs = ext4_ro(src);
        check_files(&fs, &r.tree, &r.name);
        n += 1;
    }
    assert!(n >= 30 || qcow2_rows().is_empty(), "only {n} images were read");
}

#[test]
fn qcow2_whole_disk_matches_the_recorded_hash_and_qemu_img() {
    let judge = tool("qemu-img");
    let s = Scratch::new();
    for r in qcow2_rows().iter().filter(|r| readable(r)) {
        let path = fixture_dir().join(&r.name);
        let ours = disk_bytes(&path);
        assert_eq!(sha256(&ours), r.sha, "{}: recorded hash", r.name);
        if judge && r.name.ends_with(".qcow2") {
            let theirs = judge_raw(&path, &s.path("judge.raw"));
            assert!(theirs == ours, "{}: differs from qemu-img convert", r.name);
        }
    }
}

#[test]
fn qcow2_reads_in_odd_pieces() {
    // the same bytes through reads of every size and offset class
    for name in ["q2-v3.qcow2", "q2-v3-512.qcow2", "q2-zlib.qcow2", "q2-mid.qcow2", "q2-extl2.qcow2"] {
        let path = fixture_dir().join(name);
        if !path.exists() {
            crate::strict::missing(name);
            continue;
        }
        let whole = disk_bytes(&path);
        let src = open_ro(&path);
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..400 {
            let len = [1usize, 2, 7, 511, 512, 513, 4096, 65535, 65536, 65537, 200_000][rng.pick(11)];
            let off = rng.below(whole.len() as u64 + 100) as usize;
            let mut buf = vec![0u8; len];
            let n = src.read_at(off as u64, &mut buf).expect("read");
            let want = whole.len().saturating_sub(off).min(len);
            assert_eq!(n, want, "{name}: length at {off}");
            assert_eq!(&buf[..n], &whole[off.min(whole.len())..off.min(whole.len()) + n], "{name}: bytes at {off}");
        }
    }
}

fn open_err(path: &Path, write: bool) -> String {
    let p = path.to_str().unwrap();
    let r = if write { FileSource::open_rw(p) } else { FileSource::open(p) };
    match r {
        Ok(_) => String::new(),
        Err(e) => e.to_string(),
    }
}

#[test]
fn qcow2_refusals_name_the_format_and_the_reason() {
    let dir = fixture_dir();
    if !dir.join("q2-luks.qcow2").exists() {
        crate::strict::missing("qcow2 refusal images");
        return;
    }
    let e = open_err(&dir.join("q2-luks.qcow2"), false);
    assert!(e.contains("QCOW2") && e.contains("encryption"), "luks: {e}");
    let e = open_err(&dir.join("q2-corrupt.qcow2"), false);
    assert!(e.contains("QCOW2") && e.contains("corrupt"), "corrupt: {e}");
    let e = open_err(&dir.join("q2-nobacking.qcow2"), false);
    assert!(e.contains("QCOW2") && e.contains("backing"), "backing: {e}");
    assert!(!e.contains("q2-gone") && !e.contains(dir.to_str().unwrap()), "no names in {e}");
    // a dirty image reads, and refuses a writer
    assert!(open_err(&dir.join("q2-dirty.qcow2"), false).is_empty());
    let e = open_err(&dir.join("q2-dirty.qcow2"), true);
    assert!(e.contains("QCOW2") && e.contains("dirty"), "dirty: {e}");
}

/// Points the backing file name of a QCOW2 image to `name` (a shorter one).
#[cfg(unix)]
fn patch_backing(path: &Path, name: &str) {
    use std::os::unix::fs::FileExt;
    let f = std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
    let mut h = [0u8; 24];
    f.read_exact_at(&mut h, 0).unwrap();
    let off = u64::from_be_bytes(h[8..16].try_into().unwrap());
    f.write_all_at(name.as_bytes(), off).unwrap();
    f.write_all_at(&(name.len() as u32).to_be_bytes(), 16).unwrap();
}

#[test]
#[cfg(unix)]
fn qcow2_backing_chains_are_bounded() {
    let Some(base) = copy_set("q2-mid.qcow2") else { return };
    let s = Scratch::new();
    let depth = |n: usize, last: &str| {
        for i in 0..n {
            let me = s.path(&format!("b{i:02}"));
            crate::sparse::copy(base.path("q2-mid.qcow2"), &me).unwrap();
            let next = if i + 1 < n { format!("b{:02}", i + 1) } else { last.to_string() };
            patch_backing(&me, &next);
        }
    };
    std::fs::hard_link(fixture_dir().join("q2-base.qcow2"), s.path("base")).unwrap_or_else(|_| {
        crate::sparse::copy(fixture_dir().join("q2-base.qcow2"), s.path("base")).map(|_| ()).unwrap()
    });
    // a few layers of the same image over the base are fine
    depth(4, "base");
    let src = open_ro(&s.path("b00"));
    assert!(src.container_format().unwrap().contains("backing file"));
    // too many layers: an error, not a hang or a crash
    depth(40, "base");
    let e = open_err(&s.path("b00"), false);
    assert!(e.contains("QCOW2") && e.contains("too long"), "deep: {e}");
    // a chain that leads back to itself
    depth(3, "b00");
    let e = open_err(&s.path("b00"), false);
    assert!(e.contains("QCOW2"), "loop: {e}");
}

// ------------------------------------------------------ QCOW2: writing

/// Raw writes across cluster boundaries, in unallocated areas, and at the
/// ends of the disk: (offset, length).
const RAW_SCRIPT: &[(u64, usize)] = &[
    (1, 3),
    (511, 2),
    (4095, 2),
    (196_607, 2),
    (65536 - 100, 70_000),
    (1_048_576 - 1, 3),
    (2_097_152 - 5, 10),
    (5_000_001, 300_000),
    (11_000_000, 1_500_000),
    (65536 * 40, 65536 * 3),
    (12_600_001, 4),
    ((16 << 20) - 3, 3),
    (3_000_000, 70_000),
    (7_654_321, 1),
];

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31) ^ seed ^ ((i >> 9) as u8))
        .collect()
}

/// Applies the script to the image and to a model of the disk.
fn run_script(path: &Path, model: &mut [u8]) {
    let src = open_rw(path);
    for (k, &(off, len)) in RAW_SCRIPT.iter().enumerate() {
        let data = pattern(len, k as u8 + 1);
        assert_eq!(src.write_at(off, &data).expect("write"), len);
        model[off as usize..off as usize + len].copy_from_slice(&data);
    }
    src.flush().expect("flush");
}

/// After writes: reads back as the model, `qemu-img check` is clean,
/// `qemu-img convert` agrees.
fn verify_image(s: &Scratch, name: &str, model: &[u8]) {
    let path = s.path(name);
    assert!(disk_bytes(&path) == model, "{name}: reads back differently");
    if tool("qemu-img") {
        let (code, text) = qemu_check(&path);
        assert_eq!(code, 0, "{name}: qemu-img check:\n{text}");
        let theirs = judge_raw(&path, &s.path("judge.raw"));
        assert!(theirs == model, "{name}: qemu-img sees other bytes");
    }
}

fn writable_names() -> Vec<String> {
    qcow2_rows()
        .into_iter()
        .filter(|r| readable(r) && r.name.ends_with(".qcow2") && !r.name.contains("dirty") && !r.name.contains("corrupt"))
        .map(|r| r.name)
        .collect()
}

#[test]
fn qcow2_raw_writes_leave_a_checked_image() {
    if !tool("qemu-img") {
        return;
    }
    for name in writable_names() {
        let Some(s) = copy_set(&name) else { return };
        let mut model = disk_bytes(&s.path(&name));
        let deps_before: Vec<Vec<u8>> = deps(&name)
            .iter()
            .filter(|d| !d.1)
            .map(|d| std::fs::read(s.path(&d.0)).unwrap())
            .collect();
        run_script(&s.path(&name), &mut model);
        verify_image(&s, &name, &model);
        // the backing files were not touched
        let after: Vec<Vec<u8>> = deps(&name)
            .iter()
            .filter(|d| !d.1)
            .map(|d| std::fs::read(s.path(&d.0)).unwrap())
            .collect();
        assert!(deps_before == after, "{name}: a backing file was changed");
    }
}

#[test]
fn qcow2_a_raw_data_file_stays_a_raw_image() {
    if !tool("qemu-img") {
        return;
    }
    let Some(s) = copy_set("q2-datafile-raw.qcow2") else { return };
    let mut model = disk_bytes(&s.path("q2-datafile-raw.qcow2"));
    run_script(&s.path("q2-datafile-raw.qcow2"), &mut model);
    verify_image(&s, "q2-datafile-raw.qcow2", &model);
    let data = std::fs::read(s.path("q2-datafile-raw.data")).unwrap();
    assert!(data == model, "the raw data file differs from the disk");
}

#[test]
fn qcow2_writes_to_an_image_with_a_snapshot_keep_the_snapshot() {
    if !tool("qemu-img") {
        return;
    }
    let Some(s) = copy_set("q2-snap.qcow2") else { return };
    let snap = |s: &Scratch| {
        let o = Command::new("qemu-img")
            .args(["convert", "-l", "snapshot.name=s1", "-O", "raw"])
            .arg(s.path("q2-snap.qcow2"))
            .arg(s.path("snap.raw"))
            .output()
            .unwrap();
        assert!(o.status.success(), "convert snapshot: {}", String::from_utf8_lossy(&o.stderr));
        let v = std::fs::read(s.path("snap.raw")).unwrap();
        let _ = std::fs::remove_file(s.path("snap.raw"));
        v
    };
    let before = snap(&s);
    let mut model = disk_bytes(&s.path("q2-snap.qcow2"));
    run_script(&s.path("q2-snap.qcow2"), &mut model);
    verify_image(&s, "q2-snap.qcow2", &model);
    assert!(snap(&s) == before, "the snapshot changed");
}

#[test]
fn qcow2_the_refcount_table_grows() {
    if !tool("qemu-img") {
        return;
    }
    // 512-byte clusters with 64-bit refcounts: a block covers 8 clusters, so
    // writing megabytes needs many new blocks and a new table.
    for name in ["q2-c512-rc64.qcow2", "q2-v3-512.qcow2", "q2-rc1.qcow2"] {
        let Some(s) = copy_set(name) else { return };
        let mut model = disk_bytes(&s.path(name));
        let src = open_rw(&s.path(name));
        let mut rng = Rng(77);
        for k in 0..60u8 {
            let len = 1 + rng.below(200_000) as usize;
            let off = rng.below(model.len() as u64 - len as u64) as usize;
            let data = pattern(len, k);
            src.write_at(off as u64, &data).unwrap();
            model[off..off + len].copy_from_slice(&data);
        }
        drop(src);
        verify_image(&s, name, &model);
    }
}

#[test]
fn qcow2_the_engine_writes_a_volume_that_passes_e2fsck() {
    if !tool("qemu-img") || !tool("e2fsck") {
        return;
    }
    for name in writable_names() {
        let Some(s) = copy_set(&name) else { return };
        let tree = qcow2_rows().into_iter().find(|r| r.name == name).unwrap().tree;
        {
            let mut fs = ext4_rw(open_rw(&s.path(&name)));
            fs.make_dir("/newdir").unwrap();
            fs.write_file("/newdir/a.bin", &pattern(700_000, 3)).unwrap();
            fs.write_file("/files/f65537", &pattern(65537, 9)).unwrap();
            fs.write_range("/big.bin", 1_000_000, &pattern(100_000, 5)).unwrap();
            fs.delete("/wipe.bin", false).unwrap();
            fs.write_file("/newdir/large.bin", &pattern(3 * MIB + 17, 7)).unwrap();
        }
        let path = s.path(&name);
        let (code, text) = qemu_check(&path);
        assert_eq!(code, 0, "{name}: qemu-img check:\n{text}");
        let raw = s.path("out.raw");
        let bytes = judge_raw(&path, &raw);
        assert!(bytes == disk_bytes(&path), "{name}: qemu-img and the program read other bytes");
        crate::sparse::write(&raw, &bytes).unwrap();
        assert!(e2fsck(&raw).is_none(), "{name}: e2fsck fails after the writes");
        let fs = ext4_ro(open_ro(&path));
        let mut files = manifest(&tree);
        files.retain(|(_, _, p)| p != "/wipe.bin" && p != "/files/f65537");
        for (sha, _, p) in files {
            if p == "/big.bin" {
                continue;
            }
            let data = fs.read_file_all(&p, 8 << 20).unwrap();
            assert_eq!(sha256(&data), sha, "{name}: {p}");
        }
        assert_eq!(fs.read_file_all("/newdir/a.bin", 8 << 20).unwrap(), pattern(700_000, 3), "{name}");
        assert_eq!(fs.read_file_all("/newdir/large.bin", 8 << 20).unwrap(), pattern(3 * MIB + 17, 7), "{name}");
        assert_eq!(fs.read_file_all("/files/f65537", 8 << 20).unwrap(), pattern(65537, 9), "{name}");
    }
}

#[test]
fn qcow2_writes_past_the_end_are_refused() {
    let Some(s) = copy_set("q2-v3.qcow2") else { return };
    let src = open_rw(&s.path("q2-v3.qcow2"));
    let e = src.write_at((16 << 20) - 2, &[1, 2, 3]).unwrap_err();
    assert!(e.to_string().contains("QCOW2"), "{e}");
    assert_eq!(src.write_at(16 << 20, &[]).unwrap_or(0), 0);
    let mut b = [0u8; 4];
    assert_eq!(src.read_at(16 << 20, &mut b).unwrap(), 0);
}

// ------------------------------------------------------ QCOW2: power cuts

/// The script of the power-cut runs: small writes at the places where a
/// cluster or grain is split or allocated (no two overlap).
const CUT_SCRIPT: &[(u64, usize)] = &[
    (1, 3),
    (511, 2),
    (196_607, 2),
    (65536 - 100, 70_000),
    (1_048_575, 3),
    (2_097_147, 10),
    (5_000_001, 140_000),
    (7_654_321, 1),
    ((16 << 20) - 3, 3),
];

/// Applies a script to the image and to a model of the disk (the first
/// 16 MiB of it).
fn run_writes(path: &Path, script: &[(u64, usize)], model: &mut [u8]) {
    let src = open_rw(path);
    for (k, &(off, len)) in script.iter().enumerate() {
        let data = pattern(len, k as u8 + 1);
        assert_eq!(src.write_at(off, &data).expect("write"), len);
        model[off as usize..off as usize + len].copy_from_slice(&data);
    }
    src.flush().expect("flush");
}

/// The cut child: runs the cut script on the image in `RAWFS_CUT_IMAGE`.
/// It does nothing when run on its own.
#[test]
fn cut_child() {
    let Some(img) = std::env::var_os("RAWFS_CUT_IMAGE") else { return };
    let path = PathBuf::from(img);
    let mut scratch = vec![0u8; 16 << 20];
    run_writes(&path, CUT_SCRIPT, &mut scratch);
    if std::env::var_os("RAWFS_CUT_ENGINE").is_some() {
        let mut fs = ext4_rw(open_rw(&path));
        fs.write_file("/cut.bin", &pattern(200_000, 4)).unwrap();
    }
}

/// Runs the cut child under strace; `cut` kills it before its n-th write to
/// the image. Gives the number of image writes it made (including that one).
#[cfg(unix)]
fn run_child(img: &Path, watch: &[PathBuf], engine: bool, cut: Option<usize>) -> usize {
    let log = img.with_extension("strace");
    let mut c = Command::new("strace");
    c.args(["-f", "-qq", "-e", "trace=pwrite64"]);
    for w in watch {
        c.arg("-P").arg(w);
    }
    c.arg("-o").arg(&log);
    if let Some(n) = cut {
        c.arg("-e").arg(format!("inject=pwrite64:signal=SIGKILL:when={n}"));
    }
    c.arg(std::env::current_exe().unwrap())
        .args(["--exact", "container_qcow::cut_child", "--test-threads=1", "--nocapture"])
        .env("RAWFS_CUT_IMAGE", img);
    if engine {
        c.env("RAWFS_CUT_ENGINE", "1");
    }
    let st = c.output().expect("run strace");
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&log);
    let n = text.lines().filter(|l| l.contains("pwrite64(")).count();
    match cut {
        None => assert!(st.status.success(), "child failed: {}", String::from_utf8_lossy(&st.stderr)),
        Some(k) => assert_eq!(n, k, "the cut run made {n} writes, expected the {k}th to be the last"),
    }
    n
}

/// Each byte of the written regions is old or new; the writes before the
/// interrupted one are whole, the ones after it did not start.
#[cfg(unix)]
fn check_prefix(old: &[u8], now: &[u8], what: &str) {
    let mut state = 0; // 0: whole so far, 1: past the interrupted write
    for (k, &(off, len)) in CUT_SCRIPT.iter().enumerate() {
        let (off, new) = (off as usize, pattern(len, k as u8 + 1));
        let region = &now[off..off + len];
        let is_new = region == new.as_slice();
        let is_old = region == &old[off..off + len];
        // overlaps with earlier writes make "old" the state before this write
        if state == 0 && is_new {
            continue;
        }
        if state == 0 {
            state = 1;
            let ok = (0..len).all(|i| region[i] == new[i] || region[i] == old[off + i]);
            assert!(ok, "{what}: write {k} holds bytes that are neither old nor new");
            continue;
        }
        assert!(is_old, "{what}: write {k} shows although an earlier write is incomplete");
    }
}

/// Every write number up to 120; for more writes the first and last 40
/// and an even sample of the rest.
#[cfg(unix)]
fn cut_points(total: usize) -> Vec<usize> {
    if total <= 120 {
        return (1..=total).collect();
    }
    let mut v: Vec<usize> = (1..=40).chain(total - 39..=total).collect();
    v.extend((0..40).map(|i| 41 + i * (total - 80) / 40));
    v.sort_unstable();
    v.dedup();
    v
}

/// Cuts the power at the writes of the cut script (or of an engine write)
/// on image `name`. After every cut `check` accepts the file, every byte of
/// the written regions is old or new, and the image takes a second session.
#[cfg(unix)]
fn power_cuts(name: &str, engine: bool, check: &dyn Fn(&Path) -> Result<(), String>) {
    let Some(s) = copy_set(name) else { return };
    let path = s.path(name);
    let old = disk_bytes(&path);
    let pristine = s.path("pristine");
    copy_sparse(&path, &pristine);
    let kept: Vec<(PathBuf, PathBuf)> = deps(name)
        .into_iter()
        .filter(|d| d.1)
        .map(|d| (s.path(&d.0), s.path(&format!("pristine-{}", d.0))))
        .collect();
    for (from, to) in &kept {
        copy_sparse(from, to);
    }
    // the writes to the image and to the files it keeps its data in
    let mut watch = vec![path.clone()];
    watch.extend(deps(name).into_iter().filter(|d| d.1).map(|d| s.path(&d.0)));
    let total = run_child(&path, &watch, engine, None);
    assert!(total > 8, "{name}: only {total} writes");
    let done = disk_bytes(&path);
    for k in cut_points(total) {
        copy_sparse(&pristine, &path);
        for (to, from) in &kept {
            copy_sparse(from, to);
        }
        run_child(&path, &watch, engine, Some(k));
        if let Err(e) = check(&path) {
            panic!("{name}: cut at write {k} of {total}: {e}");
        }
        let now = disk_bytes(&path);
        if !engine {
            check_prefix(&old, &now, &format!("{name} cut {k}/{total}"));
        }
        // the image takes more writes after the cut, and stays checked
        let mut again = now.clone();
        run_writes(&path, CUT_SCRIPT, &mut again);
        if let Err(e) = check(&path) {
            panic!("{name}: after cut {k}, a second session: {e}");
        }
        assert!(disk_bytes(&path) == again, "{name}: second session after cut {k} reads wrong");
    }
    if !engine {
        // the uncut run is what the script says
        let mut model = old.clone();
        for (k, &(off, len)) in CUT_SCRIPT.iter().enumerate() {
            model[off as usize..off as usize + len].copy_from_slice(&pattern(len, k as u8 + 1));
        }
        assert!(done == model, "{name}: the uncut run differs from the model");
    }
}

/// `qemu-img check` finds no error (leaked clusters, which a cut may leave
/// and `check -r leaks` repairs, are not an error).
#[cfg(unix)]
fn qemu_check_ok(path: &Path) -> Result<(), String> {
    let (code, text) = qemu_check(path);
    if code == 0 || (code == 3 && !text.contains("ERROR") && !text.contains("corrupt")) {
        Ok(())
    } else {
        Err(format!("qemu-img check says {code}:\n{text}"))
    }
}

#[test]
#[cfg(unix)]
fn qcow2_a_power_cut_at_every_write_leaves_a_checked_image() {
    if !tool("qemu-img") || !tool("strace") {
        return;
    }
    let cases = [
        ("q2-v3.qcow2", false),
        ("q2-v3-512.qcow2", false),
        ("q2-mid.qcow2", false),
        ("q2-zlib.qcow2", false),
        ("q2-snap.qcow2", false),
        ("q2-c512-rc64.qcow2", false),
        ("q2-v2.qcow2", false),
        ("q2-extl2-16k.qcow2", false),
        ("q2-datafile.qcow2", false),
        ("q2-v3.qcow2", true),
    ];
    crate::cut::each(&cases, |&(name, engine)| power_cuts(name, engine, &qemu_check_ok));
}

// ------------------------------------------------------ QCOW2: hostile files

/// One thread per attempt, so a hang is a failure and not a stuck run.
fn within<T: Send + 'static>(secs: u64, what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(std::time::Duration::from_secs(secs))
        .unwrap_or_else(|_| panic!("{what}: no answer within {secs} s (a panic or a hang)"))
}

/// Where the metadata of a QCOW2 image lives, for aimed mutations.
fn metadata_spots(img: &[u8]) -> Vec<(usize, usize)> {
    let be64 = |at: usize| u64::from_be_bytes(img[at..at + 8].try_into().unwrap()) as usize;
    let be32 = |at: usize| u32::from_be_bytes(img[at..at + 4].try_into().unwrap()) as usize;
    let cs = 1usize << be32(20);
    let l1 = (be64(40), be32(36) * 8);
    let rt = (be64(48), be32(56) * cs);
    let mut v = vec![(0, 112.min(img.len())), (112.min(img.len()), cs.min(img.len()) - 112.min(img.len())), l1, rt];
    // the first L2 table, the first refcount block
    for t in [be64(l1.0), be64(rt.0)] {
        let t = t & 0x00ff_ffff_ffff_fe00;
        if t != 0 && t + cs <= img.len() {
            v.push((t, cs.min(4096)));
        }
    }
    v.retain(|&(a, n)| n > 0 && a + n <= img.len());
    v
}

#[test]
fn qcow2_mutated_files_never_panic() {
    let names = ["q2-v3-4k.qcow2", "q2-zlib-512.qcow2", "q2-extl2-16k.qcow2", "q2-c4k-rc2.qcow2", "q2-v2-512.qcow2", "q2-zstd.qcow2", "q2-datafile.qcow2"];
    for name in names {
        let Some(s) = copy_set(name) else { return };
        let path = s.path(name);
        let pristine = std::fs::read(&path).unwrap();
        let spots = metadata_spots(&pristine);
        let mut rng = Rng(0xdead_beef ^ name.len() as u64);
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let (mut opened, mut refused) = (0, 0);
        for round in 0..300 {
            let (at, n) = spots[rng.pick(spots.len())];
            let pos = at + rng.below(n as u64) as usize;
            let len = [1usize, 2, 4, 8][rng.pick(4)].min(pristine.len() - pos);
            let junk: Vec<u8> = match rng.pick(4) {
                0 => vec![0xff; len],
                1 => vec![0; len],
                2 => (0..len).map(|_| rng.next() as u8).collect(),
                _ => pristine[pos..pos + len].iter().map(|b| b ^ (1 << rng.pick(8))).collect(),
            };
            use std::io::{Seek, SeekFrom};
            file.seek(SeekFrom::Start(pos as u64)).unwrap();
            file.write_all(&junk).unwrap();
            file.flush().unwrap();
            let p = path.clone();
            let write = round % 3 == 0;
            let r = within(20, &format!("{name} round {round}"), move || {
                let Ok(src) = (if write { FileSource::open_rw(p.to_str().unwrap()) } else { FileSource::open(p.to_str().unwrap()) }) else {
                    return false;
                };
                let size = src.size().unwrap_or(0);
                let mut buf = vec![0u8; 1 << 17];
                let mut at = 0u64;
                let mut budget = 400u32;
                while at < size && budget > 0 {
                    budget -= 1;
                    match src.read_at(at, &mut buf) {
                        Ok(0) => break,
                        Ok(n) => at += n as u64,
                        Err(_) => at += buf.len() as u64,
                    }
                }
                if write {
                    for off in [0u64, 777_777, 5_000_000, size.saturating_sub(100)] {
                        let _ = src.write_at(off, &[0x5a; 4000]);
                    }
                    let _ = src.flush();
                }
                true
            });
            if r {
                opened += 1;
            } else {
                refused += 1;
            }
            // put the image back (a writer may have changed more than the mutation)
            let (from, to) = if write { (0, pristine.len()) } else { (pos, pos + len) };
            if write {
                crate::sparse::write(&path, &pristine).unwrap();
            } else {
                file.seek(SeekFrom::Start(from as u64)).unwrap();
                file.write_all(&pristine[from..to]).unwrap();
                file.set_len(pristine.len() as u64).unwrap();
            }
        }
        assert!(opened + refused == 300, "{name}");
    }
}

#[test]
fn qcow2_a_file_that_is_not_qcow2_is_left_alone() {
    let s = Scratch::new();
    let p = s.path("x.qcow2");
    std::fs::write(&p, vec![0u8; 4096]).unwrap();
    let src = open_ro(&p);
    assert!(src.container_format().is_none(), "a zero file is a raw image");
    // the signature with nothing behind it is an error, not a raw image
    let mut head = b"QFI\xfb".to_vec();
    head.resize(40, 0);
    std::fs::write(&p, &head).unwrap();
    let e = open_err(&p, false);
    assert!(e.contains("QCOW2"), "{e}");
    // a truncated header, a version that does not exist, a huge cluster
    for (off, val) in [(7usize, 9u8), (23, 30), (23, 3)] {
        let mut h = vec![0u8; 512];
        h[..4].copy_from_slice(b"QFI\xfb");
        h[7] = 3;
        h[23] = 16;
        h[off] = val;
        std::fs::write(&p, &h).unwrap();
        let e = open_err(&p, false);
        assert!(e.contains("QCOW2"), "off {off}: {e}");
    }
}

// ------------------------------------------------------------------ VMDK

fn vmdk_rows() -> Vec<Row> {
    rows("vmdk")
}

fn sha_of_reader(mut next: impl FnMut(&mut [u8]) -> usize) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; 4 * MIB];
    loop {
        let n = next(&mut buf);
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    h.finalize().iter().map(|x| format!("{x:02x}")).collect()
}

/// SHA-256 of the whole disk as the program reads it, without holding it.
fn stream_sha(path: &Path) -> String {
    let src = open_ro(path);
    let size = src.size().expect("size");
    let mut at = 0u64;
    sha_of_reader(|buf| {
        let want = ((size - at) as usize).min(buf.len());
        if want == 0 {
            return 0;
        }
        let n = src.read_at(at, &mut buf[..want]).expect("read");
        assert!(n > 0, "the disk ended early at {at} of {size}");
        at += n as u64;
        n
    })
}

/// SHA-256 of what `qemu-img convert -O raw` makes of the image.
fn judge_sha(path: &Path, raw: &Path) -> String {
    let o = Command::new("qemu-img")
        .current_dir(path.parent().unwrap_or(Path::new(".")))
        .args(["convert", "-O", "raw"])
        .arg(path)
        .arg(raw)
        .output()
        .expect("run qemu-img");
    assert!(o.status.success(), "qemu-img convert: {}", String::from_utf8_lossy(&o.stderr));
    use std::io::Read;
    let mut f = std::fs::File::open(raw).expect("open converted image");
    let sha = sha_of_reader(|buf| f.read(buf).expect("read converted image"));
    let _ = std::fs::remove_file(raw);
    sha
}

/// The part of `format()` a VMDK must show.
fn want_vmdk_format(name: &str) -> &'static str {
    match name {
        n if n.starts_with("v-stream") => "streamOptimized, read-only",
        n if n.starts_with("v-2gb-sparse") => "twoGbMaxExtentSparse",
        n if n.starts_with("v-2gb-flat") => "twoGbMaxExtentFlat",
        n if n.starts_with("v-vmfssparse") => "vmfsSparse",
        n if n.starts_with("v-vmfs") => "vmfs",
        n if n.starts_with("v-sesparse") => "seSparse",
        n if n.starts_with("v-child") || n.starts_with("v-grand") => "differencing",
        n if n.contains("flat") || n == "v-rdonly.vmdk" || n == "v-mixed.vmdk" || n == "v-paths.vmdk" || n == "v-escape.vmdk" || n == "v-cbt.vmdk" || n == "v-noaccess.vmdk" => "monolithicFlat",
        _ => "monolithicSparse",
    }
}

fn vmdk_has_tree(r: &Row) -> bool {
    r.tree.starts_with('t')
}

#[test]
fn vmdk_every_variant_reads_its_ext4_volume() {
    let mut n = 0;
    for r in vmdk_rows().iter().filter(|r| vmdk_has_tree(r)) {
        let path = fixture_dir().join(&r.name);
        let src = open_ro(&path);
        let fmt = src.container_format().unwrap_or_default();
        assert!(fmt.starts_with("VMDK"), "{}: format {fmt:?}", r.name);
        assert!(fmt.contains(want_vmdk_format(&r.name)), "{}: format {fmt:?}", r.name);
        let fs = ext4_ro(src);
        check_files(&fs, &r.tree, &r.name);
        n += 1;
    }
    assert!(n >= 25 || vmdk_rows().is_empty(), "only {n} images were read");
}

#[test]
fn vmdk_whole_disk_matches_the_recorded_hash_and_qemu_img() {
    let judge = tool("qemu-img");
    let s = Scratch::new();
    for r in vmdk_rows().iter().filter(|r| r.sha != "-") {
        let path = fixture_dir().join(&r.name);
        let ours = stream_sha(&path);
        assert_eq!(ours, r.sha, "{}: recorded hash", r.name);
        if judge && r.note == "judge" {
            assert_eq!(judge_sha(&path, &s.path("judge.raw")), ours, "{}: qemu-img", r.name);
        }
    }
}

#[test]
fn vmdk_an_extent_file_opens_its_disk() {
    let t0 = std::fs::read(fixture_dir().join("t0.raw")).unwrap_or_default();
    if t0.is_empty() {
        crate::strict::missing("t0.raw");
        return;
    }
    for (name, size, want) in [
        ("v-mono-flat-flat.vmdk", 16 << 20, "monolithicFlat"),
        ("v-vmfs-flat.vmdk", 16 << 20, "vmfs"),
        ("v-vmfssparse-delta.vmdk", 16 << 20, "vmfsSparse"),
        ("v-sesparse-delta.vmdk", 16 << 20, "seSparse"),
        ("v-2gb-sparse-s001.vmdk", 2080 << 20, "twoGbMaxExtentSparse"),
        ("v-2gb-sparse-s002.vmdk", 2080 << 20, "twoGbMaxExtentSparse"),
        ("v-2gb-flat-f001.vmdk", 2080 << 20, "twoGbMaxExtentFlat"),
        ("v-2gb-flat-f002.vmdk", 2080 << 20, "twoGbMaxExtentFlat"),
    ] {
        let src = open_ro(&fixture_dir().join(name));
        let fmt = src.container_format().unwrap_or_default();
        assert!(fmt.contains(want), "{name}: {fmt}");
        assert_eq!(src.size().unwrap(), size, "{name}: size");
        let mut head = vec![0u8; t0.len()];
        assert_eq!(src.read_at(0, &mut head).unwrap(), head.len());
        assert!(head == t0, "{name}: the first 16 MiB");
    }
    // a flat data file with no descriptor next to it is a plain image
    let s = Scratch::new();
    std::fs::write(s.path("lonely-flat.vmdk"), vec![7u8; 4096]).unwrap();
    assert!(open_ro(&s.path("lonely-flat.vmdk")).container_format().is_none());
}

#[test]
fn vmdk_descriptor_names_stay_in_the_folder() {
    // v-paths names "/some/where/else/v-paths-flat.vmdk", v-escape names
    // "../../t0.raw": only the last part is looked up, next to the descriptor
    for name in ["v-paths.vmdk", "v-escape.vmdk"] {
        let src = open_ro(&fixture_dir().join(name));
        check_files(&ext4_ro(src), "t0", name);
    }
    let Some(s) = copy_set("v-escape.vmdk") else { return };
    std::fs::remove_file(s.path("t0.raw")).unwrap();
    // the file one folder up is not used
    crate::sparse::copy(fixture_dir().join("t0.raw"), s.0.parent().unwrap().join("t0.raw")).unwrap();
    let e = open_err(&s.path("v-escape.vmdk"), false);
    let _ = std::fs::remove_file(s.0.parent().unwrap().join("t0.raw"));
    assert!(e.contains("VMDK") && e.contains("extent file is missing"), "{e}");
    assert!(!e.contains("t0.raw") && !e.contains(s.0.to_str().unwrap()), "no names in {e}");
}

#[test]
fn vmdk_refusals_name_the_format_and_the_reason() {
    let dir = fixture_dir();
    if !dir.join("v-child-stale.vmdk").exists() {
        crate::strict::missing("vmdk refusal images");
        return;
    }
    let e = open_err(&dir.join("v-child-stale.vmdk"), false);
    assert!(e.contains("VMDK") && e.contains("parent") && e.contains("CID"), "stale: {e}");
    assert!(!e.contains("v-base"), "no names in {e}");
    let e = open_err(&dir.join("v-child-noparent.vmdk"), false);
    assert!(e.contains("VMDK") && e.contains("parent disk is missing"), "noparent: {e}");
    assert!(!e.contains("v-gone"), "no names in {e}");
    let e = open_err(&dir.join("v-unclean.vmdk"), true);
    assert!(e.contains("VMDK") && e.contains("closed cleanly"), "unclean: {e}");
    assert!(open_err(&dir.join("v-unclean.vmdk"), false).is_empty());
    let e = open_err(&dir.join("v-cbt.vmdk"), true);
    assert!(e.contains("VMDK") && e.contains("change tracking"), "cbt: {e}");
    assert!(open_err(&dir.join("v-cbt.vmdk"), false).is_empty());
}

fn write_err(name: &str) -> Option<String> {
    let s = copy_set(name)?;
    let src = open_rw(&s.path(name));
    Some(match src.write_at(4096, &[1, 2, 3]) {
        Ok(_) => String::new(),
        Err(e) => e.to_string(),
    })
}

#[test]
fn vmdk_what_cannot_be_written_says_why() {
    for (name, why) in [
        ("v-stream.vmdk", "streamOptimized"),
        ("v-stream-compat6.vmdk", "streamOptimized"),
        ("v-stream-end.vmdk", "streamOptimized"),
        ("v-vmfssparse.vmdk", "read-only"),
        ("v-sesparse.vmdk", "read-only"),
        ("v-v3.vmdk", "version 3"),
        ("v-rdonly.vmdk", "read-only"),
    ] {
        let Some(e) = write_err(name) else { return };
        assert!(e.contains("VMDK") && e.contains(why), "{name}: {e}");
    }
    // a ZERO extent holds no data; the extents before it do
    let Some(s) = copy_set("v-mixed.vmdk") else { return };
    let src = open_rw(&s.path("v-mixed.vmdk"));
    assert!(src.write_at(9 << 20, &[1; 8192]).is_ok());
    let e = src.write_at(16 << 20, &[1; 8]).unwrap_err().to_string();
    assert!(e.contains("VMDK") && e.contains("ZERO"), "{e}");
    // all or nothing: a write that reaches the ZERO extent changes nothing
    let mut before = [0u8; 16];
    src.read_at((16 << 20) - 8, &mut before).unwrap();
    assert!(src.write_at((16 << 20) - 8, &[9; 16]).is_err());
    let mut after = [0u8; 16];
    src.read_at((16 << 20) - 8, &mut after).unwrap();
    assert_eq!(before, after);
    // NOACCESS: the first extent works, the second one cannot be read
    let Some(s) = copy_set("v-noaccess.vmdk") else { return };
    let src = open_rw(&s.path("v-noaccess.vmdk"));
    assert!(src.write_at(100, &[5; 100]).is_ok());
    let mut b = [0u8; 8];
    let e = src.read_at(16 << 20, &mut b).unwrap_err().to_string();
    assert!(e.contains("VMDK") && e.contains("NOACCESS"), "{e}");
}

/// Writes at both sides of the 2 GiB split and past it.
const BIG_EXTRA: &[(u64, usize)] = &[((2 << 30) - 2500, 5000), ((2070 << 20) - 100, 70_000), ((2080 << 20) - 9, 9)];

/// The disk equals `pre` (a raw copy of it before) with the writes laid over.
/// Returns the SHA-256 of the disk, taken on the same pass.
fn same_as_pre(path: &Path, pre: &Path, writes: &[(u64, Vec<u8>)], what: &str) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    use std::io::{Read, Seek, SeekFrom};
    let src = open_ro(path);
    let size = src.size().unwrap();
    let mut pre = std::fs::File::open(pre).unwrap();
    let mut at = 0u64;
    let mut ours = vec![0u8; MIB];
    let mut theirs = vec![0u8; MIB];
    while at < size {
        let n = ((size - at) as usize).min(MIB);
        assert_eq!(src.read_at(at, &mut ours[..n]).unwrap(), n, "{what}: short read at {at}");
        pre.seek(SeekFrom::Start(at)).unwrap();
        theirs[..n].fill(0);
        let mut got = 0;
        while got < n {
            match pre.read(&mut theirs[got..n]).unwrap() {
                0 => break,
                k => got += k,
            }
        }
        for (off, data) in writes {
            let (a, b) = (*off.max(&at), (off + data.len() as u64).min(at + n as u64));
            if a < b {
                theirs[(a - at) as usize..(b - at) as usize]
                    .copy_from_slice(&data[(a - off) as usize..(b - off) as usize]);
            }
        }
        assert!(ours[..n] == theirs[..n], "{what}: the disk differs in the megabyte at {at}");
        h.update(&ours[..n]);
        at += n as u64;
    }
    h.finalize().iter().map(|x| format!("{x:02x}")).collect::<String>()
}

/// A raw copy of the disk as the program reads it now (holes stay holes).
fn raw_copy(path: &Path, to: &Path) {
    use std::io::{Seek, SeekFrom};
    let src = open_ro(path);
    let size = src.size().unwrap();
    let mut f = std::fs::File::create(to).unwrap();
    f.set_len(size).unwrap();
    let mut buf = vec![0u8; MIB];
    let mut at = 0u64;
    while at < size {
        let n = ((size - at) as usize).min(MIB);
        src.read_at(at, &mut buf[..n]).unwrap();
        if buf[..n].iter().any(|b| *b != 0) {
            f.seek(SeekFrom::Start(at)).unwrap();
            f.write_all(&buf[..n]).unwrap();
        }
        at += n as u64;
    }
}

fn vmdk_writable() -> Vec<Row> {
    vmdk_rows()
        .into_iter()
        .filter(|r| {
            r.sha != "-"
                && !r.name.contains("stream")
                && !r.name.contains("sesparse")
                && !r.name.contains("vmfssparse")
                && !["v-v3.vmdk", "v-unclean.vmdk", "v-cbt.vmdk", "v-rdonly.vmdk", "v-mixed.vmdk", "v-paths.vmdk", "v-escape.vmdk"].contains(&r.name.as_str())
        })
        .collect()
}

#[test]
fn vmdk_raw_writes_read_back_and_qemu_img_agrees() {
    let judge = tool("qemu-img");
    for r in vmdk_writable() {
        let Some(s) = copy_set(&r.name) else { return };
        let path = s.path(&r.name);
        let parents: Vec<Vec<u8>> = deps(&r.name)
            .iter()
            .filter(|d| !d.1)
            .map(|d| std::fs::read(s.path(&d.0)).unwrap())
            .collect();
        let pre = s.path("pre.raw");
        raw_copy(&path, &pre);
        let size = open_ro(&path).size().unwrap();
        let mut script: Vec<(u64, usize)> = RAW_SCRIPT.iter().copied().filter(|(o, l)| o + *l as u64 <= size).collect();
        if size > 1 << 30 {
            script.extend_from_slice(BIG_EXTRA);
        }
        let mut writes: Vec<(u64, Vec<u8>)> = Vec::new();
        {
            let src = open_rw(&path);
            for (k, &(off, len)) in script.iter().enumerate() {
                let data = pattern(len, k as u8 + 1);
                assert_eq!(src.write_at(off, &data).unwrap(), len, "{}", r.name);
                writes.push((off, data));
            }
            src.flush().unwrap();
        }
        let ours = same_as_pre(&path, &pre, &writes, &r.name);
        if judge && r.note == "judge" {
            assert_eq!(judge_sha(&path, &s.path("judge.raw")), ours, "{}: qemu-img", r.name);
        }
        let after: Vec<Vec<u8>> = deps(&r.name)
            .iter()
            .filter(|d| !d.1)
            .map(|d| std::fs::read(s.path(&d.0)).unwrap())
            .collect();
        assert!(parents == after, "{}: a parent or linked file was changed", r.name);
    }
}

/// (cid, parent cid) of the descriptor of a VMDK (a descriptor file, or the
/// descriptor inside a sparse file).
fn cids(path: &Path) -> (String, String) {
    let d = std::fs::read(path).unwrap();
    let text = String::from_utf8_lossy(&d[..d.len().min(1 << 16)]).into_owned();
    let get = |key: &str| {
        let at = text.find(&format!("\n{key}=")).unwrap() + key.len() + 2;
        text[at..].chars().take_while(char::is_ascii_hexdigit).collect()
    };
    (get("CID"), get("parentCID"))
}

#[test]
fn vmdk_the_first_write_changes_the_cid_and_children_notice() {
    for name in ["v-mono-sparse.vmdk", "v-mono-flat.vmdk"] {
        let Some(s) = copy_set(name) else { return };
        let before = cids(&s.path(name));
        let src = open_rw(&s.path(name));
        src.write_at(4096, &[1; 100]).unwrap();
        let once = cids(&s.path(name));
        src.write_at(8192, &[1; 100]).unwrap();
        assert_eq!(cids(&s.path(name)), once, "{name}: one change per session");
        drop(src);
        assert_ne!(before.0, once.0, "{name}: the CID did not change");
        assert_eq!(before.1, once.1, "{name}: the parent CID changed");
        assert_ne!(once.0, "ffffffff");
    }
    // a child made from the old state of its parent is refused after the parent was written
    let Some(s) = copy_set("v-child.vmdk") else { return };
    let base = s.path("v-base.vmdk");
    std::fs::remove_file(&base).unwrap();
    crate::sparse::copy(fixture_dir().join("v-base.vmdk"), &base).unwrap();
    assert!(open_err(&s.path("v-child.vmdk"), false).is_empty());
    open_rw(&base).write_at(0, &[1; 16]).unwrap();
    let e = open_err(&s.path("v-child.vmdk"), false);
    assert!(e.contains("VMDK") && e.contains("CID"), "{e}");
    // writing the child leaves its parent, and the link between them, alone
    let Some(s) = copy_set("v-child.vmdk") else { return };
    let before = cids(&s.path("v-child.vmdk"));
    open_rw(&s.path("v-child.vmdk")).write_at(0, &[3; 600]).unwrap();
    let after = cids(&s.path("v-child.vmdk"));
    assert_eq!(before.1, after.1);
    assert_ne!(before.0, after.0);
    assert!(open_err(&s.path("v-child.vmdk"), false).is_empty());
}

#[test]
fn vmdk_a_chain_of_parents_is_bounded() {
    let Some(s) = copy_set("v-child.vmdk") else { return };
    // a copy of the child named like its own parent: the chain leads back to itself
    std::fs::remove_file(s.path("v-base.vmdk")).unwrap();
    crate::sparse::copy(fixture_dir().join("v-child.vmdk"), s.path("v-base.vmdk")).unwrap();
    let e = open_err(&s.path("v-child.vmdk"), false);
    assert!(e.contains("VMDK") && e.contains("too long"), "{e}");
}

/// The redundant grain directory and tables hold what the primary ones do.
#[cfg(unix)]
fn redundant_matches(path: &Path) {
    use std::os::unix::fs::FileExt;
    let f = std::fs::File::open(path).unwrap();
    let mut h = [0u8; 512];
    f.read_exact_at(&mut h, 0).unwrap();
    let u64at = |at: usize| u64::from_le_bytes(h[at..at + 8].try_into().unwrap());
    let (capacity, grain, rgd, gd) = (u64at(12), u64at(20), u64at(48), u64at(56));
    let gtes = u32::from_le_bytes(h[44..48].try_into().unwrap()) as u64;
    let n = capacity.div_ceil(gtes * grain) as usize;
    let table = |dir: u64| -> Vec<u32> {
        let mut b = vec![0u8; n * 4];
        f.read_exact_at(&mut b, dir * 512).unwrap();
        b.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect()
    };
    let (g, r) = (table(gd), table(rgd));
    for i in 0..n {
        assert_eq!(g[i] != 0, r[i] != 0, "grain table {i}: allocated in one directory only");
        if g[i] != 0 {
            let (mut a, mut b) = (vec![0u8; gtes as usize * 4], vec![0u8; gtes as usize * 4]);
            f.read_exact_at(&mut a, g[i] as u64 * 512).unwrap();
            f.read_exact_at(&mut b, r[i] as u64 * 512).unwrap();
            assert!(a == b, "grain table {i} differs from its redundant copy");
        }
    }
}

#[test]
#[cfg(unix)]
fn vmdk_grain_tables_are_made_and_kept_redundant() {
    for name in ["v-mono-sparse.vmdk", "v-nogt.vmdk", "v-zeroed-grain.vmdk"] {
        let Some(s) = copy_set(name) else { return };
        let path = s.path(name);
        let size = open_ro(&path).size().unwrap();
        let mut model = vec![0u8; size as usize];
        {
            let src = open_ro(&path);
            src.read_at(0, &mut model).unwrap();
        }
        let src = open_rw(&path);
        // one write in each table, and one that fills a whole grain
        for (k, off) in [100u64, 33_000_000, 65536 * 7, size - 700].into_iter().enumerate() {
            if off + 600 > size {
                continue;
            }
            let data = pattern(600, k as u8 + 40);
            src.write_at(off, &data).unwrap();
            model[off as usize..off as usize + 600].copy_from_slice(&data);
        }
        src.write_at(65536 * 3, &pattern(65536, 99)).unwrap();
        model[65536 * 3..65536 * 4].copy_from_slice(&pattern(65536, 99));
        drop(src);
        assert!(disk_bytes(&path) == model, "{name}: reads back differently");
        redundant_matches(&path);
        if tool("qemu-img") {
            assert_eq!(judge_sha(&path, &s.path("judge.raw")), sha256(&model), "{name}: qemu-img");
        }
    }
}

#[test]
fn vmdk_the_engine_writes_a_volume_that_passes_e2fsck() {
    if !tool("qemu-img") || !tool("e2fsck") {
        return;
    }
    for r in vmdk_writable().into_iter().filter(|r| vmdk_has_tree(r) && !r.name.contains("2gb")) {
        let Some(s) = copy_set(&r.name) else { return };
        let path = s.path(&r.name);
        {
            let mut fs = ext4_rw(open_rw(&path));
            fs.make_dir("/newdir").unwrap();
            fs.write_file("/newdir/a.bin", &pattern(700_000, 3)).unwrap();
            fs.write_file("/files/f65537", &pattern(65537, 9)).unwrap();
            fs.delete("/wipe.bin", false).unwrap();
            fs.write_file("/newdir/large.bin", &pattern(3 * MIB + 17, 7)).unwrap();
        }
        let raw = s.path("out.raw");
        let bytes = judge_raw(&path, &raw);
        assert!(bytes == disk_bytes(&path), "{}: qemu-img and the program read other bytes", r.name);
        crate::sparse::write(&raw, &bytes).unwrap();
        assert!(e2fsck(&raw).is_none(), "{}: e2fsck fails after the writes", r.name);
        let fs = ext4_ro(open_ro(&path));
        assert_eq!(fs.read_file_all("/newdir/a.bin", 8 << 20).unwrap(), pattern(700_000, 3), "{}", r.name);
        assert_eq!(fs.read_file_all("/newdir/large.bin", 8 << 20).unwrap(), pattern(3 * MIB + 17, 7), "{}", r.name);
        for (sha, _, p) in manifest(&r.tree) {
            if p == "/wipe.bin" || p == "/files/f65537" {
                continue;
            }
            assert_eq!(sha256(&fs.read_file_all(&p, 8 << 20).unwrap()), sha, "{}: {p}", r.name);
        }
    }
}

/// qemu-img reads the image to the same bytes as the program (VMDK has no
/// `check`).
#[cfg(unix)]
fn vmdk_check_ok(path: &Path) -> Result<(), String> {
    let raw = path.with_extension("judge");
    let o = Command::new("qemu-img")
        .current_dir(path.parent().unwrap_or(Path::new(".")))
        .args(["convert", "-O", "raw"])
        .arg(path)
        .arg(&raw)
        .output()
        .map_err(|e| e.to_string())?;
    if !o.status.success() {
        return Err(format!("qemu-img convert: {}", String::from_utf8_lossy(&o.stderr)));
    }
    let theirs = std::fs::read(&raw).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&raw);
    if theirs != disk_bytes(path) {
        return Err("qemu-img reads other bytes than the program".into());
    }
    Ok(())
}

#[test]
#[cfg(unix)]
fn vmdk_a_power_cut_at_every_write_leaves_a_readable_disk() {
    if !tool("qemu-img") || !tool("strace") {
        return;
    }
    let cases = [
        ("v-mono-sparse.vmdk", false),
        ("v-zeroed-grain.vmdk", false),
        ("v-nogt.vmdk", false),
        ("v-mono-flat.vmdk", false),
        ("v-child.vmdk", false),
        ("v-mono-sparse-hw6.vmdk", true),
    ];
    crate::cut::each(&cases, |&(name, engine)| power_cuts(name, engine, &vmdk_check_ok));
}

#[test]
fn vmdk_mutated_files_never_panic() {
    let names = [
        "v-mono-sparse.vmdk",
        "v-stream.vmdk",
        "v-stream-end.vmdk",
        "v-vmfssparse-delta.vmdk",
        "v-sesparse-delta.vmdk",
        "v-2gb-sparse.vmdk",
        "v-mono-flat.vmdk",
        "v-child.vmdk",
    ];
    for name in names {
        let Some(s) = copy_set(name) else { return };
        let path = s.path(name);
        let pristine = std::fs::read(&path).unwrap();
        let mut rng = Rng(0xfeed_f00d ^ name.len() as u64);
        let mut file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        for round in 0..300 {
            let top = if rng.below(5) == 0 { pristine.len() } else { pristine.len().min(24 << 10) };
            let pos = rng.below(top as u64) as usize;
            let len = [1usize, 2, 4, 8][rng.pick(4)].min(pristine.len() - pos);
            let junk: Vec<u8> = match rng.pick(4) {
                0 => vec![0xff; len],
                1 => vec![0; len],
                2 => (0..len).map(|_| rng.next() as u8).collect(),
                _ => pristine[pos..pos + len].iter().map(|b| b ^ (1 << rng.pick(8))).collect(),
            };
            use std::io::{Seek, SeekFrom};
            file.seek(SeekFrom::Start(pos as u64)).unwrap();
            file.write_all(&junk).unwrap();
            file.flush().unwrap();
            let p = path.clone();
            let write = round % 3 == 0;
            within(30, &format!("{name} round {round}"), move || {
                let Ok(src) = (if write { FileSource::open_rw(p.to_str().unwrap()) } else { FileSource::open(p.to_str().unwrap()) }) else {
                    return;
                };
                let size = src.size().unwrap_or(0);
                let mut buf = vec![0u8; 1 << 17];
                let (mut at, mut budget) = (0u64, 300u32);
                while at < size && budget > 0 {
                    budget -= 1;
                    match src.read_at(at, &mut buf) {
                        Ok(0) => break,
                        Ok(n) => at += n as u64,
                        Err(_) => at += buf.len() as u64,
                    }
                }
                if write {
                    for off in [0u64, 777_777, 5_000_000, size.saturating_sub(100)] {
                        let _ = src.write_at(off, &[0x5a; 4000]);
                    }
                    let _ = src.flush();
                }
            });
            // put the file back (a writer may have changed more than the mutation)
            let (from, to) = if write { (0, pristine.len()) } else { (pos, pos + len) };
            if write {
                crate::sparse::write(&path, &pristine).unwrap();
            } else {
                file.seek(SeekFrom::Start(from as u64)).unwrap();
                file.write_all(&pristine[from..to]).unwrap();
                file.set_len(pristine.len() as u64).unwrap();
            }
        }
    }
}

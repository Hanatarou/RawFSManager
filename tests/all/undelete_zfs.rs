//! Deleted file search of ZFS, on pools whose history was written by the
//! project's writer on top of kernel-made pools (`fixtures/undelete-zfs`, see
//! its README): snapshots, older uberblocks, blocks that were overwritten,
//! a mirror, and an encrypted dataset with and without its key. What comes
//! out is compared with the bytes that went in: a file the search calls
//! recoverable must be exactly what was deleted. The judge is `zdb` (its
//! snapshot listing and the older uberblock it reads with `-t`), skipped when
//! zdb is missing (a failure with `RAWFS_REQUIRE_TOOLS` set).

use crate::tools::rnd;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use rawfscore::disk::{DiskSource, FileSource};
use rawfscore::fs_core::FileSystem;
use rawfscore::fs_engine::Engine;
use rawfscore::fs_zfs::ZfsFs;
use rawfscore::undel_core::{Candidate, Kind, Origin, Scan, State, Step, Undelete};
use sha2::{Digest, Sha256};

use crate::zfs_common::{copy_sparse, fixtures, open_ro, open_rw, read_stepped};

// ------------------------------------------------------------------------------------------------
// Helpers
// ------------------------------------------------------------------------------------------------

fn dir() -> PathBuf {
    fixtures().join("undelete-zfs")
}

fn image(name: &str) -> Option<PathBuf> {
    let p = dir().join(format!("zfs-ud-{name}.img"));
    if p.exists() {
        return Some(p);
    }
    eprintln!("skipping: fixture {} missing", p.display());
    crate::strict::missing(&p.display().to_string());
    None
}

fn sha(d: &[u8]) -> String {
    rawfscore::fs_core::hex(&Sha256::digest(d))
}

fn scan_of(fs: &ZfsFs) -> Scan {
    let mut go = |_: Step| true;
    fs.undelete_scan(&mut go).expect("scan")
}

fn bytes_of(fs: &ZfsFs, c: &Candidate) -> Vec<u8> {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("rawfs-uz-{}-{n}.out", std::process::id()));
    let mut f = std::fs::File::create(&p).expect("create");
    fs.undelete_write(c, &mut f, &|| false, &mut |_| {}).expect("write");
    drop(f);
    let d = std::fs::read(&p).expect("read");
    let _ = std::fs::remove_file(&p);
    d
}

/// Text that compresses well and differs from block to block.
fn text(seed: &str, n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0u64;
    while out.len() < n {
        out.extend_from_slice(format!("{seed} line {i}: RawFSManager undelete fixture\n").repeat(40).as_bytes());
        i += 1;
    }
    out.truncate(n);
    out
}

/// What an image's manifest says: the files (size, sha256 of the content the
/// search must return) and the paths deleted (folders end in `/`).
#[derive(Default)]
struct Manifest {
    files: BTreeMap<String, (u64, String)>,
    deleted: Vec<String>,
}

impl Manifest {
    fn load(name: &str) -> Manifest {
        let text = std::fs::read_to_string(dir().join(format!("zfs-ud-{name}.manifest"))).expect("manifest");
        let mut m = Manifest::default();
        for line in text.lines() {
            let f: Vec<&str> = line.split('|').collect();
            match f.as_slice() {
                ["F", path, size, sha] => {
                    m.files.insert((*path).into(), (size.parse().expect("size"), (*sha).into()));
                }
                ["D", path] => m.deleted.push((*path).into()),
                _ => {}
            }
        }
        m
    }

    fn text(&self) -> String {
        let mut s = String::new();
        for (p, (n, h)) in &self.files {
            s += &format!("F|{p}|{n}|{h}\n");
        }
        for d in &self.deleted {
            s += &format!("D|{d}\n");
        }
        s
    }

    fn made(&mut self, path: &str, data: &[u8]) {
        self.files.insert(path.trim_start_matches('/').into(), (data.len() as u64, sha(data)));
    }

    fn gone(&mut self, path: &str, folder: bool) {
        let p = path.trim_start_matches('/');
        self.deleted.push(if folder { format!("{p}/") } else { p.into() });
    }
}

fn path_of(c: &Candidate) -> String {
    c.full_path().trim_start_matches('/').to_string()
}

fn find<'a>(scan: &'a Scan, path: &str) -> &'a Candidate {
    let want = path.trim_end_matches('/');
    scan.candidates.iter().find(|c| path_of(c) == want).unwrap_or_else(|| {
        let all: Vec<String> = scan.candidates.iter().map(path_of).collect();
        panic!("{path} not found among {all:?}")
    })
}

fn paths(scan: &Scan) -> Vec<String> {
    let mut v: Vec<String> = scan
        .candidates
        .iter()
        .map(|c| if c.kind == Kind::Folder { format!("{}/", path_of(c)) } else { path_of(c) })
        .collect();
    v.sort();
    v
}

/// The rule of the whole function: whatever the search calls recoverable is
/// byte for byte what was deleted, and every copy has the size of the file.
fn honest(fs: &ZfsFs, scan: &Scan, man: &Manifest) {
    for c in scan.candidates.iter().filter(|c| c.kind == Kind::File) {
        let data = bytes_of(fs, c);
        assert_eq!(data.len() as u64, c.size, "{}: copy has the size of the file", path_of(c));
        if c.state == State::Recoverable {
            assert_eq!(c.blocks_lost, 0, "{}", path_of(c));
            if let Some((size, hash)) = man.files.get(&path_of(c)) {
                assert_eq!((*size, hash.as_str()), (data.len() as u64, sha(&data).as_str()), "{} claimed recoverable", path_of(c));
            }
        }
    }
}

/// Every deleted path of the manifest is found, from `origin`, recoverable,
/// with the content that was made; nothing else is listed.
fn assert_exactly(fs: &ZfsFs, scan: &Scan, man: &Manifest, origin: Origin, sure: u8) {
    let mut want: Vec<String> = man.deleted.clone();
    want.sort();
    assert_eq!(paths(scan), want, "the deleted entries");
    for d in &man.deleted {
        let c = find(scan, d);
        assert_eq!(c.origin, origin, "{d}");
        assert_eq!(c.state, State::Recoverable, "{d}");
        assert_eq!(c.confidence, sure, "{d}");
        assert_eq!(c.blocks_lost, 0, "{d}");
        if d.ends_with('/') {
            assert_eq!(c.kind, Kind::Folder, "{d}");
            continue;
        }
        let (size, hash) = &man.files[d.as_str()];
        assert_eq!(c.size, *size, "{d}");
        let data = bytes_of(fs, c);
        assert_eq!(sha(&data), *hash, "{d}: content");
    }
    honest(fs, scan, man);
}

fn open_image(name: &str) -> Option<(ZfsFs, Manifest)> {
    let p = image(name)?;
    Some((open_ro(&[p]), Manifest::load(name)))
}

// ------------------------------------------------------------------------------------------------
// The fixtures: made once by fixtures/undelete-zfs/gen.sh (this ignored test), never by the suite
// ------------------------------------------------------------------------------------------------

fn put(fs: &mut ZfsFs, m: &mut Manifest, path: &str, data: &[u8]) {
    fs.write_from(path, data.len() as u64, &mut &data[..]).unwrap_or_else(|e| panic!("write {path}: {e}"));
    m.made(path, data);
}

fn base(out: &Path, from: &str, to: &str) -> PathBuf {
    let src = fixtures().join(from);
    assert!(src.exists(), "{from} is missing (run the base fixtures)");
    let p = out.join(to);
    copy_sparse(&src, &p);
    p
}

fn finish(out: &Path, name: &str, m: &Manifest) {
    std::fs::write(out.join(format!("zfs-ud-{name}.manifest")), m.text()).expect("manifest");
}

/// The blocks of a file as the pool says: (level-1 block pointer if any, data
/// block pointers), read through the project's pool reader.
fn blocks_of(members: &[PathBuf], path: &str) -> (Option<rawfscore::fs_zfs::pool::Bp>, Vec<rawfscore::fs_zfs::pool::Bp>) {
    use rawfscore::fs_zfs::{dmu, pool::Pool, zpl};
    let srcs: Vec<(Box<dyn DiskSource>, u64)> = members
        .iter()
        .map(|p| (Box::new(FileSource::open(p.to_str().unwrap()).unwrap()) as Box<dyn DiskSource>, 0))
        .collect();
    let pool = Pool::assemble(srcs).unwrap();
    let mos = dmu::Objset::read(&pool, &pool.ub.rootbp).unwrap();
    let dir_obj = dmu::Zap::open_obj(&pool, &mos, 1).unwrap().lookup_u64("root_dataset").unwrap().unwrap();
    let dn = mos.dnode(&pool, dir_obj).unwrap();
    let dsl = rawfscore::fs_zfs::DslDir::parse(dir_obj, dn.bonus(), dn.be).unwrap();
    let dn = mos.dnode(&pool, dsl.head_dataset).unwrap();
    let ds = rawfscore::fs_zfs::DslDataset::parse(dsl.head_dataset, dn.bonus(), dn.be).unwrap();
    let os = dmu::Objset::read(&pool, &ds.bp).unwrap();
    let mut obj = dmu::Zap::open_obj(&pool, &os, 1).unwrap().lookup_u64("ROOT").unwrap().unwrap();
    for part in path.trim_start_matches('/').split('/') {
        let d = os.dnode(&pool, obj).unwrap();
        obj = zpl::dir_lookup(&pool, &d, part).unwrap().unwrap_or_else(|| panic!("{path}: no {part}"));
    }
    let d = os.dnode(&pool, obj).unwrap();
    let ind = (d.nlevels > 1).then(|| d.blkptr[0].clone());
    let mut data = Vec::new();
    for b in 0..=d.maxblkid {
        if let Some(bp) = dmu::find_bp(&pool, &d, b).unwrap() {
            data.push(bp);
        }
    }
    (ind, data)
}

/// Overwrites the copy `copy` of a block on member `member` (what a later
/// allocation writing there would do).
fn smash(members: &[PathBuf], member: usize, bp: &rawfscore::fs_zfs::pool::Bp, copy: usize) {
    use std::io::{Seek, SeekFrom, Write};
    let dva = &bp.dva[copy];
    assert!(!dva.is_empty(), "that copy of the block does not exist");
    let junk = rnd(0x5EED ^ dva.offset, bp.psize.max(512) as usize);
    let mut f = std::fs::OpenOptions::new().write(true).open(&members[member]).unwrap();
    f.seek(SeekFrom::Start(rawfscore::fs_zfs::pool::LABEL_START + dva.offset)).unwrap();
    f.write_all(&junk).unwrap();
}

fn make_snap(out: &Path) {
    let img = base(out, "zfs-w-snap.img", "zfs-ud-snap.img");
    let mut fs = open_rw(std::slice::from_ref(&img));
    assert!(fs.writable(), "{:?}", fs.write_refusal());
    let mut m = Manifest::default();
    for f in ["/old.bin", "/kept.txt", "/after.txt"] {
        m.made(f, &read_stepped(&fs, f));
    }
    // s1 (made with the pool) holds old.bin and kept.txt.
    fs.delete("/old.bin", false).unwrap();
    m.gone("/old.bin", false);
    put(&mut fs, &mut m, "/mod.txt", &text("mod one", 9000));
    put(&mut fs, &mut m, "/moved.bin", &rnd(31, 50_000));
    fs.make_dir("/proj").unwrap();
    put(&mut fs, &mut m, "/proj/plan.txt", &text("plan", 20_000));
    put(&mut fs, &mut m, "/proj/data.bin", &rnd(32, 300_000));
    fs.make_dir("/proj/deep").unwrap();
    put(&mut fs, &mut m, "/proj/deep/note.txt", b"a short note kept in a snapshot\n");
    fs.create_dataset("/", "kid", &[]).unwrap();
    put(&mut fs, &mut m, "/kid/inside.bin", &rnd(33, 150_000));
    fs.snapshot_dataset("/", "s2", true).unwrap();
    // After s2: deletions, a rewrite and a rename.
    fs.delete("/proj", true).unwrap();
    for (p, folder) in [("/proj", true), ("/proj/plan.txt", false), ("/proj/data.bin", false), ("/proj/deep", true), ("/proj/deep/note.txt", false)] {
        m.gone(p, folder);
    }
    fs.delete("/kid/inside.bin", false).unwrap();
    m.gone("/kid/inside.bin", false);
    fs.delete("/kept.txt", false).unwrap();
    m.gone("/kept.txt", false);
    put(&mut fs, &mut m, "/mod.txt", &text("mod two", 9000));
    fs.rename("/moved.bin", "/renamed.bin").unwrap();
    let moved = m.files.remove("moved.bin").unwrap();
    m.files.insert("renamed.bin".into(), moved);
    drop(fs);
    finish(out, "snap", &m);
}

fn make_old(out: &Path) {
    let img = base(out, "zfs-w-default.img", "zfs-ud-old.img");
    let mut fs = open_rw(std::slice::from_ref(&img));
    assert!(fs.writable(), "{:?}", fs.write_refusal());
    let mut m = Manifest::default();
    fs.make_dir("/gone").unwrap();
    put(&mut fs, &mut m, "/gone/a.bin", &rnd(41, 300_000));
    fs.make_dir("/gone/docs").unwrap();
    put(&mut fs, &mut m, "/gone/docs/b.bin", &text("b", 90_000));
    fs.make_dir("/gone/docs/sub").unwrap();
    put(&mut fs, &mut m, "/gone/docs/sub/c.txt", b"c: small file inside two folders\n");
    put(&mut fs, &mut m, "/gone/ver.txt", &text("version one", 5000));
    put(&mut fs, &mut m, "/keep.bin", &rnd(42, 70_000));
    put(&mut fs, &mut m, "/gone/ver.txt", &text("version two", 6000));
    put(&mut fs, &mut m, "/gone/empty", b"");
    // One change deletes everything, and nothing is written after it.
    fs.delete("/gone", true).unwrap();
    for (p, folder) in [
        ("/gone", true),
        ("/gone/a.bin", false),
        ("/gone/docs", true),
        ("/gone/docs/b.bin", false),
        ("/gone/docs/sub", true),
        ("/gone/docs/sub/c.txt", false),
        ("/gone/ver.txt", false),
        ("/gone/empty", false),
    ] {
        m.gone(p, folder);
    }
    drop(fs);
    finish(out, "old", &m);
}

/// The deleted files of `over` and `mirror` sit in `/gone`, which one change
/// deletes at the end; their blocks are overwritten right after, once the
/// writer is closed. Nothing is written after the deletion (the writer reuses
/// freed space at once, so a later change would take the blocks itself), and
/// the writer cannot delete a file whose indirect block is unreadable.
fn make_over(out: &Path) {
    let img = base(out, "zfs-w-default.img", "zfs-ud-over.img");
    let members = vec![img];
    let mut fs = open_rw(&members);
    assert!(fs.writable(), "{:?}", fs.write_refusal());
    let mut m = Manifest::default();
    fs.make_dir("/gone").unwrap();
    for (name, seed, n) in [("v.bin", 51, 640_000), ("w.bin", 52, 200_000), ("x.bin", 53, 600_000), ("z.bin", 54, 500_000), ("y.bin", 55, 380_000), ("u.bin", 56, 600_000)] {
        put(&mut fs, &mut m, &format!("/gone/{name}"), &rnd(seed, n));
    }
    put(&mut fs, &mut m, "/gone/t.txt", &text("t", 300_000));
    let find = |p: &str| blocks_of(&members, p);
    let (v_ind, v) = find("/gone/v.bin");
    let (_, w) = find("/gone/w.bin");
    let (x_ind, x) = find("/gone/x.bin");
    let (_, y) = find("/gone/y.bin");
    let (_, t) = find("/gone/t.txt");
    let (u_ind, u) = find("/gone/u.bin");
    assert!(v_ind.is_some() && x_ind.is_some() && u_ind.is_some());
    assert!(v.len() == 5 && w.len() == 2 && x.len() == 5 && y.len() == 3 && u.len() == 5);
    fs.delete("/gone", true).unwrap();
    m.gone("/gone", true);
    for n in ["v.bin", "w.bin", "x.bin", "z.bin", "y.bin", "t.txt", "u.bin"] {
        m.gone(&format!("/gone/{n}"), false);
    }
    drop(fs);
    // v.bin: one data block taken; w.bin: all of them; x.bin: one of the two
    // copies of its indirect block; u.bin: both copies; y.bin: the first
    // block; t.txt (compressed): its first block.
    smash(&members, 0, &v[2], 0);
    for b in &w {
        smash(&members, 0, b, 0);
    }
    smash(&members, 0, x_ind.as_ref().unwrap(), 0);
    smash(&members, 0, u_ind.as_ref().unwrap(), 0);
    smash(&members, 0, u_ind.as_ref().unwrap(), 1);
    smash(&members, 0, &y[0], 0);
    smash(&members, 0, &t[0], 0);
    finish(out, "over", &m);
}

fn make_mirror(out: &Path) {
    let a = base(out, "zfs-w-mirror-0.img", "zfs-ud-mirror-0.img");
    let b = base(out, "zfs-w-mirror-1.img", "zfs-ud-mirror-1.img");
    let members = vec![a, b];
    let mut fs = open_rw(&members);
    assert!(fs.writable(), "{:?}", fs.write_refusal());
    let mut m = Manifest::default();
    fs.make_dir("/gone").unwrap();
    for (name, seed, n) in [("m1.bin", 61, 400_000), ("m2.bin", 62, 400_000), ("m3.txt", 63, 3000)] {
        let data = if name.ends_with("txt") { text("m3", n) } else { rnd(seed, n) };
        put(&mut fs, &mut m, &format!("/gone/{name}"), &data);
    }
    let (_, m1) = blocks_of(&members, "/gone/m1.bin");
    let (_, m2) = blocks_of(&members, "/gone/m2.bin");
    fs.delete("/gone", true).unwrap();
    m.gone("/gone", true);
    for n in ["m1.bin", "m2.bin", "m3.txt"] {
        m.gone(&format!("/gone/{n}"), false);
    }
    drop(fs);
    // m1.bin: its second block is bad on one side only (the other copy
    // answers); m2.bin: its first block is bad on both.
    smash(&members, 0, &m1[1], 0);
    smash(&members, 0, &m2[0], 0);
    smash(&members, 1, &m2[0], 0);
    finish(out, "mirror", &m);
}

fn make_enc(out: &Path) {
    let img = base(out, "crypt/zfs-enc.img", "zfs-ud-enc.img");
    let mut fs = open_rw(std::slice::from_ref(&img));
    fs.unlock("zfs:rfenc/pass", "correct horse battery").expect("unlock");
    assert!(fs.writable(), "{:?}", fs.write_refusal());
    let mut m = Manifest::default();
    fs.make_dir("/pass/e").unwrap();
    put(&mut fs, &mut m, "/pass/e/secret.bin", &rnd(71, 200_000));
    put(&mut fs, &mut m, "/pass/e/note.txt", &text("note", 4000));
    fs.snapshot_dataset("/pass", "es", false).unwrap();
    fs.make_dir("/pass/g").unwrap();
    put(&mut fs, &mut m, "/pass/g/f.bin", &rnd(72, 120_000));
    // The snapshot holds e; only the older uberblock holds g.
    fs.delete("/pass/e", true).unwrap();
    for (p, folder) in [("/pass/e", true), ("/pass/e/secret.bin", false), ("/pass/e/note.txt", false)] {
        m.gone(p, folder);
    }
    fs.delete("/pass/g", true).unwrap();
    m.gone("/pass/g", true);
    m.gone("/pass/g/f.bin", false);
    drop(fs);
    finish(out, "enc", &m);
}

/// Writes the fixture images and manifests into `$UNDEL_ZFS_OUT`. Run by
/// `fixtures/undelete-zfs/gen.sh`; the suite itself only unpacks them.
#[test]
#[ignore = "makes the fixtures; run by fixtures/undelete-zfs/gen.sh"]
fn make_fixtures() {
    let out = PathBuf::from(std::env::var("UNDEL_ZFS_OUT").expect("UNDEL_ZFS_OUT"));
    std::fs::create_dir_all(&out).unwrap();
    make_snap(&out);
    make_old(&out);
    make_over(&out);
    make_mirror(&out);
    make_enc(&out);
}

// ------------------------------------------------------------------------------------------------
// Snapshots
// ------------------------------------------------------------------------------------------------

#[test]
fn snapshots_hold_the_deleted_files() {
    let Some((fs, man)) = open_image("snap") else {
        return;
    };
    let scan = scan_of(&fs);
    assert!(!scan.cancelled);
    assert_exactly(&fs, &scan, &man, Origin::Snapshot, 99);
    // Folders are linked: what was in a deleted folder names it as its parent.
    let proj = find(&scan, "proj");
    assert_eq!(proj.kind, Kind::Folder);
    assert_eq!(proj.parent, 0);
    for n in ["proj/plan.txt", "proj/data.bin", "proj/deep"] {
        assert_eq!(find(&scan, n).parent, proj.ino, "{n}");
    }
    assert_eq!(find(&scan, "proj/deep/note.txt").parent, find(&scan, "proj/deep").ino);
    // A file in the folder of a child dataset has the dataset in its path.
    assert_eq!(find(&scan, "kid/inside.bin").dir.as_deref(), Some("kid"));
    assert_eq!(find(&scan, "old.bin").dir.as_deref(), Some(""));
    // A rewritten file, a renamed one and one still there are not deleted.
    let all = paths(&scan);
    for n in ["mod.txt", "moved.bin", "renamed.bin", "after.txt", "kid/"] {
        assert!(!all.iter().any(|p| p == n), "{n} is not deleted: {all:?}");
    }
}

/// One object of a `zdb -ddddd` listing.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct ZObj {
    obj: i64,
    gn: u64,
    folder: bool,
    size: u64,
    path: String,
}

fn zdb_present() -> bool {
    let ok = Command::new("zdb").arg("-V").output().is_ok();
    if !ok {
        assert!(!crate::strict::required("RAWFS_REQUIRE_TOOLS"), "zdb missing (RAWFS_REQUIRE_TOOLS is set)");
        eprintln!("skipping: zdb not installed");
    }
    ok
}

/// The files and folders of one dataset (`txg`: as of that transaction group)
/// as zdb lists them; None when zdb cannot open it.
fn zdb_objects(dir: &Path, dataset: &str, txg: Option<u64>) -> Option<Vec<ZObj>> {
    let mut cmd = Command::new("zdb");
    cmd.args(["-e", "-p"]).arg(dir);
    if let Some(t) = txg {
        cmd.arg("-t").arg(t.to_string());
    }
    let out = cmd.args(["-ddddd", dataset]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    // zdb also lists the snapshots and children of the dataset: keep only its own.
    let mut v: Vec<ZObj> = Vec::new();
    let mut mine = false;
    for l in text.lines() {
        if let Some(h) = l.strip_prefix("Dataset ") {
            mine = h.split(" [").next() == Some(dataset);
            continue;
        }
        if !mine {
            continue;
        }
        let t: Vec<&str> = l.split_whitespace().collect();
        let kind = t.get(8..).map(|k| k.join(" "));
        match kind.as_deref() {
            Some(k @ ("ZFS plain file" | "ZFS directory")) => {
                if let Ok(obj) = t[0].parse() {
                    v.push(ZObj { obj, gn: 0, folder: k == "ZFS directory", size: 0, path: String::new() });
                }
            }
            _ => {
                let Some(o) = v.last_mut() else { continue };
                if let Some(x) = l.strip_prefix("\tgen\t") {
                    o.gn = x.trim().parse().unwrap_or(0);
                } else if let Some(x) = l.strip_prefix("\tsize\t") {
                    o.size = x.trim().parse().unwrap_or(0);
                } else if let Some(x) = l.strip_prefix("\tpath\t") {
                    o.path = x.trim().to_string();
                }
            }
        }
    }
    // The root folder of a dataset has no path of its own.
    v.retain(|o| !o.path.is_empty() && o.path != "/");
    Some(v)
}

/// What the candidates of `origin` say, as (path, size) with folders at 0.
fn found(scan: &Scan, origin: Origin) -> Vec<(String, u64)> {
    let mut v: Vec<(String, u64)> = scan
        .candidates
        .iter()
        .filter(|c| c.origin == origin)
        .map(|c| (path_of(c), if c.kind == Kind::Folder { 0 } else { c.size }))
        .collect();
    v.sort();
    v
}

/// zdb's answer: the objects of `old` that `head` does not have (by object
/// number and generation), under `prefix`, as (path, size).
fn gone_between(old: &[ZObj], head: &[ZObj], prefix: &str) -> Vec<(String, u64)> {
    old.iter()
        .filter(|o| !head.iter().any(|h| h.obj == o.obj && h.gn == o.gn))
        .map(|o| (format!("{prefix}{}", o.path.trim_start_matches('/')), if o.folder { 0 } else { o.size }))
        .collect()
}

#[test]
fn snapshots_agree_with_zdb() {
    if !zdb_present() {
        return;
    }
    let Some(s) = crate::zfs_common::Scratch::new("uzs", &["undelete-zfs/zfs-ud-snap.img"], "rfws") else {
        return;
    };
    let fs = open_ro(&s.members);
    let scan = scan_of(&fs);
    let head = zdb_objects(&s.dir, "rfws", None).expect("zdb head");
    let kid = zdb_objects(&s.dir, "rfws/kid", None).expect("zdb kid");
    let mut want: Vec<(String, u64)> = Vec::new();
    for (snap, now, prefix) in [("rfws@s1", &head, ""), ("rfws@s2", &head, ""), ("rfws/kid@s2", &kid, "kid/")] {
        let old = zdb_objects(&s.dir, snap, None).expect("zdb snapshot");
        want.extend(gone_between(&old, now, prefix));
    }
    want.sort();
    want.dedup();
    assert_eq!(found(&scan, Origin::Snapshot), want);
}

// ------------------------------------------------------------------------------------------------
// Older uberblocks
// ------------------------------------------------------------------------------------------------

#[test]
fn older_uberblocks_have_the_deleted_files() {
    let Some((fs, man)) = open_image("old") else {
        return;
    };
    let scan = scan_of(&fs);
    assert_exactly(&fs, &scan, &man, Origin::OldTree, 90);
    // The file was rewritten before it was deleted: the last version comes back.
    assert_eq!(find(&scan, "gone/ver.txt").size, 6000);
    let docs = find(&scan, "gone/docs");
    assert_eq!(find(&scan, "gone/docs/sub/c.txt").parent, find(&scan, "gone/docs/sub").ino);
    assert_eq!(find(&scan, "gone/docs/b.bin").parent, docs.ino);
    // Files that were never deleted are not listed.
    assert!(!paths(&scan).iter().any(|p| p == "keep.bin"));
    // The empty file has nothing to read and is still intact.
    let e = find(&scan, "gone/empty");
    assert_eq!((e.size, e.state, e.blocks_total), (0, State::Recoverable, 0));
}

/// The older states zdb can open (`-t`), newest first, with the objects of
/// `dataset` in each: the judge of the older uberblock source.
fn zdb_states(dir: &Path, pool: &str, dataset: &str) -> Vec<(u64, Vec<ZObj>)> {
    let u = Command::new("zdb").args(["-e", "-p"]).arg(dir).args(["-u", pool]).output().expect("zdb -u");
    let text = String::from_utf8_lossy(&u.stdout).into_owned();
    let active: u64 = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("txg = "))
        .and_then(|x| x.trim().parse().ok())
        .expect("active txg");
    (1..active)
        .rev()
        .filter_map(|t| zdb_objects(dir, dataset, Some(t)).map(|o| (t, o)))
        .collect()
}

fn older_states_judged(image_name: &str, members: &[&str], pool: &str, judged: &[(&str, &str)]) {
    if !zdb_present() {
        return;
    }
    let names: Vec<String> = members.iter().map(|m| format!("undelete-zfs/zfs-ud-{m}.img")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let Some(s) = crate::zfs_common::Scratch::new(&format!("uzo-{image_name}"), &refs, pool) else {
        return;
    };
    let fs = open_ro(&s.members);
    let scan = scan_of(&fs);
    let head = zdb_objects(&s.dir, pool, None).expect("zdb head");
    // Everything any older state that zdb can open had and the pool lost since.
    let mut want: Vec<(String, u64)> = Vec::new();
    let states = zdb_states(&s.dir, pool, pool);
    assert!(!states.is_empty(), "zdb opens no older state");
    for (_, old) in &states {
        want.extend(gone_between(old, &head, ""));
    }
    want.sort();
    want.dedup();
    // The search reads the same states, so it finds the same paths; a file
    // rewritten between two states has one entry, the last version.
    let got = found(&scan, Origin::OldTree);
    let names = |v: &[(String, u64)]| v.iter().map(|x| x.0.clone()).collect::<Vec<_>>();
    assert_eq!(names(&got), names(&want), "paths the pool lost");
    for (path, size) in judged {
        let g = got.iter().find(|x| x.0 == *path).unwrap_or_else(|| panic!("{path} not found"));
        assert_eq!(g.1.to_string(), *size, "{path}: size");
        // zdb knows that size in its newest state with the file.
        let z = states.iter().find_map(|(_, o)| o.iter().find(|x| x.path.trim_start_matches('/') == *path));
        assert_eq!(z.map(|x| x.size.to_string()).as_deref(), Some(*size), "{path}: zdb's size");
    }
}

#[test]
fn older_uberblocks_agree_with_zdb() {
    older_states_judged("old", &["old"], "rfwd", &[("gone/a.bin", "300000"), ("gone/ver.txt", "6000"), ("gone/docs/b.bin", "90000")]);
}

#[test]
fn damaged_pools_agree_with_zdb_on_what_was_there() {
    // The overwritten blocks are data, not metadata: zdb lists the same files.
    older_states_judged("over", &["over"], "rfwd", &[("gone/v.bin", "640000"), ("gone/t.txt", "300000")]);
}

// ------------------------------------------------------------------------------------------------
// Blocks that were overwritten
// ------------------------------------------------------------------------------------------------

const BS: usize = 131_072;

/// A file of `over`: state, blocks lost, blocks, confidence, the original
/// bytes and the numbers of the lost blocks.
type Case = (&'static str, State, u64, u64, u8, Vec<u8>, Vec<usize>);

/// A copy is the original except in the blocks said to be lost, which are zeros.
fn assert_blocks(data: &[u8], orig: &[u8], lost: &[usize], what: &str) {
    assert_eq!(data.len(), orig.len(), "{what}: length");
    for (i, (d, o)) in data.chunks(BS).zip(orig.chunks(BS)).enumerate() {
        if lost.contains(&i) {
            assert!(d.iter().all(|b| *b == 0), "{what}: block {i} is zeros");
        } else {
            assert!(d == o, "{what}: block {i} is as it was");
        }
    }
}

#[test]
fn overwritten_blocks_are_never_returned() {
    let Some((fs, man)) = open_image("over") else {
        return;
    };
    let scan = scan_of(&fs);
    let mut want: Vec<String> = man.deleted.clone();
    want.sort();
    assert_eq!(paths(&scan), want);
    let cases: Vec<Case> = vec![
        ("gone/z.bin", State::Recoverable, 0, 4, 90, rnd(54, 500_000), vec![]),
        // one of the two copies of the indirect block is bad: the other answers
        ("gone/x.bin", State::Recoverable, 0, 5, 90, rnd(53, 600_000), vec![]),
        ("gone/v.bin", State::Partial, 1, 5, 47, rnd(51, 640_000), vec![2]),
        ("gone/y.bin", State::Partial, 1, 3, 39, rnd(55, 380_000), vec![0]),
        ("gone/t.txt", State::Partial, 1, 3, 33, text("t", 300_000), vec![0]),
        ("gone/w.bin", State::MetadataOnly, 2, 2, 0, rnd(52, 200_000), vec![0, 1]),
        // both copies of the indirect block are bad: no block can be found
        ("gone/u.bin", State::MetadataOnly, 5, 5, 0, rnd(56, 600_000), vec![0, 1, 2, 3, 4]),
    ];
    for (name, state, lost, total, conf, orig, bad) in cases {
        let c = find(&scan, name);
        assert_eq!((c.origin, c.state, c.blocks_lost, c.blocks_total, c.confidence), (Origin::OldTree, state, lost, total, conf), "{name}");
        let mut out = tempfile_for(name);
        let rep = fs.undelete_write(c, &mut out.0, &|| false, &mut |_| {}).expect("write");
        drop(out.0);
        let data = std::fs::read(&out.1).expect("read");
        let _ = std::fs::remove_file(&out.1);
        assert_blocks(&data, &orig, &bad, name);
        assert_eq!(rep.zero_blocks, lost, "{name}: zero blocks reported");
        if state == State::Recoverable {
            assert_eq!(sha(&data), man.files[name].1, "{name}");
        }
    }
    honest(&fs, &scan, &man);
}

fn tempfile_for(name: &str) -> (std::fs::File, PathBuf) {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("rawfs-uzw-{}-{n}-{}", std::process::id(), name.replace('/', "_")));
    (std::fs::File::create(&p).expect("create"), p)
}

// ------------------------------------------------------------------------------------------------
// Mirrors and encryption
// ------------------------------------------------------------------------------------------------

#[test]
fn a_mirror_answers_when_one_side_is_bad() {
    let (Some(a), Some(b)) = (image("mirror-0"), image("mirror-1")) else {
        return;
    };
    let man = Manifest::load("mirror");
    let both = open_ro(&[a.clone(), b.clone()]);
    let scan = scan_of(&both);
    let m1 = find(&scan, "gone/m1.bin");
    assert_eq!((m1.state, m1.blocks_lost, m1.confidence), (State::Recoverable, 0, 90));
    assert_eq!(sha(&bytes_of(&both, m1)), man.files["gone/m1.bin"].1);
    let m2 = find(&scan, "gone/m2.bin");
    assert_eq!((m2.state, m2.blocks_lost, m2.blocks_total, m2.confidence), (State::Partial, 1, 4, 40));
    let orig = rnd(62, 400_000);
    assert_blocks(&bytes_of(&both, m2), &orig, &[0], "m2.bin");
    let m3 = find(&scan, "gone/m3.txt");
    assert_eq!(m3.state, State::Recoverable);
    honest(&both, &scan, &man);
    // Each side alone: the first has the bad copy of m1.bin, the second does not.
    let first = open_ro(std::slice::from_ref(&a));
    let one = scan_of(&first);
    assert_eq!(find(&one, "gone/m1.bin").state, State::Partial);
    let second = open_ro(std::slice::from_ref(&b));
    let two = scan_of(&second);
    assert_eq!(find(&two, "gone/m1.bin").state, State::Recoverable);
    assert_eq!(find(&two, "gone/m2.bin").state, State::Partial);
}

const ENC_KEY: &str = "correct horse battery";

#[test]
fn an_encrypted_dataset_is_searched_with_its_key_and_skipped_without() {
    let Some(img) = image("enc") else {
        return;
    };
    let man = Manifest::load("enc");
    let mut fs = open_ro(std::slice::from_ref(&img));
    // Locked: nothing of the dataset can be read, and the search says so.
    let locked = scan_of(&fs);
    assert!(!paths(&locked).iter().any(|p| p.starts_with("pass/")), "{:?}", paths(&locked));
    assert!(locked.warnings.iter().any(|w| w.contains("could not be searched")), "{:?}", locked.warnings);
    fs.unlock("zfs:rfenc/pass", ENC_KEY).expect("unlock");
    let scan = scan_of(&fs);
    let mut want = man.deleted.clone();
    want.sort();
    assert_eq!(paths(&scan), want);
    for d in &man.deleted {
        let c = find(&scan, d);
        // e is in the snapshot es; g was only in an older state.
        let (origin, sure) = if d.starts_with("pass/e") { (Origin::Snapshot, 99) } else { (Origin::OldTree, 90) };
        assert_eq!((c.origin, c.state, c.confidence), (origin, State::Recoverable, sure), "{d}");
        if !d.ends_with('/') {
            assert_eq!(sha(&bytes_of(&fs, c)), man.files[d.as_str()].1, "{d}");
        }
    }
    honest(&fs, &scan, &man);
}

// ------------------------------------------------------------------------------------------------
// Pools the OpenZFS kernel made
// ------------------------------------------------------------------------------------------------

#[test]
fn a_kernel_made_snapshot_gives_back_its_deleted_file() {
    let Some(p) = crate::zfs_common::fixture(&["zfs-basic.img"]) else {
        return;
    };
    let fs = open_ro(&p);
    let scan = scan_of(&fs);
    // The pool was made with noise.bin removed after the snapshot snap1.
    let c = find(&scan, "noise.bin");
    assert_eq!((c.origin, c.state, c.size, c.confidence), (Origin::Snapshot, State::Recoverable, 700_000, 99));
    // The browse reader and the search agree on the bytes.
    assert_eq!(bytes_of(&fs, c), read_stepped(&fs, "/.zfs/snapshot/snap1/noise.bin"));
    // The encrypted dataset is locked: skipped with a warning.
    assert!(scan.warnings.iter().any(|w| w.contains("could not be searched")));
}

#[test]
fn kernel_made_pools_of_every_layout_scan_clean() {
    for names in [
        vec!["zfs-raidz1-0.img", "zfs-raidz1-1.img", "zfs-raidz1-2.img"],
        vec!["zfs-mirror-0.img", "zfs-mirror-1.img"],
        vec!["zfs-comp.img"],
        vec!["zfs-legacy.img"],
        vec!["zfs-w-snap.img"],
    ] {
        let Some(p) = crate::zfs_common::fixture(&names) else {
            continue;
        };
        let fs = open_ro(&p);
        let scan = scan_of(&fs);
        // Whatever it lists reads back whole when it says recoverable.
        for c in scan.candidates.iter().filter(|c| c.kind == Kind::File && c.state == State::Recoverable) {
            assert_eq!(bytes_of(&fs, c).len() as u64, c.size, "{names:?} {}", path_of(c));
        }
    }
}

#[test]
fn a_snapshot_made_by_the_kernel_agrees_with_zdb() {
    if !zdb_present() {
        return;
    }
    let Some(s) = crate::zfs_common::Scratch::new("uzk", &["zfs-basic.img"], "rfbasic") else {
        return;
    };
    let fs = open_ro(&s.members);
    let scan = scan_of(&fs);
    let head = zdb_objects(&s.dir, "rfbasic", None).expect("zdb head");
    let old = zdb_objects(&s.dir, "rfbasic@snap1", None).expect("zdb snapshot");
    let want = gone_between(&old, &head, "");
    let got: Vec<(String, u64)> = found(&scan, Origin::Snapshot).into_iter().filter(|(p, _)| !p.contains('/')).collect();
    assert_eq!(got, want);
}

// ------------------------------------------------------------------------------------------------
// Safety
// ------------------------------------------------------------------------------------------------

#[test]
fn cancelling_the_scan_says_so() {
    let Some((fs, _)) = open_image("snap") else {
        return;
    };
    let mut n = 0;
    let mut stop = |_: Step| {
        n += 1;
        n < 4
    };
    let scan = fs.undelete_scan(&mut stop).expect("scan");
    assert!(scan.cancelled);
}

#[test]
fn the_search_never_writes_the_volume() {
    let Some(img) = image("over") else {
        return;
    };
    let before = sha(&std::fs::read(&img).expect("read"));
    let fs = open_ro(std::slice::from_ref(&img));
    let scan = scan_of(&fs);
    for c in scan.candidates.iter().filter(|c| c.kind == Kind::File) {
        let _ = bytes_of(&fs, c);
    }
    assert_eq!(sha(&std::fs::read(&img).expect("read")), before);
}

#[test]
fn scope_says_what_is_searched() {
    let Some((fs, _)) = open_image("old") else {
        return;
    };
    let s = fs.undelete_scope();
    assert!(s.contains("snapshots") && s.contains("uberblocks") && s.contains("checksum"));
    // The application reaches the search through the engine.
    assert!(Engine::undelete(&fs).is_some());
}

#[test]
fn damaged_metadata_is_an_error_or_fewer_finds_never_a_panic() {
    let Some(img) = image("snap") else {
        return;
    };
    // Bytes all over the first megabytes of the pool (labels' ring excluded)
    // are flipped: whatever happens, no panic.
    let copy = std::env::temp_dir().join(format!("rawfs-uz-corrupt-{}.img", std::process::id()));
    copy_sparse(&img, &copy);
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new().write(true).open(&copy).expect("open copy");
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..400 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            f.seek(SeekFrom::Start((4 << 20) + x % (6 << 20))).expect("seek");
            f.write_all(&[0xA5; 24]).expect("flip");
        }
    }
    let srcs: Vec<(Box<dyn DiskSource>, u64)> = vec![(Box::new(FileSource::open(copy.to_str().expect("path")).expect("open")) as Box<dyn DiskSource>, 0)];
    if let Ok(fs) = ZfsFs::open_members(srcs, false) {
        let mut go = |_: Step| true;
        if let Ok(scan) = fs.undelete_scan(&mut go) {
            for c in scan.candidates.iter().filter(|c| c.kind == Kind::File) {
                let (mut f, p) = tempfile_for("corrupt");
                let _ = fs.undelete_write(c, &mut f, &|| false, &mut |_| {});
                let _ = std::fs::remove_file(p);
            }
        }
    }
    let _ = std::fs::remove_file(&copy);
}

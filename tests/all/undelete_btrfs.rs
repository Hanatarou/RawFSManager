//! Deleted file search of btrfs, on images the Linux kernel made
//! (`fixtures/undelete-btrfs`, see its README): snapshots, older roots,
//! leftover leaves, compressed and inline files, every checksum type, a
//! two device volume, and files whose space was written again. The content
//! that comes out is compared with the bytes that went in; a file the search
//! calls recoverable must be exactly what was deleted.
//! The judge is `btrfs restore -t` (older roots) and `btrfs restore -s`
//! (snapshots), skipped when btrfs-progs is missing (a failure with
//! `RAWFS_REQUIRE_TOOLS` set).

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;

use rawfscore::disk::{DiskSource, FileSource};
use rawfscore::fs_btrfs::{BtrfsFs, OpenOptions};
use rawfscore::undel_core::{
    Candidate, Kind, Origin, Scan, State, Step, Undelete, NOTE_DATA_UNCHECKED, NOTE_LEAF_ONLY,
};
use sha2::{Digest, Sha256};

// ------------------------------------------------------------------------------------------------
// Helpers
// ------------------------------------------------------------------------------------------------

fn dir() -> PathBuf {
    crate::tools::root("fixtures/undelete-btrfs")
}

fn image(name: &str) -> Option<PathBuf> {
    let p = dir().join(format!("{name}.img"));
    if p.exists() {
        return Some(p);
    }
    eprintln!("skipping: fixture {} missing", p.display());
    None
}

fn open(names: &[&str]) -> Option<BtrfsFs> {
    let mut srcs: Vec<(Box<dyn DiskSource>, u64)> = Vec::new();
    for n in names {
        let s = FileSource::open(image(n)?.to_str().expect("path")).expect("open image");
        srcs.push((Box::new(s), 0));
    }
    Some(BtrfsFs::open_devices(srcs, &OpenOptions { writable: false }).expect("open btrfs"))
}

fn scan_of(fs: &BtrfsFs) -> Scan {
    let mut go = |_: Step| true;
    fs.undelete_scan(&mut go).expect("scan")
}

fn bytes_of(fs: &BtrfsFs, c: &Candidate) -> Vec<u8> {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("rawfs-ub-{}-{n}.out", std::process::id()));
    let mut f = std::fs::File::create(&p).expect("create");
    fs.undelete_write(c, &mut f, &|| false, &mut |_| {}).expect("write");
    drop(f);
    let d = std::fs::read(&p).expect("read");
    let _ = std::fs::remove_file(&p);
    d
}

fn sha(d: &[u8]) -> String {
    rawfscore::fs_core::hex(&Sha256::digest(d))
}

/// `blob(seed, n)` of tools/base/data.py.
fn blob(seed: &str, n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0u64;
    while out.len() < n {
        let head = Sha256::digest(format!("{seed}:{i}").as_bytes());
        let mut block = head.to_vec();
        let fill = format!("RawFSManager fixture {i}\n").repeat(200);
        block.extend_from_slice(fill.as_bytes());
        block.truncate(4096);
        out.extend_from_slice(&block);
        i += 1;
    }
    out.truncate(n);
    out
}

/// What the image's manifest says: files made (size, sha256) and deleted.
struct Manifest {
    files: HashMap<String, (u64, String)>,
    deleted: Vec<String>,
}

fn manifest(name: &str) -> Manifest {
    let text = std::fs::read_to_string(dir().join(format!("{name}.manifest"))).expect("manifest");
    let mut m = Manifest { files: HashMap::new(), deleted: Vec::new() };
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

fn path_of(c: &Candidate) -> String {
    c.full_path().trim_start_matches('/').to_string()
}

fn find<'a>(scan: &'a Scan, path: &str) -> &'a Candidate {
    scan.candidates.iter().find(|c| path_of(c) == path).unwrap_or_else(|| {
        let all: Vec<String> = scan.candidates.iter().map(path_of).collect();
        panic!("{path} not found among {all:?}")
    })
}

/// The rule of the whole function: whatever the search calls recoverable is
/// byte for byte what was deleted, and every copy has the size of the file.
fn honest(fs: &BtrfsFs, scan: &Scan, man: &Manifest) {
    for c in scan.candidates.iter().filter(|c| c.kind == Kind::File) {
        let data = bytes_of(fs, c);
        assert_eq!(data.len() as u64, c.size, "{}: copy has the size of the file", path_of(c));
        let known = man.files.get(&path_of(c)).filter(|_| c.state == State::Recoverable);
        if let Some((size, hash)) = known {
            assert_eq!((*size, hash.as_str()), (data.len() as u64, sha(&data).as_str()), "{} claimed recoverable", path_of(c));
        }
    }
}

/// Every deleted file of the manifest is found, from `origin`, recoverable,
/// with the content that was written.
fn assert_all_back(fs: &BtrfsFs, scan: &Scan, man: &Manifest, origin: Origin) {
    let mut n = 0;
    for d in &man.deleted {
        if d.ends_with('/') {
            continue;
        }
        let c = find(scan, d);
        assert_eq!(c.origin, origin, "{d}: where it was found");
        assert_eq!(c.state, State::Recoverable, "{d}: state");
        assert!(c.confidence >= 90, "{d}: confidence {}", c.confidence);
        assert_eq!(c.blocks_lost, 0, "{d}");
        let (size, hash) = &man.files[d];
        assert_eq!(c.size, *size, "{d}: size");
        assert_eq!(&sha(&bytes_of(fs, c)), hash, "{d}: content");
        n += 1;
    }
    assert!(n >= 4, "{n} files checked");
    // What was not deleted is not listed.
    if let Some(stay) = man.files.keys().find(|p| p.ends_with("stay.bin")) {
        assert!(scan.candidates.iter().all(|c| path_of(c) != *stay), "{stay} still exists and must not be listed");
    }
}

fn tools_ok() -> bool {
    let ok = Command::new("btrfs").arg("--version").output().is_ok_and(|o| o.status.success());
    if !ok {
        assert!(!crate::strict::required("RAWFS_REQUIRE_TOOLS"), "btrfs-progs missing (RAWFS_REQUIRE_TOOLS is set)");
        eprintln!("skipping: btrfs-progs not installed");
    }
    ok
}

/// The tree roots of the backup roots of the superblock, from the tool.
fn backup_roots(img: &std::path::Path) -> Vec<u64> {
    let out = Command::new("btrfs").args(["inspect-internal", "dump-super", "-f"]).arg(img).output().expect("dump-super");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().strip_prefix("backup_tree_root:"))
        .filter_map(|r| r.split_whitespace().next()?.parse().ok())
        .collect()
}

/// Restores every file of every backup root with `btrfs restore -t` and
/// returns (path, sha256) of everything.
fn restore_old(img: &std::path::Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for root in backup_roots(img) {
        let to = std::env::temp_dir().join(format!("rawfs-ub-restore-{}-{root}", std::process::id()));
        let _ = std::fs::remove_dir_all(&to);
        std::fs::create_dir_all(&to).expect("restore dir");
        let _ = Command::new("btrfs").args(["restore", "-t", &root.to_string()]).arg(img).arg(&to).output();
        collect(&to, &to, &mut out);
        let _ = std::fs::remove_dir_all(&to);
    }
    out
}

fn collect(base: &std::path::Path, at: &std::path::Path, out: &mut Vec<(String, String)>) {
    let Ok(rd) = std::fs::read_dir(at) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect(base, &p, out);
        } else if let Ok(d) = std::fs::read(&p) {
            out.push((p.strip_prefix(base).expect("under base").to_string_lossy().into_owned(), sha(&d)));
        }
    }
}

// ------------------------------------------------------------------------------------------------
// Snapshots
// ------------------------------------------------------------------------------------------------

#[test]
fn snapshot_holds_the_deleted_files() {
    let Some(fs) = open(&["snap"]) else {
        return;
    };
    let (scan, man) = (scan_of(&fs), manifest("snap"));
    assert_all_back(&fs, &scan, &man, Origin::Snapshot);
    honest(&fs, &scan, &man);
    assert!(scan.warnings.is_empty(), "{:?}", scan.warnings);
    // The folder tree is rebuilt: every folder is listed, with its parent.
    let folders: Vec<&Candidate> = scan.candidates.iter().filter(|c| c.kind == Kind::Folder).collect();
    let names: Vec<String> = folders.iter().map(|c| path_of(c)).collect();
    for want in ["tree", "tree/a", "tree/a/b", "tree/a/b/c"] {
        assert!(names.iter().any(|n| n == want), "folder {want} in {names:?}");
    }
    let (tree, a, b, c) = (find(&scan, "tree"), find(&scan, "tree/a"), find(&scan, "tree/a/b"), find(&scan, "tree/a/b/c"));
    assert_eq!((a.parent, b.parent, c.parent), (tree.ino, a.ino, b.ino));
    assert_eq!(find(&scan, "tree/a/b/c/three.bin").parent, c.ino);
    assert_eq!(find(&scan, "tree/top.bin").parent, tree.ino);
    // Numbers are unique and the folder itself holds nothing to copy.
    let mut inos: Vec<u32> = scan.candidates.iter().map(|c| c.ino).collect();
    inos.sort_unstable();
    inos.dedup();
    assert_eq!(inos.len(), scan.candidates.len());
    assert!(bytes_of(&fs, tree).is_empty());
    // Inline file, empty file, a file of several extents.
    assert_eq!(find(&scan, "docs/notes.txt").size, 600);
    assert_eq!(find(&scan, "docs/empty.txt").size, 0);
    assert_eq!(find(&scan, "big/multi.bin").size, 6 << 20);
}

#[test]
fn snapshot_on_two_devices() {
    let Some(fs) = open(&["raid1-a", "raid1-b"]) else {
        return;
    };
    let (scan, man) = (scan_of(&fs), manifest("raid1"));
    assert_all_back(&fs, &scan, &man, Origin::Snapshot);
    honest(&fs, &scan, &man);
}

#[test]
fn snapshots_agree_with_btrfs_restore() {
    let Some(img) = image("snap") else {
        return;
    };
    if !tools_ok() {
        return;
    }
    let to = std::env::temp_dir().join(format!("rawfs-ub-restore-snap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&to);
    std::fs::create_dir_all(&to).expect("dir");
    let o = Command::new("btrfs").args(["restore", "-s"]).arg(&img).arg(&to).output().expect("restore");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let mut theirs = Vec::new();
    collect(&to, &to, &mut theirs);
    let _ = std::fs::remove_dir_all(&to);
    let fs = open(&["snap"]).expect("fixture");
    let scan = scan_of(&fs);
    let mut n = 0;
    for c in scan.candidates.iter().filter(|c| c.kind == Kind::File && c.origin == Origin::Snapshot) {
        let ours = sha(&bytes_of(&fs, c));
        let p = path_of(c);
        assert!(theirs.iter().any(|(path, h)| path.ends_with(&format!("snaps/s1/{p}")) && *h == ours), "{p}: btrfs restore agrees");
        n += 1;
    }
    assert!(n >= 8, "{n} files compared");
}

// ------------------------------------------------------------------------------------------------
// Older roots, every checksum type
// ------------------------------------------------------------------------------------------------

#[test]
fn older_root_has_the_deleted_files() {
    let Some(fs) = open(&["old"]) else {
        return;
    };
    let (scan, man) = (scan_of(&fs), manifest("old"));
    assert_all_back(&fs, &scan, &man, Origin::OldTree);
    honest(&fs, &scan, &man);
    let c = find(&scan, "tree/a/b/c/three.bin");
    assert_eq!(c.dir.as_deref(), Some("tree/a/b/c"));
}

#[test]
fn older_roots_agree_with_btrfs_restore() {
    let Some(img) = image("old") else {
        return;
    };
    if !tools_ok() {
        return;
    }
    let theirs = restore_old(&img);
    let fs = open(&["old"]).expect("fixture");
    let scan = scan_of(&fs);
    let mut n = 0;
    for c in scan.candidates.iter().filter(|c| c.kind == Kind::File && c.origin == Origin::OldTree) {
        let (p, ours) = (path_of(c), sha(&bytes_of(&fs, c)));
        assert!(theirs.iter().any(|(path, h)| *path == p && *h == ours), "{p}: btrfs restore -t agrees");
        n += 1;
    }
    assert!(n >= 8, "{n} files compared");
}

#[test]
fn every_checksum_type_verifies_free_extents() {
    for name in ["xxhash", "sha256", "blake2"] {
        let Some(fs) = open(&[name]) else {
            return;
        };
        let (scan, man) = (scan_of(&fs), manifest(name));
        assert_all_back(&fs, &scan, &man, Origin::OldTree);
        honest(&fs, &scan, &man);
    }
}

#[test]
fn compressed_files() {
    let Some(fs) = open(&["comp"]) else {
        return;
    };
    let (scan, man) = (scan_of(&fs), manifest("comp"));
    honest(&fs, &scan, &man);
    for alg in ["zstd", "zlib", "lzo"] {
        // Kept by the snapshot, and not in it (an older root).
        let k = find(&scan, &format!("c-{alg}/kept.bin"));
        assert_eq!((k.origin, k.state), (Origin::Snapshot, State::Recoverable), "{alg}");
        let g = find(&scan, &format!("c-{alg}/gone.bin"));
        assert_eq!((g.origin, g.state), (Origin::OldTree, State::Recoverable), "{alg}");
        let t = find(&scan, &format!("c-{alg}/tiny.txt"));
        assert_eq!((t.origin, t.state), (Origin::OldTree, State::Recoverable), "{alg}");
        for p in ["kept.bin", "gone.bin", "tiny.txt"] {
            let c = find(&scan, &format!("c-{alg}/{p}"));
            assert_eq!(sha(&bytes_of(&fs, c)), man.files[&format!("c-{alg}/{p}")].1, "{alg}/{p}");
        }
    }
}

// ------------------------------------------------------------------------------------------------
// Space written again: never presented as good
// ------------------------------------------------------------------------------------------------

#[test]
fn overwritten_extents_are_lost_by_their_checksums() {
    let Some(fs) = open(&["patch"]) else {
        return;
    };
    let (scan, man) = (scan_of(&fs), manifest("patch"));
    honest(&fs, &scan, &man);
    // Untouched: free, and the old checksums vouch for it.
    let w = find(&scan, "w.bin");
    assert_eq!((w.state, w.blocks_lost), (State::Recoverable, 0));
    assert_eq!(bytes_of(&fs, w), blob("w", 300_000));
    // Overwritten from end to end: nothing left.
    let v1 = find(&scan, "v1.bin");
    assert_eq!((v1.state, v1.confidence), (State::MetadataOnly, 0));
    assert_eq!(v1.blocks_lost, v1.blocks_total);
    assert!(bytes_of(&fs, v1).iter().all(|&b| b == 0));
    // The middle 100 KB overwritten: the rest is intact, the lost sectors read as zeros.
    let v2 = find(&scan, "v2.bin");
    assert_eq!(v2.state, State::Partial);
    assert!(v2.confidence < 60);
    assert!((24..=26).contains(&v2.blocks_lost), "{}", v2.blocks_lost);
    let (got, want) = (bytes_of(&fs, v2), blob("v2", 800_000));
    let (from, to) = (350_000 / 4096 * 4096, 450_000_usize.div_ceil(4096) * 4096);
    assert_eq!(got[..from], want[..from]);
    assert_eq!(got[to..], want[to..]);
    assert!(got[from..to].iter().all(|&b| b == 0));
}

#[test]
fn extents_another_allocation_took_are_lost() {
    let Some(fs) = open(&["over"]) else {
        return;
    };
    let (scan, man) = (scan_of(&fs), manifest("over"));
    honest(&fs, &scan, &man);
    // f1.bin was allocated over both files: all of w.bin and all but a sector of v1.bin.
    let w = find(&scan, "w.bin");
    assert_eq!((w.state, w.blocks_lost), (State::MetadataOnly, w.blocks_total));
    assert!(bytes_of(&fs, w).iter().all(|&b| b == 0));
    let v1 = find(&scan, "v1.bin");
    assert_eq!(v1.state, State::Partial);
    assert_eq!(v1.blocks_lost, v1.blocks_total - 1);
    assert!(v1.confidence < 5);
    let got = bytes_of(&fs, v1);
    let want = blob("v1", 800_000);
    assert_eq!(got[..790_000], vec![0u8; 790_000][..]);
    assert_eq!(got[(196 - 1) * 4096..], want[(196 - 1) * 4096..]);
    // The file that was kept is not listed.
    assert!(scan.candidates.iter().all(|c| path_of(c) != "k.bin"));
}

#[test]
fn a_file_without_checksums_is_never_called_recoverable() {
    let Some(fs) = open(&["nocow"]) else {
        return;
    };
    let (scan, man) = (scan_of(&fs), manifest("nocow"));
    honest(&fs, &scan, &man);
    let c = find(&scan, "nc/plain.bin");
    assert_eq!(c.origin, Origin::OldTree);
    assert_eq!(c.state, State::Partial);
    assert!(c.has_note(NOTE_DATA_UNCHECKED));
    assert!(c.confidence < 40);
    // The bytes are readable (nothing overwrote them), the search just cannot prove it.
    assert_eq!(sha(&bytes_of(&fs, c)), man.files["nc/plain.bin"].1);
}

// ------------------------------------------------------------------------------------------------
// Leftover leaves
// ------------------------------------------------------------------------------------------------

#[test]
fn leftover_leaves_hold_what_no_root_does() {
    let Some(fs) = open(&["leaf"]) else {
        return;
    };
    let (scan, man) = (scan_of(&fs), manifest("leaf"));
    honest(&fs, &scan, &man);
    for path in ["docs/gone.bin", "docs/gone2.bin", "docs/tiny.txt"] {
        let c = find(&scan, path);
        assert_eq!(c.origin, Origin::FreeSpace, "{path}");
        // A leftover record cannot say it is the last version of the file.
        assert_eq!(c.state, State::Partial, "{path}");
        assert!(c.has_note(NOTE_LEAF_ONLY), "{path}");
        assert!(c.confidence < 60, "{path}");
        assert_eq!(c.blocks_lost, 0, "{path}");
        assert_eq!(sha(&bytes_of(&fs, c)), man.files[path].1, "{path}: checksums confirm the bytes");
    }
    assert!(scan.candidates.iter().all(|c| path_of(c) != "docs/stay.bin"));
}

#[test]
fn cancelling_the_scan_says_so() {
    let Some(fs) = open(&["snap"]) else {
        return;
    };
    let mut n = 0;
    let mut stop = |_: Step| {
        n += 1;
        n < 8
    };
    let scan = fs.undelete_scan(&mut stop).expect("scan");
    assert!(scan.cancelled);
}

#[test]
fn the_search_never_writes_the_volume() {
    let Some(img) = image("old") else {
        return;
    };
    let before = sha(&std::fs::read(&img).expect("read"));
    let fs = open(&["old"]).expect("fixture");
    let scan = scan_of(&fs);
    for c in scan.candidates.iter().filter(|c| c.kind == Kind::File) {
        let _ = bytes_of(&fs, c);
    }
    assert_eq!(sha(&std::fs::read(&img).expect("read")), before);
}

#[test]
fn scope_says_what_is_searched() {
    let Some(fs) = open(&["old"]) else {
        return;
    };
    let s = fs.undelete_scope();
    assert!(s.contains("snapshots") && s.contains("tree roots") && s.contains("leaves"));
}

#[test]
fn corrupt_metadata_is_an_error_not_a_panic() {
    let Some(img) = image("old") else {
        return;
    };
    // Every metadata block of a copy is damaged: the search ends with an
    // error or with fewer finds, never with a panic.
    let copy = std::env::temp_dir().join(format!("rawfs-ub-corrupt-{}.img", std::process::id()));
    crate::sparse::copy(&img, &copy).expect("copy");
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new().write(true).open(&copy).expect("open copy");
        // The metadata chunk of the fixture starts at 5 MiB; flip bytes in its first 2 MiB.
        for off in (0..(2u64 << 20)).step_by(4096 * 3) {
            f.seek(SeekFrom::Start((5 << 20) + off + 100)).expect("seek");
            f.write_all(&[0xA5; 64]).expect("flip");
        }
    }
    let s = FileSource::open(copy.to_str().expect("path")).expect("open");
    let opened = BtrfsFs::open_devices(vec![(Box::new(s) as Box<dyn DiskSource>, 0)], &OpenOptions { writable: false });
    if let Ok(fs) = opened {
        let mut go = |_: Step| true;
        if let Ok(scan) = fs.undelete_scan(&mut go) {
            for c in scan.candidates.iter().filter(|c| c.kind == Kind::File) {
                let mut f = std::fs::File::create(std::env::temp_dir().join(format!("rawfs-ub-c-{}", std::process::id()))).expect("out");
                let _ = fs.undelete_write(c, &mut f, &|| false, &mut |_| {});
            }
        }
    }
    let _ = std::fs::remove_file(&copy);
    let _ = std::fs::remove_file(std::env::temp_dir().join(format!("rawfs-ub-c-{}", std::process::id())));
}
